//! Performance contract for `textDocument/semanticTokens/full`.
//!
//! The acceptance asks for token count, time and a **peak-allocation ceiling**
//! over a large file, and for the ceiling to be asserted rather than only
//! printed. This file owns that contract:
//!
//! * it generates one large, deterministic ArkTS source (a namespace of
//!   interfaces, an enum, constants and functions that use them, and a class
//!   with a member and a method);
//! * it measures the whole feature entry — lex, parse, bind and classify —
//!   twice: a **cold** call (the first, cache-filling answer) and a **warm**
//!   repeat;
//! * it asserts the token count is real (a floor), the wall time is inside a
//!   ceiling, and the **peak live heap bytes** the call allocated is inside a
//!   ceiling, for both calls. Peak is measured by a tracking global allocator
//!   in this binary only, per thread, so the harness's own allocations on
//!   other threads do not move it.
//!
//! The ceilings are deliberately loose enough for an unoptimized `cargo test`
//! build on a developer machine (this is a budget guard, not a benchmark) and
//! tight enough that an accidental quadratic — a resolution per token over the
//! whole symbol table, a second parse, a per-token graph load — fails. The
//! measured numbers are printed so a reviewer can see the margin.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::features::semantic_tokens::semantic_tokens;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::sdk_fixture::SdkFixture;
use arkts_lsp_test_support::snapshot::{empty_project, snapshot_for};
use lsp_types::SemanticTokensResult;

const URI: &str = "file:///workspace/project/entry/src/main/ets/large.ets";

/// How many interface/constant/function groups the generated file carries. At
/// four lines per group plus the fixed preamble, one unit is ~5 lines and
/// about ten identifier tokens, so [`UNITS`] is ~1 500 lines and ~3 000
/// tokens.
const UNITS: usize = 300;

/// The real token floor: the generated file has at least one token per
/// declaration and one per use, so a classification that collapsed to a
/// handful of tokens fails here.
const MIN_TOKENS: usize = 2_800;

/// The wall-time ceiling for one call, in an unoptimized test build. The
/// measured value is printed; this is the budget that fails on a regression.
const MAX_ELAPSED: Duration = Duration::from_secs(2);

/// The peak live-heap ceiling for one call: 16 MiB. A full-document token
/// vector over this source is hundreds of kilobytes; the budget leaves room
/// for the parse, the lowered tree, the bound scope and the graph's caches,
/// and still fails a second parse of the same text or an unbounded per-token
/// allocation.
const MAX_PEAK_BYTES: usize = 16 * 1024 * 1024;

// ------------------------------------------------------------- the allocator

/// Whether the measured thread is currently recording allocations. Global so
/// the check is one relaxed load; only the measured thread's counters are
/// read.
static TRACKING: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Live tracked bytes on this thread while [`TRACKING`] is set.
    static LIVE: Cell<usize> = const { Cell::new(0) };
    /// The high-water mark of [`LIVE`] on this thread.
    static PEAK: Cell<usize> = const { Cell::new(0) };
}

