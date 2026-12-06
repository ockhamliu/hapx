//! The completion-closure scale oracle, its boundaries and its honesty gates.
//!
//! This file is the automated half of, retargeted by: it
//! drives the shared [`completion_scale`] corpus at the 1k/4k/10k hermetic
//! layers, checks that each completion kind finds the unique candidate planted
//! at the head, middle, tail and outside the forward closure, and proves the
//! failure paths name their gap instead of reporting a complete answer.
//!
//!  turned the old 4096-file per-load truncation into a *per-batch*
//! work governor ([`DEFAULT_BATCH_FILES`]); the total budget
//! ([`LoadBudget::default`]) covers the declared supported range. The 10k layer
//! must therefore cross several batches and still publish one **complete**
//! generation with its middle and tail candidates found — pinning a truncation
//! would pin the regression. The total budget's exact-cap semantics stay pinned
//! on small explicit budgets, and the per-batch boundary as a *suspend* that
//! never truncates.
//!
//! A relative module-path answer is now the typed directory's direct children
//! so the module-path probe expects the planted child's own name
//! and the module-path cap probe is gone: the corpus has 25 files per directory
//! and can never reach a 256-child cap. That cap stays pinned by the hermetic
//! feature test (`the_path_list_reports_incompleteness_at_its_cap`).
//!
//! What it deliberately does **not** do: assert a wall time, change the
//! production completion algorithm, or treat `isIncomplete` as a substitute for
//! the candidate being present. `isIncomplete` is recorded per answer and the
//! oracle reads `found`, so a complete answer that dropped the candidate fails
//! exactly as an incomplete one does.
//!
//! Layer policy: 1k/4k/10k are hermetic and run under the default `cargo test`;
//! `HAPX_SCALE_LAYERS` selects a subset (and the 50k performance layer). The
//! 50k layer is permissive-skip by default and prints the `HAPX-SKIP:` line.

use std::path::{Path, PathBuf};

use arkts_lsp::analysis::loader::{DEFAULT_BATCH_DIRS, DEFAULT_BATCH_FILES, LoadBudget};
use arkts_lsp_test_support::completion_scale::{
    CapObservation, CompletionKind, Fault, LAYERS_ENV, OracleAnswer, Placement, ScaleCorpus,
    ScaleFixture, ScaleLayer, ScaleReport, ScaleSpec, first_crossing, measure, measure_spec,
    measure_with_fault, placement_label, requested_layers,
};
use arkts_lsp_test_support::{metrics, optin};

/// The test binary counts allocations, so the generator's streaming claim is
/// measurable rather than asserted by inspection.
#[global_allocator]
static ALLOCATOR: metrics::CountingAllocator = metrics::CountingAllocator;

/// The layers this process runs, or a hard error naming the bad selector.
fn selected() -> Vec<ScaleLayer> {
    requested_layers().unwrap_or_else(|reason| panic!("{reason}"))
}

/// Whether `layer` is in the requested set.
fn requested(layer: ScaleLayer) -> bool {
    selected().contains(&layer)
}

/// The answers the success contract covers: every kind at every file-table
/// placement. The SDK rows are the additional axis and are reported separately.
fn required_answers(report: &ScaleReport) -> Vec<&OracleAnswer> {
    report
        .oracle
        .iter()
        .filter(|answer| answer.placement != Placement::Sdk)
        .collect()
}

/// Look one answer up, panicking with the key when it is absent.
fn answer(report: &ScaleReport, kind: CompletionKind, placement: Placement) -> &OracleAnswer {
    report
        .oracle
        .iter()
        .find(|answer| answer.kind == kind && answer.placement == placement)
        .unwrap_or_else(|| {
            panic!(
                "no oracle row for {}/{}",
                kind.label(),
                placement_label(placement)
            )
        })
}

/// Every required kind is probed at the head, middle and tail placements.
fn assert_kind_coverage(report: &ScaleReport) {
    for kind in CompletionKind::ALL {
        for placement in Placement::HEAD_MIDDLE_TAIL {
            let row = answer(report, kind, placement);
            assert_eq!(
                row.document.extension().and_then(|ext| ext.to_str()),
                Some("ets"),
                "{}/{} must be probed in a real .ets document",
                kind.label(),
                placement_label(placement)
            );
        }
    }
    for placement in Placement::FILE_TABLE {
        assert!(
            report
                .oracle
                .iter()
                .any(|answer| answer.placement == placement),
            "placement {} has no probe",
            placement_label(placement)
        );
    }
}

// --------------------------------------------------------------- success path

