//! Cross-snapshot reuse of an inference answer.
//!
//! The contract this file pins, one test per acceptance item:
//!
//! * **success** — a second request over unchanged inputs answers from the
//!   host-owned memo: the same `TypeAt`, zero `Inference` executions.
//! * **identity** — a hit equals a cold rebuild, which is the only oracle the
//!   portable type table has to satisfy; no `TyId` crosses interners.
//! * **dependencies** — a body edit in an imported module keeps the dependent's
//!   hit, while a change to that module's declaration surface, to the def's own
//!   text, or to the host's structural epoch (project/SDK/config/augmentation
//!   replacement) recomputes.
//! * **unprovable dependencies** — a missing direct import, `export * from`
//!   star, `export … from` re-export target, or a specifier that now resolves to
//!   a different entry file is never retained, so the answer after the input
//!   arrives (or the target moves) equals a cold rebuild.
//! * **budget, eviction, cancellation** — a zero budget, eviction and a
//!   cancelled request change what is retained, never what is answered.
//! * **multi-consumer** — hover, signature help, completion and the check
//!   pipeline agree with each other and with the memo switched off.
//! * **cleanup** — the byte accounts match what is retained and `clear()`
//!   releases them; a cold lookup is counted as a miss.
//!
//! Every module edge an inference can follow is covered: `import` clauses and
//! both re-export shapes, because a withheld answer is the only thing standing
//! between a degraded result and a stale hit.
//!
//! Every fixture is hermetic: a [`MemLoaderIo`] holds the "disk".

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::infer::{TypeAt, expr_type_in_file};
use arkts_lsp::analysis::inference_memo::InferenceMemoStats;
use arkts_lsp::analysis::query::{QueryKind, QueryStat};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::cancel::CancelToken;
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::signature_help::signature_help;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::text::{Document, LanguageKind, TextPosition, path_to_uri};
use arkts_lsp_test_support::coords::{offset_of, position_after, position_of};
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::snapshot::host_with;

const ROOT: &str = "/project";
const ETS: &str = "/project/entry/src/main/ets";
const MAIN: &str = "/project/entry/src/main/ets/main.ets";
const LIB: &str = "/project/entry/src/main/ets/lib.ets";

const MAIN_TEXT: &str = "import { helper } from './lib';\n\nexport function run(): number {\n  const total = helper();\n  return total;\n}\n\nexport function twice(): number {\n  return helper() + helper();\n}\n";
const LIB_TEXT: &str = "export function helper(): number {\n  return 1;\n}\n";

/// A body-only edit of the imported module: same signature, same exports.
const LIB_BODY_EDIT: &str = "export function helper(): number {\n  return 2;\n}\n";

/// An edit that moves the imported module's **declaration surface**.
const LIB_SURFACE_EDIT: &str = "export function helper(): string {\n  return '1';\n}\n";

/// A member completion inside a lowered body: the receiver's inferred type is
/// the shared query's answer, which is where the memo is read.
const STAR_MAIN: &str =
    "import { thing } from './lib';\n\nexport function use(): number {\n  return thing();\n}\n";
const STAR_LIB: &str = "export * from './deep';\n";
const STAR_DEEP: &str = "export function thing(): number {\n  return 1;\n}\n";

const REEXPORT_MAIN: &str =
    "import { thing } from './lib';\n\nexport function use(): number {\n  return thing();\n}\n";
const REEXPORT_LIB: &str = "export { thing } from './deep';\n";
const REEXPORT_DEEP: &str = "export function thing(): number {\n  return 1;\n}\n";

const DEEP: &str = "/project/entry/src/main/ets/deep.ets";
/// A competing entry file for the same specifier: `.ts` loses to `.ets` while
/// the latter is published.
const LIB_TS: &str = "/project/entry/src/main/ets/lib.ts";
const LIB_TS_TEXT: &str = "export function helper(): number {\n  return 1;\n}\n";
const LIB_ETS_TEXT: &str = "export function helper(): string {\n  return 'one';\n}\n";

const COMPLETION_TEXT: &str =
    "export function move(): number {\n  const point = { x: 1, y: 2 };\n  point.\n  return 0;\n}\n";

/// Two adjacent top-level bodies that never read each other (
/// slice 3): editing `first` must not invalidate an answer about `second`.
const TWO_DEFS: &str = "export function first(): number {\n  return 1;\n}\n\nexport function second(): number {\n  const total = 2 + 3;\n  return total;\n}\n";

/// The same file with `first`'s body edited to a different length, so every
/// position in `second` moves (the range-rebase half of the proof).
const TWO_DEFS_EDIT_FIRST: &str = "export function first(): number {\n  return 10 + 20;\n}\n\nexport function second(): number {\n  const total = 2 + 3;\n  return total;\n}\n";

/// A pure whitespace insertion before `second`: no declaration or body text
/// changes, only positions.
const TWO_DEFS_INSERTED_BLANK_LINE: &str = "export function first(): number {\n  return 1;\n}\n\n\nexport function second(): number {\n  const total = 2 + 3;\n  return total;\n}\n";

/// `second` reads the module-level declarator `base` through the body map, so
/// the inference of `second` really depends on `base`'s body text.
const DEPENDENT_BODY_READ: &str = "const base = 41;\nexport function second(): number {\n  const total = base + 1;\n  return total;\n}\n";
const DEPENDENT_BODY_READ_EDIT: &str = "const base = 40;\nexport function second(): number {\n  const total = base + 1;\n  return total;\n}\n";

/// A nested body inside `outer`: editing it moves `outer`'s body digest only.
const NESTED_BODY: &str = "export function outer(): number {\n  function inner(): number { return 1; }\n  return inner();\n}\n\nexport function other(): number {\n  const total = 2 + 3;\n  return total;\n}\n";
const NESTED_BODY_EDIT: &str = "export function outer(): number {\n  function inner(): number { return 2 + 3; }\n  return inner();\n}\n\nexport function other(): number {\n  const total = 2 + 3;\n  return total;\n}\n";

/// Two same-named class members (the overload declaration pair): the owner
/// key is the member position, so editing one body must not move the other.
const SAME_NAME_MEMBERS: &str = "class C {\n  m(): number { return 1; }\n  m(x: number): number {\n    const total = x + 1;\n    return total;\n  }\n}\n";
const SAME_NAME_MEMBERS_EDIT: &str = "class C {\n  m(): number { return 5; }\n  m(x: number): number {\n    const total = x + 1;\n    return total;\n  }\n}\n";

