//! the shared immutable text generation and the derived-memory
//! policy that bounds what a snapshot retains outside the parse cache.
//!
//! Two contracts are pinned here, both measured rather than asserted by shape:
//!
//! 1. **one text generation per file.** A closed file's input, the parse the
//!    cache computes from it, the module a load builds over that parse and
//!    every `snapshot.text*` read share **one** `Arc<str>` allocation and
//!    **one** [`LineIndex`], and the sharing is proven by pointer identity
//!    ([`FileText::shares_text_with`]/[`shares_line_index_with`]) rather than
//!    by equal bytes — a copy that happens to be equal is exactly the defect
//!    this file exists to catch.
//! 2. **a declared bound on pinned derived memory.** A semantic-cache entry
//!    holds the parse it was computed from
//!    ([`SemanticCacheStats`](arkts_lsp::analysis::semantic_cache::SemanticCacheStats)),
//!    so the host's semantic cache pins CST that the parse cache's own
//!    accounting does not count. The cache has a byte budget and evicts
//!    least-recently-used entries, so a long request — 100 rounds of open, edit,
//!    jump and close — reaches a steady state instead of growing.
//!
//! Everything is hermetic: a [`MemLoaderIo`] holds the "disk", every fixture is
//! in memory, and no test reads a real SDK or the network.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::query::{LoweredFile, ParseKey, ParsedFile};
use arkts_lsp::analysis::semantic_cache::SemanticCache;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::syntax::{ParseConfig, parse_with_config};
use arkts_lsp::text::{Document, FileText, LineIndex, TextPosition};
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::snapshot::{host_with, single_module_project};

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/project";
const ETS: &str = "/project/entry/src/main/ets";
const LIB: &str = "/project/entry/src/main/ets/lib.ets";
const PAGE: &str = "/project/entry/src/main/ets/page.ets";

const LIB_TEXT: &str =
    "export const helper = 1;\nexport function twice(n: number): number {\n  return n * 2;\n}\n";

/// An ArkUI page with astral characters, so the shared line index is asked for
/// real UTF-16 answers and not only for its existence.
const PAGE_TEXT: &str =
    "struct Page {\n  build() {\n    Column() {\n      Text('hi 😀 there')\n    }\n  }\n}\n";

fn project() -> Arc<ProjectModel> {
    single_module_project(
        Path::new(ROOT),
        Path::new(ETS),
        &[],
        SdkVersions::default(),
        "shared-text",
    )
}

/// A host whose in-memory "disk" holds `lib.ets` and `page.ets`.
fn host() -> AnalysisHost {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(LIB, LIB_TEXT);
    io.add_file(PAGE, PAGE_TEXT);
    host_with(project(), io)
}

fn input_text(snapshot: &AnalysisSnapshot, path: &str) -> FileText {
    snapshot
        .file_input(Path::new(path))
        .expect("the load published the input")
        .text
        .clone()
}

fn parse_of(snapshot: &AnalysisSnapshot, path: &str) -> Arc<ParsedFile> {
    snapshot
        .parse_file(Path::new(path))
        .expect("the file has a parse config and published text")
}

// ------------------------------------------------------- one generation

/// The closed-file chain: input → parse → module reads one allocation and one
/// line index.
#[test]
fn a_closed_file_shares_one_generation_across_input_parse_and_module() {
    let mut host = host();
    let report = host.load_reachable(&[PathBuf::from(LIB)]);
    assert!(report.failures.is_empty(), "the fixture publishes cleanly");
    let snapshot = host.snapshot();

    let published = input_text(&snapshot, LIB);
    let parsed = parse_of(&snapshot, LIB);
    let module = ModuleGraph::new(&snapshot)
        .load(Path::new(LIB))
        .expect("the load reaches the published file");

    assert!(
        parsed.text.shares_text_with(&published),
        "the parse retains the published allocation, not a copy of it"
    );
    assert!(
        module.document.file_text().shares_text_with(&parsed.text),
        "the loaded module reads the parse's own generation"
    );

    // Nobody has asked for a position yet, so no index exists.
    assert!(
        !published.shares_line_index_with(&parsed.text),
        "the index is built lazily, not at construction"
    );
    // The first ask publishes it to every holder of the generation.
    let position = module
        .document
        .line_index()
        .position(module.document.text(), TextPosition::new(7));
    assert_eq!(position.line, 0);
    assert!(
        published.shares_line_index_with(module.document.file_text()),
        "the input, the parse and the module share one line index"
    );
    assert!(
        parsed.text.shares_line_index_with(&published),
        "and the parse's handle is that same generation"
    );

    // A second load of the same file reuses the cached parse, so it makes no
    // second generation either.
    let again = ModuleGraph::new(&snapshot)
        .load(Path::new(LIB))
        .expect("the second load answers");
    assert!(
        again.document.file_text().shares_text_with(&published),
        "a second load shares the first load's generation"
    );
}

