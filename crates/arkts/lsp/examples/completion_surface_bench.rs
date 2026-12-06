//! The identifier-completion live-surface recording for acceptance
//! 6, at the shared corpus sizes.
//!
//! ```text
//! cargo run -p arkts-lsp --release --example completion_surface_bench -- \
//!     --sizes 1m,5m,10m --cold 5 --rounds 5 --requests 100 \
//!     --corpus-root target/completion-surface-scale \
//!     --out docs/performance/completion-surface-10m-2026-11-03.json
//! ```
//!
//! Re-measuring the same artifact replaces it only when `--replace` is passed;
//! the default refuses to overwrite another run's file.
//!
//! # What it records, and what it does not
//!
//! The identifier-completion path answers auto-import from one host-owned,
//! revision-crossing generation (`analysis/imports/surface.rs`). For every
//! requested corpus size this binary drives that same path through four phases
//! and records, per phase, the `SurfaceCounters` difference and the in-process
//! `completion_outcome` duration:
//!
//! * **cold**: a fresh host's first completion, so one catalog build over the
//!   whole corpus;
//! * **repeat**: the same snapshot and caret again, which must reuse the held
//!   generation;
//! * **body_edit**: a comment plus a non-exported local declaration, which moves
//!   text but no module's published surface;
//! * **surface_edit**: a fixed local change to one module's published surface
//!   (the same exported declaration with a different initializer, so every edit
//!   has the same row shape), which must reassemble that module alone.
//!
//! The counters are request-level deterministic state and are the primary
//! claim: they are asserted equal across samples, and the two local-change
//! phases must not grow with the corpus. The request durations and the publish
//! duration are **supporting observations** from one shared host; this binary
//! makes no SLO judgement and
//! does not claim to measure editor end-to-end latency, which / own.
//!
//! # Why in-process, not the protocol harness
//!
//! `scale_slo_bench` measures a child language server over the LSP transport,
//! so it cannot read the surface counters or the publish phase; `surface.rs`
//! exposes no protocol request for them. This binary owns its process, builds
//! the shared [`scale_corpus`] project once per size, and calls the production
//! completion entry point directly. Its request duration is therefore the
//! completion computation, not the transport round trip.
//!
//! # Corpus
//!
//! The tree, its seed and its hashes come from the versioned generator
//! (`crates/arkts/test-support/src/scale_corpus.rs`): byte-identical on every
//! machine, 1M/5M/10M source lines over 1k/5k/10k `.ets` files. A previously
//! generated tree is reused only after `manifest.json` names this spec and the
//! tree still hashes to it. The hermetic SDK stub is installed beside it, in the
//! shape the completion corpus uses, plus one project file that imports the kit,
//! so the cold build assembles the stable SDK layer too.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::imports::SurfaceCounters;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::FsLoaderIo;
use arkts_lsp::features::completion::completion_outcome;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{offset_of, position_at};
use arkts_lsp_test_support::performance;
use arkts_lsp_test_support::scale_corpus::{ScaleCorpus, ScaleSize};
use serde::Serialize;

/// The report's schema identifier.
const REPORT_SCHEMA: &str = "arkts-lsp/completion-surface-scale-report";
/// The report's schema version.
const REPORT_VERSION: u32 = 1;
/// The corpus file the completion probe opens: a regular module file that every
/// size lays out (the smallest layer has fifty files per module).
const PROBE_RELATIVE: &str = "modules/feature_10/src/main/ets/file_0020.ets";
/// The file the published-surface edit changes. Every size lays it out, and no
/// other corpus file imports it, so its fanout is exactly its own module row.
const SURFACE_RELATIVE: &str = "modules/feature_11/src/main/ets/file_0030.ets";
/// The project file that makes the hermetic SDK part of the published inputs.
/// A declaration file the project never imports is indexed by the SDK model but
/// is not a published input, so it would not be a catalog module; importing the
/// kit is what the real corpus-shaped projects do, and it puts the stable SDK
/// layer into the cold assembly.
const SDK_PROBE_RELATIVE: &str = "modules/feature_12/src/main/ets/zz_sdk_probe.ets";
/// The needle whose end is the completion caret.
const PROBE_NEEDLE: &str = "zzProbeAuto = Node";
/// The incomplete declaration appended to the probe document. `Node` matches
/// the corpus's exported `Node0…NodeN` classes across every module, so the ask
/// really enumerates the catalog's candidates instead of short-circuiting on an
/// empty prefix.
const PROBE_SUFFIX: &str = "const zzProbeAuto = Node";
/// The corpus sequence the published-surface edit rewrites: the `seed_30`
/// declaration of `file_0030.ets`. Only its initializer moves every round, so
/// each edit republishes the same row shape while still changing the published
/// semantics (an export initializer is semantic).
const SURFACE_SEQUENCE: usize = 30;

