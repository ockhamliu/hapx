//! The `hapx check --watch` incremental-round observation.
//!
//! ```text
//! cargo run -p arkts-lsp --release --example check_watch_bench
//! cargo run -p arkts-lsp --release --example check_watch_bench -- --samples 50
//! ```
//!
//! One hermetic 202-target project with a synthetic SDK (declaration files and
//! `sdk-pkg.json`), one `CheckWorkspace`, and five cells:
//!
//! * `cold-initial` — a freshly opened workspace's construction and first round,
//!   one sample per fresh host (discovery, **SDK scan/declaration parse** and the
//!   full project load are inside the timed region);
//! * `ordinary-body-edit` — an edit of the one module every other target reads:
//!   the batch publishes only its own reads and 200 of 202 targets are carried;
//! * `structural-create` — a created target, which forces the project-level
//!   rebuild (publish, re-enumerate, reload);
//! * `overflow-recovery` — a batch whose bounded channel dropped events, which
//!   forces the same rescan;
//! * `environment-rebuild` — a changed SDK declaration: the old workspace
//!   classifies the event as `rebuild-environment`, and the replacement
//!   workspace re-scans the SDK. This is the cell that proves an SDK content
//!   change is what makes the scan happen again.
//!
//! Per sample the example prints the round's elapsed time and the numbers the
//! workspace already exposes: batch and enumeration provider reads, carried
//! targets, targets, the caches' accounted bytes, released groups, joined
//! workers, and the SDK work counters ([`SdkWork`]: scans, indexed package and
//! declaration counts, parsed ambient files and indexed ambient names). The
//! summary line per cell is the median, with min/max for the time.
//!
//! The SDK assertions are deterministic: a cold round scans once and parses
//! declaration files, an incremental round does neither, and the environment
//! rebuild scans exactly once more after the bytes change. **The timings are
//! not an SLO**: they are the manual half of the evidence in
//! `docs/verification.md#check-watch-rounds`, and the rest of the deterministic
//! assertions live in `check::workspace`'s tests.
//!
//! The corpus and cells are fixed, the binary identity is the line this
//! example prints, and the output is what the table in the document records —
//! so the table can be regenerated instead of trusted.

use std::time::{Duration, Instant};

use arkts_lsp::analysis::host::{WatchedChange, WatchedChangeKind};
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::check::workspace::{ChangeBatch, CheckWorkspace, CheckWorkspaceConfig};
use arkts_lsp::check::{CancelToken, EnvironmentIdentity, SdkWork};
use arkts_lsp_test_support::check_watch_corpus::{
    BROKEN_BODY, CLEAN_BODY, CheckWatchCorpus, SDK_API_VERSION, TARGETS,
};

/// Cold rounds sampled by default: each opens a new host.
const COLD_SAMPLES: usize = 3;
/// Ordinary edits sampled by default.
const ORDINARY_SAMPLES: usize = 20;
/// Structural rebuilds sampled by default.
const STRUCTURAL_SAMPLES: usize = 3;
/// Overflow recoveries sampled by default.
const OVERFLOW_SAMPLES: usize = 3;
/// Environment rebuilds sampled by default.
const ENVIRONMENT_SAMPLES: usize = 3;

