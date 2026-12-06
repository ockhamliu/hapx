//! The single-file input-publication micro-benchmark.
//!
//! ```text
//! cargo run -p arkts-lsp --release --example input_publish_bench
//! cargo run -p arkts-lsp --release --example input_publish_bench -- \
//!     --files 10000,50000,100000 --samples 25
//! ```
//!
//! # What it measures
//!
//! The linear metadata cost is about, on one fixed machine in a
//! release build, for an in-memory synthetic corpus of `F` published file
//! inputs:
//!
//! * **snapshot acquire** — one `AnalysisHost::snapshot` while the previous
//!   generation is still pinned: the refcount path every request takes;
//! * **single-file publish** — one path's text change with the old generation
//!   pinned, in two shapes: a normal **overlay edit** (an open document changed
//!   and saved, so the published text is the client's buffer) and a
//!   **closed-input watcher publication** (`AnalysisHost::apply` of one
//!   document-disk change for a closed file). Both go through
//!   `apply_committed`, which is where the table's copy-on-write happens;
//! * **gate prepare** — `AnalysisHost::published_inputs_for` for a fresh
//!   revision, the read-free rank that used to `clone` the whole input table;
//! * **old-generation release** — dropping the pinned snapshot and the gate
//!   view, the free path that bounds peak memory;
//! * **copied metadata** — the deterministic `store_work` counter
//!   ([`arkts_lsp::base_db::ShardCopy`]) for each publication: how many shards
//!   were duplicated and how many entries they held. This is the number the
//!   acceptance criterion is stated over, and the whole-table baseline (`F`
//!   entries) is printed beside it;
//! * **whole-table enumeration** — the constant the shard layout *does* move
//!   the same `F` keys walked through a `ShardedMap` and through
//!   one flat `BTreeMap`, in the shapes the real consumers use (`iter()`,
//!   `keys().cloned().collect::<BTreeSet<_>>()`, `values()`). The answers are
//!   identical, the merge that keeps them sorted is not free, and the
//!   disclosure in `docs/verification.md#input-publish-metadata` is stated over
//!   these numbers;
//! * **URI lookup allocations** — the bytes a walk of every interned URI's
//!   `Vfs::file_id` lookup allocates: zero, because the lookup
//!   borrows the key instead of building a `String` per request path.
//!
//! # Honesty about the instrument
//!
//! Times are **printed, never asserted**: this example is not a test, it runs
//! nothing in CI, and it is the manual half of the acceptance evidence
//! (`docs/verification.md#input-publish-metadata`). The heap instrument is
//! [`arkts_lsp_test_support::metrics::CountingAllocator`], this process's
//! `#[global_allocator]`, so every byte reported was allocated here; RSS is read
//! from the operating system and includes what the counters cannot see. The
//! "longest state-owner block" is the largest of the publication and gate
//! samples, because every step here runs on this one thread — which is what the
//! state owner is.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::base_db::{InputTransaction, SHARD_COUNT, ShardedMap};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::metrics;

/// The process-local allocator: the only way to observe heap bytes at all.
#[global_allocator]
static ALLOCATOR: metrics::CountingAllocator = metrics::CountingAllocator;

/// The root of the synthetic corpus every path lives under.
const ROOT: &str = "/bench/project";
/// The open document whose edits drive the overlay-edit scenario.
const OPEN: &str = "/bench/project/open/anchor.ets";
/// A closed file the watcher scenario republishes.
const CLOSED: &str = "/bench/project/feature_000/file_000000.ets";

/// The path of corpus file `index`: one generator, so the input store under
/// test and the enumeration stage hold the same keys.
fn corpus_path(index: usize) -> String {
    format!("{ROOT}/feature_{:03}/file_{index:06}.ets", index % 64)
}

fn main() {
    let (corpus, samples) = options();
    println!(
        "input_publish_bench env os={} arch={} release={} parallelism={} shards={} \
         corpus={corpus:?} samples={samples}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        !cfg!(debug_assertions),
        std::thread::available_parallelism().map_or(0, |count| count.get()),
        SHARD_COUNT,
    );
    for files in corpus {
        run_one(files, samples);
    }
}

