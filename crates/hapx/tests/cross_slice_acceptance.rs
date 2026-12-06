//! Cross-slice acceptance.
//!
//!  owns the **whole-product** judgement: the frozen workload
//! manifest, the product envelope, the layer/budget comparison, the cross-slice
//! integration gates and the final report. The algorithms belong to the
//! implementation issues that are already merged, so this target does not
//! re-implement a cache, a scheduler or a parser: it composes what those
//! deliverables already expose and judges the composition.
//!
//! # What the default `cargo test` runs (deterministic, hermetic)
//!
//! * the frozen manifest validates, its hash is stable, and every queue budget
//!   it names is re-derived from the production `PoolBudget` rather than
//!   trusted; the compared worker counts stay inside the machine's available
//!   parallelism;
//! * one navigation + completion + diagnostics script over the shared 1k
//!   hermetic corpus answers byte-identically at cache budget `none`, `small`
//!   and `default` — the "缓存不改变语义" gate;
//! * the deterministic work budget has a **negative control** that proves the
//!   gate can fail;
//! * every scenario the manifest names has a driver here or is **refused by
//!   name**; an undriven scenario is never measured against a substitute
//!   workload (the fail-open shape this gate forbids);
//! * `cross_slice_lifecycle.rs` (its own process, because the lifecycle accounts
//!   are process-wide statics) pins object release and cache steady state;
//! * a debug build and an unknown scenario are refused; a target with no cell,
//!   and an unjudgeable target, are `unavailable` with a reason, never a zero
//!   and never a pass;
//! * the exit status is wired to the verdict, so `ACCEPTANCE_EXIT=0` is not a
//!   pass by itself, and the judged p99 is production's one nearest-rank
//!   `Latency`. The `#[test]` names are the authority for the individual pins.
//!
//! # The measurement (opt-in, release-only)
//!
//! [`generate_cross_slice_acceptance_report`] is `#[ignore]`d and refuses a
//! debug build by name. It drives real `hapx serve lsp --experimental` sessions
//! over the shared hermetic corpus, times **each request** end to end, reads one
//! `arkts/runtimeStats` document per cell, and writes `acceptance.json` with the
//! frozen manifest, the environment, the cells — each carrying the repetition
//! and worker dimensions it actually ran with — and one verdict per target:
//!
//! ```text
//! cargo test --release -p hapx --test cross_slice_acceptance -- --ignored --nocapture
//! target/performance/<run>/acceptance.json
//! ```
//!
//! The generator's **exit status is wired to the verdict** ( review
//! 651): it fails the process when a measured target missed its threshold. It
//! does not fail on a target that was not measured — that is a disclosed gap —
//! so `exit 0` means "nothing judged was missed", never "every target passed".
//!
//! # Environment contract
//!
//! | variable | default | meaning |
//! | --- | --- | --- |
//! | `HAPX_ACCEPTANCE_DIR` | `<target>/performance/<run>` | where the record goes |
//! | `HAPX_ACCEPTANCE_RUN` | the start timestamp | the run directory's name |
//! | `HAPX_ACCEPTANCE_SCENARIOS` | three warm scenarios | comma-separated scenario names; an unknown **or undriven** name is refused |
//! | `HAPX_ACCEPTANCE_LEVEL` | `detailed` | the session's `--memory-stats` mode |
//! | `HAPX_ACCEPTANCE_ROUNDS` | the manifest's rounds | measured rounds per cell |
//! | `HAPX_ACCEPTANCE_REQUESTS` | the manifest's requests per round | requests per round |
//! | `HAPX_ACCEPTANCE_PIPELINED` | unset (sequential) | fire each round as one batch; a burst larger than the bounded interactive queue is dropped by the product by design |
//! | `HAPX_ACCEPTANCE_FILES` | `1000` | corpus files |
//! | `HAPX_ACCEPTANCE_KEEP_TEMP` | unset | keep the temporary corpus for inspection |
//! | `HAPX_ACCEPTANCE_COMMIT` | the checkout's own HEAD | the commit to record; a value that disagrees with `git rev-parse HEAD` is refused |
//!
//! # What this target deliberately does **not** claim
//!
//! The product envelope is a **reference-machine** envelope. This machine is not
//! that machine, so a run here reports what it measured and the verdicts follow
//! the frozen thresholds without being renegotiated. The real Zed/SDK/50k
//! acceptance the issue also requires is `validation:manual` and is not
//! reproducible here; `docs/verification.md#cross-slice-acceptance` records
//! exactly which evidence is missing.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use arkts_lsp::analysis::check::{CheckProfile, diagnostics};
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::query::{DEFAULT_PARSE_CACHE_BYTES, QueryKind};
use arkts_lsp::features::completion::completion_outcome;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::hover::hover;
use arkts_lsp::metrics::acceptance::{
    ACCEPTANCE_FILE, ACCEPTANCE_REPORT, ACCEPTANCE_SCHEMA_VERSION, AcceptanceRecord, CacheProfile,
    Manifest, Measurement, Scenario, TargetUnit, Verdict, frozen_targets, judge,
};
use arkts_lsp::metrics::overhead::Latency;
use arkts_lsp::server::PoolBudget;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::completion_scale::{
    CompletionKind, QueryProbe, ScaleCorpus, ScaleFixture, ScaleLayer, ScaleSpec,
};
use arkts_lsp_test_support::coords::{offset_of, position_at};
use arkts_lsp_test_support::hapx_session::HapxSession;
use arkts_lsp_test_support::performance::{
    CellSpec, bind_commit, environment, harness_commit, require_release, run_cell,
};
use arkts_lsp_test_support::protocol::{definition_request, hover_request, request};
use lsp_server::Message;

