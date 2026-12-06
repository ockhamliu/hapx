//! Process-scope measurements, read through a seam the host binary installs.
//!
//!  forbids a subprocess for any of this: no `ps`, `top`, `vm_stat`,
//! `tasklist`, no shell, no helper binary. Every reading is one library call
//! into the platform's own introspection —
//!
//! * macOS resident size: `proc_pidinfo(PROC_PIDTASKINFO)`, reading
//!   `pti_resident_size`;
//! * macOS allocator in-use bytes: `malloc_zone_statistics(malloc_default_zone(),
//!   ...)`, reading `size_in_use` — the allocator's **own** statistics, so no
//!   global allocator wrapper is registered and no allocation path gains a
//!   branch;
//! * Linux resident size, standard reader: the `VmRSS:` line of
//!   `/proc/self/status`, which the kernel already reports in KiB — no page-size
//!   assumption enters this path; the host binary may instead multiply
//!   `/proc/self/statm`'s resident page count by its runtime
//!   `sysconf(_SC_PAGESIZE)`;
//! * Windows resident size: `K32GetProcessMemoryInfo`, reading
//!   `PROCESS_MEMORY_COUNTERS.WorkingSetSize`;
//! * Linux allocator in-use bytes: `mallinfo2().uordblks`.
//!
//! # Why the platform calls live behind [`ProcessReader`]
//!
//! Those platform calls are foreign functions, and this crate's structural
//! guard admits no foreign call in its production sources. The reading is a
//! **process-boundary** concern, exactly like the global allocator registration
//!  rules on: the platform calls belong to the final `hapx` binary,
//! which already owns process-level FFI, and this crate owns the contract, the
//! level table and the seam. `hapx serve lsp --experimental` installs its
//! platform reader through
//! [`ServerConfig::with_process_reader`](crate::ServerConfig::with_process_reader).
//!
//! [`StdProcessReader`] is the library's default and uses only the standard
//! library: on Linux it reads the `VmRSS:` line of `/proc/self/status`, and it
//! reports the other readings `unavailable` with a reason naming what would
//! provide them. Nothing here ever reports a `0` for a reading it did not take.
//!
//! # What "process RSS" includes
//!
//! The reading is the whole hapx process: startup discovery, toolchain reads,
//! the project preload, every other subsystem. It does **not** isolate the
//! language server's own objects, and the contract's `scope` field says so on
//! every document. The business-object sections
//! ([`VfsMetrics`](crate::metrics::VfsMetrics),
//! [`ParseCacheMetrics`](crate::metrics::ParseCacheMetrics), ...) are the ones
//! that describe the language server's objects.

use std::sync::Arc;

/// A source of process-scope readings for the metrics contract.
///
/// Implemented by the library's [`StdProcessReader`] and by the host binary's
/// platform reader. Every method returns a `Result` rather than an `Option`
/// because the *reason* a reading is unavailable is part of the contract: it
/// becomes the metric's `reason` in the document.
pub trait ProcessReader: Send + Sync + std::fmt::Debug {
    /// The process id.
    fn pid(&self) -> u32;

    /// Resident set size in bytes, or the reason it could not be read.
    fn rss_bytes(&self) -> Result<u64, String>;

    /// The allocator's in-use bytes, or the reason they could not be read.
    fn heap_in_use_bytes(&self) -> Result<u64, String>;
}

/// The library's default reader: standard library only.
///
/// Linux reads the `VmRSS:` line of `/proc/self/status`; every other platform
/// reports the reading unavailable, naming the host binary that can provide it.
/// The allocator's own statistics are libc calls on both supported platforms,
/// so this reader never provides them.
#[derive(Debug, Default, Clone, Copy)]
pub struct StdProcessReader;

/// The process-shared default reader, so a session that installed none does not
/// allocate one per snapshot.
pub static STD_PROCESS_READER: StdProcessReader = StdProcessReader;

impl ProcessReader for StdProcessReader {
    fn pid(&self) -> u32 {
        std::process::id()
    }