/// The options one run was asked for.
struct Options {
    sizes: Vec<ScaleSize>,
    corpus_root: PathBuf,
    out: Option<PathBuf>,
    cold: usize,
    rounds: usize,
    requests: usize,
    surface_edits: usize,
    replace: bool,
}

fn usage() -> String {
    "usage: completion_surface_bench [--sizes 1m,5m,10m] [--corpus-root DIR] \
     [--out FILE] [--replace] [--cold N] [--rounds N] [--requests N] \
     [--surface-edits N]\n"
        .to_owned()
}

fn parse_options() -> Result<Options, String> {
    let mut sizes = ScaleSize::ALL.to_vec();
    let mut corpus_root = None;
    let mut out = None;
    let mut cold = 5;
    let mut rounds = 5;
    let mut requests = 100;
    let mut surface_edits = 5;
    let mut replace = false;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        let mut value = |name: &str| -> Result<String, String> {
            arguments
                .next()
                .ok_or_else(|| format!("missing value for {name}\n{}", usage()))
        };
        match argument.as_str() {
            "--sizes" => {
                let raw = value("--sizes")?;
                let mut selected = Vec::new();
                for label in raw
                    .split(',')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                {
                    let size = ScaleSize::from_label(label)
                        .ok_or_else(|| format!("unknown corpus size {label:?}\n{}", usage()))?;
                    if !selected.contains(&size) {
                        selected.push(size);
                    }
                }
                if selected.is_empty() {
                    return Err(format!("--sizes names no size\n{}", usage()));
                }
                sizes = selected;
            }
            "--corpus-root" => corpus_root = Some(PathBuf::from(value("--corpus-root")?)),
            "--out" => out = Some(PathBuf::from(value("--out")?)),
            "--cold" => cold = parse_count("--cold", &value("--cold")?)?,
            "--rounds" => rounds = parse_count("--rounds", &value("--rounds")?)?,
            "--requests" => requests = parse_count("--requests", &value("--requests")?)?,
            "--surface-edits" => {
                surface_edits = parse_count("--surface-edits", &value("--surface-edits")?)?
            }
            "--replace" => replace = true,
            "--help" | "-h" => return Err(usage()),
            other => return Err(format!("unknown argument {other}\n{}", usage())),
        }
    }
    let corpus_root =
        corpus_root.unwrap_or_else(|| PathBuf::from("target/completion-surface-scale"));
    Ok(Options {
        sizes,
        corpus_root,
        out,
        cold,
        rounds,
        requests,
        surface_edits,
        replace,
    })
}

fn parse_count(name: &str, raw: &str) -> Result<usize, String> {
    let count: usize = raw.parse().map_err(|error| format!("{name}: {error}"))?;
    if count == 0 {
        return Err(format!("{name} must be positive"));
    }
    Ok(count)
}

/// One completion answer's measurements.
#[derive(Debug, Clone, Copy)]
struct Answer {
    micros: u64,
    items: usize,
    complete: bool,
}

/// The cumulative surface counters a phase difference is taken over.
///
/// The resident readings are deliberately absent: they are a store that a
/// replacement overwrites, not a quantity a phase adds to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
struct Counters {
    catalog_builds: usize,
    module_surface_assemblies: usize,
    sdk_surface_assemblies: usize,
    rows_visited: usize,
    entries_materialised: usize,
    candidate_queries: usize,
    cache_hits: usize,
    cache_misses: usize,
    exact_rebuilds: usize,
    fallback_rebuilds: usize,
    targeted_rebuilds: usize,
    position_only_assemblies: usize,
    generations_installed: usize,
    generations_released: usize,
    released_entries: usize,
    publish_rows_visited: usize,
}

impl Counters {
    fn now(counters: SurfaceCounters) -> Counters {
        Counters {
            catalog_builds: counters.catalog_builds,
            module_surface_assemblies: counters.module_surface_assemblies,
            sdk_surface_assemblies: counters.sdk_surface_assemblies,
            rows_visited: counters.rows_visited,
            entries_materialised: counters.entries_materialised,
            candidate_queries: counters.candidate_queries,
            cache_hits: counters.cache_hits,
            cache_misses: counters.cache_misses,
            exact_rebuilds: counters.exact_rebuilds,
            fallback_rebuilds: counters.fallback_rebuilds,
            targeted_rebuilds: counters.targeted_rebuilds,
            position_only_assemblies: counters.position_only_assemblies,
            generations_installed: counters.generations_installed,
            generations_released: counters.generations_released,
            released_entries: counters.released_entries,
            publish_rows_visited: counters.publish_rows_visited,
        }
    }