/// A recovery parse: the caret query still answers, but the memo must not use
/// per-def body spans as its proof.
const RECOVERY: &str = "export function first(): number {\n  return 1;\n}\n\nexport function second(): number {\n  const total = 2 + 3;\n  return total;\n}\nfunction broken( {\n";
const RECOVERY_EDIT_FIRST: &str = "export function first(): number {\n  return 9;\n}\n\nexport function second(): number {\n  const total = 2 + 3;\n  return total;\n}\nfunction broken( {\n";

fn project() -> Arc<ProjectModel> {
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
        config_digest: "inference-memo".to_string(),
    })
}

/// A fresh host over `main` and `lib`, both published by one load.
fn host_over(main: &str, lib: &str) -> AnalysisHost {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, main).add_file(LIB, lib);
    let mut host = host_with(project(), io);
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(report.failures.is_empty(), "the fixture loads");
    host
}

/// A host over `main`, `lib` and `deep`, all published by one load.
fn host_over_three(main: &str, lib: &str, deep: &str) -> AnalysisHost {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, main)
        .add_file(LIB, lib)
        .add_file(DEEP, deep);
    let mut host = host_with(project(), io);
    let report = host.load_reachable(&[PathBuf::from(MAIN), PathBuf::from(LIB)]);
    assert!(report.failures.is_empty(), "the fixture loads");
    host
}

fn open(host: &mut AnalysisHost, path: &str, text: &str) {
    host.open_document(Document::from_path(uri(path), Path::new(path), 1, text));
}

fn edit(host: &mut AnalysisHost, path: &str, revision: i32, text: &str) {
    host.change(
        &uri(path),
        revision,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.to_string(),
        }],
    )
    .expect("the document is open");
}

/// What a query answered, without the interner-relative [`arkts_lsp::analysis::ty::TyId`]:
/// every consumer-visible field of [`TypeAt`] compares across interners, and
/// the raw id deliberately does not.
#[derive(Clone, Debug, PartialEq)]
struct Answer {
    display: String,
    range: arkts_lsp::text::TextRange,
    is_recovery: bool,
    members: Option<Vec<String>>,
    signature: String,
    overloads: String,
}

fn answer(snapshot: &AnalysisSnapshot, path: &str, text: &str) -> Option<Answer> {
    // The `total` binding inside `run`: the def whose inference reads the
    // imported `helper`, which is the dependent this file is about.
    answer_at(snapshot, path, text, "total")
}

/// [`answer`] at another declaration, so a test can address a second def.
fn answer_at(snapshot: &AnalysisSnapshot, path: &str, text: &str, needle: &str) -> Option<Answer> {
    answer_nth(snapshot, path, text, needle, 0)
}

/// [`answer_at`] with an explicit occurrence, for a needle that also appears
/// in the other def.
fn answer_nth(
    snapshot: &AnalysisSnapshot,
    path: &str,
    text: &str,
    needle: &str,
    occurrence: usize,
) -> Option<Answer> {
    let file = snapshot.file_id(&uri(path))?;
    let offset = offset_of(text, needle, occurrence);
    let at = expr_type_in_file(
        snapshot,
        file,
        TextPosition::new(u32::try_from(offset).expect("offset fits")),
    )?;
    Some(project_answer(&at))
}

fn project_answer(at: &TypeAt) -> Answer {
    Answer {
        display: at.display.clone(),
        range: at.range,
        is_recovery: at.is_recovery,
        members: at
            .members
            .as_ref()
            .map(|members| members.iter().map(|member| member.name.clone()).collect()),
        signature: format!("{:?}", at.signature),
        overloads: format!("{:?}", at.overloads),
    }
}

fn stats(host: &AnalysisHost) -> InferenceMemoStats {
    host.inference_memo().stats()
}

fn inference(snapshot: &AnalysisSnapshot) -> QueryStat {
    snapshot.query_stat(QueryKind::Inference)
}

// ------------------------------------------------- 1. cross-snapshot success

#[test]
fn consecutive_snapshots_answer_from_the_memo() {
    let host = host_over(MAIN_TEXT, LIB_TEXT);

    let first = host.snapshot();
    let cold = answer(&first, MAIN, MAIN_TEXT).expect("the use site has a type");
    assert_eq!(cold.display, "number");
    assert_eq!(inference(&first), QueryStat::new(1, 0), "one inference ran");
    let after_cold = stats(&host);
    assert_eq!(after_cold.hits, 0);
    assert_eq!(after_cold.recomputes, 1);
    assert_eq!(after_cold.entries, 1);
    assert!(after_cold.retained_bytes > 0, "the entry is charged");

    // Every later snapshot answers the same question with **zero** inference
    // executions: the memo, not the query, produced the type.
    for _ in 0..3 {
        let snapshot = host.snapshot();
        assert_eq!(
            answer(&snapshot, MAIN, MAIN_TEXT),
            Some(cold.clone()),
            "a hit answers what the cold query answered"
        );
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(0, 0),
            "no inference ran in a hit"
        );
    }
    let after_hits = stats(&host);
    assert_eq!(after_hits.hits, 3, "one hit per request");
    assert_eq!(after_hits.recomputes, 1, "the computation ran once");
}

// ------------------------------------------------------- 2. cold oracle

#[test]
fn a_hit_equals_a_cold_rebuild() {
    let host = host_over(MAIN_TEXT, LIB_TEXT);
    let warm = {
        let snapshot = host.snapshot();
        let cold = answer(&snapshot, MAIN, MAIN_TEXT).expect("typed");
        let hit = {
            let snapshot = host.snapshot();
            answer(&snapshot, MAIN, MAIN_TEXT).expect("typed")
        };
        assert_eq!(hit, cold, "the hit is the cold answer");
        hit
    };

    // The oracle: a second host that has never seen the text, so its answer is
    // a full rebuild.
    let cold_host = host_over(MAIN_TEXT, LIB_TEXT);
    let cold_snapshot = cold_host.snapshot();
    assert_eq!(
        answer(&cold_snapshot, MAIN, MAIN_TEXT).expect("typed"),
        warm,
        "a hit and a cold rebuild are the same answer"
    );
    // The hit path really did skip the work.
    assert_eq!(stats(&host).hits, 1);
    assert_eq!(inference(&cold_snapshot), QueryStat::new(1, 0));
}

