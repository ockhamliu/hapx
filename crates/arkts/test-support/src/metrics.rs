//! Process-local memory sampling for the completion-scale report.
//!
//! The completion-scale harness reports three *different* quantities, and the
//! point of this module is that they are never conflated:
//!
//! * **steady heap** — live bytes the process's allocator holds after a phase
//!   has settled ([`live_bytes`]);
//! * **request peak** — the high-water mark of live bytes observed inside one
//!   measurement window ([`measure_window`]); the completion report opens one
//!   such window **per completion request**, so the quantity is a single
//!   request's transient allocation, never a whole sweep's;
//! * **RSS** — resident set size the operating system reports for the process
//!   ([`rss_bytes`]), which includes mapped file pages, allocator overhead and
//!   pages no allocator counter can see.
//!
//! # Why a library can own the counters but not the registration
//!
//! The counters are ordinary statics, and since their one
//! implementation is **production** code
//! ([`arkts_lsp::metrics::alloc`]): the live-byte total, the process-lifetime
//! high-water mark and the "has anything ever been counted" fact all live
//! there, and the final `hapx` binary's allocator feeds the same account. This
//! module is the harness's shim over them plus the window machinery a
//! *measurement* needs (a per-probe window and its counter); it owns no second
//! set of counters.
//!
//! The `#[global_allocator]` **registration** cannot live in a library without
//! silently applying to every binary in the crate graph, so each reporting
//! binary opts in with one line:
//!
//! ```ignore
//! #[global_allocator]
//! static ALLOCATOR: arkts_lsp_test_support::metrics::CountingAllocator =
//!     arkts_lsp_test_support::metrics::CountingAllocator;
//! ```
//!
//! A binary that does not register one still compiles and runs, and its
//! window readings are zero — which is why the production metrics contract does
//! **not** use this projection: it reports the counted readings `unavailable`
//! with a reason when no allocator was registered, never a zero.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use arkts_lsp::metrics::alloc::PROCESS;

/// How many times a measurement window has been opened in this process.
///
/// A monotone counter, never reset: a consumer that knows how many windows its
/// work *should* open can diff it around the work and detect an extra window
/// (for example a window opened around a whole sweep) rather than trusting the
/// numbers alone. The completion-scale report expects exactly one window per
/// probe, so the regression test diffs this around the real report path.
static WINDOWS_OPENED: AtomicUsize = AtomicUsize::new(0);

/// Serializes [`measure_window_with_baseline`]: the peak is process-global, and
/// a second thread's `reset_peak` would otherwise lower the first window's
/// high-water mark below its own opening baseline. See that function's docs.
static WINDOW: Mutex<()> = Mutex::new(());

/// The lock every test in this crate that opens a measurement window holds.
///
/// [`WINDOWS_OPENED`] and the peak counter are **process-global**, and the lib
/// test binary runs its tests on parallel threads, so a test that pins an exact
/// window delta around its own [`measure_window`] calls is only correct while no
/// *other* thread opens a window: a concurrent test's window lands inside the
/// delta and the pin reads one too many.
/// [`WINDOW`](measure_window_with_baseline) already serializes the arming, which
/// is not enough — the counter moves for a window the test did not open.
///
/// So every test that reaches a window — directly through
/// [`measure_window`]/[`measure_window_with_baseline`], or through a harness
/// call like `jump_bench::measure_one_request` — takes this guard for the span
/// it measures. The exact-count pins in this module's tests and the
/// completion-scale child's `windows == probes` pin are both stated under it.
#[cfg(test)]
pub(crate) fn window_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static WINDOW_TEST_LOCK: Mutex<()> = Mutex::new(());
    WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

/// A pass-through to the system allocator that keeps a live-byte count and a
/// high-water mark.
///
/// Register it as the binary's `#[global_allocator]`; see the module docs. The
/// accounting it feeds is [`arkts_lsp::metrics::alloc`]'s, so a reporting
/// harness and the `hapx` binary count the same way.
pub struct CountingAllocator;

