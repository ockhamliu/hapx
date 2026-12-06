//! Per-owner HIR reuse across one body edit.
//!
//! The contract this file pins, one test per shape the issue names:
//!
//! * **success** — editing one top-level body (or one class member body) lowers
//!   that owner again and clones every untouched sibling's HIR; a pure
//!   prefix/whitespace insertion rebases every owner without lowering any.
//! * **boundary** — a nested body is part of its owning HIR unit (editing it
//!   rebuilds the owner, not the file); an empty body that gains a statement
//!   changes the def set and falls closed.
//! * **failure** — a changed top-level item structure, a rename, and a recovery
//!   parse each fail closed to a whole-file rebuild.
//! * **recovery** — after a recovery generation (which seeds nothing) the
//!   repair reuses the last clean predecessor.
//! * **equality** — every incremental map equals a cold rebuild of the same
//!   text, including the diagnostics the check pipeline derives from it.
//! * **budget/cancellation/multi-consumer** — cache off and a tiny budget keep
//!   the answers and disable reuse; a cancelled ask neither uses nor seeds the
//!   source; every consumer of one generation shares one map.
//! * **cleanup** — at most one predecessor per path, superseded by the next
//!   edit, and `clear()` releases it without invalidating handed-out maps.
//!
//! Every fixture is hermetic: a [`MemLoaderIo`] holds the "disk".

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::body::BodyMap;
use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::infer::expr_type_in_file;
use arkts_lsp::analysis::semantic_cache::SemanticCacheStats;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::cancel::CancelToken;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::text::{Document, FileText, LanguageKind, TextPosition, TextRange, path_to_uri};
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::snapshot::host_with;

const ROOT: &str = "/project";
const ETS: &str = "/project/entry/src/main/ets";
const MAIN: &str = "/project/entry/src/main/ets/main.ets";
const DEFAULT_BUDGET: usize = 256 * 1024 * 1024;

const ALPHA: &str = "export function alpha(): number {\n  return 1;\n}\n";
const BETA: &str = "export function beta(): number {\n  return 2;\n}\n";
const PAIR: &str = "export class Pair {\n  one(): number {\n    return 10;\n  }\n\n  two(): number {\n    return 20;\n  }\n}\n";
const GAMMA: &str = "export const gamma: number = 3;\n";

fn source() -> String {
    format!("{ALPHA}\n{BETA}\n{PAIR}\n{GAMMA}")
}

fn single_root_project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS),
            language: LanguageKind::ArkTs,
            dependencies: Default::default(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "owner-hir-reuse".to_string(),
    })
}

/// A fresh host over one file: the cold rebuild every incremental answer is
/// compared against. `budget` overrides the semantic cache budget.
fn host_over(text: &str, budget: Option<usize>) -> AnalysisHost {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, text);
    let mut host = host_with(single_root_project(), io);
    if let Some(budget) = budget {
        host = host.with_semantic_cache_budget(budget);
    }
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(report.failures.is_empty(), "the fixture loads");
    host
}

fn open(host: &mut AnalysisHost, text: &str) {
    host.open_document(Document::from_path(uri(MAIN), Path::new(MAIN), 1, text));
}

fn change(host: &mut AnalysisHost, revision: i32, text: &str) {
    host.change(
        &uri(MAIN),
        revision,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.to_string(),
        }],
    )
    .expect("the edit applies");
}

fn body_map(snapshot: &AnalysisSnapshot) -> Arc<BodyMap> {
    let file = snapshot
        .file_id(&uri(MAIN))
        .unwrap_or_else(|| panic!("{MAIN} is a published input"));
    let parsed = snapshot
        .parse_id(file)
        .unwrap_or_else(|| panic!("{MAIN} parses"));
    snapshot.body_map_of(&parsed)
}

fn cold_body_map(text: &str) -> Arc<BodyMap> {
    let host = host_over(text, None);
    body_map(&host.snapshot())
}

fn stats(host: &AnalysisHost) -> SemanticCacheStats {
    host.snapshot().semantic_cache().stats()
}

fn diagnostics(snapshot: &AnalysisSnapshot) -> Vec<Diagnostic> {
    let file = snapshot
        .file_id(&uri(MAIN))
        .expect("the file is a published input");
    check_diagnostics(snapshot, file, CheckProfile::Full)
}