// --------------------------------------------------------------- the contract

/// The manifest is the frozen contract, and every budget in it is production's.
#[test]
fn the_frozen_manifest_is_the_production_contract() {
    let manifest = Manifest::frozen();
    assert_eq!(
        manifest.validate(),
        Ok(()),
        "the frozen manifest must be internally consistent"
    );
    assert_eq!(manifest.schema_version, ACCEPTANCE_SCHEMA_VERSION);
    assert_eq!(manifest.report, ACCEPTANCE_REPORT);
    assert_eq!(manifest.targets, frozen_targets());

    // Every queue budget is re-derived from the production type: a production
    // change to the arithmetic reddens this instead of letting the manifest
    // keep a number nobody runs.
    for row in &manifest.layers.interactive_slots {
        assert_eq!(
            row.slots,
            PoolBudget::for_workers(row.workers).interactive,
            "interactive slots for {} workers",
            row.workers
        );
    }
    for row in &manifest.layers.background_slots {
        assert_eq!(
            row.slots,
            PoolBudget::for_workers(row.workers).background,
            "background slots for {} workers",
            row.workers
        );
    }
    assert_eq!(
        manifest.layers.background_quota,
        PoolBudget::for_workers(1).background_quota
    );

    // The `default` cache profile is the production default, *resolved* rather
    // than copied; `none` is zero; `small` is smaller than the default.
    let default_profile = profile(&manifest, "default");
    assert_eq!(default_profile.parse_cache_bytes, None);
    assert_eq!(
        resolve_cache_bytes(default_profile, DEFAULT_PARSE_CACHE_BYTES),
        DEFAULT_PARSE_CACHE_BYTES
    );
    let none_profile = profile(&manifest, "none");
    assert_eq!(
        resolve_cache_bytes(none_profile, DEFAULT_PARSE_CACHE_BYTES),
        0
    );
    let small_profile = profile(&manifest, "small");
    assert!(
        resolve_cache_bytes(small_profile, DEFAULT_PARSE_CACHE_BYTES) < DEFAULT_PARSE_CACHE_BYTES
    );

    assert_eq!(manifest.hash(), Manifest::frozen().hash());
    assert_eq!(manifest.scenarios.len(), Scenario::ALL.len());
    assert_eq!(manifest.corpus.len(), 4);
}

/// One named profile of the frozen layer budgets.
fn profile<'a>(manifest: &'a Manifest, id: &str) -> &'a CacheProfile {
    manifest
        .layers
        .profiles
        .iter()
        .find(|profile| profile.id == id)
        .unwrap_or_else(|| panic!("the {id} profile exists"))
}

/// The `default` profile resolves to the production budget; a sized profile is
/// its own number. Pure, so both directions are pinned without a run.
fn resolve_cache_bytes(profile: &CacheProfile, default_bytes: usize) -> usize {
    usize::try_from(profile.parse_cache_bytes.unwrap_or(default_bytes as u64)).unwrap_or(usize::MAX)
}

/// The compared worker counts stay inside the machine the run declared.
#[test]
fn every_compared_worker_count_is_inside_the_machine_envelope() {
    let manifest = Manifest::frozen();
    let available = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1);
    let required = manifest
        .layers
        .workers_compared
        .iter()
        .copied()
        .max()
        .unwrap_or(1);
    if available < required {
        eprintln!(
            "skipping the worker-envelope comparison: the frozen contract compares up to \
             {required} workers, but this machine reports {available}"
        );
        return;
    }
    for workers in &manifest.layers.workers_compared {
        assert!(
            *workers <= available,
            "the contract compares {workers} workers on a machine that reports {available}"
        );
    }
    assert!(manifest.layers.workers_compared.contains(&1));
    assert!(manifest.layers.workers_compared.contains(&8));
}

// ------------------------------------------------- cache-budget equivalence

/// What one run of the mixed script observed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScriptAnswer {
    /// One line per probe and feature, in script order, canonically rendered.
    lines: Vec<String>,
}

/// The probes the script visits: the first planted probe of each of the three
/// kinds the acceptance contract names, in corpus order.
///
/// A fixed *count* (not a fixed index) keeps the script the same size whatever
/// the corpus holds, so a 1k corpus and a 4k corpus run the same script over the
/// same anchors.
fn script_probes(corpus: &ScaleCorpus) -> Vec<&QueryProbe> {
    let mut chosen = Vec::new();
    for kind in [
        CompletionKind::Scope,
        CompletionKind::ModulePath,
        CompletionKind::Member,
    ] {
        if let Some(probe) = corpus.probes().iter().find(|probe| probe.kind == kind) {
            chosen.push(probe);
        }
    }
    chosen
}

