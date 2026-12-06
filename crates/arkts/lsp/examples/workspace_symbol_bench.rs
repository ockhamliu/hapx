//! Reproducible cold-query, incremental-update and RSS measurement for
//! `workspace/symbol`.
//!
//! ```text
//! cargo run -p arkts-lsp --release --example workspace_symbol_bench
//! cargo run -p arkts-lsp --release --example workspace_symbol_bench -- \
//!     --modules 8 --files-per-module 512 --rounds 5 --queries 100
//! ```
//!
//! # What it measures
//!
//! The corpus is the same deterministic synthetic project
//! `replay_bench`/`steady_rss_bench` use (`arkts_lsp_test_support::replay`), so
//! the sample is defined in one place and is byte-identical across runs. Four
//! phases:
//!
//! * `cold_query` — first `workspace/symbol` after preload, including the
//!   declaration-index build and the compact catalog projection;
//! * `warm_query` — repeated queries over the same snapshot, which must reuse
//!   the one catalog generation and add no new build;
//! * `incremental_round` / `incremental_summary` — open, whole-document edit,
//!   query and close one file over `--rounds` iterations, recording wall time,
//!   the files the index rebuilt vs reused and the retained row-group count.
//!   The summary carries nearest-rank `p50_us`/`p95_us`/`p99_us`/`max_us` for
//!   the round, the index build and the catalog projection, and the same
//!   quantiles for the warm queries; the per-round lines are the samples those
//!   quantiles come from;
//! * `full_rebuild` — a fresh host over the final text, proving the incremental
//!   answer equals a cold build over the same content;
//! * `prewarm` / `prewarmed_queries` — the background preparation of a second
//!   host over the same corpus: the one preparation's build
//!   time, file/entry counts and retained-memory delta, then the empty, narrow
//!   and broad `workspace/symbol` requests answered from that installed
//!   generation (each a memory read, with the bound's own count reported);
//! * `rss` — this process's resident set after the cold and incremental phases
//!   (`ps -o rss=`, the same reading `steady_rss_bench` documents).
//!
//! Wall-clock numbers are printed, never asserted: they depend on the machine,
//! toolchain, allocator and page cache. The deterministic half (files rebuilt,
//! row groups retained, provider reads, answer equality) is asserted by
//! `tests/features/workspace_symbol.rs`; this example is the measurement
//! instrument, not a CI gate.
//!
//! Release is not enforced by the program, but the RSS/cold numbers are only
//! meaningful from a release build; the `info` line states the profile, OS,
//! architecture and available parallelism so a report cannot silently mix a
//! debug run into a release claim. `cold_query` is one sample per process (the
//! first query after preload); run the process several times and report the
//! distribution across runs when a cold-query quantile is required.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use arkts_lsp::analysis::SymbolScopeSet;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::features::workspace_symbol::{
    workspace_symbol_answer_prepared_with, workspace_symbols,
};
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::metrics::{CountingAllocator, live_bytes};
use arkts_lsp_test_support::replay::{Corpus, CorpusSpec};
use lsp_types::{OneOf, TextDocumentContentChangeEvent, WorkspaceSymbol};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// One measurement line: a phase name, elapsed milliseconds and `key=value`
/// fields in a fixed order.
struct Phase {
    name: &'static str,
    started: Instant,
    fields: Vec<(String, String)>,
}

impl Phase {
    fn begin(name: &'static str) -> Phase {
        Phase {
            name,
            started: Instant::now(),
            fields: Vec::new(),
        }
    }

    fn field(&mut self, key: &str, value: impl std::fmt::Display) -> &mut Phase {
        self.fields.push((key.to_string(), value.to_string()));
        self
    }