/// The type-stage diagnostics a cold rebuild derives from `text`.
fn cold_body_map_diagnostics(text: &str) -> Vec<Diagnostic> {
    let host = host_over(text, None);
    diagnostics(&host.snapshot())
}

fn start(text: &str) -> AnalysisHost {
    start_with(text, None)
}

fn start_with(text: &str, budget: Option<usize>) -> AnalysisHost {
    let mut host = host_over(text, budget);
    open(&mut host, text);
    host
}

/// Two unrelated top-level bodies in one file: editing A lowers exactly A and
/// clones B's HIR, with every range rebased by the length change. The matrix
/// also pins that B's body is the same HIR content and A's is not.
#[test]
fn editing_one_top_level_body_reuses_every_untouched_owner() {
    let before = source();
    let mut host = start(&before);
    let first = body_map(&host.snapshot());
    assert_eq!(
        first.defs().len(),
        5,
        "alpha, beta, Pair.one, Pair.two, gamma"
    );
    assert_eq!(
        stats(&host).owner_hir_reuse_attempts,
        0,
        "no predecessor yet"
    );

    // A length-changing edit, so every later owner must be rebased.
    let after = before.replace("return 1;", "return 123456;");
    change(&mut host, 2, &after);
    let snapshot = host.snapshot();
    let second = body_map(&snapshot);
    let stats = stats(&host);
    assert_eq!(
        stats.owner_hir_reuse_attempts, 1,
        "the build was incremental"
    );
    assert_eq!(stats.owner_hir_misses, 1, "only alpha's HIR is rebuilt");
    assert_eq!(
        stats.owner_hir_hits, 4,
        "beta, Pair.one, Pair.two and gamma are reused"
    );
    assert_eq!(
        stats.owner_hir_fallbacks, 0,
        "the proof held, so no whole-file rebuild"
    );
    assert_eq!(*second, *cold_body_map(&after));
    assert_eq!(
        diagnostics(&snapshot),
        cold_body_map_diagnostics(&after),
        "the incremental diagnostics equal a cold rebuild's"
    );

    assert_ne!(
        first.defs()[0].body,
        second.defs()[0].body,
        "alpha's body text changed"
    );
    assert_eq!(
        first.defs()[1].body,
        second.defs()[1].body,
        "beta's HIR is the previous generation's content"
    );

    // The source map is rebased by exactly the length delta, which is the
    // "UTF-16 range of the new generation" half of the acceptance criteria.
    let delta = u32::from(second.defs()[1].span.start()) - u32::from(first.defs()[1].span.start());
    assert_eq!(
        delta,
        u32::try_from(after.len() - before.len()).expect("length fits"),
        "the prefix edit's length delta"
    );
    let old_ranges = first.defs()[1].source_map.expr_ranges();
    let new_ranges = second.defs()[1].source_map.expr_ranges();
    assert!(!old_ranges.is_empty());
    assert_eq!(old_ranges.len(), new_ranges.len());
    for (old, new) in old_ranges.iter().zip(new_ranges) {
        assert_eq!(u32::from(new.start()), u32::from(old.start()) + delta);
        assert_eq!(u32::from(new.end()), u32::from(old.end()) + delta);
    }
}

/// A pure prefix insertion moves every owner but changes no owner's text: all
/// five bodies are reused and only the ranges are rebased.
#[test]
fn a_prefix_insertion_rebases_every_owner_without_rebuilding_any() {
    let before = source();
    let mut host = start(&before);
    let first = body_map(&host.snapshot());

    let after = format!("// a prologue comment that shifts every range\n{before}");
    change(&mut host, 2, &after);
    let snapshot = host.snapshot();
    let second = body_map(&snapshot);
    let stats = stats(&host);
    assert_eq!(stats.owner_hir_reuse_attempts, 1);
    assert_eq!(stats.owner_hir_misses, 0, "no body text changed");
    assert_eq!(stats.owner_hir_hits, 5, "every owner is reused");
    assert_eq!(*second, *cold_body_map(&after));
    let delta = u32::from(second.defs()[0].span.start()) - u32::from(first.defs()[0].span.start());
    assert_eq!(
        delta,
        u32::try_from(after.len() - before.len()).expect("length fits")
    );
}