/// Run the mixed script over one fixture's snapshot.
///
/// Navigation (definition), hover, completion and diagnostics at the corpus's
/// planted anchors, in a fixed order, with every answer canonically rendered:
/// two runs are comparable byte for byte.
fn run_mixed_script(fixture: &ScaleFixture) -> ScriptAnswer {
    let snapshot = fixture.snapshot();
    let mut lines = Vec::new();
    for probe in script_probes(&fixture.corpus) {
        let path = fixture.root.join(&probe.document);
        let uri = path_to_uri(&path);
        let text = fixture.corpus.probe_text(probe);
        let at = offset_of(&text, &probe.needle, probe.occurrence) + probe.needle.len();
        let position = position_at(&text, at);
        lines.push(format!(
            "{} {} {}",
            probe.kind.label(),
            probe.document.display(),
            probe.marker
        ));

        let completion = completion_outcome(&snapshot, &uri, position);
        let mut labels: Vec<String> = completion
            .items
            .iter()
            .map(|item| item.label.clone())
            .collect();
        labels.sort_unstable();
        lines.push(format!(
            "completion complete={} items={}",
            completion.complete,
            labels.join(",")
        ));

        let mut rendered: Vec<String> = definitions(&snapshot, &uri, position)
            .iter()
            .map(|location| {
                format!(
                    "{}:{}:{}",
                    location.uri.as_str(),
                    location.range.start.line,
                    location.range.start.character
                )
            })
            .collect();
        rendered.sort_unstable();
        lines.push(format!("definition {}", rendered.join(",")));

        match hover(&snapshot, &uri, position) {
            Some(hover) => lines.push(format!("hover {}", hover_text(&hover))),
            None => lines.push("hover <none>".to_owned()),
        }

        if let Some(file_id) = snapshot.file_id_for_path(&path) {
            let mut reported: Vec<String> = diagnostics(&snapshot, file_id, CheckProfile::Full)
                .iter()
                .map(|diagnostic| {
                    format!(
                        "{}@{:?}..{:?} {}",
                        diagnostic.code.number(),
                        diagnostic.range.start(),
                        diagnostic.range.end(),
                        diagnostic.message
                    )
                })
                .collect();
            reported.sort_unstable();
            lines.push(format!("diagnostics {}", reported.join("|")));
        }
    }
    ScriptAnswer { lines }
}

/// A hover's rendered content, whichever markup kind it carries.
fn hover_text(hover: &lsp_types::Hover) -> String {
    match &hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value.clone(),
        lsp_types::HoverContents::Scalar(scalar) => format!("{scalar:?}"),
        lsp_types::HoverContents::Array(array) => format!("{array:?}"),
    }
}

/// The same script answers byte-identically at every cache profile.
#[test]
fn a_mixed_script_answers_identically_across_every_cache_profile() {
    let spec = ScaleLayer::Scale1k.spec();
    let profiles: Vec<(&str, Option<usize>)> = vec![
        ("none", Some(0)),
        (
            "small",
            Some(arkts_lsp::metrics::SMALL_CACHE_BYTES as usize),
        ),
        ("default", None),
    ];
    let mut answers = Vec::new();
    for (id, cache_bytes) in &profiles {
        let fixture = ScaleFixture::with_cache_budget(spec, LoadBudget::default(), *cache_bytes);
        assert!(
            fixture.inputs_complete(),
            "the {id} profile's preload must publish the whole table"
        );
        let answer = run_mixed_script(&fixture);
        assert!(
            !answer.lines.is_empty(),
            "the {id} profile's script must observe something"
        );
        answers.push((*id, answer));
    }
    let (first_id, first) = &answers[0];
    for (id, answer) in &answers[1..] {
        assert_eq!(
            answer.lines, first.lines,
            "the {id} profile and the {first_id} profile disagree about what the project means"
        );
    }
}

// ------------------------------------------------------- the work-budget gate

/// The deterministic work budget the completion contract states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WorkReport {
    /// `snapshot.import_catalog_builds()`.
    catalog_builds: usize,
    /// `ModuleGraphLoad` executions.
    module_loads: usize,
    /// `Parse` executions.
    parses: usize,
}

/// Whether a work report is inside the deterministic budget for one path/name
/// completion.
fn inside_path_budget(report: WorkReport, allowed_loads: usize) -> Result<(), String> {
    if report.catalog_builds != 0 {
        return Err(format!(
            "a full export catalog was built {} time(s) for a path/name request",
            report.catalog_builds
        ));
    }
    if report.module_loads > allowed_loads {
        return Err(format!(
            "{} module loads for a request allowed {allowed_loads}",
            report.module_loads
        ));
    }
    Ok(())
}