#[test]
fn the_1k_layer_finds_every_unique_candidate() {
    if !requested(ScaleLayer::Scale1k) {
        optin::skip("1k layer not selected");
        return;
    }
    let (fixture, report) = measure(ScaleLayer::Scale1k);
    assert_eq!(report.summary.files, 1_000);
    assert_eq!(report.load.targets, 1_000);
    assert!(
        report.load.provider_files > 0,
        "the preload must actually read the tree, or 'zero query reads' below is vacuous"
    );
    assert!(
        report.completeness.project_inputs_complete,
        "the 1k project table must be the whole enumerated target set: {:?}",
        report.load
    );
    assert_kind_coverage(&report);
    for row in required_answers(&report) {
        assert!(
            row.found,
            "1k {}/{} lost its unique candidate {:?} (items={}, reason={})",
            row.kind.label(),
            placement_label(row.placement),
            row.marker,
            row.items,
            row.completeness_reason
        );
        assert!(
            !row.matched.is_empty(),
            "a found row must name the label it matched"
        );
    }
    // The oracle reads `found`, not `complete`: this layer has rows that are
    // incomplete *and* correct (the synthetic SDK stub publishes no ambient
    // declarations), which is exactly the distinction the issue asks for.
    assert!(
        required_answers(&report)
            .iter()
            .any(|row| row.found && !row.complete),
        "the oracle must not be a restatement of isIncomplete"
    );
    // The unique candidate is unique: each row matched exactly one label.
    for row in required_answers(&report) {
        assert_eq!(
            row.matched.len(),
            1,
            "{}/{} must have a unique candidate, matched {:?}",
            row.kind.label(),
            placement_label(row.placement),
            row.matched
        );
    }
    assert_sdk_axis(&report, true);
    println!("{}", report_note(&report));
    let _ = fixture;
}

/// The SDK/package axis: the kit barrel's named clause and the kit class's
/// member, each with a unique candidate. `expected` is `false` when the layer's
/// table truncation leaves the SDK package unpublished.
fn assert_sdk_axis(report: &ScaleReport, expected: bool) {
    for (kind, marker) in [
        (CompletionKind::NamedImport, "zqSdkApiMarker"),
        (CompletionKind::Member, "zqSdkApiMember"),
    ] {
        let row = answer(report, kind, Placement::Sdk);
        assert_eq!(
            row.found,
            expected,
            "sdk {}/{} on {}: found={} (items={}, reason={})",
            kind.label(),
            marker,
            report.layer,
            row.found,
            row.items,
            row.completeness_reason
        );
        if expected {
            assert_eq!(row.matched.len(), 1, "the SDK candidate is unique");
        } else {
            assert!(
                !row.complete,
                "a lost SDK candidate must be reported incomplete"
            );
        }
    }
}

#[test]
fn the_4k_layer_reproduces_the_1k_semantic_baseline() {
    if !requested(ScaleLayer::Scale1k) || !requested(ScaleLayer::Scale4k) {
        optin::skip("baseline comparison needs both the 1k and 4k layers");
        return;
    }
    let (_baseline_fixture, baseline) = measure(ScaleLayer::Scale1k);
    let (_fixture, report) = measure(ScaleLayer::Scale4k);
    assert_eq!(report.summary.files, 4_000);
    assert!(
        report.completeness.project_inputs_complete,
        "4k is just inside the per-batch file limit, so it must be the whole target set"
    );
    assert_kind_coverage(&report);
    for row in required_answers(&report) {
        assert!(
            row.found,
            "4k {}/{} lost its unique candidate (reason={})",
            row.kind.label(),
            placement_label(row.placement),
            row.completeness_reason
        );
    }
    let divergences = report.divergences(&baseline);
    assert!(
        divergences.is_empty(),
        "the 4k layer must agree with the 1k semantic baseline row for row: {divergences:?}"
    );
    assert_sdk_axis(&report, true);
    println!("{}", report_note(&report));
}

// ----------------------------------------------------------- the 10k layer

#[test]
fn the_10k_layer_builds_one_complete_generation() {
    if !requested(ScaleLayer::Scale10k) {
        optin::skip("10k layer not selected");
        return;
    }
    let (_fixture, report) = measure(ScaleLayer::Scale10k);
    assert_eq!(report.summary.files, 10_000);
    // Criterion 2: the layer must genuinely cross the per-batch file limit, or
    // its completeness proves nothing about batching. One batch is
    // `DEFAULT_BATCH_FILES` reads; 10k is more than two of them.
    assert!(
        report.load.provider_files > DEFAULT_BATCH_FILES,
        "the 10k preload must cross the per-batch file limit ({} read), \
         otherwise the layer cannot show that batches compose: {:?}",
        report.load.provider_files,
        report.load
    );
    // Criterion 1: crossing batches must not truncate. The total budget covers
    // the declared range, so the report must be complete and un-truncated.
    assert!(
        !report.load.truncated,
        "10k sits inside the declared project range and must not be truncated: {:?}",
        report.load
    );
    assert!(
        !report.crossing.exceeded(),
        "no declared limit may be crossed by the 10k layer: {:?}",
        report.crossing
    );
    assert!(
        report.completeness.project_inputs_complete,
        "the 10k generation must be the whole enumerated target set: {:?}",
        report.completeness
    );
    assert!(
        !report
            .completeness
            .gaps
            .iter()
            .any(|gap| gap.contains("ProjectTableIncomplete")),
        "a complete table must not name a table gap, got {:?}",
        report.completeness.gaps
    );
    // Criterion 1, at the oracle's level: every kind finds every planted
    // candidate — head, middle, tail and outside the forward closure — and each
    // is unique. This is the assertion the pre- implementation failed: the
    // middle and tail rows were silently missing.
    assert_kind_coverage(&report);
    for row in required_answers(&report) {
        assert!(
            row.found,
            "10k {}/{} lost its unique candidate {:?} (items={}, reason={})",
            row.kind.label(),
            placement_label(row.placement),
            row.marker,
            row.items,
            row.completeness_reason
        );
        assert_eq!(
            row.matched.len(),
            1,
            "{}/{} must have a unique candidate, matched {:?}",
            row.kind.label(),
            placement_label(row.placement),
            row.matched
        );
    }
    assert_sdk_axis(&report, true);
    println!("{}", report_note(&report));
}