/// The overlay chain: document → parse → module, and the per-request text read.
#[test]
fn an_open_document_shares_one_generation_across_overlay_parse_and_module() {
    let mut host = host();
    host.load_reachable(&[PathBuf::from(LIB)]);
    host.open(Document::from_path(
        uri(PAGE),
        Path::new(PAGE),
        1,
        PAGE_TEXT,
    ));
    let snapshot = host.snapshot();

    let overlay = host
        .document(&uri(PAGE))
        .expect("the document is open")
        .doc
        .file_text()
        .clone();
    let parsed = parse_of(&snapshot, PAGE);
    let module = ModuleGraph::new(&snapshot)
        .load(Path::new(PAGE))
        .expect("the load reaches the open overlay");

    assert!(
        parsed.text.shares_text_with(&overlay),
        "the overlay parse retains the document's own bytes"
    );
    assert!(
        module.document.file_text().shares_text_with(&overlay),
        "the module reads the overlay's generation"
    );

    // The request-time text read is the same allocation, twice over: no call
    // copies the file (`Arc::from(document.text())` used to).
    let first = snapshot
        .text_for_path(Path::new(PAGE))
        .expect("overlay text");
    let second = snapshot
        .text_for_path(Path::new(PAGE))
        .expect("overlay text");
    assert!(Arc::ptr_eq(&first, &second), "no per-request copy");
    assert!(
        Arc::ptr_eq(&first, &overlay.shared()),
        "the read hands out the overlay's own allocation"
    );
    let by_id = snapshot
        .file_id(&uri(PAGE))
        .and_then(|file_id| snapshot.text(file_id))
        .expect("the same text by identity");
    assert!(Arc::ptr_eq(&by_id, &first));
}

/// A position query over the shared index answers exactly as it does over an
/// index built privately, including past an astral character.
#[test]
fn a_position_query_over_the_shared_index_answers_the_same() {
    let text = FileText::from(PAGE_TEXT);
    let clone = text.clone();
    // The first ask builds the index on the shared generation...
    let _ = clone.line_index();
    assert!(
        text.shares_line_index_with(&clone),
        "one generation, one line index"
    );

    let left = Document::from_file_text(uri(PAGE), 1, text.clone());
    let right = Document::from_file_text(uri(PAGE), 2, clone.clone());
    assert!(left.file_text().shares_text_with(right.file_text()));
    assert!(left.file_text().shares_line_index_with(right.file_text()));

    // ...and a generation built **with** an index keeps it rather than
    // rebuilding, which is the edit path's constructor.
    let prebuilt = FileText::with_line_index(text.shared(), LineIndex::new(PAGE_TEXT));
    assert_eq!(prebuilt.line_index(), left.line_index());

    let astral = PAGE_TEXT
        .find('😀')
        .expect("the fixture has an astral char")
        + '😀'.len_utf8();
    for document in [&left, &right] {
        let position = document
            .line_index()
            .position(document.text(), TextPosition::new(astral as u32));
        assert_eq!(position.line, 3, "the astral char is on line 3");
        assert_eq!(position.character, 17, "UTF-16 code units, not bytes");
        assert_eq!(
            document.line_index().offset(document.text(), position),
            TextPosition::new(astral as u32),
            "the round trip is exact over the shared index"
        );
    }
}

// ------------------------------------------------------- generation immutability

/// An edit publishes a **new** generation; the handle a reader already holds
/// keeps reading the bytes it was handed.
#[test]
fn an_edit_publishes_a_new_generation_and_leaves_the_old_one_intact() {
    let mut document = Document::from_path(uri(PAGE), Path::new(PAGE), 1, PAGE_TEXT);
    let before = document.file_text().clone();

    document
        .apply_changes(
            2,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "struct Page {}\n".to_string(),
            }],
        )
        .expect("a full replacement applies");

    assert_eq!(document.text(), "struct Page {}\n");
    assert_eq!(
        before.text(),
        PAGE_TEXT,
        "the previous generation is immutable: an existing reader is unaffected"
    );
    assert!(
        !before.shares_text_with(document.file_text()),
        "the edit did not mutate the old allocation into the new text"
    );
    assert_eq!(before.len(), PAGE_TEXT.len());
}