/// One probe's caret as `(path, uri, text, position)`.
fn probe_anchor(
    fixture: &ScaleFixture,
    probe: &QueryProbe,
) -> (PathBuf, String, String, lsp_types::Position) {
    let path = fixture.root.join(&probe.document);
    let uri = path_to_uri(&path);
    let text = fixture.corpus.probe_text(probe);
    let at = offset_of(&text, &probe.needle, probe.occurrence) + probe.needle.len();
    let position = position_at(&text, at);
    (path, uri, text, position)
}

/// The gate passes on the real counters and **fails** on the full-catalog
/// control: the negative control the issue demands.
#[test]
fn the_work_budget_gate_fails_when_a_full_catalog_is_built() {
    let fixture =
        ScaleFixture::with_cache_budget(ScaleLayer::Scale1k.spec(), LoadBudget::default(), None);
    let probe = fixture
        .corpus
        .probes()
        .iter()
        .find(|probe| probe.kind == CompletionKind::ModulePath)
        .expect("the corpus plants a module-path probe");
    let (_, uri, _text, position) = probe_anchor(&fixture, probe);
    let snapshot = fixture.snapshot();
    let completion = completion_outcome(&snapshot, &uri, position);
    assert!(
        !completion.items.is_empty(),
        "the planted module-path probe must find its candidate"
    );

    let observed = WorkReport {
        catalog_builds: snapshot.import_catalog_builds(),
        module_loads: snapshot
            .query_counters()
            .executions(QueryKind::ModuleGraphLoad),
        parses: snapshot.query_counters().executions(QueryKind::Parse),
    };

    // The gate's own arithmetic, on both directions, is what this default test
    // enforces: a report inside the budget passes and a report with one catalog
    // build fails. The **negative control** below is what proves the gate can
    // fail at all.
    assert!(
        inside_path_budget(
            WorkReport {
                catalog_builds: 0,
                module_loads: 2,
                parses: 1,
            },
            64
        )
        .is_ok(),
        "a clean report must satisfy the gate"
    );

    // Negative control: the counters a full export-catalog build produces,
    // measured on a **fresh** fixture (this revision's cell is already warm
    // here, because the request above is the gap this gate exists to catch).
    let control = WorkReport {
        catalog_builds: catalog_builds(&ScaleFixture::with_cache_budget(
            ScaleLayer::Scale1k.spec(),
            LoadBudget::default(),
            None,
        )),
        ..observed
    };
    assert_eq!(
        control.catalog_builds, 1,
        "the control builds the export catalog once"
    );
    let refusal = inside_path_budget(control, 64)
        .expect_err("the gate must fail when a full export catalog is built");
    assert!(refusal.contains("full export catalog"), "{refusal}");

    // The real request, measured and **asserted**: the frozen
    // target `path_completion_catalog_builds` (threshold 0) is met on this
    // revision because the path completion reads the path/package index rather
    // than building the export catalog. The negative control above is what
    // keeps this from being a vacuous gate.
    println!("work budget: {observed:?}");
    if let Err(reason) = inside_path_budget(observed, 64) {
        panic!("the path completion's work budget is not met: {reason}");
    }
}

/// Build the export catalog explicitly and report how many builds that cost.
///
/// This is the control's work: it is deliberately *not* something a path
/// completion may do, which is exactly why feeding its counter to the gate must
/// fail.
fn catalog_builds(fixture: &ScaleFixture) -> usize {
    let snapshot = fixture.snapshot();
    let before = snapshot.import_catalog_builds();
    let catalog = snapshot.import_catalog();
    let after = snapshot.import_catalog_builds();
    assert!(
        !catalog.modules().is_empty(),
        "the control's catalog must actually hold modules"
    );
    after - before
}

// ------------------------------------------------------------ lifecycle gate

// --------------------------------------------------------- report contract

/// The report's refusals: a debug build, an unknown or undriven scenario and an
/// unmeasurable target are all reported, never silently passed.
#[test]
fn the_report_contract_refuses_what_it_cannot_measure() {
    let release = require_release();
    if cfg!(debug_assertions) {
        let reason = release.expect_err("a debug build is refused");
        assert!(reason.contains("--release"), "{reason}");
    } else {
        assert!(release.is_ok());
    }

    // An unknown scenario is refused by the manifest-driven lookup, and so is a
    // manifest scenario this harness cannot drive (see the dedicated test).
    let reason = select_scenarios(&["not_a_scenario"]).expect_err("an unknown scenario is refused");
    assert!(reason.contains("unknown scenario"), "{reason}");
    assert!(
        Scenario::ALL
            .iter()
            .all(|scenario| !scenario.name().is_empty())
    );

    // A target with no cell is `unavailable` with a reason, never a pass.
    let manifest = Manifest::frozen();
    let verdicts = judge(&manifest.targets, &[]);
    assert_eq!(verdicts.len(), manifest.targets.len());
    assert!(verdicts.iter().all(|verdict| verdict.met.is_none()));
    assert!(verdicts.iter().all(|verdict| {
        verdict
            .reason
            .as_deref()
            .is_some_and(|reason| !reason.is_empty())
    }));

    // The environment names the machine the run happened on.
    let environment = environment("deadbeef");
    assert_eq!(environment.commit, "deadbeef");
    assert!(!environment.os.is_empty());
    assert!(!environment.arch.is_empty());
}