    fn rss_bytes(&self) -> Result<u64, String> {
        std_rss_bytes()
    }

    fn heap_in_use_bytes(&self) -> Result<u64, String> {
        Err(format!(
            "the allocator's own statistics are a platform call ({HEAP_IN_USE_SOURCE}); a host \
             binary installs a reader that provides them"
        ))
    }
}

/// An owned reader handle for a [`ServerConfig`](crate::ServerConfig).
///
/// `PartialEq` compares identity, not a reading: two sessions are equal when
/// they were configured with the same reader, and a snapshot is never part of a
/// configuration's equality.
#[derive(Clone)]
pub struct ProcessReaderHandle(Arc<dyn ProcessReader>);

impl ProcessReaderHandle {
    /// Wrap `reader` for a session configuration.
    pub fn new(reader: Arc<dyn ProcessReader>) -> ProcessReaderHandle {
        ProcessReaderHandle(reader)
    }

    /// The reader itself.
    pub fn reader(&self) -> &dyn ProcessReader {
        self.0.as_ref()
    }
}

impl std::fmt::Debug for ProcessReaderHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ProcessReader")
    }
}

impl PartialEq for ProcessReaderHandle {
    fn eq(&self, other: &ProcessReaderHandle) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ProcessReaderHandle {}

/// The canonical `source` string for the pid reading.
///
/// Defined in this module rather than at the call site so the one place that
/// spells the standard library's process-id path is the one that takes the
/// reading (the impurity guard records this file as a measurement boundary; see
/// `tests/project/loader_inputs.rs`).
pub const PID_SOURCE: &str = "std::process::id";

/// The canonical `source` string for the resident-size reading.
///
/// One string for both readers: a document must not claim a Mach call on a
/// Linux session or a `/proc` read on macOS, so the string names the reading
/// and both platforms' implementations of it.
pub const RSS_SOURCE: &str = "resident size: macOS proc_pidinfo(PROC_PIDTASKINFO).pti_resident_size; Linux /proc/self/status VmRSS (KiB) or /proc/self/statm field 2 * _SC_PAGESIZE; Windows K32GetProcessMemoryInfo(PROCESS_MEMORY_COUNTERS).WorkingSetSize";

/// The canonical `source` string for the allocator reading.
pub const HEAP_IN_USE_SOURCE: &str = "allocator in-use bytes: macOS malloc_zone_statistics(malloc_default_zone()).size_in_use; Linux mallinfo2().uordblks";

/// The standard library's resident-size reading.
fn std_rss_bytes() -> Result<u64, String> {
    #[cfg(target_os = "linux")]
    {
        linux_rss_from_status()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(format!(
            "resident size ({RSS_SOURCE}) is a platform call on this operating system; a host \
             binary installs a reader that provides it"
        ))
    }
}

/// Linux: the `VmRSS:` line of `/proc/self/status`, in KiB as the kernel
/// reports it.
///
/// The kernel has already converted its page count, so this path never guesses a
/// page size (a 16 KiB or 64 KiB-page kernel is read correctly by construction).
/// A failed read is an `Err`, never a guessed or truncated number.
#[cfg(target_os = "linux")]
fn linux_rss_from_status() -> Result<u64, String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|error| format!("reading /proc/self/status failed: {error}"))?;
    parse_vm_rss(&status)
}