    /// The work between two readings. Every field is monotonic, so a subtraction
    /// cannot underflow.
    fn diff(before: Counters, after: Counters) -> Counters {
        Counters {
            catalog_builds: after.catalog_builds - before.catalog_builds,
            module_surface_assemblies: after.module_surface_assemblies
                - before.module_surface_assemblies,
            sdk_surface_assemblies: after.sdk_surface_assemblies - before.sdk_surface_assemblies,
            rows_visited: after.rows_visited - before.rows_visited,
            entries_materialised: after.entries_materialised - before.entries_materialised,
            candidate_queries: after.candidate_queries - before.candidate_queries,
            cache_hits: after.cache_hits - before.cache_hits,
            cache_misses: after.cache_misses - before.cache_misses,
            exact_rebuilds: after.exact_rebuilds - before.exact_rebuilds,
            fallback_rebuilds: after.fallback_rebuilds - before.fallback_rebuilds,
            targeted_rebuilds: after.targeted_rebuilds - before.targeted_rebuilds,
            position_only_assemblies: after.position_only_assemblies
                - before.position_only_assemblies,
            generations_installed: after.generations_installed - before.generations_installed,
            generations_released: after.generations_released - before.generations_released,
            released_entries: after.released_entries - before.released_entries,
            publish_rows_visited: after.publish_rows_visited - before.publish_rows_visited,
        }
    }
}

/// The generation the cell holds after a phase: one resident generation of the
/// whole project must be the reason the reuse phases can do no work.
#[derive(Debug, Clone, Copy, Default, Serialize)]
struct Resident {
    generations: usize,
    modules: usize,
    entries: usize,
    bytes: usize,
}

impl Resident {
    fn now(counters: SurfaceCounters) -> Resident {
        Resident {
            generations: counters.resident_generations,
            modules: counters.resident_modules,
            entries: counters.resident_entries,
            bytes: counters.resident_bytes,
        }
    }
}

/// The request-duration sample of one phase. Absolute times are reported, never
/// asserted; the raw samples are kept so an outlier stays inspectable.
#[derive(Debug, Clone, Serialize)]
struct Durations {
    count: usize,
    min_micros: u64,
    p50_micros: u64,
    p95_micros: u64,
    max_micros: u64,
    samples_micros: Vec<u64>,
}

impl Durations {
    fn new(mut samples: Vec<u64>) -> Durations {
        samples.sort_unstable();
        let count = samples.len();
        let at = |rank: usize| -> u64 {
            if count == 0 {
                return 0;
            }
            // Nearest-rank: the smallest sample at or above the requested
            // percentile, never an interpolation.
            let index = ((rank * count).div_ceil(100)).saturating_sub(1);
            samples[index.min(count - 1)]
        };
        Durations {
            count,
            min_micros: samples.first().copied().unwrap_or(0),
            p50_micros: at(50),
            p95_micros: at(95),
            max_micros: samples.last().copied().unwrap_or(0),
            samples_micros: samples,
        }
    }
}

/// One phase's published-generation durations, in nanoseconds. This is the
/// supporting clock observation: a reuse contributes no sample.
#[derive(Debug, Clone, Default, Serialize)]
struct Publish {
    samples: usize,
    total_nanos: u64,
    min_nanos: u64,
    max_nanos: u64,
    samples_nanos: Vec<u64>,
}

impl Publish {
    fn new(mut samples: Vec<u64>) -> Publish {
        samples.sort_unstable();
        let total = samples.iter().copied().sum();
        Publish {
            samples: samples.len(),
            total_nanos: total,
            min_nanos: samples.first().copied().unwrap_or(0),
            max_nanos: samples.last().copied().unwrap_or(0),
            samples_nanos: samples,
        }
    }
}

/// One phase's deterministic work, its durations and the generation it left.
#[derive(Debug, Clone, Serialize)]
struct Phase {
    phase: String,
    samples: usize,
    /// The work of **one** request, when every sample did identical work. The
    /// cold, repeat and body-edit phases are all in that class; `None` means the
    /// samples were summarised instead.
    work_per_sample: Option<Counters>,
    work_total: Counters,
    /// The publish durations the phase's installed generations recorded. A
    /// reuse installs nothing, so it has no sample here.
    publish: Publish,
    durations: Durations,
    /// Whether every answer in the phase reported its candidate list complete.
    all_complete: bool,
    resident: Resident,
}