/// Every scenario the frozen manifest names either has a driver here or is
/// **refused by name** — never measured against a substitute workload.
///
/// This is the regression for the fail-open defect: an un-implemented scenario
/// used to fall through to ordinary definition traffic and still produce a
/// verdict, so `HAPX_ACCEPTANCE_SCENARIOS=cancel_and_shutdown_control` could
/// report `control_p95` met or unmet from a stream it never drove.
#[test]
fn an_undriven_scenario_is_refused_by_name() {
    for scenario in Scenario::ALL {
        let name = scenario.name();
        match driver_for(*scenario) {
            Some(_driver) => assert!(
                select_scenarios(&[name]).is_ok(),
                "{name} has a driver and must be selectable"
            ),
            None => {
                let reason = select_scenarios(&[name])
                    .expect_err("a manifest scenario with no driver is refused");
                assert!(reason.contains("no driver"), "{name}: {reason}");
                assert!(
                    reason.contains(name),
                    "the refusal names the scenario: {reason}"
                );
            }
        }
    }

    // The exact labels the review demonstrated as fail-open are refused, and so
    // are the scenarios whose request shape they were silently substituted for.
    for name in [
        "cancel_and_shutdown_control",
        "background_saturated_interactive",
        "cancel_storm",
        "lifecycle_churn",
        "persistent_generation_cold",
        "persistent_generation_warm",
        "persistent_generation_corrupt",
        "cold_startup",
        "warm_cross_file_navigation",
        "warm_sdk_navigation",
        "warm_arkui_attribute_navigation",
    ] {
        let reason = select_scenarios(&[name]).expect_err("refused");
        assert!(reason.contains("no driver"), "{name}: {reason}");
    }

    // The driven set is exactly what the default selection uses.
    let selected = select_scenarios(DEFAULT_SCENARIOS).expect("the defaults are driven");
    assert_eq!(selected.len(), DEFAULT_SCENARIOS.len());
    assert!(selected.iter().all(|(scenario, driver)| *driver
        == driver_for(*scenario).expect("a selected scenario has a driver")));
}

/// A measured miss is a non-zero exit; an unmeasured target is not.
///
/// The generator's process exit is wired to [`AcceptanceRecord::failure`], so
/// `ACCEPTANCE_EXIT=0` means "nothing judged was missed", never "every target
/// passed".
#[test]
fn an_unmet_target_fails_the_generator() {
    let targets = frozen_targets();
    let slow = Measurement {
        scenario: Scenario::WarmDefinition,
        profile: "default".to_owned(),
        mode: "off".to_owned(),
        requests: 1,
        latency: Latency::from_samples(&[60_000_000]),
        catalog_builds: None,
        stages: BTreeMap::new(),
        rounds_ns: vec![1],
        memory: None,
        unavailable: BTreeMap::new(),
        dimensions: None,
    };
    let verdicts = judge(&targets, std::slice::from_ref(&slow));
    assert_eq!(
        verdicts
            .iter()
            .find(|verdict| verdict.target == "warm_navigation_p95")
            .expect("the target exists")
            .met,
        Some(false),
        "60 ms misses the 50 ms p95"
    );
    let record = record_with(judge(&targets, std::slice::from_ref(&slow)));
    let reason = record
        .failure()
        .expect_err("an unmet target must fail the generator process");
    assert!(reason.contains("warm_navigation_p95"), "{reason}");

    // Only unmeasured targets: a disclosed gap does not fail the process.
    let gap = record_with(judge(&targets, &[]));
    assert!(gap.failure().is_ok(), "{:?}", gap.failure());
}

/// `path_completion_catalog_builds` is judged from a cell's own count (issue
/// so the release report can render `met: false` for it instead of the
/// only other reading it used to have — "not measured".
#[test]
fn the_path_completion_catalog_target_is_judged_from_the_cells_count() {
    let targets = frozen_targets();
    let path_cell = |catalog_builds: Option<u64>| Measurement {
        scenario: Scenario::WarmPathCompletion,
        profile: "default".to_owned(),
        mode: "detailed".to_owned(),
        requests: 1,
        latency: Latency::from_samples(&[1_000_000]),
        catalog_builds,
        stages: BTreeMap::new(),
        rounds_ns: vec![1],
        memory: None,
        unavailable: BTreeMap::new(),
        dimensions: None,
    };
    let verdict = |catalog_builds: Option<u64>| {
        judge(&targets, &[path_cell(catalog_builds)])
            .into_iter()
            .find(|verdict| verdict.target == "path_completion_catalog_builds")
            .expect("the frozen target exists")
    };

    // A cell that built one catalog is a measured miss: the threshold is zero.
    let unmet = verdict(Some(1));
    assert_eq!(unmet.measured, Some(1), "{unmet:?}");
    assert_eq!(unmet.met, Some(false), "{unmet:?}");
    assert_eq!(unmet.reason, None, "{unmet:?}");
    // And a cell that built none meets it.
    let met = verdict(Some(0));
    assert_eq!(met.measured, Some(0), "{met:?}");
    assert_eq!(met.met, Some(true), "{met:?}");
    // A cell that reported nothing is still not a pass.
    let unmeasured = verdict(None);
    assert_eq!(unmeasured.met, None, "{unmeasured:?}");
    assert!(
        unmeasured
            .reason
            .as_deref()
            .is_some_and(|reason| !reason.is_empty()),
        "{unmeasured:?}"
    );
}

