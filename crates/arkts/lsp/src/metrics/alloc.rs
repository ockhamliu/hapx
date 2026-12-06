//! The production counting-allocator accounting.
//!
//! # What this counts, and what it is not
//!
//! Three heap-shaped quantities are reported side by side and are never added
//! together or substituted for one another:
//!
//! * **resident set** ([`crate::metrics::proc::ProcessReader::rss_bytes`]) — what
//!   the operating system says the whole process has resident, including mapped
//!   file pages and allocator overhead;
//! * **allocator in-use bytes**
//!   ([`crate::metrics::proc::ProcessReader::heap_in_use_bytes`]) — the
//!   platform allocator's *own* statistics (`malloc_zone_statistics` on macOS,
//!   `mallinfo2` on Linux), available only where that allocator exposes them;
//! * **counted live bytes** ([`Accounting::live_bytes`], and their
//!   process-lifetime high-water mark in [`Accounting::peak_bytes`]) — the sum of
//!   the sizes of the allocations this process made through the counting
//!   global allocator the final binary registered.
//!
//! The counted reading is the only one that is a *sum of request sizes*: it
//! omits allocator headers, size-class rounding, mapped pages and anything
//! allocated outside the Rust global allocator, and it can therefore be smaller
//! than both of the others. It is not a live-heap reading of "all memory" and
//! must not be reported as one.
//!
//! # A library can own the counters but not the registration
//!
//! The counters are ordinary statics, so they live here, in production code, and
//! every consumer reads the same numbers. The `#[global_allocator]` **registration**
//! cannot live in this crate: the process-boundary rule from puts it
//! in the final `hapx` binary, and this crate's structural guard admits no
//! `GlobalAlloc` implementation in its production sources (that trait cannot be
//! implemented from the crate's safe-only sources; `crates/hapx/src/alloc.rs`
//! holds the one that can). The binary therefore registers a thin wrapper whose
//! only job is to forward to [`System`](std::alloc::System) and call
//! [`Accounting::grow`] / [`Accounting::shrink`], and `crates/hapx/src/main.rs`
//! installs it as the process's one `#[global_allocator]`. The accounting — the
//! counters, the peak policy and the availability rule — has exactly one
//! implementation, here.
//!
//! # The callback rules
//!
//! [`Accounting::grow`] and [`Accounting::shrink`] run on **every allocation and
//! deallocation in the process**, so they do what requires of that
//! path and nothing else: relaxed atomic operations only. They never log, never
//! format, never allocate, never take a lock and never touch a business answer.
//!
//! # Accounting policy: process start, no reset, no fabricated zero
//!
//! * The counters start at **process start**, not at "sampling enabled". The
//!   registration is compile-time and the statics are zero-initialized before
//!   `main`, so an allocation the Rust runtime made while parsing arguments, or
//!   before any session existed, is counted, and the release of an object
//!   allocated before sampling was switched on still decrements the same
//!   counter. There is no enable-time baseline to subtract from zero and no
//!   window in which a release is missed.
//! * Nothing in a session resets the counters or the peak. [`Accounting::reset_peak_window`]
//!   exists for measurement harnesses that open their own window (the
//!   completion-scale report); no production path calls it, so a session's
//!   `peak_bytes` is a **process-lifetime** high-water mark.
//! * The peak is **process-global**. It is raised by concurrent work as much as
//!   by the request that happened to be running, so it is never "the peak of one
//!   request"; isolating a single request needs a measurement window, not this
//!   counter.
//! * A process that registered **no** counting allocator reports `None` from
//!   [`Accounting::live_bytes`] and [`Accounting::peak_bytes`], and the metrics
//!   contract turns that into `unavailable` with [`NOT_REGISTERED_REASON`] — a
//!   `0` would claim a measurement that was never taken. [`PROCESS`] records
//!   that it has observed an allocation, which is exactly the registration fact:
//!   the wrapper's methods are only ever called when it is the process's global
//!   allocator.
//!
//! # The pairing invariant
//!
//! [`Accounting::shrink`] subtracts exactly the bytes [`Accounting::grow`]
//! added, because `GlobalAlloc`'s contract pairs each `dealloc`/`realloc` with
//! the `alloc` that produced the pointer. Nothing in the tree allocates through
//! [`System`](std::alloc::System) directly, so no deallocation can be recorded
//! without its allocation. A mismatched pair would show up as a wrong `live`
//! reading, never as a crash: the counter is a scalar, not an ownership record.
//!
//! The subtraction is deliberately **unguarded**. An unpaired release -- a
//! `shrink` with no allocation behind it -- would wrap the live total down past
//! zero to a huge `usize`, which is a wrong reading rather than a panic, and it
//! is a defect the trait's own contract forbids rather than a condition this
//! code must survive. A saturating `fetch_update` or a compare-and-swap would
//! make that case read as `0`/unchanged, but it would put a second locked
//! read-modify-write on **every** deallocation in the process -- the shape
//! [`crate::metrics::lifecycle`]'s guard can afford because its releases are
//! rare and this counter cannot, since it runs on every allocation and
//! deallocation. The hot path therefore pays one relaxed `fetch_sub`, and this
//! document plus `docs/verification.md` state the invariant
//! and its consequence instead of adding the guard.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The canonical `source` string for the counted live reading.
pub const TRACKED_LIVE_SOURCE: &str = "counted live bytes: sum of the sizes of allocations live through the binary's registered counting global allocator (three relaxed atomics per alloc — a live-total add, the peak maximum and the observed store — and one subtract per dealloc)";

