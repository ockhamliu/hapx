//! The completion-closure scale report: one machine-readable report per layer,
//! plus a baseline comparison for regression detection.
//!
//! ```text
//! cargo run -p arkts-lsp --release --example completion_scale_bench
//! cargo run -p arkts-lsp --release --example completion_scale_bench -- \
//!     --layers 1k,4k,10k --out target/scale-baseline
//! cargo run -p arkts-lsp --release --example completion_scale_bench -- \
//!     --layers 1k,4k,10k --compare target/scale-baseline --fail-on-regression
//! cargo run -p arkts-lsp --release --example completion_scale_bench -- \
//!     --layers 50k --out target/scale-50k
//! ```
//!
//! # What it is
//!
//! The reporting half of. It builds the shared
//! [`completion_scale`](arkts_lsp_test_support::completion_scale) corpus at the
//! requested layers, drives the completion oracle, and writes the fixed
//! [`ScaleReport`](arkts_lsp_test_support::completion_scale::ScaleReport) JSON
//! — schema `arkts-lsp/completion-scale-report`, version `2`. The 1k/4k/10k
//! layers are hermetic; the 50k layer is opt-in because it is the only one
//! whose generation and preload cost is significant.
//!
//! # This binary owns its measurement instrument
//!
//! Steady heap, per-request transient peaks and RSS are three different
//! quantities and the report keeps them apart. Heap and peaks come from
//! [`metrics::CountingAllocator`](arkts_lsp_test_support::metrics::CountingAllocator),
//! which this binary registers as its `#[global_allocator]` — single-threaded,
//! so every window belongs to this run and nothing else. The report opens **one
//! window per completion probe** and names the request whose transient delta was
//! largest; the repeated correctness sweep is never measured. RSS is read from
//! the operating system (`/proc/self/status`'s `VmRSS`, or the task's resident
//! size), which is why it includes mapped pages and allocator overhead the
//! counters cannot see; `null` means the platform reported nothing, never zero.
//!
//! Absolute times are **printed, never asserted**. What a report is for is the
//! comparison: `--compare` reads a baseline directory and prints one
//! `divergence` line per oracle row whose verdict moved, and
//! `--fail-on-regression` turns a lost candidate into a non-zero exit.
//!
//! # What it deliberately does not measure
//!
//! Nothing here changes the production completion algorithm, and `isIncomplete`
//! is recorded per row rather than used as a verdict: a row's `found` field is
//! the candidate's presence, and a complete answer that dropped the candidate
//! is a failure.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use arkts_lsp_test_support::completion_scale::{
    CapObservation, LAYERS_ENV, OracleAnswer, REPORT_SCHEMA, REPORT_VERSION, RequestMemory,
    ScaleLayer, ScaleReport, measure, placement_label, requested_layers,
};
use arkts_lsp_test_support::metrics;

/// The process-local allocator: the only way to observe heap bytes at all.
#[global_allocator]
static ALLOCATOR: metrics::CountingAllocator = metrics::CountingAllocator;

/// The options one run was asked for.
struct Options {
    layers: Vec<ScaleLayer>,
    out: Option<PathBuf>,
    compare: Option<PathBuf>,
    print_json: bool,
    fail_on_regression: bool,
}

fn usage() -> String {
    format!(
        "usage: completion_scale_bench [--layers 1k,4k,10k,50k] [--out DIR] \
         [--compare DIR|FILE] [--json] [--fail-on-regression]\n\
         \x20 --layers   comma-separated layers; defaults to {LAYERS_ENV} or 1k,4k,10k\n\
         \x20 --out      write <DIR>/<layer>.json for every measured layer\n\
         \x20 --compare  read baseline report(s) and print one line per moved oracle row\n\
         \x20 --json     also print each full report to stdout\n\
         \x20 --fail-on-regression  exit 3 when a baseline-found candidate is lost"
    )
}

