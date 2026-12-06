//!  report: the index-backed `ParseCache` at scale.
//!
//! ```text
//! cargo run -p arkts-lsp --release --example parse_cache_bench
//! cargo run -p arkts-lsp --release --example parse_cache_bench -- --layers 1k,4k,16k,64k
//! ```
//!
//! Three measurements, all printed as `phase=... key=value` lines:
//!
//! * `visit_counts` — the cache's deterministic `visited_entries` counter for a
//!   predecessor lookup and an invalidation of one path, present and absent, at
//!   1k/4k/16k/64k resident entries. The number must not move with the
//!   population: that is the complexity claim the issue is about, and the
//!   release/latency numbers below are only there to show the shape on a real
//!   machine.
//! * `eviction` — filling a fitted budget and then admitting one off-budget
//!   entry: how many entries it evicts and how many visits that cost.
//! * `workers` / `starvation` — 1/2/4/8-thread mixed workloads over one shared
//!   cache: throughput, per-operation P50/P95/P99, lock waits, transient and
//!   retained bytes, and a starvation scenario in which a thread repeatedly
//!   admits an entry that evicts several others while interactive lookups keep
//!   running. Latency is **reported**, never asserted, and
//!   the starvation check is a progress fact: every interactive lookup
//!   completed and some of them hit.
//!
//! Nothing here touches the network or the filesystem; the fixture is built in
//! memory, so the numbers describe the cache and nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use arkts_lsp::analysis::query::{CacheTier, ParseCache, ParseKey, ParsedFile, accounted_bytes_of};
use arkts_lsp::base_db::SourceRootId;
use arkts_lsp::syntax::{ParseConfig, parse_with_config};
use arkts_lsp::text::FileText;

// -------------------------------------------------------------- heap counting

