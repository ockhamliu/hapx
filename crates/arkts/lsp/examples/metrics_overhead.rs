//! Overhead evidence for the runtime memory-metrics contract.
//!
//! Prints, for one frozen hermetic fixture, what each level costs and what it
//! moves:
//!
//! * the **deterministic** state around every collection — provider reads, the
//!   parse cache's entries/bytes/hits/evictions, the interned URI count and the
//!   input store's counts — so "reading changes no business state" is measured
//!   rather than assumed;
//! * the wall time of `read` at `off`, `basic`, `detailed` and `deep`, repeated
//!   for a median, as an **interactive** figure on one machine;
//! * the document each level produces, summarized as how many fields are
//!   measured, how many are unavailable with a reason, and how many bytes the
//!   one-line JSON sample costs to write.
//!
//! Run it with the repository's release profile for a meaningful number:
//!
//! ```text
//! cargo run --release -p arkts-lsp --example metrics_overhead
//! ```
//!
//! Nothing here is a test assertion. The deterministic counters are pinned by
//! `tests/performance/runtime_metrics.rs`; a wall-clock number belongs in a report, not in a
//! default `cargo test`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arkts_lsp::Level;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::query::{ParseCache, ParseKey, ParsedFile};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::metrics::collect::{RequestGauges, read};
use arkts_lsp::metrics::proc::STD_PROCESS_READER;
use arkts_lsp::metrics::{RuntimeStats, now_millis};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{ParseConfig, parse_with_config};
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::snapshot::empty_project;

/// How many files the fixture's cache holds.
const FILES: usize = 64;
/// How many collections each level is timed over.
const REPEATS: usize = 500;

fn main() {
    let (host, cache, io) = fixture();
    println!(
        "fixture: {FILES} cached parses, {} interned URIs, {} published inputs",
        host.vfs().len(),
        host.inputs().stats().files
    );

    let state_before = Fingerprint::of(&host, &cache, &io);
    println!("before any collection: {state_before:?}");

    let mut rows = Vec::new();
    for level in [Level::Off, Level::Basic, Level::Detailed, Level::Deep] {
        // Correctness first: one collection, and the document it produced.
        let document = read(
            level,
            &host,
            RequestGauges::new(4, 2, 1),
            &STD_PROCESS_READER,
            now_millis(),
        );
        assert!(document.is_consistent(), "{level:?}");
        let (measured, unavailable) = tally(&document);
        let document_bytes = document.to_json().expect("serializes").len();
        // What a periodic sample actually costs on the wire: the
        // default channel logs this summary, not the document.
        let summary_bytes = arkts_lsp::metrics::summary::summary(
            &document,
            arkts_lsp::metrics::sampler::SamplerGauges::default(),
        )
        .len();

        // Then cost: the median of `REPEATS` collections.
        let mut samples = Vec::with_capacity(REPEATS);
        for _ in 0..REPEATS {
            let started = Instant::now();
            let document = read(
                level,
                &host,
                RequestGauges::new(4, 2, 1),
                &STD_PROCESS_READER,
                now_millis(),
            );
            std::hint::black_box(document);
            samples.push(started.elapsed());
        }
        samples.sort_unstable();
        let median = samples[samples.len() / 2];
        let p95 = samples[(samples.len() * 95) / 100];
        rows.push((
            level,
            median,
            p95,
            measured,
            unavailable,
            document_bytes,
            summary_bytes,
        ));
    }

    let state_after = Fingerprint::of(&host, &cache, &io);
    println!("after every level:      {state_after:?}");
    if state_before != state_after {
        eprintln!(
            "FAIL: a collection moved business state\n  before {state_before:?}\n  after  {state_after:?}"
        );
        std::process::exit(1);
    }
    println!("business state unchanged across every level");
    println!();

    println!(
        "{:<9} {:>12} {:>12} {:>10} {:>13} {:>10} {:>14}",
        "level", "median", "p95", "measured", "unavailable", "doc bytes", "summary bytes"
    );
    for (level, median, p95, measured, unavailable, document_bytes, summary_bytes) in rows {
        println!(
            "{:<9} {:>12} {:>12} {:>10} {:>13} {:>10} {:>14}",
            level.name(),
            format_duration(median),
            format_duration(p95),
            measured,
            unavailable,
            document_bytes,
            summary_bytes
        );
    }
    println!();
    println!(
        "`off` reads nothing: its median is a function call through the level table, and it \
         formats and writes nothing."
    );
    println!(
        "`basic` adds one RSS system call; `detailed` adds the cache's O(entries) segment walk, \
         the reparse split and one allocator call; `deep` adds the O(known files) interner walk, \
         the cache's O(entries) strong-count sum and the O(nodes) deduplicated CST walk."
    );
    println!(
        "The lifecycle section is the largest part of the document: one entry per inventoried \
         class, every field a full envelope, which is what the doc-bytes column prices."
    );
    println!(
        "The doc-bytes column is what an explicit request answers and what --verbose writes; \
         a periodic sample logs the summary column instead, on the client's window/logMessage \
         channel ()."
    );
    println!(
        "This example installs no platform reader, so the library default reports macOS RSS and \
         the allocator reading `unavailable`; a hapx session installs PlatformProcessReader and \
         pays one proc_pidinfo (about 0.4us) at basic and one malloc_zone_statistics (about \
         39us) at detailed, measured by \
         `cargo test -p hapx --lib lsp::process_memory -- --nocapture`."
    );
    println!(
        "The numbers above are one machine's interactive figures, not a promise; what the level \
         contract fixes is that `off` performs no read at all (no owner accessor, no RSS call, no \
         traversal) and that basic/detailed/deep add exactly the reads named above. A session at \
         `off` pays none of it, because it has no sampler; an *explicit* `off` request still \
         formats one unavailable reason per field, which is why its median is not the smallest \
         here."
    );
}

