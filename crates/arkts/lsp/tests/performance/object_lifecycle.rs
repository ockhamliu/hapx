//! Object-lifecycle accounting on the production path.
//!
//! # The counting scope, stated
//!
//! [`LifecycleClass`] accounts are **process-wide** (see
//! `crates/arkts/lsp/src/metrics/lifecycle.rs`): a parse pinned by a
//! semantic-cache entry (or by a snapshot that read the lowering) can outlive
//! the host that made it, so the account cannot belong to a host. Every test in this binary therefore
//!
//! * takes [`scope`], the one lock that serializes them, so no two of these
//!   tests overlap their counting window, and
//! * asserts on a **delta** captured inside that window, never on an absolute
//!   count, so the fixture's own constructions (the SDK model, the snapshots a
//!   host hands out) cannot move an assertion.
//!
//! Every case below drives the owning module's real entry point —
//! `AnalysisSnapshot::parse_file`, `AnalysisSnapshot::lowering_of`,
//! `ParseCache::clear`, `ParseCache::insert` under a real budget eviction,
//! `reparse_after_edit`, `TyInterner::new`, `SdkModel::empty` — and never an
//! isomorphic stand-in, which is what the issue's test requirement asks for.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use arkts_lsp::Level;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::query::{ParseCache, ParseKey, ParsedFile, accounted_bytes_of};
use arkts_lsp::analysis::ty::TyInterner;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::metrics::collect::{RequestGauges, read};
use arkts_lsp::metrics::lifecycle::{LifecycleClass, LifecycleReading};
use arkts_lsp::metrics::now_millis;
use arkts_lsp::metrics::proc::STD_PROCESS_READER;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::incremental::{IncrementalCounters, reparse_after_edit};
use arkts_lsp::syntax::{ParseConfig, parse_with_config};
use arkts_lsp::text::{ByteEdit, Document, TextPosition, TextRange, path_to_uri};
use arkts_lsp_test_support::snapshot::empty_project;

const MAIN: &str = "/lifecycle/project/entry/src/main/ets/main.ets";
const MAIN_TEXT: &str = "const main: number = 1;\nconst other: string = 'x';\n";

/// The one lock that serializes this binary's lifecycle windows.
static SCOPE: Mutex<()> = Mutex::new(());

/// The counting scope of one test: the process-wide accounts are shared, so the
/// window is serialized and every assertion is a delta from `before`.
struct Probe {
    class: LifecycleClass,
    before: LifecycleReading,
}

impl Probe {
    fn new(class: LifecycleClass) -> Probe {
        Probe {
            class,
            before: class.reading(),
        }
    }

    fn now(&self) -> LifecycleReading {
        self.class.reading()
    }

    fn created(&self) -> u64 {
        self.now().created - self.before.created
    }

    fn dropped(&self) -> u64 {
        self.now().dropped - self.before.dropped
    }

    /// The live delta, signed, so a leak reports as a positive number instead of
    /// wrapping.
    fn live(&self) -> i64 {
        i64::try_from(self.now().live).unwrap_or(i64::MAX)
            - i64::try_from(self.before.live).unwrap_or(i64::MAX)
    }
}

/// Enter the serialized counting scope.
fn scope() -> std::sync::MutexGuard<'static, ()> {
    SCOPE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A host with a parse cache this test controls and one open document.
fn fixture_host() -> (AnalysisHost, Arc<ParseCache>, Arc<MemLoaderIo>) {
    let io = Arc::new(MemLoaderIo::new());
    let cache = Arc::new(ParseCache::new(usize::MAX));
    let mut host = AnalysisHost::with_loader_io(
        empty_project("object-lifecycle"),
        Arc::new(SdkModel::empty()),
        Arc::clone(&io) as Arc<dyn arkts_lsp::base_db::LoaderIo>,
    )
    .with_parse_cache(Arc::clone(&cache));
    host.open(Document::new(path_to_uri(Path::new(MAIN)), 1, MAIN_TEXT));
    (host, cache, io)
}