/// A snapshot is frozen over its generations: a later edit is a **different**
/// snapshot's text and the older snapshot still answers from its own.
#[test]
fn an_older_snapshot_keeps_answering_from_its_own_generation() {
    let mut host = host();
    host.load_reachable(&[PathBuf::from(LIB)]);
    host.open(Document::from_path(
        uri(PAGE),
        Path::new(PAGE),
        1,
        PAGE_TEXT,
    ));
    let first = host.snapshot();
    let first_text = first.text_for_path(Path::new(PAGE)).expect("overlay text");

    host.change(
        &uri(PAGE),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "struct Page { build() {} }\n".to_string(),
        }],
    )
    .expect("the edit applies");
    let second = host.snapshot();
    let second_text = second.text_for_path(Path::new(PAGE)).expect("overlay text");

    assert_ne!(first_text.as_ref(), second_text.as_ref());
    assert!(
        !Arc::ptr_eq(&first_text, &second_text),
        "an edit is a new generation, not a shared mutable buffer"
    );
    assert_eq!(
        first.text_for_path(Path::new(PAGE)).expect("overlay text"),
        first_text,
        "the older snapshot still answers from the text it captured"
    );
    assert_eq!(
        first
            .parse_file(Path::new(PAGE))
            .expect("the older snapshot still parses")
            .text
            .text(),
        PAGE_TEXT
    );
}

// ------------------------------------------------------- the derived-memory bound

/// The cache caps what it pins and evicts least-recently-used entries; a
/// zero-byte budget pins nothing.
#[test]
fn the_semantic_cache_pins_no_more_than_its_byte_budget() {
    let config = ParseConfig::arkts();
    let files: Vec<Arc<ParsedFile>> = (0..8)
        .map(|index| {
            let text = format!(
                "export function f{index}(n: number): number {{\n  return n + {index};\n}}\n"
            );
            unit(&text, &format!("/budget/f{index}.ets"), config)
        })
        .collect();
    let build = |file: &Arc<ParsedFile>| {
        let file = file.clone();
        move || Arc::new(LoweredFile::lower(&file.output))
    };

    // One entry's accounted bytes, measured on a cache that may hold it.
    let single = SemanticCache::new(usize::MAX);
    single.lowering(&files[0], None, build(&files[0]));
    assert_eq!(single.len(), 1);
    let one = single.resident_bytes();
    assert!(one > 0, "an entry costs bytes");
    assert!(
        single.pinned_parse_bytes() < one,
        "the pinned parse is part of the charge, and the shell is the rest"
    );

    // A zero-byte budget refuses admission: nothing is retained or evicted.
    let probe = SemanticCache::new(0);
    probe.lowering(&files[0], None, build(&files[0]));
    assert_eq!(probe.len(), 0, "a zero-byte budget retains no entry at all");
    assert_eq!(probe.pinned_parse_bytes(), 0);
    assert_eq!(
        probe.stats().evictions,
        0,
        "a zero budget refuses admission instead of inserting and evicting"
    );

    // A budget of a bit over three entries holds three and evicts the rest in
    // use order.
    let budget = 3 * one + one / 2;
    let cache = SemanticCache::new(budget);
    for file in &files {
        cache.lowering(file, None, build(file));
    }
    assert!(
        cache.pinned_parse_bytes() <= budget,
        "pinned parse bytes {} exceed the {budget}-byte budget",
        cache.pinned_parse_bytes()
    );
    assert!(
        cache.resident_bytes() <= budget,
        "the charged total stays inside the budget"
    );
    assert!(
        cache.len() <= 3,
        "at most three entries fit, measured {}",
        cache.len()
    );
    assert!(
        cache.stats().evictions >= files.len() - 3,
        "the rest were evicted"
    );
    assert_eq!(
        cache.stats().superseded,
        0,
        "eight distinct paths supersede nothing"
    );

    // The oldest entry is the one that went first: asking again is a build,
    // because the value is no longer resident.
    let oldest = cache.lowering(&files[0], None, build(&files[0]));
    assert_eq!(
        oldest.source,
        arkts_lsp::analysis::semantic_cache::ProvidedFrom::Built,
        "the least recently used entry is the first evicted"
    );
    let newest = cache.lowering(&files[7], None, || panic!("the newest entry is resident"));
    assert_eq!(
        newest.source,
        arkts_lsp::analysis::semantic_cache::ProvidedFrom::Resident,
        "the most recently used entry is still resident"
    );
}

/// One parsed unit filed under `path`, as the parse entry would file it.
fn unit(text: &str, path: &str, config: ParseConfig) -> Arc<ParsedFile> {
    let key = ParseKey {
        path: PathBuf::from(path),
        input_revision: Some(1),
        file_revision: Some(1),
        source_root: None,
        config,
    };
    Arc::new(ParsedFile::new(
        Arc::new(parse_with_config(text, config)),
        FileText::from(text),
        Arc::new(key),
    ))
}

