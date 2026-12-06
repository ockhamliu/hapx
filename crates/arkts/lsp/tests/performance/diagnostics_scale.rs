//! The type stage's scale contract.
//!
//! One `textDocument/diagnostic` pull runs the type stage over a lowered
//! [`BodyMap`]: one inference per def. Before every one of those
//! inferences rebuilt the **whole module frame** (one binding per top-level
//! value item), so a file's cost grew O(defs²): 2× declarations cost 3.3–3.9×
//! wall time. The frame is now built once per `BodyMap`, so the ladder is
//! expected to be linear.
//!
//! This file owns the executable half of that contract:
//!
//! * **the ladder, in counted work**: the corpus doubles from 1 000 to 2 000
//!   and to 4 000 top-level declarations, and each doubling may add at most
//!   [`MAX_DOUBLING`] times the previous size's **total allocated bytes**.
//!   Allocation volume is deterministic — the same pull always requests the
//!   same bytes — so the bound holds on a busy host, unlike a wall-clock
//!   ratio. The pre- per-def frame rebuild allocated O(defs²) and fails
//!   it. Every rung also asserts that one added declaration adds exactly one
//!   counted inference, which pins the per-def loop itself. The measured
//!   table is printed for the record.
//! * **the wall-clock ratio is opt-in**: set [`TIMING_ENV`] and the same
//!   ladder also asserts it. Wall time is not a gate: on a shared runner one
//!   preemption inside the ~40 ms window of the 4 000-declaration rung moves
//!   the ratio, which is the flaky assertion removed. The opt-in
//!   run wants an otherwise idle host; the counted-work ladder needs no such
//!   condition.
//! * **success and boundary paths**: an empty file, a single top-level item, a
//!   file whose top-level items are all non-value declarations (no bindings),
//!   a shadowed name, and a parse failure all pull to completion. The pull is
//!   fail-closed: a broken parse yields diagnostics or nothing, never a panic.
//! * **stability**: pulling the same text twice answers exactly the same
//!   diagnostics, so a cached frame cannot change a later answer.
//!
//! The frame-build count (`module_frame_builds`) is asserted in `analysis::infer`'s
//! crate-internal test: a public accessor would add an item to the consumer-less
//! surface `tests/architecture/api_ledger.rs` pins ( keeps it
//! unchanged). That unit test runs in both profiles, so frame-build-once is a
//! release gate; this file's counted-work ladder guards the O(defs²) cost shape
//! from the outside.
//!
//! All measurements run in one process, one thread (the tests in this file
//! serialize on [`SCALE_LOCK`]), and every repetition is a **fresh** parse and
//! lowering, so no memo can hide work.
//!
//! For the opt-in wall-clock run, run alone on an idle host:
//! `HAPX_DIAGNOSTICS_SCALE_TIMING=1 cargo test -p arkts-lsp --test
//! diagnostics_scale the_type_stage_stays_linear_across_the_scaling_ladder --
//! --nocapture`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use arkts_lsp::analysis::body::BodyMap;
use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::query::{LoweredFile, QueryCounters, QueryKind};
use arkts_lsp::analysis::scope::bind_parsed;
use arkts_lsp::analysis::ty::diagnostics::type_diagnostics_counted;
use arkts_lsp::syntax::{ParseConfig, parse_with_config};

/// The corpus ladder, in top-level declarations: the issue's measured points.
const SIZES: [usize; 3] = [1_000, 2_000, 4_000];

/// A doubled corpus may add at most this factor over the previous size, in
/// total allocated bytes for the default gate and in wall time for the opt-in
/// timing run. A linear stage measures ~2.0; the pre- quadratic measured
/// 3.3–3.9.
const MAX_DOUBLING: f64 = 2.5;

/// The environment variable that opts the wall-clock ratio in. Named so a
/// performance job can request it without changing any test selection; it is
/// deliberately absent from the default release gate.
const TIMING_ENV: &str = "HAPX_DIAGNOSTICS_SCALE_TIMING";

/// Repetitions per size. The first run of a size fills the allocator and the
/// instruction cache, so it is dropped and the fastest of the rest is reported
/// for the opt-in timing table; every repetition must allocate the same bytes,
/// which is what makes the default counted-work assertion deterministic.
const REPEATS: usize = 3;

/// Serialize this file's tests: a timing test running beside a functional test
/// in the same binary would measure the other test's work.
static SCALE_LOCK: Mutex<()> = Mutex::new(());

fn exclusive() -> MutexGuard<'static, ()> {
    // A functional test that panics while holding the lock must not turn every
    // later test into a poison failure; the panic itself is the signal.
    SCALE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

// ---------------------------------------------------------- counting the work