#[test]
fn a_parse_is_created_once_and_released_once_however_many_arcs_hold_it() {
    let _scope = scope();
    let (host, cache, _io) = fixture_host();
    let parses = Probe::new(LifecycleClass::ParseOutput);
    let files = Probe::new(LifecycleClass::ParsedFile);

    let snapshot = host.snapshot();
    let parsed = snapshot
        .parse_file(Path::new(MAIN))
        .expect("an open document parses");
    assert_eq!(parses.created(), 1, "one parse result for one parse");
    assert_eq!(files.created(), 1, "one cache unit for one parse");
    assert_eq!(parses.live(), 1);
    assert_eq!(files.live(), 1);

    // Arc clones are refcount bumps: not one new underlying object, and not one
    // new final release either.
    let clones: Vec<Arc<ParsedFile>> = (0..8).map(|_| Arc::clone(&parsed)).collect();
    assert_eq!(parses.created(), 1, "an Arc clone is not a construction");
    assert_eq!(parses.live(), 1, "an Arc clone is not a second instance");
    drop(clones);
    assert_eq!(parses.live(), 1, "the surviving handle still owns it");

    cache.clear();
    drop(parsed);
    let released = parses.live();
    drop(snapshot);
    let after = parses.now();
    assert_eq!(parses.created(), 1);
    assert!(parses.dropped() >= 1, "the final release was recorded");
    // The cache holds no reference any more, so dropping the whole fixture must
    // return the account to its baseline.
    drop(cache);
    drop(host);
    assert_eq!(
        parses.now().live,
        parses.before.live,
        "an unreferenced parse is fully released ({released} before the fixture drop)"
    );
    assert_eq!(files.created(), 1);
    assert!(after.dropped >= 1);
}

#[test]
fn a_budget_eviction_counts_the_admission_and_records_the_evicted_release() {
    let _scope = scope();
    let files = Probe::new(LifecycleClass::ParsedFile);
    let parses = Probe::new(LifecycleClass::ParseOutput);
    let config = ParseConfig::arkts();
    let key_for = |index: usize| ParseKey {
        path: PathBuf::from(format!("/lifecycle/evict{index}.ets")),
        input_revision: Some(1),
        file_revision: Some(1),
        source_root: None,
        config,
    };
    let unit = |key: ParseKey| {
        Arc::new(ParsedFile::new(
            Arc::new(parse_with_config(MAIN_TEXT, config)),
            MAIN_TEXT.into(),
            Arc::new(key),
        ))
    };
    // The budget is the *measured* size of one entry plus half of it, so the
    // second admission cannot fit beside the first and the policy must evict.
    // Deriving it from the cache's own accounting keeps the fixture honest if
    // the account changes; both keys have the same path length, config and
    // text, so both entries are charged exactly this size.
    let first = unit(key_for(0));
    let one = accounted_bytes_of(&key_for(0), &first);
    assert!(one > 0, "an entry has a positive accounted size");
    let cache = ParseCache::new(one + one / 2);

    cache.insert(key_for(0), first);
    assert_eq!(cache.stats().entries, 1, "one entry fits");
    assert_eq!(cache.stats().evictions, 0, "nothing was evicted yet");
    assert_eq!(files.created(), 1);
    assert_eq!(files.live(), 1);
    assert_eq!(parses.live(), 1);

    cache.insert(key_for(1), unit(key_for(1)));
    assert_eq!(files.created(), 2, "the admission is a construction");
    assert_eq!(parses.created(), 2, "each unit owns its own parse");
    assert_eq!(cache.stats().evictions, 1, "the policy evicted the first");
    assert_eq!(cache.stats().entries, 1, "only the resident unit is left");
    assert_eq!(
        files.dropped(),
        1,
        "the eviction is the unit's last release"
    );
    assert_eq!(files.live(), 1, "the resident unit is still owned");
    assert_eq!(parses.dropped(), 1);
    assert_eq!(parses.live(), 1);
}

#[test]
fn a_cache_clear_keeps_what_a_snapshot_pins_and_the_release_falls_on_the_last_owner() {
    let _scope = scope();
    let (host, cache, _io) = fixture_host();
    let parses = Probe::new(LifecycleClass::ParseOutput);
    let lowerings = Probe::new(LifecycleClass::LoweredFile);

    let snapshot = host.snapshot();
    let parsed = snapshot
        .parse_file(Path::new(MAIN))
        .expect("an open document parses");
    // The published-inputs view is the snapshot the host holds for the current
    // revision; the host's semantic cache is what pins a parse outside the parse
    // cache.
    let view = host.published_inputs_for(&snapshot);
    let lowered = view.lowering_of(&parsed);
    assert_eq!(cache.stats().entries, 1, "the parses are cached");
    assert_eq!(lowerings.created(), 1, "one file lowered once");
    assert_eq!(lowerings.live(), 1);

    cache.clear();
    assert_eq!(cache.stats().entries, 0, "the cache holds nothing now");
    let pins = host
        .snapshot_pin_stats()
        .expect("the host holds the published-inputs view");
    assert_eq!(
        pins.cache_external_pinned_entries, 1,
        "the snapshot pins a parse the cache no longer holds"
    );
    assert!(pins.pinned_parse_bytes > 0, "{pins:?}");
    // The document reports exactly that reading.
    let document = read(
        Level::Detailed,
        &host,
        RequestGauges::new(4, 0, 0),
        &STD_PROCESS_READER,
        now_millis(),
    );
    let entry = lifecycle_entry(&document, LifecycleClass::ParseOutput);
    assert_eq!(entry["held_by_snapshot"]["value"], 1, "{entry}");
    assert_eq!(entry["held_by_snapshot"]["unit"], "count");

    // Drop every handle this test holds: the host's own published-inputs view
    // is the only owner left, and the account stays up.
    drop(parsed);
    drop(lowered);
    drop(view);
    drop(snapshot);
    assert_eq!(
        parses.live(),
        1,
        "the host's published-inputs view still owns the parse"
    );

    // Releasing the host releases the view, and with it the parse.
    drop(cache);
    drop(host);
    assert_eq!(
        parses.live(),
        0,
        "the final release followed the last owner"
    );
    assert_eq!(parses.created(), 1);
    assert_eq!(parses.dropped(), 1);
    assert_eq!(parses.now().live, parses.before.live);
}