/// A counting allocator, so "transient" (the window's peak) and "retained" (the
/// window's end) are the bytes this process really held, not the cache's own
/// estimate. `replay_bench.rs` keeps the same scaffold for the same reason.
struct CountingAllocator;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grow(bytes: usize) {
    let live = CURRENT.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

fn shrink(bytes: usize) {
    CURRENT.fetch_sub(bytes, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            grow(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        shrink(layout.size());
        unsafe { System.dealloc(pointer, layout) };
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_pointer = unsafe { System.realloc(pointer, layout, new_size) };
        if !new_pointer.is_null() {
            shrink(layout.size());
            grow(new_size);
        }
        new_pointer
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[derive(Debug, Clone, Copy)]
struct Heap {
    current: usize,
    peak: usize,
}

impl Heap {
    fn reset() -> Heap {
        let current = CURRENT.load(Ordering::Relaxed);
        PEAK.store(current, Ordering::Relaxed);
        Heap {
            current,
            peak: current,
        }
    }

    fn read() -> Heap {
        Heap {
            current: CURRENT.load(Ordering::Relaxed),
            peak: PEAK.load(Ordering::Relaxed),
        }
    }
}

// -------------------------------------------------------------------- fixture

const SOURCE: &str = "export const value = 1;\n";
const LAYERS_ENV: &str = "HAPX_PARSE_CACHE_LAYERS";
const DEFAULT_LAYERS: [usize; 4] = [1_000, 4_000, 16_000, 64_000];

fn population_path(index: usize) -> String {
    format!("/scale/f{index:08}.ets")
}

fn unit(
    path: &str,
    root: Option<SourceRootId>,
    revision: Option<u64>,
) -> (ParseKey, Arc<ParsedFile>) {
    unit_with_text(path, root, revision, SOURCE)
}

fn unit_with_text(
    path: &str,
    root: Option<SourceRootId>,
    revision: Option<u64>,
    source: &str,
) -> (ParseKey, Arc<ParsedFile>) {
    let text: Arc<str> = Arc::from(source);
    let key = ParseKey {
        path: PathBuf::from(path),
        input_revision: None,
        file_revision: revision,
        source_root: root,
        config: ParseConfig::arkts(),
    };
    let parsed = Arc::new(ParsedFile::new(
        Arc::new(parse_with_config(&text, key.config)),
        FileText::from(text),
        Arc::new(key.clone()),
    ));
    (key, parsed)
}

/// The fixture: `population` population entries, two revisions of one hot path
/// (the edit path) and an absent path for the miss cases.
struct Fixture {
    cache: ParseCache,
    hot: Vec<ParseKey>,
    resident: Vec<PathBuf>,
    root: SourceRootId,
    absent: PathBuf,
}

impl Fixture {
    fn new(population: usize, budget: usize) -> Fixture {
        let root = SourceRootId::from_raw(11);
        let cache = ParseCache::new(budget);
        let mut resident = Vec::with_capacity(population);
        for index in 0..population {
            let path = population_path(index);
            let (key, file) = unit(&path, Some(root), None);
            cache.insert(key, file);
            resident.push(PathBuf::from(path));
        }
        let hot = (1..=2u64)
            .map(|revision| {
                let (key, file) = unit("/scale/hot.ets", Some(root), Some(revision));
                cache.insert(key.clone(), file);
                key
            })
            .collect();
        Fixture {
            cache,
            hot,
            resident,
            root,
            absent: PathBuf::from("/scale/never-parsed.ets"),
        }
    }

    fn hot_path(&self) -> &Path {
        &self.hot[0].path
    }
}

// --------------------------------------------------------------------- report

fn note(key: &str, value: impl std::fmt::Display) {
    println!("{key}={value}");
}

fn phase(name: &str, fields: &[(&str, String)]) {
    let mut line = format!("phase={name}");
    for (key, value) in fields {
        line.push(' ');
        line.push_str(key);
        line.push('=');
        line.push_str(value);
    }
    println!("{line}");
}

/// P50/P95/P99/max of a nanosecond sample, nearest-rank.
fn percentiles(mut samples: Vec<u64>) -> (u64, u64, u64, u64) {
    if samples.is_empty() {
        return (0, 0, 0, 0);
    }
    samples.sort_unstable();
    let at = |percent: usize| samples[(samples.len() * percent / 100).min(samples.len() - 1)];
    (at(50), at(95), at(99), *samples.last().expect("non-empty"))
}

fn us(nanos: u64) -> String {
    format!("{:.3}", nanos as f64 / 1_000.0)
}

// --------------------------------------------------------------- measurements

/// The deterministic work counter at each layer: the number must be the same
/// at 1k and at 64k, and zero for a path that is not resident.
fn visit_counts(layers: &[usize]) {
    for population in layers {
        let fixture = Fixture::new(*population, usize::MAX);
        let before = fixture.cache.visited_entries();
        let predecessor = fixture
            .cache
            .most_recent_for(fixture.hot_path(), ParseConfig::arkts());
        let predecessor_present = fixture.cache.visited_entries() - before;
        let before = fixture.cache.visited_entries();
        let absent = fixture
            .cache
            .most_recent_for(&fixture.absent, ParseConfig::arkts());
        let predecessor_absent = fixture.cache.visited_entries() - before;
        let before = fixture.cache.visited_entries();
        let dropped = fixture.cache.invalidate_path(fixture.hot_path());
        let invalidate_present = fixture.cache.visited_entries() - before;
        let before = fixture.cache.visited_entries();
        let unrelated = fixture.cache.invalidate_path(&fixture.absent);
        let invalidate_absent = fixture.cache.visited_entries() - before;

        let started = Instant::now();
        let warm = fixture
            .cache
            .most_recent_for(&fixture.resident[population / 2], ParseConfig::arkts())
            .is_some();
        let lookup_ns = started.elapsed().as_nanos() as u64;
        phase(
            "visit_counts",
            &[
                ("n", population.to_string()),
                ("resident", fixture.cache.len().to_string()),
                (
                    "predecessor_present",
                    format!("{predecessor_present} (found={})", predecessor.is_some()),
                ),
                (
                    "predecessor_absent",
                    format!("{predecessor_absent} (found={})", absent.is_some()),
                ),
                (
                    "invalidate_present",
                    format!("{invalidate_present} (dropped={dropped})"),
                ),
                (
                    "invalidate_absent",
                    format!("{invalidate_absent} (dropped={unrelated})"),
                ),
                ("warm_lookup_found", warm.to_string()),
                ("warm_lookup_us", us(lookup_ns)),
            ],
        );
    }
}

/// Filling a fitted budget and then admitting one off-budget entry: how many
/// entries it evicts and what that cost in visits.
fn eviction(layers: &[usize]) {
    let big_source = format!("export const big = \"{}\";\n", "x".repeat(200_000));
    for population in layers {
        let (probe, probe_file) = unit(&population_path(0), Some(SourceRootId::from_raw(11)), None);
        let entry_bytes = accounted_bytes_of(&probe, &probe_file);
        let fixture = Fixture::new(*population, entry_bytes * population);
        let fill = fixture.cache.len();
        let heap = Heap::reset();
        let before = fixture.cache.visited_entries();
        let started = Instant::now();
        let (big, big_file) =
            unit_with_text("/scale/big.ets", Some(fixture.root), None, &big_source);
        fixture.cache.admit(big, big_file, CacheTier::Probationary);
        let elapsed = started.elapsed().as_nanos() as u64;
        let after = Heap::read();
        let evicted = fill + 1 - fixture.cache.len();
        let visits = fixture.cache.visited_entries() - before;
        phase(
            "eviction",
            &[
                ("n", population.to_string()),
                ("fill", fill.to_string()),
                ("evicted", evicted.to_string()),
                ("visits", visits.to_string()),
                ("ms", format!("{:.3}", elapsed as f64 / 1_000_000.0)),
                ("transient_bytes", (after.peak - heap.current).to_string()),
                ("retained_bytes", (after.current - heap.current).to_string()),
                ("resident_bytes", fixture.cache.resident_bytes().to_string()),
            ],
        );
    }
}

/// One worker's mixed workload over a pre-built working set: hits, predecessor
/// lookups, path invalidations, re-inserts, and (every `BIG_EVERY` operations)
/// an off-budget admit that evicts several entries. Returns the per-operation
/// latencies in nanoseconds, how many of its lookups hit, and how many
/// off-budget admits it made.
fn worker(
    cache: &ParseCache,
    units: &[(ParseKey, Arc<ParsedFile>)],
    big: &(ParseKey, Arc<ParsedFile>),
    operations: usize,
    worker: usize,
) -> (Vec<u64>, usize, usize) {
    let mut samples = Vec::with_capacity(operations);
    let mut hits = 0;
    let mut bigs = 0;
    for step in 0..operations {
        let (key, file) = &units[(worker * 7919 + step * 104_729) % units.len()];
        let started = Instant::now();
        match step % 8 {
            0 => {
                if cache.get(key, SOURCE).is_some() {
                    hits += 1;
                }
            }
            1 => {
                if cache
                    .most_recent_for(&key.path, ParseConfig::arkts())
                    .is_some()
                {
                    hits += 1;
                }
            }
            2 => {
                cache.invalidate_path(&key.path);
            }
            _ => {
                cache.insert(key.clone(), Arc::clone(file));
            }
        }
        // One interaction in 512 is an entry large enough to evict several
        // others, so the interactive work has to share the lock with a sweep.
        if step % 512 == 511 {
            cache.admit(big.0.clone(), Arc::clone(&big.1), CacheTier::Probationary);
            bigs += 1;
        }
        samples.push(started.elapsed().as_nanos() as u64);
    }
    (samples, hits, bigs)
}

/// The population the concurrency phases use: the largest selected layer up to
/// 4k, so the worker report stays affordable while still exercising eviction.
fn worker_population(layers: &[usize]) -> usize {
    layers
        .iter()
        .copied()
        .filter(|population| *population <= 4_000)
        .max()
        .unwrap_or(1_000)
}

/// The 1/2/4/8-worker report over one shared, bounded cache.
fn workers(layers: &[usize], worker_counts: &[usize]) {
    let population = worker_population(layers);
    let root = SourceRootId::from_raw(11);
    let big_source = format!("export const big = \"{}\";\n", "x".repeat(120_000));
    let units: Vec<(ParseKey, Arc<ParsedFile>)> = (0..population)
        .map(|index| unit(&population_path(index), Some(root), None))
        .collect();
    let big = unit_with_text("/scale/big.ets", Some(root), None, &big_source);
    let (probe, probe_file) = unit(&population_path(0), Some(root), None);
    let entry_bytes = accounted_bytes_of(&probe, &probe_file);
    let operations = 20_000;

    for workers in worker_counts {
        let heap = Heap::reset();
        let cache = ParseCache::new(entry_bytes * population / 2);
        for (key, file) in &units[..population / 2] {
            cache.insert(key.clone(), Arc::clone(file));
        }
        let started = Instant::now();
        let cache = &cache;
        let units = &units;
        let big = &big;
        let results: Vec<(Vec<u64>, usize, usize)> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..*workers)
                .map(|id| scope.spawn(move || worker(cache, units, big, operations, id)))
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("no worker panics"))
                .collect()
        });
        let elapsed = started.elapsed();
        let after = Heap::read();
        let mut samples = Vec::with_capacity(operations * workers);
        let mut hits = 0;
        let mut bigs = 0;
        for (mut worker_samples, worker_hits, worker_bigs) in results {
            samples.append(&mut worker_samples);
            hits += worker_hits;
            bigs += worker_bigs;
        }
        let ops = operations * workers;
        let (p50, p95, p99, max) = percentiles(samples);
        phase(
            "workers",
            &[
                ("workers", workers.to_string()),
                ("operations", ops.to_string()),
                ("n", population.to_string()),
                ("evictions", cache.evictions().to_string()),
                ("off_budget_admits", bigs.to_string()),
                ("hits", hits.to_string()),
                (
                    "throughput_ops_per_s",
                    format!("{:.0}", ops as f64 / elapsed.as_secs_f64()),
                ),
                ("p50_us", us(p50)),
                ("p95_us", us(p95)),
                ("p99_us", us(p99)),
                ("max_us", us(max)),
                ("lock_waits", cache.lock_waits().to_string()),
                ("resident", cache.len().to_string()),
                ("retained_bytes", (after.current - heap.current).to_string()),
                ("transient_bytes", (after.peak - heap.current).to_string()),
                ("resident_bytes", cache.resident_bytes().to_string()),
            ],
        );
    }
}