    fn finish(self) {
        let mut line = format!(
            "phase={} ms={}",
            self.name,
            self.started.elapsed().as_millis()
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

fn note(key: &str, value: impl std::fmt::Display) {
    println!("info {key}={value}");
}

struct Options {
    spec: CorpusSpec,
    rounds: usize,
    queries: usize,
    /// Measure a real project instead of the synthetic corpus:
    /// the authoritative preparation cost and prepared queries on real data.
    project: Option<PathBuf>,
    sdk_root: Option<PathBuf>,
}

fn parse_options() -> Result<Options, String> {
    let mut options = Options {
        spec: CorpusSpec {
            modules: 8,
            files_per_module: 512,
            damaged: CorpusSpec::DEFAULT.damaged,
        },
        rounds: 5,
        queries: 100,
        project: None,
        sdk_root: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .ok_or_else(|| format!("missing value for {name}"))
        };
        match argument.as_str() {
            "--modules" => {
                options.spec.modules = value("--modules")?
                    .parse()
                    .map_err(|_| "invalid --modules".to_string())?;
            }
            "--files-per-module" => {
                options.spec.files_per_module = value("--files-per-module")?
                    .parse()
                    .map_err(|_| "invalid --files-per-module".to_string())?;
            }
            "--rounds" => {
                options.rounds = value("--rounds")?
                    .parse()
                    .map_err(|_| "invalid --rounds".to_string())?;
            }
            "--queries" => {
                options.queries = value("--queries")?
                    .parse()
                    .map_err(|_| "invalid --queries".to_string())?;
            }
            "--project" => options.project = Some(value("--project")?.into()),
            "--sdk-root" => options.sdk_root = Some(value("--sdk-root")?.into()),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if options.project.is_none() {
        if !options.spec.is_valid() {
            return Err("the corpus spec needs two editable files".to_string());
        }
        if options.rounds == 0 || options.queries == 0 {
            return Err("--rounds and --queries must be positive".to_string());
        }
    }
    Ok(options)
}

/// This process's resident set size through `ps`, the reading
/// `steady_rss_bench` documents: RSS includes mapped pages and allocator
/// overhead the heap counters cannot see.
fn rss_bytes() -> Option<u64> {
    let pid = std::process::id().to_string();
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()?;
    let kilobytes: u64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .ok()?;
    Some(kilobytes * 1024)
}

/// The observable half of a workspace-symbol answer, without the `data`
/// envelope's revision (two hosts legitimately disagree on revision).
fn answer_key(symbols: &[WorkspaceSymbol]) -> Vec<(String, String, Option<String>, String)> {
    symbols
        .iter()
        .map(|symbol| {
            let location = match &symbol.location {
                OneOf::Left(location) => format!("{:?}", location),
                OneOf::Right(location) => format!("{:?}", location),
            };
            (
                symbol.name.clone(),
                format!("{:?}", symbol.kind),
                symbol.container_name.clone(),
                location,
            )
        })
        .collect()
}

fn median(mut values: Vec<u128>) -> u128 {
    values.sort_unstable();
    values[values.len() / 2]
}

/// Nearest-rank p50/p95/p99 and max, in the unit the samples carry.
fn percentiles(mut values: Vec<u128>) -> (u128, u128, u128, u128) {
    if values.is_empty() {
        return (0, 0, 0, 0);
    }
    values.sort_unstable();
    let at = |percent: usize| {
        let index = (values.len() * percent / 100).min(values.len() - 1);
        values[index]
    };
    (at(50), at(95), at(99), values[values.len() - 1])
}

fn main() {
    let options = match parse_options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    note(
        "build_profile",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
    );
    note(
        "host",
        format!(
            "os={} arch={} cpus={}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            std::thread::available_parallelism()
                .map(|value| value.get().to_string())
                .unwrap_or_else(|_| "unknown".to_string())
        ),
    );

    if let Some(project) = &options.project {
        run_project_mode(project, options.sdk_root.as_deref());
        return;
    }

    let corpus = Corpus::generate(options.spec);
    let summary = corpus.summary();
    note("corpus_files", summary.files);
    note("corpus_damaged", summary.damaged);
    note("corpus_source_bytes", summary.source_bytes);
    note("rounds", options.rounds);
    note("queries", options.queries);

    let tempdir = tempfile::TempDir::new().expect("create a temporary project directory");
    let root: PathBuf = tempdir.path().to_path_buf();
    corpus.write(&root).expect("write the synthetic project");
    let project = Arc::new(ProjectModel::discover(&root).expect("discover the synthetic project"));
    note("project_modules", project.modules.len());
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty() && !load.report.truncated,
        "the synthetic project must preload completely: {:?}",
        load.report
    );
    note("preload_files", load.report.files);

    // Cold: first query over a fresh snapshot builds the index, the catalog
    // and the answer.
    let snapshot = host.snapshot();
    let reads_before = snapshot.provider_reads();
    let mut phase = Phase::begin("cold_query");
    let catalog_started = Instant::now();
    let catalog = snapshot.symbol_catalog();
    let catalog_us = catalog_started.elapsed().as_micros();
    let query_started = Instant::now();
    let cold_answer = workspace_symbols(&snapshot, "", false).expect("complete catalog");
    let query_us = query_started.elapsed().as_micros();
    let cold_reads = snapshot.provider_reads();
    phase
        .field("catalog_us", catalog_us)
        .field("query_us", query_us)
        .field("files", catalog.files.len())
        .field("entries", catalog.entries.len())
        .field("answer", cold_answer.len())
        .field("complete", catalog.complete())
        .field("catalog_builds", snapshot.symbol_catalog_builds())
        .field("provider_reads_before", reads_before)
        .field("provider_reads_after", cold_reads)
        .field("heap_live_bytes", live_bytes())
        .field("rss_bytes", rss_bytes().unwrap_or(0));
    phase.finish();

    // Warm: the one catalog generation answers every repeated query.
    let queries: Vec<String> = (0..options.queries)
        .map(|index| {
            format!(
                "Widget_{}_{:03}",
                index % options.spec.modules,
                index % options.spec.files_per_module
            )
        })
        .collect();
    let warm_builds_before = snapshot.symbol_catalog_builds();
    let mut phase = Phase::begin("warm_query");
    let warm_started = Instant::now();
    let mut warm_us = Vec::with_capacity(queries.len());
    for query in &queries {
        let started = Instant::now();
        let _ = workspace_symbols(&snapshot, query, false).expect("complete catalog");
        warm_us.push(started.elapsed().as_micros());
    }
    let warm_elapsed = warm_started.elapsed();
    let (warm_p50, warm_p95, warm_p99, warm_max) = percentiles(warm_us);
    phase
        .field("queries", queries.len())
        .field(
            "per_query_us",
            warm_elapsed.as_micros() / queries.len().max(1) as u128,
        )
        .field("p50_us", warm_p50)
        .field("p95_us", warm_p95)
        .field("p99_us", warm_p99)
        .field("max_us", warm_max)
        .field(
            "catalog_builds",
            snapshot.symbol_catalog_builds() - warm_builds_before,
        )
        .field("heap_live_bytes", live_bytes())
        .field("rss_bytes", rss_bytes().unwrap_or(0));
    phase.finish();
    drop(snapshot);

    let target = corpus.single_char_target();
    let target_path = corpus.source_path(&root, target.0, target.1);
    let target_uri = path_to_uri(&target_path);
    let base_text = corpus.text(target.0, target.1).to_string();
    let query = format!("Widget_{}_{:03}", target.0, target.1);

    let cold_rss = rss_bytes().unwrap_or(0);
    let cold_heap = live_bytes();
    // The catalog build is two halves: the shared declaration index and the
    // compact projection over it. Timing the index first separates them; the
    // catalog call below then only projects the generation the index left.
    let scopes = SymbolScopeSet {
        project: true,
        dependency: true,
        sdk: false,
    };
    let mut index_us_samples: Vec<u128> = Vec::new();
    let mut incremental_ms: Vec<u128> = Vec::new();
    let mut incremental_us: Vec<u128> = Vec::new();
    let mut catalog_us_samples: Vec<u128> = Vec::new();
    let mut rebuilt: Vec<usize> = Vec::new();
    let mut reused: Vec<usize> = Vec::new();
    let mut last_answer = Vec::new();
    let mut last_text = base_text.clone();
    for round in 0..options.rounds {
        host.open(Document::from_path(
            target_uri.clone(),
            &target_path,
            1,
            base_text.clone(),
        ));
        let text = format!("{base_text}\n// workspace symbol bench round {round}\n");
        let change = TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.clone(),
        };
        host.change(&target_uri, 2 + round as i32, &[change])
            .expect("the document is open");
        let snapshot = host.snapshot();
        let builds_before = snapshot.symbol_catalog_builds();
        let started = Instant::now();
        let index_started = Instant::now();
        let _index = snapshot.symbol_index(scopes);
        let index_us = index_started.elapsed().as_micros();
        let catalog_started = Instant::now();
        let catalog = snapshot.symbol_catalog();
        let catalog_us = catalog_started.elapsed().as_micros();
        let answer = workspace_symbols(&snapshot, &query, false).expect("complete catalog");
        let elapsed = started.elapsed();
        last_answer = answer;
        last_text = text;
        let builds = snapshot.symbol_catalog_builds() - builds_before;
        assert_eq!(builds, 1, "one catalog build per edited revision");
        println!(
            "round={} incremental_us={} index_us={} catalog_us={} files_built={} \
             files_reused={} cache_files={} entries={} complete={} catalog_builds={} \
             heap_live_bytes={} rss_bytes={}",
            round + 1,
            elapsed.as_micros(),
            index_us,
            catalog_us,
            catalog.files_built,
            catalog.files_reused,
            catalog.cache_files,
            catalog.entries.len(),
            catalog.complete(),
            builds,
            live_bytes(),
            rss_bytes().unwrap_or(0)
        );
        incremental_ms.push(elapsed.as_millis());
        incremental_us.push(elapsed.as_micros());
        index_us_samples.push(index_us);
        catalog_us_samples.push(catalog_us);
        rebuilt.push(catalog.files_built);
        reused.push(catalog.files_reused);
        host.close(&target_uri);
    }
    let (incremental_p50, incremental_p95, incremental_p99, incremental_max) =
        percentiles(incremental_us.clone());
    let (index_p50, index_p95, index_p99, index_max) = percentiles(index_us_samples.clone());
    let (catalog_p50, catalog_p95, catalog_p99, catalog_max) =
        percentiles(catalog_us_samples.clone());
    let mut phase = Phase::begin("incremental_summary");
    phase
        .field("rounds", incremental_ms.len())
        .field("p50_us", incremental_p50)
        .field("p95_us", incremental_p95)
        .field("p99_us", incremental_p99)
        .field("max_us", incremental_max)
        .field("index_p50_us", index_p50)
        .field("index_p95_us", index_p95)
        .field("index_p99_us", index_p99)
        .field("index_max_us", index_max)
        .field("catalog_p50_us", catalog_p50)
        .field("catalog_p95_us", catalog_p95)
        .field("catalog_p99_us", catalog_p99)
        .field("catalog_max_us", catalog_max)
        .field("median_ms", median(incremental_ms.clone()))
        .field(
            "files_built_max",
            rebuilt.iter().copied().max().unwrap_or(0),
        )
        .field(
            "files_reused_min",
            reused.iter().copied().min().unwrap_or(0),
        )
        .field(
            "last_cache_files",
            reused.last().copied().unwrap_or(0) + rebuilt.last().copied().unwrap_or(0),
        )
        .field("heap_live_bytes", live_bytes())
        .field("rss_bytes", rss_bytes().unwrap_or(0));
    phase.finish();

    // RSS steady state of the single host that served the incremental rounds.
    // The full control below is a second host, so it is reported separately
    // rather than folded into this growth figure.
    let after_incremental = rss_bytes().unwrap_or(0);
    let mut phase = Phase::begin("rss");
    let growth_permille = if cold_rss == 0 {
        0
    } else {
        ((after_incremental as i64 - cold_rss as i64) * 1000) / cold_rss as i64
    };
    let after_heap = live_bytes();
    let heap_growth_permille = if cold_heap == 0 {
        0
    } else {
        ((after_heap as i64 - cold_heap as i64) * 1000) / cold_heap as i64
    };
    phase
        .field("cold_rss_bytes", cold_rss)
        .field("after_incremental_rss_bytes", after_incremental)
        .field("growth_permille", growth_permille)
        .field("cold_heap_live_bytes", cold_heap)
        .field("after_incremental_heap_live_bytes", after_heap)
        .field("heap_growth_permille", heap_growth_permille)
        .field(
            "note",
            "process RSS from ps; heap_live_bytes is the retained-memory reading, RSS also \
             carries allocator pages the process has freed but not returned; peak RSS belongs \
             to the caller's /usr/bin/time -l",
        );
    phase.finish();
    drop(host);

    // Full control: the same final text read by a brand-new host. The answers
    // must agree; only the measurement differs.
    std::fs::write(&target_path, &last_text).expect("write the final edited text");
    let full_project =
        Arc::new(ProjectModel::discover(&root).expect("rediscover the synthetic project"));
    let mut full_host = AnalysisHost::new(full_project, Arc::new(SdkModel::empty()));
    let full_load = full_host.preload_project();
    assert!(
        full_load.report.failures.is_empty() && !full_load.report.truncated,
        "the full control must preload completely: {:?}",
        full_load.report
    );
    let full_snapshot = full_host.snapshot();
    let mut phase = Phase::begin("full_rebuild");
    let full_catalog = full_snapshot.symbol_catalog();
    let full_answer = workspace_symbols(&full_snapshot, &query, false).expect("complete catalog");
    let equal = answer_key(&last_answer) == answer_key(&full_answer);
    phase
        .field("files", full_catalog.files.len())
        .field("entries", full_catalog.entries.len())
        .field("answer", full_answer.len())
        .field("equal_to_incremental", equal)
        .field("provider_reads", full_snapshot.provider_reads())
        .field("process_rss_bytes", rss_bytes().unwrap_or(0));
    phase.finish();
    assert!(equal, "the incremental and full answers must agree");

    // Background preparation: a second host over the same
    // corpus measures the preparation itself and the steady state it makes
    // possible. The first host above measured the legacy on-demand path; this
    // one starts from "nothing prepared", exactly like a session whose first
    // workspace-symbol request arrives after the publication started it.
    let prewarm_project =
        Arc::new(ProjectModel::discover(&root).expect("rediscover the synthetic project"));
    let mut prewarm_host = AnalysisHost::new(prewarm_project, Arc::new(SdkModel::empty()));
    let prewarm_load = prewarm_host.preload_project();
    assert!(
        prewarm_load.report.failures.is_empty() && !prewarm_load.report.truncated,
        "the prewarm corpus must preload completely: {:?}",
        prewarm_load.report
    );
    let prewarm_snapshot = prewarm_host.snapshot();
    let settled = Arc::new(AtomicU64::new(0));
    let heap_before = live_bytes();
    let rss_before = rss_bytes().unwrap_or(0);
    let mut phase = Phase::begin("prewarm");
    let ticket = prewarm_snapshot
        .begin_symbol_catalog_prewarm(Arc::clone(&settled))
        .expect("nothing prepared the corpus generation yet");
    let report = ticket.build(prewarm_snapshot.clone());
    let prepared = prewarm_snapshot
        .symbol_catalog_if_ready()
        .expect("the preparation installed its generation");
    let counters = prewarm_snapshot.symbol_catalog_counters();
    let heap_after = live_bytes();
    let rss_after = rss_bytes().unwrap_or(0);
    phase
        .field("catalog_builds", counters.builds)
        .field("cache_hits", counters.cache_hits)
        .field("files_scanned", counters.files_scanned)
        .field("resident_bytes", counters.resident_bytes)
        .field("files", report.files)
        .field("entries", report.entries)
        .field("installed", report.installed)
        .field("settled_revision", settled.load(Ordering::Acquire))
        .field("catalog_revision", prepared.revision)
        .field("complete", prepared.complete())
        .field("build_us", report.micros)
        .field(
            "retained_heap_delta_bytes",
            heap_after.saturating_sub(heap_before),
        )
        .field("rss_delta_bytes", rss_after.saturating_sub(rss_before))
        .field("heap_live_bytes", heap_after)
        .field("rss_bytes", rss_after);
    phase.finish();
    assert!(
        report.installed,
        "the preparation must install a complete generation"
    );

    // The prepared steady state: empty (whole catalog prefix), narrow (one
    // declaration) and broad (a prefix shared by every declaration) queries, each
    // answered from memory with the bound's own counts.
    let prepared_queries = [
        ("empty", ""),
        ("narrow", "Widget_3_007"),
        ("broad", "Widget"),
    ];
    let mut phase = Phase::begin("prewarmed_queries");
    for (label, query) in prepared_queries {
        let started = Instant::now();
        let prepared =
            workspace_symbol_answer_prepared_with(&prewarm_snapshot, query, false, Duration::ZERO)
                .expect("the prepared generation answers");
        let answer = prepared.answer;
        let micros = started.elapsed().as_micros();
        let query = if query.is_empty() { "-" } else { query };
        phase
            .field(&format!("{label}_query"), query)
            .field(&format!("{label}_catalog_builds"), prepared.counters.builds)
            .field(&format!("{label}_cache_hits"), prepared.counters.cache_hits)
            .field(
                &format!("{label}_files_scanned"),
                prepared.counters.files_scanned,
            )
            .field(
                &format!("{label}_resident_bytes"),
                prepared.counters.resident_bytes,
            )
            .field(&format!("{label}_results"), answer.symbols.len())
            .field(&format!("{label}_matched"), answer.matched)
            .field(&format!("{label}_truncated"), answer.truncated())
            .field(&format!("{label}_us"), micros);
    }
    let counters = prewarm_snapshot.symbol_catalog_counters();
    phase
        .field("catalog_builds", counters.builds)
        .field("cache_hits", counters.cache_hits)
        .field("files_scanned", counters.files_scanned)
        .field("resident_bytes", counters.resident_bytes)
        .field("heap_live_bytes", live_bytes())
        .field("rss_bytes", rss_bytes().unwrap_or(0));
    phase.finish();
    assert_eq!(
        prewarm_snapshot.symbol_catalog_builds(),
        1,
        "the prepared queries must not build a second catalog"
    );
    assert_eq!(
        counters.cache_hits,
        prepared_queries.len(),
        "every prepared query reused the same installed generation"
    );
    drop(prewarm_host);

    drop(full_host);
    drop(tempdir);
}

/// Real-project mode: the same preparation and prepared-query
/// measurements over an actual HarmonyOS project, through the production
/// analysis entry points and with no streaming source.
///
/// The disk is never written: the "after an edit" phase opens an overlay whose
/// text the in-memory snapshot sees, exactly like `textDocument/didOpen` text.
fn run_project_mode(project_root: &Path, sdk_root: Option<&Path>) {
    note("project_mode", "real");
    note("project_root", project_root.display());
    note(
        "sdk_root",
        sdk_root
            .map(|root| root.display().to_string())
            .unwrap_or_else(|| "none".to_string()),
    );
    let project = Arc::new(ProjectModel::discover(project_root).expect("discover the project"));
    note("project_modules", project.modules.len());
    let sdk = match sdk_root {
        Some(root) => SdkModel::new(root.to_path_buf()),
        None => SdkModel::empty(),
    };
    note("sdk_available", sdk.is_available());
    let mut host = AnalysisHost::new(project, Arc::new(sdk));
    let load = host.preload_project();
    note("preload_files", load.report.files);
    assert!(
        load.report.failures.is_empty() && !load.report.truncated,
        "the real project must preload completely: {:?}",
        load.report
    );

    let snapshot = host.snapshot();
    let heap_before = live_bytes();
    let rss_before = rss_bytes().unwrap_or(0);
    let mut phase = Phase::begin("prewarm");
    let settled = Arc::new(AtomicU64::new(0));
    let ticket = snapshot
        .begin_symbol_catalog_prewarm(Arc::clone(&settled))
        .expect("nothing prepared the project generation yet");
    let report = ticket.build(snapshot.clone());
    let prepared = snapshot
        .symbol_catalog_if_ready()
        .expect("the preparation installed its generation");
    let counters = snapshot.symbol_catalog_counters();
    let heap_after = live_bytes();
    let rss_after = rss_bytes().unwrap_or(0);
    phase
        .field("catalog_builds", counters.builds)
        .field("cache_hits", counters.cache_hits)
        .field("files_scanned", counters.files_scanned)
        .field("resident_bytes", counters.resident_bytes)
        .field("files", report.files)
        .field("entries", report.entries)
        .field("installed", report.installed)
        .field("complete", prepared.complete())
        .field("settled_revision", settled.load(Ordering::Acquire))
        .field("build_us", report.micros)
        .field(
            "retained_heap_delta_bytes",
            heap_after.saturating_sub(heap_before),
        )
        .field("rss_delta_bytes", rss_after.saturating_sub(rss_before))
        .field("heap_live_bytes", heap_after)
        .field("rss_bytes", rss_after);
    phase.finish();
    assert!(
        report.installed,
        "the preparation must install a complete generation"
    );

    let mut phase = Phase::begin("prewarmed_queries");
    for (label, query) in [
        ("empty", ""),
        ("narrow", "DemoPage"),
        ("broad", "Zon"),
        ("broadest", "e"),
    ] {
        let started = Instant::now();
        let prepared =
            workspace_symbol_answer_prepared_with(&snapshot, query, false, Duration::ZERO)
                .expect("the prepared generation answers");
        let answer = prepared.answer;
        let micros = started.elapsed().as_micros();
        let sample = answer
            .symbols
            .iter()
            .take(3)
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>()
            .join(",");
        phase
            .field(&format!("{label}_catalog_builds"), prepared.counters.builds)
            .field(&format!("{label}_cache_hits"), prepared.counters.cache_hits)
            .field(
                &format!("{label}_files_scanned"),
                prepared.counters.files_scanned,
            )
            .field(
                &format!("{label}_resident_bytes"),
                prepared.counters.resident_bytes,
            )
            .field(&format!("{label}_results"), answer.symbols.len())
            .field(&format!("{label}_matched"), answer.matched)
            .field(&format!("{label}_truncated"), answer.truncated())
            .field(&format!("{label}_sample"), sample)
            .field(&format!("{label}_us"), micros);
    }
    let counters = snapshot.symbol_catalog_counters();
    phase
        .field("catalog_builds", counters.builds)
        .field("cache_hits", counters.cache_hits)
        .field("files_scanned", counters.files_scanned)
        .field("resident_bytes", counters.resident_bytes)
        .field("heap_live_bytes", live_bytes())
        .field("rss_bytes", rss_bytes().unwrap_or(0));
    phase.finish();
    assert_eq!(
        snapshot.symbol_catalog_builds(),
        1,
        "the prepared queries must not build a second catalog"
    );
    assert_eq!(counters.cache_hits, 4);

    // The first request after an edit: the revision moved, so the request
    // projects the delta from the prepared generation instead of serving it
    // stale. The edit is an in-memory overlay; the file on disk is unchanged.
    let path = project_root.join("entry/src/main/ets/view/DemoComponent.ets");
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            host.open(Document::from_path(
                path_to_uri(&path),
                &path,
                1,
                format!("{text}\nexport class BenchAppended {{}}\n"),
            ));
            let edited = host.snapshot();
            let mut phase = Phase::begin("incremental_after_edit");
            let started = Instant::now();
            let index_started = Instant::now();
            let index = edited.symbol_index(arkts_lsp::analysis::SymbolScopeSet {
                project: true,
                dependency: true,
                sdk: edited.sdk.is_available(),
            });
            let index_us = index_started.elapsed().as_micros();
            let access = edited.symbol_catalog_for_request(Duration::ZERO);
            let (catalog, source, counters) = match &access {
                arkts_lsp::analysis::CatalogAccess::Prepared {
                    catalog,
                    source,
                    counters,
                    ..
                } => (Arc::clone(catalog), *source, *counters),
                other => panic!("expected a projected generation: {other:?}"),
            };
            let elapsed = started.elapsed().as_micros();
            let appended = workspace_symbol_answer_prepared_with(
                &edited,
                "BenchAppended",
                false,
                Duration::ZERO,
            )
            .expect("the projected generation answers")
            .answer;
            phase
                .field("us", elapsed)
                .field("index_us", index_us)
                .field("index_files_built", index.files_built)
                .field("index_files_reused", index.files_reused)
                .field("source", format!("{source:?}"))
                .field("revision", edited.revision)
                .field("catalog_revision", catalog.revision)
                .field("files_built", catalog.files_built)
                .field("files_reused", catalog.files_reused)
                .field("entries", catalog.entries.len())
                .field("appended_results", appended.symbols.len())
                .field("catalog_builds", counters.builds)
                .field("cache_hits", counters.cache_hits)
                .field("files_scanned", counters.files_scanned)
                .field("resident_bytes", counters.resident_bytes)
                .field("heap_live_bytes", live_bytes())
                .field("rss_bytes", rss_bytes().unwrap_or(0));
            phase.finish();
            assert_eq!(catalog.revision, edited.revision);
            assert!(
                appended
                    .symbols
                    .iter()
                    .any(|symbol| symbol.name == "BenchAppended"),
                "the edit is visible in the projected generation"
            );
        }
        Err(error) => note("edit_fixture_missing", error),
    }
}