#[test]
fn a_lowering_is_created_once_and_shared_by_every_reader_until_the_cache_releases_it() {
    let _scope = scope();
    let (host, _cache, _io) = fixture_host();
    let lowerings = Probe::new(LifecycleClass::LoweredFile);
    let snapshot = host.snapshot();
    let parsed = snapshot
        .parse_file(Path::new(MAIN))
        .expect("an open document parses");

    let first = snapshot.lowering_of(&parsed);
    let second = snapshot.lowering_of(&parsed);
    assert!(
        Arc::ptr_eq(&first, &second),
        "the memo answers the same value"
    );
    assert_eq!(lowerings.created(), 1, "one lowering, two readers");
    assert_eq!(lowerings.live(), 1);

    // A value clone of the lowering shares the account: it is the same
    // ItemTree/DefMap pair, not a second lowering.
    let value_clone = (*first).clone();
    assert_eq!(
        lowerings.created(),
        1,
        "a value clone is not a construction"
    );
    assert_eq!(lowerings.live(), 1, "a value clone is not an instance");
    drop(value_clone);
    assert_eq!(lowerings.live(), 1, "the memo entry still owns it");

    // A **second snapshot of the same host** is a semantic hit: the host owns
    // the memo since, so a new request reuses the value instead of
    // lowering the file again.
    let other = host.snapshot();
    let other_parsed = other
        .parse_file(Path::new(MAIN))
        .expect("the same open document parses");
    let third = other.lowering_of(&other_parsed);
    assert!(
        Arc::ptr_eq(&first, &third),
        "a new snapshot reads the host's lowering"
    );
    assert_eq!(
        lowerings.created(),
        1,
        "a new snapshot does not lower the file again"
    );

    drop(first);
    drop(second);
    drop(third);
    drop(other_parsed);
    drop(other);
    drop(parsed);
    drop(snapshot);
    assert_eq!(
        lowerings.live(),
        1,
        "the host's semantic cache is the remaining owner"
    );
    host.semantic_cache().clear();
    assert_eq!(
        lowerings.live(),
        0,
        "clearing the cache releases the last owner"
    );
    assert!(lowerings.dropped() >= 1);
    drop(host);
    assert_eq!(lowerings.now().live, lowerings.before.live);
}

#[test]
fn a_type_arena_and_an_sdk_model_are_counted_by_their_own_constructors() {
    let _scope = scope();
    let interners = Probe::new(LifecycleClass::TypeInterner);
    {
        let arena = TyInterner::new();
        assert_eq!(interners.created(), 1);
        assert_eq!(interners.live(), 1);
        drop(arena);
    }
    assert_eq!(interners.live(), 0, "the arena is released with its owner");
    assert_eq!(interners.dropped(), 1);

    let models = Probe::new(LifecycleClass::SdkModel);
    let model = SdkModel::empty();
    assert_eq!(models.created(), 1);
    assert_eq!(models.live(), 1);
    // The host and every snapshot hold the model through an Arc; a value clone
    // shares the account rather than fabricating a second model.
    let shared = model.clone();
    assert_eq!(models.created(), 1);
    assert_eq!(models.live(), 1);
    drop(shared);
    assert_eq!(models.live(), 1);
    drop(model);
    assert_eq!(models.live(), 0);
    assert_eq!(models.dropped(), 1);
}

