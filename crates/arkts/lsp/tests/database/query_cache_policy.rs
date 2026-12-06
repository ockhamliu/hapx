//! What the cross-request parse cache keeps, and what a bulk scan is allowed
//! to displace.
//!
//! A 6003-line target is accounted at tens of megabytes against the 256 MiB
//! default budget, so a planning pass over six targets that all miss leaves
//! `len = 1` and `Parse {6, 0}`: the check half then re-parses five of the six.
//! Two independent defects share that shape:
//!
//! * **admission** — every parse entered one LRU list, so a bulk scan (a
//!   project-wide planning/check/rename enumeration) was indistinguishable
//!   from an interactive ask and could evict the very working set the next
//!   request needs;
//! * **budget** — a budget that holds about one file of the measured shape
//!   makes every scan self-evicting.
//!
//! This file pins the fixes as falsifiable statements. The contracts the fix
//! must not weaken stay pinned in `tests/database/query_cache.rs` and
//! `tests/database/query_counters.rs`: eviction never changes an answer, the cache stays
//! bounded, hits and misses stay observable through [`QueryKind::Parse`],
//! `provider_reads()` keeps its meaning, and no new IO appears on any query
//! path.
//!
//! # The admission and budget pins
//!
//! * [`a_bulk_scan_does_not_evict_the_interactive_working_set`] — after a
//!   ten-file sweep under a three-entry budget, the open document that was
//!   warm *before* the sweep is still a hit, and so is a closed file whose
//!   reuse was already demonstrated once.
//! * [`the_default_budget_holds_the_measured_six_file_working_set`] — the
//!   default budget divided by the accounted size of one measured 6003-line
//!   target is at least six, so the default holds the whole six-target
//!   planning+check working set; a fresh default cache retains nothing.
//! * [`the_default_budget_serves_a_planning_check_flow_that_a_one_entry_budget_cannot`]
//!   — planning `{6, 0}` then check `{0, 6}` with zero evictions at the default
//!   budget, and the same flow served `{6, 0}` at a one-entry budget.
//!
//! # The tier and bounding pins
//!
//! * [`the_open_entry_survives_the_sweep_that_evicts_the_closed_one`] — one
//!   budget and one sweep over two runs that differ only in whether the warm
//!   file is open: the closed entry is evicted and re-parsed, the open entry
//!   survives with an exact two-entry state and nine evictions.
//! * [`the_cache_protects_the_open_entry_at_the_budget_that_evicts_the_closed_one`]
//!   — the same causal control on a six-file sweep, with every [`QueryKind`]
//!   except `Parse` matching a cache-off run, plus the one-entry budget where
//!   the protected share demotes and the entry is evicted as a hit-rate fact,
//!   never an answer.
//! * [`every_budget_bounds_the_cache_and_never_changes_an_answer`] — the
//!   degenerate budgets (`0`, `1`, `entry / 2`, `entry - 1`): the protected
//!   share is under one entry there, so this is where an admission/promotion
//!   loop could fail to terminate or overrun. Every budget asserts the byte
//!   bound, the share bound, the segment bookkeeping
//!   (`protected_len + probationary_len == len`), the accounting identity
//!   (`resident_bytes == len * entry`) and answer equality with cache-off.
//! * [`the_protected_share_is_a_demotion_not_a_drop`] — an entry bigger than
//!   the share stays resident and answering; a second protected admission
//!   demotes the LRU protected entry instead of dropping it; a promotion
//!   re-enforces the cap; and a six-document admission storm leaves the exact
//!   LRU survivors `{u3, u4, u5}` with `evictions == 3`.
//! * [`a_closed_file_is_never_admitted_protected_and_the_index_build_stays_probationary`]
//!   — a closed path's parse is probationary; a `WorkspaceIndex::build` over an
//!   eleven-file table parses ten files, is served exactly one hit (the open
//!   document), leaves `protected_len == 1` and cannot evict the open document
//!   while evicting eight table entries.
//! * [`promotion_is_idempotent_bounded_and_survives_the_sweep`] — 100 hits on
//!   one promoted entry move nothing and the promoted entry then survives a
//!   nine-file sweep that evicts eight.
//! * [`the_eviction_order_is_a_function_of_the_access_sequence`] — two runs of
//!   the mixed open/closed sequence produce byte-identical state and exact
//!   survivor vectors, with the tier logic participating.
//! * [`a_mixed_workload_answers_identically_with_the_cache_off_on_and_evicted`]
//!   — answers are equal under an edit, a revision bump with identical text, a
//!   save/close, a re-publication and a forced eviction, and every
//!   [`QueryKind`] except `Parse` has identical counters.
//! * [`the_cache_never_grows_past_its_budget_across_revisions`] — thirty
//!   edited revisions keep the byte bound, the accounting identity and
//!   `len <= budget / entry`.
//! * [`the_retained_text_comparison_owns_the_identical_key_case`] — driven
//!   directly on the public cache API: an identical key over different text
//!   misses and promotes nothing, and a re-admission answers the new text only.
//!
//! # Measurement harness
//!
//! [`measure_the_policy_on_generated_corpora`] is a measurement tool and is not
//! part of CI, so it is `#[ignore]`d: it generates two
//! corpora (six 6003-line targets; 400 small units), runs the measured flows on
//! each of them, and prints the [`QueryKind::Parse`] counters that decide
//! whether the cache pays for itself. Only its two contract invariants are
//! assertions — every flow's answers equal a cache-off run's, and no measured
//! flow performs provider IO — while every printed number (counters, capacity,
//! timings) is informational and never gates. The generators are
//! [`generated_target`] (the 6003-line shape) and [`generated_unit`] (the
//! 400-file shape); the corpus root is `$HAPX_CACHE_POLICY_CORPUS` when set and
//! a fresh temporary directory otherwise.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::query::{
    CacheTier, DEFAULT_PARSE_CACHE_BYTES, ParseCache, ParseKey, ParsedFile, QueryKind, QueryStat,
};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::analysis::workspace_index::WorkspaceIndex;
use arkts_lsp::base_db::{InputTransaction, MemLoaderIo};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{ParseConfig, parse_with_config};
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::snapshot::host_with;

// ---------------------------------------------------------------- fixture

const ETS: &str = "/r2policy/project/entry/src/main/ets";
const MAIN: &str = "/r2policy/project/entry/src/main/ets/main.ets";
const LIB: &str = "/r2policy/project/entry/src/main/ets/lib.ets";
const BIG: &str = "/r2policy/project/entry/src/main/ets/big.ets";
const DENSE: &str = "/r2policy/project/entry/src/main/ets/dense.ets";

/// Every fixture file has this text length and this shape, so one entry's
/// accounted size is every entry's size: the arithmetic in the pin below is
/// about the policy, not about a size difference between the files.
fn scan_text(tag: char, index: usize) -> String {
    format!("export const {tag}{index}: number = {index};\n")
}

fn scan_paths() -> Vec<String> {
    (0..10).map(|index| format!("{ETS}/f{index}.ets")).collect()
}

fn project_with(source_root: &Path) -> Arc<ProjectModel> {
    let root = source_root
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .and_then(Path::parent)
        .unwrap_or(source_root);
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.to_path_buf(),
        workspace_uri: path_to_uri(root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.join("entry"),
            source_root: source_root.to_path_buf(),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "query-cache-policy".to_string(),
    })
}

fn project() -> Arc<ProjectModel> {
    project_with(Path::new(ETS))
}

/// The provider of the policy fixture: the open document's file, one closed
/// file used for the demonstrated-reuse half of the pin, and ten files the
/// sweep reads.
fn scan_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, scan_text('m', 0));
    io.add_file(LIB, scan_text('l', 0));
    for (index, path) in scan_paths().iter().enumerate() {
        io.add_file(path.clone(), scan_text('v', index));
    }
    io
}

// divergence: the signature differs from arkts_lsp_test_support::protocol::request (arity or return type).
/// One request: a fresh module graph over `snapshot`, loading `paths` in order.
fn request(snapshot: &AnalysisSnapshot, paths: &[&str]) -> Vec<bool> {
    let graph = ModuleGraph::new(snapshot);
    paths
        .iter()
        .map(|path| graph.load(Path::new(path)).is_some())
        .collect()
}

fn stat(snapshot: &AnalysisSnapshot, kind: QueryKind) -> QueryStat {
    snapshot.query_stat(kind)
}

fn delta(before: QueryStat, after: QueryStat) -> QueryStat {
    QueryStat::new(
        after.executions - before.executions,
        after.hits - before.hits,
    )
}

// ------------------------------------------------------- admission policy

