//! `R2-MEMORY-BENCH`: a deterministic replay harness and a memory/latency
//! baseline for the current database.
//!
//! `docs/arkts-lsp.md` fixes the direction — *correct
//! input dependencies → measurable query invalidation → bounded cache →
//! mmap/persistent index* — and this harness reports the numbers that direction
//! is judged on: cold load, first full diagnostics, a single-character edit, a
//! body-only edit, a manifest edit, repeat-query determinism, and heap. It
//! measures the **unoptimized** database, so the cache/mmap work has a fixed
//! baseline to compare against.
//!
//! ```text
//! cargo run -p arkts-lsp --release --example replay_bench
//! cargo run -p arkts-lsp --release --example replay_bench -- --modules 2 --files-per-module 8
//! ```
//!
//! # What it builds
//!
//! A synthetic but HarmonyOS-shaped project in a fresh [`tempfile::TempDir`]:
//! `build-profile.json5`, `AppScope/app.json5`, several modules with
//! `module.json5`, `oh-package.json5` and a real `src/main/ets` source root,
//! filled with `.ets` files holding interfaces, classes, constructor and
//! method bodies, generics, `for..of`, template literals, cross-file and
//! cross-module imports, periodic ArkUI `@Entry @Component struct` trees, and
//! a deterministic tail of damaged files (unterminated string, unclosed body,
//! type mismatch, unresolved import). The corpus lives in
//! `arkts-lsp-test-support`, which `tests/performance/memory_baseline.rs` also imports
//! too, so there is exactly one definition of the synthetic project.
//!
//! The harness reads and writes nothing outside that tempdir, touches no
//! network, and deletes the tree when it exits. There is no `mmap`, no raw
//! pointer arithmetic, and no persistent index — this slice deliberately
//! measures the *unoptimized* database so the optimizations have a baseline.
//!
//! # Output
//!
//! One `phase=` line per measurement, `key=value` pairs in a fixed order, so
//! the numbers can be copied into a report verbatim:
//!
//! ```text
//! phase=cold_load_preload ms=... targets=256 files=... provider_reads=... ...
//!
//!  two measurements are `parse_cache_accounting` (one parse's
//! source bytes, token and node counts, accounted bytes, live-heap delta **per
//! source byte**, RSS and the parses the semantic cache pins outside the parse
//! cache) and `pure_parse_corpus` (the aggregate over all 256 generated files:
//! tokens, nodes, live/peak heap and **per source byte**;
//! comparison point)
//! and `text_generation_sharing` (how many loaded modules read their parse's
//! very text generation, by pointer identity, and the bytes a per-module
//! document copy would have allocated). Every cache line reports both
//! `cache_bytes` (what the parse cache retains) and `cache_pinned_parse_bytes` /
//! `cache_external_pinned_parse_bytes` (what the host-owned semantic cache pins,
//! and the part of it the parse cache no longer holds). measurement is
//! `semantic_summary_cold`/`_hot`/`_post_edit`: the same jump three times over
//! **new snapshots** with the derived-summary cache off and on, reporting the
//! `ItemTree`/`DefMap`/`SemanticSummary` split and the cache's retention. `request_text_read` measures the
//! removed per-request copy directly: the shared read and the old
//! `Arc::from(document.text())` expression run back to back over one open
//! document in this same binary. `rss_bytes` comes from the operating
//! system and includes mapped file pages, allocator overhead and pages the
//! allocator counter cannot see, so it is reported beside the heap reading and
//! never confused with it.
//! phase=diagnostics_first_syntax profile=syntax files=... diagnostics=... ...
//! ```
//!
//! Wall-clock numbers are **printed, never asserted**: they depend on the
//! machine, the toolchain and the page cache. The deterministic half of this
//! harness is pinned in `tests/performance/memory_baseline.rs` (diagnostic counts,
//! revision sets, provider reads), not here.
//!
//! # Heap accounting
//!
//! **This binary is a measurement instrument, not production code.** Nothing
//! in it ships, nothing in `src/**` depends on it, and its only job is to turn
//! one database state into numbers a reviewer can compare against a later
//! slice. The heap numbers it prints are **process-local allocation counters:
//! they are not RSS, not private dirty, not shared clean, and not file-backed
//! resident** — those are four different quantities that architecture §11.1
//! asks a future run to report separately, and this slice cannot report any of
//! them because it maps no files.
//!
//! [`ALLOCATOR`] wraps the system allocator and keeps a live byte count and a
//! high-water mark; every phase line reports the counter before and after the
//! phase, the peak inside it, and the signed delta. Two caveats are printed
//! with the numbers rather than hidden:
//!
//! * the counter measures **this process's heap allocations only** — not
//!   `mmap`ed file pages, not the allocator's own overhead, and not pages the
//!   OS has not faulted in;
//! * it is a `#[global_allocator]`, and implementing [`GlobalAlloc`] requires
//!   `unsafe` in Rust. The slice's "no `unsafe`" constraint and its "counting
//!   `#[global_allocator]`" deliverable cannot both hold; this file keeps the
//!   `unsafe` surface to the four delegating methods below, adds no raw
//!   pointer arithmetic or manual bookkeeping of caller memory, and documents
//!   the conflict instead of dropping the measurement. The deterministic
//!   baseline in `tests/performance/memory_baseline.rs` never reads these counters.
//!
//! # What it cannot measure (yet)
//!
//! There is no query cache, so the harness cannot observe *which queries were
//! recomputed* — only which inputs moved ([`changed_input_revisions`],
//! [`changed_file_revisions`], [`changed_parse_configs`]). Parse-call counts,
//! retained item trees, and public-surface reuse are invisible without a
//! counter inside `src/**`; that is reported as a finding, not faked.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::{LoadBudget, LoadReport};
use arkts_lsp::analysis::module_graph::{ModuleGraph, ResolvedDeclaration};
use arkts_lsp::analysis::query::{
    DEFAULT_PARSE_CACHE_BYTES, ParseCache, ParseKey, ParsedFile, QueryKind, QueryStat,
    accounted_bytes_of,
};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::check::CheckSession;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{
    GreenElement, GreenNode, ParseConfig, parse_file_with_config, parse_with_config,
};
use arkts_lsp::text::{Document, FileText, path_to_uri};

use arkts_lsp_test_support::metrics;
use arkts_lsp_test_support::replay;
use arkts_lsp_test_support::replay::{
    BODY_ONLY_EDIT, Corpus, CorpusSpec, SINGLE_CHAR_EDIT, TextEditSpec, apply_lsp_edit,
    changed_file_revisions, changed_input_revisions, changed_parse_configs, diagnose_all,
    diagnostic_key, same_results, total_diagnostics,
};

// ------------------------------------------------------------------ allocator

/// Live bytes allocated through the global allocator.
static CURRENT: AtomicUsize = AtomicUsize::new(0);
/// High-water mark of [`CURRENT`].
static PEAK: AtomicUsize = AtomicUsize::new(0);
/// Allocation calls (including successful `realloc`s) since process start.
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

/// A counting pass-through to the system allocator.
///
/// `GlobalAlloc` is an unsafe trait and its methods are unsafe functions: the
/// four `unsafe` blocks below are the minimum the language requires to observe
/// heap bytes at all, and each one only forwards to [`System`] with the same
/// layout. Nothing here reads or writes memory.
struct CountingAllocator;

