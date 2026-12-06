//! The platform process reader `hapx serve lsp --experimental` installs.
//!
//! The runtime memory-metrics contract lives in `arkts_lsp::metrics` and its
//! process readings come through the [`ProcessReader`] seam. The calls those
//! readings need are foreign functions, and `arkts-lsp`'s structural guard
//! forbids `unsafe` in that crate's production sources — so the platform half
//! lives here, in the final binary, exactly as rules for a global
//! allocator registration. Nothing else in hapx calls this module.
//!
//! Every reading is a library call into the platform's own introspection; no
//! `ps`, `top`, `vm_stat`, `tasklist`, shell or helper process is ever started:
//!
//! * macOS resident size: `proc_pidinfo(PROC_PIDTASKINFO).pti_resident_size`;
//! * macOS allocator in-use bytes:
//!   `malloc_zone_statistics(malloc_default_zone()).size_in_use` — the
//!   allocator's **own** statistics, so no global allocator wrapper is
//!   registered and no allocation path gains a branch;
//! * Linux resident size: `/proc/self/statm`'s resident page count times the
//!   kernel's page size;
//! * Windows resident size: `K32GetProcessMemoryInfo`'s `WorkingSetSize`;
//! * Linux allocator in-use bytes: `mallinfo2().uordblks`.
//!
//! A failed call, an unsupported platform or a refused permission is an `Err`
//! carrying the reason, which the contract reports as an `unavailable` metric —
//! never as a `0`.

#[cfg(target_os = "linux")]
use arkts_lsp::metrics::proc::rss_bytes_from_pages;
// Linux reads RSS from `/proc/self/statm`, so the source phrase is only used by
// the macOS and unsupported-platform branches; importing it there keeps
// `clippy --all-targets -- -D warnings` clean on Linux.
#[cfg(not(target_os = "linux"))]
use arkts_lsp::metrics::proc::RSS_SOURCE;
use arkts_lsp::metrics::proc::{HEAP_IN_USE_SOURCE, ProcessReader};

/// The production reader for the platform this binary was built for.
#[derive(Debug, Default, Clone, Copy)]
pub struct PlatformProcessReader;

impl ProcessReader for PlatformProcessReader {
    fn pid(&self) -> u32 {
        std::process::id()
    }

    fn rss_bytes(&self) -> Result<u64, String> {
        platform_rss_bytes()
    }

    fn heap_in_use_bytes(&self) -> Result<u64, String> {
        platform_heap_in_use_bytes()
    }
}

#[cfg(target_os = "macos")]
fn platform_rss_bytes() -> Result<u64, String> {
    use std::mem::MaybeUninit;
    use std::os::raw::c_void;

    let mut info = MaybeUninit::<libc::proc_taskinfo>::uninit();
    // SAFETY: `info` points at enough writable storage for one `proc_taskinfo`,
    // and the size passed to `proc_pidinfo` is exactly that storage's size. The
    // call only writes that buffer, and its return value is checked against the
    // same size before the buffer is assumed initialized.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::c_int::try_from(std::process::id()).unwrap_or(libc::c_int::MAX),
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast::<c_void>(),
            libc::c_int::try_from(std::mem::size_of::<libc::proc_taskinfo>())
                .unwrap_or(libc::c_int::MAX),
        )
    };
    let expected = libc::c_int::try_from(std::mem::size_of::<libc::proc_taskinfo>())
        .unwrap_or(libc::c_int::MAX);
    if written != expected {
        return Err(format!(
            "proc_pidinfo(PROC_PIDTASKINFO) returned {written} bytes, expected {expected} \
             ({RSS_SOURCE})"
        ));
    }
    // SAFETY: the return value above proved the call wrote the whole struct.
    let info = unsafe { info.assume_init() };
    Ok(info.pti_resident_size)
}

#[cfg(target_os = "linux")]
fn platform_rss_bytes() -> Result<u64, String> {
    let statm = std::fs::read_to_string("/proc/self/statm")
        .map_err(|error| format!("reading /proc/self/statm failed: {error}"))?;
    let resident_pages: u64 = statm
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| "/proc/self/statm had no resident field".to_owned())?
        .parse()
        .map_err(|error| format!("/proc/self/statm resident field was not a number: {error}"))?;
    rss_bytes_from_pages(resident_pages, runtime_page_size()?)
}

#[cfg(target_os = "windows")]
fn platform_rss_bytes() -> Result<u64, String> {
    process_memory_counters().map(|counters| counters.WorkingSetSize as u64)
}

/// One Windows process-memory snapshot, shared by the live and lifetime-peak readings.
#[cfg(target_os = "windows")]
pub(crate) fn process_memory_counters()
-> Result<windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS, String> {
    use std::mem::MaybeUninit;
    use windows_sys::Win32::System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::GetCurrentProcess,
    };

    let mut counters = MaybeUninit::<PROCESS_MEMORY_COUNTERS>::zeroed();
    let size = u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS>())
        .map_err(|_| "PROCESS_MEMORY_COUNTERS size exceeded u32".to_owned())?;
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for this process, and
    // `counters` is writable storage for the exact structure size passed to the API.
    let succeeded =
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), counters.as_mut_ptr(), size) };
    if succeeded == 0 {
        return Err(format!(
            "K32GetProcessMemoryInfo failed: {} ({RSS_SOURCE})",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: a non-zero result means the API initialized the whole structure.
    Ok(unsafe { counters.assume_init() })
}

/// The kernel's page size in bytes, from `sysconf(_SC_PAGESIZE)`.
///
/// `/proc/self/statm` reports resident **pages**, and the Linux page size is not
/// a constant: common ARM64 configurations use 16 KiB or 64 KiB pages, and
/// assuming 4 KiB would under-report the reading by that factor. A failed query
/// (`-1`, or a non-positive value) is an `Err` — never a guessed page size.
#[cfg(target_os = "linux")]
fn runtime_page_size() -> Result<u64, String> {
    // SAFETY: `sysconf` with a valid name is a pure query of a process-global
    // constant. It borrows no memory and writes none; on failure it returns -1
    // with errno set and touches nothing we own.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return Err(format!(
            "sysconf(_SC_PAGESIZE) returned {page_size}, so the resident page count has no byte \
             reading"
        ));
    }
    u64::try_from(page_size)
        .map_err(|_| format!("sysconf(_SC_PAGESIZE) returned {page_size}, which does not fit u64"))
}