/// `(corpus sizes, samples)` from the command line.
fn options() -> (Vec<usize>, usize) {
    let mut files = vec![10_000usize, 50_000, 100_000];
    let mut samples = 25usize;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--files" => {
                if let Some(value) = arguments.next() {
                    files = value
                        .split(',')
                        .filter_map(|part| part.trim().parse::<usize>().ok())
                        .collect();
                }
            }
            "--samples" => {
                if let Some(value) = arguments.next().and_then(|value| value.parse().ok()) {
                    samples = value;
                }
            }
            other => println!("ignoring unknown argument {other}"),
        }
    }
    (files, samples)
}

/// One corpus size: build it, then measure each scenario `samples` times.
fn run_one(files: usize, samples: usize) {
    metrics::reset_peak();
    let mut host = host();
    let build = Instant::now();
    install(&mut host, files);
    let build_ms = build.elapsed().as_secs_f64() * 1e3;
    host.open(Document::from_lsp(
        path_to_uri(std::path::Path::new(OPEN)),
        "arkts",
        1,
        "export const anchor = 1;\n",
    ));
    let snapshot = host.snapshot();
    let inputs = snapshot.inputs();
    println!(
        "corpus files={files} build_ms={build_ms:.3} inputs={} dirs={} absent={} text_bytes={} \
         owned_bytes={} mapped_bytes={} vfs_uris={} vfs_uri_bytes={} live_bytes={} peak_bytes={} \
         rss_bytes={:?}",
        inputs.stats().files,
        inputs.stats().dirs,
        inputs.stats().absent_files + inputs.stats().absent_dirs,
        inputs.stats().text_bytes,
        inputs.backing_bytes().owned_bytes,
        inputs.backing_bytes().mapped_bytes,
        host.vfs().len(),
        host.vfs().uri_bytes(),
        metrics::live_bytes(),
        metrics::peak_bytes(),
        metrics::rss_bytes(),
    );

    file_id_lookups(&host);

    let mut overlay = Scenario::default();
    let mut watcher = Scenario::default();
    for sample in 0..samples {
        // --- a normal overlay edit: didChange then save (the input publish).
        let pinned = host.snapshot();
        let acquire = Instant::now();
        let gate_base = host.snapshot();
        overlay.acquire.push(millis(acquire.elapsed()));
        host.change(
            &path_to_uri(std::path::Path::new(OPEN)),
            2 + sample as i32,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: format!("export const anchor = {};\n", 2 + sample),
            }],
        )
        .expect("the bench document is open");
        let publish = Instant::now();
        let delta = host.save(&path_to_uri(std::path::Path::new(OPEN)));
        assert!(delta, "the save published the open document");
        overlay.publish.push(millis(publish.elapsed()));
        overlay.copied.push(host.last_publish_work());
        let gate = Instant::now();
        let view = host.published_inputs_for(&gate_base);
        overlay.gate.push(millis(gate.elapsed()));
        overlay.gate_copied.push(host.published_inputs_work());
        let release = Instant::now();
        drop(view);
        drop(gate_base);
        drop(pinned);
        overlay.release.push(millis(release.elapsed()));
        overlay.live.push(metrics::live_bytes());

        // --- a closed-input watcher publication of one file.
        let pinned = host.snapshot();
        let acquire = Instant::now();
        let gate_base = host.snapshot();
        watcher.acquire.push(millis(acquire.elapsed()));
        let mut transaction = InputTransaction::new();
        transaction.set_file(
            CLOSED,
            std::sync::Arc::from(format!("export const watcher = {};\n", sample).as_str()),
            None,
            Some(LanguageKind::ArkTs),
        );
        let publish = Instant::now();
        let delta = host.apply(transaction);
        watcher.publish.push(millis(publish.elapsed()));
        watcher.copied.push(delta.store_work);
        let gate = Instant::now();
        let view = host.published_inputs_for(&gate_base);
        watcher.gate.push(millis(gate.elapsed()));
        watcher.gate_copied.push(host.published_inputs_work());
        let release = Instant::now();
        drop(view);
        drop(gate_base);
        drop(pinned);
        watcher.release.push(millis(release.elapsed()));
        watcher.live.push(metrics::live_bytes());
    }

    for (label, scenario) in [
        ("overlay_edit", &mut overlay),
        ("closed_input_watch", &mut watcher),
    ] {
        scenario.report(files, label);
    }
    println!(
        "whole_table_baseline files={files} note=\"the flat store copied this many metadata \
         entries per publication; the reported copied_entries is the sharded cost\""
    );
    enumerate(files, samples);
}