// --------------------------------------------- 3. dependency: imported body

#[test]
fn a_body_edit_in_an_imported_module_keeps_the_dependent_hit() {
    let mut host = host_over(MAIN_TEXT, LIB_TEXT);
    open(&mut host, LIB, LIB_TEXT);
    let first = {
        let snapshot = host.snapshot();
        answer(&snapshot, MAIN, MAIN_TEXT).expect("typed")
    };
    assert_eq!(stats(&host).recomputes, 1);

    // Same signature, different body: the imported module's declaration
    // surface digest is unchanged, so the dependent's entry still holds.
    edit(&mut host, LIB, 2, LIB_BODY_EDIT);
    let after = {
        let snapshot = host.snapshot();
        let answer = answer(&snapshot, MAIN, MAIN_TEXT).expect("typed");
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(0, 0),
            "the dependent did not infer again"
        );
        answer
    };
    assert_eq!(after, first, "the answer survives a body-only edit");
    assert_eq!(stats(&host).hits, 1);
    assert_eq!(stats(&host).recomputes, 1);
}

// ---------------------------------------- 4. dependency: imported surface

#[test]
fn an_import_surface_change_invalidates_the_dependent() {
    let mut host = host_over(MAIN_TEXT, LIB_TEXT);
    open(&mut host, LIB, LIB_TEXT);
    let before = {
        let snapshot = host.snapshot();
        answer(&snapshot, MAIN, MAIN_TEXT).expect("typed")
    };
    assert_eq!(before.display, "number");

    edit(&mut host, LIB, 2, LIB_SURFACE_EDIT);
    let after = {
        let snapshot = host.snapshot();
        let answer = answer(&snapshot, MAIN, MAIN_TEXT).expect("typed");
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(1, 0),
            "the declaration surface moved, so the answer recomputes"
        );
        answer
    };
    assert_eq!(after.display, "string", "the new surface is what answers");
    let invalidated = stats(&host);
    assert_eq!(invalidated.recomputes, 2);
    assert_eq!(
        invalidated.superseded, 1,
        "the stale generation is replaced"
    );
}

// ------------------------------------------------ 5. dependency: own text

#[test]
fn editing_the_own_file_recomputes_and_matches_a_cold_rebuild() {
    const EDITED: &str = "import { helper } from './lib';\n\nexport function run(): number {\n  const total = helper() + 1;\n  return total;\n}\n";
    let mut host = host_over(MAIN_TEXT, LIB_TEXT);
    open(&mut host, MAIN, MAIN_TEXT);
    {
        let snapshot = host.snapshot();
        answer(&snapshot, MAIN, MAIN_TEXT).expect("typed");
    }
    edit(&mut host, MAIN, 2, EDITED);
    let after = {
        let snapshot = host.snapshot();
        let answer = answer(&snapshot, MAIN, EDITED).expect("typed");
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(1, 0),
            "a def over different text recomputes"
        );
        answer
    };
    let cold_host = host_over(EDITED, LIB_TEXT);
    let cold_snapshot = cold_host.snapshot();
    assert_eq!(
        answer(&cold_snapshot, MAIN, EDITED).expect("typed"),
        after,
        "the recomputed answer equals a cold rebuild"
    );
}

// ------------------------------------------- 6. dependency: structural epoch

#[test]
fn a_structural_change_invalidates_every_entry() {
    let host = host_over(MAIN_TEXT, LIB_TEXT);
    {
        let snapshot = host.snapshot();
        answer(&snapshot, MAIN, MAIN_TEXT).expect("typed");
    }
    // An SDK, project, configuration or augmentation surface replacement is
    // recorded as a structural move: it can change what a name resolves to
    // without moving any path, so no entry may outlive it.
    host.dependency_epochs().note_structural();
    let snapshot = host.snapshot();
    assert!(answer(&snapshot, MAIN, MAIN_TEXT).is_some());
    assert_eq!(
        inference(&snapshot),
        QueryStat::new(1, 0),
        "the structural move forces a recompute"
    );
    assert_eq!(stats(&host).hits, 0);
}

// ------------------------------------- 7. budget, eviction, cancellation

#[test]
fn a_zero_budget_changes_retention_not_answers() {
    let host = host_over(MAIN_TEXT, LIB_TEXT).with_inference_memo_budget(0);
    let snapshot = host.snapshot();
    let first = answer(&snapshot, MAIN, MAIN_TEXT).expect("typed");
    let snapshot = host.snapshot();
    assert_eq!(answer(&snapshot, MAIN, MAIN_TEXT), Some(first));
    assert_eq!(inference(&snapshot), QueryStat::new(1, 0), "no hit");
    let unbudgeted = stats(&host);
    assert_eq!(unbudgeted.entries, 0, "nothing fits");
    assert_eq!(
        unbudgeted.too_large, 2,
        "each value is declined, not evicted"
    );
    assert_eq!(unbudgeted.retained_bytes, 0);
}

#[test]
fn eviction_drops_the_least_recent_entry_and_keeps_the_answer() {
    // Measure both entries on their own host, so the budget below is derived
    // from what the values actually cost rather than guessed.
    let entry_bytes = |needle: &str, occurrence: usize| {
        let host = host_over(MAIN_TEXT, LIB_TEXT);
        let snapshot = host.snapshot();
        answer_nth(&snapshot, MAIN, MAIN_TEXT, needle, occurrence).expect("typed");
        stats(&host).retained_bytes
    };
    let one_entry = entry_bytes("total", 0);
    let other_entry = entry_bytes("helper", 2);
    assert!(one_entry > 0 && other_entry > 0);

    // A budget that fits exactly one of the two: the second insert must evict
    // the first, and both answers stay the ones a cold query gives.
    let budget = one_entry.max(other_entry) + 64;
    let host = host_over(MAIN_TEXT, LIB_TEXT).with_inference_memo_budget(budget);
    let cold_a = {
        let snapshot = host.snapshot();
        answer_at(&snapshot, MAIN, MAIN_TEXT, "total").expect("typed")
    };
    let cold_b = {
        let snapshot = host.snapshot();
        answer_nth(&snapshot, MAIN, MAIN_TEXT, "helper", 2)
    };
    let after_inserts = stats(&host);
    assert_eq!(after_inserts.evictions, 1, "the older entry made room");
    assert!(after_inserts.retained_bytes <= budget);
    assert_eq!(after_inserts.entries, 1);

    // The evicted answer is still the right one: recomputing is not a change.
    let snapshot = host.snapshot();
    assert_eq!(answer_at(&snapshot, MAIN, MAIN_TEXT, "total"), Some(cold_a));
    assert_eq!(answer_nth(&snapshot, MAIN, MAIN_TEXT, "helper", 2), cold_b);
}