// SAFETY: `GlobalAlloc` is an unsafe trait because every method may be called
// with an allocation owned by the caller; each method below forwards to
// `System` with the caller's own `layout` and returns `System`'s pointer
// unchanged, so the contract this impl relies on is exactly `System`'s — the
// layout passed to `dealloc`/`realloc` is the one the allocation was made
// with, the returned pointer is suitably aligned or null, and no memory is
// read or written here. The counters are relaxed atomics that never affect
// control flow or pointer values.
unsafe impl GlobalAlloc for CountingAllocator {
    // SAFETY: `System.alloc` receives this call's own `layout` and its pointer
    // is returned unmodified, so alignment and null-on-failure are `System`'s.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            grow(layout.size());
        }
        pointer
    }

    // SAFETY: as `alloc`; the zeroing is `System.alloc_zeroed`'s, unchanged.
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            grow(layout.size());
        }
        pointer
    }

    // SAFETY: the `layout` is the one the caller's pointer was allocated with
    // (the `GlobalAlloc` contract), and only `System.dealloc` frees it.
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        shrink(layout.size());
    }

    // SAFETY: the `layout` and `new_size` are the caller's; `System.realloc`
    // owns the move and the new allocation, and on failure the original
    // pointer is left untouched and returned as null to the caller.
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_pointer = unsafe { System.realloc(pointer, layout, new_size) };
        if !new_pointer.is_null() {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            shrink(layout.size());
            grow(new_size);
        }
        new_pointer
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn grow(bytes: usize) {
    let live = CURRENT.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

fn shrink(bytes: usize) {
    CURRENT.fetch_sub(bytes, Ordering::Relaxed);
}

/// One heap reading: live bytes and the high-water mark of the window.
#[derive(Debug, Clone, Copy)]
struct Heap {
    /// Live bytes at the reading.
    current: usize,
    /// Highest live-byte count observed inside the window.
    peak: usize,
    /// Allocation calls (including successful `realloc`s) since process start.
    allocations: usize,
}

impl Heap {
    /// Start a measurement window at the current live-byte count.
    fn reset() -> Heap {
        let current = CURRENT.load(Ordering::Relaxed);
        PEAK.store(current, Ordering::Relaxed);
        Heap {
            current,
            peak: current,
            allocations: ALLOCATIONS.load(Ordering::Relaxed),
        }
    }

    /// Read the counters without moving the window.
    fn read() -> Heap {
        Heap {
            current: CURRENT.load(Ordering::Relaxed),
            peak: PEAK.load(Ordering::Relaxed),
            allocations: ALLOCATIONS.load(Ordering::Relaxed),
        }
    }
}

// --------------------------------------------------------------------- report

/// One measurement: wall time, heap window, and the fields to print.
struct Phase {
    name: &'static str,
    started: Instant,
    heap_before: Heap,
    fields: Vec<(String, String)>,
}

impl Phase {
    fn begin(name: &'static str) -> Phase {
        Phase {
            name,
            started: Instant::now(),
            heap_before: Heap::reset(),
            fields: Vec::new(),
        }
    }

    fn field(&mut self, key: &str, value: impl std::fmt::Display) -> &mut Phase {
        self.fields.push((key.to_string(), value.to_string()));
        self
    }

    fn finish(self) {
        let elapsed = self.started.elapsed();
        let after = Heap::read();
        let mut line = format!(
            "phase={} ms={} heap_before={} heap_after={} heap_peak={} heap_delta={}",
            self.name,
            millis(elapsed),
            self.heap_before.current,
            after.current,
            after.peak,
            signed(after.current, self.heap_before.current),
        );
        for (key, value) in &self.fields {
            line.push(' ');
            line.push_str(key);
            line.push('=');
            line.push_str(value);
        }
        println!("{line}");
    }
}

/// A plain informational line: no phase, no heap window.
fn note(key: &str, value: impl std::fmt::Display) {
    println!("info {key}={value}");
}

fn millis(elapsed: Duration) -> String {
    format!("{:.3}", elapsed.as_secs_f64() * 1000.0)
}

fn signed(after: usize, before: usize) -> String {
    if after >= before {
        format!("+{}", after - before)
    } else {
        format!("-{}", before - after)
    }
}

/// A path relative to the project root, for report lines that must be
/// comparable between runs; absolute when it escapes the root.
fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn rel_all(root: &Path, paths: &[PathBuf]) -> String {
    let mut rendered: Vec<String> = paths.iter().map(|path| rel(root, path)).collect();
    rendered.sort();
    format!("[{}]", rendered.join(","))
}

fn rel_ids(root: &Path, ids: &[(arkts_lsp::base_db::FileId, PathBuf)]) -> String {
    let paths: Vec<PathBuf> = ids.iter().map(|(_, path)| path.clone()).collect();
    rel_all(root, &paths)
}

// ----------------------------------------------------------------------- main

/// The corpus shape the run used, so a report can be read without its command
/// line.
struct Options {
    spec: CorpusSpec,
    /// Print one line per projected diagnostic of the first full pass.
    print_diagnostics: bool,
}

fn usage() -> String {
    "usage: replay_bench [--modules N] [--files-per-module N] [--damaged N] [--print-diagnostics]\n\
     \x20 defaults: --modules 4 --files-per-module 64 --damaged 4"
        .to_string()
}

fn parse_options() -> Result<Options, String> {
    let mut spec = CorpusSpec::DEFAULT;
    let mut print_diagnostics = false;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        if argument == "--print-diagnostics" {
            print_diagnostics = true;
            continue;
        }
        let mut value = |argument: &str| {
            args.next()
                .ok_or_else(|| format!("missing value for {argument}"))
        };
        let parsed: usize = match argument.as_str() {
            "--modules" => value("--modules")?
                .parse()
                .map_err(|_| "invalid --modules".to_string())?,
            "--files-per-module" => value("--files-per-module")?
                .parse()
                .map_err(|_| "invalid --files-per-module".to_string())?,
            "--damaged" => value("--damaged")?
                .parse()
                .map_err(|_| "invalid --damaged".to_string())?,
            "--help" | "-h" => return Err(usage()),
            other => return Err(format!("unknown argument {other}\n{}", usage())),
        };
        match argument.as_str() {
            "--modules" => spec.modules = parsed,
            "--files-per-module" => spec.files_per_module = parsed,
            _ => spec.damaged = parsed,
        }
    }
    if !spec.is_valid() {
        return Err(format!(
            "corpus spec is not generatable: {} modules x {} files, {} damaged\n{}",
            spec.modules,
            spec.files_per_module,
            spec.damaged,
            usage()
        ));
    }
    Ok(Options {
        spec,
        print_diagnostics,
    })
}