#[test]
fn the_query_phase_reads_nothing_and_repeats_deterministically() {
    let layers: Vec<ScaleLayer> = selected()
        .into_iter()
        .filter(|layer| !layer.is_opt_in())
        .collect();
    if layers.is_empty() {
        optin::skip("no hermetic layer selected");
        return;
    }
    for layer in layers {
        let (fixture, report) = measure(layer);
        assert_eq!(
            report.query_provider_reads,
            0,
            "{}: every completion answered from the frozen input table",
            layer.label()
        );
        // A genuinely repeated run: a new snapshot over the same host, then the
        // whole oracle again. Identical answers, candidate order included.
        let snapshot = fixture.snapshot();
        let again = fixture.oracle(&snapshot);
        assert_eq!(
            again,
            report.oracle,
            "{}: a repeated oracle sweep must answer identically",
            layer.label()
        );
        assert_eq!(
            fixture.snapshot().provider_reads(),
            0,
            "{}: taking a snapshot is not an observation",
            layer.label()
        );
    }
}

// ---------------------------------------------------------------- boundaries

#[test]
fn the_file_budget_boundary_is_exactly_the_declared_cap() {
    // A small explicit cap, not the default: raised the default to
    // cover 65k files, and materialising that many files to prove an exact-cap
    // boundary would cost minutes. The claim is about the *rule* (the cap-th
    // read succeeds, the cap+1-th is refused), and the rule is the same number
    // at any cap. `r1_input_limits` pins the same rule through the host.
    let budget = LoadBudget {
        max_files: 64,
        ..LoadBudget::default()
    };
    let inside = ScaleSpec::boundary_files(budget.max_files);
    let (inside_fixture, inside_report) = measure_spec("files-at-cap", inside, budget);
    assert_eq!(inside_fixture.load.report.provider_files, budget.max_files);
    assert!(
        !inside_fixture.load.report.truncated,
        "the {}-th file read is the last one that succeeds",
        budget.max_files
    );
    assert_eq!(inside_report.tables.published_files, budget.max_files);
    assert!(!inside_report.crossing.exceeded());
    assert!(inside_fixture.inputs_complete());

    let past = ScaleSpec::boundary_files(budget.max_files + 1);
    let (past_fixture, past_report) = measure_spec("files-past-cap", past, budget);
    assert_eq!(past_fixture.load.report.provider_files, budget.max_files);
    assert!(past_fixture.load.report.truncated);
    assert_eq!(past_report.crossing.limit, "max_files");
    assert_eq!(past_report.crossing.budget, budget.max_files);
    assert_eq!(
        past_report.tables.published_files, budget.max_files,
        "the read past the budget is refused, so the table holds exactly the cap"
    );
    assert_eq!(
        first_crossing(&budget, &past_fixture.load.report).limit,
        "max_files"
    );
    //  honesty gate, at the boundary: a table truncated by the
    // *total* budget must never report itself complete.
    assert!(
        !past_fixture.inputs_complete(),
        "a total-budget truncation must not claim a complete project table"
    );
    drop(inside_fixture);
    drop(past_fixture);
}

#[test]
fn the_directory_budget_boundary_is_exactly_the_declared_cap() {
    // A small explicit cap; see `the_file_budget_boundary_is_exactly_the_declared_cap`.
    let budget = LoadBudget {
        max_dirs: 32,
        ..LoadBudget::default()
    };
    // The corpus shape adds a fixed number of listings before the per-group
    // directories: the source root, the `oh_modules` package-scan probes, and —
    // since — the workspace module-root entry probe that publishes a
    // sibling package's `Index.ets`. Since it also probes the served
    // product's one declared target (`<module>/src/<target>/resources`, absent in
    // this corpus) before it can decide whether the source set exists. Issue
    //  adds the configuration path-reference anchors: the project root and
    // the module's `src/main` cost one listing each, while the module root
    // itself is already listed by the probe and is a memo hit.
    // adds the two install-root probes (the module's and the project's
    // `oh_modules`). With one module that overhead is 9, so a group count of
    // `max_dirs - 9` lands the
    // provider count exactly on the cap; the assertion is on the provider count,
    // not on the group count, so a shape change moves the fixture, not the claim.
    const FIXED_DIR_LISTINGS: usize = 9;
    let at_cap = budget.max_dirs - FIXED_DIR_LISTINGS;
    let inside = ScaleSpec::boundary_dirs(at_cap);
    let (inside_fixture, inside_report) = measure_spec("dirs-at-cap", inside, budget);
    assert_eq!(inside_fixture.load.report.provider_dirs, budget.max_dirs);
    assert!(
        !inside_fixture.load.report.truncated,
        "the {}-th directory listing is the last one that succeeds",
        budget.max_dirs
    );
    assert!(!inside_report.crossing.exceeded());

    let past = ScaleSpec::boundary_dirs(at_cap + 1);
    let (past_fixture, past_report) = measure_spec("dirs-past-cap", past, budget);
    assert_eq!(past_fixture.load.report.provider_dirs, budget.max_dirs);
    assert!(past_fixture.load.report.truncated);
    assert_eq!(past_report.crossing.limit, "max_dirs");
    assert_eq!(past_report.crossing.budget, budget.max_dirs);
    assert!(
        !past_fixture.inputs_complete(),
        "a total-directory-budget truncation must not claim a complete table"
    );
    drop(inside_fixture);
    drop(past_fixture);
}

