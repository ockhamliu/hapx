//! Steady-state RSS probe for ~700 MB acceptance scenario.
//!
//! ```text
//! cargo run -p arkts-lsp --release --example steady_rss_bench -- \
//!     --modules 8 --files-per-module 512 --rounds 100
//! ```
//!
//! # What it measures
//!
//! The scenario names: a project large enough that the server's
//! resident set lands near the reported ~700 MB, held **at steady state**
//! rather than at a single peak. The probe
//!
//! 1. writes the same hermetic corpus `replay_bench` uses at the requested
//!    size (`--modules`, `--files-per-module`), so the two instruments measure
//!    one corpus;
//! 2. warms it the way a session does — `load_reachable` on every source file,
//!    `preload_project`, then a full diagnostic pass over every published file,
//!    which is the working set the caches then hold;
//! 3. repeats `--rounds` times the loop the acceptance clause names:
//!    **edit** one document, run a **jump**-shaped query from it (full
//!    diagnostics over that file *and* a neighbour, so the module graph is
//!    walked), then **close** it again;
//! 4. reads this process's resident set after every round.
//!
//! # Why the reading is `ps`
//!
//! The library's metrics reader answers RSS on Linux only; the macOS reading
//! belongs to the host binary (`crates/hapx/src/lsp/process_memory.rs`, which
//! calls `proc_pidinfo(PROC_PIDTASKINFO).pti_resident_size`). This example must
//! stay hermetic and dependency-free, so it reads the **equivalent** quantity —
//! this process's resident size — through `ps -o rss= -p <pid>`, exactly as
//! `zed_e2e_bench` samples its server. It is not the host's `proc_pidinfo`
//! call: it is the same resident-set number reached without an FFI dependency
//! or a libc addition, one subprocess per round, and it is part of the
//! measurement window. Stated here rather than hidden.
//!
//! # Output and verdict
//!
//! ```text
//! round=10 rss_bytes=... heap_live_bytes=...
//! phase=steady_rss rounds=100 first_median_bytes=... max_rss_bytes=... steady_rss_bytes=... growth_permille=... edit_ms=...
//! ```
//!
//! `steady_rss_bytes` is the median of the last ten rounds; `growth_permille`
//! compares it with the median of the first ten. The acceptance clause is "no
//! continuous growth after 100 edit/jump/close rounds", so a probe that
//! reported growth and exited 0 would be evidence of nothing: the process exits
//! non-zero when growth exceeds 5%.
//!
//! Every number is printed, never asserted as a budget: this is a measurement
//! instrument, and the threshold it enforces is the *shape* of the series
//! (flat), not an absolute number.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::replay::{self, Corpus, CorpusSpec};

/// The growth allowance: steady state may be up to 5% above the first rounds,
/// which absorbs page-cache and allocator noise without admitting a leak.
const GROWTH_PERMILLE: i64 = 50;

struct Options {
    spec: CorpusSpec,
    rounds: usize,
}

fn parse_options() -> Result<Options, String> {
    let mut options = Options {
        spec: CorpusSpec {
            modules: 8,
            files_per_module: 512,
            damaged: CorpusSpec::DEFAULT.damaged,
        },
        rounds: 100,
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
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if !options.spec.is_valid() {
        return Err("the corpus spec needs two editable files".to_string());
    }
    Ok(options)
}

/// This process's resident set size, through `ps` (see the module docs).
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

fn median(values: &[u64]) -> u64 {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

fn main() {
    let options = match parse_options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };

    let corpus = Corpus::generate(options.spec);
    let summary = corpus.summary();
    println!(
        "info corpus_files={} corpus_damaged={} corpus_source_bytes={} rounds={}",
        summary.files, summary.damaged, summary.source_bytes, options.rounds
    );

    let tempdir = tempfile::TempDir::new().expect("create a temporary project directory");
    let root: PathBuf = tempdir.path().to_path_buf();
    corpus.write(&root).expect("write the synthetic project");
    let project = Arc::new(ProjectModel::discover(&root).expect("discover the synthetic project"));
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));

    // Warm the working set: the whole project, then one full diagnostic pass
    // over every file with text, which is what the caches retain afterwards.
    let seeds = corpus.source_files(&root);
    let load = host.load_reachable(&seeds);
    let preload = host.preload_project();
    println!(
        "phase=warm files={} dirs={} preload_files={} provider_reads={}",
        load.files,
        load.dirs,
        preload.report.files,
        host.snapshot().provider_reads()
    );
    let warm = host.snapshot();
    let files = replay::published_files(&warm).len();
    let diagnose_started = Instant::now();
    let all = replay::diagnose_all(&warm, CheckProfile::Full);
    let diagnostics: usize = all.iter().map(|(_, found)| found.len()).sum();
    drop(warm);
    println!(
        "phase=warm_diagnostics files={files} diagnostics={diagnostics} ms={}",
        diagnose_started.elapsed().as_millis()
    );

    // The two files the loop touches: one edits, one is the neighbour the jump
    // reads.
    let target = corpus.single_char_target();
    let neighbour = corpus.body_only_target();
    let target_path = corpus.source_path(&root, target.0, target.1);
    let neighbour_path = corpus.source_path(&root, neighbour.0, neighbour.1);
    let target_uri = path_to_uri(&target_path);
    let before = host.snapshot();
    let target_id = before
        .file_id_for_path(&target_path)
        .expect("the edited file is a published input");
    let neighbour_id = before
        .file_id_for_path(&neighbour_path)
        .expect("the neighbour is a published input");
    let text = before.text(target_id).expect("the edited file has text");
    drop(before);

    let mut samples: Vec<u64> = Vec::new();
    let mut edit_total = std::time::Duration::ZERO;
    for round in 0..options.rounds {
        let version = 2 + round as i32;
        host.open_document(Document::from_path(
            target_uri.clone(),
            &target_path,
            1,
            text.to_string(),
        ));
        // A whole-document change: the client's buffer after a keystroke. Every
        // round appends a fresh comment so each edit is a new text generation,
        // which is what makes a leak per round visible in the series.
        let change = lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: format!("{text}// steady {round}\n"),
        };
        let started = Instant::now();
        host.change(&target_uri, version, &[change])
            .expect("the document is open");
        let snapshot = host.snapshot();
        assert!(
            snapshot.text(target_id).is_some(),
            "round {round}: the edited document must have text"
        );
        let _edited = check_diagnostics(&snapshot, target_id, CheckProfile::Full);
        let _jumped = check_diagnostics(&snapshot, neighbour_id, CheckProfile::Full);
        drop(snapshot);
        host.close(&target_uri);
        edit_total += started.elapsed();

        let rss = rss_bytes().expect("this process's resident size");
        samples.push(rss);
        println!("round={} rss_bytes={rss}", round + 1);
    }

    let ten = 10.min(samples.len());
    let first = median(&samples[..ten]);
    let last = median(&samples[samples.len() - ten..]);
    let max = *samples.iter().max().expect("at least one sample");
    let growth = if first == 0 {
        0
    } else {
        ((last as i64 - first as i64) * 1000) / first as i64
    };
    println!(
        "phase=steady_rss rounds={} first_median_bytes={first} max_rss_bytes={max} \
         steady_rss_bytes={last} growth_permille={growth} edit_ms={}",
        samples.len(),
        edit_total.as_millis()
    );

    if growth > GROWTH_PERMILLE {
        eprintln!(
            "contract_violation steady state grew {growth} permille over {ten} rounds \
             ({first} -> {last} bytes)"
        );
        std::process::exit(1);
    }
    println!("contract status=flat growth_allowance_permille={GROWTH_PERMILLE}");
}