fn main() {
    let options = match parse_options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    report_machine(&options);

    let corpus = Corpus::generate(options.spec);
    let summary = corpus.summary();
    note("corpus_files", summary.files);
    note("corpus_damaged", summary.damaged);
    note("corpus_source_bytes", summary.source_bytes);

    // The whole project lives and dies with this binding.
    let tempdir = tempfile::TempDir::new().expect("create a temporary project directory");
    let root = tempdir.path().to_path_buf();
    corpus.write(&root).expect("write the synthetic project");

    let heap_before_project = Heap::read().current;
    let project = Arc::new(ProjectModel::discover(&root).expect("discover the synthetic project"));
    note("project_modules", project.modules.len());
    note("project_issues", project.issues.len());
    let mut host = AnalysisHost::new(project.clone(), Arc::new(SdkModel::empty()));

    let seeds = corpus.source_files(&root);
    cold_load(&mut host, &seeds);

    let heap_after_load = Heap::read().current;
    note("heap_live_before_project", heap_before_project);
    note("heap_live_after_load", heap_after_load);
    note(
        "heap_retained_by_load",
        signed(heap_after_load, heap_before_project),
    );
    retained_inputs(&host);

    let first = diagnostics_first(&host);
    if options.print_diagnostics {
        for (path, found) in &first {
            for diagnostic in found {
                println!(
                    "diagnostic file={} {}",
                    rel(&root, path),
                    diagnostic_key(diagnostic)
                );
            }
        }
    }
    determinism(&host, &first);

    // R2-QUERY-CACHE: the accounting calibration and the cold/warm
    // full-project request, measured on the frozen pre-edit snapshot.
    parse_cache_phases(&host, &corpus, &root);
    semantic_cache_phases(&corpus, &root, &project);
    text_generation_sharing(&host, &corpus, &root);
    request_text_read(&project, &corpus, &root);
    load_cost_split(&host, &corpus, &root);
    check_planning_profile(&corpus, &root, &project);
    cache_answer_equality(&corpus, &root, &project);

    edit_phase(
        "edit_single_char",
        &mut host,
        &root,
        &corpus,
        corpus.single_char_target(),
        &SINGLE_CHAR_EDIT,
    );
    parse_cache_after_edit(&host, &corpus, &root);
    edit_phase(
        "edit_body_only",
        &mut host,
        &root,
        &corpus,
        corpus.body_only_target(),
        &BODY_ONLY_EDIT,
    );

    manifest_phase(
        "manifest_build_profile",
        &mut host,
        &root,
        replay::build_profile_edit,
        corpus.build_profile_path(&root),
    );
    manifest_phase(
        "manifest_module_json5",
        &mut host,
        &root,
        replay::module_manifest_edit,
        corpus.module_manifest_path(&root, 0),
    );

    // The aggregate pure-parse window: the number later CST-layout slices are
    // compared against, measured in-repo rather than by a temporary probe.
    pure_parse_corpus(&corpus);

    // Nothing is left behind: the host drops first, then the tree.
    drop(host);
    drop(tempdir);
}

/// One corpus-wide pure parse: every generated file's text is made into one
/// immutable generation (outside the window), then every file is parsed with
/// [`parse_file_with_config`] and every result is held for the window.
///
/// This is the reproducible aggregate the CST-layout slices compare against:
/// `live_bytes`/`peak_bytes` are the counting allocator's process-local heap
/// deltas, per source byte, over [`CorpusSpec::DEFAULT`]'s 256 files, and
/// `allocations` is the number of allocator calls (including successful
/// `realloc`s) inside the same window. The per-token text allocations E1a
/// removed and the per-node header allocations E1b removed are exactly what the
/// count makes visible even when the byte total moves less than one node size
/// per allocation.
fn pure_parse_corpus(corpus: &Corpus) {
    let generations: Vec<FileText> = corpus
        .entries()
        .map(|(_, text)| FileText::from(text))
        .collect();
    let source_bytes: usize = generations.iter().map(FileText::len).sum();
    let mut phase = Phase::begin("pure_parse_corpus");
    let parsed: Vec<_> = generations
        .iter()
        .map(|text| parse_file_with_config(text, ParseConfig::arkts()))
        .collect();
    let after = Heap::read();
    let retained = after.current.saturating_sub(phase.heap_before.current);
    let peak = after.peak.saturating_sub(phase.heap_before.current);
    let allocations = after
        .allocations
        .saturating_sub(phase.heap_before.allocations);
    let tokens: usize = parsed
        .iter()
        .map(|output| output.green.tokens().len())
        .sum();
    let nodes: usize = parsed
        .iter()
        .map(|output| green_node_count(&output.green))
        .sum();
    phase
        .field("files", parsed.len())
        .field("source_bytes", source_bytes)
        .field("tokens", tokens)
        .field("nodes", nodes)
        .field("allocations", allocations)
        .field("live_bytes", retained)
        .field("peak_bytes", peak)
        .field(
            "live_per_source_byte",
            per_source_byte(retained, source_bytes),
        )
        .field("peak_per_source_byte", per_source_byte(peak, source_bytes));
    phase.finish();
}

// --------------------------------------------------- query cache phases

/// One module-graph answer per path: whether it loaded, its sorted export
/// names, and the resolved declaration of its first export (when it has one).
/// This is the whole observable answer of a module-graph request.
type ModuleAnswers = Vec<(String, bool, Vec<String>, Option<String>)>;

fn module_graph_answers(snapshot: &AnalysisSnapshot, paths: &[PathBuf]) -> ModuleAnswers {
    let graph = ModuleGraph::new(snapshot);
    paths
        .iter()
        .map(|path| {
            let loaded = graph.load(path);
            let mut exports: Vec<String> = loaded
                .as_ref()
                .map(|module| {
                    module
                        .tree
                        .exports
                        .iter()
                        .map(|entry| entry.exported.clone())
                        .collect()
                })
                .unwrap_or_default();
            exports.sort();
            let resolved = exports
                .first()
                .and_then(|name| graph.resolve_export(path, name))
                .map(|declaration| resolved_key(&declaration));
            (
                path.to_string_lossy().to_string(),
                loaded.is_some(),
                exports,
                resolved,
            )
        })
        .collect()
}

/// A stable projection of a resolved declaration.
///
/// `ResolvedDeclaration`'s derived `Debug` prints its whole `LoadedModule`,
/// whose `HashMap` fields iterate in an instance-dependent order — so the
/// rendering is *not* an answer and two identical resolutions can render
/// differently. The projection below names exactly the answer: where the
/// declaration is, what it is called, and the span it is declared at.
fn resolved_key(declaration: &ResolvedDeclaration) -> String {
    format!(
        "{}|{}|{:?}|{}..{}|module_target={}",
        declaration.path.display(),
        declaration.uri,
        declaration.name,
        u32::from(declaration.name_range.start()),
        u32::from(declaration.name_range.end()),
        declaration.module_target,
    )
}

/// The parse counters of a snapshot as report fields.
///
/// The segment fields are what makes the admission policy visible in a
/// report: `cache_bytes` is the whole cache, `cache_tier_protected_*` is the
/// interactive class (open documents, and entries the session has already
/// hit) and `cache_tier_protected_cap_bytes` is the share of the budget it may
/// hold before its least recently used entry is demoted; a report whose
/// `cache_tier_protected_entries` is zero after a full-project request says
/// the request was a sweep over closed files.
fn push_parse(phase: &mut Phase, snapshot: &AnalysisSnapshot) {
    let parse = snapshot.query_stat(QueryKind::Parse);
    phase
        .field("parse_executions", parse.executions)
        .field("parse_hits", parse.hits)
        .field("cache_entries", snapshot.parse_cache().len())
        .field("cache_bytes", snapshot.parse_cache().resident_bytes())
        // The parses the host's semantic cache pins **outside** the parse
        // cache's accounting: a slot holds the `Arc<ParseOutput>` it was
        // computed from, so the parse cache's own number is not the whole
        // derived CST a request keeps alive.
        .field("cache_pinned_parse_bytes", snapshot.pinned_parse_bytes())
        .field(
            "cache_external_pinned_parse_bytes",
            snapshot.cache_external_pinned_parse_bytes(),
        )
        .field("cache_evictions", snapshot.parse_cache().evictions())
        .field(
            "cache_tier_protected_entries",
            snapshot.parse_cache().protected_len(),
        )
        .field(
            "cache_tier_protected_bytes",
            snapshot.parse_cache().protected_bytes(),
        )
        .field(
            "cache_tier_protected_cap_bytes",
            snapshot.parse_cache().protected_cap(),
        )
        .field(
            "cache_tier_probationary_entries",
            snapshot.parse_cache().probationary_len(),
        )
        .field("provider_reads", snapshot.provider_reads());
}