fn main() {
    let override_samples = samples_from_args();
    let cold_samples = override_samples.unwrap_or(COLD_SAMPLES);
    let ordinary_samples = override_samples.unwrap_or(ORDINARY_SAMPLES);
    let structural_samples = override_samples.unwrap_or(STRUCTURAL_SAMPLES);
    let overflow_samples = override_samples.unwrap_or(OVERFLOW_SAMPLES);
    let environment_samples = override_samples.unwrap_or(ENVIRONMENT_SAMPLES);
    let fixture = CheckWatchCorpus::new();
    let mut identity = vec![
        format!(
            "profile={}",
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
        ),
        format!("targets={}", fixture.targets()),
        format!("sdk=@ohos.fixture api={SDK_API_VERSION}"),
        format!(
            "cores={}",
            std::thread::available_parallelism().map_or(0, |cores| cores.get())
        ),
        format!(
            "samples={cold_samples}/{ordinary_samples}/{structural_samples}/{overflow_samples}/{environment_samples} (cold/ordinary/structural/overflow/environment)"
        ),
    ];
    identity.push(format!(
        "exe={}",
        std::env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "unknown".to_owned())
    ));
    println!("identity {}", identity.join(" "));

    // Cold: every sample starts from a new host, so its caches are empty and
    // its construction (discovery, SDK scan and declaration parse) is timed.
    let mut cold = Cell::default();
    for _ in 0..cold_samples {
        let started = Instant::now();
        let mut workspace =
            CheckWorkspace::open(config(&fixture), CancelToken::new()).expect("the fixture opens");
        let work = workspace.sdk_work();
        assert_eq!(work.scans, 1, "a cold round constructs exactly one host");
        assert!(
            work.ambient_parsed > 0,
            "the cold corpus parses SDK declarations: {work:?}"
        );
        let round = workspace.run();
        let elapsed = started.elapsed();
        assert!(round.report.is_complete(), "the cold round is complete");
        cold.push(
            &workspace,
            round.report.targets(),
            round.batch_provider_reads(),
            elapsed,
            work.scans,
            work.ambient_parsed,
        );
    }
    cold.print("cold-initial");

    // One host for the remaining cells: this is the reuse the observation is
    // about, and every cell starts with a warm workspace.
    let mut workspace =
        CheckWorkspace::open(config(&fixture), CancelToken::new()).expect("the fixture opens");
    assert!(workspace.run().report.is_complete());

    let mut ordinary = Cell::default();
    for round in 0..ordinary_samples {
        fixture.write_index(if round % 2 == 0 {
            BROKEN_BODY
        } else {
            CLEAN_BODY
        });
        let batch = ChangeBatch::new(vec![changed(&fixture.index())], false, false);
        let before = workspace.sdk_work();
        let started = Instant::now();
        let outcome = workspace.run_changes(&batch);
        let elapsed = started.elapsed();
        let after = workspace.sdk_work();
        assert_eq!(outcome.report.targets(), fixture.targets());
        assert_eq!(
            after.scans, before.scans,
            "an ordinary edit must not scan the SDK"
        );
        assert_eq!(
            after.ambient_parsed, before.ambient_parsed,
            "an ordinary edit must not re-parse SDK declarations"
        );
        ordinary.push(
            &workspace,
            outcome.report.targets(),
            outcome.batch_provider_reads(),
            elapsed,
            after.scans - before.scans,
            after.ambient_parsed - before.ambient_parsed,
        );
    }
    ordinary.print("ordinary-body-edit");

    let mut structural = Cell::default();
    for round in 0..structural_samples {
        let added = fixture
            .root()
            .join(format!("entry/src/main/ets/pages/Added{round}.ets"));
        std::fs::write(&added, "export const added = 1;\n").expect("write the new target");
        let batch = ChangeBatch::new(vec![created(&added)], false, false);
        let before = workspace.sdk_work();
        let started = Instant::now();
        let outcome = workspace.run_changes(&batch);
        let elapsed = started.elapsed();
        let after = workspace.sdk_work();
        assert_eq!(outcome.report.targets(), TARGETS + 1);
        assert_eq!(
            after.scans, before.scans,
            "a project rebuild reuses the SDK model"
        );
        structural.push(
            &workspace,
            outcome.report.targets(),
            outcome.batch_provider_reads(),
            elapsed,
            after.scans - before.scans,
            after.ambient_parsed - before.ambient_parsed,
        );
        std::fs::remove_file(&added).expect("remove the created target");
        let deleted = ChangeBatch::new(vec![deleted(&added)], false, false);
        let round = workspace.run_changes(&deleted);
        assert_eq!(round.report.targets(), TARGETS);
    }
    structural.print("structural-create");

    let mut overflow = Cell::default();
    for round in 0..overflow_samples {
        fixture.write_index(&format!("export const value: number = {};\n", round + 2));
        let batch = ChangeBatch::new(vec![changed(&fixture.index())], true, false);
        let before = workspace.sdk_work();
        let started = Instant::now();
        let outcome = workspace.run_changes(&batch);
        let elapsed = started.elapsed();
        let after = workspace.sdk_work();
        assert_eq!(outcome.report.targets(), TARGETS);
        assert_eq!(
            after.scans, before.scans,
            "an overflow recovery reuses the SDK model"
        );
        overflow.push(
            &workspace,
            outcome.report.targets(),
            outcome.batch_provider_reads(),
            elapsed,
            after.scans - before.scans,
            after.ambient_parsed - before.ambient_parsed,
        );
    }
    overflow.print("overflow-recovery");

    let mut environment = Cell::default();
    for round in 0..environment_samples {
        let previous = workspace.config().environment.sdk.clone();
        // Alternate the declaration's bytes, so every sample is a real content
        // change rather than a rewrite of what the held host already scanned.
        fixture.write_sdk_declaration(&format!(
            "export interface FixtureSdk {{\n  readonly name: {};\n}}\n\
             export declare function fixtureName(): {};\n",
            if round % 2 == 0 { "number" } else { "string" },
            if round % 2 == 0 { "number" } else { "string" },
        ));
        let batch = ChangeBatch::new(vec![changed(&fixture.sdk_declaration_file())], false, false);
        assert_eq!(
            workspace.classify(&batch),
            arkts_lsp::check::Invalidation::RebuildEnvironment,
            "an event below the SDK root is an environment change"
        );
        let started = Instant::now();
        let mut rebuilt = CheckWorkspace::open(config(&fixture), CancelToken::new())
            .expect("the changed corpus opens");
        let work = rebuilt.sdk_work();
        assert_eq!(work.scans, 1, "the replacement host scans the SDK once");
        assert!(
            work.ambient_parsed > 0,
            "the replacement host parses the SDK declarations: {work:?}"
        );
        assert_ne!(
            rebuilt.config().environment.sdk,
            previous,
            "the changed bytes are a new environment identity"
        );
        let outcome = rebuilt.run();
        let elapsed = started.elapsed();
        assert!(outcome.report.is_complete());
        assert_eq!(outcome.report.targets(), TARGETS);
        environment.push(
            &rebuilt,
            outcome.report.targets(),
            outcome.batch_provider_reads(),
            elapsed,
            work.scans,
            work.ambient_parsed,
        );
        workspace = rebuilt;
    }
    environment.print("environment-rebuild");
}