#[test]
fn a_cancelled_request_neither_reads_nor_seeds_the_memo() {
    let mut host = host_over(MAIN_TEXT, LIB_TEXT);
    // An open document's text is served without the cancellation guard (the
    // overlay is the client's own statement), so this request reaches the
    // query boundary and the memo is the first thing that refuses it.
    open(&mut host, MAIN, MAIN_TEXT);
    let token = CancelToken::new();
    token.cancel();
    let snapshot = host.snapshot().with_cancellation(token);
    let file = snapshot.file_id(&uri(MAIN)).expect("published");
    let offset = offset_of(MAIN_TEXT, "helper", 0);
    assert!(
        expr_type_in_file(
            &snapshot,
            file,
            TextPosition::new(u32::try_from(offset).expect("offset fits")),
        )
        .is_none(),
        "a cancelled request has no answer"
    );
    let cancelled = stats(&host);
    assert_eq!(cancelled.cancelled, 1, "the skip is recorded");
    assert_eq!(cancelled.entries, 0, "and nothing was published");
    assert_eq!(cancelled.hits, 0);

    // The uncancelled request that follows is a plain miss, not a poisoned hit.
    let snapshot = host.snapshot();
    assert!(answer(&snapshot, MAIN, MAIN_TEXT).is_some());
    let seeded = stats(&host);
    assert_eq!(seeded.entries, 1);
    assert_eq!(seeded.recomputes, 1);
}

// ------------------------------------------------ 8. multi-consumer answers

#[test]
fn every_consumer_agrees_and_the_memo_does_not_change_them() {
    let shared = |host: &mut AnalysisHost| {
        // Hover over the use site: the shared inference query.
        let hover_text = {
            let snapshot = host.snapshot();
            hover(&snapshot, &uri(MAIN), position_of(MAIN_TEXT, "helper", 1))
                .map(|hover| format!("{:?}", hover.contents))
        };
        // Signature help at the call's arguments: the same query's overloads.
        let signature = {
            let snapshot = host.snapshot();
            signature_help(
                &snapshot,
                &uri(MAIN),
                position_after(MAIN_TEXT, "helper(", 1),
            )
            .map(|help| format!("{:?}", help.signatures))
        };
        // The check pipeline's diagnostics over the same file.
        let diagnostics = {
            let snapshot = host.snapshot();
            let file = snapshot.file_id(&uri(MAIN)).expect("published");
            check_diagnostics(&snapshot, file, CheckProfile::Full)
                .iter()
                .map(|diagnostic| diagnostic.message.clone())
                .collect::<Vec<_>>()
        };
        (hover_text, signature, diagnostics)
    };

    let mut warm = host_over(MAIN_TEXT, LIB_TEXT);
    let first = shared(&mut warm);
    let second = shared(&mut warm);
    assert_eq!(second, first, "the memo does not change an answer");
    let reused = stats(&warm);
    assert!(reused.hits > 0, "the second pass hit at least one entry");
    assert_eq!(reused.recomputes, 1, "the hover query computed once");

    let mut cold = host_over(MAIN_TEXT, LIB_TEXT).with_inference_memo_budget(0);
    assert_eq!(
        shared(&mut cold),
        first,
        "a consumer sequence with no memo answers the same"
    );
}

#[test]
fn completion_shares_the_memo_with_hover() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, COMPLETION_TEXT);
    let mut host = host_with(project(), io);
    host.open_document(Document::from_path(
        uri(MAIN),
        Path::new(MAIN),
        1,
        COMPLETION_TEXT,
    ));
    let start = position_of(COMPLETION_TEXT, "point", 1);
    let caret = lsp_types::Position {
        line: start.line,
        character: start.character + u32::try_from("point.".len()).expect("fits"),
    };
    let first = {
        let snapshot = host.snapshot();
        completion(&snapshot, &uri(MAIN), caret)
    };
    let names: Vec<&str> = first.iter().map(|item| item.label.as_str()).collect();
    assert!(names.contains(&"x"), "members: {names:?}");
    assert!(names.contains(&"y"), "members: {names:?}");

    let second = {
        let snapshot = host.snapshot();
        completion(&snapshot, &uri(MAIN), caret)
    };
    assert_eq!(second, first, "completion is stable across snapshots");
    let shared = stats(&host);
    assert_eq!(shared.hits, 1, "the receiver's type came from the memo");
    assert_eq!(shared.recomputes, 1);
}

// ---------------------------------- 9. an unprovable closure is not retained

#[test]
fn a_missing_import_is_never_retained() {
    // `lib.ets` is not published: the inference cannot resolve the import, so
    // its read set is empty for a reason the key cannot see. Retaining that
    // answer would serve the degraded one after the dependency returns.
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT);
    let mut host = host_with(project(), io);
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(report.failures.is_empty(), "the fixture loads");

    let first = {
        let snapshot = host.snapshot();
        answer(&snapshot, MAIN, MAIN_TEXT)
    };
    let unretained = stats(&host);
    assert_eq!(
        unretained.entries, 0,
        "an unprovable answer is not retained"
    );
    assert_eq!(unretained.unprovable, 1);
    assert_eq!(unretained.recomputes, 1);

    // A second request recomputes: nothing was published that a hit could use.
    let second = {
        let snapshot = host.snapshot();
        answer(&snapshot, MAIN, MAIN_TEXT)
    };
    assert_eq!(second, first, "recomputing is not a change of answer");
    assert_eq!(stats(&host).hits, 0);
    assert_eq!(stats(&host).entries, 0);
}

// ------------------------------------------------------------ 10. cleanup