/// The accounting calibration and the cold/warm full-project module-graph
/// request.
///
/// * `parse_cache_accounting` prints the walked accounting beside the live-heap
///   delta of the same parse, which is what calibrates
///   `ACCOUNTING_MARGIN_DIVISOR` (the margin's claim is "at least the measured
///   heap", and this line is the measurement);
/// * `parse_cache_request_cold` / `_warm` time the same request twice on one
///   frozen snapshot: the first parses, the second is served hits. Wall-clock
///   numbers are printed, never asserted.
fn parse_cache_phases(host: &AnalysisHost, corpus: &Corpus, root: &Path) {
    let snapshot = host.snapshot();
    let paths = corpus.source_files(root);

    if let Some(path) = paths.first() {
        let Some(text) = snapshot.text_for_path(path) else {
            return;
        };
        // One generation for the parse and the cache entry: the measurement is
        // of production's sharing path, not of two equal generations.
        let text = FileText::from(text);
        let Some(config) = snapshot.parse_config_for_path(path) else {
            return;
        };
        let key = ParseKey {
            path: path.clone(),
            input_revision: snapshot.input_revision(path),
            file_revision: snapshot
                .file_id_for_path(path)
                .and_then(|file_id| snapshot.file_revision(file_id)),
            source_root: snapshot.source_root_for_path(path),
            config,
        };
        let cache = ParseCache::new(usize::MAX);
        let before = Heap::reset();
        let parsed = Arc::new(ParsedFile::new(
            Arc::new(parse_file_with_config(&text, config)),
            text.clone(),
            Arc::new(key.clone()),
        ));
        let after = Heap::read();
        let accounted = accounted_bytes_of(&key, &parsed);
        assert_eq!(
            accounted,
            {
                // Cloned so the parse is still readable for the node/token
                // counts below; a refcount bump allocates nothing, so the
                // window's heap delta stays the parse's.
                cache.insert(key, Arc::clone(&parsed));
                cache.resident_bytes()
            },
            "the exposed accounting is the one the cache charges"
        );
        let retained = after.current.saturating_sub(before.current);
        let tokens = parsed.output.green.tokens().len();
        let nodes = green_node_count(&parsed.output.green);
        let mut phase = Phase::begin("parse_cache_accounting");
        phase
            .field("file", rel(root, path))
            .field("text_bytes", text.len())
            .field("tokens", tokens)
            .field("nodes", nodes)
            .field("accounted_bytes", accounted)
            .field("heap_delta_bytes", retained)
            .field(
                "heap_delta_per_source_byte",
                per_source_byte(retained, text.len()),
            )
            .field(
                "rss_bytes",
                metrics::rss_bytes().map_or_else(|| "null".to_string(), |bytes| bytes.to_string()),
            )
            .field(
                "rss_per_source_byte",
                per_source_byte_opt(metrics::rss_bytes().map(|bytes| bytes as usize), text.len()),
            )
            .field("cache_pinned_parse_bytes", snapshot.pinned_parse_bytes())
            .field(
                "accounted_over_heap_percent",
                match accounted
                    .checked_mul(100)
                    .and_then(|scaled| scaled.checked_div(retained))
                {
                    Some(percent) => percent.to_string(),
                    None => "inf".to_string(),
                },
            );
        phase.finish();
    }

    // The phase window wraps the request, so its `ms` is the request's cost.
    let mut phase = Phase::begin("parse_cache_request_cold");
    let cold = module_graph_answers(&snapshot, &paths);
    phase.field("files", paths.len());
    push_parse(&mut phase, &snapshot);
    phase.finish();

    let mut phase = Phase::begin("parse_cache_request_warm");
    let warm = module_graph_answers(&snapshot, &paths);
    // Asserted, not printed: a cache that changed an answer must abort here.
    assert!(
        cold == warm,
        "the warm request (parse hits) answered differently from the cold one"
    );
    phase
        .field("files", paths.len())
        .field("identical_to_cold", (cold == warm).to_string());
    push_parse(&mut phase, &snapshot);
    phase.finish();
}

/// The same request one edit later: the edited path must be the only miss.
fn parse_cache_after_edit(host: &AnalysisHost, corpus: &Corpus, root: &Path) {
    let snapshot = host.snapshot();
    let paths = corpus.source_files(root);
    let mut phase = Phase::begin("parse_cache_after_single_edit");
    let answers = module_graph_answers(&snapshot, &paths);
    let loaded = answers.iter().filter(|answer| answer.1).count();
    phase.field("files", paths.len()).field("loaded", loaded);
    push_parse(&mut phase, &snapshot);
    phase.finish();
}

/// Parse only versus parse + lower + bind, on one corpus file: the split that
/// says whether the parse cache can move a module load at all.
/// Bytes per source byte, rendered with two decimals: `0.00` is "nothing
/// retained per byte", and the report never divides by zero silently.
fn per_source_byte(bytes: usize, source_bytes: usize) -> String {
    per_source_byte_opt(Some(bytes), source_bytes)
}

/// [`per_source_byte`] for a reading that may be absent (`null`) or over an
/// empty corpus (`inf`).
fn per_source_byte_opt(bytes: Option<usize>, source_bytes: usize) -> String {
    let Some(bytes) = bytes else {
        return "null".to_string();
    };
    if source_bytes == 0 {
        return "inf".to_string();
    }
    format!("{:.2}", bytes as f64 / source_bytes as f64)
}

/// How many nodes a green tree holds, walked on an explicit stack (the crate's
/// deep expression chains make a recursive walk a stack overflow).
fn green_node_count(root: &GreenNode) -> usize {
    let mut nodes = 0usize;
    let mut stack: Vec<GreenNode> = vec![root.clone()];
    while let Some(node) = stack.pop() {
        nodes += 1;
        for child in node.children() {
            if let GreenElement::Node(child) = child {
                stack.push(child);
            }
        }
    }
    nodes
}

/// The **per-request text read**: what reading an open document's
/// text used to allocate, measured against the shared read that replaced it.
///
/// The removed expression is `Arc::from(document.text())` — one full copy of the
/// document per read, which every position query performed
/// (`AnalysisSnapshot::text`/`text_for_path`, `input_document`). Both arms run
/// here, in this one binary, back to back, over the **same** open document, so
/// the difference is the change and not a corpus or machine difference. The
/// reading is the window's peak: a copy is transient, so only the high-water
/// mark shows it.
///
/// `shared_peak_bytes` is expected to be zero (no allocation at all per read) and
/// `copied_peak_bytes` is expected to be the document's own size (one copy alive
/// at a time). The phase asserts only the relation it can defend — the control
/// allocates at least the copy — and prints both.
fn request_text_read(project: &Arc<ProjectModel>, corpus: &Corpus, root: &Path) {
    let Some(path) = corpus
        .source_files(root)
        .into_iter()
        .max_by_key(|path| std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0))
    else {
        return;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let uri = path_to_uri(&path);

    // A host of its own: this phase measures one open document and must not
    // move the state the phases before it measured.
    let mut host = AnalysisHost::new(project.clone(), Arc::new(SdkModel::empty()));
    host.open(Document::from_path(uri.clone(), &path, 1, text.clone()));
    let snapshot = host.snapshot();
    let iterations = 200usize;
    let document_bytes = text.len();

    // The shared read: the overlay's own generation, no allocation per read.
    let base = Heap::reset();
    let mut shared_bytes = 0usize;
    for _ in 0..iterations {
        let read = snapshot
            .text_for_path(&path)
            .expect("the open overlay answers");
        shared_bytes += read.len();
        std::hint::black_box(&read);
    }
    let after_shared = Heap::read();
    let shared_peak = after_shared.peak.saturating_sub(base.current);

    // The control: the expression this change removed.
    let base = Heap::reset();
    let mut copied_bytes = 0usize;
    for _ in 0..iterations {
        let read = Arc::<str>::from(
            host.document(&uri)
                .expect("the document is open")
                .doc
                .text(),
        );
        copied_bytes += read.len();
        std::hint::black_box(&read);
    }
    let after_copied = Heap::read();
    let copied_peak = after_copied.peak.saturating_sub(base.current);

    let mut phase = Phase::begin("request_text_read");
    phase
        .field("file", rel(root, &path))
        .field("document_bytes", document_bytes)
        .field("iterations", iterations)
        .field("shared_reads_bytes", shared_bytes)
        .field("copied_reads_bytes", copied_bytes)
        .field("shared_peak_bytes", shared_peak)
        .field("copied_peak_bytes", copied_peak)
        .field(
            "copied_peak_per_iteration",
            per_source_byte(copied_peak, iterations),
        )
        .field(
            "rss_bytes",
            metrics::rss_bytes().map_or_else(|| "null".to_string(), |bytes| bytes.to_string()),
        );
    phase.finish();
    assert_eq!(
        shared_bytes, copied_bytes,
        "both arms read the same bytes, so only the allocation differs"
    );
    assert!(
        copied_peak >= document_bytes,
        "the control holds at least one whole copy of the document ({copied_peak} < {document_bytes})"
    );
    assert!(
        shared_peak < copied_peak,
        "the shared read must allocate strictly less than the copy ({shared_peak} !< {copied_peak})"
    );
}

