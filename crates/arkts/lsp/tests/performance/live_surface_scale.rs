//! The live public-surface's layered work gate.
//!
//! The identifier-completion path answers auto-import from one host-owned,
//! revision-crossing generation (`analysis/imports/surface.rs`). The headline
//! claim of is a **work** claim, not a stopwatch claim: after the first
//! answer, a body/comment edit and a same-version repeat must build no catalog,
//! assemble no module, visit no row and materialise no entry, however large the
//! project is. This target turns that into a gate over the shared corpus at
//! every hermetic layer, and reads the counters the cell already keeps rather
//! than inventing a second instrument.
//!
//! # Why its own target
//!
//! `completion_scale` wraps its process in a counting global allocator and
//! measures per-request memory in windows. A second heavy corpus inside that
//! binary would perturb those readings under `cargo test`'s parallel threads
//! (the pollution records). This target owns its process, builds only the
//! corpus it measures, and asserts only request-level deterministic state, so
//! the gate is exact on any machine. The one exception is the publish duration:
//! the gate asserts that a reuse records **no** publish duration and that a
//! cold or targeted publish records a non-zero one, never a magnitude.
//!
//! # What it pins, and what it does not
//!
//! * cold: one catalog build, every module assembled, and a resident generation
//!   that covers the whole project — so the zero-work readings below cannot be
//!   produced by answering over the open file alone;
//! * repeat and body/comment edit: exactly one cache hit and no work, publish
//!   duration included;
//! * published-surface edit: no build, no SDK assembly, one targeted rebuild of
//!   the corpus's fixed fanout, and the same numbers at 1k, 4k and 10k files;
//! * the largest layer's incremental answer equals a forced from-source rebuild
//!   field for field (candidates, stats, coverage).
//!
//! Not asserted: wall-clock magnitude and the 10M-LOC/release reading
//! (/). The published-surface edit's materialised entries are pinned:
//! the rows the wave did not assemble move into the replacement generation
//! instead of being copied, so `entries` is the fanout's own export
//! count.

use arkts_lsp::analysis::imports::{SurfaceCounters, SurfaceLimits};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::completion::completion_outcome;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::completion_scale::{
    CompletionKind, Placement, ScaleFixture, ScaleLayer, requested_layers,
};
use arkts_lsp_test_support::coords::{offset_of, position_at};
use arkts_lsp_test_support::optin;
use lsp_types::CompletionItem;

/// The SDK stub files the corpus writes: one `@ohos.*` declaration and one kit
/// barrel. They are catalog modules too, so a cold build assembles
/// `files + SCALE_SDK_MODULES`.
const SCALE_SDK_MODULES: usize = 2;

/// The modules a **surface-changing** edit of the tail anchor reassembles: the
/// anchor itself plus the four documents that read its published names (the
/// barrel and the three probes that import a marker from it). It is the
/// corpus's fanout, not the project's size, which is the claim the layers
/// below pin.
const SCALE_ANCHOR_FANOUT: usize = 5;

/// The rows those five assemblies visit: `1 + exports` each. Fixed by the
/// corpus's anchor and probe shapes.
const SCALE_ANCHOR_ROWS: usize = 13;

/// The export entries those five assemblies materialise: `rows - fanout`. The
/// replacement generation moves every other row out of the one it replaces, so a
/// published-surface edit pays the fanout's entries, never the project's.
const SCALE_ANCHOR_ENTRIES: usize = SCALE_ANCHOR_ROWS - SCALE_ANCHOR_FANOUT;

/// The work one phase of a completion did, as the difference between two
/// counter readings. Only the quantities the scale claim names are kept; the
/// rest stay in [`SurfaceCounters`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Work {
    builds: usize,
    assemblies: usize,
    sdk_assemblies: usize,
    rows: usize,
    entries: usize,
    hits: usize,
    misses: usize,
    fallback: usize,
    targeted: usize,
    installed: usize,
    released: usize,
    /// Rows the publish path processed: the wave's rows for a targeted publish,
    /// the whole table for a cold build, zero for a reuse.
    publish_rows: usize,
    /// The publish duration the phase added, in nanoseconds. It is the one
    /// non-deterministic field: the gate only asserts that it is exactly zero
    /// on a reuse and non-zero when a generation was published.
    publish_nanos: u64,
}