#[test]
fn clear_releases_the_byte_account() {
    let host = host_over(MAIN_TEXT, LIB_TEXT);
    {
        let snapshot = host.snapshot();
        answer(&snapshot, MAIN, MAIN_TEXT).expect("typed");
    }
    let before = stats(&host);
    assert_eq!(before.entries, 1);
    assert!(before.retained_bytes > 0);
    host.inference_memo().clear();
    let after = stats(&host);
    assert_eq!(after.entries, 0);
    assert_eq!(after.retained_bytes, 0);
    // A cleared memo is a miss, and a miss answers the same thing.
    let snapshot = host.snapshot();
    assert!(answer(&snapshot, MAIN, MAIN_TEXT).is_some());
    assert_eq!(inference(&snapshot), QueryStat::new(1, 0));
}

// ------------------------- 11. export-only dependencies are proven too

/// Both an `export * from` star and an `export … from` re-export are module
/// edges an inference follows; a missing target must make the answer
/// unprovable rather than cacheable.
fn export_only_dependency_is_never_retained(main: &str, lib: &str, deep: &str, label: &str) {
    let mut host = host_over(main, lib);
    let first = {
        let snapshot = host.snapshot();
        answer_nth(&snapshot, MAIN, main, "thing", 1)
    };
    let unretained = stats(&host);
    assert_eq!(
        unretained.entries, 0,
        "{label}: an answer over a missing re-export target is not retained"
    );
    assert_eq!(unretained.unprovable, 1, "{label}: the skip is recorded");
    assert_eq!(
        first.as_ref().map(|answer| answer.is_recovery),
        Some(true),
        "{label}: the first answer is the degraded one"
    );

    // The target arrives as an overlay: the structural epoch does not move, and
    // nothing was retained, so this must recompute rather than answer the
    // degraded value.
    open(&mut host, DEEP, deep);
    let recovered = {
        let snapshot = host.snapshot();
        answer_nth(&snapshot, MAIN, main, "thing", 1)
    };
    let cold = {
        let cold_host = host_over_three(main, lib, deep);
        let snapshot = cold_host.snapshot();
        answer_nth(&snapshot, MAIN, main, "thing", 1)
    };
    assert_eq!(
        recovered, cold,
        "{label}: the answer after the dependency arrives equals a cold rebuild"
    );
    assert_eq!(
        recovered.as_ref().map(|answer| answer.display.as_str()),
        Some("() => number"),
        "{label}: the imported name resolves through the re-export"
    );
}

#[test]
fn an_export_star_dependency_is_never_retained() {
    export_only_dependency_is_never_retained(STAR_MAIN, STAR_LIB, STAR_DEEP, "star");
}

#[test]
fn a_named_reexport_dependency_is_never_retained() {
    export_only_dependency_is_never_retained(
        REEXPORT_MAIN,
        REEXPORT_LIB,
        REEXPORT_DEEP,
        "re-export",
    );
}

// ------------------------------------------- 12. miss accounting

#[test]
fn a_cold_lookup_is_counted_as_a_miss() {
    let host = host_over(MAIN_TEXT, LIB_TEXT);
    {
        let snapshot = host.snapshot();
        answer(&snapshot, MAIN, MAIN_TEXT).expect("typed");
    }
    let cold = stats(&host);
    assert_eq!(cold.misses, 1, "a lookup that found no entry is a miss");
    assert_eq!(cold.hits, 0);
    assert_eq!(cold.recomputes, 1);
    {
        let snapshot = host.snapshot();
        answer(&snapshot, MAIN, MAIN_TEXT).expect("typed");
    }
    let warm = stats(&host);
    assert_eq!(warm.misses, 1, "the hit does not add a miss");
    assert_eq!(warm.hits, 1);
}

// ------------------------ 13. the resolved entry file is part of the dependency

#[test]
fn an_entry_file_replacement_is_never_retained() {
    // `./lib` first resolves to `lib.ts`; an overlay `lib.ets` then wins the
    // resolution ladder. Neither module's text changed, so only the recorded
    // **edge target** can tell the two answers apart.
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT).add_file(LIB_TS, LIB_TS_TEXT);
    let mut host = host_with(project(), io);
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(report.failures.is_empty(), "the fixture loads");

    let before = {
        let snapshot = host.snapshot();
        answer(&snapshot, MAIN, MAIN_TEXT).expect("typed")
    };
    assert_eq!(before.display, "number", "the .ts entry answers first");
    assert_eq!(stats(&host).entries, 1);

    open(&mut host, LIB, LIB_ETS_TEXT);
    let after = {
        let snapshot = host.snapshot();
        answer(&snapshot, MAIN, MAIN_TEXT).expect("typed")
    };
    assert_eq!(
        after.display, "string",
        "the .ets entry now wins the resolution and the answer must move"
    );
    assert_eq!(
        stats(&host).hits,
        0,
        "a different resolved target is not a hit"
    );

    // The cold oracle: a host that has only ever seen both entry files.
    let cold_io = Arc::new(MemLoaderIo::new());
    cold_io
        .add_file(MAIN, MAIN_TEXT)
        .add_file(LIB_TS, LIB_TS_TEXT)
        .add_file(LIB, LIB_ETS_TEXT);
    let mut cold_host = host_with(project(), cold_io);
    let cold_report = cold_host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(cold_report.failures.is_empty(), "the cold fixture loads");
    let cold = {
        let snapshot = cold_host.snapshot();
        answer(&snapshot, MAIN, MAIN_TEXT).expect("typed")
    };
    assert_eq!(after, cold, "the recomputed answer equals a cold rebuild");
}

// ------------------------- 14. per-def reuse within one file

#[test]
fn editing_an_unrelated_body_keeps_the_other_def_hit() {
    let mut host = host_over(TWO_DEFS, LIB_TEXT);
    open(&mut host, MAIN, TWO_DEFS);
    let before = {
        let snapshot = host.snapshot();
        answer_at(&snapshot, MAIN, TWO_DEFS, "total").expect("typed")
    };
    assert_eq!(stats(&host).recomputes, 1, "the cold answer ran once");

    edit(&mut host, MAIN, 2, TWO_DEFS_EDIT_FIRST);
    let after = {
        let snapshot = host.snapshot();
        let answer = answer_at(&snapshot, MAIN, TWO_DEFS_EDIT_FIRST, "total").expect("typed");
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(0, 0),
            "the unrelated def's body edit did not re-run this def's inference"
        );
        answer
    };
    let reused = stats(&host);
    assert_eq!(reused.hits, 1, "the answer came from the memo");
    assert_eq!(reused.recomputes, 1);
    assert_ne!(
        after.range, before.range,
        "the answer's range moved with the later body, so it was rebased"
    );

    // The only oracle a rebased answer has: a host that never saw the old text.
    let cold_host = host_over(TWO_DEFS_EDIT_FIRST, LIB_TEXT);
    let cold = {
        let snapshot = cold_host.snapshot();
        answer_at(&snapshot, MAIN, TWO_DEFS_EDIT_FIRST, "total").expect("typed")
    };
    assert_eq!(
        after, cold,
        "a hit with a rebased range equals a cold rebuild"
    );
}