/// Whether the measuring thread is recording allocations. Global so the check
/// is one relaxed load; only the measured thread's total is read.
static TRACKING: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Total bytes this thread requested through the allocator while
    /// [`TRACKING`] was set.
    static ALLOCATED: Cell<u64> = const { Cell::new(0) };
}

/// The system allocator with a per-thread **total allocated bytes** counter.
///
/// Total, not live, is the quantity that separates the pre- shape: a
/// per-def frame clone allocates one frame and frees it again inside the same
/// pull, so a live/peak reading stays linear while the total grows O(defs²).
/// `const`-initialized thread-locals allocate nothing, so recording cannot
/// recurse into the allocator; a binary that does not register this allocator
/// keeps the ordinary system behaviour.
struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            record(layout.size());
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            record(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // Frees do not move the total: it is the volume of requested work, and
        // the block's own size was recorded when it was allocated.
        unsafe { System.dealloc(pointer, layout) };
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_pointer = unsafe { System.realloc(pointer, layout, new_size) };
        if !new_pointer.is_null() {
            record(new_size);
        }
        new_pointer
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn record(size: usize) {
    if !TRACKING.load(Ordering::Relaxed) {
        return;
    }
    ALLOCATED.with(|total| total.set(total.get().saturating_add(size as u64)));
}

/// One deterministic module: `decls` top-level `const` declarations, each a
/// value the module frame must resolve lazily through its own def. This is the
/// shape the issue measured, at a comparable size per declaration.
fn corpus(decls: usize) -> String {
    let mut source = String::with_capacity(decls * 24);
    for index in 0..decls {
        source.push_str(&format!("const item{index} = {index};\n"));
    }
    source
}

/// One complete type stage over `source`: parse, lower, bind and infer every
/// def, with the counters of that pull.
fn counted_pull(source: &str) -> (Vec<Diagnostic>, QueryCounters) {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let lowered = LoweredFile::lower(&parsed);
    let scope = bind_parsed(&parsed);
    let counters = QueryCounters::new();
    let body_map = BodyMap::lower_counted_from(&parsed, &lowered, &counters);
    let diagnostics =
        type_diagnostics_counted(&parsed, &body_map, &counters, source, &scope, None, None);
    (diagnostics, counters)
}

/// One complete pull, without its counters: what the functional tests need.
fn pull(source: &str) -> Vec<Diagnostic> {
    counted_pull(source).0
}

/// One rung of the ladder: the deterministic work of [`REPEATS`] fresh pulls,
/// plus the diagnostics and the fastest wall time of the last repetitions.
struct Rung {
    decls: usize,
    source_bytes: usize,
    allocated: u64,
    elapsed: Duration,
    inferences: usize,
    diagnostics: Vec<Diagnostic>,
}

/// Pull `source` [`REPEATS`] times from scratch, recording the total allocated
/// bytes of every pull (they must agree) and keeping the fastest time from the
/// runs after the first. The first pull fills the allocator and the cache, so
/// its time is not used; its allocation total is, because allocation volume is
/// deterministic.
fn measure(decls: usize, source: &str) -> Rung {
    let mut diagnostics = Vec::new();
    let mut best = Duration::MAX;
    let mut counted: Option<u64> = None;
    let mut inferences = 0;
    for attempt in 0..REPEATS {
        ALLOCATED.with(|total| total.set(0));
        TRACKING.store(true, Ordering::SeqCst);
        let started = Instant::now();
        let (answer, counters) = counted_pull(source);
        let elapsed = started.elapsed();
        TRACKING.store(false, Ordering::SeqCst);
        let allocated = ALLOCATED.with(Cell::get);
        diagnostics = answer;
        inferences = counters.executions(QueryKind::Inference);
        match counted {
            Some(first) => assert_eq!(
                allocated,
                first,
                "the counted work of one pull must be deterministic, but the repetition of a \
                 {} byte corpus allocated a different total",
                source.len(),
            ),
            None => counted = Some(allocated),
        }
        if attempt > 0 {
            best = best.min(elapsed);
        }
    }
    Rung {
        decls,
        source_bytes: source.len(),
        allocated: counted.expect("at least one repetition"),
        elapsed: best,
        inferences,
        diagnostics,
    }
}

/// The whole ladder, in order. Diagnostics and the deterministic work are
/// asserted per rung; the wall time is recorded but never asserted here.
fn ladder() -> Vec<Rung> {
    let mut table = Vec::with_capacity(SIZES.len());
    for decls in SIZES {
        let source = corpus(decls);
        let rung = measure(decls, &source);
        assert!(
            rung.diagnostics.is_empty(),
            "the generated corpus is well typed; {decls} declarations answered {:?}",
            rung.diagnostics,
        );
        table.push(rung);
    }
    table
}

fn print_table(table: &[Rung]) {
    for rung in table {
        println!(
            "type-stage scale: decls={} bytes={} allocated={} inferences={} best={:?}",
            rung.decls, rung.source_bytes, rung.allocated, rung.inferences, rung.elapsed
        );
    }
}

#[test]
fn the_type_stage_stays_linear_across_the_scaling_ladder() {
    let _guard = exclusive();
    let table = ladder();
    print_table(&table);
    assert!(
        table[0].allocated > 0,
        "the counting allocator observed nothing; the deterministic metric is not registered"
    );
    for pair in table.windows(2) {
        let (small, large) = (&pair[0], &pair[1]);
        let ratio = large.allocated as f64 / small.allocated as f64;
        println!(
            "type-stage scale: {}x -> {}x counted-work ratio={ratio:.2}",
            small.decls, large.decls
        );
        assert!(
            large.source_bytes > small.source_bytes,
            "the larger corpus must be larger, or the table is measuring nothing"
        );
        assert!(
            ratio <= MAX_DOUBLING,
            "doubling {} declarations to {} grew the counted work {ratio:.2}x \
             ({} -> {} allocated bytes); the bound is {MAX_DOUBLING}x, and the pre- \
             per-def frame rebuild allocated O(defs²)",
            small.decls,
            large.decls,
            small.allocated,
            large.allocated,
        );
        assert_eq!(
            large.inferences - small.inferences,
            large.decls - small.decls,
            "each added declaration must add exactly one counted inference \
             ({} -> {} inferences for {} -> {} declarations)",
            small.inferences,
            large.inferences,
            small.decls,
            large.decls,
        );
    }
    if std::env::var_os(TIMING_ENV).is_some() {
        assert_wall_clock(&table);
    } else {
        println!(
            "type-stage scale: wall-clock ratio not asserted; set {TIMING_ENV}=1 on an idle host"
        );
    }
}

/// The wall-clock half of the ladder, asserted only when [`TIMING_ENV`] opts
/// it in: the same doubling bound as the counted-work half, applied to the
/// fastest of the last [`REPEATS`] runs. Kept in the same test so the default
/// release gate is still one ladder and one pass.
fn assert_wall_clock(table: &[Rung]) {
    for pair in table.windows(2) {
        let (small, large) = (&pair[0], &pair[1]);
        let ratio = large.elapsed.as_secs_f64() / small.elapsed.as_secs_f64();
        println!(
            "type-stage scale: {}x -> {}x wall-clock ratio={ratio:.2}",
            small.decls, large.decls
        );
        assert!(
            ratio <= MAX_DOUBLING,
            "doubling {} declarations to {} cost {ratio:.2}x ({:?} -> {:?}); the bound is \
             {MAX_DOUBLING}x, and the pre- per-def frame rebuild measured 3.9x. This is the \
             opt-in wall-clock run; the shared-runner flake is why it is not a default gate",
            small.decls,
            large.decls,
            small.elapsed,
            large.elapsed,
        );
    }
}

#[test]
fn a_file_with_no_defs_pulls_to_an_empty_answer() {
    let _guard = exclusive();
    assert!(pull("").is_empty(), "an empty file is well typed");
}

#[test]
fn a_single_top_level_item_pulls() {
    let _guard = exclusive();
    assert!(
        pull("const only = 1;\n").is_empty(),
        "one declaration is well typed"
    );
}

#[test]
fn non_value_items_bind_nothing_and_still_pull() {
    let _guard = exclusive();
    // Interface and alias declarations are top-level items but produce no
    // module-frame binding: the frame must still build, empty, and the pull
    // must finish.
    let source = "interface Empty {}\ntype Alias = Empty;\n";
    assert!(pull(source).is_empty(), "no value item, no diagnostic");
}

#[test]
fn a_shadowed_top_level_name_keeps_its_local_answer() {
    let _guard = exclusive();
    // `value` is a number at module level and a string inside `read`; the
    // shadowing local must win, which makes `return value` a TS 2322.
    let source = "const value = 1;\n\
                  function read(): number {\n\
                    const value = 'text';\n\
                    return value;\n\
                  }\n";
    let diagnostics = pull(source);
    assert_eq!(
        diagnostics.len(),
        1,
        "the local `string` read is not the module-level `number`: {diagnostics:?}"
    );
}

#[test]
fn a_parse_failure_pulls_without_panicking() {
    let _guard = exclusive();
    // Fail closed: the stage may answer diagnostics for the recovery tree or
    // nothing at all, but it must return (the module frame is built from the
    // ItemTree the recovery lowering produced, even when the tree is broken).
    let _ = pull("const = ;\nfunction (\n");
    let _ = pull("const broken: = 1;\n");
}

#[test]
fn the_same_text_answers_the_same_diagnostics_twice() {
    let _guard = exclusive();
    let source = corpus(64);
    assert_eq!(
        pull(&source),
        pull(&source),
        "the cached module frame must not change a later answer"
    );
}
