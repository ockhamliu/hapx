//! Zed jump latency and memory baseline benchmark.
//!
//! This benchmark measures the *server-side compute window* of the jump
//! requests Zed issues (definition, hover, documentHighlight) and attributes
//! memory to it. It addresses by establishing a reproducible
//! in-process baseline for LSP performance.
//!
//! # What it measures
//!
//! For each navigation method (definition, hover, documentHighlight), the
//! benchmark:
//!
//! 1. Loads a realistic project using the [`replay`] corpus (256 files by
//!    default, or the size requested via `--modules` and `--files-per-module`)
//! 2. Simulates jump requests at various locations across the project
//! 3. Measures three phases per request:
//!    - **prepare**: snapshot acquisition and input validation
//!    - **compute**: the semantic query itself
//!    - **serialize**: encoding the result for the wire
//! 4. Reports latency percentiles (p50, p95, p99) over at least 30 samples
//! 5. Reports memory attribution: live heap, peak heap, RSS, and parse cache
//!    accounted bytes
//!
//! # What it does not measure
//!
//! This is a server-side benchmark. It does not measure:
//! - Client trigger wait (Zed sending the request)
//! - Wire write-back time (JSON serialization over stdio)
//! - Real editor interaction latency
//!
//! Those measurements require a real LSP session and are outside the scope of
//! this hermetic benchmark. A later slice will add transport-level
//! measurements around the same compute window.
//!
//! # Output
//!
//! The benchmark prints one line per phase and one summary line per method,
//! in a machine-readable `key=value` format:
//!
//! ```text
//! phase=jump method=definition sample=1 prepare_ms=0.123 compute_ms=0.456 serialize_ms=0.012 total_ms=0.591 heap_before=12345678 heap_peak=12456789 heap_after=12345678 rss=50000000 cache_bytes=234567 cache_entries=100 got_result=true
//! summary method=definition samples=30 p50_ms=0.500 p95_ms=0.800 p99_ms=1.200 min_ms=0.300 max_ms=1.500
//! memory method=definition heap_before=12345678 heap_peak=12456789 heap_after=12345678 rss=50000000 cache_bytes=234567 cache_entries=100 results_returned=25
//! ```
//!
//! # Usage
//!
//! ```text
//! cargo run -p arkts-lsp --release --example zed_jump_bench
//! cargo run -p arkts-lsp --release --example zed_jump_bench -- --modules 2 --files-per-module 32 --samples 50
//! ```
//!
//! [`replay`]: arkts_lsp_test_support::replay

use std::sync::Arc;
use std::time::Instant;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::hover::hover;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::Document;
use arkts_lsp::text::path_to_uri;

use arkts_lsp_test_support::jump_bench::{
    JumpMethod, JumpSample, LatencyCollector, format_ms, measure_one_request,
};
use arkts_lsp_test_support::metrics::CountingAllocator;
use arkts_lsp_test_support::replay::{Corpus, CorpusSpec};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// The benchmark configuration.
struct Options {
    spec: CorpusSpec,
    samples_per_method: usize,
}

fn usage() -> String {
    "usage: zed_jump_bench [--modules N] [--files-per-module N] [--samples N]\n\
     \x20 defaults: --modules 4 --files-per-module 64 --samples 30"
        .to_string()
}