/// Walk every interned URI's lookup and report the transient bytes that cost
///
/// A request path's `AnalysisHost::{file_id, document, save}` answers from
/// `Vfs::file_id`, so a `String` per lookup would be a per-request allocation
/// on the hot path. The lookup borrows the key (`ShardedMap::get::<str>`), so
/// this walk must allocate **nothing**.
///
/// The reading is the harness's allocation-transient window, not a live-byte
/// delta: everything the walk allocates is inside the window even when the same
/// buffer is freed again, so a materialising `uri.to_string()` raises the peak
/// although a delta read after the walk would still report `0` (
/// The structural pin for the same property is
/// `base_db::vfs::the_lookup_borrows_its_key_instead_of_allocating_one`.
fn file_id_lookups(host: &AnalysisHost) {
    let snapshot = host.snapshot();
    let uris: Vec<String> = snapshot
        .inputs()
        .file_paths()
        .map(|path| path_to_uri(path))
        .collect();
    // The window opens **after** the URIs exist: what is measured is the lookup
    // itself, not the URI spelling the caller already had to build.
    let (found, open_bytes, peak_bytes) = metrics::measure_window_with_baseline(|| {
        let mut found = 0usize;
        for uri in &uris {
            found += usize::from(host.vfs().file_id(uri).is_some());
        }
        found
    });
    println!(
        "file_id_lookup vfs_uris={} found={found} transient_peak_bytes={} open_bytes={open_bytes} \
         note=\"high-water mark of live bytes above the window's opening baseline: the walk \
         allocates nothing because the lookup borrows its key, and a materialising lookup would \
         raise this even though it frees every temporary\"",
        uris.len(),
        peak_bytes.saturating_sub(open_bytes)
    );
}

/// Time the whole-table enumeration shapes on both structures.
///
/// The shard layout is transparent to **answers** and not to **cost**: the
/// globally sorted merge walks every shard's own iterator through a 256-way
/// heap, so a full table walk pays a constant a single flat `BTreeMap` does not.
/// The keys are the same generator [`install`] publishes, so both structures
/// hold the corpus under test. Printed, never asserted — this is the disclosure
/// in `docs/verification.md#input-publish-metadata`, not a CI gate.
fn enumerate(files: usize, samples: usize) {
    let mut flat: BTreeMap<PathBuf, usize> = BTreeMap::new();
    let mut sharded: ShardedMap<PathBuf, usize> = ShardedMap::new();
    for index in 0..files {
        let path = PathBuf::from(corpus_path(index));
        flat.insert(path.clone(), index);
        sharded.insert(path, index);
    }
    assert_eq!(sharded.len(), flat.len(), "both structures hold the corpus");

    let mut shapes: [(&str, Vec<f64>, Vec<f64>); 3] = [
        (
            "iter",
            Vec::with_capacity(samples),
            Vec::with_capacity(samples),
        ),
        (
            "keys_cloned_btreeset",
            Vec::with_capacity(samples),
            Vec::with_capacity(samples),
        ),
        (
            "values",
            Vec::with_capacity(samples),
            Vec::with_capacity(samples),
        ),
    ];
    for _ in 0..samples {
        // The pair walk. Both halves are observed on both structures so the
        // optimiser cannot narrow the walk to one of them, and so the shape is
        // the same pair traversal on each side.
        let started = Instant::now();
        let mut sum = 0usize;
        for (key, value) in sharded.iter() {
            std::hint::black_box(key);
            sum += *value;
        }
        shapes[0].1.push(millis(started.elapsed()));
        let started = Instant::now();
        let mut sum_flat = 0usize;
        for (key, value) in &flat {
            std::hint::black_box(key);
            sum_flat += *value;
        }
        shapes[0].2.push(millis(started.elapsed()));
        assert_eq!(
            sum, sum_flat,
            "the merge answers exactly what the flat map does"
        );

        let started = Instant::now();
        let keys: BTreeSet<PathBuf> = sharded.keys().cloned().collect();
        shapes[1].1.push(millis(started.elapsed()));
        let started = Instant::now();
        let keys_flat: BTreeSet<PathBuf> = flat.keys().cloned().collect();
        shapes[1].2.push(millis(started.elapsed()));
        assert_eq!(keys, keys_flat, "same keys, same order, no duplicates");

        let started = Instant::now();
        let values: usize = sharded.values().sum();
        shapes[2].1.push(millis(started.elapsed()));
        let started = Instant::now();
        let values_flat: usize = flat.values().sum();
        shapes[2].2.push(millis(started.elapsed()));
        assert_eq!(values, values_flat);
    }

    for (shape, sharded_ms, flat_ms) in &shapes {
        let sharded_p50 = percentile(sharded_ms, 50.0);
        let flat_p50 = percentile(flat_ms, 50.0);
        println!(
            "enumeration files={files} shape={shape} sharded_ms={} flat_ms={} ratio_p50={:.2}",
            percentiles(sharded_ms),
            percentiles(flat_ms),
            sharded_p50 / flat_p50.max(f64::MIN_POSITIVE),
        );
    }
}