/// One size's identity and phases.
#[derive(Debug, Clone, Serialize)]
struct SizeReading {
    size: String,
    target_lines: u64,
    source_lines: u64,
    source_files: u64,
    source_bytes: u64,
    seed: u64,
    generator: String,
    generator_version: u32,
    tree_hash: String,
    sdk_config_hash: String,
    corpus_action: String,
    preload_files: usize,
    /// Wall time of every cold sample's project preload (discover + load), in
    /// milliseconds. It is the work before the first request, which the cold
    /// request duration does not contain.
    preload_millis: Vec<u64>,
    phases: Vec<Phase>,
}

/// The machine, build and method a report describes.
#[derive(Debug, Clone, Serialize)]
struct Identity {
    commit: Option<String>,
    worktree: String,
    build_profile: String,
    rustc_version: Option<String>,
    os: String,
    os_version: Option<String>,
    arch: String,
    machine_model: Option<String>,
    cpus: Option<usize>,
    memory_bytes: Option<u64>,
    concurrency_note: String,
}

/// The workload definition the run used.
#[derive(Debug, Clone, Serialize)]
struct Method {
    command: String,
    corpus_generator: String,
    probe_document: String,
    probe_caret: String,
    surface_edit_document: String,
    surface_edit_declaration: String,
    completion_entry: String,
    cold_samples: usize,
    warm_rounds: usize,
    requests_per_round: usize,
    surface_edits: usize,
    phase_definitions: BTreeMap<String, String>,
}

/// One run's report.
#[derive(Debug, Clone, Serialize)]
struct Report {
    schema: String,
    version: u32,
    generated_at_unix_seconds: u64,
    identity: Identity,
    method: Method,
    readings: Vec<SizeReading>,
    notes: Vec<String>,
}