/// The nested-body boundary: a class member body is its own owner, so editing
/// one member rebuilds only that member and reuses the sibling member and the
/// top-level bodies.
#[test]
fn editing_one_class_member_body_reuses_the_other_member_and_top_level_bodies() {
    let before = source();
    let mut host = start(&before);
    let first = body_map(&host.snapshot());

    let after = before.replace("return 10;", "return 11;");
    change(&mut host, 2, &after);
    let snapshot = host.snapshot();
    let second = body_map(&snapshot);
    let stats = stats(&host);
    assert_eq!(stats.owner_hir_misses, 1, "only Pair.one is lowered again");
    assert_eq!(
        stats.owner_hir_hits, 4,
        "the sibling member and the three top-level owners"
    );
    assert_eq!(*second, *cold_body_map(&after));
    assert_ne!(first.defs()[2].body, second.defs()[2].body);
    assert_eq!(first.defs()[3].body, second.defs()[3].body);
}

/// A deeper nested body is **not** a separate owner: the owning top-level body
/// is the reuse unit, so editing `inner` rebuilds `alpha` and clones `beta`.
#[test]
fn editing_a_nested_body_rebuilds_only_its_owning_unit() {
    let before = "export function alpha(): number {\n  function inner(): number {\n    return 1;\n  }\n  return inner();\n}\n\nexport function beta(): number {\n  return 2;\n}\n";
    let mut host = start(before);
    let first = body_map(&host.snapshot());
    assert_eq!(first.defs().len(), 2);

    let after = before.replace("return 1;", "return 5;");
    change(&mut host, 2, &after);
    let snapshot = host.snapshot();
    let second = body_map(&snapshot);
    let stats = stats(&host);
    assert_eq!(stats.owner_hir_misses, 1, "alpha owns the nested body");
    assert_eq!(stats.owner_hir_hits, 1, "beta is independent");
    assert_eq!(*second, *cold_body_map(&after));
    assert_ne!(first.defs()[0].body, second.defs()[0].body);
    assert_eq!(first.defs()[1].body, second.defs()[1].body);
}

/// A changed top-level item structure (a new function) changes the following
/// `LocalId`s, so the positional proof cannot be made: fail closed to a
/// whole-file rebuild and keep the cold answer.
#[test]
fn a_top_level_structure_change_fails_closed_and_matches_cold() {
    let before = source();
    let mut host = start(&before);
    let _first = body_map(&host.snapshot());

    let after = format!("{before}\nexport function delta(): number {{\n  return 4;\n}}\n");
    change(&mut host, 2, &after);
    let snapshot = host.snapshot();
    let rebuilt = body_map(&snapshot);
    let stats = stats(&host);
    assert_eq!(stats.owner_hir_reuse_attempts, 1);
    assert_eq!(stats.owner_hir_fallbacks, 1, "the proof failed closed");
    assert_eq!(stats.owner_hir_hits, 0, "no owner is claimed as reused");
    assert_eq!(*rebuilt, *cold_body_map(&after));
}

/// Renaming an item changes its structural identity even though its body text
/// is untouched: cold rebuild, never a positional reuse.
#[test]
fn a_renamed_top_level_item_fails_closed_and_matches_cold() {
    let before = source();
    let mut host = start(&before);
    let _first = body_map(&host.snapshot());

    let after = before.replace("export function beta(", "export function betaRenamed(");
    change(&mut host, 2, &after);
    let snapshot = host.snapshot();
    let rebuilt = body_map(&snapshot);
    let stats = stats(&host);
    assert_eq!(stats.owner_hir_fallbacks, 1);
    assert_eq!(*rebuilt, *cold_body_map(&after));
}