fn parse_options() -> Result<Options, String> {
    let mut layers: Option<Vec<ScaleLayer>> = None;
    let mut out = None;
    let mut compare = None;
    let mut print_json = false;
    let mut fail_on_regression = false;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--layers" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --layers\n{}", usage()))?;
                let mut parsed = Vec::new();
                for label in value
                    .split(',')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                {
                    let layer = ScaleLayer::from_label(label)
                        .ok_or_else(|| format!("unknown scale layer {label:?}\n{}", usage()))?;
                    if !parsed.contains(&layer) {
                        parsed.push(layer);
                    }
                }
                layers = Some(parsed);
            }
            "--out" => {
                out =
                    Some(PathBuf::from(args.next().ok_or_else(|| {
                        format!("missing value for --out\n{}", usage())
                    })?));
            }
            "--compare" => {
                compare =
                    Some(PathBuf::from(args.next().ok_or_else(|| {
                        format!("missing value for --compare\n{}", usage())
                    })?));
            }
            "--json" => print_json = true,
            "--fail-on-regression" => fail_on_regression = true,
            "--help" | "-h" => return Err(usage()),
            other => return Err(format!("unknown argument {other}\n{}", usage())),
        }
    }
    let layers = match layers {
        Some(layers) => layers,
        None => requested_layers().map_err(|reason| format!("{reason}\n{}", usage()))?,
    };
    if layers.is_empty() {
        return Err(format!("no layer selected\n{}", usage()));
    }
    Ok(Options {
        layers,
        out,
        compare,
        print_json,
        fail_on_regression,
    })
}

fn main() -> ExitCode {
    let options = match parse_options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    if let Some(dir) = &options.out
        && let Err(error) = std::fs::create_dir_all(dir)
    {
        eprintln!("cannot create {}: {error}", dir.display());
        return ExitCode::from(2);
    }
    report_machine(&options);

    let mut regressions = 0usize;
    for layer in &options.layers {
        let (fixture, report) = measure(*layer);
        print_report(&report);
        if options.print_json {
            println!("{}", report.to_json());
        }
        if let Some(dir) = &options.out {
            let path = dir.join(format!("{}.json", layer.label()));
            if let Err(error) = std::fs::write(&path, report.to_json()) {
                eprintln!("cannot write {}: {error}", path.display());
                return ExitCode::from(2);
            }
            println!("written layer={} path={}", layer.label(), path.display());
        }
        if let Some(baseline) = &options.compare {
            let baselines = match load_baselines(baseline) {
                Ok(baselines) => baselines,
                Err(message) => {
                    eprintln!("{message}");
                    return ExitCode::from(2);
                }
            };
            let Some(reference) = baselines
                .iter()
                .find(|candidate| candidate.layer == report.layer)
            else {
                eprintln!(
                    "warning: no baseline report for layer {} in {}",
                    layer.label(),
                    baseline.display()
                );
                continue;
            };
            for divergence in report.divergences(reference) {
                println!(
                    "divergence layer={} kind={} placement={} baseline_found={} layer_found={} \
                     reason={}",
                    report.layer,
                    divergence.kind.label(),
                    placement_label(divergence.placement),
                    divergence.baseline_found,
                    divergence.layer_found,
                    divergence.completeness_reason
                );
                if divergence.baseline_found && !divergence.layer_found {
                    regressions += 1;
                }
            }
        }
        drop(fixture);
    }
    if regressions > 0 && options.fail_on_regression {
        eprintln!("{regressions} candidate(s) the baseline found were lost");
        return ExitCode::from(3);
    }
    ExitCode::SUCCESS
}

/// The run's own shape: what a reader needs to interpret the numbers.
fn report_machine(options: &Options) {
    let cores = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(0);
    println!("info schema={REPORT_SCHEMA} version={REPORT_VERSION}");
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
    println!("info cores={cores}");
    let labels: Vec<&str> = options.layers.iter().map(|layer| layer.label()).collect();
    println!("info layers={}", labels.join(","));
}