/// **The interactive working set survives a bulk scan.**
///
/// The sequence is shrunk to a three-entry budget so the sweep *must* evict:
/// warm the working set (an open document, plus one closed file asked twice so
/// its reuse is demonstrated), sweep ten project files through one module
/// graph, then ask for the working set again.
///
/// The contract is the [`QueryKind::Parse`] delta of that last ask: two hits
/// and zero executions. The scan's own answers are pinned equal to a cache-off
/// run's, so a policy that "protects" by answering from a different parse
/// cannot pass, and the eviction count is pinned non-zero so a budget that
/// simply fits everything cannot pass either — the point is what the cache
/// chooses to drop, not that nothing was dropped.
#[test]
fn a_bulk_scan_does_not_evict_the_interactive_working_set() {
    let io = scan_io();
    let paths = scan_paths();
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let seeds: Vec<PathBuf> = paths
        .iter()
        .map(PathBuf::from)
        .chain([PathBuf::from(LIB)])
        .collect();

    // One entry's accounted size, measured on an unbounded cache. Every
    // fixture file has the same shape, so this is the size of every entry. The
    // file is published first: a query cannot read (`R1-NO-QUERY-IO`), so the
    // measurement request must resolve from a frozen input.
    let entry_bytes = {
        let mut host = host_with(project(), io.clone());
        host.load_reachable(&[PathBuf::from(&paths[0])]);
        let snapshot = host.snapshot();
        assert_eq!(request(&snapshot, &refs[..1]), vec![true]);
        assert_eq!(snapshot.parse_cache().len(), 1);
        snapshot.parse_cache().resident_bytes()
    };

    // The reference answers, with caching switched off: the policy may change
    // what is resident, never what a load answers.
    let reference = {
        let mut host = host_with(project(), io.clone()).with_parse_cache_budget(0);
        host.load_reachable(&seeds);
        let snapshot = host.snapshot();
        assert_eq!(request(&snapshot, &refs), vec![true; 10]);
        module_answers(&snapshot, &refs)
    };

    // A three-entry budget: the sweep is over budget by construction.
    let mut host = host_with(project(), io).with_parse_cache_budget(3 * entry_bytes);
    host.open_document(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        scan_text('m', 0),
    ));
    let report = host.load_reachable(&seeds);
    assert!(report.failures.is_empty(), "the fixture publishes cleanly");
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.parse_cache().len(),
        0,
        "a load does not seed the parse cache"
    );

    // The working set, warm before the sweep: the open document (the client's
    // own statement of what the user is working on) and one closed file whose
    // reuse has been demonstrated by a second ask.
    let open_before = snapshot
        .parse_file(Path::new(MAIN))
        .expect("the overlay parses");
    let closed_before = snapshot
        .parse_file(Path::new(LIB))
        .expect("the closed file parses");
    assert!(snapshot.parse_file(Path::new(LIB)).is_some());
    assert_eq!(
        stat(&snapshot, QueryKind::Parse),
        QueryStat::new(2, 1),
        "two files parsed once each, one repeat served by the memo"
    );

    // The bulk scan.
    assert_eq!(request(&snapshot, &refs), vec![true; 10], "the sweep loads");
    let swept = stat(&snapshot, QueryKind::Parse);
    assert_eq!(
        swept,
        QueryStat::new(12, 1),
        "the sweep parsed ten files and was served no hit for them"
    );
    assert!(
        snapshot.parse_cache().evictions() > 0,
        "the sweep is over budget: it must have evicted something, otherwise \
         this pin says nothing about admission"
    );
    // Deliberately no assertion on the cache's segment accessors here: the
    // mechanism this pin proves is behavioural — the two entries survive while
    // the sweep's own inserts are what the sweep evicted.

    // The ask that is the pin.
    let before = stat(&snapshot, QueryKind::Parse);
    let open_after = snapshot
        .parse_file(Path::new(MAIN))
        .expect("the overlay parses");
    let closed_after = snapshot
        .parse_file(Path::new(LIB))
        .expect("the closed file parses");
    assert_eq!(
        delta(before, stat(&snapshot, QueryKind::Parse)),
        QueryStat::new(0, 2),
        "after a ten-file sweep, a working set that was warm before it must \
         still be served as hits — the open document's parse must be protected \
         and the closed file's reuse must have promoted it (measured {} \
         resident bytes of a {} byte budget, {} evictions)",
        snapshot.parse_cache().resident_bytes(),
        snapshot.parse_cache().budget_bytes(),
        snapshot.parse_cache().evictions()
    );
    assert!(
        Arc::ptr_eq(&open_before, &open_after) && Arc::ptr_eq(&closed_before, &closed_after),
        "a hit hands back the allocation the miss built, not a rebuild"
    );

    // The sweep itself answered exactly like a cache-off run, and no query
    // reached the provider.
    assert_eq!(module_answers(&snapshot, &refs), reference);
    assert_eq!(snapshot.provider_reads(), 0);
    assert!(
        snapshot.parse_cache().resident_bytes() <= 3 * entry_bytes,
        "the policy is still bounded by its byte budget"
    );
}

// ------------------------------------------------------------ the budget

/// A synthetic ArkTS target of exactly `lines` lines: imports, interfaces,
/// classes with a constructor and method bodies, functions with loops and
/// branches, template literals, array and object literals, and string/number
/// constants.
///
/// The generator is deterministic and needs no fixture files: it is the one
/// definition behind both the capacity pin and the `#[ignore]`d measurement.
fn generated_target(lines: usize) -> String {
    let mut body: Vec<String> = Vec::new();
    let mut unit = 0usize;
    while body.len() < lines {
        match unit % 4 {
            0 => {
                body.push(format!("export interface Outline{unit} {{"));
                for field in 0..5 {
                    body.push(format!("  field{field}: number;"));
                }
                body.push("  optional?: string;".to_string());
                body.push(format!("  nested?: Outline{};", unit.saturating_sub(4)));
                body.push("}".to_string());
                body.push(String::new());
            }
            1 => {
                body.push(format!("export class Widget{unit} {{"));
                body.push("  private accumulatedTotal: number = 0;".to_string());
                body.push(
                    "  constructor(public readonly name: string, seed: number) {".to_string(),
                );
                body.push("    this.accumulatedTotal = seed + 1;".to_string());
                body.push("  }".to_string());
                body.push("  compute(input: number): number {".to_string());
                body.push("    let accumulator: number = this.accumulatedTotal;".to_string());
                body.push("    for (let i = 0; i < input; i++) {".to_string());
                body.push(format!(
                    "      accumulator += i * 3 + this.accumulatedTotal % {} + {};",
                    unit % 97 + 1,
                    unit % 31
                ));
                body.push("      if (accumulator > 1000) {".to_string());
                body.push("        accumulator = accumulator % 1000;".to_string());
                body.push("      }".to_string());
                body.push("    }".to_string());
                body.push("    return accumulator;".to_string());
                body.push("  }".to_string());
                body.push("  describe(): string {".to_string());
                body.push(
                    "    return `widget ${this.name} total ${this.accumulatedTotal}`;".to_string(),
                );
                body.push("  }".to_string());
                body.push("}".to_string());
                body.push(String::new());
            }
            2 => {
                body.push(format!(
                    "export function compute{unit}(left: number, right: number): number {{"
                ));
                body.push(
                    "  const table: number[] = [left, right, left + right, left * right];"
                        .to_string(),
                );
                body.push("  let sum: number = 0;".to_string());
                body.push("  for (const item of table) {".to_string());
                body.push("    sum += item;".to_string());
                body.push("  }".to_string());
                body.push(
                    "  const config: Record<string, number> = { a: left, b: right, c: sum };"
                        .to_string(),
                );
                body.push("  return sum + config.a + config.b + config.c;".to_string());
                body.push("}".to_string());
                body.push(String::new());
            }
            _ => {
                body.push(format!(
                    "export const constant{unit}: number = {unit} * 3 + 1;"
                ));
                body.push(format!(
                    "export const label{unit}: string = `unit {unit} of the measured target`;"
                ));
                body.push(format!(
                    "export const table{unit}: number[] = [1, 2, 3, 5, 8, 13, 21, 34, 55, 89];"
                ));
                body.push(String::new());
            }
        }
        unit += 1;
    }
    // The header comment is the first line, so the target has exactly `lines`.
    body.truncate(lines - 1);
    let mut text = String::from("// synthetic measured target\n");
    for line in &body {
        text.push_str(line);
        text.push('\n');
    }
    text
}

/// One file of the many-file corpus: an import, an interface, a class with
/// three method bodies, two constants and a factory, about 60 lines.
fn generated_unit(index: usize) -> String {
    format!(
        "import {{ value0 as dependency }} from './unit000';\n\
         export interface Unit{index} {{\n\
         \x20 id: number;\n\
         \x20 name: string;\n\
         \x20 tags: string[];\n\
         \x20 nested: Record<string, number>;\n\
         }}\n\
         export class Handler{index} {{\n\
         \x20 private accumulatedTotal: number = 0;\n\
         \x20 private readonly label: string = 'handler{index}';\n\
         \x20 constructor(public readonly unit: Unit{index}) {{\n\
         \x20   this.accumulatedTotal = unit.id + dependency;\n\
         \x20 }}\n\
         \x20 handle(): string {{\n\
         \x20   let accumulator: number = this.accumulatedTotal;\n\
         \x20   for (let i = 0; i < 4; i++) {{\n\
         \x20     accumulator += i * 3 + this.unit.id;\n\
         \x20     if (accumulator > 100) {{\n\
         \x20       accumulator = accumulator % 100;\n\
         \x20     }} else {{\n\
         \x20       accumulator = accumulator + 1;\n\
         \x20     }}\n\
         \x20   }}\n\
         \x20   return `handled ${{this.unit.name}} ${{accumulator}}`;\n\
         \x20 }}\n\
         \x20 describe(): string {{\n\
         \x20   return `${{this.label}} for ${{this.unit.tags.length}}`;\n\
         \x20 }}\n\
         \x20 summarize(scale: number): number {{\n\
         \x20   const table: number[] = [scale, this.unit.id, this.unit.tags.length];\n\
         \x20   let sum: number = this.accumulatedTotal;\n\
         \x20   for (const item of table) {{\n\
         \x20     sum += item * scale;\n\
         \x20   }}\n\
         \x20   return sum + this.unit.nested.fallback;\n\
         \x20 }}\n\
         }}\n\
         export const value{index}: number = {index};\n\
         export const label{index}: string = `unit {index} of the sweep`;\n\
         export function make{index}(): Unit{index} {{\n\
         \x20 const config: Record<string, number> = {{ id: {index}, fallback: 1 }};\n\
         \x20 return {{ id: config.id, name: 'unit{index}', tags: ['a', 'b'], nested: config }};\n\
         }}\n"
    )
}

/// **The default budget holds the measured working set.**
///
/// A realistic planning+check working set is six targets of one 6003-line file
/// each. This pin parses one target of that shape, reads the cache's own
/// accounting for it, and asserts that the default budget divided by that
/// number is at least six — i.e. the default is sized so the whole pass fits,
/// with the open interactive files on top.
///
/// The accounting is the cache's, not a re-derivation, so the pin moves with
/// the one number the budget is spent in. The parse itself is asserted to be a
/// real one — a lowered outline of the expected size, in an outline of the
/// expected line count, at a realistic bytes-per-source-byte rate — so a
/// degenerate parse cannot satisfy the capacity claim by being cheap.
#[test]
fn the_default_budget_holds_the_measured_six_file_working_set() {
    // A fresh default cache is a bound, not a reservation.
    let fresh = ParseCache::with_default_budget();
    assert_eq!(
        fresh.budget_bytes(),
        DEFAULT_PARSE_CACHE_BYTES,
        "the default budget is the documented constant"
    );
    assert_eq!(
        (fresh.len(), fresh.resident_bytes(), fresh.evictions()),
        (0, 0, 0),
        "a fresh default-budget cache retains nothing — the bound is not an \
         allocation"
    );
    assert_eq!(
        fresh.protected_cap(),
        DEFAULT_PARSE_CACHE_BYTES - DEFAULT_PARSE_CACHE_BYTES / 4,
        "the protected share is three quarters of the budget"
    );
    drop(fresh);

    let text = generated_target(6003);
    assert_eq!(
        text.lines().count(),
        6003,
        "the generated target is the measured line count"
    );
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(BIG, text.clone());

    let mut host = host_with(project(), io);
    let report = host.load_reachable(&[PathBuf::from(BIG)]);
    assert!(report.failures.is_empty(), "the fixture publishes cleanly");
    let snapshot = host.snapshot();

    let parsed = snapshot
        .parse_file(Path::new(BIG))
        .expect("the target parses");
    assert!(
        parsed.output.module.items.len() >= 50,
        "the target lowers a real outline: {} items",
        parsed.output.module.items.len()
    );
    assert_eq!(snapshot.parse_cache().len(), 1, "one target, one entry");
    let accounted = snapshot.parse_cache().resident_bytes();
    let source_bytes = text.len();
    let capacity = DEFAULT_PARSE_CACHE_BYTES / accounted;
    let bytes_per_source_byte = accounted as f64 / source_bytes as f64;
    println!(
        "[capacity] source_bytes={source_bytes} accounted_bytes={accounted} \
         bytes_per_source_byte={bytes_per_source_byte:.1} \
         default_budget_bytes={DEFAULT_PARSE_CACHE_BYTES} capacity_files={capacity}"
    );

    assert!(
        accounted >= source_bytes,
        "an entry is at least its retained text: {accounted} vs {source_bytes}"
    );
    // The measured shape is what makes the capacity claim mean anything: a
    // realistic target accounts tens of bytes per source byte (this generator
    // measures at ~87), and a "parse" that produced a handful of tokens would
    // otherwise satisfy `capacity >= 6` while caching nothing real.
    assert!(
        bytes_per_source_byte >= 40.0,
        "the measured target must account at the measured rate \
         ({bytes_per_source_byte:.1} B per source byte here); a cheaper parse \
         would make the capacity below hollow"
    );
    assert!(
        capacity >= 6,
        "the default budget must hold the measured six-target working set (one \
         6003-line target is accounted at {accounted} bytes, so the \
         {DEFAULT_PARSE_CACHE_BYTES}-byte default holds {capacity} of them)"
    );

    // The second ask over the same target is the hit the budget is spent for.
    let before = stat(&snapshot, QueryKind::Parse);
    assert!(snapshot.parse_file(Path::new(BIG)).is_some());
    assert_eq!(
        delta(before, stat(&snapshot, QueryKind::Parse)),
        QueryStat::new(0, 1)
    );

    // The adversarial end of the rate: a source of one-character tokens still
    // leaves the default able to hold at least one file.
    let dense = ";".repeat(100_000);
    let dense_io = Arc::new(MemLoaderIo::new());
    dense_io.add_file(DENSE, dense.clone());
    let mut host = host_with(project(), dense_io);
    let report = host.load_reachable(&[PathBuf::from(DENSE)]);
    assert!(
        report.failures.is_empty(),
        "the dense file publishes cleanly"
    );
    let snapshot = host.snapshot();
    assert!(snapshot.parse_file(Path::new(DENSE)).is_some());
    let dense_bytes = snapshot.parse_cache().resident_bytes();
    assert!(
        DEFAULT_PARSE_CACHE_BYTES / dense_bytes >= 1,
        "the default must hold at least one file of any shape this small \
         (accounted {dense_bytes} for {} source bytes)",
        dense.len()
    );
}