// -------------------------------------------------------- batch boundaries

#[test]
fn a_batch_boundary_suspends_the_load_without_truncating_it() {
    // criterion 2: the per-batch file limit is a work governor, not
    // a completeness ceiling. A corpus one file past `DEFAULT_BATCH_FILES`
    // forces the load to suspend mid-walk and resume, and the final table must
    // be the whole corpus — not the first batch of it, and not a truncated one.
    let budget = LoadBudget::default();
    let spec = ScaleSpec::boundary_files(DEFAULT_BATCH_FILES + 1);
    let (fixture, report) = measure_spec("batch-files-past", spec, budget);
    assert_eq!(fixture.summary.files, DEFAULT_BATCH_FILES + 1);
    // The provider reads are the source files plus the eight module manifests;
    // either way the count is past the per-batch limit, so the load suspended.
    assert!(
        report.load.provider_files > DEFAULT_BATCH_FILES,
        "the corpus must cross the per-batch file limit: {:?}",
        report.load
    );
    assert_eq!(
        report.load.targets, fixture.summary.files,
        "every source file must be enumerated, not just the first batch"
    );
    assert!(
        !report.load.truncated,
        "a batch boundary must never set truncation: {:?}",
        report.load
    );
    assert!(!report.crossing.exceeded(), "{:?}", report.crossing);
    assert!(fixture.inputs_complete());

    // The file just inside a batch must behave identically: the boundary is not
    // a semantic cliff in either direction.
    let spec = ScaleSpec::boundary_files(DEFAULT_BATCH_FILES - 1);
    let (fixture, report) = measure_spec("batch-files-inside", spec, budget);
    assert_eq!(report.load.targets, fixture.summary.files);
    assert!(!report.load.truncated);
    assert!(fixture.inputs_complete());
}

#[test]
fn a_directory_batch_boundary_suspends_the_load_without_truncating_it() {
    // The directory half of the same rule: one listing past `DEFAULT_BATCH_DIRS`
    // suspends the walk, and the resumed walk still enumerates every directory.
    // The overhead is the same fixed shape as
    // `the_directory_budget_boundary_is_exactly_the_declared_cap`,
    // source-set probe included.
    let budget = LoadBudget::default();
    // Five pre-existing listings (source-set probe included), the two
    // path-reference anchors adds that the load does not already
    // read (the project root and the module's `src/main`), and two
    // install-root probes; this test asserts the exact provider count, so the
    // constant has to move with the shape.
    const FIXED_DIR_LISTINGS: usize = 9;
    let directories = DEFAULT_BATCH_DIRS - FIXED_DIR_LISTINGS + 1;
    let spec = ScaleSpec::boundary_dirs(directories);
    let (fixture, report) = measure_spec("batch-dirs-past", spec, budget);
    assert_eq!(
        fixture.load.report.provider_dirs,
        directories + FIXED_DIR_LISTINGS,
        "every directory listing must be made exactly once across all batches"
    );
    assert!(
        !fixture.load.report.truncated,
        "a directory batch boundary must never set truncation: {:?}",
        fixture.load.report
    );
    assert!(!report.crossing.exceeded(), "{:?}", report.crossing);
    assert!(fixture.inputs_complete());
}

#[test]
fn the_auto_import_cap_is_reached_and_reported_incomplete() {
    if !requested(ScaleLayer::Scale1k) {
        optin::skip("candidate-cap boundary runs on the 1k layer");
        return;
    }
    let (_fixture, report) = measure(ScaleLayer::Scale1k);
    assert_eq!(
        report.caps.len(),
        1,
        "the auto-import list is the one project-wide capped list on this corpus"
    );
    let auto_import = cap(&report.caps, "auto-import-cap");
    // `items` is the whole answer (auto-import items plus any other source at
    // that caret); the cap's own reach is what `reached` records.
    assert!(auto_import.reached);
    assert!(
        !auto_import.complete,
        "a list cut at the auto-import cap must be reported incomplete"
    );
    // The other side of the cap: the unique-candidate probes above return
    // exactly one item each and are complete, so the cap is a real boundary and
    // not the only reachable outcome.
    let unique: Vec<&OracleAnswer> = report
        .oracle
        .iter()
        .filter(|row| row.kind == CompletionKind::NamedImport && row.placement != Placement::Sdk)
        .collect();
    for row in unique {
        assert!(row.found && row.complete && row.items == 1, "{row:?}");
    }
    for observation in &report.caps {
        println!(
            "cap {} kind={} items={} limit={} reached={} complete={} reason={}",
            observation.label,
            observation.kind.label(),
            observation.items,
            observation.limit,
            observation.reached,
            observation.complete,
            observation.reason
        );
    }
}

fn cap<'a>(caps: &'a [CapObservation], label: &str) -> &'a CapObservation {
    caps.iter()
        .find(|cap| cap.label == label)
        .unwrap_or_else(|| panic!("no cap probe {label}"))
}

// ------------------------------------------------------------------ generator