#[test]
fn whitespace_before_an_unrelated_def_keeps_the_hit() {
    let mut host = host_over(TWO_DEFS, LIB_TEXT);
    open(&mut host, MAIN, TWO_DEFS);
    {
        let snapshot = host.snapshot();
        answer_at(&snapshot, MAIN, TWO_DEFS, "total").expect("typed");
    }
    edit(&mut host, MAIN, 2, TWO_DEFS_INSERTED_BLANK_LINE);
    let after = {
        let snapshot = host.snapshot();
        let answer =
            answer_at(&snapshot, MAIN, TWO_DEFS_INSERTED_BLANK_LINE, "total").expect("typed");
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(0, 0),
            "a whitespace-only move outside the body keeps the hit"
        );
        answer
    };
    let cold_host = host_over(TWO_DEFS_INSERTED_BLANK_LINE, LIB_TEXT);
    let cold = {
        let snapshot = cold_host.snapshot();
        answer_at(&snapshot, MAIN, TWO_DEFS_INSERTED_BLANK_LINE, "total").expect("typed")
    };
    assert_eq!(after, cold, "the rebased answer equals a cold rebuild");
}

#[test]
fn editing_a_body_the_answer_read_invalidates_it() {
    let mut host = host_over(DEPENDENT_BODY_READ, LIB_TEXT);
    open(&mut host, MAIN, DEPENDENT_BODY_READ);
    {
        let snapshot = host.snapshot();
        answer_at(&snapshot, MAIN, DEPENDENT_BODY_READ, "total").expect("typed");
    }
    edit(&mut host, MAIN, 2, DEPENDENT_BODY_READ_EDIT);
    let after = {
        let snapshot = host.snapshot();
        let answer = answer_at(&snapshot, MAIN, DEPENDENT_BODY_READ_EDIT, "total").expect("typed");
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(1, 0),
            "the answer read `base`'s body, so editing it must recompute"
        );
        answer
    };
    assert_eq!(stats(&host).hits, 0, "no hit across a read-body edit");
    let cold_host = host_over(DEPENDENT_BODY_READ_EDIT, LIB_TEXT);
    let cold = {
        let snapshot = cold_host.snapshot();
        answer_at(&snapshot, MAIN, DEPENDENT_BODY_READ_EDIT, "total").expect("typed")
    };
    assert_eq!(after, cold, "the recomputed answer equals a cold rebuild");
}

#[test]
fn editing_a_nested_body_keeps_an_unrelated_def_hit() {
    let mut host = host_over(NESTED_BODY, LIB_TEXT);
    open(&mut host, MAIN, NESTED_BODY);
    {
        let snapshot = host.snapshot();
        answer_at(&snapshot, MAIN, NESTED_BODY, "total").expect("typed");
    }
    edit(&mut host, MAIN, 2, NESTED_BODY_EDIT);
    let after = {
        let snapshot = host.snapshot();
        let answer = answer_at(&snapshot, MAIN, NESTED_BODY_EDIT, "total").expect("typed");
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(0, 0),
            "a nested body in another def is not a dependency"
        );
        answer
    };
    let cold_host = host_over(NESTED_BODY_EDIT, LIB_TEXT);
    let cold = {
        let snapshot = cold_host.snapshot();
        answer_at(&snapshot, MAIN, NESTED_BODY_EDIT, "total").expect("typed")
    };
    assert_eq!(
        after, cold,
        "the nested-body edit does not change the answer"
    );
}

#[test]
fn a_recovery_parse_falls_back_to_the_whole_file_key() {
    let mut host = host_over(RECOVERY, LIB_TEXT);
    open(&mut host, MAIN, RECOVERY);
    let first = {
        let snapshot = host.snapshot();
        answer_at(&snapshot, MAIN, RECOVERY, "total").expect("typed")
    };
    let seeded = stats(&host);
    assert_eq!(seeded.recovery, 1, "the fallback is recorded");
    assert_eq!(
        seeded.entries, 1,
        "an identical recovery text is retainable"
    );

    // Same text, same answer: the fallback still lets a repeat hit.
    {
        let snapshot = host.snapshot();
        assert_eq!(
            answer_at(&snapshot, MAIN, RECOVERY, "total"),
            Some(first.clone())
        );
        assert_eq!(inference(&snapshot), QueryStat::new(0, 0));
    }
    assert_eq!(stats(&host).hits, 1);

    // A body edit under recovery is a whole-file change: fail closed to a
    // recompute rather than trusting a per-def span.
    edit(&mut host, MAIN, 2, RECOVERY_EDIT_FIRST);
    {
        let snapshot = host.snapshot();
        assert!(
            answer_at(&snapshot, MAIN, RECOVERY_EDIT_FIRST, "total").is_some(),
            "the recovery text still answers"
        );
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(1, 0),
            "a recovery body edit recomputes"
        );
    }
    assert_eq!(stats(&host).recovery, 3);
}

#[test]
fn editing_a_same_name_member_body_keeps_the_other_member_hit() {
    let mut host = host_over(SAME_NAME_MEMBERS, LIB_TEXT);
    open(&mut host, MAIN, SAME_NAME_MEMBERS);
    {
        let snapshot = host.snapshot();
        answer_at(&snapshot, MAIN, SAME_NAME_MEMBERS, "total").expect("typed");
    }
    edit(&mut host, MAIN, 2, SAME_NAME_MEMBERS_EDIT);
    let after = {
        let snapshot = host.snapshot();
        let answer = answer_at(&snapshot, MAIN, SAME_NAME_MEMBERS_EDIT, "total").expect("typed");
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(0, 0),
            "the same-named member's body is not a dependency of this one"
        );
        answer
    };
    let cold_host = host_over(SAME_NAME_MEMBERS_EDIT, LIB_TEXT);
    let cold = {
        let snapshot = cold_host.snapshot();
        answer_at(&snapshot, MAIN, SAME_NAME_MEMBERS_EDIT, "total").expect("typed")
    };
    assert_eq!(after, cold, "the member answer equals a cold rebuild");
}