// ------------------------------------------------------ the tier fixture
//
// Every fixture text below has the same shape and the same length, so every
// entry is accounted at the same number of bytes and every byte assertion is
// exact rather than approximate.

const TIER_ETS: &str = "/tier-policy/project/entry/src/main/ets";
const SWEEP: usize = 10;
const EXTRA_DOCS: usize = 6;

fn file_path(name: &str) -> String {
    format!("{TIER_ETS}/{name}.ets")
}

/// `value` must be one decimal digit (0..=9) for every fixture text to have
/// the same length.
fn unit_text(value: usize) -> String {
    format!("export const value{value}: number = {value};\n")
}

fn sweep_paths() -> Vec<String> {
    (0..SWEEP)
        .map(|index| file_path(&format!("f{index}")))
        .collect()
}

fn watch_path() -> String {
    file_path("w0")
}

fn extra_path(index: usize) -> String {
    file_path(&format!("u{index}"))
}

/// The whole fixture corpus: ten swept files, one watched file, six files the
/// demotion storm opens.
fn fixture_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    for (index, path) in sweep_paths().iter().enumerate() {
        io.add_file(path.clone(), unit_text(index));
    }
    io.add_file(watch_path(), unit_text(0));
    for index in 0..EXTRA_DOCS {
        io.add_file(extra_path(index), unit_text(index));
    }
    io
}

/// The workspace-index table: the watched file plus the ten swept ones, and
/// nothing else, so the build's parse count is exactly the table's size.
fn table_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    for (index, path) in sweep_paths().iter().enumerate() {
        io.add_file(path.clone(), unit_text(index));
    }
    io.add_file(watch_path(), unit_text(0));
    io
}

fn every_path() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = sweep_paths().into_iter().map(PathBuf::from).collect();
    paths.push(PathBuf::from(watch_path()));
    for index in 0..EXTRA_DOCS {
        paths.push(PathBuf::from(extra_path(index)));
    }
    paths
}

/// The workspace-index table's paths (the ten swept files plus the watched one).
fn table_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = sweep_paths().into_iter().map(PathBuf::from).collect();
    paths.push(PathBuf::from(watch_path()));
    paths
}

/// A host whose provider texts are all published, so a later parse of any
/// seeded path is served by the published inputs and `provider_reads()` must
/// stay zero. A load itself seeds no parse entry (asserted at every call site).
fn published_host(io: Arc<MemLoaderIo>, budget: usize, seeds: &[PathBuf]) -> AnalysisHost {
    let mut host = host_with(project_with(Path::new(TIER_ETS)), io).with_parse_cache_budget(budget);
    let report = host.load_reachable(seeds);
    assert!(report.failures.is_empty(), "the fixture publishes cleanly");
    assert_eq!(
        host.snapshot().parse_cache().len(),
        0,
        "a load must not seed the parse cache"
    );
    host
}

fn open(host: &mut AnalysisHost, name: &str, version: i32, text: String) {
    let path = file_path(name);
    host.open_document(Document::from_path(
        path_to_uri(Path::new(&path)),
        Path::new(&path),
        version,
        text,
    ));
}

/// One request: a fresh module graph over `snapshot`, loading `paths` in order.
fn load_all(snapshot: &AnalysisSnapshot, paths: &[String]) -> Vec<bool> {
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    request(snapshot, &refs)
}

/// The observable answer of one module: its sorted export names and its item
/// count. Text-independent of the cache, so two runs that answer differently
/// were served from different texts.
fn answer(snapshot: &AnalysisSnapshot, path: &str) -> String {
    module_answers(snapshot, &[path])
        .into_iter()
        .next()
        .expect("one path, one answer")
}

fn answers(snapshot: &AnalysisSnapshot, paths: &[String]) -> Vec<String> {
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    module_answers(snapshot, &refs)
}

/// The accounted size of one fixture entry, measured on an unbounded cache.
/// Every fixture entry is the same size (see [`unit_text`]), so this is the
/// size of every entry the pins below reason about.
fn entry_bytes(io: Arc<MemLoaderIo>, seeds: &[PathBuf]) -> usize {
    let host = published_host(io, usize::MAX, seeds);
    let snapshot = host.snapshot();
    assert!(snapshot.parse_file(Path::new(&file_path("f0"))).is_some());
    assert_eq!(snapshot.parse_cache().len(), 1, "one file, one entry");
    let bytes = snapshot.parse_cache().resident_bytes();
    assert!(bytes > 0, "an entry costs bytes");
    bytes
}

/// The cache state every ordering pin reads, in one tuple.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CacheState {
    len: usize,
    protected_len: usize,
    probationary_len: usize,
    protected_bytes: usize,
    resident_bytes: usize,
    evictions: usize,
}

fn state(snapshot: &AnalysisSnapshot) -> CacheState {
    let cache = snapshot.parse_cache();
    CacheState {
        len: cache.len(),
        protected_len: cache.protected_len(),
        probationary_len: cache.probationary_len(),
        protected_bytes: cache.protected_bytes(),
        resident_bytes: cache.resident_bytes(),
        evictions: cache.evictions(),
    }
}

/// The resident paths of a snapshot, read through `holds_path` in a fixed
/// order — the observable form of "which entries survived".
fn resident_paths(snapshot: &AnalysisSnapshot, names: &[String]) -> Vec<bool> {
    names
        .iter()
        .map(|name| snapshot.parse_cache().holds_path(Path::new(name)))
        .collect()
}

fn all_names() -> Vec<String> {
    let mut names = sweep_paths();
    names.push(watch_path());
    for index in 0..EXTRA_DOCS {
        names.push(extra_path(index));
    }
    names
}

// -------------------------------------------------- the causal control

/// **One budget, one sweep, two runs — only the tier differs.**
///
/// The same host budget (`2 * entry`, with `9` evictions in both runs) and the
/// same ten-file sweep are run twice, once with the watched file parsed as a
/// closed file and once with it opened as a document. The closed run must
/// re-parse it (it is the sweep's LRU probationary victim); the open run must
/// be served a hit.
#[test]
fn the_open_entry_survives_the_sweep_that_evicts_the_closed_one() {
    let io = fixture_io();
    let entry = entry_bytes(io.clone(), &every_path());
    let budget = 2 * entry;
    assert!(
        budget < 11 * entry,
        "the corpus must not fit the budget, or the sweep says nothing"
    );
    let swept = sweep_paths();
    let watch = watch_path();

    // Run A — control: the watched file is closed.
    let closed = {
        let host = published_host(io.clone(), budget, &every_path());
        let snapshot = host.snapshot();
        assert!(snapshot.parse_file(Path::new(&watch)).is_some());
        assert_eq!(
            state(&snapshot).protected_len,
            0,
            "a closed file's parse is never admitted protected"
        );
        let before = stat(&snapshot, QueryKind::Parse);
        assert_eq!(load_all(&snapshot, &swept), vec![true; SWEEP]);
        assert_eq!(
            delta(before, stat(&snapshot, QueryKind::Parse)),
            QueryStat::new(SWEEP, 0),
            "the sweep really parsed its ten files"
        );
        let after_sweep = state(&snapshot);
        assert!(
            !snapshot.parse_cache().holds_path(Path::new(&watch)),
            "control: the closed working set is what the sweep evicts"
        );
        assert_eq!(
            resident_paths(&snapshot, &swept),
            vec![
                false, false, false, false, false, false, false, false, true, true
            ],
            "control: the sweep keeps only its own two newest entries"
        );
        let before = stat(&snapshot, QueryKind::Parse);
        assert!(snapshot.parse_file(Path::new(&watch)).is_some());
        let requery = delta(before, stat(&snapshot, QueryKind::Parse));
        let reference = answers(&snapshot, &all_names());
        (requery, after_sweep, reference)
    };
    assert_eq!(
        closed.0,
        QueryStat::new(1, 0),
        "control: after the sweep a closed watched file must be re-parsed"
    );
    assert_eq!(
        closed.1.evictions, 9,
        "control: one eviction per sweep insert after the budget is full"
    );

    // Run B — the watched file is an open document; nothing else differs.
    let open_run = {
        let mut host = published_host(io, budget, &every_path());
        open(&mut host, "w0", 1, unit_text(0));
        let snapshot = host.snapshot();
        assert!(snapshot.parse_file(Path::new(&watch)).is_some());
        assert_eq!(
            state(&snapshot).protected_len,
            1,
            "an open document's miss is admitted protected"
        );
        let before = stat(&snapshot, QueryKind::Parse);
        assert_eq!(load_all(&snapshot, &swept), vec![true; SWEEP]);
        assert_eq!(
            delta(before, stat(&snapshot, QueryKind::Parse)),
            QueryStat::new(SWEEP, 0),
            "the sweep parsed its ten files and was served no hit for them"
        );
        let after_sweep = state(&snapshot);
        assert!(
            snapshot.parse_cache().holds_path(Path::new(&watch)),
            "the open document's parse survives the sweep"
        );
        assert_eq!(
            resident_paths(&snapshot, &swept),
            vec![
                false, false, false, false, false, false, false, false, false, true
            ],
            "the sweep churns through its own class only"
        );
        let before = stat(&snapshot, QueryKind::Parse);
        assert!(snapshot.parse_file(Path::new(&watch)).is_some());
        let requery = delta(before, stat(&snapshot, QueryKind::Parse));
        let reference = answers(&snapshot, &all_names());
        assert_eq!(
            snapshot.provider_reads(),
            0,
            "every fixture text was published: no query may read"
        );
        (requery, after_sweep, reference)
    };
    assert_eq!(
        open_run.0,
        QueryStat::new(0, 1),
        "after the same sweep the open document is served without a new \
         execution (budget {budget} bytes, {} evictions)",
        open_run.1.evictions
    );
    assert_eq!(
        open_run.1,
        CacheState {
            len: 2,
            protected_len: 1,
            probationary_len: 1,
            protected_bytes: entry,
            resident_bytes: 2 * entry,
            evictions: 9,
        },
        "the sweep leaves the protected entry plus its own newest one"
    );
    assert_ne!(
        closed.0, open_run.0,
        "the tier decision is what the different answer is made of — the \
         budget and the access sequence are identical"
    );
    assert_eq!(
        closed.2, open_run.2,
        "the two runs answer identically; the tier moved no answer"
    );
}