fn parse_options() -> Result<Options, String> {
    let mut spec = CorpusSpec::DEFAULT;
    let mut samples_per_method = 30;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        let mut value = |argument: &str| {
            args.next()
                .ok_or_else(|| format!("missing value for {argument}"))
        };
        match argument.as_str() {
            "--modules" => {
                spec.modules = value("--modules")?
                    .parse()
                    .map_err(|_| "invalid --modules".to_string())?;
            }
            "--files-per-module" => {
                spec.files_per_module = value("--files-per-module")?
                    .parse()
                    .map_err(|_| "invalid --files-per-module".to_string())?;
            }
            "--samples" => {
                samples_per_method = value("--samples")?
                    .parse()
                    .map_err(|_| "invalid --samples".to_string())?;
            }
            "--help" | "-h" => return Err(usage()),
            other => return Err(format!("unknown argument {other}\n{}", usage())),
        }
    }
    if !spec.is_valid() {
        return Err(format!(
            "corpus spec is not generatable: {} modules x {} files\n{}",
            spec.modules,
            spec.files_per_module,
            usage()
        ));
    }
    if samples_per_method < 1 {
        return Err("--samples must be at least 1".to_string());
    }
    Ok(Options {
        spec,
        samples_per_method,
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
    println!(
        "info corpus_files={} corpus_damaged={} corpus_source_bytes={}",
        summary.files, summary.damaged, summary.source_bytes
    );

    let tempdir = tempfile::TempDir::new().expect("create a temporary project directory");
    let root = tempdir.path().to_path_buf();
    corpus.write(&root).expect("write the synthetic project");

    let project = Arc::new(ProjectModel::discover(&root).expect("discover the synthetic project"));
    let mut host = AnalysisHost::new(project.clone(), Arc::new(SdkModel::empty()));

    let seeds = corpus.source_files(&root);
    let load_started = Instant::now();
    host.load_reachable(&seeds);
    host.preload_project();
    println!(
        "phase=load ms={} cached_files={}",
        format_ms(load_started.elapsed()),
        host.snapshot().document_count()
    );

    // Emulate `textDocument/didOpen`: navigation resolves from the open
    // documents (overlays), so the benchmark must first open the files it
    // will jump from, exactly as an editor would.
    let open_started = Instant::now();
    let mut opened_uris = Vec::new();
    for module in 0..corpus.spec().modules {
        for index in 0..corpus.spec().files_per_module {
            if corpus.is_damaged(module, index) {
                continue;
            }
            let path = corpus.source_path(&root, module, index);
            let uri = path_to_uri(&path);
            host.open(Document::new(uri.clone(), 1, corpus.text(module, index)));
            opened_uris.push(uri);
            break;
        }
    }
    println!(
        "phase=open_documents ms={} opened={}",
        format_ms(open_started.elapsed()),
        opened_uris.len()
    );

    let jump_targets = collect_jump_targets(&opened_uris, &host.snapshot());
    println!("info jump_targets={}", jump_targets.len());

    if jump_targets.is_empty() {
        eprintln!("no jump targets found in the corpus; cannot measure");
        std::process::exit(1);
    }

    let mut definition_collector = LatencyCollector::new(JumpMethod::Definition);
    let mut hover_collector = LatencyCollector::new(JumpMethod::Hover);
    let mut highlight_collector = LatencyCollector::new(JumpMethod::DocumentHighlight);

    // The snapshot is acquired inside the prepare phase (that is what
    // prepare is), so the compute and serialize closures read it back from
    // this cell. One request never recomputes the query in serialize.
    let snapshot_cell = std::cell::RefCell::new(None::<AnalysisSnapshot>);

    for sample_index in 0..options.samples_per_method {
        let target_index = sample_index % jump_targets.len();
        let (uri, position) = &jump_targets[target_index];

        let sample = measure_one_request(
            JumpMethod::Definition,
            || {
                let snapshot = host.snapshot();
                let cache = snapshot.parse_cache();
                let readout = (cache.resident_bytes() as u64, cache.len());
                *snapshot_cell.borrow_mut() = Some(snapshot);
                readout
            },
            || {
                let borrowed = snapshot_cell.borrow();
                let snapshot = borrowed.as_ref().expect("prepare stored the snapshot");
                definitions(snapshot, uri, *position)
            },
            |out| !out.is_empty(),
            |out| {
                let _ = serde_json::to_string(out);
            },
        );
        println!(
            "phase=jump method=definition sample={} {} cache_bytes={} cache_entries={} got_result={}",
            sample_index + 1,
            sample_fields(&sample),
            sample.cache_accounted_bytes,
            sample.cache_entries,
            sample.got_result
        );
        definition_collector.push(sample);

        let sample = measure_one_request(
            JumpMethod::Hover,
            || {
                let snapshot = host.snapshot();
                let cache = snapshot.parse_cache();
                let readout = (cache.resident_bytes() as u64, cache.len());
                *snapshot_cell.borrow_mut() = Some(snapshot);
                readout
            },
            || {
                let borrowed = snapshot_cell.borrow();
                let snapshot = borrowed.as_ref().expect("prepare stored the snapshot");
                hover(snapshot, uri, *position)
            },
            |out| out.is_some(),
            |out| {
                let _ = serde_json::to_string(out);
            },
        );
        println!(
            "phase=jump method=hover sample={} {} cache_bytes={} cache_entries={} got_result={}",
            sample_index + 1,
            sample_fields(&sample),
            sample.cache_accounted_bytes,
            sample.cache_entries,
            sample.got_result
        );
        hover_collector.push(sample);

        let sample = measure_one_request(
            JumpMethod::DocumentHighlight,
            || {
                let snapshot = host.snapshot();
                let cache = snapshot.parse_cache();
                let readout = (cache.resident_bytes() as u64, cache.len());
                *snapshot_cell.borrow_mut() = Some(snapshot);
                readout
            },
            || {
                let borrowed = snapshot_cell.borrow();
                let snapshot = borrowed.as_ref().expect("prepare stored the snapshot");
                document_highlight(snapshot, uri, *position)
            },
            |out| !out.is_empty(),
            |out| {
                let _ = serde_json::to_string(out);
            },
        );
        println!(
            "phase=jump method=highlight sample={} {} cache_bytes={} cache_entries={} got_result={}",
            sample_index + 1,
            sample_fields(&sample),
            sample.cache_accounted_bytes,
            sample.cache_entries,
            sample.got_result
        );
        highlight_collector.push(sample);
    }

    print_summary(&definition_collector);
    print_summary(&hover_collector);
    print_summary(&highlight_collector);

    drop(host);
    drop(tempdir);
}

fn report_machine(options: &Options) {
    let cores = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(0);
    println!("info cores={}", cores);
    println!("info os={}", std::env::consts::OS);
    println!("info arch={}", std::env::consts::ARCH);
    println!(
        "info profile={}",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );
    println!("info modules={}", options.spec.modules);
    println!("info files_per_module={}", options.spec.files_per_module);
    println!("info samples_per_method={}", options.samples_per_method);
}

/// Collect jump targets from the open documents: one target per opened file,
/// at the first identifier position.
fn collect_jump_targets(
    opened_uris: &[String],
    snapshot: &AnalysisSnapshot,
) -> Vec<(String, lsp_types::Position)> {
    let mut targets = Vec::new();
    for uri in opened_uris {
        if let Some(position) = find_first_identifier_position(snapshot, uri) {
            targets.push((uri.clone(), position));
        }
    }
    targets
}

/// Find the first "interesting" identifier position in a document.
///
/// Comment lines are skipped and language keywords are ignored, so the target
/// lands on a declared or imported symbol rather than prose. This is still a
/// heuristic: the benchmark needs *a* jump-worthy position per file, not a
/// full symbol enumeration.
fn find_first_identifier_position(
    snapshot: &AnalysisSnapshot,
    uri: &str,
) -> Option<lsp_types::Position> {
    const KEYWORDS: &[&str] = &[
        "import",
        "export",
        "interface",
        "class",
        "readonly",
        "number",
        "string",
        "boolean",
        "constructor",
        "this",
        "const",
        "let",
        "var",
        "new",
        "return",
        "void",
        "extends",
        "implements",
        "from",
        "function",
        "public",
        "private",
        "protected",
        "static",
        "if",
        "else",
        "for",
        "while",
        "true",
        "false",
        "null",
        "undefined",
    ];

    let document = snapshot.document(uri)?;
    let text = document.text();
    let mut line_start = 0usize;
    for line in text.split_inclusive('\n') {
        if !line.trim_start().starts_with("//")
            && let Some(within) = first_non_keyword_identifier(line, KEYWORDS)
        {
            let offset = text_size::TextSize::try_from(line_start + within).ok()?;
            return Some(document.line_index().position(text, offset));
        }
        line_start += line.len();
    }
    None
}

/// Byte offset of the first identifier-shaped word in `line` that is not a
/// keyword.
fn first_non_keyword_identifier(line: &str, keywords: &[&str]) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let ch = bytes[index];
        let is_start = ch.is_ascii_alphabetic() || ch == b'_';
        if !is_start {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
        {
            index += 1;
        }
        if !keywords.contains(&&line[start..index]) {
            return Some(start);
        }
    }
    None
}