/// One `scale`, one `oracle` line per answer, one `cap` line per boundary.
fn print_report(report: &ScaleReport) {
    println!(
        "scale layer={} files={} source_bytes={} directories={} targets={} \
         provider_files={} provider_dirs={} truncated={} published_files={} \
         published_text_bytes={} index_retained_bytes={} cache_accounted_bytes={} \
         cache_entries={} cache_evictions={} provider_reads={} first_ms={:.3} hot_ms={:.3} \
         steady_bytes={} request_peak_bytes={} request_peak_delta_bytes={} \
         request_peak_index={} request_peak_kind={} request_peak_placement={} rss_bytes={} \
         crossing={} crossing_observed={} crossing_budget={} project_complete={} \
         sdk_ambient_complete={} module_list_complete={} catalog_complete={}",
        report.layer,
        report.summary.files,
        report.summary.source_bytes,
        report.summary.directories,
        report.load.targets,
        report.load.provider_files,
        report.load.provider_dirs,
        report.load.truncated,
        report.tables.published_files,
        report.tables.published_text_bytes,
        report.tables.index_retained_bytes,
        report.tables.cache_accounted_bytes,
        report.tables.cache_entries,
        report.tables.cache_evictions,
        report.query_provider_reads,
        report.first_completion_ms,
        report.hot_completion_ms,
        report.memory.steady_bytes,
        report.memory.request_peak_bytes,
        report.memory.request_peak_delta_bytes,
        report
            .memory
            .request_peak_index
            .map_or_else(|| "null".to_string(), |index| index.to_string()),
        report
            .memory
            .request_peak_index
            .and_then(|index| report.memory.requests.get(index))
            .map_or_else(
                || "null".to_string(),
                |request| request.kind.label().to_string(),
            ),
        report
            .memory
            .request_peak_index
            .and_then(|index| report.memory.requests.get(index))
            .map_or_else(
                || "null".to_string(),
                |request| placement_label(request.placement).to_string(),
            ),
        report
            .memory
            .rss_bytes
            .map_or_else(|| "null".to_string(), |bytes| bytes.to_string()),
        report.crossing.limit,
        report.crossing.observed,
        report.crossing.budget,
        report.completeness.project_inputs_complete,
        report.completeness.sdk_ambient_complete,
        report.completeness.module_list_complete,
        report.completeness.catalog_complete,
    );
    for request in &report.memory.requests {
        println!("request {}", request_line(&report.layer, request));
    }
    for gap in &report.completeness.gaps {
        println!("gap layer={} gap={gap}", report.layer);
    }
    for query in &report.queries {
        println!(
            "query layer={} kind={} executions={} hits={}",
            report.layer, query.kind, query.executions, query.hits
        );
    }
    for answer in &report.oracle {
        println!("oracle {}", oracle_line(&report.layer, answer));
    }
    for cap in &report.caps {
        println!("cap {}", cap_line(&report.layer, cap));
    }
}

/// One oracle row, in the fixed field order a comparison reads.
fn oracle_line(layer: &str, answer: &OracleAnswer) -> String {
    let matched: Vec<String> = answer.matched.clone();
    format!(
        "layer={layer} kind={} placement={} document={} marker={} found={} complete={} \
         items={} matched=[{}] reason={}",
        answer.kind.label(),
        placement_label(answer.placement),
        answer.document.display(),
        answer.marker,
        answer.found,
        answer.complete,
        answer.items,
        matched.join(","),
        answer.completeness_reason
    )
}

/// One candidate-cap boundary row.
fn cap_line(layer: &str, cap: &CapObservation) -> String {
    format!(
        "layer={layer} label={} kind={} items={} limit={} reached={} complete={} reason={}",
        cap.label,
        cap.kind.label(),
        cap.items,
        cap.limit,
        cap.reached,
        cap.complete,
        cap.reason
    )
}

/// One isolated request window, in the fixed field order a reader keys on.
fn request_line(layer: &str, request: &RequestMemory) -> String {
    format!(
        "layer={layer} kind={} placement={} document={} open_bytes={} peak_bytes={} \
         delta_bytes={}",
        request.kind.label(),
        placement_label(request.placement),
        request.document.display(),
        request.open_bytes,
        request.peak_bytes,
        request.delta_bytes
    )
}

/// Read a baseline: one report file, or every `*.json` in a directory.
fn load_baselines(path: &Path) -> Result<Vec<ScaleReport>, String> {
    let mut files: Vec<PathBuf> = Vec::new();
    if path.is_dir() {
        let entries = std::fs::read_dir(path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        for entry in entries.flatten() {
            let candidate = entry.path();
            if candidate
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                files.push(candidate);
            }
        }
        files.sort();
    } else {
        files.push(path.to_path_buf());
    }
    if files.is_empty() {
        return Err(format!("no report JSON under {}", path.display()));
    }
    let mut reports = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file)
            .map_err(|error| format!("cannot read {}: {error}", file.display()))?;
        let report = ScaleReport::from_json(&text)
            .map_err(|error| format!("{}: {error}", file.display()))?;
        reports.push(report);
    }
    Ok(reports)
}