impl Work {
    fn between(before: SurfaceCounters, after: SurfaceCounters) -> Work {
        Work {
            builds: after.catalog_builds - before.catalog_builds,
            assemblies: after.module_surface_assemblies - before.module_surface_assemblies,
            sdk_assemblies: after.sdk_surface_assemblies - before.sdk_surface_assemblies,
            rows: after.rows_visited - before.rows_visited,
            entries: after.entries_materialised - before.entries_materialised,
            hits: after.cache_hits - before.cache_hits,
            misses: after.cache_misses - before.cache_misses,
            fallback: after.fallback_rebuilds - before.fallback_rebuilds,
            targeted: after.targeted_rebuilds - before.targeted_rebuilds,
            installed: after.generations_installed - before.generations_installed,
            released: after.generations_released - before.generations_released,
            publish_rows: after.publish_rows_visited - before.publish_rows_visited,
            publish_nanos: after.publish_duration_nanos - before.publish_duration_nanos,
        }
    }

    /// A reuse: no build, no assembly, no row, no new generation and no publish
    /// duration.
    fn reused(self) -> bool {
        self == Work {
            hits: 1,
            ..Work::default()
        }
    }
}

/// One layer's reading of the identifier-completion path.
struct LiveSurfaceReading {
    layer: ScaleLayer,
    files: usize,
    cold: Work,
    repeat: Work,
    body: Work,
    surface: Work,
    resident_modules: usize,
    resident_entries: usize,
    cold_items: Vec<CompletionItem>,
    body_items: Vec<CompletionItem>,
    surface_items: Vec<CompletionItem>,
    signature_snapshot: AnalysisSnapshot,
    probe_uri: String,
    probe_text: String,
    probe_offset: usize,
}

/// Whether an answer offers `marker`.
fn offers(items: &[CompletionItem], marker: &str) -> bool {
    items.iter().any(|item| label_head(&item.label) == marker)
}

/// Drive one layer through the four asks the scale claim covers: cold,
/// same-version repeat, a body/comment edit and a surface-changing edit.
fn live_surface_reading(layer: ScaleLayer) -> LiveSurfaceReading {
    let mut fixture = ScaleFixture::for_layer(layer);
    let probe = fixture
        .corpus
        .probes()
        .iter()
        .find(|probe| {
            probe.kind == CompletionKind::AutoImport && probe.placement == Placement::Tail
        })
        .expect("the corpus plants an auto-import probe at the tail anchor")
        .clone();
    let text = fixture.corpus.probe_text(&probe);
    let path = fixture.root.join(&probe.document);
    let uri = path_to_uri(&path);
    let at = offset_of(&text, &probe.needle, probe.occurrence) + probe.needle.len();
    let position = position_at(&text, at);

    let snapshot = fixture.snapshot();
    let before = fixture.host_mut().surface_counters();
    let cold_items = completion_outcome(&snapshot, &uri, position).items;
    let cold_reading = fixture.host_mut().surface_counters();
    assert!(
        offers(&cold_items, &probe.marker),
        "{}: the cold ask answers the planted candidate, or the reading measures nothing",
        layer.label()
    );

    // The same version again: the held generation is this snapshot's answer.
    let repeat_items = completion_outcome(&snapshot, &uri, position).items;
    let repeat_reading = fixture.host_mut().surface_counters();
    assert_eq!(
        repeat_items,
        cold_items,
        "{}: a repeat answers identically",
        layer.label()
    );

    // A comment and a local declaration: the text moved, no module's published
    // surface did.
    let edited = format!("{text}// a comment edit\nconst zqScaleLocal = 1;\n");
    fixture
        .host_mut()
        .open(Document::from_path(uri.clone(), &path, 2, &edited));
    let body_snapshot = fixture.snapshot();
    let body_at = offset_of(&edited, &probe.needle, probe.occurrence) + probe.needle.len();
    let body_items = completion_outcome(&body_snapshot, &uri, position_at(&edited, body_at)).items;
    let body_reading = fixture.host_mut().surface_counters();
    assert_eq!(
        body_items,
        cold_items,
        "{}: a body edit answers identically",
        layer.label()
    );

    // A published-surface edit of the tail anchor: the anchor and the
    // documents that read its names move, and the wave stops when their rows
    // come back equal.
    let anchor_rel = fixture.corpus.anchor_relative(Placement::Tail);
    let anchor_path = fixture.root.join(&anchor_rel);
    let anchor_text = fixture.corpus.document_text(&anchor_rel);
    let anchor_edited = format!("{anchor_text}export const zqScaleProbe = 1;\n");
    fixture.host_mut().open(Document::from_path(
        path_to_uri(&anchor_path),
        &anchor_path,
        3,
        &anchor_edited,
    ));
    let signature_snapshot = fixture.snapshot();
    let surface_items =
        completion_outcome(&signature_snapshot, &uri, position_at(&edited, body_at)).items;
    let surface_reading = fixture.host_mut().surface_counters();
    assert!(
        offers(&surface_items, &probe.marker),
        "{}: the surface edit does not withdraw an unrelated candidate",
        layer.label()
    );

    let cold = Work::between(before, cold_reading);
    let repeat = Work::between(cold_reading, repeat_reading);
    let body = Work::between(repeat_reading, body_reading);
    let surface = Work::between(body_reading, surface_reading);
    println!(
        "live-surface layer={} files={} cold={cold:?} repeat={repeat:?} body={body:?} \
         surface={surface:?} resident=({},{})",
        layer.label(),
        fixture.summary.files,
        cold_reading.resident_modules,
        cold_reading.resident_entries,
    );

    LiveSurfaceReading {
        layer,
        files: fixture.summary.files,
        cold,
        repeat,
        body,
        surface,
        resident_modules: cold_reading.resident_modules,
        resident_entries: cold_reading.resident_entries,
        cold_items,
        body_items,
        surface_items,
        signature_snapshot,
        probe_uri: uri,
        probe_text: edited,
        probe_offset: body_at,
    }
}