/// The system allocator with per-thread live/peak accounting. `const`-initialized
/// thread-locals allocate nothing, so recording cannot recurse back into the
/// allocator.
struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            record_alloc(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        record_dealloc(layout.size());
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_pointer = unsafe { System.realloc(pointer, layout, new_size) };
        if !new_pointer.is_null() {
            record_dealloc(layout.size());
            record_alloc(new_size);
        }
        new_pointer
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn record_alloc(size: usize) {
    if !TRACKING.load(Ordering::Relaxed) {
        return;
    }
    LIVE.with(|live| {
        let value = live.get().saturating_add(size);
        live.set(value);
        PEAK.with(|peak| {
            if value > peak.get() {
                peak.set(value);
            }
        });
    });
}

fn record_dealloc(size: usize) {
    if !TRACKING.load(Ordering::Relaxed) {
        return;
    }
    LIVE.with(|live| live.set(live.get().saturating_sub(size)));
}

/// Run `body` with the thread's live/peak counters reset, and return its
/// result with the elapsed time, the peak live bytes and the live bytes at the
/// end.
fn measure<T>(body: impl FnOnce() -> T) -> (T, Duration, usize, usize) {
    LIVE.with(|live| live.set(0));
    PEAK.with(|peak| peak.set(0));
    TRACKING.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let result = body();
    let elapsed = started.elapsed();
    TRACKING.store(false, Ordering::SeqCst);
    let peak = PEAK.with(Cell::get);
    let live = LIVE.with(Cell::get);
    (result, elapsed, peak, live)
}

// -------------------------------------------------------------- the fixture

/// One large, deterministic ArkTS source: the shapes the classifier walks
/// (namespace, interface, enum and enum members, constants, functions with
/// parameters and uses, a class with a field and a method). Every identifier
/// is ASCII, so token columns are bytes and the run is reproducible.
fn large_source(units: usize) -> String {
    let mut source = String::from("namespace Geo {\n");
    for unit in 0..units {
        source.push_str(&format!("  export interface Shape{unit} {{ w: number }}\n"));
    }
    source.push_str("}\n");
    source.push_str("enum Color { Red, Green, Blue }\n");
    for unit in 0..units {
        source.push_str(&format!("const value{unit} = {unit};\n"));
        source.push_str(&format!(
            "function use{unit}(input: number): number {{\n  return input + value{unit};\n}}\n"
        ));
    }
    source.push_str(
        "class Holder {\n  kept: number = 0\n  keep(): number { return this.kept; }\n}\n",
    );
    source
}

/// The token count of a `full` answer.
fn token_count(result: &SemanticTokensResult) -> usize {
    match result {
        SemanticTokensResult::Tokens(tokens) => tokens.data.len(),
        SemanticTokensResult::Partial(_) => panic!("the full request answers the Tokens form"),
    }
}

#[test]
fn a_large_file_is_classified_within_its_budget() {
    let source = large_source(UNITS);
    let snapshot = snapshot_for(empty_project("semantic-tokens-perf"), URI, &source);

    let (cold, cold_elapsed, cold_peak, cold_live) = measure(|| semantic_tokens(&snapshot, URI));
    let cold = cold.expect("the open document answers");
    let count = token_count(&cold);

    let (warm, warm_elapsed, warm_peak, warm_live) = measure(|| semantic_tokens(&snapshot, URI));
    let warm = warm.expect("the repeated call answers");
    assert_eq!(count, token_count(&warm), "the answer is stable");

    println!(
        "semantic tokens perf: bytes={} lines={} tokens={count} \
         cold={cold_elapsed:?} cold_peak={cold_peak} cold_live={cold_live} \
         warm={warm_elapsed:?} warm_peak={warm_peak} warm_live={warm_live}",
        source.len(),
        source.lines().count(),
    );

    assert!(
        count >= MIN_TOKENS,
        "the large file must produce at least {MIN_TOKENS} tokens, got {count}"
    );
    for (label, elapsed) in [("cold", cold_elapsed), ("warm", warm_elapsed)] {
        assert!(
            elapsed <= MAX_ELAPSED,
            "the {label} call took {elapsed:?}, past the {MAX_ELAPSED:?} ceiling"
        );
    }
    for (label, peak) in [("cold", cold_peak), ("warm", warm_peak)] {
        assert!(
            peak <= MAX_PEAK_BYTES,
            "the {label} call peaked at {peak} bytes, past the {MAX_PEAK_BYTES}-byte ceiling"
        );
    }
}

// ------------------------------------------------------- JSDoc inline links

/// How many identical links the generated comment carries. Under
/// `MAX_DOC_LINKS_PER_FILE`, and large enough that a per-link resolution cost
/// (or a per-link module load) would show up.
const REPEATED_LINKS: usize = 200;

/// How many unrelated project documents sit beside the linked one, so a
/// whole-project scan would be visible as module loads proportional to the
/// project rather than to the links.
const UNRELATED_FILES: usize = 40;

/// The module a repeated link names, and its exported declaration.
const TARGET_REL: &str = "entry/src/main/ets/pages/Target.ets";
/// The document whose long comment carries [`REPEATED_LINKS`] links, and the
/// URI the request asks about.
const LINKED_REL: &str = "entry/src/main/ets/pages/Linked.ets";

/// One long documentation comment whose every line is the same
/// `module:symbol` link — the shape a generated or exhaustively documented
/// declaration carries — followed by one ordinary declaration.
fn linked_page(links: usize) -> String {
    let mut source = String::from("/**\n");
    for index in 0..links {
        source.push_str(&format!(" * {{@link ./Target:util}} line {index}\n"));
    }
    source.push_str(" */\nexport const page = 1;\n");
    source
}

/// A long comment of repeated links: the token count is exactly the links'
/// own sub-ranges, the resolution count is bounded by the modules actually
/// involved (not by the project's size), the shared index is reused by a repeat
/// request, and no query IO happens.
///
/// Every part of that is asserted rather than printed:
///
/// * the token count is a literal — one `namespace` per link's specifier and one
///   `variable` per resolved declaration, plus the file's own declaration — so a
///   dropped, duplicated or overlapped sub-range fails;
/// * the module loads the request performs are bounded by the two modules it
///   actually involves, while the fixture project holds [`UNRELATED_FILES`]
///   more: a whole-project occurrences scan cannot fit under that bound;
/// * the repeat request performs strictly fewer loads than the cold one —
///   the doc-link index is memoized per snapshot — and the parse cache turns
///   the repeat into a hit;
/// * `provider_reads()` does not move across either call.
#[test]
fn a_long_comment_of_repeated_links_stays_within_its_budget() {
    let mut fixture = SdkFixture::new()
        .project_file(TARGET_REL, "export const util = 1;\n")
        .project_file(LINKED_REL, linked_page(REPEATED_LINKS));
    for index in 0..UNRELATED_FILES {
        fixture = fixture.project_file(
            format!("entry/src/main/ets/pages/Unrelated{index}.ets"),
            format!("export const value{index} = {index};\n"),
        );
    }
    let materialized = fixture.materialize().expect("the fixture materializes");
    let io = materialized.mem_io();
    let project = Arc::new(
        ProjectModel::discover_with_error(&materialized.project_root)
            .expect("the fixture project discovers"),
    );
    let sdk = Arc::new(SdkModel::load(io.as_ref(), materialized.sdk_root.clone()));
    let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
    host.preload_project();
    let snapshot = host.snapshot();
    let linked: PathBuf = materialized.path(LINKED_REL);
    let uri = path_to_uri(&linked);

    let counters = snapshot.query_counters();
    let reads_before = snapshot.provider_reads();
    let loads_before = counters.executions(QueryKind::ModuleGraphLoad);
    let parses_before = counters.executions(QueryKind::Parse);

    let (cold, cold_elapsed, cold_peak, _) = measure(|| semantic_tokens(&snapshot, &uri));
    let cold = cold.expect("the published document answers");
    let count = token_count(&cold);
    let cold_loads = counters.executions(QueryKind::ModuleGraphLoad) - loads_before;

    let (warm, warm_elapsed, warm_peak, _) = measure(|| semantic_tokens(&snapshot, &uri));
    let warm = warm.expect("the repeated request answers");
    let warm_loads = counters.executions(QueryKind::ModuleGraphLoad) - loads_before - cold_loads;
    let parses = counters.executions(QueryKind::Parse) - parses_before;

    println!(
        "inline-link semantic tokens: links={REPEATED_LINKS} unrelated={UNRELATED_FILES} \
         tokens={count} cold_loads={cold_loads} warm_loads={warm_loads} parses={parses} \
         cold={cold_elapsed:?} cold_peak={cold_peak} warm={warm_elapsed:?} warm_peak={warm_peak}"
    );

    // One `namespace` token per link's specifier (`./Target`, eight units) and
    // one `variable` token per link's resolved declaration (`util`, four
    // units), plus the document's own `page` declaration.
    assert_eq!(
        count,
        2 * REPEATED_LINKS + 1,
        "every repeated link contributes its module and symbol sub-ranges exactly once"
    );
    assert_eq!(count, token_count(&warm), "the answer is stable");
    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "a semantic-tokens request performs no provider read"
    );
    // The request loads the document itself (once for the request context, once
    // for the shared doc-link build) and the module the links name — never the
    // fixture's other {UNRELATED_FILES} documents.
    assert!(
        cold_loads <= 4,
        "the cold call loaded {cold_loads} modules; a whole-project scan would \
         exceed the bound with {UNRELATED_FILES} unrelated documents present"
    );
    assert_eq!(
        parses, 2,
        "the cold call parses the document and the module its links name"
    );
    assert!(
        warm_loads < cold_loads,
        "the repeat reuses the snapshot's doc-link index: {warm_loads} loads against {cold_loads}"
    );
    for (label, elapsed) in [("cold", cold_elapsed), ("warm", warm_elapsed)] {
        assert!(
            elapsed <= MAX_ELAPSED,
            "the {label} inline-link call took {elapsed:?}, past the {MAX_ELAPSED:?} ceiling"
        );
    }
    for (label, peak) in [("cold", cold_peak), ("warm", warm_peak)] {
        assert!(
            peak <= MAX_PEAK_BYTES,
            "the {label} inline-link call peaked at {peak} bytes, past the {MAX_PEAK_BYTES}-byte ceiling"
        );
    }
}