/// An empty member body is not lowered, so giving it statements changes the
/// def set; that is not a positional match and falls closed.
#[test]
fn an_empty_body_gaining_a_statement_falls_closed_and_matches_cold() {
    let before =
        "export class Empty {\n  one(): void {}\n  two(): number {\n    return 2;\n  }\n}\n";
    let mut host = start(before);
    assert_eq!(
        body_map(&host.snapshot()).defs().len(),
        1,
        "only two() lowers"
    );

    let after = "export class Empty {\n  one(): void {\n    return;\n  }\n  two(): number {\n    return 2;\n  }\n}\n";
    change(&mut host, 2, after);
    let snapshot = host.snapshot();
    let rebuilt = body_map(&snapshot);
    let stats = stats(&host);
    assert_eq!(stats.owner_hir_fallbacks, 1);
    assert_eq!(*rebuilt, *cold_body_map(after));
}

/// A recovery generation is a cold rebuild and seeds nothing; the repair then
/// reuses the last clean predecessor, which is the text it returns to.
#[test]
fn a_recovery_generation_fails_closed_and_the_repair_reuses_the_last_clean_one() {
    let clean = source();
    let mut host = start(&clean);
    let _first = body_map(&host.snapshot());

    let broken = clean.replace("return 2;", "return 2 + ;");
    change(&mut host, 2, &broken);
    let snapshot = host.snapshot();
    let recovered = body_map(&snapshot);
    let broken_stats = stats(&host);
    assert_eq!(
        broken_stats.owner_hir_fallbacks, 1,
        "recovery parse: cold rebuild"
    );
    assert_eq!(broken_stats.owner_hir_hits, 0);
    assert_eq!(*recovered, *cold_body_map(&broken));

    // The repair restores the original text: the retained predecessor is the
    // clean generation, so every owner matches again.
    let before_repair = stats(&host);
    change(&mut host, 3, &clean);
    let snapshot = host.snapshot();
    let repaired = body_map(&snapshot);
    let repaired_stats = stats(&host);
    assert_eq!(
        repaired_stats.owner_hir_reuse_attempts,
        before_repair.owner_hir_reuse_attempts + 1
    );
    assert_eq!(
        repaired_stats.owner_hir_misses, before_repair.owner_hir_misses,
        "the repair lowers nothing"
    );
    assert_eq!(
        repaired_stats.owner_hir_hits - before_repair.owner_hir_hits,
        5,
        "the last clean generation answers"
    );
    assert_eq!(*repaired, *cold_body_map(&clean));
}

/// Cache off and a tiny budget change only *how* the answer is produced: every
/// map still equals the cold rebuild, the reuse store stays empty, and the
/// default budget reports the reuse it actually served.
#[test]
fn every_budget_answers_identically_and_only_the_default_reuses() {
    let before = source();
    let after = before.replace("return 2;", "return 200;");
    let mut observations = Vec::new();
    for budget in [0usize, 1, DEFAULT_BUDGET] {
        let mut host = start_with(&before, Some(budget));
        let _first = body_map(&host.snapshot());
        change(&mut host, 2, &after);
        let snapshot = host.snapshot();
        let incremental = body_map(&snapshot);
        assert_eq!(*incremental, *cold_body_map(&after));
        let observed = diagnostics(&snapshot);
        let stats = stats(&host);
        if budget == DEFAULT_BUDGET {
            assert_eq!(stats.owner_hir_reuse_attempts, 1);
            assert_eq!(stats.owner_hir_hits, 4);
            assert_eq!(stats.owner_hir_misses, 1);
            assert_eq!(stats.owner_hir_reuse_entries, 1);
            assert!(
                stats.owner_hir_reuse_bytes > 0,
                "the predecessor is retained"
            );
        } else {
            assert_eq!(
                stats.owner_hir_reuse_attempts, 0,
                "no predecessor survives an evicting budget"
            );
            assert_eq!(stats.owner_hir_reuse_entries, 0);
            assert_eq!(stats.owner_hir_reuse_bytes, 0);
        }
        observations.push(observed);
    }
    assert!(
        observations.windows(2).all(|pair| pair[0] == pair[1]),
        "zero, tiny and default budgets answer identically"
    );
}