// ------------------------------------------------------- degenerate budgets

/// **Every budget bounds the cache, and none of them changes an answer.**
///
/// The budgets include the ones where the protected share
/// (`budget - budget / 4`) is under one entry and where the budget itself is
/// under one entry: the admission path demotes and then evicts, and it must
/// terminate, stay inside both bounds, keep its segment bookkeeping honest and
/// still answer what a cache-off run answers.
#[test]
fn every_budget_bounds_the_cache_and_never_changes_an_answer() {
    let io = fixture_io();
    let entry = entry_bytes(io.clone(), &every_path());
    let swept = sweep_paths();
    let watch = watch_path();
    let names = all_names();
    let budgets = [
        0,
        1,
        entry / 2,
        entry - 1,
        entry,
        entry + 1,
        2 * entry,
        3 * entry,
        usize::MAX,
    ];

    let mut reference: Option<Vec<String>> = None;
    let mut observed: Vec<(usize, QueryStat)> = Vec::new();
    for budget in budgets {
        let mut host = published_host(io.clone(), budget, &every_path());
        open(&mut host, "w0", 1, unit_text(0));
        let snapshot = host.snapshot();
        assert!(snapshot.parse_file(Path::new(&watch)).is_some());
        let before = stat(&snapshot, QueryKind::Parse);
        assert_eq!(load_all(&snapshot, &swept), vec![true; SWEEP]);
        assert_eq!(
            delta(before, stat(&snapshot, QueryKind::Parse)),
            QueryStat::new(SWEEP, 0)
        );
        let before = stat(&snapshot, QueryKind::Parse);
        assert!(snapshot.parse_file(Path::new(&watch)).is_some());
        let requery = delta(before, stat(&snapshot, QueryKind::Parse));
        observed.push((budget, requery));

        let cache = snapshot.parse_cache();
        assert_eq!(cache.budget_bytes(), budget);
        assert!(
            cache.resident_bytes() <= budget,
            "budget {budget} holds {} resident bytes",
            cache.resident_bytes()
        );
        assert!(
            cache.protected_bytes() <= cache.protected_cap(),
            "budget {budget} holds {} protected bytes over a {} byte share",
            cache.protected_bytes(),
            cache.protected_cap()
        );
        assert_eq!(
            cache.protected_len() + cache.probationary_len(),
            cache.len(),
            "every resident entry is in exactly one segment at budget {budget}"
        );
        assert_eq!(
            cache.resident_bytes(),
            cache.len() * entry,
            "the accounting is the sum of its entries at budget {budget}"
        );
        assert_eq!(
            cache.protected_bytes(),
            cache.protected_len() * entry,
            "the protected account is the sum of its own entries at budget \
             {budget}"
        );
        assert_eq!(snapshot.provider_reads(), 0);
        let run = answers(&snapshot, &names);
        match &reference {
            Some(reference) => {
                assert_eq!(&run, reference, "budget {budget} changed an answer")
            }
            None => reference = Some(run),
        }
    }

    // The protection's own boundary, stated rather than assumed: the open
    // entry survives the sweep when the share can hold it (`0.75 * budget >=
    // entry`, i.e. `budget >= 4/3 * entry`); below that it is demoted and the
    // sweep's own entry takes the byte. Both are bounded and both answer.
    for (budget, requery) in &observed {
        println!("[budget] bytes={budget} requery={requery:?}");
        if *budget >= 2 * entry {
            assert_eq!(
                *requery,
                QueryStat::new(0, 1),
                "budget {budget} is at least two entries, so the protected \
                 entry must be served a hit after the sweep"
            );
        }
        if *budget == 0 {
            assert_eq!(
                *requery,
                QueryStat::new(1, 0),
                "a zero budget can never record a hit"
            );
        }
    }
}

// ------------------------------------------------------- the protected share

/// **The share demotes; it never drops.** An entry larger than the share but
/// smaller than the budget stays resident and keeps answering, a promotion
/// re-enforces the share, and a storm of protected admissions leaves exactly
/// the least recently used survivors the policy names.
#[test]
fn the_protected_share_is_a_demotion_not_a_drop() {
    let io = fixture_io();
    let entry = entry_bytes(io.clone(), &every_path());
    let watch = watch_path();

    // (a) One open document whose entry is larger than the share
    // (`budget - budget / 4 = 0.825 * entry < entry`): demoted, still resident.
    let budget = entry + entry / 10;
    let mut host = published_host(io.clone(), budget, &every_path());
    open(&mut host, "w0", 1, unit_text(0));
    let snapshot = host.snapshot();
    assert!(snapshot.parse_file(Path::new(&watch)).is_some());
    let demoted = state(&snapshot);
    assert_eq!(
        demoted,
        CacheState {
            len: 1,
            protected_len: 0,
            probationary_len: 1,
            protected_bytes: 0,
            resident_bytes: entry,
            evictions: 0,
        },
        "an over-share protected entry is demoted, not dropped"
    );
    assert!(
        snapshot.parse_cache().holds_path(Path::new(&watch)),
        "the demoted entry is still resident"
    );
    let before = stat(&snapshot, QueryKind::Parse);
    assert!(snapshot.parse_file(Path::new(&watch)).is_some());
    assert_eq!(
        delta(before, stat(&snapshot, QueryKind::Parse)),
        QueryStat::new(0, 1),
        "the demoted entry still answers"
    );
    assert_eq!(
        state(&snapshot),
        demoted,
        "the hit promoted it and the share demoted it again — promotion cannot \
         escape the share"
    );

    // (b) Two open documents at a two-entry budget: one protected entry fits
    // the share, so the second admission demotes the first and *nothing* is
    // evicted.
    let budget = 2 * entry;
    let mut host = published_host(io.clone(), budget, &every_path());
    open(&mut host, "w0", 1, unit_text(0));
    open(&mut host, "u0", 1, unit_text(0));
    let snapshot = host.snapshot();
    assert!(snapshot.parse_file(Path::new(&watch)).is_some());
    assert!(snapshot.parse_file(Path::new(&extra_path(0))).is_some());
    assert_eq!(
        state(&snapshot),
        CacheState {
            len: 2,
            protected_len: 1,
            probationary_len: 1,
            protected_bytes: entry,
            resident_bytes: 2 * entry,
            evictions: 0,
        },
        "the second protected admission demotes the LRU protected entry"
    );
    assert!(
        snapshot.parse_cache().holds_path(Path::new(&watch))
            && snapshot.parse_cache().holds_path(Path::new(&extra_path(0))),
        "both entries are resident: demotion is not eviction"
    );
    let before = stat(&snapshot, QueryKind::Parse);
    assert!(snapshot.parse_file(Path::new(&watch)).is_some());
    assert!(snapshot.parse_file(Path::new(&extra_path(0))).is_some());
    assert_eq!(
        delta(before, stat(&snapshot, QueryKind::Parse)),
        QueryStat::new(0, 2),
        "both entries still answer after the demotion"
    );
    assert_eq!(
        state(&snapshot).evictions,
        0,
        "a share demotion is not an eviction, however often it happens"
    );

    // (c) A storm: six open documents at a three-entry budget. Every admission
    // demotes the LRU protected entry and then evicts the LRU probationary one,
    // so the survivors are exactly the three most recently admitted files.
    let budget = 3 * entry;
    let mut host = published_host(io, budget, &every_path());
    let mut snapshot = host.snapshot();
    for index in 0..EXTRA_DOCS {
        open(&mut host, &format!("u{index}"), 1, unit_text(index));
        snapshot = host.snapshot();
        assert!(
            snapshot.parse_file(Path::new(&extra_path(index))).is_some(),
            "the storm's file {index} parses"
        );
    }
    let names: Vec<String> = (0..EXTRA_DOCS).map(extra_path).collect();
    assert_eq!(
        resident_paths(&snapshot, &names),
        vec![false, false, false, true, true, true],
        "the storm leaves exactly the three most recently used entries"
    );
    assert_eq!(
        state(&snapshot),
        CacheState {
            len: 3,
            protected_len: 2,
            probationary_len: 1,
            protected_bytes: 2 * entry,
            resident_bytes: 3 * entry,
            evictions: 3,
        },
        "the storm's exact state"
    );
    let survivors: Vec<String> = (3..EXTRA_DOCS).map(extra_path).collect();
    let evicted_names: Vec<String> = (0..3).map(extra_path).collect();
    let before = stat(&snapshot, QueryKind::Parse);
    for name in &survivors {
        assert!(snapshot.parse_file(Path::new(name)).is_some());
    }
    assert_eq!(
        delta(before, stat(&snapshot, QueryKind::Parse)),
        QueryStat::new(0, 3),
        "the three survivors answer as hits — nothing was lost"
    );
    let before = stat(&snapshot, QueryKind::Parse);
    for name in &evicted_names {
        assert!(snapshot.parse_file(Path::new(name)).is_some());
    }
    assert_eq!(
        delta(before, stat(&snapshot, QueryKind::Parse)),
        QueryStat::new(3, 0),
        "the three evicted entries re-parse — nothing was served stale"
    );

    // (d) The public admission path, directly: `admit(Protected)` over the
    // share demotes; it does not refuse the entry. The budget is (a)'s: larger
    // than the entry, smaller than `4/3 * entry`, so the share cannot hold it.
    let cache = ParseCache::new(entry + entry / 10);
    let key = ParseKey {
        path: PathBuf::from(&watch),
        input_revision: Some(3),
        file_revision: Some(1),
        source_root: None,
        config: ParseConfig::arkts(),
    };
    let text: Arc<str> = Arc::from(unit_text(0));
    cache.admit(
        key.clone(),
        Arc::new(ParsedFile::new(
            Arc::new(parse_with_config(&text, key.config)),
            text.clone().into(),
            Arc::new(key.clone()),
        )),
        CacheTier::Protected,
    );
    assert_eq!(cache.len(), 1, "a protected admission is never refused");
    assert_eq!(cache.protected_len(), 0, "it was demoted");
    assert_eq!(cache.evictions(), 0, "and not evicted");
    assert!(cache.get(&key, &text).is_some());
}