#[test]
fn an_object_created_before_a_collection_is_released_after_it() {
    let _scope = scope();
    let (host, cache, _io) = fixture_host();
    let parses = Probe::new(LifecycleClass::ParseOutput);
    let snapshot = host.snapshot();
    let parsed = snapshot
        .parse_file(Path::new(MAIN))
        .expect("an open document parses");

    // A collection at `off` observes nothing and resets nothing: the account is
    // maintained by the object's own construction and release, never by the
    // sampler, so there is no enable-time baseline to wrong-foot.
    let off = read(
        Level::Off,
        &host,
        RequestGauges::new(4, 0, 0),
        &STD_PROCESS_READER,
        now_millis(),
    );
    let entry = lifecycle_entry(&off, LifecycleClass::ParseOutput);
    assert_eq!(
        entry["instances_live"]["value"],
        serde_json::Value::Null,
        "an off collection reads nothing"
    );
    assert_eq!(parses.live(), 1, "and does not disturb the account");

    drop(parsed);
    cache.clear();
    drop(snapshot);
    drop(cache);
    drop(host);
    assert_eq!(
        parses.live(),
        0,
        "the release is recorded with sampling off"
    );
    assert_eq!(parses.dropped(), 1);
}

#[test]
fn the_deep_cst_walk_counts_a_shared_subtree_once() {
    let _scope = scope();
    let config = ParseConfig::arkts();
    // The top-level kinds `syntax::incremental` may reparse on their own are
    // declarations whose first and last token fix their span; `function` is one
    // of them and `const` is deliberately not.
    let text = "function a(): number { return 1; }\nfunction b(): number { return 2; }\nfunction c(): number { return 3; }\n";
    let previous = parse_with_config(text, config);
    // One ranged edit inside the first item: every other top-level element is
    // spliced in as the same `Arc` the previous tree held, so the two parses
    // share their subtrees by construction (`syntax/incremental.rs`).
    let digit = text.find('1').expect("the fixture holds the digit");
    let edit = ByteEdit::new(
        TextRange::new(
            TextPosition::from(u32::try_from(digit).expect("fits")),
            TextPosition::from(u32::try_from(digit + 1).expect("fits")),
        ),
        "10".to_owned(),
    );
    let counters = IncrementalCounters::new();
    let outcome = reparse_after_edit(&counters, &previous, text, &edit, config);
    assert!(
        outcome.decision.is_incremental(),
        "the fixture must be spliced rather than re-parsed whole, or the test proves nothing: {:?}",
        outcome.decision
    );
    let edited_text = "function a(): number { return 10; }\nfunction b(): number { return 2; }\nfunction c(): number { return 3; }\n";

    let cache = ParseCache::new(usize::MAX);
    for (index, (parsed_text, output)) in [(text, previous), (edited_text, outcome.output)]
        .into_iter()
        .enumerate()
    {
        let key = ParseKey {
            path: std::path::PathBuf::from(format!("/lifecycle/shared{index}.ets")),
            input_revision: Some(1),
            file_revision: Some(1),
            source_root: None,
            config,
        };
        let unit = Arc::new(ParsedFile::new(
            Arc::new(output),
            parsed_text.into(),
            Arc::new(key.clone()),
        ));
        cache.insert(key, unit);
    }

    let stats = cache.cst_stats();
    assert_eq!(stats.walked_entries, 2, "{stats:?}");
    assert!(
        stats.nodes_visited > stats.distinct_nodes,
        "two parses that share subtrees must visit a shared node twice and count it once: {stats:?}"
    );
    assert!(
        stats.distinct_nodes >= 2,
        "each parse's root is its own node: {stats:?}"
    );
    // One handle per visited edge plus one per walked root.
    assert_eq!(stats.node_handles, stats.nodes_visited, "{stats:?}");
    assert!(stats.container_elements > 0, "{stats:?}");
    assert!(stats.tokens > 0, "{stats:?}");
    // The deduplicated estimate charges a shared subtree once, where the cache's
    // per-entry accounting charges it to every entry that holds it.
    assert!(
        stats.estimated_bytes <= cache.stats().accounted_bytes,
        "deduplicated estimate {} must not exceed the per-entry charge {}",
        stats.estimated_bytes,
        cache.stats().accounted_bytes
    );
    assert!(stats.estimated_bytes > 0, "{stats:?}");
}

/// One class's entry in a document's lifecycle section.
fn lifecycle_entry(
    document: &arkts_lsp::metrics::RuntimeStats,
    class: LifecycleClass,
) -> serde_json::Value {
    let value: serde_json::Value =
        serde_json::from_str(&document.to_json().expect("a document serializes"))
            .expect("the document is JSON");
    let classes = value["lifecycle"]["classes"]
        .as_array()
        .expect("the lifecycle section is a class list");
    classes
        .iter()
        .find(|entry| entry["class"] == class.name())
        .unwrap_or_else(|| panic!("{} is in the class list", class.name()))
        .clone()
}