/// A cancelled ask builds cold outside the cache: it uses no predecessor and
/// seeds none, and the next live request still reuses the last published one.
#[test]
fn a_cancelled_ask_neither_uses_nor_seeds_the_reuse_source() {
    let before = source();
    let mut host = start(&before);
    let _first = body_map(&host.snapshot());
    let before_stats = stats(&host);

    let after = before.replace("return 2;", "return 22;");
    change(&mut host, 2, &after);

    let live = host.snapshot();
    let file = live
        .file_id(&uri(MAIN))
        .expect("the edited file is published");
    let parsed = live.parse_id(file).expect("the edited text parses");
    let token = CancelToken::new();
    token.cancel();
    let cancelled = host.snapshot().with_cancellation(token);
    let private = cancelled.body_map_of(&parsed);
    assert_eq!(
        *private,
        *cold_body_map(&after),
        "the private answer is the cold one"
    );
    let cancelled_stats = stats(&host);
    assert_eq!(
        cancelled_stats.owner_hir_reuse_attempts, before_stats.owner_hir_reuse_attempts,
        "the cancelled ask does not attempt reuse"
    );
    assert_eq!(
        cancelled_stats.body_builds, before_stats.body_builds,
        "and it is not a cache build"
    );

    let live = host.snapshot();
    let shared = body_map(&live);
    assert!(
        !Arc::ptr_eq(&shared, &private),
        "a private build is never shared"
    );
    let live_stats = stats(&host);
    assert_eq!(live_stats.owner_hir_reuse_attempts, 1);
    assert_eq!(live_stats.owner_hir_hits, 4);
    assert_eq!(live_stats.owner_hir_misses, 1);
    assert_eq!(*shared, *cold_body_map(&after));
}

/// Every consumer of one generation shares one map: a second body ask, the
/// check pipeline and the inference façade all read the same allocation
/// without another reuse attempt.
#[test]
fn every_consumer_of_one_generation_shares_the_reused_map() {
    let before = source();
    let mut host = start(&before);
    let _first = body_map(&host.snapshot());
    let after = before.replace("return 1;", "return 111;");
    change(&mut host, 2, &after);
    let snapshot = host.snapshot();

    let first = body_map(&snapshot);
    let second = body_map(&snapshot);
    assert!(Arc::ptr_eq(&first, &second), "one map for one parse");
    let stats_after_first_consumer = stats(&host);
    assert_eq!(stats_after_first_consumer.owner_hir_reuse_attempts, 1);

    let _ = diagnostics(&snapshot);
    let third = body_map(&snapshot);
    assert!(
        Arc::ptr_eq(&first, &third),
        "check and the type façade read the body stage's map"
    );
    assert_eq!(
        stats(&host).owner_hir_reuse_attempts,
        1,
        "no second reuse attempt for later consumers"
    );

    // The inference façade over the same map agrees with a cold rebuild.
    let file = snapshot.file_id(&uri(MAIN)).expect("published");
    let at = offset_of(&after, "gamma", 0);
    let inferred = expr_type_in_file(
        &snapshot,
        file,
        TextPosition::new(u32::try_from(at).expect("offset fits")),
    )
    .map(|ty| ty.display);
    let cold = host_over(&after, None);
    let cold_snapshot = cold.snapshot();
    let cold_file = cold_snapshot
        .file_id(&uri(MAIN))
        .expect("published in the cold host");
    let cold_at = offset_of(&after, "gamma", 0);
    let cold_inferred = expr_type_in_file(
        &cold_snapshot,
        cold_file,
        TextPosition::new(u32::try_from(cold_at).expect("offset fits")),
    )
    .map(|ty| ty.display);
    assert_eq!(inferred, cold_inferred);
}