// ---------------- 15. shell tokenization: literal content is not whitespace

/// The R15 regression: the parameter's literal type lives in the header
/// (outside the lowered body), so only the shell digest can see it. `"a  b"`
/// and `"a b"` are different literal types; collapsing their whitespace would
/// serve the old type after the edit.
const LITERAL_HEADER_BEFORE: &str =
    "export function f(param: \"a  b\"): string {\n  return param;\n}\n";
const LITERAL_HEADER_AFTER: &str =
    "export function f(param: \"a b\"): string {\n  return param;\n}\n";

#[test]
fn a_whitespace_edit_inside_a_header_literal_is_not_a_hit() {
    let mut host = host_over(LITERAL_HEADER_BEFORE, LIB_TEXT);
    open(&mut host, MAIN, LITERAL_HEADER_BEFORE);
    let before = {
        let snapshot = host.snapshot();
        answer_nth(&snapshot, MAIN, LITERAL_HEADER_BEFORE, "param", 1).expect("typed")
    };
    assert_eq!(before.display, "'a  b'", "the literal type is the answer");

    edit(&mut host, MAIN, 2, LITERAL_HEADER_AFTER);
    let after = {
        let snapshot = host.snapshot();
        let answer = answer_nth(&snapshot, MAIN, LITERAL_HEADER_AFTER, "param", 1).expect("typed");
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(1, 0),
            "the header literal changed, so the cached answer must not hit"
        );
        answer
    };
    assert_eq!(stats(&host).hits, 0, "no hit across a header literal edit");
    assert_eq!(after.display, "'a b'", "the new literal type answers");

    let cold_host = host_over(LITERAL_HEADER_AFTER, LIB_TEXT);
    let cold = {
        let snapshot = cold_host.snapshot();
        answer_nth(&snapshot, MAIN, LITERAL_HEADER_AFTER, "param", 1).expect("typed")
    };
    assert_eq!(after, cold, "the recomputed answer equals a cold rebuild");
}

/// A default-value string in the header has the same property: its literal
/// type is outside the body and only the shell's token text can prove it.
const DEFAULT_HEADER_BEFORE: &str =
    "export function f(param = \"a  b\"): string {\n  return param;\n}\n";
const DEFAULT_HEADER_AFTER: &str =
    "export function f(param = \"a b\"): string {\n  return param;\n}\n";

#[test]
fn a_whitespace_edit_inside_a_header_default_value_is_not_a_hit() {
    let mut host = host_over(DEFAULT_HEADER_BEFORE, LIB_TEXT);
    open(&mut host, MAIN, DEFAULT_HEADER_BEFORE);
    {
        let snapshot = host.snapshot();
        answer_nth(&snapshot, MAIN, DEFAULT_HEADER_BEFORE, "param", 1).expect("typed");
    }
    edit(&mut host, MAIN, 2, DEFAULT_HEADER_AFTER);
    let after = {
        let snapshot = host.snapshot();
        let answer = answer_nth(&snapshot, MAIN, DEFAULT_HEADER_AFTER, "param", 1).expect("typed");
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(1, 0),
            "the header default value changed, so the cached answer must not hit"
        );
        answer
    };
    assert_eq!(stats(&host).hits, 0);
    let cold_host = host_over(DEFAULT_HEADER_AFTER, LIB_TEXT);
    let cold = {
        let snapshot = cold_host.snapshot();
        answer_nth(&snapshot, MAIN, DEFAULT_HEADER_AFTER, "param", 1).expect("typed")
    };
    assert_eq!(after, cold, "the recomputed answer equals a cold rebuild");
}

/// A template literal's raw text keeps its whitespace in the token stream too.
const TEMPLATE_HEADER_BEFORE: &str =
    "export function f(param = `a  b`): string {\n  return param;\n}\n";
const TEMPLATE_HEADER_AFTER: &str =
    "export function f(param = `a b`): string {\n  return param;\n}\n";

#[test]
fn a_whitespace_edit_inside_a_header_template_is_not_a_hit() {
    let mut host = host_over(TEMPLATE_HEADER_BEFORE, LIB_TEXT);
    open(&mut host, MAIN, TEMPLATE_HEADER_BEFORE);
    {
        let snapshot = host.snapshot();
        answer_nth(&snapshot, MAIN, TEMPLATE_HEADER_BEFORE, "param", 1).expect("typed");
    }
    edit(&mut host, MAIN, 2, TEMPLATE_HEADER_AFTER);
    {
        let snapshot = host.snapshot();
        answer_nth(&snapshot, MAIN, TEMPLATE_HEADER_AFTER, "param", 1).expect("typed");
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(1, 0),
            "the template raw text changed, so the cached answer must not hit"
        );
    }
    assert_eq!(stats(&host).hits, 0);
}

/// A regex literal is a token of its own; its internal spaces are significant.
const REGEX_HEADER_BEFORE: &str =
    "export function f(param = /a  b/): string {\n  return param;\n}\n";
const REGEX_HEADER_AFTER: &str = "export function f(param = /a b/): string {\n  return param;\n}\n";

#[test]
fn a_whitespace_edit_inside_a_header_regex_is_not_a_hit() {
    let mut host = host_over(REGEX_HEADER_BEFORE, LIB_TEXT);
    open(&mut host, MAIN, REGEX_HEADER_BEFORE);
    {
        let snapshot = host.snapshot();
        answer_nth(&snapshot, MAIN, REGEX_HEADER_BEFORE, "param", 1).expect("typed");
    }
    edit(&mut host, MAIN, 2, REGEX_HEADER_AFTER);
    {
        let snapshot = host.snapshot();
        answer_nth(&snapshot, MAIN, REGEX_HEADER_AFTER, "param", 1).expect("typed");
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(1, 0),
            "the regex token text changed, so the cached answer must not hit"
        );
    }
    assert_eq!(stats(&host).hits, 0);
}

// ------------- 16. every body-map read path invalidates on its body edit

/// A module-level generic arrow read for its callable type parameters
/// (`module_type_param_decls`/`callee_type_params`).
const GENERIC_VALUE_BEFORE: &str = "const id = <T>(x: T): T => x;\nexport function run(): number {\n  const total = id<number>(1);\n  return total;\n}\n";
const GENERIC_VALUE_AFTER: &str = "const id = <U>(x: U): U => x;\nexport function run(): number {\n  const total = id<number>(1);\n  return total;\n}\n";