// --------------------------------------------------- the class rule

/// **A closed file is never protected, and an index build is all its own
/// class.** The build parses ten table files, is served exactly one hit (the
/// open document it must not evict), leaves `protected_len == 1` and evicts
/// eight entries while doing it.
#[test]
fn a_closed_file_is_never_admitted_protected_and_the_index_build_stays_probationary() {
    let io = table_io();
    let entry = entry_bytes(io.clone(), &table_paths());
    let watch = watch_path();

    // (a) A closed path's parse is probationary; only a hit promotes it.
    let host = published_host(io.clone(), usize::MAX, &table_paths());
    let snapshot = host.snapshot();
    let f0 = file_path("f0");
    assert!(snapshot.parse_file(Path::new(&f0)).is_some());
    assert_eq!(
        state(&snapshot).protected_len,
        0,
        "a closed file is never admitted protected"
    );
    assert_eq!(state(&snapshot).probationary_len, 1);
    let before = stat(&snapshot, QueryKind::Parse);
    assert!(snapshot.parse_file(Path::new(&f0)).is_some());
    assert_eq!(
        delta(before, stat(&snapshot, QueryKind::Parse)),
        QueryStat::new(0, 1),
        "the second ask is the hit"
    );
    assert_eq!(
        state(&snapshot).protected_len,
        1,
        "the hit is what promotes a closed file"
    );

    // (b) The workspace index over an eleven-file table, at a three-entry
    // budget, with one open document.
    let budget = 3 * entry;
    let mut host = published_host(io, budget, &table_paths());
    open(&mut host, "w0", 1, unit_text(0));
    let snapshot = host.snapshot();
    assert!(snapshot.parse_file(Path::new(&watch)).is_some());
    assert_eq!(state(&snapshot).protected_len, 1);

    let before = stat(&snapshot, QueryKind::Parse);
    let index = WorkspaceIndex::build(&snapshot);
    let build = delta(before, stat(&snapshot, QueryKind::Parse));
    assert_eq!(
        index.files().len(),
        11,
        "the table is the eleven fixture files"
    );
    assert_eq!(
        build,
        QueryStat::new(10, 1),
        "the build parsed the ten closed table files and was served exactly \
         one hit — the open document"
    );
    assert_eq!(
        state(&snapshot),
        CacheState {
            len: 3,
            protected_len: 1,
            probationary_len: 2,
            protected_bytes: entry,
            resident_bytes: 3 * entry,
            evictions: 8,
        },
        "a whole-table sweep admits nothing protected and evicts eight of its \
         own entries"
    );
    assert_eq!(
        resident_paths(&snapshot, &sweep_paths()),
        vec![
            false, false, false, false, false, false, false, false, true, true
        ],
        "the build's own LRU churn, exactly"
    );
    assert!(
        snapshot.parse_cache().holds_path(Path::new(&watch)),
        "the index build cannot evict the open document's parse"
    );
    let before = stat(&snapshot, QueryKind::Parse);
    assert!(snapshot.parse_file(Path::new(&watch)).is_some());
    assert_eq!(
        delta(before, stat(&snapshot, QueryKind::Parse)),
        QueryStat::new(0, 1),
        "the open document is still served after the build"
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

// -------------------------------------------------------- promotion

/// **Promotion is idempotent, bounded and load-bearing.** One hundred hits
/// move nothing; a promoted entry then survives a sweep whose own entries are
/// what it evicts.
#[test]
fn promotion_is_idempotent_bounded_and_survives_the_sweep() {
    let io = fixture_io();
    let entry = entry_bytes(io.clone(), &every_path());
    let budget = 2 * entry;
    let host = published_host(io, budget, &every_path());
    let snapshot = host.snapshot();
    let f0 = file_path("f0");

    assert!(snapshot.parse_file(Path::new(&f0)).is_some());
    assert_eq!(state(&snapshot).protected_len, 0);
    assert!(snapshot.parse_file(Path::new(&f0)).is_some());
    assert_eq!(
        state(&snapshot),
        CacheState {
            len: 1,
            protected_len: 1,
            probationary_len: 0,
            protected_bytes: entry,
            resident_bytes: entry,
            evictions: 0,
        },
        "the hit promoted the entry and moved its bytes into the share"
    );

    let before = stat(&snapshot, QueryKind::Parse);
    for _ in 0..100 {
        assert!(snapshot.parse_file(Path::new(&f0)).is_some());
    }
    assert_eq!(
        delta(before, stat(&snapshot, QueryKind::Parse)),
        QueryStat::new(0, 100),
        "one hundred hits, no execution"
    );
    assert_eq!(
        state(&snapshot),
        CacheState {
            len: 1,
            protected_len: 1,
            probationary_len: 0,
            protected_bytes: entry,
            resident_bytes: entry,
            evictions: 0,
        },
        "promotion is idempotent and bounded — repeated hits move no byte and \
         evict nothing"
    );

    let swept: Vec<String> = (1..SWEEP)
        .map(|index| file_path(&format!("f{index}")))
        .collect();
    let before = stat(&snapshot, QueryKind::Parse);
    assert_eq!(load_all(&snapshot, &swept), vec![true; SWEEP - 1]);
    assert_eq!(
        delta(before, stat(&snapshot, QueryKind::Parse)),
        QueryStat::new(SWEEP - 1, 0),
        "the sweep parsed its own nine files"
    );
    assert_eq!(
        state(&snapshot),
        CacheState {
            len: 2,
            protected_len: 1,
            probationary_len: 1,
            protected_bytes: entry,
            resident_bytes: 2 * entry,
            evictions: SWEEP - 2,
        },
        "the sweep evicted eight of its own entries and kept the promoted one"
    );
    assert!(
        snapshot.parse_cache().holds_path(Path::new(&f0)),
        "the promoted entry is still resident after the sweep"
    );
    let before = stat(&snapshot, QueryKind::Parse);
    assert!(snapshot.parse_file(Path::new(&f0)).is_some());
    assert_eq!(
        delta(before, stat(&snapshot, QueryKind::Parse)),
        QueryStat::new(0, 1),
        "a promoted closed file survives the sweep that evicts its class"
    );
}

// -------------------------------------------------------- determinism

/// **The eviction order is a function of the access sequence.** Two runs of
/// the mixed open/closed sequence leave byte-identical state and the same
/// survivors; the tier logic participates (the watched file is opened in one
/// run and closed in the other).
#[test]
fn the_eviction_order_is_a_function_of_the_access_sequence() {
    let io = fixture_io();
    let entry = entry_bytes(io.clone(), &every_path());
    let budget = 2 * entry;
    let swept = sweep_paths();
    let watch = watch_path();
    let names = all_names();

    let run = |opened: bool| {
        let mut host = published_host(io.clone(), budget, &every_path());
        if opened {
            open(&mut host, "w0", 1, unit_text(0));
        }
        let snapshot = host.snapshot();
        assert!(snapshot.parse_file(Path::new(&watch)).is_some());
        assert_eq!(load_all(&snapshot, &swept), vec![true; SWEEP]);
        // Read the survivors *before* the requery: the requery is itself an
        // access, and a miss re-admits the watched entry.
        let after_sweep = state(&snapshot);
        let survivors = resident_paths(&snapshot, &names);
        let before = stat(&snapshot, QueryKind::Parse);
        assert!(snapshot.parse_file(Path::new(&watch)).is_some());
        (
            after_sweep,
            survivors,
            delta(before, stat(&snapshot, QueryKind::Parse)),
            answers(&snapshot, &names),
        )
    };

    let open_first = run(true);
    let open_second = run(true);
    assert_eq!(
        open_first, open_second,
        "the same access sequence must leave the same state, the same survivors \
         and the same answer"
    );
    let closed_first = run(false);
    let closed_second = run(false);
    assert_eq!(
        closed_first, closed_second,
        "the closed control is deterministic too"
    );

    // The exact survivor vectors, in the fixture's file order (f0..f9, w0, u*).
    let mut expected_open = vec![false; names.len()];
    expected_open[SWEEP - 1] = true;
    expected_open[SWEEP] = true;
    assert_eq!(
        open_first.1, expected_open,
        "the open run keeps the watched entry and the sweep's newest one"
    );
    let mut expected_closed = vec![false; names.len()];
    expected_closed[SWEEP - 2] = true;
    expected_closed[SWEEP - 1] = true;
    assert_eq!(
        open_first.0.len, closed_first.0.len,
        "both runs hold a two-entry budget's worth of entries"
    );
    assert_eq!(
        closed_first.1, expected_closed,
        "the closed run keeps only the sweep's two newest entries"
    );
    assert_ne!(
        open_first.1, closed_first.1,
        "the tier decision is visible in what survives"
    );
}

// ------------------------------------------------- answer equivalence

/// The observable result of one mixed workload.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Workload {
    /// The module answer of the watched file after each revision-changing step,
    /// so a stale hit is visible as a step that stopped matching its text.
    steps: Vec<String>,
    /// The module answers of every fixture file after the final sweep.
    answers: Vec<String>,
    /// Every kind's counters except `Parse`, summed over the whole run.
    other: Vec<(QueryKind, QueryStat)>,
    parse: QueryStat,
    reads: usize,
}

fn watch_v2() -> String {
    format!("{}export const extra: number = 42;\n", unit_text(0))
}

/// Add one snapshot's counters to a per-kind running total.
fn absorb(totals: &mut [QueryStat], snapshot: &AnalysisSnapshot) {
    for kind in QueryKind::ALL {
        let stat = stat(snapshot, kind);
        totals[kind.index()].executions += stat.executions;
        totals[kind.index()].hits += stat.hits;
    }
}

/// One mixed workload: an overlay edit, a revision bump with identical text, a
/// save, a close, a re-publication of a closed file, and a forced eviction.
fn workload(budget: usize) -> Workload {
    let io = fixture_io();
    let mut host = published_host(io, budget, &every_path());
    let watch = watch_path();
    let f0 = file_path("f0");
    let names = all_names();

    // The counters of every snapshot, summed by kind index.
    let mut totals = vec![QueryStat::ZERO; QueryKind::ALL.len()];

    // 1. The overlay's first revision.
    open(&mut host, "w0", 1, unit_text(0));
    let mut snapshot = host.snapshot();
    assert!(snapshot.parse_file(Path::new(&watch)).is_some());
    let mut steps = vec![answer(&snapshot, &watch)];
    absorb(&mut totals, &snapshot);

    // 2. An edit: the answer must move with the text.
    let uri = path_to_uri(Path::new(&watch));
    let edit = [lsp_types::TextDocumentContentChangeEvent {
        range: None,
        range_length: None,
        text: watch_v2(),
    }];
    host.change(&uri, 2, &edit).expect("the document is open");
    snapshot = host.snapshot();
    assert!(snapshot.parse_file(Path::new(&watch)).is_some());
    steps.push(answer(&snapshot, &watch));
    absorb(&mut totals, &snapshot);
    assert!(
        steps[1].contains("extra"),
        "the edited overlay's answer must carry the new export: {}",
        steps[1]
    );

    // 3. A revision bump with byte-identical text: a new key, the same answer.
    open(&mut host, "w0", 3, watch_v2());
    snapshot = host.snapshot();
    assert!(snapshot.parse_file(Path::new(&watch)).is_some());
    steps.push(answer(&snapshot, &watch));
    absorb(&mut totals, &snapshot);

    // 4. A save: the overlay's text becomes the published input.
    assert!(host.save(&uri), "the open document saves");
    snapshot = host.snapshot();
    assert!(snapshot.parse_file(Path::new(&watch)).is_some());
    steps.push(answer(&snapshot, &watch));
    absorb(&mut totals, &snapshot);

    // 5. A close: the same text now comes from the published input.
    host.close(&uri);
    snapshot = host.snapshot();
    assert!(snapshot.parse_file(Path::new(&watch)).is_some());
    steps.push(answer(&snapshot, &watch));
    absorb(&mut totals, &snapshot);

    // 6. Re-publish a closed file with different text.
    let mut transaction = InputTransaction::new();
    transaction.set_file(
        PathBuf::from(&f0),
        Arc::from("export const replacement: number = 7;\n"),
        None,
        Some(LanguageKind::ArkTs),
    );
    host.apply(transaction);
    snapshot = host.snapshot();
    assert!(snapshot.parse_file(Path::new(&f0)).is_some());
    steps.push(answer(&snapshot, &f0));
    absorb(&mut totals, &snapshot);

    // 7. A forced eviction: sweep everything, then ask for everything.
    assert_eq!(load_all(&snapshot, &names), vec![true; names.len()]);
    let before = stat(&snapshot, QueryKind::Parse);
    for name in &names {
        assert!(snapshot.parse_file(Path::new(name)).is_some());
    }
    let parse = delta(before, stat(&snapshot, QueryKind::Parse));
    absorb(&mut totals, &snapshot);

    let other: Vec<(QueryKind, QueryStat)> = QueryKind::ALL
        .iter()
        .filter(|kind| **kind != QueryKind::Parse)
        .map(|kind| (*kind, totals[kind.index()]))
        .collect();
    Workload {
        steps,
        answers: answers(&snapshot, &names),
        other,
        parse,
        reads: snapshot.provider_reads(),
    }
}

/// **Answers never change, and what the cache changes is bounded.**
///
/// The same mixed workload runs with the cache off, at a two-entry budget that
/// forces evictions, and at the default budget. Every step's answer, every
/// final answer and every counter other than `Parse` must be identical — with
/// two documented exceptions, both halves of the one derived summary: the
/// `ItemTree`/`DefMap` pair and the `SemanticSummary` binder bundle may be
/// *shared* by residency, because a parse hit hands the host's semantic cache
/// the very parse it already lowered and bound, so those rows are
/// compared as `executions <=` the cache-off run's and as the identity
/// `executions + hits` (the same asks, split differently). The `Parse` counters
/// must show the cache working (`hits == 0` off, `hits > 0` on).
#[test]
fn a_mixed_workload_answers_identically_with_the_cache_off_on_and_evicted() {
    let io = fixture_io();
    let entry = entry_bytes(io, &every_path());
    let off = workload(0);
    let evicted = workload(2 * entry);
    let default = workload(DEFAULT_PARSE_CACHE_BYTES);
    let unbounded = workload(usize::MAX);

    /// The kinds whose counters may move with residency, and only down: the two
    /// halves of the host's per-file semantic summary — the
    /// lowering the parse is served with, and the binder bundle built beside it.
    fn shared_by_residency(kind: QueryKind) -> bool {
        matches!(
            kind,
            QueryKind::ItemTree | QueryKind::DefMap | QueryKind::SemanticSummary
        )
    }

    for run in [&evicted, &default, &unbounded] {
        assert_eq!(
            run.steps, off.steps,
            "every step of the workload answers what the cache-off run \
             answers — an edit, a revision bump with identical text, a save, a \
             close and a re-publication"
        );
        assert_eq!(
            run.answers, off.answers,
            "the final sweep's answers equal the cache-off run's"
        );
        assert_eq!(
            run.other
                .iter()
                .map(|(kind, _)| *kind)
                .collect::<Vec<QueryKind>>(),
            off.other
                .iter()
                .map(|(kind, _)| *kind)
                .collect::<Vec<QueryKind>>(),
            "the compared kinds are the same list"
        );
        for ((kind, run_stat), (_, off_stat)) in run.other.iter().zip(off.other.iter()) {
            if shared_by_residency(*kind) {
                assert!(
                    run_stat.executions <= off_stat.executions,
                    "residency may only remove {} executions, never add one \
                     (cache on {run_stat:?}, off {off_stat:?})",
                    kind.name()
                );
                assert_eq!(
                    run_stat.executions + run_stat.hits,
                    off_stat.executions + off_stat.hits,
                    "{} recorded exactly one execution or one hit per ask in \
                     both runs, so the asks are the same and only the split \
                     moved (cache on {run_stat:?}, off {off_stat:?})",
                    kind.name()
                );
            } else {
                assert_eq!(
                    run_stat,
                    off_stat,
                    "no counter other than Parse's two numbers depends on what \
                     is resident ({})",
                    kind.name()
                );
            }
        }
        assert_eq!(run.reads, 0, "no query reads the provider");
    }
    assert_eq!(off.parse.hits, 0, "a zero budget can never record a hit");
    assert!(
        evicted.parse.hits > 0 && default.parse.hits > 0,
        "the cache must actually be answering, or the equality above is \
         vacuous (evicted {evicted:?}, default {default:?})"
    );
    println!(
        "[workload] off={:?} evicted={:?} default={:?} unbounded={:?}",
        off.parse, evicted.parse, default.parse, unbounded.parse
    );
}

// ------------------------------------------------------- bounds and leak

/// **Nothing grows across revisions.** Thirty edited revisions at a four-entry
/// budget: the byte bound, the accounting identity and `len <= budget / entry`
/// hold at every step — a resident map that forgot to drop a key would break
/// the last one.
#[test]
fn the_cache_never_grows_past_its_budget_across_revisions() {
    let io = fixture_io();
    let entry = entry_bytes(io.clone(), &every_path());
    let budget = 4 * entry;
    let swept = sweep_paths();
    let mut host = published_host(io, budget, &every_path());
    let mut readouts: Vec<(usize, usize, usize)> = Vec::new();

    for round in 0..30usize {
        let name = format!("f{}", round % SWEEP);
        let path = file_path(&name);
        let next = (round % SWEEP + 1) % SWEEP;
        let mut transaction = InputTransaction::new();
        transaction.set_file(
            PathBuf::from(&path),
            Arc::from(unit_text(next).as_str()),
            None,
            Some(LanguageKind::ArkTs),
        );
        host.apply(transaction);
        let snapshot = host.snapshot();
        assert_eq!(load_all(&snapshot, &swept), vec![true; SWEEP]);
        let state = state(&snapshot);
        assert!(
            state.resident_bytes <= budget,
            "round {round} holds {} bytes of a {budget} byte budget",
            state.resident_bytes
        );
        assert!(
            state.protected_bytes <= snapshot.parse_cache().protected_cap(),
            "round {round} holds {} protected bytes over a {} byte share",
            state.protected_bytes,
            snapshot.parse_cache().protected_cap()
        );
        assert_eq!(
            state.protected_len + state.probationary_len,
            state.len,
            "round {round} segment bookkeeping"
        );
        assert_eq!(
            state.resident_bytes,
            state.len * entry,
            "round {round} accounting identity"
        );
        assert!(
            state.len <= budget / entry,
            "round {round} holds {} entries; a {budget} byte budget of \
             {entry}-byte entries cannot hold more than {}",
            state.len,
            budget / entry
        );
        if let Some(last) = readouts.last() {
            assert!(
                state.evictions >= last.2,
                "evictions are cumulative, never refunded (round {round})"
            );
        }
        readouts.push((state.len, state.resident_bytes, state.evictions));
    }
    let last = readouts.last().copied().expect("thirty rounds ran");
    assert!(
        last.2 > 0,
        "the loop must have forced evictions, or the bound proved nothing"
    );
    println!(
        "[revisions] last_len={} last_bytes={} evictions={}",
        last.0, last.1, last.2
    );
}

// ------------------------------------------------- retained-text identity

/// **An identical key over different text is a miss, and a refused lookup
/// promotes nothing.**
///
/// This is the property that makes every revision component an optimisation
/// rather than the authority. It is driven on the public cache API because a
/// snapshot cannot hold two texts for one path.
#[test]
fn the_retained_text_comparison_owns_the_identical_key_case() {
    let key = ParseKey {
        path: PathBuf::from(file_path("w0")),
        input_revision: Some(11),
        file_revision: Some(4),
        source_root: None,
        config: ParseConfig::arkts(),
    };
    let first: Arc<str> = Arc::from(unit_text(0));
    let second: Arc<str> = Arc::from(unit_text(1));
    let cache = ParseCache::new(usize::MAX);
    cache.insert(
        key.clone(),
        Arc::new(ParsedFile::new(
            Arc::new(parse_with_config(&first, key.config)),
            first.clone().into(),
            Arc::new(key.clone()),
        )),
    );
    assert_eq!(cache.protected_len(), 0, "insert admits probationary");

    let hit = cache.get(&key, &first).expect("the same text is a hit");
    assert_eq!(
        &*hit.text, &*first,
        "the entry hands back the text it was built from"
    );
    assert_eq!(cache.protected_len(), 1, "a real hit promotes the entry");
    assert!(
        cache.get(&key, &second).is_none(),
        "an identical key over different text must miss — the retained text is \
         the authority"
    );
    assert_eq!(
        cache.protected_len(),
        1,
        "a refused lookup promotes nothing and drops nothing"
    );
    assert_eq!(cache.len(), 1);
    assert_eq!(cache.evictions(), 0);

    // Re-admitting the same key over the new text replaces the entry, and the
    // old text can no longer be answered.
    cache.insert(
        key.clone(),
        Arc::new(ParsedFile::new(
            Arc::new(parse_with_config(&second, key.config)),
            second.clone().into(),
            Arc::new(key.clone()),
        )),
    );
    assert!(cache.get(&key, &second).is_some(), "the new text answers");
    assert!(
        cache.get(&key, &first).is_none(),
        "the replaced entry never answers the text it no longer holds"
    );
    assert_eq!(cache.len(), 1, "a replacement keeps one entry");
}

// ------------------------------------------------ the open entry control

const OPEN_ENTRY_ETS: &str = "/open-entry/project/entry/src/main/ets";

fn open_entry_path(name: &str) -> PathBuf {
    PathBuf::from(format!("{OPEN_ENTRY_ETS}/{name}.ets"))
}

fn open_entry_sweep() -> Vec<PathBuf> {
    (0..6)
        .map(|index| open_entry_path(&format!("s{index}")))
        .collect()
}

fn open_entry_all() -> Vec<PathBuf> {
    let mut paths = open_entry_sweep();
    paths.push(open_entry_path("watch"));
    paths
}

fn open_entry_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    for index in 0..6 {
        io.add_file(open_entry_path(&format!("s{index}")), unit_text(index));
    }
    io.add_file(open_entry_path("watch"), unit_text(6));
    io
}