fn main() -> ExitCode {
    let options = match parse_options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    match run(&options) {
        Ok(report) => match write_report(&report, options.out.as_deref(), options.replace) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("completion_surface_bench: {message}");
                ExitCode::FAILURE
            }
        },
        Err(message) => {
            eprintln!("completion_surface_bench: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(options: &Options) -> Result<Report, String> {
    std::fs::create_dir_all(&options.corpus_root)
        .map_err(|error| format!("create {}: {error}", options.corpus_root.display()))?;
    let mut readings = Vec::new();
    for size in &options.sizes {
        let started = Instant::now();
        let reading = measure_size(*size, options)?;
        eprintln!(
            "size={} lines={} files={} phases={} wall_ms={}",
            reading.size,
            reading.source_lines,
            reading.source_files,
            reading.phases.len(),
            started.elapsed().as_millis()
        );
        readings.push(reading);
    }
    Ok(Report {
        schema: REPORT_SCHEMA.to_owned(),
        version: REPORT_VERSION,
        generated_at_unix_seconds: unix_seconds(),
        identity: identity(),
        method: method(options),
        readings,
        notes: notes(),
    })
}

/// Measure one corpus size through the four phases.
fn measure_size(size: ScaleSize, options: &Options) -> Result<SizeReading, String> {
    let root = options.corpus_root.join(format!("corpus-{}", size.label()));
    let (manifest, reused) = ScaleCorpus::ensure(size, &root)
        .map_err(|error| format!("prepare corpus {}: {error}", root.display()))?;
    install_hermetic_sdk(&root)?;
    install_sdk_probe(&root)?;
    let probe = Probe::new(&root)?;

    let mut cold = PhaseBuilder::new("cold");
    let mut host: Option<AnalysisHost> = None;
    let mut preload_files = 0usize;
    let mut preload_millis = Vec::new();
    for sample in 0..options.cold {
        let (mut fresh, files, preload) = open_host(&root, &probe)?;
        preload_files = files;
        preload_millis.push(preload);
        // A fresh host has an empty cell, so the first ask is the cold build.
        let (answer, work, publish_nanos) = ask(&mut fresh, &probe.uri, &probe.text)?;
        ensure_answer(&answer, "cold")?;
        if work.catalog_builds != 1 {
            return Err(format!(
                "cold sample {sample} at {}: expected one catalog build, got {:?}",
                size.label(),
                work
            ));
        }
        if work.publish_rows_visited != work.module_surface_assemblies {
            return Err(format!(
                "cold sample {sample} at {}: the publish path must process exactly the rows it \
                 assembled, got {work:?}",
                size.label()
            ));
        }
        if publish_nanos == 0 {
            return Err(format!(
                "cold sample {sample} at {}: the published generation recorded no duration",
                size.label()
            ));
        }
        cold.push(
            answer,
            work,
            publish_nanos,
            Resident::now(fresh.surface_counters()),
        )?;
        host = Some(fresh);
    }
    let mut host = host.ok_or_else(|| "no cold sample ran".to_owned())?;

    // Warm phases: the same host, so the held generation is the one the cold
    // phase published.
    let mut repeat = PhaseBuilder::new("repeat");
    for _ in 0..options.rounds {
        for _ in 0..options.requests {
            let (answer, work, publish_nanos) = ask(&mut host, &probe.uri, &probe.text)?;
            ensure_answer(&answer, "repeat")?;
            if work.catalog_builds != 0 || work.publish_rows_visited != 0 || publish_nanos != 0 {
                return Err(format!(
                    "repeat at {}: a repeat must reuse the generation, got {:?}",
                    size.label(),
                    work
                ));
            }
            repeat.push(
                answer,
                work,
                publish_nanos,
                Resident::now(host.surface_counters()),
            )?;
        }
    }

    let mut body = PhaseBuilder::new("body_edit");
    for round in 0..options.rounds {
        let text = format!(
            "{}\n// a comment above an unchanged surface {round}\nconst zzBodyLocal = {round};\n",
            probe.text
        );
        host.open(Document::from_path(
            probe.uri.clone(),
            &probe.path,
            2 + i32::try_from(round).unwrap_or(i32::MAX),
            &text,
        ));
        let (answer, work, publish_nanos) = ask(&mut host, &probe.uri, &text)?;
        ensure_answer(&answer, "body_edit")?;
        if work.catalog_builds != 0
            || work.module_surface_assemblies != 0
            || work.publish_rows_visited != 0
        {
            return Err(format!(
                "body edit at {}: an unchanged surface must assemble nothing, got {:?}",
                size.label(),
                work
            ));
        }
        body.push(
            answer,
            work,
            publish_nanos,
            Resident::now(host.surface_counters()),
        )?;
    }

    let mut surface = PhaseBuilder::new("surface_edit");
    let surface_path = root.join(SURFACE_RELATIVE);
    let surface_source = std::fs::read_to_string(&surface_path)
        .map_err(|error| format!("read {}: {error}", surface_path.display()))?;
    // Rewrite one existing exported declaration instead of adding a new one: a
    // new export would grow the *released* generation's entry count by one per
    // round, while the work this phase is about (one module's row) is unchanged.
    let seed =
        format!("export const seed_{SURFACE_SEQUENCE}: number = local_{SURFACE_SEQUENCE} + 1;");
    let surface_uri = path_to_uri(&surface_path);
    for round in 0..options.surface_edits {
        let replacement = format!(
            "export const seed_{SURFACE_SEQUENCE}: number = local_{SURFACE_SEQUENCE} + {round} + 1;"
        );
        let edited = surface_source.replace(&seed, &replacement);
        if edited == surface_source {
            return Err(format!(
                "{}: the fixed export declaration was not found",
                surface_path.display()
            ));
        }
        host.open(Document::from_path(
            surface_uri.clone(),
            &surface_path,
            1 + i32::try_from(round).unwrap_or(i32::MAX),
            &edited,
        ));
        // The caret stays on the probe document, which the surface edit does
        // not touch: the ask is one completion after a fixed local change.
        let (answer, work, publish_nanos) = ask(&mut host, &probe.uri, &probe.text)?;
        ensure_answer(&answer, "surface_edit")?;
        if work.catalog_builds != 0
            || work.sdk_surface_assemblies != 0
            || work.targeted_rebuilds != 1
            || work.module_surface_assemblies != 1
            || work.fallback_rebuilds != 0
            || work.publish_rows_visited != work.module_surface_assemblies
            || publish_nanos == 0
        {
            return Err(format!(
                "surface edit at {}: expected one targeted rebuild of one module, got {:?}",
                size.label(),
                work
            ));
        }
        surface.push(
            answer,
            work,
            publish_nanos,
            Resident::now(host.surface_counters()),
        )?;
    }

    Ok(SizeReading {
        size: size.label().to_owned(),
        target_lines: manifest.target_lines,
        source_lines: manifest.loc.source_lines,
        source_files: manifest.loc.source_files,
        source_bytes: manifest.loc.bytes,
        seed: manifest.seed,
        generator: manifest.generator,
        generator_version: manifest.generator_version,
        tree_hash: manifest.tree_hash,
        sdk_config_hash: manifest.sdk_config_hash,
        corpus_action: if reused { "reused" } else { "generated" }.to_owned(),
        preload_files,
        preload_millis,
        phases: vec![
            cold.finish(),
            repeat.finish(),
            body.finish(),
            surface.finish(),
        ],
    })
}

/// Accumulate one phase, asserting that every sample did the same deterministic
/// work (the phases are built so that it must) while keeping every duration.
struct PhaseBuilder {
    phase: &'static str,
    micros: Vec<u64>,
    work: Option<Counters>,
    total: Counters,
    publish: Vec<u64>,
    all_complete: bool,
    resident: Resident,
}

impl PhaseBuilder {
    fn new(phase: &'static str) -> PhaseBuilder {
        PhaseBuilder {
            phase,
            micros: Vec::new(),
            work: None,
            total: Counters::default(),
            publish: Vec::new(),
            all_complete: true,
            resident: Resident::default(),
        }
    }

    fn push(
        &mut self,
        answer: Answer,
        work: Counters,
        publish_nanos: u64,
        resident: Resident,
    ) -> Result<(), String> {
        match self.work {
            Some(expected) if expected != work => {
                return Err(format!(
                    "{}: the same scenario did different work: {expected:?} then {work:?}",
                    self.phase
                ));
            }
            Some(_) => {}
            None => self.work = Some(work),
        }
        self.micros.push(answer.micros);
        self.total = add(self.total, work);
        if publish_nanos > 0 {
            self.publish.push(publish_nanos);
        }
        self.all_complete &= answer.complete;
        self.resident = resident;
        Ok(())
    }

    fn finish(self) -> Phase {
        let samples = self.micros.len();
        Phase {
            phase: self.phase.to_owned(),
            samples,
            work_per_sample: self.work,
            work_total: self.total,
            publish: Publish::new(self.publish),
            durations: Durations::new(self.micros),
            all_complete: self.all_complete,
            resident: self.resident,
        }
    }
}

fn add(left: Counters, right: Counters) -> Counters {
    Counters {
        catalog_builds: left.catalog_builds + right.catalog_builds,
        module_surface_assemblies: left.module_surface_assemblies + right.module_surface_assemblies,
        sdk_surface_assemblies: left.sdk_surface_assemblies + right.sdk_surface_assemblies,
        rows_visited: left.rows_visited + right.rows_visited,
        entries_materialised: left.entries_materialised + right.entries_materialised,
        candidate_queries: left.candidate_queries + right.candidate_queries,
        cache_hits: left.cache_hits + right.cache_hits,
        cache_misses: left.cache_misses + right.cache_misses,
        exact_rebuilds: left.exact_rebuilds + right.exact_rebuilds,
        fallback_rebuilds: left.fallback_rebuilds + right.fallback_rebuilds,
        targeted_rebuilds: left.targeted_rebuilds + right.targeted_rebuilds,
        position_only_assemblies: left.position_only_assemblies + right.position_only_assemblies,
        generations_installed: left.generations_installed + right.generations_installed,
        generations_released: left.generations_released + right.generations_released,
        released_entries: left.released_entries + right.released_entries,
        publish_rows_visited: left.publish_rows_visited + right.publish_rows_visited,
    }
}

/// The probe document: an existing corpus file whose rendered text gains one
/// incomplete declaration at the tail.
struct Probe {
    path: PathBuf,
    uri: String,
    text: String,
}

impl Probe {
    fn new(root: &Path) -> Result<Probe, String> {
        let path = root.join(PROBE_RELATIVE);
        let source = std::fs::read_to_string(&path)
            .map_err(|error| format!("read {}: {error}", path.display()))?;
        Ok(Probe {
            uri: path_to_uri(&path),
            path,
            text: format!("{source}\n{PROBE_SUFFIX}"),
        })
    }
}

/// Open one host over the corpus and the hermetic SDK, preload the project and
/// open the probe document.
///
/// Returns the host, how many files the preload gathered (the cold build's
/// coverage is read against it) and the preload's wall time in milliseconds.
fn open_host(root: &Path, probe: &Probe) -> Result<(AnalysisHost, usize, u64), String> {
    let started = Instant::now();
    let project = Arc::new(
        ProjectModel::discover(root)
            .map_err(|error| format!("discover {}: {error}", root.display()))?,
    );
    let sdk = Arc::new(SdkModel::load(&FsLoaderIo, root.join("sdk")));
    let mut host = AnalysisHost::new(project, sdk);
    let load = host.preload_project();
    let preload_millis = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if load.report.truncated {
        return Err(format!(
            "the project load at {} was truncated; the cold build would not cover the corpus",
            root.display()
        ));
    }
    if !load.report.failures.is_empty() {
        return Err(format!(
            "the project load at {} recorded {} failure(s)",
            root.display(),
            load.report.failures.len()
        ));
    }
    host.open(Document::from_path(
        probe.uri.clone(),
        &probe.path,
        1,
        &probe.text,
    ));
    Ok((host, load.report.files, preload_millis))
}

/// Ask the production completion entry point once and measure it.
fn ask(host: &mut AnalysisHost, uri: &str, text: &str) -> Result<(Answer, Counters, u64), String> {
    let before_counters = host.surface_counters();
    let before = Counters::now(before_counters);
    let before_publish = before_counters.publish_duration_nanos;
    let snapshot: AnalysisSnapshot = host.snapshot();
    let offset = offset_of(text, PROBE_NEEDLE, 0) + PROBE_NEEDLE.len();
    let position = position_at(text, offset);
    let started = Instant::now();
    let outcome = completion_outcome(&snapshot, uri, position);
    let micros = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let after_counters = host.surface_counters();
    let after = Counters::now(after_counters);
    let publish_nanos = after_counters
        .publish_duration_nanos
        .saturating_sub(before_publish);
    Ok((
        Answer {
            micros,
            items: outcome.items.len(),
            complete: outcome.complete,
        },
        Counters::diff(before, after),
        publish_nanos,
    ))
}

/// A measurement that answered nothing measured nothing.
fn ensure_answer(answer: &Answer, phase: &str) -> Result<(), String> {
    if answer.items == 0 {
        return Err(format!(
            "{phase}: the completion answered no candidate, so the reading measured nothing"
        ));
    }
    Ok(())
}

/// Install the hermetic SDK stub beside the corpus, in the shape the completion
/// corpus uses: one `@ohos.*` declaration and one kit barrel.
fn install_hermetic_sdk(root: &Path) -> Result<(), String> {
    let api = root.join("sdk/openharmony/ets/api/@ohos.scale.d.ts");
    let kit = root.join("sdk/openharmony/ets/kits/@kit.ScaleKit.d.ts");
    for (path, text) in [
        (
            api,
            "export declare const zqSdkApiMarker: number;\n\
             export declare class ZqSdkApiClass {\n  zqSdkApiMember(): number;\n}\n",
        ),
        (
            kit,
            "import { zqSdkApiMarker, ZqSdkApiClass } from '@ohos.scale';\n\
             export { zqSdkApiMarker, ZqSdkApiClass };\n",
        ),
    ] {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("create {}: {error}", parent.display()))?;
        }
        std::fs::write(&path, text)
            .map_err(|error| format!("write {}: {error}", path.display()))?;
    }
    Ok(())
}

