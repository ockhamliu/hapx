// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The counting global allocator the `hapx` binary registers.
//!
//! The runtime memory-statistics contract reports three heap quantities
//! separately, and one of them — the counted live-byte total and its
//! process-lifetime high-water mark — needs a global allocator that keeps a
//! count. The accounting itself lives in production code
//! ([`arkts_lsp::metrics::alloc`]), where every consumer reads one set of
//! counters; what lives here is the half that cannot:
//!
//! * a `GlobalAlloc` implementation is `unsafe`, and `arkts-lsp`'s structural
//!   guard forbids `unsafe` in that crate's production sources, so the shim
//!   cannot be a library implementation;
//! * rules that a global allocator registration belongs to the
//!   **final binary**, because registering one in a library would silently
//!   apply to every binary in the crate graph. `crates/hapx/src/main.rs` is the
//!   one registration site, and it names [`CountingAllocator`].
//!
//! The shim does exactly what the accounting contract allows on an allocation
//! path and nothing more: forward to [`System`] with the caller's own layout and
//! pointer, and record the size in two relaxed atomics
//! ([`Accounting::grow`](arkts_lsp::metrics::alloc::Accounting::grow) /
//! [`shrink`](arkts_lsp::metrics::alloc::Accounting::shrink)). It never logs,
//! never formats, never allocates, never locks and never touches a business
//! value.
//!
//! A binary that does **not** register one still compiles and runs: the
//! production document then reports the counted readings `unavailable` with a
//! reason, never a zero (see `arkts_lsp::metrics::alloc`).

use std::alloc::{GlobalAlloc, Layout, System};

use arkts_lsp::metrics::alloc::PROCESS;