/// A parse the cache still holds is **not** cache-external retention; once the
/// cache evicts it, the memo's pin is the owner that keeps the CST alive.
#[test]
fn a_cache_resident_parse_is_not_counted_as_cache_external_retention() {
    let mut host = host();
    host.load_reachable(&[PathBuf::from(LIB)]);
    let snapshot = host.snapshot();
    let parsed = parse_of(&snapshot, LIB);
    // A load is what memoizes the lowering, so the memo pins the parse now.
    let module = ModuleGraph::new(&snapshot)
        .load(Path::new(LIB))
        .expect("the load reaches the published file");
    let _ = module.document.line_index().line_count();

    assert!(
        snapshot.pinned_parse_bytes() > 0,
        "the memo pins the parse it lowered"
    );
    assert_eq!(
        snapshot.cache_external_pinned_parse_bytes(),
        0,
        "the cache still holds that very parse, so the pin adds no retention"
    );

    // Evict the cache. The memo's key still holds the parse, which is exactly
    // the retention the cache's own `resident_bytes` cannot report.
    snapshot.parse_cache().clear();
    assert_eq!(snapshot.parse_cache().resident_bytes(), 0);
    let external = snapshot.cache_external_pinned_parse_bytes();
    assert!(
        snapshot.pinned_parse_bytes() > 0,
        "the snapshot still pins the parse the cache dropped"
    );
    assert_eq!(
        external,
        snapshot.pinned_parse_bytes(),
        "with the cache empty every pinned parse is cache-external"
    );
    assert!(
        external >= parsed.text.len(),
        "the cache-external pin accounts at least the parse's source bytes ({external} < {})",
        parsed.text.len()
    );
}

/// One hundred rounds of open, edit, jump and close reach a steady state: the
/// cache's accounted bytes and the snapshot's pinned parses stay inside their
/// declared bounds and stop growing.
#[test]
fn a_hundred_edit_jump_close_rounds_retain_a_bounded_steady_state() {
    // A small cache budget makes the bound tight enough that a leak would be
    // visible in a hundred rounds; the lowering memo inherits it.
    let mut host = host().with_parse_cache_budget(64 * 1024);
    host.load_reachable(&[PathBuf::from(LIB), PathBuf::from(PAGE)]);
    let cache_budget = host.snapshot().parse_cache().budget_bytes();

    let page_uri = uri(PAGE);
    let mut samples: Vec<(usize, usize)> = Vec::new();
    let mut text = PAGE_TEXT.to_string();
    for round in 0..100usize {
        // Every round's text is the **same length** (a three-digit round
        // number), so the parse accounting is comparable round to round and a
        // size drift cannot masquerade as growth.
        let next = format!(
            "struct Page {{\n  build() {{\n    Column() {{\n      Text('round {round:03} 😀')\n    }}\n  }}\n}}\n"
        );
        let version = 2 * round as i32 + 1;
        host.open(Document::from_path(
            page_uri.clone(),
            Path::new(PAGE),
            version,
            text.clone(),
        ));
        host.change(
            &page_uri,
            version + 1,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: next.clone(),
            }],
        )
        .expect("each full replacement applies");

        // The "jump": a parse of the edited overlay plus the module load a
        // position query performs, both over the open document.
        let snapshot = host.snapshot();
        assert!(
            snapshot.parse_file(Path::new(PAGE)).is_some(),
            "round {round}: the overlay parses"
        );
        assert!(
            ModuleGraph::new(&snapshot).load(Path::new(PAGE)).is_some(),
            "round {round}: the jump target loads"
        );
        let cache = snapshot.parse_cache().resident_bytes();
        let pinned = snapshot.pinned_parse_bytes();
        assert!(
            snapshot.cache_external_pinned_parse_bytes() <= pinned,
            "round {round}: the cache-external pin is a subset of the whole pin"
        );
        assert!(
            cache <= cache_budget,
            "round {round}: the cache exceeded its budget ({cache} > {cache_budget})"
        );
        assert!(
            pinned <= cache_budget,
            "round {round}: pinned parses exceeded the memo's budget ({pinned})"
        );
        samples.push((cache, pinned));

        // Close: the overlay goes away, the file falls back to the published
        // input, and the next round opens it again.
        host.close(&page_uri);
        text = next;
    }

    // The steady state is reached, not merely bounded: the second half of the
    // run has a maximum no larger than the first half's, so nothing accumulates
    // monotonically across rounds.
    let (early, late) = samples.split_at(50);
    let peak = |window: &[(usize, usize)]| {
        window
            .iter()
            .map(|(cache, pinned)| cache + pinned)
            .max()
            .unwrap_or(0)
    };
    assert!(
        peak(late) <= peak(early),
        "the second half's retained bytes ({}) grew past the first half's ({})",
        peak(late),
        peak(early)
    );
    let last = *samples.last().expect("a hundred samples");
    assert_eq!(
        last,
        samples[samples.len() - 2],
        "the last two rounds retain the same bytes, so the run is steady"
    );
}