/// The predecessor store is bounded to one entry per path and is superseded by
/// the next edit; `clear()` releases the bytes without invalidating a map a
/// consumer already holds.
#[test]
fn the_reuse_store_supersedes_and_clears_without_invalidating_held_maps() {
    let before = source();
    let mut host = start(&before);
    let _first = body_map(&host.snapshot());

    let second_text = before.replace("return 2;", "return 200;");
    change(&mut host, 2, &second_text);
    let _second = body_map(&host.snapshot());
    let third_text = second_text.replace("return 20;", "return 2000;");
    change(&mut host, 3, &third_text);
    let held = body_map(&host.snapshot());

    let before_clear = stats(&host);
    assert_eq!(
        before_clear.owner_hir_reuse_entries, 1,
        "one predecessor per path"
    );
    assert_eq!(
        before_clear.owner_hir_reuse_superseded, 2,
        "each edit replaces it"
    );
    assert!(before_clear.owner_hir_reuse_bytes > 0);
    assert_eq!(before_clear.owner_hir_reuse_evictions, 0);

    host.snapshot().semantic_cache().clear();
    let cleared = stats(&host);
    assert_eq!(cleared.owner_hir_reuse_entries, 0);
    assert_eq!(cleared.owner_hir_reuse_bytes, 0);
    assert_eq!(cleared.resident_bytes, 0, "clear drops every entry");
    assert_eq!(
        *held,
        *cold_body_map(&third_text),
        "a map already handed out stays valid"
    );
}

/// The source-map rebase must cover the body's own embedded ranges, not just
/// the per-arena map: an object literal member carries its own span.
#[test]
fn an_object_literal_member_span_is_rebased_with_the_body() {
    let before = "export function shape() {\n  return { a: 1, b: 2 };\n}\n\nexport function other(): number {\n  return 0;\n}\n";
    let after = "// shift\n".to_string() + before;
    let mut host = start(before);
    let first = body_map(&host.snapshot());
    change(&mut host, 2, &after);
    let second = body_map(&host.snapshot());
    assert_eq!(
        stats(&host).owner_hir_hits,
        2,
        "both bodies are text-identical, only the prefix moved"
    );
    assert_eq!(*second, *cold_body_map(&after));
    assert_ne!(
        first.defs()[0].source_map.expr_ranges(),
        second.defs()[0].source_map.expr_ranges()
    );
}

/// The store's text is the same shared generation as the parse's, not a copy:
/// the retained predecessor's byte charge reflects that one generation.
#[test]
fn the_retained_predecessor_charges_one_text_generation() {
    let text = source();
    let mut host = start(&text);
    let _first = body_map(&host.snapshot());
    change(&mut host, 2, &text.replace("= 3;", "= 33;"));
    let _second = body_map(&host.snapshot());
    let stats = stats(&host);
    let text_bytes = FileText::new(text.clone()).len();
    assert!(
        stats.owner_hir_reuse_bytes > text_bytes,
        "the predecessor charge covers its text plus the map"
    );
    assert!(
        stats.owner_hir_reuse_bytes < 4 * text_bytes + 1_000_000,
        "and is a structural estimate, not a multiple of the file"
    );
}

// ------------------------------------------------ review fixes

/// A legal, recovery-free top-level declarator whose initializer is deeper than
/// [`MAX_LOWER_DEPTH`](arkts_lsp) allows: the lowering truncates it to
/// `Expr::Error` with the `TextRange::empty(0)` no-source sentinel.
fn deep_chain(terms: usize) -> String {
    let mut chain = String::from("1");
    for _ in 1..terms {
        chain.push_str(" + 1");
    }
    format!("const chain = {chain};\n\nexport function beta(): number {{\n  return 2;\n}}\n")
}

/// The branch the review found: a clean, legal depth-truncated body carries the
/// `TextRange::empty(0)` sentinel, and a prefix edit shifts every *real* range
/// but must leave the sentinel at zero — a cold rebuild lowers the body again
/// and records zero. Before the fix the sentinel moved to `delta`, so the
/// incremental map silently differed from the oracle while reporting a hit.
#[test]
fn a_depth_truncated_body_keeps_the_no_source_sentinel_across_a_prefix_edit() {
    let before = deep_chain(3000);
    let mut host = start(&before);
    let first = body_map(&host.snapshot());
    let sentinel = TextRange::empty(TextPosition::new(0));
    assert!(
        first.defs()[0].source_map.expr_ranges().contains(&sentinel),
        "the depth truncation lowers `Expr::Error` with the no-source sentinel"
    );

    let after = format!("// a prologue comment that shifts every range\n{before}");
    change(&mut host, 2, &after);
    let snapshot = host.snapshot();
    let second = body_map(&snapshot);
    assert_eq!(
        *second,
        *cold_body_map(&after),
        "the incremental map equals a cold rebuild"
    );
    assert_eq!(
        diagnostics(&snapshot),
        cold_body_map_diagnostics(&after),
        "and the diagnostics derived from it agree"
    );
    assert!(
        second.defs()[0]
            .source_map
            .expr_ranges()
            .contains(&sentinel),
        "the sentinel stays at zero, exactly as a cold rebuild records it"
    );
    let delta = u32::from(second.defs()[0].span.start()) - u32::from(first.defs()[0].span.start());
    assert!(delta > 0);
    assert!(
        !second.defs()[0]
            .source_map
            .expr_ranges()
            .contains(&TextRange::empty(TextPosition::new(delta))),
        "the sentinel was not shifted to the span delta"
    );
    let stats = stats(&host);
    assert_eq!(stats.owner_hir_misses, 0, "both bodies are text-identical");
    assert_eq!(stats.owner_hir_hits, 2);
    assert_eq!(stats.owner_hir_fallbacks, 0);
}