/// The canonical `source` string for the counted peak reading.
pub const TRACKED_PEAK_SOURCE: &str = "counted live high-water: the highest the counting allocator's live total has been since process start (a relaxed atomic maximum, never reset by a session)";

/// The population the counted live reading describes.
pub const TRACKED_LIVE_SCOPE: &str =
    "process:hapx counted heap (all subsystems, every allocation through the global allocator)";

/// The population the counted peak reading describes.
///
/// The wording is the contract, not decoration: the figure is raised by
/// concurrent work, so a consumer must not read it as one request's peak.
pub const TRACKED_PEAK_SCOPE: &str = "process:hapx counted heap high-water over the whole process lifetime (all subsystems, includes concurrent work; never one request's peak)";

/// Why a counted reading is unavailable.
pub const NOT_REGISTERED_REASON: &str = "this process registered no counting global allocator, so no counted live-byte total exists; a binary that registers one (hapx does) reports it here instead of a zero";

/// Live-byte and high-water accounting fed by a registered global allocator.
///
/// The type is a plain value so a test (or a measurement harness) can own an
/// instance of its own; [`PROCESS`] is the one the `hapx` binary's registered
/// allocator feeds.
#[derive(Debug)]
pub struct Accounting {
    /// Bytes currently live.
    current: AtomicUsize,
    /// Highest [`current`](Self::current) ever observed.
    peak: AtomicUsize,
    /// Whether this account has ever been fed, which is the registration fact.
    observed: AtomicBool,
}

/// The process-wide account the `hapx` binary's registered allocator feeds.
///
/// The library never writes it: the counters only move when a binary registers
/// the counting allocator and hands its allocations to [`Accounting::grow`] and
/// [`Accounting::shrink`]. A process without such a registration therefore reads
/// `None` from it, which the contract reports as `unavailable` rather than as a
/// zero.
pub static PROCESS: Accounting = Accounting::new();

impl Accounting {
    /// A zeroed account that has observed nothing.
    pub const fn new() -> Accounting {
        Accounting {
            current: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            observed: AtomicBool::new(false),
        }
    }

    /// Record one successful allocation of `bytes`.
    ///
    /// This is the allocator callback path: relaxed atomics only — the live
    /// total's `fetch_add`, the peak's `fetch_max` and the registration
    /// `store` — no logging, no formatting, no allocation, no lock.
    pub fn grow(&self, bytes: usize) {
        let live = self
            .current
            .fetch_add(bytes, Ordering::Relaxed)
            .saturating_add(bytes);
        self.peak.fetch_max(live, Ordering::Relaxed);
        self.observed.store(true, Ordering::Relaxed);
    }

    /// Record one deallocation of `bytes`.
    ///
    /// The same callback rules as [`grow`](Self::grow), and the one relaxed
    /// atomic the release path needs. The subtraction is exact because every
    /// recorded release pairs a recorded allocation; an unpaired release would
    /// wrap the total rather than saturate, which is why the guard is left off
    /// the hot path — see the module documentation.
    pub fn shrink(&self, bytes: usize) {
        self.current.fetch_sub(bytes, Ordering::Relaxed);
    }

    /// The live-byte total, or `None` when nothing ever fed this account.
    pub fn live_bytes(&self) -> Option<u64> {
        self.observed
            .load(Ordering::Relaxed)
            .then(|| as_u64(self.current.load(Ordering::Relaxed)))
    }

    /// The process-lifetime high-water mark, or `None` when nothing ever fed
    /// this account.
    pub fn peak_bytes(&self) -> Option<u64> {
        self.observed
            .load(Ordering::Relaxed)
            .then(|| as_u64(self.peak.load(Ordering::Relaxed)))
    }