/// A hermetic fixture: one host, a warm parse cache, and two open documents.
fn fixture() -> (AnalysisHost, Arc<ParseCache>, Arc<MemLoaderIo>) {
    let io = Arc::new(MemLoaderIo::new());
    let cache = Arc::new(ParseCache::new(usize::MAX));
    let mut host = AnalysisHost::with_loader_io(
        empty_project("metrics-overhead"),
        Arc::new(SdkModel::empty()),
        Arc::clone(&io) as Arc<dyn arkts_lsp::base_db::LoaderIo>,
    )
    .with_parse_cache(Arc::clone(&cache));
    for index in 0..FILES {
        let path = format!("/perf/project/entry/src/main/ets/f{index:03}.ets");
        let text = format!("export const value{index}: number = {index};\n");
        host.open(Document::new(
            path_to_uri(PathBuf::from(&path).as_path()),
            1,
            &text,
        ));
        let config = ParseConfig::arkts();
        let key = ParseKey {
            path: PathBuf::from(&path),
            input_revision: Some(1),
            file_revision: Some(1),
            source_root: None,
            config,
        };
        let unit = Arc::new(ParsedFile::new(
            Arc::new(parse_with_config(&text, config)),
            text.as_str().into(),
            Arc::new(key.clone()),
        ));
        cache.insert(key, unit);
    }
    (host, cache, io)
}

/// Everything a collection must not move.
#[derive(Debug, PartialEq, Eq)]
struct Fingerprint {
    provider_reads: usize,
    loader_ops: usize,
    cache_entries: usize,
    cache_bytes: usize,
    cache_hits: usize,
    cache_evictions: usize,
    interned_uris: usize,
    inputs: arkts_lsp::base_db::InputsStats,
    open_documents: usize,
    open_document_text_bytes: usize,
    revision: u64,
}

impl Fingerprint {
    fn of(host: &AnalysisHost, cache: &ParseCache, io: &MemLoaderIo) -> Fingerprint {
        let host_stats = host.metrics_stats();
        let cache_stats = cache.stats();
        Fingerprint {
            provider_reads: host.snapshot().provider_reads(),
            loader_ops: io.log().len(),
            cache_entries: cache_stats.entries,
            cache_bytes: cache_stats.accounted_bytes,
            cache_hits: cache_stats.hits,
            cache_evictions: cache_stats.evictions,
            interned_uris: host.vfs().len(),
            inputs: host.inputs().stats(),
            open_documents: host_stats.open_documents,
            open_document_text_bytes: host_stats.open_document_text_bytes,
            revision: host.revision(),
        }
    }
}

/// How many fields of `document` are measured versus unavailable.
fn tally(document: &RuntimeStats) -> (usize, usize) {
    let value: serde_json::Value =
        serde_json::from_str(&document.to_json().expect("serializes")).expect("is JSON");
    let mut measured = 0;
    let mut unavailable = 0;
    fn walk(value: &serde_json::Value, measured: &mut usize, unavailable: &mut usize) {
        match value {
            serde_json::Value::Object(fields) => {
                if let Some(availability) = fields.get("availability").and_then(|v| v.as_str()) {
                    match availability {
                        "measured" => *measured += 1,
                        _ => *unavailable += 1,
                    }
                    return;
                }
                for field in fields.values() {
                    walk(field, measured, unavailable);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, measured, unavailable);
                }
            }
            _ => {}
        }
    }
    walk(&value, &mut measured, &mut unavailable);
    (measured, unavailable)
}

fn format_duration(duration: Duration) -> String {
    let nanos = duration.as_nanos();
    if nanos < 1_000 {
        format!("{nanos}ns")
    } else if nanos < 1_000_000 {
        format!("{:.2}us", nanos as f64 / 1_000.0)
    } else {
        format!("{:.2}ms", nanos as f64 / 1_000_000.0)
    }
}