/// A deletion before a body produces a **negative** delta; every range must
/// move back by it and the answer must still equal the cold rebuild.
#[test]
fn deleting_a_prefix_rebases_ranges_by_a_negative_delta() {
    let prologue = "// a prologue comment that shifts every range\n";
    let before = format!("{prologue}{}", source());
    let after = source();
    let mut host = start(&before);
    let first = body_map(&host.snapshot());
    change(&mut host, 2, &after);
    let second = body_map(&host.snapshot());
    let stats = stats(&host);
    assert_eq!(stats.owner_hir_hits, 5, "every body is reused");
    assert_eq!(stats.owner_hir_misses, 0);
    assert_eq!(*second, *cold_body_map(&after));
    let delta = i64::from(u32::from(second.defs()[0].span.start()))
        - i64::from(u32::from(first.defs()[0].span.start()));
    assert_eq!(
        delta,
        -i64::try_from(prologue.len()).expect("the prologue fits"),
        "the deleted prefix's negative byte delta"
    );
    for (old, new) in first.defs()[1]
        .source_map
        .expr_ranges()
        .iter()
        .zip(second.defs()[1].source_map.expr_ranges())
    {
        assert_eq!(
            i64::from(u32::from(new.start())),
            i64::from(u32::from(old.start())) + delta
        );
        assert_eq!(
            i64::from(u32::from(new.end())),
            i64::from(u32::from(old.end())) + delta
        );
    }
}

/// A non-BMP character makes the byte delta differ from both the UTF-16 and the
/// character count; the source map is byte-based, and the diagnostics (which
/// convert through the line index) must still equal a cold rebuild.
#[test]
fn a_non_bmp_body_keeps_its_positions_across_a_reused_prefix_edit() {
    let before = "const glyph = '😀';\n\nexport function beta(): number {\n  return 2;\n}\n";
    let after = format!("// before the astral literal\n{before}");
    let mut host = start(before);
    let _first = body_map(&host.snapshot());
    change(&mut host, 2, &after);
    let snapshot = host.snapshot();
    let second = body_map(&snapshot);
    let stats = stats(&host);
    assert_eq!(stats.owner_hir_hits, 2);
    assert_eq!(stats.owner_hir_misses, 0);
    assert_eq!(*second, *cold_body_map(&after));
    assert_eq!(diagnostics(&snapshot), cold_body_map_diagnostics(&after));
}