/// One scenario's samples, and the summary it prints.
#[derive(Default)]
struct Scenario {
    acquire: Vec<f64>,
    publish: Vec<f64>,
    gate: Vec<f64>,
    release: Vec<f64>,
    copied: Vec<arkts_lsp::base_db::ShardCopy>,
    gate_copied: Vec<arkts_lsp::base_db::ShardCopy>,
    live: Vec<u64>,
}

impl Scenario {
    fn report(&mut self, files: usize, label: &str) {
        let entries: Vec<usize> = self.copied.iter().map(|work| work.copied_entries).collect();
        let shards: Vec<usize> = self.copied.iter().map(|work| work.copied_shards).collect();
        let gate_entries: Vec<usize> = self
            .gate_copied
            .iter()
            .map(|work| work.copied_entries)
            .collect();
        let live: Vec<f64> = self.live.iter().map(|bytes| *bytes as f64).collect();
        println!(
            "scenario {label} files={files} acquire_ms={} publish_ms={} gate_ms={} release_ms={}",
            percentiles(&self.acquire),
            percentiles(&self.publish),
            percentiles(&self.gate),
            percentiles(&self.release),
        );
        let longest_state_block = self
            .publish
            .iter()
            .chain(&self.gate)
            .chain(&self.acquire)
            .copied()
            .fold(0.0, f64::max);
        println!(
            "scenario {label} files={files} publish_copied_shards={} publish_copied_entries={} \
             gate_copied_entries={} live_bytes={} longest_state_block_ms={longest_state_block:.3}",
            percentiles_usize(&shards),
            percentiles_usize(&entries),
            percentiles_usize(&gate_entries),
            percentiles(&live),
        );
        println!(
            "scenario {label} files={files} publish_copied_entries_ratio={:.5} \
             (copied_entries / files; the flat store's baseline is 1.0)",
            median(&entries) as f64 / files as f64
        );
        println!(
            "scenario {label} files={files} raw_publish_copied_entries={:?}",
            entries
        );
    }
}

fn millis(elapsed: Duration) -> f64 {
    elapsed.as_secs_f64() * 1e3
}

fn median(values: &[usize]) -> usize {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

fn percentiles(values: &[f64]) -> String {
    format!(
        "p50={:.3} p95={:.3} p99={:.3} max={:.3}",
        percentile(values, 50.0),
        percentile(values, 95.0),
        percentile(values, 99.0),
        values.iter().copied().fold(0.0, f64::max),
    )
}

fn percentiles_usize(values: &[usize]) -> String {
    let as_float: Vec<f64> = values.iter().map(|value| *value as f64).collect();
    format!(
        "p50={} p95={} p99={} max={}",
        percentile(&as_float, 50.0) as usize,
        percentile(&as_float, 95.0) as usize,
        percentile(&as_float, 99.0) as usize,
        values.iter().copied().max().unwrap_or(0),
    )
}

fn percentile(values: &[f64], wanted: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = (wanted / 100.0 * (sorted.len() as f64 - 1.0)).round() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

/// The bench's host: no provider, no project, just the input store under test.
fn host() -> AnalysisHost {
    AnalysisHost::new(
        std::sync::Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from(ROOT),
            workspace_uri: path_to_uri(std::path::Path::new(ROOT)),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "input-publish-bench".to_string(),
        }),
        std::sync::Arc::new(SdkModel::empty()),
    )
}

/// Publish `files` file inputs in one transaction: the corpus under test.
fn install(host: &mut AnalysisHost, files: usize) {
    let mut transaction = InputTransaction::new();
    for index in 0..files {
        transaction.set_file(
            corpus_path(index),
            std::sync::Arc::from(format!("export const value_{index} = {index};\n").as_str()),
            None,
            Some(LanguageKind::ArkTs),
        );
    }
    host.apply(transaction);
}