// SAFETY: `GlobalAlloc` is unsafe because its methods may be called with an
// allocation the caller owns. Every method here forwards to `System` with the
// caller's own `layout` and returns `System`'s pointer unchanged, so the safety
// contract is exactly `System`'s: the layout passed to `dealloc`/`realloc` is
// the one the allocation was made with, the returned pointer is suitably
// aligned or null, and no memory is read or written. The counters are relaxed
// atomics that never affect control flow or pointer values.
unsafe impl GlobalAlloc for CountingAllocator {
    // SAFETY: `System.alloc` receives this call's own `layout`; its pointer is
    // returned unmodified, so alignment and null-on-failure are `System`'s.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            PROCESS.grow(layout.size());
        }
        pointer
    }

    // SAFETY: as `alloc`; the zeroing is `System.alloc_zeroed`'s, unchanged.
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            PROCESS.grow(layout.size());
        }
        pointer
    }

    // SAFETY: the `layout` is the one the caller's pointer was allocated with
    // (the `GlobalAlloc` contract), and only `System.dealloc` frees it.
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        PROCESS.shrink(layout.size());
    }

    // SAFETY: the `layout` and `new_size` are the caller's; `System.realloc`
    // owns the move and the new allocation, and on failure the original
    // pointer is left untouched and returned as null to the caller.
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_pointer = unsafe { System.realloc(pointer, layout, new_size) };
        if !new_pointer.is_null() {
            PROCESS.shrink(layout.size());
            PROCESS.grow(new_size);
        }
        new_pointer
    }
}

/// Live bytes the counting allocator currently holds: the steady-heap reading.
///
/// `0` when the binary registered no counting allocator, which is this
/// harness's documented projection; the production contract reports
/// `unavailable` instead.
pub fn live_bytes() -> u64 {
    PROCESS.live_bytes().unwrap_or(0)
}

/// The highest live-byte count observed since [`reset_peak`].
pub fn peak_bytes() -> u64 {
    PROCESS.peak_bytes().unwrap_or(0)
}

/// Start a new peak window at the current live count.
pub fn reset_peak() {
    PROCESS.reset_peak_window();
}

/// How many measurement windows this process has opened.
///
/// Monotone and never reset, so a caller can diff it around a piece of work and
/// learn exactly how many windows that work opened. The completion-scale
/// regression test uses it to pin "one window per completion request": a window
/// opened around the whole sweep (or around fixture construction) shows up here
/// as a count the report's per-request samples cannot explain.
pub fn windows_opened() -> u64 {
    WINDOWS_OPENED.load(Ordering::Relaxed) as u64
}

/// Run `measurement` inside a peak window that opens at this call, and return
/// its value with the window's opening live baseline and its high-water mark.
///
/// The window opens *here*: everything the caller did before the call —
/// generating a corpus, building and preloading it, taking a steady reading —
/// is outside the window, while everything `measurement` allocates (even if it
/// frees it again) is inside it. The completion report measures **one
/// completion request per call**, so `peak` is that request's transient peak
/// and `peak - open` is its transient delta ( review;
/// docs/arkts-lsp-design.md).
///
/// `open` is the window's own baseline: the value [`peak_bytes`] returns the
/// moment the window is re-armed, i.e. the live count the window starts from.
///
/// # Why one window at a time
///
/// [`PEAK`] is process-global, so two threads arming a window at once would
/// clobber each other: the later [`reset_peak`] lowers the high-water mark
/// below the earlier window's `open`, and that window's `peak >= open` would
/// be false through no fault of the code it measured. Test binaries run their
/// tests on parallel threads and the completion-scale harness opens one window
/// per probe from several layers at once, so the window is serialized here.
/// Serializing changes no measurement's *purpose* — each window still measures
/// exactly one request — and parallel tests can only inflate a peak, never
/// lower it.
///
/// The interleaving was **observed**, not inferred: with this lock removed,
/// `completion_scale`'s
/// `the_request_peak_is_one_isolated_completion_request` failed one run in
/// fifteen with `peak_bytes` (78,512,314) *below* the `open_bytes`
/// (79,087,323) that window opened from — a later window's `reset_peak` had
/// lowered the high-water mark under an earlier one. It needs a loop to catch,
/// which is why the lock is kept rather than dropped as unreproducible.
pub fn measure_window_with_baseline<T>(measurement: impl FnOnce() -> T) -> (T, u64, u64) {
    let _window = WINDOW
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    reset_peak();
    let open = peak_bytes();
    WINDOWS_OPENED.fetch_add(1, Ordering::Relaxed);
    let value = measurement();
    (value, open, peak_bytes())
}