/// The `VmRSS:` field of `/proc/self/status`, in bytes.
///
/// Pure and compiled for tests on every platform: the line lookup, the `kB` unit
/// check, the numeric parse and the KiB-to-byte overflow are pinned by unit
/// tests even where the Linux reader itself is not built. A missing line, a
/// missing or non-numeric value, a unit other than `kB` and a `u64` overflow are
/// all *no trustworthy reading* — an `Err`, never a guessed or truncated number.
#[cfg(any(target_os = "linux", test))]
fn parse_vm_rss(status: &str) -> Result<u64, String> {
    let line = status
        .lines()
        .find(|line| line.starts_with("VmRSS:"))
        .ok_or_else(|| "/proc/self/status had no VmRSS line".to_owned())?;
    let mut fields = line.split_whitespace();
    let _label = fields.next();
    let kib: u64 = fields
        .next()
        .ok_or_else(|| "/proc/self/status VmRSS had no value".to_owned())?
        .parse()
        .map_err(|error| format!("/proc/self/status VmRSS was not a number: {error}"))?;
    match fields.next() {
        Some("kB") => {}
        unit => {
            return Err(format!(
                "/proc/self/status VmRSS had unit {unit:?}, expected kB"
            ));
        }
    }
    kib.checked_mul(1024)
        .ok_or_else(|| format!("{kib} KiB of resident memory overflowed u64"))
}

