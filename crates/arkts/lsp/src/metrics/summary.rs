//! The one-line summary a session logs through `window/logMessage`.
//!
//! The structured document ([`RuntimeStats`]) is what the explicit
//! `arkts/runtimeStats` request answers and what the optional JSONL sink
//! writes; it is about 33 KiB at `basic` and would be absurd as a protocol
//! notification per interval. This module renders the **summary** a running
//! session logs: a single bounded line naming the level, the process readings
//! (resident set, the allocator's own in-use figure and the counted total with
//! its process-lifetime peak), the parse cache's size and the sampler's own
//! written/dropped gauges.
//!
//! Two rules make the line honest:
//!
//! * a field that was not read, or that has no reading, prints `unavailable` —
//!   never `0`, which would claim a measurement nobody took;
//! * the line is **bounded**: a fixed set of scalars, asserted under
//!   [`MAX_SUMMARY_BYTES`]. A rate-limited log is only rate-limited if each
//!   entry is small.
//!
//! The summary deliberately carries no reasons: they can be long, and the
//! structured document (the one-shot request, or the JSONL sink) carries every
//! field's `reason` verbatim.

use crate::metrics::contract::{Metric, RuntimeStats};
use crate::metrics::sampler::SamplerGauges;

/// The prefix every summary line carries, so a log can be searched for it.
pub const SUMMARY_PREFIX: &str = "hapx-lsp memory";

/// The LSP notification method a session's summary is delivered on.
///
/// One spelling for the whole server: the dispatcher's own warnings use this
/// same constant, so a client that logs one logs the other.
pub const LOG_MESSAGE_METHOD: &str = "window/logMessage";

/// The largest a summary line may be, excluding the prefix and its separator.
///
/// A summary is written once per interval on the session's own log channel; an
/// unbounded line would be a delivery cost the interval no longer controls.
pub const MAX_SUMMARY_BYTES: usize = 512;

/// Render one summary line for `stats` and the sampler's own gauges.
pub fn summary(stats: &RuntimeStats, sampler: SamplerGauges) -> String {
    let process = &stats.process;
    format!(
        "{SUMMARY_PREFIX} | level={level} revision={revision} pid={pid} \
         rss_bytes={rss} heap_in_use_bytes={heap_in_use} \
         heap_tracked_live_bytes={tracked_live} heap_tracked_peak_bytes={tracked_peak} \
         (counted heap peak is a process-global high-water mark, not one request's peak) \
         parse_cache_entries={entries} parse_cache_bytes={cache_bytes} \
         requests_pending={pending} requests_running={running} \
         samples_written={written} samples_dropped={dropped}",
        level = stats.level.name(),
        revision = stats.revision,
        pid = scalar(&process.pid),
        rss = scalar(&process.rss_bytes),
        heap_in_use = scalar(&process.heap_in_use_bytes),
        tracked_live = scalar(&process.heap_tracked_live_bytes),
        tracked_peak = scalar(&process.heap_tracked_peak_bytes),
        entries = scalar(&stats.parse_cache.entries),
        cache_bytes = scalar(&stats.parse_cache.accounted_bytes),
        pending = scalar(&stats.requests.pending),
        running = scalar(&stats.requests.running),
        written = sampler.written,
        dropped = sampler.dropped,
    )
}

/// One metric's value, or `unavailable` when it was not read.
fn scalar(metric: &Metric) -> String {
    match metric.value() {
        Some(value) => value.to_string(),
        None => "unavailable".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::collect::{Gauges, assemble};
    use crate::metrics::contract::Level;

    fn document(level: Level) -> RuntimeStats {
        assemble(level, Gauges::test_fixture(level))
    }

    #[test]
    fn a_detailed_summary_names_every_separated_quantity() {
        let line = summary(
            &document(Level::Detailed),
            SamplerGauges {
                written: 7,
                dropped: 2,
            },
        );
        assert!(line.starts_with(SUMMARY_PREFIX), "{line}");
        for needle in [
            "level=detailed",
            "revision=42",
            "pid=4242",
            "rss_bytes=10485760",
            "heap_in_use_bytes=6291456",
            "heap_tracked_live_bytes=5242880",
            "heap_tracked_peak_bytes=7340032",
            "samples_written=7",
            "samples_dropped=2",
        ] {
            assert!(line.contains(needle), "{needle} missing from {line}");
        }
        assert!(
            line.contains("not one request's peak"),
            "the line must refuse the per-request reading: {line}"
        );
        assert!(
            line.len() <= MAX_SUMMARY_BYTES,
            "the summary is bounded: {} bytes of {MAX_SUMMARY_BYTES}: {line}",
            line.len()
        );
    }

    /// An `off` document reads nothing, so every reading prints `unavailable` —
    /// the line never turns "not read" into a zero.
    #[test]
    fn an_off_summary_says_unavailable_and_never_zero() {
        let line = summary(
            &document(Level::Off),
            SamplerGauges {
                written: 0,
                dropped: 0,
            },
        );
        assert!(line.contains("level=off"), "{line}");
        for needle in [
            "pid=unavailable",
            "rss_bytes=unavailable",
            "heap_in_use_bytes=unavailable",
            "heap_tracked_live_bytes=unavailable",
            "heap_tracked_peak_bytes=unavailable",
            "parse_cache_entries=unavailable",
            "parse_cache_bytes=unavailable",
            "requests_pending=unavailable",
            "requests_running=unavailable",
        ] {
            assert!(line.contains(needle), "{needle} missing from {line}");
        }
        // The sampler's own gauges are counters, not readings: `samples_written=0`
        // is a true zero, not a stand-in for "nobody looked". The reading fields
        // above are the ones that must say `unavailable`.
        assert!(line.contains("samples_written=0"), "{line}");
        assert!(line.contains("samples_dropped=0"), "{line}");
    }

    /// A `basic` document reports RSS and the cache but not the heap readings,
    /// so those print `unavailable` there: the separation is visible per level.
    #[test]
    fn a_basic_summary_separates_rss_from_the_allocator_readings() {
        let line = summary(
            &document(Level::Basic),
            SamplerGauges {
                written: 1,
                dropped: 0,
            },
        );
        assert!(line.contains("rss_bytes=10485760"), "{line}");
        assert!(line.contains("heap_in_use_bytes=unavailable"), "{line}");
        assert!(
            line.contains("heap_tracked_live_bytes=unavailable"),
            "{line}"
        );
        assert!(
            line.contains("heap_tracked_peak_bytes=unavailable"),
            "{line}"
        );
    }

    #[test]
    fn every_level_stays_within_the_bound() {
        for level in [Level::Off, Level::Basic, Level::Detailed, Level::Deep] {
            let line = summary(
                &document(level),
                SamplerGauges {
                    written: u64::MAX,
                    dropped: u64::MAX,
                },
            );
            assert!(
                line.len() <= MAX_SUMMARY_BYTES,
                "{level:?}: {} bytes: {line}",
                line.len()
            );
        }
    }
}