fn a_read_body_edit_invalidates(before: &str, after: &str, needle: &str) {
    let mut host = host_over(before, LIB_TEXT);
    open(&mut host, MAIN, before);
    {
        let snapshot = host.snapshot();
        answer_at(&snapshot, MAIN, before, needle).expect("typed");
    }
    edit(&mut host, MAIN, 2, after);
    let after_answer = {
        let snapshot = host.snapshot();
        let answer = answer_at(&snapshot, MAIN, after, needle).expect("typed");
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(1, 0),
            "a body the answer read was edited, so it must recompute"
        );
        answer
    };
    assert_eq!(stats(&host).hits, 0);
    let cold_host = host_over(after, LIB_TEXT);
    let cold = {
        let snapshot = cold_host.snapshot();
        answer_at(&snapshot, MAIN, after, needle).expect("typed")
    };
    assert_eq!(
        after_answer, cold,
        "the recomputed answer equals a cold rebuild"
    );
}

#[test]
fn editing_a_generic_value_read_for_type_parameters_invalidates() {
    a_read_body_edit_invalidates(GENERIC_VALUE_BEFORE, GENERIC_VALUE_AFTER, "total");
}

/// A module object literal's method body is read through the receiver path
/// (`type_param_decls` -> `receiver_value`).
const RECEIVER_BEFORE: &str = "const holder = { m<T>(x: T): T { return x; } };\nexport function run(): number {\n  const total = holder.m<number>(1);\n  return total;\n}\n";
const RECEIVER_AFTER: &str = "const holder = { m<U>(x: U): U { return x; } };\nexport function run(): number {\n  const total = holder.m<number>(1);\n  return total;\n}\n";

#[test]
fn editing_a_receiver_object_method_body_invalidates() {
    a_read_body_edit_invalidates(RECEIVER_BEFORE, RECEIVER_AFTER, "total");
}

/// A module declarator's initializer is read to classify a nominal callee
/// (`callee_nominal`).
const NOMINAL_BEFORE: &str = "class A { m(): number { return 1; } }\nclass B { m(): number { return 2; } }\nconst factory = new A();\nexport function run(): number {\n  const total = factory();\n  return total;\n}\n";
const NOMINAL_AFTER: &str = "class A { m(): number { return 1; } }\nclass B { m(): number { return 2; } }\nconst factory = new B();\nexport function run(): number {\n  const total = factory();\n  return total;\n}\n";

#[test]
fn editing_a_nominal_callee_initializer_invalidates() {
    a_read_body_edit_invalidates(NOMINAL_BEFORE, NOMINAL_AFTER, "total");
}

// --------------------- 17. the 256-file committed scope measurement

/// The hermetic 256-file shape quoted by the architecture note: two defs per
/// file, a body edit in one file's `a`, and every file's unchanged `b` queried
/// afterwards. This is the committed evidence for the per-file scope claim
/// the `Inference 1 -> 0` baseline in the prose is
/// the ad-hoc probe recorded in the PR body, not asserted here.
fn bulk_text(n: usize) -> String {
    format!(
        "export function a(): number {{\n  const total = {n};\n  return total;\n}}\n\nexport function b(): number {{\n  const total = {n} + 1;\n  return total;\n}}\n"
    )
}

fn bulk_path(n: usize) -> String {
    format!("{ETS}/bulk{n}.ets")
}

#[test]
fn a_256_file_local_edit_keeps_every_other_file_def_hit() {
    const FILES: usize = 256;
    let io = Arc::new(MemLoaderIo::new());
    let mut roots = Vec::new();
    for n in 0..FILES {
        io.add_file(bulk_path(n), bulk_text(n));
        roots.push(PathBuf::from(bulk_path(n)));
    }
    let mut host = host_with(project(), io);
    let report = host.load_reachable(&roots);
    assert!(report.failures.is_empty(), "the bulk fixture loads");

    // Warm both defs of every file, so a later miss can only come from the one
    // edited file.
    {
        let snapshot = host.snapshot();
        for n in 0..FILES {
            let text = bulk_text(n);
            answer_nth(&snapshot, &bulk_path(n), &text, "total", 0).expect("a's total");
            answer_nth(&snapshot, &bulk_path(n), &text, "total", 2).expect("b's total");
        }
    }
    let warm = stats(&host);
    assert_eq!(warm.recomputes, 2 * FILES);
    assert_eq!(warm.entries, 2 * FILES);

    // Edit only file 0's `a` body; the declaration surface is unchanged.
    let edited = bulk_text(0).replacen("const total = 0;", "const total = 0 + 0;", 1);
    host.open_document(Document::from_path(
        uri(&bulk_path(0)),
        Path::new(&bulk_path(0)),
        1,
        &edited,
    ));
    {
        let snapshot = host.snapshot();
        for n in 0..FILES {
            let text = if n == 0 { edited.clone() } else { bulk_text(n) };
            answer_nth(&snapshot, &bulk_path(n), &text, "total", 2).expect("b's total");
        }
        assert_eq!(
            inference(&snapshot),
            QueryStat::new(0, 0),
            "every unchanged b, including file 0's, is a memo hit"
        );
    }
    assert_eq!(
        stats(&host).recomputes,
        2 * FILES,
        "the unchanged defs did not recompute"
    );

    // The edited def itself must recompute, and equals a cold rebuild.
    let edited_answer = {
        let snapshot = host.snapshot();
        let answer = answer_nth(&snapshot, &bulk_path(0), &edited, "total", 0).expect("a's total");
        assert_eq!(inference(&snapshot), QueryStat::new(1, 0));
        answer
    };
    let cold_io = Arc::new(MemLoaderIo::new());
    let mut cold_roots = Vec::new();
    for n in 0..FILES {
        let text = if n == 0 { edited.clone() } else { bulk_text(n) };
        cold_io.add_file(bulk_path(n), text);
        cold_roots.push(PathBuf::from(bulk_path(n)));
    }
    let mut cold_host = host_with(project(), cold_io);
    assert!(cold_host.load_reachable(&cold_roots).failures.is_empty());
    let cold = cold_host.snapshot();
    assert_eq!(
        answer_nth(&cold, &bulk_path(0), &edited, "total", 0),
        Some(edited_answer),
        "the edited def's answer equals a cold rebuild"
    );
}