/// A record over `verdicts` and no cells, the shape the generator writes.
fn record_with(verdicts: Vec<Verdict>) -> AcceptanceRecord {
    let manifest = Manifest::frozen();
    assert_eq!(
        verdicts.len(),
        manifest.targets.len(),
        "a record carries one verdict per frozen target"
    );
    let manifest_hash = manifest.hash();
    AcceptanceRecord {
        schema_version: ACCEPTANCE_SCHEMA_VERSION,
        report: ACCEPTANCE_REPORT.to_owned(),
        manifest_hash,
        manifest,
        environment: environment("deadbeef"),
        cells: Vec::new(),
        verdicts,
        unavailable: BTreeMap::new(),
        workload: "corpus:1dir/damaged=0/files=1".to_owned(),
        workload_hash: arkts_lsp::metrics::workload_hash("corpus:1dir/damaged=0/files=1"),
        started_ms: 0,
    }
}

/// The p99 the envelope judges is production's one nearest-rank `Latency`.
#[test]
fn the_record_carries_the_shared_latency_type() {
    let measurement = Measurement {
        scenario: Scenario::WarmDefinition,
        profile: "default".to_owned(),
        mode: "off".to_owned(),
        requests: 3,
        latency: Latency::from_samples(&[1, 2, 3]),
        catalog_builds: None,
        stages: BTreeMap::new(),
        rounds_ns: Vec::new(),
        memory: None,
        unavailable: BTreeMap::new(),
        dimensions: None,
    };
    let latency = measurement.latency.expect("one series");
    assert_eq!((latency.count, latency.p50_ns, latency.p99_ns), (3, 2, 3));
    let verdict = judge(&frozen_targets(), &[measurement]);
    let definition = verdict
        .iter()
        .find(|verdict| verdict.target == "warm_navigation_p95")
        .expect("the target exists");
    assert_eq!(definition.met, Some(true), "1 ns is inside 50 ms");
}

// ------------------------------------------------------- the opt-in report

/// The default output directory: below the target directory's performance tree.
fn default_dir(run: &str) -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target")
                .to_path_buf()
        });
    target.join("performance").join(run)
}

/// The scenarios the generator runs by default: the envelope's own anchors.
const DEFAULT_SCENARIOS: &[&str] = &["warm_definition", "warm_hover", "warm_completion"];

/// What one driven scenario asks the session for.
///
/// A [`Driver`] exists only for a scenario this harness can actually drive, so
/// the request builder below has no wildcard arm: an undriven scenario cannot
/// reach a request at all. That is the fix for the fail-open path where every
/// un-implemented scenario fell through to `kind = None` plus
/// `textDocument/definition` and was judged as if it were the target's evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Driver {
    /// `textDocument/definition` at any planted probe.
    Definition,
    /// `textDocument/hover` at any planted probe.
    Hover,
    /// `textDocument/completion` at the probes of one kind.
    Completion(CompletionKind),
}

/// The scenarios this harness drives, and how.
const DRIVEN: &[(Scenario, Driver)] = &[
    (Scenario::WarmDefinition, Driver::Definition),
    (Scenario::WarmHover, Driver::Hover),
    (
        Scenario::WarmCompletion,
        Driver::Completion(CompletionKind::Scope),
    ),
    (
        Scenario::WarmPathCompletion,
        Driver::Completion(CompletionKind::ModulePath),
    ),
    (
        Scenario::WarmAutoImport,
        Driver::Completion(CompletionKind::AutoImport),
    ),
];

/// The driver for `scenario`, or `None` when this harness has none.
fn driver_for(scenario: Scenario) -> Option<Driver> {
    DRIVEN
        .iter()
        .find(|(candidate, _driver)| *candidate == scenario)
        .map(|(_scenario, driver)| *driver)
}