fn open_entry_host(budget: usize) -> AnalysisHost {
    host_with(project_with(Path::new(OPEN_ENTRY_ETS)), open_entry_io())
        .with_parse_cache_budget(budget)
}

/// The accounted bytes of one fixture entry, measured on a fresh host whose
/// provider texts are published first (so the measured parse reads nothing).
fn open_entry_bytes() -> usize {
    let mut host = open_entry_host(usize::MAX);
    let report = host.load_reachable(&open_entry_all());
    assert!(report.failures.is_empty(), "the fixture publishes cleanly");
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.parse_cache().len(),
        0,
        "a load must not seed the parse cache"
    );
    let watch = open_entry_path("watch");
    assert!(snapshot.parse_file(&watch).is_some());
    assert_eq!(snapshot.parse_cache().len(), 1, "one file, one entry");
    let bytes = snapshot.parse_cache().resident_bytes();
    assert!(bytes > 0, "an entry costs bytes");
    bytes
}

/// One run of the causal control: publish the fixture, optionally open the
/// watched file as a document, parse it, sweep the six closed files, then ask
/// for it again. Only the tier of the watched entry differs between runs.
struct OpenEntryRun {
    watch_requery: QueryStat,
    watch_resident_after_sweep: bool,
    sweep: QueryStat,
    answers: Vec<bool>,
    counters: Vec<(QueryKind, QueryStat)>,
    evictions: usize,
    final_len: usize,
}