/// Write the project file that imports the hermetic SDK kit barrel.
fn install_sdk_probe(root: &Path) -> Result<(), String> {
    let path = root.join(SDK_PROBE_RELATIVE);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
    }
    std::fs::write(
        &path,
        "import { zqSdkApiMarker } from '@kit.ScaleKit';\n\
         export const zqSdkProbe = zqSdkApiMarker;\n",
    )
    .map_err(|error| format!("write {}: {error}", path.display()))
}

/// The machine and build identity, read from the platform rather than declared.
fn identity() -> Identity {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let dirty = std::process::Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .is_some_and(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| !line.trim().is_empty() && !line.contains("target/"))
        });
    let environment = performance::environment(
        &performance::harness_commit().unwrap_or_else(|| "unknown".to_owned()),
    );
    let os_version = command_stdout("sw_vers", &["-productVersion"])
        .or_else(|| command_stdout("uname", &["-r"]));
    Identity {
        commit: performance::harness_commit(),
        worktree: if dirty { "dirty" } else { "clean" }.to_owned(),
        build_profile: environment.build_profile,
        rustc_version: command_stdout("rustc", &["--version"]),
        os: environment.os,
        os_version,
        arch: environment.arch,
        machine_model: command_stdout("sysctl", &["-n", "hw.model"]),
        cpus: std::thread::available_parallelism()
            .ok()
            .map(|count| count.get()),
        memory_bytes: environment.memory_bytes,
        concurrency_note: "One shared developer host; other agents and cargo builds may run \
                           concurrently. The numbers are a supporting observation, not a frozen \
                           SLO, and  owns the reference-machine verdict."
            .to_owned(),
    }
}