/// The **sharing measurement**: how many of the corpus' loaded
/// modules read the very text generation their parse holds.
///
/// The removed defect was a copy per file: `LoadedModule::build` built a
/// `Document` from `&*parsed.text` (a full `String` copy plus a `LineIndex`
/// rebuild), and every request that read an open document's text copied it
/// again. This phase is the evidence rather than the claim: it loads every
/// corpus file the way a request does and compares the module's text handle
/// with the parse's **by pointer identity** — equal bytes would not prove that
/// no copy was made, and a copy is exactly what the pin must catch.
///
/// `generations_copied` must be zero and `shared_line_indexes` must equal
/// `modules` (after the phase asks each document for a position, which is what
/// builds an index). `avoided_copy_bytes` is the sum of the texts a copying
/// implementation would have allocated on top of the parses.
fn text_generation_sharing(host: &AnalysisHost, corpus: &Corpus, root: &Path) {
    let snapshot = host.snapshot();
    let paths = corpus.source_files(root);
    let graph = ModuleGraph::new(&snapshot);
    let before = Heap::reset();
    let mut source_bytes = 0usize;
    let mut modules = 0usize;
    let mut shared = 0usize;
    let mut copied = 0usize;
    let mut text_bytes_not_copied = 0usize;
    let mut shared_indexes = 0usize;
    for path in &paths {
        let Some(parsed) = snapshot.parse_file(path) else {
            continue;
        };
        source_bytes += parsed.text.len();
        let Some(module) = graph.load(path) else {
            continue;
        };
        modules += 1;
        // The bytes a per-module `Document` copy would have allocated. Every
        // module goes into the total, so the figure is "what the removed copy
        // cost per load", not "what a defective run happened to copy".
        text_bytes_not_copied += module.document.len();
        if module.document.file_text().shares_text_with(&parsed.text) {
            shared += 1;
        } else {
            copied += 1;
        }
        // Asking for a position is what builds an index; over a shared
        // generation the parse's own index answers instead of a second one.
        let lines = module.document.line_index().line_count();
        assert!(lines > 0, "{} has at least one line", rel(root, path));
        if module
            .document
            .file_text()
            .shares_line_index_with(&parsed.text)
        {
            shared_indexes += 1;
        }
    }
    let after = Heap::read();
    let retained = after.current.saturating_sub(before.current);
    let mut phase = Phase::begin("text_generation_sharing");
    phase
        .field("files", paths.len())
        .field("modules", modules)
        .field("source_bytes", source_bytes)
        .field("generations_shared", shared)
        .field("generations_copied", copied)
        .field("shared_line_indexes", shared_indexes)
        .field("text_bytes_not_copied", text_bytes_not_copied)
        .field("cache_bytes", snapshot.parse_cache().resident_bytes())
        .field("cache_pinned_parse_bytes", snapshot.pinned_parse_bytes())
        .field(
            "cache_external_pinned_parse_bytes",
            snapshot.cache_external_pinned_parse_bytes(),
        )
        .field("heap_delta_bytes", retained)
        .field(
            "heap_delta_per_source_byte",
            per_source_byte(retained, source_bytes),
        )
        .field(
            "rss_bytes",
            metrics::rss_bytes().map_or_else(|| "null".to_string(), |bytes| bytes.to_string()),
        )
        .field("provider_reads", snapshot.provider_reads());
    phase.finish();
    assert_eq!(
        copied, 0,
        "every loaded module must read its parse's text generation, not a copy"
    );
    assert_eq!(
        shared_indexes, modules,
        "every loaded module must share the parse's line index"
    );
}

/// The cross-request **semantic summary**: the same jump three
/// times over *new snapshots* — cold, hot, and after a body edit — with the
/// derived-summary cache off and with its default budget.
///
/// The claim this measures is the counter split, not a wall clock: with the
/// cache off every request re-executes the lowering and the binder; with it on
/// the hot request and the post-edit request report **hits** for every file but
/// the edited one, which is what "a hot parse hit is a hot semantic hit" means.
/// The answers are compared across the two arms, so the saving cannot be a
/// change in what was answered.
fn semantic_cache_phases(corpus: &Corpus, root: &Path, project: &Arc<ProjectModel>) {
    let targets: Vec<PathBuf> = corpus.source_files(root).into_iter().take(64).collect();
    let Some(first) = targets.first().cloned() else {
        return;
    };
    let mut answers_by_arm: Vec<(&'static str, ModuleAnswers)> = Vec::new();

    for (arm, budget) in [("off", 0usize), ("on", DEFAULT_PARSE_CACHE_BYTES)] {
        let mut host = AnalysisHost::new(project.clone(), Arc::new(SdkModel::empty()))
            .with_semantic_cache_budget(budget);
        host.load_reachable(&targets);

        let mut phase = Phase::begin("semantic_summary_cold");
        let snapshot = host.snapshot();
        let cold = module_graph_answers(&snapshot, &targets);
        phase.field("arm", arm).field("files", targets.len());
        push_semantic(&mut phase, &snapshot);
        phase.finish();

        // The **hot** request: a new snapshot of the same frozen inputs, which is
        // exactly the shape a second editor request takes.
        let mut phase = Phase::begin("semantic_summary_hot");
        let snapshot = host.snapshot();
        let hot = module_graph_answers(&snapshot, &targets);
        let executions = snapshot.query_executions(QueryKind::ItemTree);
        phase
            .field("arm", arm)
            .field("files", targets.len())
            .field("identical_to_cold", (cold == hot).to_string());
        push_semantic(&mut phase, &snapshot);
        phase.finish();
        assert!(cold == hot, "the hot request answered differently");
        if budget == 0 {
            assert!(
                executions > 0,
                "the cache is off, so the hot request must lower again"
            );
        } else {
            assert_eq!(
                executions, 0,
                "with the cache on the hot request executes no lowering"
            );
        }

        // The **post-edit** request: one file's body gains a comment, so its
        // generation moves while every other file's does not.
        let text = std::fs::read_to_string(&first).expect("the generated file is readable");
        let uri = path_to_uri(&first);
        host.open_document(Document::from_path(uri.clone(), &first, 1, text.clone()));
        host.change(
            &uri,
            2,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: format!("{text}\n// semantic-cache phase body edit\n"),
            }],
        )
        .expect("the body edit applies");
        let mut phase = Phase::begin("semantic_summary_post_edit");
        let snapshot = host.snapshot();
        let edited = module_graph_answers(&snapshot, &targets);
        let executions = snapshot.query_executions(QueryKind::ItemTree);
        phase
            .field("arm", arm)
            .field("files", targets.len())
            .field("edited", rel(root, &first));
        push_semantic(&mut phase, &snapshot);
        phase.finish();
        if budget == 0 {
            assert!(
                executions > 0,
                "the cache is off, so the edit request lowers"
            );
        } else {
            assert_eq!(
                executions, 1,
                "only the edited file is lowered again; every other file is a hit"
            );
        }
        assert!(
            edited.iter().filter(|answer| answer.1).count() == hot.iter().filter(|a| a.1).count(),
            "the body edit changed which files load"
        );
        answers_by_arm.push((arm, edited));
    }

    assert_eq!(
        answers_by_arm[0].1, answers_by_arm[1].1,
        "the cache's presence changed an answer"
    );
}