#[test]
fn the_generator_streams_and_reproduces_byte_identically() {
    // A pure function of the spec: two generations, two directories, identical
    // bytes. The comparison is on a digest of every file, so a stray clock or
    // hash-order leak shows up.
    let first = ScaleFixture::for_layer(ScaleLayer::Scale1k);
    let second = ScaleFixture::for_layer(ScaleLayer::Scale1k);
    assert_eq!(first.summary, second.summary);
    assert_eq!(
        digest_tree(&first.root),
        digest_tree(&second.root),
        "the corpus must be byte-identical across runs"
    );
    assert!(first.summary.directories > 0);
    assert!(first.summary.source_bytes > 0);
    drop(first);
    drop(second);
}

#[test]
fn the_generator_never_holds_the_whole_corpus_text() {
    if !requested(ScaleLayer::Scale10k) {
        optin::skip("streaming bound is measured on the 10k corpus");
        return;
    }
    // The counting allocator is process-global, so a peak window read while
    // other tests run in parallel measures the whole test binary, not this
    // generation. The measurement therefore runs in a child of this very test
    // binary, where one thread is the only allocator user.
    let executable = std::env::current_exe().expect("this test binary");
    let output = std::process::Command::new(executable)
        .args([
            "--exact",
            "scale_corpus_streaming_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("HAPX_SCALE_STREAMING_CHILD", "1")
        .output()
        .expect("spawn the streaming child");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "the streaming child failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let line = stdout
        .lines()
        .find(|line| line.contains("streaming files="))
        .unwrap_or_else(|| panic!("the child printed no measurement:\n{stdout}"));
    assert!(
        line.contains("peak_delta="),
        "the measurement line is machine-readable: {line}"
    );
    println!("{line}");
}

/// The child half of [`the_generator_never_holds_the_whole_corpus_text`]: run
/// the 10k generation in a process where no other test allocates.
///
/// Permissive by default (prints the `HAPX-SKIP:` line); it only measures when
/// the parent asked for it.
#[test]
fn scale_corpus_streaming_child() {
    if std::env::var_os("HAPX_SCALE_STREAMING_CHILD").is_none() {
        optin::skip("streaming measurement child; the parent sets HAPX_SCALE_STREAMING_CHILD");
        return;
    }
    let spec = ScaleLayer::Scale10k.spec();
    let corpus = arkts_lsp_test_support::completion_scale::ScaleCorpus::new(spec)
        .expect("the 10k spec carries its planted slots");
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    metrics::reset_peak();
    let before = metrics::live_bytes();
    let summary = corpus.write(tempdir.path()).expect("write the corpus");
    let peak_delta = metrics::peak_bytes().saturating_sub(before);
    let retained = metrics::live_bytes().saturating_sub(before);
    assert_eq!(summary.files, 10_000);
    assert!(summary.source_bytes > 1_000_000);
    // One file at a time: neither the live heap nor the window's peak may hold
    // a meaningful share of the whole corpus text.
    let bound = summary.source_bytes / 4;
    assert!(
        peak_delta < bound,
        "generation peaked at {peak_delta} bytes for {} source bytes; the generator materialised the corpus",
        summary.source_bytes
    );
    assert!(
        retained < bound,
        "generation retained {retained} bytes after streaming 10k files"
    );
    println!(
        "streaming files={} source_bytes={} peak_delta={} retained={}",
        summary.files, summary.source_bytes, peak_delta, retained
    );
    drop(tempdir);
}

// ------------------------------------------------------------ request window

/// `request_peak_bytes` must be the transient peak of **one completion
/// request**, and the report must say which request that was.
///
/// This drives the real report path (`measure`) and pins the shape
/// structurally — row counts, per-row identities and the reported peak's
/// relationship to the rows the report itself recorded — so it holds under
/// the test binary's parallel threads, where the process-global allocator
/// counters are shared with every other test. Nothing here consults the
/// counters at assertion time and no row-level byte relation is checked
/// (`peak >= open`, `delta == peak - open`): those are sourced from the
/// shared `PEAK`/`CURRENT` counters and are pinned entirely in a
/// single-threaded child of this binary by [`scale_request_window_child`],
/// which runs the same real report path. The summary-vs-row checks that
/// remain compare the report's own recorded fields (a builder invariant), so
/// a parallel thread's `reset_peak` cannot break them. moved the
/// byte relations for exactly that reason: under concurrent workspace runs a
/// parallel window's `reset_peak` could lower this window's recorded peak
/// below its own baseline and fail the byte assertions without any
/// production regression.
#[test]
fn the_request_peak_is_one_isolated_completion_request() {
    if !requested(ScaleLayer::Scale1k) {
        optin::skip("the request window is pinned on the 1k layer");
        return;
    }
    let probes = ScaleCorpus::new(ScaleLayer::Scale1k.spec())
        .expect("the 1k spec carries its planted slots")
        .probes()
        .len();
    assert!(probes > 1, "the memory contract needs more than one probe");

    let (_fixture, report) = measure(ScaleLayer::Scale1k);
    let requests = &report.memory.requests;

    // One isolated window per probe, in oracle order, each identified by the
    // probe it ran. A whole-sweep window collapses this to one row; a fabricated
    // fill cannot match the oracle's kind/placement/document row for row.
    assert_eq!(
        requests.len(),
        probes,
        "one request window per probe, got {} for {probes} probes",
        requests.len()
    );
    assert_eq!(
        requests.len(),
        report.oracle.len(),
        "the measured requests and the reported answers are the same probes"
    );
    for (request, answer) in requests.iter().zip(report.oracle.iter()) {
        assert_eq!(
            (request.kind, request.placement, &request.document),
            (answer.kind, answer.placement, &answer.document),
            "request row {request:?} must be the probe that produced {answer:?}"
        );
    }

    // The reported peak is the absolute high-water mark of the one request whose
    // transient delta was largest, and `request_peak_index` names it.
    let (index, largest) = requests
        .iter()
        .enumerate()
        .max_by_key(|(_, request)| request.delta_bytes)
        .expect("a probe corpus has at least one request window");
    assert_eq!(
        report.memory.request_peak_index,
        Some(index),
        "request_peak_index must name the largest-transient request"
    );
    assert_eq!(
        report.memory.request_peak_bytes, largest.peak_bytes,
        "request_peak_bytes is the largest-transient request's absolute peak"
    );
    assert_eq!(
        report.memory.request_peak_delta_bytes, largest.delta_bytes,
        "request_peak_delta_bytes is that request's transient delta"
    );

    // A corpus that plants no probe has no request window, and the report must
    // say so rather than invent one.
    let (_bare_fixture, bare) = measure_spec(
        "request-window-no-probes",
        ScaleSpec::boundary_files(32),
        LoadBudget::default(),
    );
    assert!(bare.memory.requests.is_empty());
    assert_eq!(bare.memory.request_peak_index, None);
    assert_eq!(bare.memory.request_peak_delta_bytes, 0);
    assert_eq!(bare.memory.request_peak_bytes, bare.memory.steady_bytes);

    // The exact byte relationships, in a process where the counting allocator
    // has a single user.
    let executable = std::env::current_exe().expect("this test binary");
    let output = std::process::Command::new(executable)
        .args([
            "--exact",
            "scale_request_window_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("HAPX_SCALE_REQUEST_WINDOW_CHILD", "1")
        .output()
        .expect("spawn the request-window child");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "the request-window child failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let line = stdout
        .lines()
        .find(|line| line.contains("request-window "))
        .unwrap_or_else(|| panic!("the child printed no measurement:\n{stdout}"));
    assert!(
        line.contains("windows=") && line.contains("probes=") && line.contains("first_open="),
        "the measurement line is machine-readable: {line}"
    );
    println!("{line}");
}

/// The child half of [`the_request_peak_is_one_isolated_completion_request`]:
/// run the **real** report path in a process where no other test allocates, and
/// pin the byte relationships the parallel parent cannot.
///
/// Two regression modes fail here that the structural parent only partly sees:
///
/// * a window that includes fixture construction/preload — the first request's
///   opening baseline would sit far below the reported `steady_bytes`, which the
///   `first.open_bytes >= steady_bytes` assertion rejects;
/// * one window spanning the whole sweep — the window counter around the real
///   path would be smaller than the per-request sample count (1 for a single
///   sweep window, or `probes + 1` for a sweep window plus the per-probe ones),
///   and a fill that copies the one sweep value into every row fails the
///   distinct-transient assertion.
///
/// What these structural pins deliberately do not claim to catch: a refactor
/// that opens overlapping windows each running *several* probes still opens one
/// window per row and reports distinct transients, and no allocator-only
/// observable distinguishes it. The pins cover the reviewed regressions (a
/// fixture/preload window and a whole-sweep window), not every conceivable
/// shape.
///
/// Permissive by default (prints the `HAPX-SKIP:` line); the parent sets
/// `HAPX_SCALE_REQUEST_WINDOW_CHILD`.
#[test]
fn scale_request_window_child() {
    if std::env::var_os("HAPX_SCALE_REQUEST_WINDOW_CHILD").is_none() {
        optin::skip("request-window child; the parent sets HAPX_SCALE_REQUEST_WINDOW_CHILD");
        return;
    }
    let spec = ScaleLayer::Scale1k.spec();
    let probe_count = ScaleCorpus::new(spec)
        .expect("the 1k spec carries its planted slots")
        .probes()
        .len();
    assert!(
        probe_count > 1,
        "the memory contract needs more than one probe"
    );

    let windows_before = metrics::windows_opened();
    let (_fixture, report) = measure_spec("request-window", spec, LoadBudget::default());
    let windows = metrics::windows_opened() - windows_before;
    let requests = &report.memory.requests;

    // One window per probe: nothing wrapped the fixture/preload, and nothing
    // wrapped the full correctness sweep (which runs outside every window).
    assert_eq!(
        requests.len(),
        probe_count,
        "the real report path must sample one window per probe"
    );
    assert_eq!(
        windows, probe_count as u64,
        "the real report path opened {windows} measurement windows for {probe_count} probes: \
         a window around the fixture, the preload or the whole sweep is a regression"
    );
    // The first request's window opens at/after the reported steady reading.
    // A reset moved back before `ScaleFixture::with_budget_and_fault` would open
    // it far below `steady_bytes`.
    let first = &requests[0];
    assert!(
        first.open_bytes >= report.memory.steady_bytes,
        "the first request window opened at {} but the steady reading is {}: \
         the window still covers fixture construction or preload",
        first.open_bytes,
        report.memory.steady_bytes
    );
    // Per-probe, not one sweep value repeated: distinct probes leave distinct
    // transients.
    let distinct: std::collections::BTreeSet<u64> =
        requests.iter().map(|request| request.delta_bytes).collect();
    assert!(
        distinct.len() > 1,
        "every request reported the same transient delta ({distinct:?}); \
         one sweep value is standing in for per-request windows"
    );
    // Every window is self-consistent, and the reported peak is the largest
    // transient's absolute peak.
    for request in requests {
        assert!(request.peak_bytes >= request.open_bytes, "{request:?}");
        assert_eq!(
            request.delta_bytes,
            request.peak_bytes - request.open_bytes,
            "{request:?}"
        );
    }
    let (index, largest) = requests
        .iter()
        .enumerate()
        .max_by_key(|(_, request)| request.delta_bytes)
        .expect("a probe corpus has at least one request window");
    assert_eq!(report.memory.request_peak_index, Some(index));
    assert_eq!(report.memory.request_peak_bytes, largest.peak_bytes);
    assert_eq!(report.memory.request_peak_delta_bytes, largest.delta_bytes);
    assert_eq!(
        report.memory.request_peak_bytes - report.memory.request_peak_delta_bytes,
        largest.open_bytes,
        "the reported peak and delta must describe one window's baseline"
    );
    println!(
        "request-window windows={windows} probes={probe_count} steady={} first_open={} \
         first_delta={} peak_index={index} peak={} peak_delta={} peak_kind={} peak_placement={} \
         distinct_deltas={}",
        report.memory.steady_bytes,
        first.open_bytes,
        first.delta_bytes,
        report.memory.request_peak_bytes,
        report.memory.request_peak_delta_bytes,
        largest.kind.label(),
        placement_label(largest.placement),
        distinct.len(),
    );
    for request in requests {
        println!(
            "request kind={} placement={} document={} open={} peak={} delta={}",
            request.kind.label(),
            placement_label(request.placement),
            request.document.display(),
            request.open_bytes,
            request.peak_bytes,
            request.delta_bytes
        );
    }
}

// -------------------------------------------------------------- failure paths

#[test]
fn an_unreadable_file_is_named_and_never_reported_complete() {
    if !requested(ScaleLayer::Scale1k) {
        optin::skip("failure path measured on the 1k layer");
        return;
    }
    let spec = ScaleLayer::Scale1k.spec();
    let (fixture, report) = measure_with_fault(
        "1k-unreadable-tail",
        spec,
        LoadBudget::default(),
        Some(Fault::UnreadableTailAnchor),
    );
    let failures = &fixture.load.report.failures;
    assert!(
        !failures.is_empty(),
        "an invalid-UTF-8 source file must be a reported read failure"
    );
    let tail = fixture
        .root
        .join(fixture.corpus.anchor_relative(Placement::Tail));
    assert!(
        failures.iter().any(|(path, _)| path == &tail),
        "the failure must name the unreadable file, got {failures:?}"
    );
    assert!(
        !report.completeness.project_inputs_complete,
        "a failed read must withdraw the completeness claim"
    );
    let row = answer(&report, CompletionKind::Member, Placement::Tail);
    assert!(
        !row.found,
        "the unreadable anchor's member cannot be answered"
    );
    assert!(!row.complete);
    assert!(
        row.completeness_reason.contains("failures=1"),
        "the report must name the concrete failure count, got {}",
        row.completeness_reason
    );
    drop(fixture);
}

#[test]
fn a_corrupt_manifest_is_named_and_never_reported_complete() {
    let spec = ScaleSpec::boundary_files(64);
    let (fixture, report) = measure_with_fault(
        "corrupt-manifest",
        spec,
        LoadBudget::default(),
        Some(Fault::CorruptModuleManifest),
    );
    // A corrupt module manifest is discovery state, not a silent empty project:
    // either discovery records the issue and the table is honestly incomplete,
    // or it refuses entirely. Both are concrete; neither is a complete answer.
    let project_issues = fixture.project_issues;
    let inputs_complete = report.completeness.project_inputs_complete;
    assert!(
        project_issues > 0 || !inputs_complete,
        "a corrupt manifest must be visible as an issue or an incomplete table \
         (issues={project_issues}, complete={inputs_complete})"
    );
    println!(
        "corrupt manifest: issues={project_issues} complete={inputs_complete} targets={} files={}",
        report.load.targets, report.load.files
    );
    drop(fixture);
}

#[test]
fn an_incomplete_sdk_is_named_and_never_reported_complete() {
    if !requested(ScaleLayer::Scale1k) {
        optin::skip("SDK failure path measured on the 1k layer");
        return;
    }
    let spec = ScaleLayer::Scale1k.spec();
    let (fixture, report) = measure_with_fault(
        "1k-incomplete-sdk",
        spec,
        LoadBudget::default(),
        Some(Fault::IncompleteSdk),
    );
    assert!(
        !report.completeness.sdk_ambient_complete,
        "the synthetic SDK stub never publishes ambient declarations, so the \
         SDK axis must fail closed"
    );
    let row = answer(&report, CompletionKind::NamedImport, Placement::Sdk);
    assert!(
        !row.found,
        "a kit barrel that is not on disk cannot offer its names"
    );
    let named_gap = report
        .completeness
        .gaps
        .iter()
        .any(|gap| gap.contains("SdkPackageUnpublished"))
        || row.completeness_reason.contains("SdkPackageUnpublished")
        || row
            .completeness_reason
            .contains("sdk_ambient_incomplete=true");
    assert!(
        named_gap,
        "the report must name the SDK gap, got gaps={:?} reason={}",
        report.completeness.gaps, row.completeness_reason
    );
    drop(fixture);
}

// -------------------------------------------------------------------- cleanup

#[test]
fn the_fixture_and_its_report_dir_are_reclaimed() {
    let spec = ScaleSpec::boundary_files(32);
    let fixture = ScaleFixture::with_budget(spec, LoadBudget::default());
    let root: PathBuf = fixture.root.clone();
    let report_dir = root.join("scale-reports");
    std::fs::create_dir_all(&report_dir).expect("report dir");
    std::fs::write(report_dir.join("1k.json"), "{}").expect("report file");
    assert!(root.is_dir());
    let parent = root.parent().map(Path::to_path_buf);
    drop(fixture);
    assert!(
        !root.exists(),
        "the fixture must reclaim its project and report directories"
    );
    if let Some(parent) = parent {
        let residue: Vec<String> = std::fs::read_dir(&parent)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with(".tmp"))
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        // A repeated run leaves no residue of its own; another test's live
        // fixture may still be present, so only this run's root is asserted.
        assert!(
            !residue.iter().any(|name| root.ends_with(name)),
            "residue {residue:?}"
        );
    }
}

// ------------------------------------------------------------------- 50k layer

#[test]
fn the_50k_layer_runs_only_when_requested() {
    if !requested(ScaleLayer::OptIn50k) {
        optin::skip(&format!(
            "50k performance layer not selected; set {LAYERS_ENV}=50k to run it"
        ));
        return;
    }
    let (fixture, report) = measure(ScaleLayer::OptIn50k);
    assert_eq!(report.summary.files, 50_000);
    // 50,000 files sit inside the declared total range (65,536), so
    // the opt-in performance layer must publish one **complete** generation
    // after crossing many batches — not stop at the old 4096-file ceiling.
    assert!(
        report.load.provider_files > DEFAULT_BATCH_FILES,
        "the 50k layer must cross the per-batch file limit: {:?}",
        report.load
    );
    assert!(
        !report.load.truncated,
        "50k is inside the declared project range and must not be truncated: {:?}",
        report.load
    );
    assert!(
        !report.crossing.exceeded(),
        "no declared limit may be crossed by the 50k layer: {:?}",
        report.crossing
    );
    assert!(
        report.completeness.project_inputs_complete,
        "the 50k generation must be the whole enumerated target set: {:?}",
        report.completeness
    );
    for row in required_answers(&report) {
        assert!(
            row.found,
            "50k {}/{} lost its unique candidate {:?} (items={}, reason={})",
            row.kind.label(),
            placement_label(row.placement),
            row.marker,
            row.items,
            row.completeness_reason
        );
    }
    assert_eq!(report.query_provider_reads, 0);
    // An explicitly requested dependency that cannot be honoured is a failure,
    // never a silent pass: a caller who asked for an RSS ceiling must get a
    // reading, or the run stops with the HAPX-SKIP marker.
    if let Some(ceiling) = rss_ceiling() {
        let Some(rss) = report.memory.rss_bytes else {
            optin::fail_missing(
                "HAPX_SCALE_MAX_RSS_BYTES was set but this platform reports no RSS",
            );
        };
        assert!(
            rss <= ceiling,
            "RSS {rss} exceeds the requested ceiling {ceiling}"
        );
    }
    println!("{}", report_note(&report));
    drop(fixture);
}

/// The optional RSS ceiling an explicit 50k run may pin.
fn rss_ceiling() -> Option<u64> {
    std::env::var("HAPX_SCALE_MAX_RSS_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
}

// -------------------------------------------------------------------- helpers

/// A one-line note for the test log: the layer, its shape, the crossing and the
/// loss keys.
fn report_note(report: &arkts_lsp_test_support::completion_scale::ScaleReport) -> String {
    let losses: Vec<String> = report
        .oracle
        .iter()
        .filter(|row| !row.found && row.placement != Placement::Sdk)
        .map(|row| format!("{}/{}", row.kind.label(), placement_label(row.placement)))
        .collect();
    format!(
        "layer={} files={} published={} source_bytes={} crossing={}:{}/{} truncated={} \
         query_reads={} first_ms={:.2} hot_ms={:.2} steady={} peak={} peak_delta={} requests={} \
         rss={:?} losses={losses:?}",
        report.layer,
        report.summary.files,
        report.tables.published_files,
        report.summary.source_bytes,
        report.crossing.limit,
        report.crossing.observed,
        report.crossing.budget,
        report.load.truncated,
        report.query_provider_reads,
        report.first_completion_ms,
        report.hot_completion_ms,
        report.memory.steady_bytes,
        report.memory.request_peak_bytes,
        report.memory.request_peak_delta_bytes,
        report.memory.requests.len(),
        report.memory.rss_bytes,
    )
}

/// A stable digest of every `.ets` file below `root`, path and bytes included.
fn digest_tree(root: &std::path::Path) -> String {
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)
            .expect("read a generated directory")
            .flatten()
        {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "ets") {
                let relative = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let bytes = std::fs::read_to_string(&path).expect("read a generated file");
                entries.push((relative, bytes));
            }
        }
    }
    entries.sort();
    let mut digest = String::new();
    for (path, bytes) in entries {
        digest.push_str(&format!("{path}\u{1}{}\u{1}{bytes}\u{2}", bytes.len()));
    }
    digest
}
