//! The cross-slice lifecycle census gate.
//!
//! This target holds **one** test, and that is the point: the lifecycle
//! accounts (`arkts_lsp::metrics::lifecycle`) are process-wide statics, so a
//! census read in a process where other tests are concurrently parsing files
//! observes *their* objects too. A separate integration target is a separate
//! process, which is what makes the absolute counts below meaningful; the other
//! acceptance gates live in `cross_slice_acceptance.rs` and are free to run in
//! parallel with each other.
//!
//! The gate is the issue's memory-structure contract, applied to one session:
//!
//! 1. the **per-request** classes (`AnalysisSnapshot`, `TypeInterner`) are
//!    released with the request that made them — a snapshot or a type arena
//!    that outlives its request is a defect whatever the caches do;
//! 2. the **cache-resident** classes stay **flat** across editor rounds: the
//!    last of the three blocks adds no live object to any of them, which is the
//!    issue's "100 轮编辑/关闭/取消后 live 对象无持续增长". The parse cache
//!    supersedes the open-document revision an edit replaced, so a round leaves
//!    no pinned CST of the generation it superseded (; the pre-fix
//!    growth `1051 -> 1101 -> 1151` is recorded in
//!    `docs/verification.md#cross-slice-acceptance`);
//! 3. the parse cache's **accounted bytes** stay inside the configured layer
//!    budget, across
//!    held-snapshot hold/release pairs;
//! 4. **releasing a held snapshot never adds a live parse**: the live count is
//!    read while the snapshot is held and again after it is dropped, and three
//!    consecutive pairs over one anchor admit at most the one parse the cache
//!    may keep, so a per-release leak would be caught.
//!
//! The corpus is the shared 1k hermetic layer, so this gate runs over the same
//! workload as the other acceptance gates and the report.

use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::query::DEFAULT_PARSE_CACHE_BYTES;
use arkts_lsp::features::completion::completion_outcome;
use arkts_lsp::metrics::lifecycle::LifecycleClass;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::completion_scale::{QueryProbe, ScaleFixture, ScaleLayer};
use arkts_lsp_test_support::coords::{offset_of, position_at};

/// The rounds each block runs; three blocks of this size are the gate.
const BLOCK: i32 = 50;

/// One hundred and fifty rounds of open/edit/request/close in three blocks: the
/// per-request classes come back to nothing, and the last two blocks add no
/// live object at all.
#[test]
fn a_hundred_and_fifty_lifecycle_rounds_do_not_grow_the_census() {
    let mut fixture =
        ScaleFixture::with_cache_budget(ScaleLayer::Scale1k.spec(), LoadBudget::default(), None);
    assert!(fixture.inputs_complete(), "the 1k corpus preloads");
    let probe = fixture
        .corpus
        .probes()
        .first()
        .expect("the corpus plants probes")
        .clone();
    let document = probe.document.clone();
    let path = fixture.root.join(&document);
    let uri = path_to_uri(&path);

    for round in 0..BLOCK {
        lifecycle_round(&mut fixture, &uri, &probe, round);
    }
    let filled = census();
    println!("lifecycle census after {BLOCK} rounds:        {filled:?}");

    for round in BLOCK..(2 * BLOCK) {
        lifecycle_round(&mut fixture, &uri, &probe, round);
    }
    let second = census();
    println!(
        "lifecycle census after {} rounds:       {second:?}",
        2 * BLOCK
    );

    for round in (2 * BLOCK)..(3 * BLOCK) {
        lifecycle_round(&mut fixture, &uri, &probe, round);
    }
    let third = census();
    println!(
        "lifecycle census after {} rounds:       {third:?}",
        3 * BLOCK
    );

    // 1. The per-request classes are released with their request.
    for class in [
        LifecycleClass::AnalysisSnapshot,
        LifecycleClass::TypeInterner,
    ] {
        assert_eq!(
            class.account().reading().live,
            0,
            "{} must be released by the end of the request that made it",
            class.name()
        );
    }

    // 2. The cache-resident classes do **not** keep growing with the round
    //    count: the last block adds nothing to any of them. The parse cache
    //    supersedes the open-document revision an edit replaced (`admit_or_resident`),
    //    so a session's resident parses are flat across rounds instead of
    //    accumulating one pinned CST per round until the byte budget binds
    //    (; the pre-fix numbers `1051 -> 1101 -> 1151` are recorded in
    //    `docs/verification.md#cross-slice-acceptance`). The *first* block is not
    //    compared: it includes the corpus preload, and a one-time lazy
    //    initialization there is not growth. Growth between the second and the
    //    third block is exactly what "no continued growth with rounds" forbids,
    //    and it is what this assertion catches.
    for (class, at_second) in &second {
        let at_third = third
            .iter()
            .find(|(candidate, _)| candidate == class)
            .map(|(_, live)| *live)
            .unwrap_or_else(|| panic!("{class:?} is missing from the third census"));
        assert_eq!(
            at_third,
            *at_second,
            "{} grew over the last {BLOCK} rounds ({at_second} -> {at_third}): a \
             cache-resident class must not keep growing with the round count",
            class.name()
        );
    }

    // 3. The layer's own byte budget is a structural bound, not a measurement.
    let budget = DEFAULT_PARSE_CACHE_BYTES;
    let accounted = fixture.host_mut().parse_cache().resident_bytes();
    assert!(
        accounted <= budget,
        "the parse cache holds {accounted} accounted bytes against a {budget}-byte budget"
    );

    // The hold/release pair, repeated three times over the same anchor. The pair
    // measures live parses **while** the snapshot is held, which is what makes
    // the release claim assertable: the previous assertion was
    // `after <= before.max(after)`, i.e. `after <= after`, a tautology that
    // gated nothing.
    //
    // 1. releasing the snapshot never *adds* a live parse (`after <= during`):
    //    a dropped snapshot can only remove a reference, so a rise here is a
    //    release-path defect;
    // 2. repeating the pair does not accumulate: three pairs over one anchor
    //    admit at most the one parse the cache may keep, so a per-release leak
    //    of one parse each would be caught.
    let position = caret(&fixture, &probe);
    let pairs: Vec<HoldRelease> = (0..3)
        .map(|_| hold_release(&mut fixture, &uri, &path, position))
        .collect();
    println!("hold/release pairs (before, during, after): {pairs:?}");
    for (index, pair) in pairs.iter().enumerate() {
        assert!(
            pair.after <= pair.during,
            "pair {index}: releasing a held snapshot never adds a live parse \
             ({} -> {})",
            pair.during,
            pair.after
        );
    }
    assert_eq!(
        LifecycleClass::AnalysisSnapshot.account().reading().live,
        0,
        "every dropped held snapshot must release it"
    );
    assert!(
        pairs[2].after <= pairs[0].before + 1,
        "three hold/release pairs over one anchor admit at most the one parse the \
         cache may keep ({} -> {}): a leak of one parse per release would show here",
        pairs[0].before,
        pairs[2].after
    );
    assert!(
        fixture.host_mut().parse_cache().resident_bytes() <= DEFAULT_PARSE_CACHE_BYTES,
        "the cache stays inside its budget after the hold/release pairs"
    );
}