/// The layers this process runs, or a hard error naming the bad selector.
fn selected() -> Vec<ScaleLayer> {
    requested_layers().unwrap_or_else(|reason| panic!("{reason}"))
}

/// **The layered scale claim of acceptance 6.** At every hermetic layer the
/// identifier-completion path answers from one held generation: a cold ask
/// builds once and assembles the whole project, while a same-version repeat and
/// a body/comment edit build nothing, assemble nothing and visit no row — at
/// 1k, 4k and 10k files alike. A published-surface edit reassembles the
/// corpus's fixed fanout, not a share of the project.
///
/// What is **not** asserted here: wall-clock time and the 10M-LOC/release
/// reading. Those belong to the reference machine's report (/); this
/// test is the deterministic work gate that runs on every CI machine.
///
/// The published-surface edit's materialised entries are pinned too: the rows
/// the wave did not reassemble move into the replacement generation instead of
/// being copied, so a fanout edit pays the fanout's own entries at
/// every layer, not the project's.
#[test]
fn the_live_surface_reuses_its_generation_at_every_hermetic_layer() {
    let layers: Vec<ScaleLayer> = selected()
        .into_iter()
        .filter(|layer| !layer.is_opt_in())
        .collect();
    if layers.is_empty() {
        optin::skip("no hermetic layer selected");
        return;
    }
    let readings: Vec<LiveSurfaceReading> = layers
        .iter()
        .map(|layer| live_surface_reading(*layer))
        .collect();

    for reading in &readings {
        let layer = reading.layer.label();
        // The cold reading grows with the project: the counters are live, and
        // the held generation covers every module — so the zero-work readings
        // below cannot come from answering over the open file alone.
        assert_eq!(reading.cold.builds, 1, "{layer}: one cold build");
        assert_eq!(
            reading.cold.assemblies,
            reading.files + SCALE_SDK_MODULES,
            "{layer}: the cold build assembles every module"
        );
        assert_eq!(
            reading.cold.sdk_assemblies, SCALE_SDK_MODULES,
            "{layer}: the stable SDK layer is assembled once"
        );
        assert_eq!(
            reading.resident_modules,
            reading.files + SCALE_SDK_MODULES,
            "{layer}: the held generation carries the whole project"
        );
        assert!(
            reading.resident_entries >= reading.files,
            "{layer}: the held view materialised the project's entries"
        );
        assert_eq!(
            reading.cold.entries, reading.resident_entries,
            "{layer}: the cold view materialised exactly the resident entries"
        );

        // A repeat and a body/comment edit are pure reuse at every layer.
        assert!(
            reading.repeat.reused(),
            "{layer}: a same-version repeat does no work: {:?}",
            reading.repeat
        );
        assert!(
            reading.body.reused(),
            "{layer}: a body/comment edit does no work: {:?}",
            reading.body
        );
        assert_eq!(
            reading.body_items, reading.cold_items,
            "{layer}: same answer"
        );

        // A published-surface edit rebuilds no catalog and assembles the fixed
        // fanout, SDK layer untouched.
        assert_eq!(reading.surface.builds, 0, "{layer}: no catalog build");
        assert_eq!(
            reading.surface.sdk_assemblies, 0,
            "{layer}: the stable SDK layer is not reassembled"
        );
        assert_eq!(
            reading.surface.assemblies, SCALE_ANCHOR_FANOUT,
            "{layer}: exactly the anchor and its readers move: {:?}",
            reading.surface
        );
        assert_eq!(
            reading.surface.rows, SCALE_ANCHOR_ROWS,
            "{layer}: the wave visits the fanout's rows, not the project's"
        );
        // The unchanged rows moved into the replacement generation: the edit
        // materialised the wave's own entries, not the project's.
        assert_eq!(
            reading.surface.entries, SCALE_ANCHOR_ENTRIES,
            "{layer}: the wave materialises its own entries: {:?}",
            reading.surface
        );
        assert!(
            reading.surface.entries < reading.files,
            "{layer}: materialised entries are far below the project's file count"
        );
        assert_eq!(reading.surface.fallback, 0, "{layer}: the delta was proved");
        assert_eq!(reading.surface.targeted, 1, "{layer}: one targeted rebuild");
        assert_eq!(
            reading.surface.installed, 1,
            "{layer}: the replacement is published"
        );
        assert_eq!(
            reading.surface.released, 1,
            "{layer}: the replaced generation is released"
        );
        // The publish path's row work: a cold build publishes every row, a
        // reuse publishes nothing, and the fixed fanout edit publishes the
        // fanout — never the project. This is the work-counter half of
        // acceptance 6; the duration is reported separately and never asserted.
        assert_eq!(
            reading.cold.publish_rows, reading.resident_modules,
            "{layer}: the cold publish is the whole table"
        );
        assert_eq!(
            reading.repeat.publish_rows, 0,
            "{layer}: a repeat publishes no row"
        );
        assert_eq!(
            reading.body.publish_rows, 0,
            "{layer}: a body edit publishes no row"
        );
        assert_eq!(
            reading.surface.publish_rows, SCALE_ANCHOR_FANOUT,
            "{layer}: the fixed edit publishes its fanout: {:?}",
            reading.surface
        );
        assert!(
            reading.surface.publish_rows < reading.resident_modules,
            "{layer}: the publish path does not touch every listed module"
        );
        // Publish timing: a reuse publishes nothing and records no duration,
        // while the cold build and the published-surface edit each publish and
        // so record a non-zero one. The magnitude is not asserted — owns
        // the wall-clock judgement.
        assert_eq!(
            reading.repeat.publish_nanos, 0,
            "{layer}: a repeat records no publish duration"
        );
        assert_eq!(
            reading.body.publish_nanos, 0,
            "{layer}: a body edit records no publish duration"
        );
        assert!(
            reading.cold.publish_nanos > 0,
            "{layer}: the cold build records its publish duration"
        );
        assert!(
            reading.surface.publish_nanos > 0,
            "{layer}: the targeted rebuild records its publish duration"
        );
        assert_eq!(
            reading.surface_items, reading.cold_items,
            "{layer}: the surface edit keeps the answer"
        );
    }

    // The size claim proper: the surface edit's work is the same number at
    // every layer, so it does not grow with the unrelated files the layers add.
    for pair in readings.windows(2) {
        let (small, large) = (&pair[0], &pair[1]);
        assert_eq!(
            (
                small.surface.assemblies,
                small.surface.rows,
                small.surface.entries,
                small.surface.publish_rows,
            ),
            (
                large.surface.assemblies,
                large.surface.rows,
                large.surface.entries,
                large.surface.publish_rows
            ),
            "{} -> {}: the surface edit's work is the fanout, not the project",
            small.layer.label(),
            large.layer.label()
        );
    }

    // The largest layer's incremental answer is the forced full rebuild's
    // answer, field for field: the reuse plan never serves a stale row. The
    // incremental generation is read **before** the oracle switch flips, so the
    // comparison is incremental-against-source, not source-against-source.
    let largest = readings.last().expect("at least one layer");
    let incremental = largest.signature_snapshot.import_catalog();
    let before_oracle = largest.signature_snapshot.surface_counters().catalog_builds;
    let forced = largest
        .signature_snapshot
        .clone()
        .with_surface_limits(SurfaceLimits {
            force_full_rebuild: true,
        });
    let forced_items = completion_outcome(
        &forced,
        &largest.probe_uri,
        position_at(&largest.probe_text, largest.probe_offset),
    )
    .items;
    assert_eq!(
        forced_items,
        largest.surface_items,
        "{}: the incremental answer equals the from-source rebuild",
        largest.layer.label()
    );
    let rebuilt = forced.import_catalog();
    assert_eq!(
        rebuilt.stats(),
        incremental.stats(),
        "{}: the row accounting agrees",
        largest.layer.label()
    );
    assert_eq!(
        rebuilt.coverage(),
        incremental.coverage(),
        "{}: coverage agrees",
        largest.layer.label()
    );
    assert!(
        largest.signature_snapshot.surface_counters().catalog_builds > before_oracle,
        "the oracle really rebuilt from source"
    );
}

/// The declaration name an item's label starts with: a rendered label keeps
/// the plain name first.
fn label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}