/// A pass-through to the system allocator that counts what it holds.
///
/// Register it as the binary's one `#[global_allocator]`; see the module
/// documentation.
#[derive(Debug, Default, Clone, Copy)]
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
    // owns the move and the new allocation, and on failure the original pointer
    // is left untouched and returned as null to the caller.
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_pointer = unsafe { System.realloc(pointer, layout, new_size) };
        if !new_pointer.is_null() {
            PROCESS.shrink(layout.size());
            PROCESS.grow(new_size);
        }
        new_pointer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// The account is process-global (this test binary feeds it by calling the
    /// shim directly), so the two tests that read it take this lock: an exact
    /// live-total assertion and a concurrent timing loop would otherwise race.
    static ACCOUNT: Mutex<()> = Mutex::new(());

    /// The shim's four methods feed the production account exactly.
    ///
    /// This test binary does **not** register the allocator (only
    /// `crates/hapx/src/main.rs` does), so the account starts unfed here and
    /// every observation below comes from this test's own direct calls.
    #[test]
    fn the_shim_records_the_allocations_it_holds() {
        let _account = ACCOUNT.lock().unwrap_or_else(|poison| poison.into_inner());
        let layout = Layout::new::<u128>();
        let before = PROCESS.live_bytes().unwrap_or(0);
        let pointer = unsafe { CountingAllocator.alloc(layout) };
        assert!(!pointer.is_null(), "the system allocator returned null");
        let allocated = PROCESS
            .live_bytes()
            .expect("the shim's allocation is observed");
        assert_eq!(allocated, before + layout.size() as u64);
        unsafe { CountingAllocator.dealloc(pointer, layout) };
        assert_eq!(PROCESS.live_bytes(), Some(before));
        assert!(
            PROCESS.peak_bytes().is_some_and(|peak| peak >= allocated),
            "the peak remembers the allocation: {:?}",
            PROCESS.peak_bytes()
        );
    }

    /// The wrapper's added cost per allocation/release pair, **printed rather
    /// than asserted**.
    ///
    /// A wall-clock number is never a default test assertion in this repository;
    /// the deterministic part of this test is that both allocators returned a
    /// usable block for every operation and freed it. Run it for a report with:
    ///
    /// ```text
    /// cargo test -p hapx --lib alloc::tests::the_wrapper_cost_is_printed -- --nocapture
    /// ```
    #[test]
    fn the_wrapper_cost_is_printed() {
        const ROUNDS: usize = 5;
        const OPERATIONS: usize = 100_000;
        let _account = ACCOUNT.lock().unwrap_or_else(|poison| poison.into_inner());
        let layout = Layout::new::<[u8; 64]>();
        let mut counting = Vec::with_capacity(ROUNDS);
        let mut system = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let started = Instant::now();
            for _ in 0..OPERATIONS {
                let pointer = unsafe { CountingAllocator.alloc(layout) };
                assert!(!pointer.is_null());
                unsafe { CountingAllocator.dealloc(pointer, layout) };
            }
            counting.push(started.elapsed());

            let started = Instant::now();
            for _ in 0..OPERATIONS {
                let pointer = unsafe { System.alloc(layout) };
                assert!(!pointer.is_null());
                unsafe { System.dealloc(pointer, layout) };
            }
            system.push(started.elapsed());
        }
        counting.sort_unstable();
        system.sort_unstable();
        let per_pair = |elapsed: &Duration| elapsed.as_nanos() as f64 / OPERATIONS as f64;
        let counting_ns = per_pair(&counting[ROUNDS / 2]);
        let system_ns = per_pair(&system[ROUNDS / 2]);
        eprintln!(
            "alloc+dealloc pair of 64 bytes: counting {counting_ns:.1} ns, \
             System {system_ns:.1} ns, added {:+.1} ns/pair over {ROUNDS} rounds x {OPERATIONS} operations",
            counting_ns - system_ns
        );
    }

    /// The counted account's own cost **under concurrent allocation**, printed
    /// rather than asserted.
    ///
    /// The account is three relaxed atomics on one cache line (`current`,
    /// `peak`, `observed`), and `peak`'s `fetch_max` is the allocation path's
    /// second read-modify-write. The test above prices one whole alloc/dealloc
    /// pair against `System`; this one prices **the counter alone** — no system
    /// allocation in the loop — so the workers contend on nothing but the
    /// account, and each row is the increment added per allocation
    /// and release. `System` is deliberately not a baseline here: a malloc/free
    /// of one repeated size is a per-thread-cache fast path whose own timing
    /// moved by 4x between worker counts in this same run, so subtracting it
    /// would add noise, not attribution.
    ///
    /// ```text
    /// cargo test --release -p hapx --lib alloc::tests::the_account_contention_is_printed -- --nocapture
    /// ```
    #[test]
    fn the_account_contention_is_printed() {
        const OPERATIONS: usize = 200_000;
        let _account = ACCOUNT.lock().unwrap_or_else(|poison| poison.into_inner());
        let cpus = std::thread::available_parallelism().map_or(1, |count| count.get());
        let mut workers = vec![1usize, 2];
        if cpus > 2 {
            workers.push(cpus);
        }
        let run = |count: usize| -> f64 {
            let started = Instant::now();
            std::thread::scope(|scope| {
                for _ in 0..count {
                    scope.spawn(|| {
                        for _ in 0..OPERATIONS {
                            PROCESS.grow(64);
                            PROCESS.shrink(64);
                        }
                    });
                }
            });
            started.elapsed().as_nanos() as f64 / (OPERATIONS * count) as f64
        };
        let mut readings = Vec::with_capacity(workers.len());
        for count in &workers {
            readings.push((*count, run(*count)));
        }
        let single = readings[0].1;
        eprintln!(
            "counted grow+shrink pair of 64 bytes under contention ({cpus} CPUs, \
             {OPERATIONS} pairs per worker):"
        );
        for (count, reading) in &readings {
            eprintln!(
                "  {count:>2} worker(s): {reading:.1} ns/pair ({:.2}x the single-worker cost)",
                reading / single
            );
        }
    }
}