/// The semantic-cache fields of one phase: the three query kinds the cache
/// serves, its own counters, and what it retains.
fn push_semantic(phase: &mut Phase, snapshot: &AnalysisSnapshot) {
    let stats = snapshot.semantic_cache().stats();
    let item = snapshot.query_stat(QueryKind::ItemTree);
    let summary = snapshot.query_stat(QueryKind::SemanticSummary);
    phase
        .field("item_tree_executions", item.executions)
        .field("item_tree_hits", item.hits)
        .field("semantic_executions", summary.executions)
        .field("semantic_hits", summary.hits)
        .field("semantic_entries", stats.entries)
        .field("semantic_resident_bytes", stats.resident_bytes)
        .field("semantic_pinned_parse_bytes", stats.pinned_parse_bytes)
        .field("semantic_lowering_builds", stats.lowering_builds)
        .field("semantic_lowering_hits", stats.lowering_hits)
        .field("semantic_binder_builds", stats.binder_builds)
        .field("semantic_binder_hits", stats.binder_hits)
        .field("semantic_evictions", stats.evictions)
        .field("semantic_superseded", stats.superseded);
}

fn load_cost_split(host: &AnalysisHost, corpus: &Corpus, root: &Path) {
    const ROUNDS: usize = 20;
    let Some(path) = corpus.source_files(root).last().cloned() else {
        return;
    };
    let text = std::fs::read_to_string(&path).expect("read the corpus file");
    let sdk = Arc::new(SdkModel::empty());
    let mut uncached =
        AnalysisHost::new(Arc::new(host.project().clone()), sdk).with_parse_cache_budget(0);
    let report = uncached.load_reachable(std::slice::from_ref(&path));
    let cold_snapshot = uncached.snapshot();
    let cached = host.snapshot();
    let Some(config) = cached.parse_config_for_path(&path) else {
        return;
    };

    let parse_started = Instant::now();
    for _ in 0..ROUNDS {
        let parsed = parse_with_config(&text, config);
        std::hint::black_box(&parsed);
    }
    let parse_ms = parse_started.elapsed().as_secs_f64() * 1000.0 / ROUNDS as f64;

    let cold_started = Instant::now();
    for _ in 0..ROUNDS {
        let graph = ModuleGraph::new(&cold_snapshot);
        let loaded = graph.load(&path);
        std::hint::black_box(&loaded);
    }
    let cold_ms = cold_started.elapsed().as_secs_f64() * 1000.0 / ROUNDS as f64;

    let warm_started = Instant::now();
    for _ in 0..ROUNDS {
        let graph = ModuleGraph::new(&cached);
        let loaded = graph.load(&path);
        std::hint::black_box(&loaded);
    }
    let warm_ms = warm_started.elapsed().as_secs_f64() * 1000.0 / ROUNDS as f64;

    let mut phase = Phase::begin("parse_cache_load_cost_split");
    phase
        .field("file", rel(root, &path))
        .field("probe_load_truncated", report.truncated)
        .field("probe_load_files", report.files)
        .field("text_bytes", text.len())
        .field("rounds", ROUNDS)
        .field("parse_only_ms", format!("{parse_ms:.4}"))
        .field("load_uncached_ms", format!("{cold_ms:.4}"))
        .field("load_parse_hit_ms", format!("{warm_ms:.4}"))
        .field(
            "parse_share_percent",
            format!("{:.1}", parse_ms * 100.0 / cold_ms.max(f64::MIN_POSITIVE)),
        )
        .field(
            "lower_bind_share_percent",
            format!("{:.1}", warm_ms * 100.0 / cold_ms.max(f64::MIN_POSITIVE)),
        )
        .field(
            "warm_parse_stats",
            format!("{:?}", cached.query_stat(QueryKind::Parse)),
        );
    phase.finish();
}

/// The checker's planning pass, measured (roadmap `R5-CHECK-PLANNING-LOAD-COST`).
///
/// A `CheckSession` schedules module-SCC groups, and planning a group loads
/// its targets through `ModuleGraph::load` — the query the parse cache serves.
/// This phase reports what one run leaves in the cache (one entry per target is
/// the signature of one load per target) and then replays the planning pass on
/// the same host: if the run had asked twice for a target, the cache would
/// already have served it, and the replay's exact hit count says how much of a
/// *repeated* run the cache removes. Whether a *single* run gets faster is not
/// asserted here — `arkts_check` reports it.
fn check_planning_profile(corpus: &Corpus, root: &Path, project: &Arc<ProjectModel>) {
    let mut session = CheckSession::with_model(
        project.clone(),
        Arc::new(SdkModel::empty()),
        CheckProfile::SyntaxOnly,
        LoadBudget::default(),
    )
    .with_parallelism(1);
    let targets = corpus.source_files(root);
    let started = Instant::now();
    let report = session.run();
    let run_ms = started.elapsed().as_secs_f64() * 1000.0;
    let after_run = session.snapshot();

    let mut phase = Phase::begin("check_planning_profile");
    phase
        .field("ms_run", format!("{run_ms:.1}"))
        .field("targets", report.targets())
        .field("checked", report.checked())
        .field("groups", session.schedule().len())
        .field("planning_chunks", session.planning_chunks())
        .field("peak_planning_modules", session.peak_planning_modules())
        .field("cache_entries_after_run", after_run.parse_cache().len())
        .field(
            "cache_bytes_after_run",
            after_run.parse_cache().resident_bytes(),
        )
        // The planning boundary's own read count. `session.provider_reads()`
        // is structurally zero — it re-snapshots, and a snapshot starts with a
        // fresh read memo — so printing it here would report a measurement that
        // cannot move. This one is captured on the snapshot the run planned on;
        // the snapshot-level `provider_reads` of a *held* snapshot is printed by
        // the phases that hold one (`after_run`, above).
        .field("planning_provider_reads", session.planning_provider_reads());
    phase.finish();

    // The planning pass replayed on the same host: what a second run reuses.
    let mut phase = Phase::begin("check_planning_replay");
    let replayed = module_graph_answers(&after_run, &targets);
    let loaded = replayed.iter().filter(|answer| answer.1).count();
    phase
        .field("files", targets.len())
        .field("loaded", loaded)
        .field(
            "one_entry_per_target",
            (after_run.parse_cache().len() == targets.len()).to_string(),
        );
    push_parse(&mut phase, &after_run);
    phase.finish();
}