fn open_entry_run(budget: usize, watch_open: bool) -> OpenEntryRun {
    let all = open_entry_all();
    let watch = open_entry_path("watch");
    let mut host = open_entry_host(budget);
    let report = host.load_reachable(&all);
    assert!(report.failures.is_empty(), "the fixture publishes cleanly");
    if watch_open {
        host.open_document(Document::from_path(
            path_to_uri(&watch),
            &watch,
            1,
            unit_text(6),
        ));
    }
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.parse_cache().len(),
        0,
        "a load must not seed the parse cache"
    );
    assert!(
        snapshot.parse_file(&watch).is_some(),
        "the watched file parses from the published inputs"
    );
    let before = stat(&snapshot, QueryKind::Parse);
    let answers = {
        let graph = ModuleGraph::new(&snapshot);
        open_entry_sweep()
            .iter()
            .map(|path| graph.load(path).is_some())
            .collect()
    };
    let sweep = delta(before, stat(&snapshot, QueryKind::Parse));
    let watch_resident_after_sweep = snapshot.parse_cache().holds_path(&watch);
    let before = stat(&snapshot, QueryKind::Parse);
    assert!(snapshot.parse_file(&watch).is_some());
    let watch_requery = delta(before, stat(&snapshot, QueryKind::Parse));
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "every fixture text is published: no query may read the provider"
    );
    OpenEntryRun {
        watch_requery,
        watch_resident_after_sweep,
        sweep,
        answers,
        counters: QueryKind::ALL
            .iter()
            .map(|kind| (*kind, stat(&snapshot, *kind)))
            .collect(),
        evictions: snapshot.parse_cache().evictions(),
        final_len: snapshot.parse_cache().len(),
    }
}

/// **The cache protects the interactive entry at one and the same tiny
/// budget.** Two runs differ in exactly one thing — whether the watched file is
/// an open document — under the same `2 * entry` budget, the same corpus and
/// the same sweep sequence. The closed run must lose the watched entry to the
/// sweep and re-parse it; the open run must keep it and be served a hit, with
/// the same answers as a cache-off run and with every counter except `Parse`
/// identical to it.
#[test]
fn the_cache_protects_the_open_entry_at_the_budget_that_evicts_the_closed_one() {
    let entry = open_entry_bytes();
    let budget = 2 * entry;
    assert!(
        budget < 7 * entry,
        "the corpus must not fit the budget, or the sweep says nothing"
    );

    let closed = open_entry_run(budget, false);
    let open = open_entry_run(budget, true);
    let off = open_entry_run(0, true);

    assert_eq!(
        closed.sweep,
        QueryStat::new(6, 0),
        "the control's sweep really parsed its six closed files"
    );
    assert_eq!(
        open.sweep,
        QueryStat::new(6, 0),
        "the open run's sweep parsed the same six files and was served no hit \
         for them"
    );
    assert!(
        closed.evictions > 0,
        "the control must show the budget really did evict"
    );
    assert!(
        !closed.watch_resident_after_sweep,
        "control: the closed watched entry is what the sweep evicts (evictions \
         {})",
        closed.evictions
    );
    assert_eq!(
        closed.watch_requery,
        QueryStat::new(1, 0),
        "control: after the sweep the closed watched file is re-parsed"
    );
    assert!(
        open.watch_resident_after_sweep,
        "the open document's entry survives the same sweep at the same budget \
         (evictions {}, resident {})",
        open.evictions, open.final_len
    );
    assert_eq!(
        open.watch_requery,
        QueryStat::new(0, 1),
        "after the same sweep the open document is served a hit — the tier, not \
         the budget, is what the two answers are made of"
    );
    assert_eq!(
        off.watch_requery,
        QueryStat::new(1, 0),
        "the cache-off control re-parses"
    );
    assert_eq!(
        closed.answers, open.answers,
        "the tier decision moved an answer"
    );
    assert_eq!(open.answers, off.answers, "the cache moved an answer");
    assert!(open.answers.iter().all(|answer| *answer));
    for (kind, stat) in &open.counters {
        if *kind == QueryKind::Parse {
            continue;
        }
        let reference = off
            .counters
            .iter()
            .find(|(candidate, _)| candidate == kind)
            .map(|(_, stat)| *stat)
            .expect("every kind is measured");
        assert_eq!(
            *stat, reference,
            "`{kind:?}` moved with the cache on: only `Parse` may"
        );
    }

    // The boundary of that protection, measured here on this fixture: the
    // share cap is `budget - budget / 4`, so a protected entry survives a sweep
    // only while the budget is at least `4/3 * entry`. At a one-entry budget
    // the open entry is **demoted** by the share and the sweep's own first
    // insert then evicts it — the consequence is a re-parse, never a different
    // answer.
    let tight = open_entry_run(entry, true);
    assert!(
        !tight.watch_resident_after_sweep,
        "at one entry's budget the protected entry cannot survive the share \
         cap; if it now does, the documented 4/3*entry boundary moved"
    );
    assert_eq!(
        tight.watch_requery,
        QueryStat::new(1, 0),
        "the demoted entry re-parses"
    );
    assert_eq!(
        tight.answers, off.answers,
        "the boundary is a hit-rate fact, never an answer"
    );
}

// ---------------------------------------------------------- measurements

fn module_answers(snapshot: &AnalysisSnapshot, paths: &[&str]) -> Vec<String> {
    let graph = ModuleGraph::new(snapshot);
    paths
        .iter()
        .map(|path| match graph.load(Path::new(path)) {
            Some(module) => {
                let mut exports: Vec<String> = module
                    .tree
                    .exports
                    .iter()
                    .map(|entry| entry.exported.clone())
                    .collect();
                exports.sort();
                format!("{path}:ok:{exports:?}:items={}", module.tree.items.len())
            }
            None => format!("{path}:absent"),
        })
        .collect()
}

/// One measured flow's report, as one line of `key=value` pairs.
fn flow_line(phase: &str, budget: &str, fields: &[(&str, String)]) {
    let mut line = format!("phase={phase} budget={budget}");
    for (key, value) in fields {
        line.push(' ');
        line.push_str(key);
        line.push('=');
        line.push_str(value);
    }
    println!("{line}");
}

/// The counters of one snapshot as report fields.
fn counters(snapshot: &AnalysisSnapshot) -> Vec<(&'static str, String)> {
    vec![
        ("len", snapshot.parse_cache().len().to_string()),
        (
            "resident_bytes",
            snapshot.parse_cache().resident_bytes().to_string(),
        ),
        ("evictions", snapshot.parse_cache().evictions().to_string()),
        ("provider_reads", snapshot.provider_reads().to_string()),
    ]
}

fn stat_field(stat: QueryStat) -> String {
    format!("{}exec/{}hit", stat.executions, stat.hits)
}

fn label(budget: Option<usize>) -> String {
    match budget {
        Some(0) => "off".to_string(),
        Some(bytes) => format!("{bytes}"),
        None => "default".to_string(),
    }
}

/// The corpus root: `$HAPX_CACHE_POLICY_CORPUS` when set (so a report run can
/// keep the tree it measured), a fresh temporary directory otherwise.
fn corpus_root(slot: &mut Option<tempfile::TempDir>) -> PathBuf {
    match std::env::var_os("HAPX_CACHE_POLICY_CORPUS") {
        Some(root) => {
            let root = PathBuf::from(root);
            std::fs::create_dir_all(&root).expect("create the corpus root");
            root
        }
        None => {
            *slot = Some(tempfile::tempdir().expect("corpus tempdir"));
            slot.as_ref().expect("just created").path().to_path_buf()
        }
    }
}

/// Write the two measured corpora: `big/` — six 6003-line targets; `many/` —
/// 400 small units.
fn write_measurement_corpus(root: &Path) {
    let big = root.join("big");
    let many = root.join("many");
    std::fs::create_dir_all(&big).expect("create big/");
    std::fs::create_dir_all(&many).expect("create many/");
    for index in 0..6 {
        std::fs::write(big.join(format!("big{index}.ets")), generated_target(6003))
            .expect("write a big target");
    }
    for index in 0..400 {
        std::fs::write(
            many.join(format!("unit{index:03}.ets")),
            generated_unit(index),
        )
        .expect("write a unit");
    }
}

fn corpus_paths(root: &Path, count: usize) -> Vec<PathBuf> {
    (0..count)
        .map(|index| root.join(format!("big{index}.ets")))
        .collect()
}

