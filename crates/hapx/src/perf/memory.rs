// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The memory readings one sample carries.
//!
//! Three quantities are recorded side by side and none of them is a substitute
//! for another:
//!
//! * **resident set** — what the operating system says the whole `hapx` process
//!   has resident. It is read through the same platform seam
//!   `hapx serve lsp --experimental` installs
//!   ([`PlatformProcessReader`](crate::lsp::process_memory::PlatformProcessReader)):
//!   `proc_pidinfo(PROC_PIDTASKINFO)` on macOS, `/proc/self/statm` on Linux and
//!   `K32GetProcessMemoryInfo` on Windows. No `ps`, `top`, `vm_stat`, `tasklist`,
//!   shell or helper process is started.
//! * **counted live bytes / counted high-water** — the accounting the binary's
//!   registered [`CountingAllocator`](crate::alloc::CountingAllocator) feeds
//!   ([`arkts_lsp::metrics::alloc::PROCESS`]). The reading is a sum of request
//!   sizes: it omits allocator headers, size-class rounding and anything
//!   allocated outside the Rust global allocator, so it is **not** RSS and it is
//!   **not** an allocation-callstack or leak conclusion. The peak is a
//!   process-lifetime high-water mark, never this run's peak.
//! * **the OS lifetime high-water** — `getrusage(RUSAGE_SELF).ru_maxrss`, which
//!   includes everything before the capture started. Recording it next to the
//!   observed peak is what lets a reader tell "this run reached X" from "this
//!   process has been at least Y since it started".
//!
//! A reading that could not be taken is `Err`/`None` with its reason, never a
//! `0`; the report says which source was unavailable instead of implying a
//! measurement. The sampler interval and the sample cap are compile-time
//! constants of this slice — no new CLI knob — and the manifest records both.

use std::time::Duration;

use arkts_lsp::metrics::alloc::PROCESS;

/// How often the sampler thread reads the memory sources.
pub(crate) const SAMPLE_INTERVAL: Duration = Duration::from_millis(50);

/// The most samples one report holds (60 minutes at [`SAMPLE_INTERVAL`]).
///
/// The buffer is bounded so a long-lived process (an LSP session) cannot grow
/// the report without limit; samples past the cap are dropped and counted, and
/// the drop count is in the manifest.
pub(crate) const MAX_SAMPLES: usize = 72_000;

/// One memory observation on the monotonic timeline.
#[derive(Clone, Debug)]
pub(crate) struct Sample {
    /// Milliseconds since the capture started.
    pub(crate) elapsed_ms: u64,
    pub(crate) rss_bytes: Option<u64>,
    pub(crate) counted_live_bytes: Option<u64>,
    pub(crate) counted_peak_bytes: Option<u64>,
}

/// The resident-set source, for the manifest.
pub(crate) const RSS_SOURCE: &str = arkts_lsp::metrics::proc::RSS_SOURCE;

/// The counted-heap source, for the manifest.
pub(crate) const COUNTED_SOURCE: &str = arkts_lsp::metrics::alloc::TRACKED_LIVE_SOURCE;

/// The OS lifetime high-water source, for the manifest.
pub(crate) const SYSTEM_PEAK_SOURCE: &str = "getrusage(RUSAGE_SELF).ru_maxrss on macOS/Linux (macOS bytes, Linux KiB converted to bytes) and K32GetProcessMemoryInfo(PROCESS_MEMORY_COUNTERS).PeakWorkingSetSize on Windows: the operating system's high-water resident set for the whole process lifetime, including everything before this capture started";

/// Read the current resident set in bytes.
pub(crate) fn rss_bytes() -> Result<u64, String> {
    use arkts_lsp::metrics::proc::ProcessReader as _;
    crate::lsp::process_memory::PlatformProcessReader.rss_bytes()
}

/// Read the counted live total and the process-lifetime counted peak.
pub(crate) fn counted_heap() -> (Option<u64>, Option<u64>) {
    (PROCESS.live_bytes(), PROCESS.peak_bytes())
}