/// The same answers with the cache off (a zero-byte budget) and on (the
/// default budget), over the whole replay corpus: diagnostics, module-graph
/// answers and resolved targets.
fn cache_answer_equality(corpus: &Corpus, root: &Path, project: &Arc<ProjectModel>) {
    let seeds = corpus.source_files(root);
    let mut off =
        AnalysisHost::new(project.clone(), Arc::new(SdkModel::empty())).with_parse_cache_budget(0);
    let mut on = AnalysisHost::new(project.clone(), Arc::new(SdkModel::empty()));
    let off_load = off.load_reachable(&seeds);
    let on_load = on.load_reachable(&seeds);
    let off_snapshot = off.snapshot();
    let on_snapshot = on.snapshot();

    let mut phase = Phase::begin("parse_cache_answer_equality");
    let off_diagnostics = diagnose_all(&off_snapshot, CheckProfile::Full);
    let on_diagnostics = diagnose_all(&on_snapshot, CheckProfile::Full);
    let off_modules = module_graph_answers(&off_snapshot, &seeds);
    let on_modules = module_graph_answers(&on_snapshot, &seeds);
    let off_first = off_snapshot.query_stat(QueryKind::Parse);
    let on_first = on_snapshot.query_stat(QueryKind::Parse);

    // The repeat request: the cache-on host must be served hits, and the
    // answers must not move. The cache-off host re-parses, which is the
    // control that makes "identical" a measurement rather than a tautology.
    let on_again = module_graph_answers(&on_snapshot, &seeds);
    let on_second = on_snapshot.query_stat(QueryKind::Parse);
    let off_again = module_graph_answers(&off_snapshot, &seeds);
    let off_second = off_snapshot.query_stat(QueryKind::Parse);
    let on_repeat = QueryStat::new(
        on_second.executions - on_first.executions,
        on_second.hits - on_first.hits,
    );
    let off_repeat = QueryStat::new(
        off_second.executions - off_first.executions,
        off_second.hits - off_first.hits,
    );
    // Every equality below is an assertion, not a printed field: a cache that
    // changed an answer must abort the benchmark with the message that names
    // the comparison, in the cache-off/cache-on comparison, the cold/warm
    // comparison above and both repeat comparisons.
    assert!(
        same_results(&off_diagnostics, &on_diagnostics),
        "the cache changed a diagnostic: {} off vs {} on",
        total_diagnostics(&off_diagnostics),
        total_diagnostics(&on_diagnostics)
    );
    assert_eq!(
        off_modules, on_modules,
        "the cache changed a module-graph answer (cache off vs cache on)"
    );
    assert_eq!(on_again, on_modules, "the repeat request moved an answer");
    assert_eq!(off_again, off_modules, "the repeat request moved an answer");
    assert_eq!(
        on_again, off_again,
        "the two hosts' repeat answers disagree (cache off vs cache on)"
    );
    assert_eq!(
        off_repeat,
        QueryStat::new(seeds.len(), 0),
        "the cache-off repeat must re-parse every file"
    );
    // The pinned contract of a repeat request is its *answers*; the hit rate is
    // information, and it is only all-hits when the project fits the budget.
    // Since `R2-QUERY-CACHE-POLICY` the budget is sized for the measured
    // working set and the cache has two segments, so a corpus that fits is
    // all-hits on the repeat and an over-budget one loses its *probationary*
    // entries (the swept closed files) while whatever the session has opened or
    // already hit stays protected. The assertion below is therefore an
    // all-hits assertion exactly when the corpus is resident, and the
    // over-budget run reports its measured rate and its two segments instead of
    // aborting.
    assert_eq!(
        on_repeat.executions + on_repeat.hits,
        seeds.len(),
        "the repeat request asks for every file exactly once"
    );
    let resident_all = on_snapshot.parse_cache().len() == seeds.len()
        && on_snapshot.parse_cache().evictions() == 0;
    if resident_all {
        assert_eq!(
            on_repeat,
            QueryStat::new(0, seeds.len()),
            "the cache-on repeat of a corpus that fits the budget must be all hits"
        );
    } else {
        note(
            "parse_cache_repeat_over_budget",
            format!(
                "executions={} hits={} resident={} budget_bytes={}",
                on_repeat.executions,
                on_repeat.hits,
                on_snapshot.parse_cache().len(),
                on_snapshot.parse_cache().budget_bytes(),
            ),
        );
    }

    phase
        .field("files", seeds.len())
        .field("loaded_off", off_load.files)
        .field("loaded_on", on_load.files)
        .field("diagnostics_off", total_diagnostics(&off_diagnostics))
        .field("diagnostics_on", total_diagnostics(&on_diagnostics))
        .field(
            "diagnostics_identical",
            same_results(&off_diagnostics, &on_diagnostics),
        )
        .field("modules_identical", (off_modules == on_modules).to_string())
        .field(
            "repeat_modules_identical",
            (on_again == off_again).to_string(),
        )
        .field("parse_off_first", format!("{off_first:?}"))
        .field("parse_on_first", format!("{on_first:?}"))
        .field("parse_off_repeat", format!("{off_repeat:?}"))
        .field("parse_on_repeat", format!("{on_repeat:?}"))
        .field("parse_on_repeat_all_hits", resident_all.to_string())
        .field("cache_on_entries", on_snapshot.parse_cache().len())
        .field("cache_on_bytes", on_snapshot.parse_cache().resident_bytes())
        .field("cache_on_evictions", on_snapshot.parse_cache().evictions())
        .field("provider_reads_off", off_snapshot.provider_reads())
        .field("provider_reads_on", on_snapshot.provider_reads());
    phase.finish();
}

fn report_machine(options: &Options) {
    let cores = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(0);
    note("cores", cores);
    note("os", std::env::consts::OS);
    note("arch", std::env::consts::ARCH);
    note(
        "profile",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
    );
    note("modules", options.spec.modules);
    note("files_per_module", options.spec.files_per_module);
    note("damaged", options.spec.damaged);
}

/// Cold load, both halves the loader owns: the bare closure walk over every
/// generated source file, then the project preload the server runs at
/// `initialize` (target enumeration + closure + one atomic apply).
fn cold_load(host: &mut AnalysisHost, seeds: &[PathBuf]) {
    let mut phase = Phase::begin("cold_load_reachable");
    let report = host.load_reachable(seeds);
    push_load_report(&mut phase, &report);
    phase.finish();

    let mut phase = Phase::begin("cold_load_preload");
    let load = host.preload_project();
    phase.field("targets", load.targets.len());
    push_load_report(&mut phase, &load.report);
    phase.field(
        "complete",
        host.input_completeness().is_complete().to_string(),
    );
    phase.finish();
}

fn push_load_report(phase: &mut Phase, report: &LoadReport) {
    phase
        .field("files", report.files)
        .field("dirs", report.dirs)
        .field("provider_files", report.provider_files)
        .field("provider_dirs", report.provider_dirs)
        .field("provider_reads", report.provider_reads())
        .field("rounds", report.rounds)
        .field("removed", report.removed.len())
        .field("failures", report.failures.len())
        .field("truncated", report.truncated);
}

/// What the load retained: the published file table, its text bytes, and the
/// live heap around it.
fn retained_inputs(host: &AnalysisHost) {
    let snapshot = host.snapshot();
    let files = replay::published_files(&snapshot);
    let text_bytes: usize = files
        .iter()
        .filter_map(|(file_id, _)| snapshot.text(*file_id))
        .map(|text| text.len())
        .sum();
    note("published_files", files.len());
    note("published_text_bytes", text_bytes);
    note("published_dirs", snapshot.inputs().dir_count());
    note("published_absences", snapshot.inputs().absent_count());
}