/// The starvation scenario: one thread keeps admitting entries that evict
/// several others while `readers` threads run interactive lookups. The check is
/// a progress fact — every lookup returned and some hit — plus the reported
/// tail latency and lock waits.
fn starvation(layers: &[usize], worker_counts: &[usize]) {
    let population = worker_population(layers);
    let root = SourceRootId::from_raw(11);
    let big_source = format!("export const big = \"{}\";\n", "x".repeat(200_000));
    let units: Vec<(ParseKey, Arc<ParsedFile>)> = (0..population)
        .map(|index| unit(&population_path(index), Some(root), None))
        .collect();
    let bigs: Vec<(ParseKey, Arc<ParsedFile>)> = (0..4)
        .map(|index| {
            unit_with_text(
                &format!("/scale/big{index}.ets"),
                Some(root),
                None,
                &big_source,
            )
        })
        .collect();
    let (probe, probe_file) = unit(&population_path(0), Some(root), None);
    let entry_bytes = accounted_bytes_of(&probe, &probe_file);

    for readers in worker_counts {
        let heap = Heap::reset();
        let cache = ParseCache::new(entry_bytes * population / 2);
        for (key, file) in &units[..population / 2] {
            cache.insert(key.clone(), Arc::clone(file));
        }
        let lookups_per_reader = 4_000;
        let big_admits = 400;
        let started = Instant::now();
        let cache = &cache;
        let units = &units;
        let bigs = &bigs;
        let (samples, hits, admits, evictions, max_sweep) = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(*readers);
            for reader in 0..*readers {
                handles.push(scope.spawn(move || {
                    let mut samples = Vec::with_capacity(lookups_per_reader);
                    let mut hits = 0;
                    for step in 0..lookups_per_reader {
                        let (key, _) = &units[(reader * 104_729 + step * 7919) % units.len()];
                        let started = Instant::now();
                        if cache.get(key, SOURCE).is_some() {
                            hits += 1;
                        }
                        samples.push(started.elapsed().as_nanos() as u64);
                    }
                    (samples, hits)
                }));
            }
            let mut max_sweep = 0;
            for admit in 0..big_admits {
                let (key, file) = &bigs[admit % bigs.len()];
                let before = cache.evictions();
                cache.admit(key.clone(), Arc::clone(file), CacheTier::Probationary);
                max_sweep = max_sweep.max(cache.evictions() - before);
            }
            let evictions = cache.evictions();
            let mut samples = Vec::new();
            let mut hits = 0;
            for handle in handles {
                let (mut reader_samples, reader_hits) = handle.join().expect("no reader panics");
                samples.append(&mut reader_samples);
                hits += reader_hits;
            }
            (samples, hits, big_admits, evictions, max_sweep)
        });
        let elapsed = started.elapsed();
        let after = Heap::read();
        let (p50, p95, p99, max) = percentiles(samples);
        let lookups = lookups_per_reader * readers;
        let progress = hits > 0;
        phase(
            "starvation",
            &[
                ("readers", readers.to_string()),
                ("interactive_lookups", lookups.to_string()),
                ("hits", hits.to_string()),
                ("off_budget_admits", admits.to_string()),
                ("evictions", evictions.to_string()),
                ("max_single_sweep", max_sweep.to_string()),
                ("progress", progress.to_string()),
                (
                    "throughput_ops_per_s",
                    format!("{:.0}", lookups as f64 / elapsed.as_secs_f64()),
                ),
                ("p50_us", us(p50)),
                ("p95_us", us(p95)),
                ("p99_us", us(p99)),
                ("max_us", us(max)),
                ("lock_waits", cache.lock_waits().to_string()),
                ("retained_bytes", (after.current - heap.current).to_string()),
                ("transient_bytes", (after.peak - heap.current).to_string()),
            ],
        );
    }
}

// ----------------------------------------------------------------------- main

fn requested_layers() -> Vec<usize> {
    let Some(raw) = std::env::var_os(LAYERS_ENV).filter(|value| !value.is_empty()) else {
        return DEFAULT_LAYERS.to_vec();
    };
    let raw = raw.to_string_lossy().into_owned();
    let mut selected = Vec::new();
    for label in raw
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let population = match label {
            "1k" => 1_000,
            "4k" => 4_000,
            "16k" => 16_000,
            "64k" => 64_000,
            other => panic!("unknown layer {other:?} in {LAYERS_ENV}={raw:?}"),
        };
        if !selected.contains(&population) {
            selected.push(population);
        }
    }
    if selected.is_empty() {
        DEFAULT_LAYERS.to_vec()
    } else {
        selected
    }
}

fn main() {
    let layers = requested_layers();
    let worker_counts = [1usize, 2, 4, 8];
    note(
        "cores",
        std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(0),
    );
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
    note(
        "layers",
        layers
            .iter()
            .map(|population| population.to_string())
            .collect::<Vec<_>>()
            .join(","),
    );
    visit_counts(&layers);
    eviction(&layers);
    workers(&layers, &worker_counts);
    starvation(&layers, &worker_counts);
}