fn many_paths(root: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(root)
        .expect("read many/")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    paths.sort();
    paths
}

/// A host over `paths`, reading them from disk into a hermetic provider.
/// `budget` of `None` keeps the host's default budget.
fn host_over(root: &Path, paths: &[PathBuf], budget: Option<usize>) -> AnalysisHost {
    let io = Arc::new(MemLoaderIo::new());
    for path in paths {
        let text = std::fs::read_to_string(path).expect("read a corpus file");
        io.add_file(path.clone(), text);
    }
    let host = AnalysisHost::with_loader_io(project_with(root), Arc::new(SdkModel::empty()), io);
    match budget {
        Some(bytes) => host.with_parse_cache_budget(bytes),
        None => host,
    }
}

/// **(i) A six-target planning + check run**: planning asks
/// [`ModuleGraph::imports_of`] for each target in path order, then the check
/// half asks [`check_diagnostics`] for the same targets in the same order.
/// Whether the check half is served hits depends on what planning's six inserts
/// left resident.
///
/// Returns the check answers, the planning [`QueryKind::Parse`] delta and the
/// check delta. Informational: the printed counters. Asserted: the check half
/// answers exactly what a cache-off run answers, and no query reads the
/// provider.
fn measure_planning_check(
    root: &Path,
    budget: Option<usize>,
) -> (Vec<String>, QueryStat, QueryStat) {
    let paths = corpus_paths(root, 6);
    let mut host = host_over(root, &paths, budget);
    let report = host.load_reachable(&paths);
    assert!(report.failures.is_empty(), "the corpus publishes cleanly");
    let snapshot = host.snapshot();

    let before = stat(&snapshot, QueryKind::Parse);
    let graph = ModuleGraph::new(&snapshot);
    for path in &paths {
        assert!(
            graph.imports_of(path).is_some(),
            "planning reads {}",
            path.display()
        );
    }
    let planning = delta(before, stat(&snapshot, QueryKind::Parse));

    let before = stat(&snapshot, QueryKind::Parse);
    let mut answers = Vec::new();
    for path in &paths {
        let file_id = snapshot
            .file_id_for_path(path)
            .expect("the load published every target");
        let found = check_diagnostics(&snapshot, file_id, CheckProfile::SyntaxOnly);
        answers.push(format!("{}:{}", path.display(), found.len()));
    }
    let check = delta(before, stat(&snapshot, QueryKind::Parse));
    assert_eq!(snapshot.provider_reads(), 0, "the published inputs answer");

    let mut fields = vec![
        ("planning", stat_field(planning)),
        ("check", stat_field(check)),
    ];
    fields.extend(counters(&snapshot));
    flow_line("planning_check", &label(budget), &fields);
    (answers, planning, check)
}

/// **(ii) A many-file sweep followed by a single-file query**: warm the open
/// document `unit000`, sweep all 400 files through one module graph, then ask
/// for `unit000` again. The last ask's counters are the working-set
/// measurement.
fn measure_sweep_then_query(root: &Path, budget: Option<usize>) -> Vec<String> {
    let paths = many_paths(root);
    assert_eq!(paths.len(), 400, "the many/ corpus is the 400-file shape");
    let mut host = host_over(root, &paths, budget);
    let watched = paths[0].clone();
    host.open_document(Document::from_path(
        path_to_uri(&watched),
        &watched,
        1,
        std::fs::read_to_string(&watched).expect("read the watched file"),
    ));
    let report = host.load_reachable(&paths);
    assert!(report.failures.is_empty(), "the corpus publishes cleanly");
    let snapshot = host.snapshot();

    let before = stat(&snapshot, QueryKind::Parse);
    assert!(
        snapshot.parse_file(&watched).is_some(),
        "the watched file warms"
    );
    let warm = delta(before, stat(&snapshot, QueryKind::Parse));

    let refs: Vec<&str> = paths
        .iter()
        .map(|path| path.to_str().expect("utf-8 corpus path"))
        .collect();
    let before = stat(&snapshot, QueryKind::Parse);
    assert_eq!(request(&snapshot, &refs), vec![true; 400]);
    let sweep = delta(before, stat(&snapshot, QueryKind::Parse));

    let before = stat(&snapshot, QueryKind::Parse);
    assert!(snapshot.parse_file(&watched).is_some());
    let requery = delta(before, stat(&snapshot, QueryKind::Parse));
    assert_eq!(snapshot.provider_reads(), 0, "the published inputs answer");

    let mut fields = vec![
        ("warm", stat_field(warm)),
        ("sweep", stat_field(sweep)),
        ("requery", stat_field(requery)),
    ];
    fields.extend(counters(&snapshot));
    flow_line("sweep_then_query", &label(budget), &fields);
    module_answers(&snapshot, &refs)
}

/// **The measurement harness.** `#[ignore]`d on purpose: it is a measurement
/// tool and is not part of CI. It generates two corpora (six 6003-line
/// targets; 400 small units), runs the measured flows on each of them, and
/// prints the [`QueryKind::Parse`] counters that decide whether the cache pays
/// for itself. Only the two contract invariants it asserts are gates — every
/// flow's answers equal a cache-off run's, and no query reads the provider —
/// while its printed counters, capacity and timings are informational.
///
/// Run it with:
///
/// ```text
/// HAPX_CACHE_POLICY_CORPUS=/tmp/hapx-cache-policy-corpus \
///   cargo test -p arkts-lsp --test query_cache_policy -- \
///   --ignored --nocapture --test-threads=1
/// ```
#[test]
#[ignore = "measurement harness (not a CI regression test): generates corpora and prints counters"]
fn measure_the_policy_on_generated_corpora() {
    let mut slot = None;
    let root = corpus_root(&mut slot);
    write_measurement_corpus(&root);
    let big = root.join("big");
    let many = root.join("many");

    // The accounting the budget is spent in, measured on one big target.
    let big_paths = corpus_paths(&big, 6);
    let mut accounting = host_over(&big, &big_paths[..1], Some(usize::MAX));
    let report = accounting.load_reachable(&big_paths[..1]);
    assert!(report.failures.is_empty());
    let snapshot = accounting.snapshot();
    let text_bytes = std::fs::metadata(big.join("big0.ets"))
        .expect("the big target exists")
        .len();
    assert!(snapshot.parse_file(&big.join("big0.ets")).is_some());
    let accounted = snapshot.parse_cache().resident_bytes();
    flow_line(
        "accounting",
        "unbounded",
        &[
            ("text_bytes", text_bytes.to_string()),
            ("accounted_bytes", accounted.to_string()),
            (
                "bytes_per_source_byte",
                format!("{:.1}", accounted as f64 / text_bytes as f64),
            ),
            (
                "default_capacity_files",
                (DEFAULT_PARSE_CACHE_BYTES / accounted).to_string(),
            ),
        ],
    );

    // (i) planning + check, at the default budget and with caching off. The
    // cache-off run is the answer control.
    let (control_answers, _, _) = measure_planning_check(&big, Some(0));
    for budget in [None, Some(0)] {
        let started = std::time::Instant::now();
        let (answers, planning, _) = measure_planning_check(&big, budget);
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(
            answers,
            control_answers,
            "budget {} changed a check answer",
            label(budget)
        );
        println!(
            "[timing] phase=planning_check budget={} ms={ms:.1} planning={planning:?}",
            label(budget)
        );
    }

    // (ii) a 400-file sweep followed by a single-file query, at the default
    // budget, at a four-entry budget (the admission policy's own scale) and
    // with caching off.
    let many_file_paths = many_paths(&many);
    let entry_bytes = {
        let mut host = host_over(&many, &many_file_paths[..1], Some(usize::MAX));
        let report = host.load_reachable(&many_file_paths[..1]);
        assert!(report.failures.is_empty());
        let snapshot = host.snapshot();
        assert!(snapshot.parse_file(&many_file_paths[0]).is_some());
        snapshot.parse_cache().resident_bytes()
    };
    let mut control: Option<Vec<String>> = None;
    for budget in [None, Some(4 * entry_bytes), Some(0)] {
        let started = std::time::Instant::now();
        let answers = measure_sweep_then_query(&many, budget);
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        match &control {
            Some(reference) => assert_eq!(
                &answers,
                reference,
                "budget {} changed a sweep answer",
                label(budget)
            ),
            None => control = Some(answers),
        }
        println!(
            "[timing] phase=sweep_then_query budget={} ms={ms:.1}",
            label(budget)
        );
    }
}

// ------------------------------------------------ the budget's behaviour

/// **The budget's behavioural half, at a scale a green test can afford.**
///
/// Planning asks each of the six targets once and the check half is served
/// entirely by hits at the default budget, with zero evictions; at a one-entry
/// budget the identical flow is served `{6, 0}`, which is what keeps the
/// default-budget half from being vacuous.
#[test]
fn the_default_budget_serves_a_planning_check_flow_that_a_one_entry_budget_cannot() {
    let dir = tempfile::tempdir().expect("a corpus tempdir");
    for index in 0..6 {
        std::fs::write(
            dir.path().join(format!("big{index}.ets")),
            generated_target(1200),
        )
        .expect("write a target");
    }

    // One entry's accounted size, measured on the same corpus.
    let paths = corpus_paths(dir.path(), 6);
    let entry = {
        let mut host = host_over(dir.path(), &paths[..1], Some(usize::MAX));
        let report = host.load_reachable(&paths[..1]);
        assert!(report.failures.is_empty());
        let snapshot = host.snapshot();
        assert!(snapshot.parse_file(&paths[0]).is_some());
        snapshot.parse_cache().resident_bytes()
    };

    let one_entry = measure_planning_check(dir.path(), Some(entry));
    assert_eq!(
        one_entry.1,
        QueryStat::new(6, 0),
        "planning asks each target once: all executions"
    );
    assert_eq!(
        one_entry.2,
        QueryStat::new(6, 0),
        "CONTROL: a one-entry budget cannot serve the check half — it re-parses \
         all six targets"
    );
    let configured = measure_planning_check(dir.path(), None);
    assert_eq!(configured.1, QueryStat::new(6, 0));
    assert_eq!(
        configured.2,
        QueryStat::new(0, 6),
        "planning's six parses are still resident at the default budget, so the \
         check half is six hits and no execution"
    );
    let off = measure_planning_check(dir.path(), Some(0));
    assert_eq!(off.1, QueryStat::new(6, 0));
    assert_eq!(off.2, QueryStat::new(6, 0), "the cache-off control");
    assert_eq!(
        one_entry.0, configured.0,
        "the budget changed no check answer"
    );
    assert_eq!(off.0, configured.0, "the cache changed no check answer");
    println!(
        "[planning_check] one_entry={:?}/{:?} default={:?}/{:?} off={:?}/{:?} \
         entry_bytes={entry} capacity={}",
        one_entry.1,
        one_entry.2,
        configured.1,
        configured.2,
        off.1,
        off.2,
        DEFAULT_PARSE_CACHE_BYTES / entry
    );
}