/// First diagnostics pass: one line per profile, each on a **fresh** snapshot,
/// so `provider_reads` is the honest count of provider round trips that
/// request performed (a shared snapshot would answer the later profiles from
/// the earlier one's memo).
fn diagnostics_first(host: &AnalysisHost) -> Vec<(PathBuf, Vec<Diagnostic>)> {
    let mut full = Vec::new();
    for (phase_name, label, profile) in [
        (
            "diagnostics_first_syntax",
            "syntax",
            CheckProfile::SyntaxOnly,
        ),
        (
            "diagnostics_first_semantic",
            "semantic",
            CheckProfile::Semantic,
        ),
        ("diagnostics_first_full", "full", CheckProfile::Full),
    ] {
        let snapshot = host.snapshot();
        let mut phase = Phase::begin(phase_name);
        let results = diagnose_all(&snapshot, profile);
        let with_text = replay::published_files(&snapshot)
            .iter()
            .filter(|(file_id, _)| snapshot.text(*file_id).is_some())
            .count();
        phase
            .field("profile", label)
            .field("files", results.len())
            .field("files_with_text", with_text)
            .field("diagnostics", total_diagnostics(&results))
            .field("provider_reads", snapshot.provider_reads());
        phase.finish();
        if profile == CheckProfile::Full {
            full = results;
        }
    }
    full
}

/// Repeat-query determinism: a second snapshot over the same input table, then
/// a repeat of the same request on one snapshot. Both must agree diagnostic for
/// diagnostic, ordering included, and the fresh snapshot must answer with zero
/// provider reads — that is what "the preload froze every input" means.
fn determinism(host: &AnalysisHost, first: &[(PathBuf, Vec<Diagnostic>)]) {
    let snapshot = host.snapshot();
    let mut phase = Phase::begin("determinism_second_snapshot");
    let second = diagnose_all(&snapshot, CheckProfile::Full);
    let repeated = diagnose_all(&snapshot, CheckProfile::Full);
    phase
        .field("files", second.len())
        .field("diagnostics", total_diagnostics(&second))
        .field("identical_to_first_pass", same_results(first, &second))
        .field(
            "identical_to_repeat_query",
            same_results(&second, &repeated),
        )
        .field("provider_reads", snapshot.provider_reads());
    phase.finish();
}

/// One open-document edit phase: the edit goes through the host's LSP change
/// path, the new snapshot is diffed against the old one, and the edited file
/// plus the whole published set are re-diagnosed.
fn edit_phase(
    name: &'static str,
    host: &mut AnalysisHost,
    root: &Path,
    corpus: &Corpus,
    target: (usize, usize),
    edit: &TextEditSpec,
) {
    let path = corpus.source_path(root, target.0, target.1);
    let uri = path_to_uri(&path);
    let before = host.snapshot();
    let file_id = before
        .file_id_for_path(&path)
        .expect("the edited file is a published input");
    let text = before.text(file_id).expect("the edited file has text");
    let expected_text = edit.apply(&text).expect("the edit anchor is unique once");

    let mut phase = Phase::begin(name);
    phase
        .field("file", rel(root, &path))
        .field("anchor", format!("{:?}", edit.anchor()))
        .field("insert", format!("{:?}", edit.insert()));

    host.open_document(Document::from_path(uri.clone(), &path, 1, text.to_string()));
    let opened = host.snapshot();
    let before_edit = check_diagnostics(&opened, file_id, CheckProfile::Full);

    let edit_started = Instant::now();
    let edited_bytes = apply_lsp_edit(host, &uri, 2, &text, edit)
        .expect("the LSP change is accepted by an open document");
    phase.field("ms_edit", millis(edit_started.elapsed()));
    let after = host.snapshot();

    phase
        .field("open_document_bytes", text.len())
        .field(
            "edit_bytes",
            format!("{}..{}", edited_bytes.start, edited_bytes.end),
        )
        .field(
            "document_equals_expected_text",
            (after.text(file_id).as_deref() == Some(expected_text.as_str())).to_string(),
        )
        .field("diagnostics_before_file", before_edit.len());

    let input_changes = changed_input_revisions(&before, &after);
    let file_changes = changed_file_revisions(&opened, &after);
    phase
        .field("input_revisions_changed", input_changes.len())
        .field("input_revisions", rel_all(root, &input_changes))
        .field("file_revisions_changed", file_changes.len())
        .field("file_revisions", rel_ids(root, &file_changes));

    let single_started = Instant::now();
    let one = check_diagnostics(&after, file_id, CheckProfile::Full);
    phase
        .field("ms_rediagnose_file", millis(single_started.elapsed()))
        .field("diagnostics_after_file", one.len());

    let all_started = Instant::now();
    let all = diagnose_all(&after, CheckProfile::Full);
    phase
        .field("ms_rediagnose_all", millis(all_started.elapsed()))
        .field("diagnostics_after_all", total_diagnostics(&all))
        .field(
            "diagnostics_file_delta",
            signed(one.len(), before_edit.len()),
        )
        .field("provider_reads_after_edit", after.provider_reads());
    phase.finish();
}

/// One manifest edit phase: rewrite the file on disk, rediscover the project,
/// reload through one atomic transaction, and report what actually moved.
fn manifest_phase(
    name: &'static str,
    host: &mut AnalysisHost,
    root: &Path,
    rewrite: impl Fn(&str) -> String,
    manifest: PathBuf,
) {
    let before = host.snapshot();
    let digest_before = before.project.config_digest.clone();
    let text = std::fs::read_to_string(&manifest).expect("read the manifest");
    let edited = rewrite(&text);
    assert_ne!(edited, text, "the manifest edit must change the file");
    std::fs::write(&manifest, &edited).expect("write the manifest");

    let mut phase = Phase::begin(name);
    phase.field("manifest", rel(root, &manifest));
    let project = Arc::new(ProjectModel::discover(root).expect("rediscover the project"));
    let reload_started = Instant::now();
    let load = host
        .reload_project(project, Arc::new(SdkModel::empty()))
        .unwrap_or_else(|error| panic!("the replay reload must publish: {error}"));
    phase.field("ms_reload", millis(reload_started.elapsed()));
    phase
        .field("targets", load.targets.len())
        .field("files", load.report.files)
        .field("dirs", load.report.dirs)
        .field("provider_files", load.report.provider_files)
        .field("provider_dirs", load.report.provider_dirs)
        .field("provider_reads", load.report.provider_reads())
        .field("truncated", load.report.truncated)
        .field("failures", load.report.failures.len());

    let after = host.snapshot();
    phase
        .field(
            "config_digest_changed",
            (after.project.config_digest != digest_before).to_string(),
        )
        .field("compile_sdk", format!("{:?}", after.project.sdk.compile));
    let input_changes = changed_input_revisions(&before, &after);
    let file_changes = changed_file_revisions(&before, &after);
    let config_changes = changed_parse_configs(&before, &after);
    phase
        .field("input_revisions_changed", input_changes.len())
        .field("input_revisions", rel_all(root, &input_changes))
        .field("file_revisions_changed", file_changes.len())
        .field("parse_configs_changed", config_changes.len())
        .field(
            "parse_configs_changed_all",
            (config_changes.len() == after.known_paths().len()).to_string(),
        )
        .field(
            "complete",
            host.input_completeness().is_complete().to_string(),
        );

    let started = Instant::now();
    let diagnosed = diagnose_all(&after, CheckProfile::Full);
    phase
        .field("ms_rediagnose_all", millis(started.elapsed()))
        .field("diagnostics_after_all", total_diagnostics(&diagnosed))
        .field("provider_reads_after_query", after.provider_reads());
    phase.finish();
}