/// Same-named owners are identified by class and position, never by name: two
/// classes with a `get` method and an overload group's single implementation
/// are independent reuse units.
#[test]
fn same_name_members_are_reused_by_owner_not_by_name() {
    let before = "export class First {\n  get(): number {\n    return 1;\n  }\n}\n\n\
export class Second {\n  get(): number {\n    return 2;\n  }\n}\n\n\
export class Overloaded {\n  m(x: number): number;\n  m(x: string): string;\n  m(x: any): any {\n    return x;\n  }\n}\n";
    let mut host = start(before);
    let first = body_map(&host.snapshot());
    assert_eq!(first.defs().len(), 3, "First.get, Second.get, Overloaded.m");

    let after_first = before.replace("return 1;", "return 100;");
    change(&mut host, 2, &after_first);
    let second = body_map(&host.snapshot());
    let first_stats = stats(&host);
    assert_eq!(first_stats.owner_hir_hits, 2, "Second.get and Overloaded.m");
    assert_eq!(first_stats.owner_hir_misses, 1, "only First.get changed");
    assert_eq!(*second, *cold_body_map(&after_first));
    assert_ne!(first.defs()[0].body, second.defs()[0].body);
    assert_eq!(first.defs()[1].body, second.defs()[1].body);
    assert_eq!(first.defs()[2].body, second.defs()[2].body);

    let after_impl = after_first.replace("return x;", "return 1;");
    change(&mut host, 3, &after_impl);
    let third = body_map(&host.snapshot());
    let impl_stats = stats(&host);
    assert_eq!(
        impl_stats.owner_hir_hits, 4,
        "the implementation edit reused two"
    );
    assert_eq!(impl_stats.owner_hir_misses, 2);
    assert_eq!(*third, *cold_body_map(&after_impl));
    assert_eq!(second.defs()[1].body, third.defs()[1].body, "Second.get");
}

/// A budget that retains one generation plus its predecessor during the first
/// build, but not during a growing edit, evicts exactly the predecessor(s) and
/// still answers from the cold oracle.
#[test]
fn a_tight_budget_evicts_the_predecessor_and_still_matches_cold() {
    let before = format!("// {}\n{}", "padding".repeat(700), source());
    assert!(
        before.len() > 4_000,
        "the padding makes the body share small"
    );

    // Probe the exact charge of one generation plus its predecessor.
    let probe = start(&before);
    let _ = body_map(&probe.snapshot());
    let budget = stats(&probe).resident_bytes;
    assert!(budget > 0);

    let mut host = start_with(&before, Some(budget));
    let _ = body_map(&host.snapshot());
    let after = before.replace("return 1;", "const z = 1;\n  return 1;");
    change(&mut host, 2, &after);
    let snapshot = host.snapshot();
    let incremental = body_map(&snapshot);
    let stats = stats(&host);
    assert_eq!(
        stats.evictions, 0,
        "no per-parse entry is evicted: {stats:?}"
    );
    assert_eq!(
        stats.owner_hir_reuse_evictions, 2,
        "the shared predecessor is evicted on republish, and the new one on publish: {stats:?}"
    );
    assert_eq!(stats.owner_hir_reuse_entries, 0, "{stats:?}");
    assert_eq!(
        stats.owner_hir_reuse_attempts, 0,
        "the predecessor is evicted before the build, so the build is cold: {stats:?}"
    );
    assert_eq!(stats.owner_hir_hits, 0, "{stats:?}");
    assert_eq!(*incremental, *cold_body_map(&after));
}

/// The predecessor and the per-parse slot share one `Arc<BodyMap>`: while the
/// slot is resident the predecessor charges only its text, and when the slot is
/// superseded the body's charge moves to the predecessor exactly once. The
/// review found the body charged by both at the same time (B2).
#[test]
fn the_predecessor_body_is_charged_once_across_the_slot_handoff() {
    let before = source();
    let mut host = start(&before);
    let _ = body_map(&host.snapshot());
    let warm = stats(&host);
    assert!(warm.owner_hir_reuse_bytes > 0, "the text is retained");
    assert!(
        warm.owner_hir_reuse_bytes < warm.body_bytes,
        "while the slot holds the body, the predecessor must not charge it again: {warm:?}"
    );

    let after = before.replace("return 2;", "return 200;");
    change(&mut host, 2, &after);
    let live = host.snapshot();
    let file = live
        .file_id(&uri(MAIN))
        .expect("the edited file is published");
    let parsed = live.parse_id(file).expect("the edited text parses");
    let _ = live.lowering_of(&parsed);

    let handed = stats(&host);
    assert_eq!(handed.body_bytes, 0, "the new generation has no body yet");
    assert_eq!(handed.owner_hir_reuse_entries, 1);
    assert!(
        handed.owner_hir_reuse_bytes > warm.body_bytes,
        "the removed slot's body moved to the predecessor: {handed:?}"
    );
    assert!(
        handed.owner_hir_reuse_bytes <= handed.resident_bytes,
        "the predecessor's charge is part of the resident total, not an extra copy"
    );
}