/// One hold/release pair over the probe document: hold a snapshot, parse the
/// document through it, drop it, and read the live parse count at each step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HoldRelease {
    /// Live `ParsedFile` instances before the snapshot was taken.
    before: u64,
    /// Live instances while the snapshot was alive and had parsed the document.
    during: u64,
    /// Live instances after the snapshot was dropped.
    after: u64,
}

/// Hold a snapshot, parse `path` through it, release it, and report the live
/// parse count before, during and after.
fn hold_release(
    fixture: &mut ScaleFixture,
    uri: &str,
    path: &std::path::Path,
    position: lsp_types::Position,
) -> HoldRelease {
    let before = LifecycleClass::ParsedFile.account().reading().live;
    let during;
    {
        let host = fixture.host_mut();
        let held = host.snapshot();
        let _ = completion_outcome(&held, uri, position);
        assert!(
            held.parse_file(path).is_some(),
            "the held snapshot parses the probe document"
        );
        during = LifecycleClass::ParsedFile.account().reading().live;
    }
    let after = LifecycleClass::ParsedFile.account().reading().live;
    HoldRelease {
        before,
        during,
        after,
    }
}

/// One lifecycle round: open, edit, one real request, close.
///
/// The request is what makes the census meaningful: a snapshot that performs no
/// query would leave every cache class at zero and the gate vacuous. The edit
/// appends a comment line, so the corpus's needle keeps its offset and the caret
/// the round computes stays valid.
fn lifecycle_round(fixture: &mut ScaleFixture, uri: &str, probe: &QueryProbe, round: i32) {
    let text = fixture.corpus.probe_text(probe);
    let edited = format!("{text}\n// round {round}\n");
    let position = caret(fixture, probe);
    let version = round + 1;
    let host = fixture.host_mut();
    host.open(Document::new(uri.to_owned(), version, text));
    assert!(
        host.change(
            uri,
            version + 1,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: edited.clone(),
            }],
        )
        .is_ok(),
        "round {round}: the edit applies"
    );
    {
        let snapshot = host.snapshot();
        let _ = completion_outcome(&snapshot, uri, position);
    }
    assert!(host.close(uri), "round {round}: the document closes");
}

/// The caret the round asks at: after the probe's planted needle.
fn caret(fixture: &ScaleFixture, probe: &QueryProbe) -> lsp_types::Position {
    let text = fixture.corpus.probe_text(probe);
    let at = offset_of(&text, &probe.needle, probe.occurrence) + probe.needle.len();
    position_at(&text, at)
}

/// The live count of every inventoried lifecycle class.
fn census() -> Vec<(LifecycleClass, u64)> {
    LifecycleClass::ALL
        .iter()
        .map(|class| (*class, class.account().reading().live))
        .collect()
}