/// Run `measurement` inside a peak window that opens at this call, and return
/// its value with the window's high-water mark.
///
/// Everything the caller did before the call is outside the window, and
/// everything `measurement` allocates is inside it. See
/// [`measure_window_with_baseline`] when the window's opening baseline is also
/// needed — the completion report pairs each request's peak with the baseline
/// it started from, so it reports a **transient delta**, not a cumulative
/// high-water mark.
pub fn measure_window<T>(measurement: impl FnOnce() -> T) -> (T, u64) {
    let (value, _open, peak) = measure_window_with_baseline(measurement);
    (value, peak)
}

/// One memory reading: the steady heap, the peak inside the window, and RSS
/// when the platform reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemorySample {
    /// Live bytes at the reading.
    pub steady_bytes: u64,
    /// Highest live-byte count observed in the window.
    pub peak_bytes: u64,
    /// Resident set size, when the platform reports it.
    pub rss_bytes: Option<u64>,
}

/// Read the counters without moving the peak window.
pub fn sample() -> MemorySample {
    MemorySample {
        steady_bytes: live_bytes(),
        peak_bytes: peak_bytes(),
        rss_bytes: rss_bytes(),
    }
}

/// Resident set size of this process in bytes, or `None` where the platform
/// offers no cheap reading.
///
/// The reading is the **production** one
/// ([`arkts_lsp::metrics::proc::StdProcessReader`]): the contract's owning
/// module reads the process through the platform's own API — the `VmRSS` line
/// of `/proc/self/status` on Linux, macOS `proc_pidinfo(PROC_PIDTASKINFO)`
/// through the reader the host binary installs — and this harness only projects
/// its `Result` onto the report's `Option` shape. puts the statistics
/// in the production owning module and leaves the test library to collect and
/// display them; a second syscall implementation here would be a second source
/// of truth for one semantic. `None` means the platform (or a sandbox) reported
/// nothing, never zero.
///
/// This harness embeds no platform reader, so on macOS it reports `None`: the
/// completion-scale ceiling this feeds is an opt-in Linux measurement today. A
/// consumer that needs the macOS reading installs
/// `hapx`'s own `PlatformProcessReader`.
pub fn rss_bytes() -> Option<u64> {
    use arkts_lsp::metrics::proc::ProcessReader as _;
    arkts_lsp::metrics::proc::STD_PROCESS_READER
        .rss_bytes()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Take [`window_test_lock`], ignoring poisoning: a failed test has already
    /// reported its own panic, and the counter invariant is re-established by
    /// every window reset anyway.
    fn lock_peak() -> std::sync::MutexGuard<'static, ()> {
        window_test_lock()
    }

    #[test]
    fn a_peak_window_never_reports_less_than_the_steady_reading() {
        let _guard = lock_peak();
        reset_peak();
        let before = live_bytes();
        let held = vec![0u8; 4 * 1024 * 1024];
        let during = sample();
        assert!(during.peak_bytes >= during.steady_bytes);
        assert!(
            during.peak_bytes >= before,
            "a window's peak can never be below its start"
        );
        drop(held);
        let after = sample();
        assert!(after.steady_bytes <= during.steady_bytes);
        assert!(after.peak_bytes >= during.peak_bytes);
    }

    /// A window reports the baseline it opened from, its peak is never below
    /// that baseline, and every window is counted — so a consumer can pin how
    /// many windows a piece of work opened (the completion report pins one
    /// window per completion request this way).
    ///
    /// The exact delta is only meaningful while no other thread opens a window,
    /// so this test holds [`window_test_lock`], the same guard every other
    /// window-opening test in the binary takes ( — the pre-fix flake
    /// was a concurrent `measure_one_request` test's window landing in this
    /// delta, `left: 4, right: 3`).
    #[test]
    fn a_window_reports_its_baseline_and_every_window_is_counted() {
        let _guard = lock_peak();
        let before_count = windows_opened();
        let held = vec![0u8; 1024 * 1024];
        let (_, open, peak) = measure_window_with_baseline(|| {
            std::hint::black_box(&held);
        });
        assert!(
            peak >= open,
            "a window's peak can never be below the baseline it opened from"
        );
        assert_eq!(peak, peak_bytes(), "the returned peak is the peak counter");
        drop(held);

        let (value, _peak) = measure_window(|| 7u32);
        assert_eq!(value, 7);
        assert_eq!(
            windows_opened(),
            before_count + 2,
            "each opened window is counted once, through either entry point"
        );
    }

    /// The counter is **process-global**, not per-thread: a window opened on
    /// another thread moves this thread's reading too. That is the fact the
    /// exact-delta pins above and below depend on, and the reason they need
    /// [`window_test_lock`] rather than only thread-local discipline (issue
    #[test]
    fn the_window_counter_is_process_global_across_threads() {
        let _guard = lock_peak();
        let before = windows_opened();
        std::thread::spawn(|| measure_window(|| ()))
            .join()
            .expect("the window thread panics");
        assert_eq!(
            windows_opened(),
            before + 1,
            "a window opened on another thread is counted here"
        );
    }

    /// RSS is platform-dependent and may legitimately be absent (the report
    /// says so rather than inventing a number), but a reading that *is*
    /// reported must be a plausible positive size. It is deliberately not
    /// compared against the allocator counters: RSS is page-granular and
    /// includes mapped files and allocator overhead, and a lazily-mapped
    /// allocation can be counted as live long before it is resident.
    #[test]
    fn rss_is_absent_or_positive() {
        if let Some(bytes) = rss_bytes() {
            assert!(bytes > 0, "a reported RSS is positive");
        }
    }

    /// The host binary's Linux reading is `/proc/self/statm`'s page count times
    /// the **runtime** page size, so the same page count must yield different
    /// byte counts on 4 KiB, 16 KiB and 64 KiB kernels. A hard-coded 4 KiB would
    /// under-report the last two by 4x and 16x, which is exactly how an RSS
    /// ceiling stops biting on the ARM64 machines that need it. (The library's
    /// standard reader takes `VmRSS` from `/proc/self/status` instead, which the
    /// kernel already reports in KiB.)
    ///
    /// The conversion itself lives in its owning production module with issue
    ///  (`arkts_lsp::metrics::proc::rss_bytes_from_pages`), which is where
    /// its arithmetic — including the overflow and failed-query cases — is
    /// pinned now. This test keeps the harness honest about the projection.
    #[test]
    fn the_rss_conversion_is_the_production_one() {
        assert_eq!(
            arkts_lsp::metrics::proc::rss_bytes_from_pages(3, 4 * 1024),
            Ok(12_288)
        );
        assert_eq!(
            arkts_lsp::metrics::proc::rss_bytes_from_pages(3, 16 * 1024),
            Ok(49_152)
        );
        assert_eq!(
            arkts_lsp::metrics::proc::rss_bytes_from_pages(3, 64 * 1024),
            Ok(196_608)
        );
        assert!(
            arkts_lsp::metrics::proc::rss_bytes_from_pages(64, 0).is_err(),
            "a failed sysconf must be an error, not a guessed page size"
        );
        let largest_page_count = u64::MAX / 4096;
        assert_eq!(
            arkts_lsp::metrics::proc::rss_bytes_from_pages(largest_page_count, 4096),
            Ok(largest_page_count * 4096),
            "the largest page count whose byte reading still fits is reported"
        );
        assert!(
            arkts_lsp::metrics::proc::rss_bytes_from_pages(largest_page_count + 1, 4096).is_err(),
            "one page past that overflows, so there is no trustworthy reading"
        );
    }
}