/// Resident bytes from a `/proc/self/statm` page count and a page size.
///
/// Pure and platform-independent, so the arithmetic is pinned on every
/// platform's test run: a zero page size (a failed query) and a product that
/// does not fit in `u64` are both *no trustworthy reading* — an `Err`, never a
/// guessed, truncated or zero value.
///
/// The page size must be the **runtime** one: common ARM64 kernels use 16 KiB or
/// 64 KiB pages, and assuming 4 KiB would under-report the reading by that
/// factor. The host binary's `/proc/self/statm` reader asks the kernel with
/// `sysconf(_SC_PAGESIZE)`; the standard reader does not use this helper because
/// `/proc/self/status` already reports `VmRSS` in KiB.
pub fn rss_bytes_from_pages(pages: u64, page_size: u64) -> Result<u64, String> {
    if page_size == 0 {
        return Err(
            "the page size was zero, so the resident page count has no byte reading".to_owned(),
        );
    }
    pages
        .checked_mul(page_size)
        .ok_or_else(|| format!("{pages} resident pages * {page_size} bytes overflowed u64"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_standard_reader_reports_this_process() {
        assert_eq!(STD_PROCESS_READER.pid(), std::process::id());
        assert_ne!(STD_PROCESS_READER.pid(), 0);

        match STD_PROCESS_READER.rss_bytes() {
            Ok(bytes) => {
                assert!(bytes >= 4096, "rss {bytes} is implausibly small");
                assert!(
                    bytes < 64 * 1024 * 1024 * 1024,
                    "rss {bytes} is implausible"
                );
            }
            Err(reason) => {
                // Only a platform without a standard-library reading may fail,
                // and it must say what would provide one.
                #[cfg(target_os = "linux")]
                panic!("Linux has a standard-library reading: {reason}");
                #[cfg(not(target_os = "linux"))]
                assert!(reason.contains("host binary installs a reader"), "{reason}");
            }
        }

        // The allocator reading is a libc call on every supported platform, so
        // the standard reader never provides it — and says so rather than
        // returning zero.
        let heap = STD_PROCESS_READER.heap_in_use_bytes();
        assert!(
            heap.is_err(),
            "the standard reader provides no heap reading"
        );
        assert!(
            heap.unwrap_err().contains("platform call"),
            "the refusal names what would provide the reading"
        );
    }

    #[test]
    fn a_reader_handle_compares_identity_not_content() {
        let first = ProcessReaderHandle::new(Arc::new(StdProcessReader));
        let second = ProcessReaderHandle::new(Arc::new(StdProcessReader));
        assert_ne!(first, second, "two handles are two readers");
        assert_eq!(first.clone(), first, "a clone is the same reader");
        assert!(format!("{first:?}").contains("ProcessReader"));
    }

    /// The `VmRSS` parser is pure, so its success and every refusal are pinned on
    /// every platform, not only on the Linux job that builds its reader.
    #[test]
    fn the_vm_rss_parser_reads_kib_and_refuses_anything_else() {
        assert_eq!(
            parse_vm_rss("Name:\thapx\nVmRSS:\t  1234 kB\n"),
            Ok(1_263_616),
            "a well-formed VmRSS line is KiB converted to bytes"
        );
        assert!(
            parse_vm_rss("Name:\thapx\n")
                .unwrap_err()
                .contains("no VmRSS line"),
            "a status without the field has no reading"
        );
        assert!(
            parse_vm_rss("VmRSS:\n").unwrap_err().contains("no value"),
            "a field without a number has no reading"
        );
        assert!(
            parse_vm_rss("VmRSS:\t 12 MB\n")
                .unwrap_err()
                .contains("expected kB"),
            "an unexpected unit is refused instead of being treated as KiB"
        );
        assert!(
            parse_vm_rss("VmRSS:\t twelve kB\n")
                .unwrap_err()
                .contains("not a number"),
            "a non-numeric value has no reading"
        );
        let overflowing_kib = u64::MAX / 1024 + 1;
        assert!(
            parse_vm_rss(&format!("VmRSS:\t {overflowing_kib} kB\n"))
                .unwrap_err()
                .contains("overflowed u64"),
            "a KiB value whose byte count does not fit is refused"
        );
    }

    /// Linux-only: the standard reader takes a real kernel reading instead of
    /// reporting the unavailable skip. `VmRSS` is already in KiB, so a live test
    /// process must report a positive byte count without any page-size guess.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_standard_reader_returns_positive_bytes() {
        let bytes = STD_PROCESS_READER
            .rss_bytes()
            .expect("Linux reads /proc/self/status VmRSS without a platform call");
        assert!(
            bytes > 0,
            "VmRSS must be a positive byte count, got {bytes}"
        );
    }

    /// The host binary's Linux reading is `/proc/self/statm`'s page count times
    /// the **runtime** page size, so the same page count must yield different
    /// byte counts on 4 KiB, 16 KiB and 64 KiB kernels. A hard-coded 4 KiB would
    /// under-report the last two by 4x and 16x.
    #[test]
    fn the_rss_conversion_uses_the_runtime_page_size() {
        assert_eq!(rss_bytes_from_pages(3, 4 * 1024), Ok(12_288));
        assert_eq!(rss_bytes_from_pages(3, 16 * 1024), Ok(49_152));
        assert_eq!(rss_bytes_from_pages(3, 64 * 1024), Ok(196_608));
    }

    /// A failed page-size query and a product that does not fit in `u64` are
    /// both "no reading": an `Err`, never a guessed or truncated number.
    #[test]
    fn the_rss_conversion_refuses_a_failed_query_and_an_overflow() {
        assert!(
            rss_bytes_from_pages(64, 0).is_err(),
            "a failed page-size query must be an error, not a guessed page size"
        );
        let largest_page_count = u64::MAX / 4096;
        assert_eq!(
            rss_bytes_from_pages(largest_page_count, 4096),
            Ok(largest_page_count * 4096),
            "the largest page count whose byte reading still fits is reported"
        );
        assert!(
            rss_bytes_from_pages(largest_page_count + 1, 4096).is_err(),
            "one page past that overflows, so there is no trustworthy reading"
        );
    }

    #[test]
    fn the_sources_name_both_platforms_implementations() {
        assert!(RSS_SOURCE.contains("proc_pidinfo"), "{RSS_SOURCE}");
        assert!(RSS_SOURCE.contains("/proc/self/status"), "{RSS_SOURCE}");
        assert!(RSS_SOURCE.contains("VmRSS"), "{RSS_SOURCE}");
        assert!(RSS_SOURCE.contains("/proc/self/statm"), "{RSS_SOURCE}");
        assert!(
            RSS_SOURCE.contains("K32GetProcessMemoryInfo"),
            "{RSS_SOURCE}"
        );
        assert!(RSS_SOURCE.contains("WorkingSetSize"), "{RSS_SOURCE}");
        assert!(HEAP_IN_USE_SOURCE.contains("malloc_zone_statistics"));
        assert!(HEAP_IN_USE_SOURCE.contains("mallinfo2"));
    }
}