    /// Re-open the high-water window at the current live total.
    ///
    /// **For measurement harnesses only.** The completion-scale report opens one
    /// window per probe, and a window's `peak >= open` invariant needs the peak
    /// re-armed at its own baseline. No production path calls this — in
    /// particular, collecting a memory-statistics snapshot never does — so a
    /// session's [`peak_bytes`](Self::peak_bytes) stays a process-lifetime
    /// reading. It never touches the live total, so a window can neither hide a
    /// leak nor fabricate one.
    pub fn reset_peak_window(&self) {
        let live = self.current.load(Ordering::Relaxed);
        self.peak.store(live, Ordering::Relaxed);
    }
}

impl Default for Accounting {
    fn default() -> Accounting {
        Accounting::new()
    }
}

/// A `usize` reading as `u64`, saturating on a wider `usize` target.
fn as_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every test owns its account, so nothing here can make another test's
    /// [`PROCESS`] look observed. The one static the production document reads
    /// stays untouched for the whole test binary, which is what lets
    /// `metrics::collect`'s tests assert the unregistered reading deterministically.
    fn account() -> Accounting {
        Accounting::new()
    }

    #[test]
    fn an_unfed_account_is_unavailable_not_zero() {
        let account = account();
        assert_eq!(account.live_bytes(), None);
        assert_eq!(account.peak_bytes(), None);
    }

    #[test]
    fn allocations_and_releases_move_the_live_total_exactly() {
        let account = account();
        account.grow(1_000);
        assert_eq!(account.live_bytes(), Some(1_000));
        account.grow(24);
        assert_eq!(account.live_bytes(), Some(1_024));
        account.shrink(24);
        assert_eq!(account.live_bytes(), Some(1_000));
        account.shrink(1_000);
        assert_eq!(account.live_bytes(), Some(0));
        // Releasing the last byte leaves the account observed: the process did
        // register a counting allocator, it just holds nothing right now.
        assert_eq!(account.peak_bytes(), Some(1_024));
    }

    #[test]
    fn the_peak_is_the_highest_live_total_ever_seen() {
        let account = account();
        account.grow(100);
        account.grow(50);
        assert_eq!(account.live_bytes(), Some(150));
        assert_eq!(account.peak_bytes(), Some(150));
        account.shrink(150);
        // A lower live total never lowers the peak…
        assert_eq!(account.live_bytes(), Some(0));
        assert_eq!(account.peak_bytes(), Some(150));
        // …and a later, smaller high-water does not either.
        account.grow(20);
        assert_eq!(account.peak_bytes(), Some(150));
        // A later, larger one does.
        account.grow(400);
        assert_eq!(account.peak_bytes(), Some(420));
    }

    /// The window reset is the harness's own: it re-arms the peak at the current
    /// live total and never touches that total.
    #[test]
    fn a_peak_window_re_arms_without_moving_the_live_total() {
        let account = account();
        account.grow(700);
        account.reset_peak_window();
        assert_eq!(account.peak_bytes(), Some(700), "the window opens at live");
        account.shrink(700);
        account.grow(64);
        assert_eq!(account.live_bytes(), Some(64));
        assert_eq!(
            account.peak_bytes(),
            Some(700),
            "the window's peak cannot fall below its opening baseline"
        );
        assert!(
            account.peak_bytes().is_some_and(|peak| peak >= 64),
            "and never below the live total"
        );
    }

    /// A long alloc/release sequence is exact: the total returns to its baseline
    /// and never wraps into a phantom number.
    #[test]
    fn a_long_paired_sequence_returns_to_its_baseline() {
        let account = account();
        for size in [1usize, 7, 64, 4_096, 65_536] {
            for _ in 0..64 {
                account.grow(size);
                account.shrink(size);
            }
        }
        assert_eq!(account.live_bytes(), Some(0));
        assert_eq!(account.peak_bytes(), Some(65_536));
    }

    #[test]
    fn the_sources_and_scopes_state_their_own_limits() {
        assert!(TRACKED_LIVE_SOURCE.contains("sum of the sizes"));
        assert!(TRACKED_PEAK_SOURCE.contains("process start"));
        assert!(TRACKED_LIVE_SCOPE.contains("process:hapx"));
        assert!(
            TRACKED_PEAK_SCOPE.contains("never one request's peak"),
            "the peak scope must refuse the per-request reading: {TRACKED_PEAK_SCOPE}"
        );
        assert!(NOT_REGISTERED_REASON.contains("instead of a zero"));
    }

    /// The production static is never fed by the library, so a library-only
    /// process reports the unregistered reading.
    #[test]
    fn the_process_account_is_unfed_without_a_registered_allocator() {
        assert_eq!(PROCESS.live_bytes(), None);
        assert_eq!(PROCESS.peak_bytes(), None);
    }
}