fn sample_fields(sample: &JumpSample) -> String {
    format!(
        "prepare_ms={} compute_ms={} serialize_ms={} total_ms={} heap_before={} heap_peak={} heap_after={} rss={}",
        format_ms(sample.phases.prepare),
        format_ms(sample.phases.compute),
        format_ms(sample.phases.serialize),
        format_ms(sample.phases.total),
        sample.heap_before_bytes,
        sample.heap_peak_bytes,
        sample.heap_after_bytes,
        sample
            .rss_bytes
            .map_or_else(|| "null".to_string(), |bytes| bytes.to_string())
    )
}

fn print_summary(collector: &LatencyCollector) {
    if let Some(summary) = collector.latency_summary() {
        println!(
            "summary method={} samples={} p50_ms={} p95_ms={} p99_ms={} min_ms={} max_ms={}",
            summary.method.label(),
            summary.samples,
            format_ms(summary.p50),
            format_ms(summary.p95),
            format_ms(summary.p99),
            format_ms(summary.min),
            format_ms(summary.max)
        );
    }

    for phase in [
        arkts_lsp_test_support::jump_bench::Phase::Prepare,
        arkts_lsp_test_support::jump_bench::Phase::Compute,
        arkts_lsp_test_support::jump_bench::Phase::Serialize,
    ] {
        if let Some(phase_summary) = collector.phase_latency_summary(phase) {
            println!(
                "phase_summary method={} phase={} samples={} p50_ms={} p95_ms={} p99_ms={} min_ms={} max_ms={}",
                phase_summary.method.label(),
                phase_summary.phase.label(),
                phase_summary.samples,
                format_ms(phase_summary.p50),
                format_ms(phase_summary.p95),
                format_ms(phase_summary.p99),
                format_ms(phase_summary.min),
                format_ms(phase_summary.max)
            );
        }
    }

    if let Some(memory) = collector.memory_summary() {
        println!(
            "memory method={} samples={} heap_before={} heap_peak={} heap_after={} rss={} cache_bytes={} cache_entries={} results_returned={}",
            memory.method.label(),
            memory.samples,
            memory.heap_before_bytes,
            memory.heap_peak_bytes,
            memory.heap_after_bytes,
            memory
                .rss_bytes
                .map_or_else(|| "null".to_string(), |bytes| bytes.to_string()),
            memory.cache_accounted_bytes,
            memory.cache_entries,
            memory.results_returned
        );
    }
}