/// The `--samples N` override, when the caller supplied one.
fn samples_from_args() -> Option<usize> {
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        if argument == "--samples"
            && let Some(value) = args.next()
            && let Ok(parsed) = value.parse::<usize>()
            && parsed > 0
        {
            return Some(parsed);
        }
    }
    None
}

/// The analysis configuration over the fixture's current tree.
fn config(fixture: &CheckWatchCorpus) -> CheckWorkspaceConfig {
    CheckWorkspaceConfig {
        project_root: fixture.root(),
        sdk_root: fixture.sdk_root(),
        schema_root: None,
        analysis_modules: vec!["entry".to_string()],
        parallelism: None,
        budget: LoadBudget::default(),
        selection_files: Vec::new(),
        environment: EnvironmentIdentity::default(),
        language_mode: None,
    }
}

fn changed(path: &std::path::Path) -> WatchedChange {
    WatchedChange::new(path, WatchedChangeKind::Changed)
}

fn created(path: &std::path::Path) -> WatchedChange {
    WatchedChange::new(path, WatchedChangeKind::Created)
}

fn deleted(path: &std::path::Path) -> WatchedChange {
    WatchedChange::new(path, WatchedChangeKind::Deleted)
}

#[derive(Default)]
struct Cell {
    samples: Vec<Duration>,
    batch_reads: Vec<usize>,
    enumeration_reads: Vec<usize>,
    carried: Vec<usize>,
    targets: Vec<usize>,
    parse_bytes: Vec<usize>,
    semantic_bytes: Vec<usize>,
    memo_bytes: Vec<usize>,
    released_groups: Vec<usize>,
    joined_workers: Vec<usize>,
    sdk_scans: Vec<usize>,
    sdk_packages: Vec<usize>,
    sdk_declaration_files: Vec<usize>,
    sdk_declaration_parses: Vec<usize>,
    sdk_ambient_names: Vec<usize>,
}

impl Cell {
    fn push(
        &mut self,
        workspace: &CheckWorkspace,
        targets: usize,
        batch_reads: usize,
        elapsed: Duration,
        sdk_scans: usize,
        sdk_parses: usize,
    ) {
        let work: SdkWork = workspace.sdk_work();
        self.samples.push(elapsed);
        self.batch_reads.push(batch_reads);
        self.enumeration_reads.push(
            workspace
                .session()
                .load_report()
                .map_or(0, |report| report.provider_reads()),
        );
        self.carried.push(workspace.session().reused_targets());
        self.targets.push(targets);
        let snapshot = workspace.session().snapshot();
        self.parse_bytes
            .push(snapshot.parse_cache().stats().accounted_bytes);
        self.semantic_bytes
            .push(snapshot.semantic_cache().stats().resident_bytes);
        self.memo_bytes
            .push(snapshot.inference_memo().stats().retained_bytes);
        self.released_groups
            .push(workspace.session().released_groups());
        self.joined_workers
            .push(workspace.session().joined_workers());
        self.sdk_scans.push(sdk_scans);
        self.sdk_packages.push(work.packages);
        self.sdk_declaration_files.push(work.declaration_files);
        self.sdk_declaration_parses.push(sdk_parses);
        self.sdk_ambient_names.push(work.ambient_names);
    }

    fn print(&self, cell: &str) {
        let mut times = self.samples.clone();
        times.sort();
        let min = times.first().copied().unwrap_or_default();
        let median = times.get(times.len() / 2).copied().unwrap_or_default();
        let max = times.last().copied().unwrap_or_default();
        println!(
            "cell={cell} n={} elapsed_ms_min={:.3} elapsed_ms_median={:.3} elapsed_ms_max={:.3} \
             batch_reads={} enumeration_reads={} carried={} targets={} parse_bytes={} \
             semantic_bytes={} memo_bytes={} released_groups={} joined_workers={} \
             sdk_scans={} sdk_packages={} sdk_declaration_files={} sdk_declaration_parses={} \
             sdk_ambient_names={}",
            self.samples.len(),
            min.as_secs_f64() * 1000.0,
            median.as_secs_f64() * 1000.0,
            max.as_secs_f64() * 1000.0,
            median_of(&self.batch_reads),
            median_of(&self.enumeration_reads),
            median_of(&self.carried),
            median_of(&self.targets),
            median_of(&self.parse_bytes),
            median_of(&self.semantic_bytes),
            median_of(&self.memo_bytes),
            median_of(&self.released_groups),
            median_of(&self.joined_workers),
            median_of(&self.sdk_scans),
            median_of(&self.sdk_packages),
            median_of(&self.sdk_declaration_files),
            median_of(&self.sdk_declaration_parses),
            median_of(&self.sdk_ambient_names),
        );
    }
}

fn median_of(values: &[usize]) -> usize {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted.get(sorted.len() / 2).copied().unwrap_or_default()
}