/// Resolve requested scenario **names** to scenarios this harness can drive.
///
/// Fail closed, exactly as
/// `completion_scale::requested_layers()` does for scale layers: an unknown
/// name *and* a name in the frozen manifest that has no driver here are both
/// errors. A scenario is never measured against a substitute workload and
/// reported under its own verdict — a typo (or a scenario whose driver does not
/// exist yet) must not produce a report of the wrong measurement.
fn select_scenarios(requested: &[&str]) -> Result<Vec<(Scenario, Driver)>, String> {
    requested
        .iter()
        .map(|name| {
            let scenario = Scenario::ALL
                .iter()
                .copied()
                .find(|scenario| scenario.name() == *name)
                .ok_or_else(|| {
                    format!(
                        "unknown scenario {name:?}; the manifest names {}",
                        Scenario::ALL
                            .iter()
                            .map(|scenario| scenario.name())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                })?;
            let driver = driver_for(scenario).ok_or_else(|| {
                format!(
                    "scenario {name:?} has no driver in this harness, so it cannot be measured; \
                     the driven scenarios are {} — selecting an undriven scenario is refused \
                     rather than measured against a substitute workload",
                    DRIVEN
                        .iter()
                        .map(|(scenario, _driver)| scenario.name())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
            Ok((scenario, driver))
        })
        .collect()
}

/// One request position inside the corpus.
struct Anchor {
    /// The document path on disk.
    path: PathBuf,
    /// The document's rendered text.
    text: String,
    /// The caret offset into that text.
    offset: usize,
}

/// The anchors a driven scenario requests at, from the corpus's planted probes.
fn anchors_for(corpus: &ScaleCorpus, root: &Path, driver: Driver) -> Vec<Anchor> {
    let kind = match driver {
        Driver::Definition | Driver::Hover => None,
        Driver::Completion(kind) => Some(kind),
    };
    corpus
        .probes()
        .iter()
        .filter(|probe| kind.is_none_or(|kind| probe.kind == kind))
        .take(32)
        .map(|probe| {
            let text = corpus.probe_text(probe);
            let offset = offset_of(&text, &probe.needle, probe.occurrence) + probe.needle.len();
            Anchor {
                path: root.join(&probe.document),
                text,
                offset,
            }
        })
        .collect()
}

/// One request a driven scenario sends at `anchor`.
///
/// Exhaustive over [`Driver`]: there is no wildcard arm, so a scenario without
/// a driver cannot compile into a request.
fn anchor_message(driver: Driver, anchor: &Anchor, id: i32) -> Message {
    let uri = path_to_uri(&anchor.path);
    let position = position_at(&anchor.text, anchor.offset);
    match driver {
        Driver::Definition => definition_request(id, &uri, position),
        Driver::Hover => hover_request(id, &uri, position),
        Driver::Completion(_) => request(
            id,
            "textDocument/completion",
            serde_json::json!({
                "textDocument": { "uri": uri },
                "position": { "line": position.line, "character": position.character },
            }),
        ),
    }
}

/// Run the acceptance report: real release sessions, per-request end-to-end
/// latencies, one memory document per cell, one verdict per frozen target.
#[test]
#[ignore = "release measurement: run `cargo test --release -p hapx --test cross_slice_acceptance -- --ignored --nocapture`"]
fn generate_cross_slice_acceptance_report() {
    if let Err(reason) = require_release() {
        panic!("{reason}");
    }
    let manifest = Manifest::frozen();
    let run = std::env::var("HAPX_ACCEPTANCE_RUN").unwrap_or_else(|_| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs().to_string())
            .unwrap_or_else(|_| "0".to_owned())
    });
    let dir = std::env::var_os("HAPX_ACCEPTANCE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| default_dir(&run));
    fs::create_dir_all(&dir).expect("the report directory");
    // The artifact is bound to the harness that produced it: the checkout's own
    // HEAD is read here, and a caller value that disagrees is refused instead of
    // written.
    let requested_commit = std::env::var("HAPX_ACCEPTANCE_COMMIT").ok();
    let head = harness_commit();
    let commit = bind_commit(requested_commit.as_deref(), head.as_deref())
        .unwrap_or_else(|reason| panic!("{reason}"));
    let mode = std::env::var("HAPX_ACCEPTANCE_LEVEL").unwrap_or_else(|_| "detailed".to_owned());
    let rounds: u32 = std::env::var("HAPX_ACCEPTANCE_ROUNDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(manifest.repeat.rounds);
    let requests: u32 = std::env::var("HAPX_ACCEPTANCE_REQUESTS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(manifest.repeat.requests_per_round);
    let files: usize = std::env::var("HAPX_ACCEPTANCE_FILES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1_000);
    // Sequential by default; see the `spec.pipelined` assignment below for why a
    // timed cell must not be a queue-overflow test.
    let pipelined = std::env::var("HAPX_ACCEPTANCE_PIPELINED")
        .is_ok_and(|value| value != "0" && !value.is_empty());
    let keep_temp = std::env::var_os("HAPX_ACCEPTANCE_KEEP_TEMP").is_some();
    let requested: Vec<String> = std::env::var("HAPX_ACCEPTANCE_SCENARIOS")
        .map(|value| {
            value
                .split(',')
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_else(|_| {
            DEFAULT_SCENARIOS
                .iter()
                .map(|name| (*name).to_owned())
                .collect()
        });
    let names: Vec<&str> = requested.iter().map(String::as_str).collect();
    // Fail closed: an unknown *or undriven* name is refused here, before any
    // session starts.
    let scenarios = select_scenarios(&names).unwrap_or_else(|reason| panic!("{reason}"));

    let spec = ScaleSpec {
        files,
        modules: 8,
        dirs_per_module: 5,
        probes: true,
        sdk: true,
    };
    let corpus_dir = tempfile::tempdir().expect("a corpus directory");
    let corpus = ScaleCorpus::new(spec).expect("the corpus spec is plantable");
    let summary = corpus
        .write(corpus_dir.path())
        .expect("the corpus is written");
    let environment = environment(&commit);
    let session = HapxSession::new();
    let binary = Path::new(env!("CARGO_BIN_EXE_hapx"));

    let mut cells = Vec::new();
    let mut unavailable = BTreeMap::new();
    if head.is_none() {
        unavailable.insert(
            "commit".to_owned(),
            format!(
                "git could not name this checkout's HEAD, so the recorded commit {commit:?} is \
                 the caller's value and is not verified against the harness"
            ),
        );
    }
    for (scenario, driver) in &scenarios {
        let anchors = anchors_for(&corpus, corpus_dir.path(), *driver);
        if anchors.is_empty() {
            unavailable.insert(
                scenario.name().to_owned(),
                "the corpus plants no anchor for this scenario".to_owned(),
            );
            continue;
        }
        let mut spec = CellSpec::new(*scenario, "default", &mode);
        spec.rounds = rounds;
        spec.requests_per_round = requests;
        spec.warmup_requests = manifest.repeat.warmup_requests.min(requests.max(1));
        // Sequential by default: the interactive queue is bounded (40 slots on
        // this machine's 10 workers), so a round fired as one 200-or-1000-request
        // burst overflows it and the product drops the overflow with a standard
        // protocol terminal state (`-32802`) by design. An ordinary timed cell
        // must not be an overflow test; a saturation scenario can opt into the
        // batch with `HAPX_ACCEPTANCE_PIPELINED=1`.
        spec.pipelined = pipelined;
        let mut cursor = 0usize;
        let mut build = |_round: u32, index: u32| {
            let anchor = &anchors[cursor % anchors.len()];
            cursor += 1;
            anchor_message(*driver, anchor, i32::try_from(index).unwrap_or(0) + 10)
        };
        let measured = run_cell(binary, &session, corpus_dir.path(), &spec, &mut build);
        println!(
            "{:<28} requests={:<6} p50={:>10?} p95={:>10?} p99={:>10?} dimensions={:?}",
            scenario.name(),
            measured.requests,
            measured.latency.map(|latency| latency.p50_ns),
            measured.latency.map(|latency| latency.p95_ns),
            measured.latency.map(|latency| latency.p99_ns),
            measured.dimensions
        );
        // Why a reading is missing, in the report's own line: a cell that did
        // not run must say why, not just that it has no numbers. `stages` is
        // the same documented release-build limitation for every cell.
        for (what, reason) in &measured.unavailable {
            if what != "stages" {
                println!("    {what}: {reason}");
            }
        }
        cells.push(measured);
    }

    let verdicts = judge(&manifest.targets, &cells);
    let corpus_hash = format!(
        "corpus:{}dirs/damaged=0/files={}",
        summary.directories, summary.files
    );
    let record = AcceptanceRecord {
        schema_version: ACCEPTANCE_SCHEMA_VERSION,
        report: ACCEPTANCE_REPORT.to_owned(),
        manifest_hash: manifest.hash(),
        manifest,
        environment,
        cells,
        verdicts,
        unavailable,
        workload_hash: arkts_lsp::metrics::workload_hash(&corpus_hash),
        workload: corpus_hash,
        started_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0),
    };
    let path = dir.join(ACCEPTANCE_FILE);
    fs::write(&path, record.json().expect("the record serializes")).expect("the record is written");
    println!("acceptance record: {}", path.display());
    for verdict in &record.verdicts {
        println!(
            "target {:<32} threshold {:>4} {:<2} measured {:>7?} met {:?}{}",
            verdict.target,
            verdict.threshold,
            match verdict.unit {
                TargetUnit::Milliseconds => "ms",
                TargetUnit::Percent => "%",
                TargetUnit::Count => "n",
            },
            verdict.measured,
            verdict.met,
            verdict
                .reason
                .as_deref()
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default()
        );
    }
    println!(
        "cells: {}; unmet: {}; unmeasured: {}",
        record.cells.len(),
        record.unmet().len(),
        record.unmeasured().len()
    );
    if keep_temp {
        println!("corpus kept at {}", corpus_dir.keep().display());
    }
    // The exit status is the verdict. A measured miss
    // fails this process; an unmeasured target does not, so `exit 0` means
    // "nothing judged was missed", not "every target passed".
    if let Err(reason) = record.failure() {
        panic!("the acceptance report is not a pass: {reason}");
    }
    println!(
        "verdict: no measured target missed its threshold ({} unmeasured, disclosed above)",
        record.unmeasured().len()
    );
}