fn command_stdout(program: &str, arguments: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(arguments)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn method(options: &Options) -> Method {
    let mut phase_definitions = BTreeMap::new();
    phase_definitions.insert(
        "cold".to_owned(),
        "one fresh host per sample: preload the project, open the probe, one completion. The \
         first ask builds the whole catalog."
            .to_owned(),
    );
    phase_definitions.insert(
        "repeat".to_owned(),
        "the same host, snapshot and caret again: rounds x requests completions with no edit. \
         The held generation must answer every ask."
            .to_owned(),
    );
    phase_definitions.insert(
        "body_edit".to_owned(),
        "one edit (a comment plus a non-exported local declaration) followed by one completion \
         per round. The text moves; no module's published surface does."
            .to_owned(),
    );
    phase_definitions.insert(
        "surface_edit".to_owned(),
        "one edit of the same exported declaration in one unrelated module file (only the \
         initializer moves), followed by one completion on the probe per sample. The module is \
         not imported by any other corpus file, so its fanout is its own row."
            .to_owned(),
    );
    Method {
        command: std::env::args().collect::<Vec<_>>().join(" "),
        corpus_generator: "hapx-scale-corpus v1 (crates/arkts/test-support/src/scale_corpus.rs)"
            .to_owned(),
        probe_document: PROBE_RELATIVE.to_owned(),
        probe_caret: format!("after '{PROBE_NEEDLE}'"),
        surface_edit_document: SURFACE_RELATIVE.to_owned(),
        surface_edit_declaration: format!(
            "the initializer of export const seed_{SURFACE_SEQUENCE} in {}",
            SURFACE_RELATIVE
        ),
        completion_entry: "arkts_lsp::features::completion::completion_outcome".to_owned(),
        cold_samples: options.cold,
        warm_rounds: options.rounds,
        requests_per_round: options.requests,
        surface_edits: options.surface_edits,
        phase_definitions,
    }
}

fn notes() -> Vec<String> {
    vec![
        "The corpus is the versioned  generator's synthetic tree: deterministic from its seed \
         and spec, byte-identical on every machine, and a workload — not a claim about a real \
         application. Its manifest names the line algorithm, seed, tree hash and SDK/config hash."
            .to_owned(),
        "The counters are request-level deterministic state and are asserted equal across every \
         sample of a phase; they are the primary claim. The request durations and the publish \
         duration are supporting observations from one shared host."
            .to_owned(),
        "Measurement fixture on top of the generated tree: one hermetic SDK stub (two declaration \
         files) and one extra project file that imports the kit, so the stable SDK layer is a \
         published input and the cold build assembles it. The generator's tree hash covers only \
         the generated tree; the stub and that file are written by this example."
            .to_owned(),
        "The completion entry point is called in-process, so request duration is the completion \
         computation, not the LSP transport round trip or editor end-to-end latency (that belongs \
         to , and the  bench owns the protocol clock). Project preload (discover \
         plus load) runs before the first request and is recorded separately: it is not part of \
         the cold request duration."
            .to_owned(),
        "The published-surface edit rewrites the same exported declaration in one module file \
         that no other corpus file imports, so its fanout is that module's own row at every \
         corpus size. That is the fixed local change the acceptance asks about: if the work stays \
         flat while the corpus grows, it did not scale with unrelated nodes and edges."
            .to_owned(),
        "publish_duration_nanos is a monotonic-clock total measured from the start of the \
         generation's producing call to its install; it is zero on a reuse and records one sample \
         per installed generation. It is not a sampler metric and not an SLO verdict."
            .to_owned(),
        "This is a shared-host observation, not a frozen SLO and not a  verdict: no reference \
         machine, power or thermal state was pinned, and other work may run concurrently."
            .to_owned(),
    ]
}

fn write_report(report: &Report, out: Option<&Path>, replace: bool) -> Result<(), String> {
    let json = serde_json::to_string_pretty(report)
        .map_err(|error| format!("serialize report: {error}"))?;
    match out {
        Some(path) => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("create {}: {error}", parent.display()))?;
            }
            if path.exists() && !replace {
                return Err(format!(
                    "{} already exists; pass --replace to re-measure the same artifact, or choose \
                     another path so two runs cannot silently clobber each other",
                    path.display()
                ));
            }
            std::fs::write(path, format!("{json}\n"))
                .map_err(|error| format!("write {}: {error}", path.display()))
        }
        None => {
            println!("{json}");
            Ok(())
        }
    }
}