/// The OS's process-lifetime resident high-water mark.
#[cfg(unix)]
pub(crate) fn system_peak_rss_bytes() -> Result<u64, String> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` is valid writable storage for one `libc::rusage`, and
    // `RUSAGE_SELF` names this process. `getrusage` writes only that struct and
    // returns 0 on success; a non-zero return is checked before the struct is read.
    let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if status != 0 {
        return Err(format!(
            "getrusage(RUSAGE_SELF) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: a zero return means the whole struct was written.
    let usage = unsafe { usage.assume_init() };
    let raw =
        u64::try_from(usage.ru_maxrss).map_err(|_| "ru_maxrss did not fit in u64".to_owned())?;
    // Darwin reports bytes; every other Unix this builds for reports KiB.
    #[cfg(target_os = "macos")]
    {
        Ok(raw)
    }
    #[cfg(not(target_os = "macos"))]
    {
        raw.checked_mul(1024)
            .ok_or_else(|| "ru_maxrss in KiB overflowed a byte count".to_owned())
    }
}

/// Windows reports the lifetime working-set peak in the same snapshot as RSS.
#[cfg(target_os = "windows")]
pub(crate) fn system_peak_rss_bytes() -> Result<u64, String> {
    crate::lsp::process_memory::process_memory_counters()
        .map(|counters| counters.PeakWorkingSetSize as u64)
}

/// Targets without a native process-memory call refuse instead of guessing.
#[cfg(not(any(unix, target_os = "windows")))]
pub(crate) fn system_peak_rss_bytes() -> Result<u64, String> {
    Err(format!(
        "the process lifetime resident high-water has no native reader on this target \
         ({SYSTEM_PEAK_SOURCE})"
    ))
}

/// Why the resident-set reading is unavailable on this platform.
///
/// The macOS/Linux/Windows readers are compiled for their platform; anything
/// else says so, and the report repeats the reason.
pub(crate) const UNSUPPORTED_PLATFORM_REASON: &str = "memory sampling is implemented for macOS, Linux and Windows in this release: macOS proc_pidinfo(PROC_PIDTASKINFO), Linux /proc/self/statm and Windows K32GetProcessMemoryInfo; other targets report memory unsupported and refuse the capture before running the command";

#[cfg(test)]
mod tests {
    use super::*;

    /// The bounds are compile-time facts, so they are asserted at compile time:
    /// a cap of zero or a table larger than the ZIP format's single-entry limit
    /// must fail the build, not a test run.
    const _: () = {
        assert!(SAMPLE_INTERVAL.as_millis() >= 10);
        assert!(MAX_SAMPLES > 0);
        // At the widest row this writer can emit, the series stays inside the
        // 4 GiB a ZIP entry without ZIP64 can hold.
        assert!(MAX_SAMPLES * 96 < 4 * 1024 * 1024 * 1024);
    };

    #[test]
    fn the_sample_interval_is_a_measurable_window() {
        assert_eq!(SAMPLE_INTERVAL, Duration::from_millis(50));
    }

    #[test]
    fn a_reading_is_either_a_number_or_a_reason() {
        match rss_bytes() {
            Ok(bytes) => assert!(bytes >= 4096, "rss {bytes} is implausibly small"),
            Err(reason) => assert!(!reason.is_empty(), "a refusal carries its reason"),
        }
        match system_peak_rss_bytes() {
            Ok(bytes) => assert!(bytes >= 4096, "peak {bytes} is implausibly small"),
            Err(reason) => assert!(!reason.is_empty(), "a refusal carries its reason"),
        }
    }

    #[test]
    fn the_counted_heap_is_this_processes() {
        // The allocator is registered by the binary, not by this test library
        // target, so the reading may legitimately be `None` here; when it is a
        // number it must be coherent (live <= peak).
        let (live, peak) = counted_heap();
        if let (Some(live), Some(peak)) = (live, peak) {
            assert!(live <= peak, "live {live} exceeds its own peak {peak}");
        }
    }
}