#[cfg(target_os = "macos")]
fn platform_heap_in_use_bytes() -> Result<u64, String> {
    use std::mem::MaybeUninit;

    let mut stats = MaybeUninit::<libc::malloc_statistics_t>::uninit();
    // SAFETY: `malloc_default_zone()` returns the process's default zone (a
    // valid handle for the process's life), and `stats` is a valid writable
    // `malloc_statistics_t`. The call fills the struct before it returns; there
    // is no failure signal to check and no padding-sensitive invariant.
    let size_in_use = unsafe {
        libc::malloc_zone_statistics(libc::malloc_default_zone(), stats.as_mut_ptr());
        stats.assume_init().size_in_use
    };
    u64::try_from(size_in_use)
        .map_err(|_| format!("{HEAP_IN_USE_SOURCE}: size_in_use exceeded u64"))
}

#[cfg(target_os = "linux")]
fn platform_heap_in_use_bytes() -> Result<u64, String> {
    // SAFETY: `mallinfo2` reads glibc's own bookkeeping and returns it by value;
    // it touches no caller memory.
    let info = unsafe { libc::mallinfo2() };
    u64::try_from(info.uordblks).map_err(|_| format!("{HEAP_IN_USE_SOURCE}: uordblks exceeded u64"))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn platform_rss_bytes() -> Result<u64, String> {
    Err(format!(
        "resident size is only read on macOS, Linux and Windows ({RSS_SOURCE})"
    ))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn platform_heap_in_use_bytes() -> Result<u64, String> {
    Err(format!(
        "allocator statistics are only read on macOS and Linux ({HEAP_IN_USE_SOURCE})"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// The platform reading's per-call cost, printed for the report.
    ///
    /// Repeated measurement — a wall-clock number is a report figure, not a
    /// gate — with one generous sanity bound so a call that suddenly blocks for
    /// a second is caught. Run with `--nocapture` to read the two medians.
    ///
    /// This is the number `basic` adds to a periodic sample once `hapx` installs
    /// this reader: one RSS call. `detailed` adds one allocator call on top.
    #[test]
    fn the_platform_reading_cost_is_reported() {
        const REPEATS: usize = 200;
        let reader = PlatformProcessReader;
        let measure = |reading: &dyn Fn() -> Result<u64, String>| {
            let mut samples = Vec::with_capacity(REPEATS);
            for _ in 0..REPEATS {
                let started = Instant::now();
                let _ = reading();
                samples.push(started.elapsed());
            }
            samples.sort_unstable();
            (samples[REPEATS / 2], samples[REPEATS * 95 / 100])
        };
        if cfg!(any(
            target_os = "macos",
            target_os = "linux",
            target_os = "windows"
        )) {
            let (rss_median, rss_p95) = measure(&|| reader.rss_bytes());
            let (heap_median, heap_p95) = measure(&|| reader.heap_in_use_bytes());
            println!("platform rss_bytes:  median {rss_median:?} p95 {rss_p95:?}");
            println!("platform heap_in_use_bytes: median {heap_median:?} p95 {heap_p95:?}");
            assert!(rss_median < Duration::from_millis(1), "{rss_median:?}");
            assert!(heap_median < Duration::from_millis(1), "{heap_median:?}");
        }
    }

    #[test]
    fn the_platform_reader_reports_this_process() {
        let reader = PlatformProcessReader;
        assert_eq!(reader.pid(), std::process::id());
        assert_ne!(reader.pid(), 0);
    }

    #[test]
    fn a_running_process_has_a_plausible_rss() {
        let reader = PlatformProcessReader;
        match reader.rss_bytes() {
            Ok(bytes) => {
                // A running test binary always holds at least a few pages.
                assert!(bytes >= 4096, "rss {bytes} is implausibly small");
                // 64 GiB is beyond any machine this test runs on; a larger
                // reading would mean the units or the field index is wrong.
                assert!(
                    bytes < 64 * 1024 * 1024 * 1024,
                    "rss {bytes} is implausible"
                );
            }
            Err(reason) => {
                // Only an unsupported platform may fail, and it must say so
                // rather than answering zero.
                #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
                panic!("a supported platform failed to read RSS: {reason}");
                #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
                assert!(
                    reason.contains("only read on macOS, Linux and Windows"),
                    "{reason}"
                );
            }
        }
    }

    #[test]
    fn a_running_process_has_a_plausible_heap_in_use() {
        let reader = PlatformProcessReader;
        match reader.heap_in_use_bytes() {
            Ok(bytes) => assert!(bytes > 0, "a running test binary holds heap"),
            Err(reason) => assert!(!reason.is_empty(), "a refusal carries its reason"),
        }
    }
}
