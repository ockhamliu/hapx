//! Overload / method / constructor selection through the one shared inference
//! query.
//!
//! The model under test is `analysis::ty::overload`: candidate shapes (arity,
//! optional and `...` rest parameters) ranked deterministically, with basic
//! assignability over the instantiated parameter types. The result is written
//! into the shared inference result every consumer reads, so these tests
//! assert **the query's own answer** — a call's inferred type, the selected
//! candidate index, and the fail-closed outcome — never a feature-local
//! re-derivation.
//!
//! Coverage:
//!
//! * a table of unique-best selections: arity, optional and rest parameters,
//!   and a generic overload group;
//! * the fail-closed outcomes (`ambiguous`, `no-match`, an undecidable
//!   parameter relation, an exhausted budget) with the ledger that makes them
//!   observable;
//! * the SDK surface and project source using the **same** ordering rule, over
//!   one hermetic declaration fixture;
//! * an SDK constructor overload group presented through the shared rule;
//! * a receiver **group of one**: one bodyless declaration plus a
//!   differing implementation is still a group, and selects its only candidate
//!   by the same rule the function path and the SDK surface already applied;
//! * the **renamed-import** axes: a renamed import, a renamed
//!   import of a re-exported class, two same-named classes renamed apart, a
//!   renamed import shadowing an ambient name, a namespace import's dotted
//!   callee (including a renamed export), an unbound generic alias, and an
//!   unresolvable alias — each measured against the direct import through the
//!   same shared query, so an alias carries the same candidates, the same
//!   selection and the same `activeSignature` instead of the surface path's
//!   implementation signature;
//! * the `function` family of the committed checker oracle measured by batch.
//!
//! Pre-change baseline: every call to a
//! same-scope overload group answered with the **first declaration's** return
//! type (`pick('x')` was `string` although the `string` signature returns
//! `number`; `nomatch('x')` was `number` from the implementation). The table
//! below is red against that baseline and green after the selection landed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::body::BodyMap;
use arkts_lsp::analysis::def_map::Space;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::infer::{
    OverloadLedger, TypeAt, expr_type_at, expr_type_in_file, infer_def, infer_def_with_env,
};
use arkts_lsp::analysis::sdk_surface::{SdkSurface, SurfaceSignature};
use arkts_lsp::analysis::sdk_types::SdkTypeEnv;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::analysis::ty::interner::TyInterner;
use arkts_lsp::analysis::ty::overload::{CandidateShape, OverloadBudget, ParamShape, rank_shapes};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::signature_help::signature_help;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::ast::{Item, ItemKind};
use arkts_lsp::text::{Document, LanguageKind, TextPosition, path_to_uri};
use arkts_lsp_test_support::answers::{parameter_labels, signature_labels};
use arkts_lsp_test_support::coords::position_after;

// ------------------------------------------------------------------ the query

/// The shared query's answer at the **call** expression the `occurrence`-th
/// `needle` is the head of.
fn type_at(source: &str, needle: &str, occurrence: usize) -> TypeAt {
    let start = source
        .match_indices(needle)
        .nth(occurrence)
        .expect("needle present")
        .0 as u32;
    let offset = start + needle.len() as u32 - 1;
    expr_type_at(source, TextPosition::new(offset)).expect("type at needle")
}

/// The selected candidate and outcome of the group behind `needle`.
fn selection(source: &str, needle: &str) -> (String, Option<usize>, &'static str, usize) {
    let at = type_at(source, needle, 0);
    let overloads = at.overloads.expect("an overload group");
    (
        at.display,
        overloads.selected,
        overloads.outcome,
        overloads.signatures.len(),
    )
}

// --------------------------------------------------------- unique best table

/// Three distinguishable signatures and an implementation: the classic
/// same-scope overload group. The implementation is not a candidate, exactly
/// as the reference never considers it for an external call.
const PICK: &str = concat!(
    "function pick(value: number): string;\n",
    "function pick(value: string): number;\n",
    "function pick(value: boolean): string;\n",
    "function pick(value: number | string | boolean): string { return String(value); }\n",
    "const fromNumber = pick(1);\n",
    "const fromString = pick('x');\n",
    "const fromBoolean = pick(true);\n",
);

#[test]
fn the_unique_best_candidate_is_selected_by_argument_type() {
    // (call, expected return type, selected candidate, candidate count)
    let table = [
        ("fromNumber = pick(1)", "string", 0, 3),
        ("fromString = pick('x')", "number", 1, 3),
        ("fromBoolean = pick(true)", "string", 2, 3),
    ];
    for (call, expected, selected, count) in table {
        let (display, chosen, outcome, candidates) = selection(PICK, call);
        assert_eq!(display, expected, "{call}: the selected return type");
        assert_eq!(chosen, Some(selected), "{call}: the selected candidate");
        assert_eq!(outcome, "selected", "{call}: a unique best");
        assert_eq!(candidates, count, "{call}: the implementation is excluded");
    }
}

/// An optional second parameter: a one-argument call matches the signature
/// whose optional parameter is omitted, and a two-argument call matches the
/// exact one.
const OPTIONAL: &str = concat!(
    "function opt(a: number): number;\n",
    "function opt(a: string, b?: string): string;\n",
    "function opt(a: number | string, b?: string): number | string { return 0; }\n",
    "const one = opt(1);\n",
    "const two = opt('x', 'y');\n",
    "const three = opt('x');\n",
);

#[test]
fn optional_parameters_are_omitted_or_supplied() {
    let table = [
        ("one = opt(1)", "number", 0),
        ("two = opt('x', 'y')", "string", 1),
        ("three = opt('x')", "string", 1),
    ];
    for (call, expected, selected) in table {
        let (display, chosen, outcome, _) = selection(OPTIONAL, call);
        assert_eq!(display, expected, "{call}");
        assert_eq!(chosen, Some(selected), "{call}");
        assert_eq!(outcome, "selected", "{call}");
    }
}

/// A trailing rest parameter absorbs the tail; a shorter call matches the
/// other signature.
const REST: &str = concat!(
    "function rest(a: number, ...xs: string[]): number;\n",
    "function rest(a: string): string;\n",
    "function rest(a: number | string, ...xs: string[]): number | string { return 0; }\n",
    "const tail = rest(1, 'a', 'b');\n",
    "const head = rest('x');\n",
);

#[test]
fn rest_parameters_absorb_the_tail() {
    let table = [
        ("tail = rest(1, 'a', 'b')", "number", 0),
        ("head = rest('x')", "string", 1),
    ];
    for (call, expected, selected) in table {
        let (display, chosen, outcome, _) = selection(REST, call);
        assert_eq!(display, expected, "{call}");
        assert_eq!(chosen, Some(selected), "{call}");
        assert_eq!(outcome, "selected", "{call}");
    }
}

/// A generic overload group: each candidate's type parameters are instantiated
/// per candidate, from the call site's own arguments, before assignability and
/// the return type are read.
const GENERIC: &str = concat!(
    "function pair<T, U>(x: T, y: U): U;\n",
    "function pair<T>(x: T): T;\n",
    "function pair<T, U>(x: T, y?: U): T | U { return x; }\n",
    "const both = pair(1, 's');\n",
    "const single = pair(2);\n",
);

#[test]
fn generic_candidates_are_instantiated_per_candidate() {
    let table = [
        ("both = pair(1, 's')", "'s'", 0),
        ("single = pair(2)", "2", 1),
    ];
    for (call, expected, selected) in table {
        let (display, chosen, outcome, _) = selection(GENERIC, call);
        assert_eq!(display, expected, "{call}: the instantiated return type");
        assert_eq!(chosen, Some(selected), "{call}");
        assert_eq!(outcome, "selected", "{call}");
    }
}

/// The generic instantiation this stage deliberately refuses: two argument
/// positions disagree on one type parameter, so the mapping is unprovable and
/// the selection fails closed instead of guessing a candidate. (The P4.5a
/// rule this reuses: binding the direct candidate alone would relate a literal
/// the reference never related.)
const GENERIC_DISAGREEMENT: &str = concat!(
    "function agree<T>(x: T, y: T): T;\n",
    "function agree<T>(x: T): T;\n",
    "function agree<T>(x: T, y?: T): T { return x; }\n",
    "const conflicted = agree(1, 2);\n",
);

#[test]
fn a_disagreeing_generic_instantiation_fails_closed() {
    let (display, chosen, outcome, _) = selection(GENERIC_DISAGREEMENT, "conflicted = agree(1, 2)");
    assert_eq!(display, "unknown", "no candidate is guessed");
    assert_eq!(chosen, None);
    assert_eq!(outcome, "unsupported-shape");
}

// ------------------------------------------------------------- fail closed

/// Two candidates the ordering cannot tell apart: identical shapes, both
/// assignable from the argument. The honest answer is a refusal, not a
/// declaration-order pick.
const AMBIGUOUS: &str = concat!(
    "function amb(a: number | string): string;\n",
    "function amb(a: number | boolean): boolean;\n",
    "function amb(a: number | string | boolean): string { return ''; }\n",
    "const made = amb(1);\n",
);

/// Minimal adjacent pair: changing **one candidate's parameter
/// type** turns a unique selection into an ambiguous one. Nothing else in the
/// group changes.
#[test]
fn the_matrix_ambiguity_pair_flips_on_one_argument() {
    const UNIQUE: &str = concat!(
        "function pick2(a: number): string;\n",
        "function pick2(a: string): string;\n",
        "function pick2(a: number | string): string { return ''; }\n",
        "const one = pick2(1);\n",
    );
    const AMBIGUOUS: &str = concat!(
        "function pick2(a: number): string;\n",
        "function pick2(a: number | string): string;\n",
        "function pick2(a: number | string): string { return ''; }\n",
        "const one = pick2(1);\n",
    );

    let (display, chosen, outcome, count) = selection(UNIQUE, "one = pick2(1)");
    assert_eq!(display, "string");
    assert_eq!(chosen, Some(0), "the number candidate is the unique best");
    assert_eq!(outcome, "selected");
    assert_eq!(count, 2);

    // Only the second candidate's parameter type changed: it now accepts the
    // argument too, so neither candidate is better.
    let (display, chosen, outcome, count) = selection(AMBIGUOUS, "one = pick2(1)");
    assert_eq!(display, "unknown");
    assert_eq!(chosen, None);
    assert_eq!(outcome, "ambiguous");
    assert_eq!(count, 2);
}

/// Minimal adjacent pair: the **argument count** selects the
/// required candidate, while the zero-argument call can only pick the
/// optional one.
#[test]
fn the_matrix_optional_arity_pair_flips_on_the_argument_count() {
    const OPT: &str = concat!(
        "function opt2(a: number): string;\n",
        "function opt2(a?: string): number;\n",
        "function opt2(a?: number | string): number | string { return 0; }\n",
        "const none = opt2();\n",
        "const one = opt2(1);\n",
    );

    let (display, chosen, outcome, _) = selection(OPT, "none = opt2()");
    assert_eq!(display, "number", "the optional candidate answers");
    assert_eq!(chosen, Some(1));
    assert_eq!(outcome, "selected");

    let (display, chosen, outcome, _) = selection(OPT, "one = opt2(1)");
    assert_eq!(display, "string", "the required candidate answers");
    assert_eq!(chosen, Some(0));
    assert_eq!(outcome, "selected");
}

/// Minimal adjacent pair: the **parameter optionality** of a
/// function-typed argument separates the candidates. A required-parameter
/// source does not fit an optional-parameter target slot, so the
/// call that used to accept both candidates now selects the required one.
#[test]
fn the_matrix_function_value_optionality_selects_one_candidate() {
    const PICK: &str = concat!(
        "function pick(cb: (a: number) => void): string;\n",
        "function pick(cb: (a?: number) => void): number;\n",
        "function pick(cb: (a?: number) => void): string | number { return 0; }\n",
        "const required = pick((a: number) => {});\n",
        "const optional = pick((a?: number) => {});\n",
    );

    let (display, chosen, outcome, count) = selection(PICK, "required = pick(");
    assert_eq!(
        display, "string",
        "the required-parameter candidate answers"
    );
    assert_eq!(chosen, Some(0));
    assert_eq!(outcome, "selected");
    assert_eq!(count, 2, "both declared signatures stay observable");

    // The reverse shape fits both candidates (both parameter lists accept the
    // optional source), so the shared rule keeps its fail-closed ambiguity.
    let (display, chosen, outcome, count) = selection(PICK, "optional = pick(");
    assert_eq!(display, "unknown");
    assert_eq!(chosen, None);
    assert_eq!(outcome, "ambiguous");
    assert_eq!(count, 2);
}

#[test]
fn a_tie_between_two_assignable_candidates_fails_closed() {
    let (display, chosen, outcome, count) = selection(AMBIGUOUS, "made = amb(1)");
    assert_eq!(display, "unknown");
    assert_eq!(chosen, None);
    assert_eq!(outcome, "ambiguous");
    assert_eq!(count, 2, "both signatures stay observable");
}

/// A bodyless signature and an implementation: a call no signature accepts
/// must not silently take the implementation's return type.
const NO_MATCH: &str = concat!(
    "function only(a: number): number;\n",
    "function only(a: number): number { return a; }\n",
    "const wrong = only('x');\n",
    "const right = only(1);\n",
);

#[test]
fn a_call_no_signature_accepts_fails_closed() {
    let (display, chosen, outcome, _) = selection(NO_MATCH, "wrong = only('x')");
    assert_eq!(display, "unknown");
    assert_eq!(chosen, None);
    assert_eq!(outcome, "no-match");
    // The matching call still selects the one signature.
    let (display, chosen, outcome, _) = selection(NO_MATCH, "right = only(1)");
    assert_eq!(display, "number");
    assert_eq!(chosen, Some(0));
    assert_eq!(outcome, "selected");
}

/// A parameter type the model cannot resolve: the relation is undecidable, so
/// the candidate is refused rather than accepted or rejected.
const UNDECIDABLE: &str = concat!(
    "function fuzzy(a: MissingType): string;\n",
    "function fuzzy(a: MissingType): string { return ''; }\n",
    "const unsure = fuzzy(1);\n",
);

#[test]
fn an_undecidable_parameter_relation_fails_closed() {
    let (display, chosen, outcome, _) = selection(UNDECIDABLE, "unsure = fuzzy(1)");
    assert_eq!(display, "unknown");
    assert_eq!(chosen, None);
    assert_eq!(outcome, "unsupported-shape");
}

/// More candidates than the per-query budget: the whole request is abandoned
/// rather than truncated to a partial ranking.
fn budget_source() -> String {
    let mut source = String::new();
    for _ in 0..(OverloadBudget::DEFAULT + 8) {
        source.push_str("function many(a: number): number;\n");
    }
    source.push_str("function many(a: number): number { return a; }\n");
    source.push_str("const capped = many(1);\n");
    source
}

#[test]
fn an_exhausted_candidate_budget_fails_closed() {
    let source = budget_source();
    let at = type_at(&source, "capped = many(1)", 0);
    let overloads = at.overloads.expect("an overload group");
    assert_eq!(at.display, "unknown");
    assert_eq!(overloads.selected, None);
    assert_eq!(overloads.outcome, "budget-exhausted");
    assert_eq!(overloads.signatures.len(), OverloadBudget::DEFAULT + 8);
}

// --------------------------------------------------------------- the ledger

/// The ledger is the observable half of the fail-closed contract: a def that
/// hits an ambiguity and a no-match records both, in first-seen order, and a
/// resolved call counts as selected.
const LEDGER_SOURCE: &str = concat!(
    "function amb(a: number | string): string;\n",
    "function amb(a: number | boolean): boolean;\n",
    "function amb(a: number | string | boolean): string { return ''; }\n",
    "function only(a: number): number;\n",
    "function only(a: number): number { return a; }\n",
    "function probe(): void {\n",
    "  amb(1);\n",
    "  only('x');\n",
    "}\n",
);

fn ledger_of(source: &str, function: &str) -> OverloadLedger {
    let parsed =
        arkts_lsp::syntax::parse_with_config(source, arkts_lsp::syntax::ParseConfig::arkts());
    let map = BodyMap::lower(&parsed);
    let id = map
        .def_map()
        .lookup(Space::Value, function)
        .expect("the function is declared")[0];
    let index = map.def_index_of(id).expect("the function owns a def");
    let mut interner = TyInterner::new();
    infer_def(&map, index, &mut interner).overloads
}

#[test]
fn the_ledger_records_every_refusal_reason() {
    let ledger = ledger_of(LEDGER_SOURCE, "probe");
    assert_eq!(ledger.selected, 0, "neither call resolved");
    let reasons: Vec<(&str, usize)> = ledger
        .degraded
        .iter()
        .map(|entry| (entry.reason, entry.count))
        .collect();
    assert_eq!(
        reasons,
        vec![("ambiguous", 1), ("no-match", 1)],
        "reasons are first-seen and counted"
    );
}

#[test]
fn the_ledger_counts_a_resolved_selection() {
    let ledger = ledger_of(
        concat!(
            "function pick(a: number): string;\n",
            "function pick(a: string): number;\n",
            "function pick(a: number | string): string { return ''; }\n",
            "function probe(): void {\n",
            "  pick(1);\n",
            "  pick('x');\n",
            "}\n",
        ),
        "probe",
    );
    assert_eq!(ledger.selected, 2);
    assert!(ledger.degraded.is_empty(), "{:?}", ledger.degraded);
}

// ----------------------------------------------- the shared ordering rule

/// The arity/optional/rest ordering is one function. This pins its decisions
/// in isolation, in the exact shape the two callers feed it.
#[test]
fn the_shared_shape_ordering_is_deterministic() {
    let shapes = vec![
        CandidateShape {
            params: vec![ParamShape {
                optional: false,
                rest: false,
            }],
        },
        CandidateShape {
            params: vec![
                ParamShape {
                    optional: false,
                    rest: false,
                },
                ParamShape {
                    optional: true,
                    rest: false,
                },
            ],
        },
        CandidateShape {
            params: vec![
                ParamShape {
                    optional: false,
                    rest: false,
                },
                ParamShape {
                    optional: false,
                    rest: true,
                },
            ],
        },
    ];
    // One argument: the exact one-parameter signature, not the optional or the
    // rest fit.
    let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
    let ranking = rank_shapes(&shapes, 1, &mut budget).expect("ranked");
    assert_eq!(ranking.best, Some(0));
    assert!(!ranking.ambiguous);
    // Two arguments: the optional fit before the rest fit.
    let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
    let ranking = rank_shapes(&shapes, 2, &mut budget).expect("ranked");
    assert_eq!(ranking.best, Some(1));
    // Three arguments: only the rest signature accepts the tail.
    let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
    let ranking = rank_shapes(&shapes, 3, &mut budget).expect("ranked");
    assert_eq!(ranking.best, Some(2));
}

// --------------------------------------------- SDK surface vs project source

const ROOT: &str = "/overload/project";
const ETS: &str = "/overload/project/entry/src/main/ets";
const OH_MODULES: &str = "/overload/project/oh_modules";
const PAGE: &str = "/overload/project/entry/src/main/ets/Index.ets";
/// A second project file the receiver-shape page imports.
const MODULE: &str = "/overload/project/entry/src/main/ets/lib.ets";
const SDK_ROOT: &str = "/overload/sdk";
const SDK_PKG: &str = "/overload/sdk/sdk-pkg.json";
const SIG_DTS: &str = "/overload/sdk/openharmony/ets/component/sig.d.ts";
/// The SDK's **module** area: `@ohos.*`/`@hms.*` declarations directly under
/// `api/` are reached through an import, not ambient globals — but they are the
/// SDK's, which is the fact review pinned.
const SDK_API_DTS: &str = "/overload/sdk/openharmony/ets/api/@ohos.lib_box.d.ts";
/// The SDK's **kit barrel** area, the other module tree.
const SDK_KITS_DTS: &str = "/overload/sdk/openharmony/ets/kits/@kit.lib_box.d.ts";

/// The ambient group the surface resolves: the **same shape** the page
/// declares locally, a two-constructor class, and a generic method overload
/// group.
const SIG_DTS_TEXT: &str = "\
declare namespace Sig {
  function send(value: number): string;
  function send(value: string, tag?: string): number;
}
declare class Box {
  constructor(value: number);
  constructor(value: string, tag: string);
}
declare class Bag {
  find<T>(value: T): T;
  find<T>(value: T, other: T): T;
}
";

const SDK_PKG_TEXT: &str = "{\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}\n";

/// The page declares the project-source group and calls both it and the SDK
/// surface group with the same argument shapes.
const PAGE_TEXT: &str = "\
function route(value: number): string;
function route(value: string, tag?: string): number;
function route(value: number | string, tag?: string): number | string { return 0; }
const localOne = route(1);
const localTwo = route('x', 'y');
Sig.send(1);
Sig.send('x', 'y');
new Box(1);
new Box('x', 'y');
";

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
            dependencies: BTreeMap::new(),
            oh_modules_roots: vec![PathBuf::from(OH_MODULES)],
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "overload-selection".to_string(),
    })
}

struct Fixture {
    host: AnalysisHost,
    page: String,
}

fn fixture() -> Fixture {
    fixture_with(PAGE_TEXT, SIG_DTS_TEXT)
}

/// A fixture over an explicit page and declaration surface, so a test that
/// needs its own class/constructor shapes does not disturb the shared page.
fn fixture_with(page_text: &str, declarations: &str) -> Fixture {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, page_text)
        .add_file(SIG_DTS, declarations)
        .add_file(SDK_PKG, SDK_PKG_TEXT);
    open_fixture(io, page_text)
}

/// A fixture whose page **imports** a second project file, so a receiver group
/// resolves across the module boundary instead of from the page's own
/// declarations.
///
///  cross-file slice needs exactly this: `SdkTypeEnv::resolve`
/// answers a name through a different branch when it is a module's own
/// declaration than when it is one of the module's import bindings
/// (`SdkSurface::resolve_group_in`), and a page that only declares its classes
/// never reaches the second branch.
fn fixture_importing(page_text: &str, module_text: &str) -> Fixture {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, page_text)
        .add_file(MODULE, module_text)
        .add_file(SIG_DTS, SIG_DTS_TEXT)
        .add_file(SDK_PKG, SDK_PKG_TEXT);
    open_fixture(io, page_text)
}

/// A fixture whose page imports a class the **SDK** declares in the given SDK
/// declaration file.
///
/// The path is the point: `is_ambient_declaration` covers only the three
/// ambient/global areas, so a class the SDK declares in its `api/**` module
/// tree or its `kits/**` barrel tree is an SDK declaration that predicate
/// answers `false` for.
fn fixture_importing_sdk_declaration(page_text: &str, sdk_path: &str, sdk_text: &str) -> Fixture {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, page_text)
        .add_file(SIG_DTS, SIG_DTS_TEXT)
        .add_file(sdk_path, sdk_text)
        .add_file(SDK_PKG, SDK_PKG_TEXT);
    open_fixture(io, page_text)
}

/// The shared fixture build: hand the loader a published project, preload it,
/// and open the page the queries are asked about.
fn open_fixture(io: Arc<MemLoaderIo>, page_text: &str) -> Fixture {
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    assert!(
        sdk.declaration_subroot().is_some(),
        "the fixture SDK exposes its declaration subroot"
    );
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the fixture preload reports no failure: {:?}",
        load.report.failures
    );
    let page = path_to_uri(Path::new(PAGE));
    host.open(Document::from_path(
        page.clone(),
        Path::new(PAGE),
        1,
        page_text,
    ));
    Fixture { host, page }
}

impl Fixture {
    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// The `n`-th function item spelling `name`, in source order: the surface
/// resolver's own view of the declaration group.
fn function_items<'a>(items: &'a [Item], name: &str) -> Vec<&'a Item> {
    items
        .iter()
        .filter(|item| item.kind == ItemKind::Function && item.name.as_deref() == Some(name))
        .collect()
}

/// The shared query's candidate shapes for the group behind `at`. The one
/// place a modelled candidate's declared parameters become a
/// [`CandidateShape`] on the inference-POD side.
fn receiver_shapes(at: &TypeAt) -> Vec<CandidateShape> {
    at.overloads
        .as_ref()
        .expect("a receiver group")
        .signatures
        .iter()
        .map(|signature| CandidateShape {
            params: signature
                .params
                .iter()
                .map(|param| ParamShape {
                    optional: param.optional,
                    rest: param.rest,
                })
                .collect(),
        })
        .collect()
}

/// The selection shapes of an SDK surface's declared signatures: the same
/// mapping [`receiver_shapes`] applies to the inference POD. Both project-vs-SDK
/// comparisons in this file go through this pair, so the two representations
/// can only differ in their declarations, never in how a declaration is read.
fn shapes_of(signatures: &[SurfaceSignature]) -> Vec<CandidateShape> {
    signatures
        .iter()
        .map(|signature| CandidateShape {
            params: signature
                .parameters
                .iter()
                .map(|parameter| ParamShape {
                    optional: parameter.optional,
                    rest: parameter.rest,
                })
                .collect(),
        })
        .collect()
}

/// The project-source group's shapes, read back from the shared query's POD.
fn project_shapes(source: &str, call: &str) -> Vec<CandidateShape> {
    receiver_shapes(&type_at(source, call, 0))
}

/// The SDK surface's shapes for `namespace.member`.
fn surface_shapes(
    snapshot: &AnalysisSnapshot,
    graph: &arkts_lsp::analysis::ModuleGraph<'_>,
    main: &Arc<arkts_lsp::analysis::module_graph::LoadedModule>,
    namespace: &str,
    member: &str,
) -> Vec<CandidateShape> {
    let surface = SdkSurface::new(snapshot, graph);
    let resolved = surface
        .member_call_signatures(main, namespace, member)
        .expect("the surface resolves the member");
    shapes_of(&resolved.signatures)
}

#[test]
fn the_sdk_surface_resolves_the_same_group_shape_as_project_source() {
    let fixture = fixture();
    let snapshot = fixture.snapshot();
    let project = project_shapes(PAGE_TEXT, "localOne = route(1)");

    let graph = arkts_lsp::analysis::ModuleGraph::new(&snapshot);
    let main = graph.load(Path::new(PAGE)).expect("the page loads");
    let surface = surface_shapes(&snapshot, &graph, &main, "Sig", "send");

    assert_eq!(
        project, surface,
        "the project declaration and the SDK declaration expose the same candidate shapes"
    );
    assert_eq!(project.len(), 2, "the implementation is not a candidate");
    // The one shared ordering answers identically for both representations at
    // every argument count the fixture calls with.
    for arguments in [1usize, 2] {
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        let from_project = rank_shapes(&project, arguments, &mut budget).expect("ranked");
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        let from_surface = rank_shapes(&surface, arguments, &mut budget).expect("ranked");
        assert_eq!(
            from_project.best, from_surface.best,
            "argument count {arguments}: one rule, two representations"
        );
    }
}

#[test]
fn project_source_and_the_sdk_surface_select_the_same_candidate_end_to_end() {
    let fixture = fixture();
    let snapshot = fixture.snapshot();
    // Project source: the shared query's own selection.
    let local_one = type_at(PAGE_TEXT, "localOne = route(1)", 0);
    let local_two = type_at(PAGE_TEXT, "localTwo = route('x', 'y')", 0);
    assert_eq!(
        local_one.overloads.as_ref().expect("group").selected,
        Some(0)
    );
    assert_eq!(
        local_two.overloads.as_ref().expect("group").selected,
        Some(1)
    );

    // SDK surface: the same rule through signature help's presentation.
    let one = signature_help(
        &snapshot,
        &fixture.page,
        position_after(PAGE_TEXT, "Sig.send(", 0),
    )
    .expect("surface help");
    assert_eq!(one.active_signature, Some(0));
    assert_eq!(
        one.signatures.len(),
        2,
        "every surface overload is presented"
    );
    let two = signature_help(
        &snapshot,
        &fixture.page,
        position_after(PAGE_TEXT, "Sig.send('x', ", 0),
    )
    .expect("surface help");
    assert_eq!(two.active_signature, Some(1));
}

// ------------------------------------------------------------- constructor

#[test]
fn constructor_overloads_are_selected_by_the_shared_rule() {
    let fixture = fixture();
    let snapshot = fixture.snapshot();
    // Two required parameters: only the second constructor accepts them.
    let two = signature_help(
        &snapshot,
        &fixture.page,
        position_after(PAGE_TEXT, "new Box('x', ", 0),
    )
    .expect("constructor help");
    assert_eq!(two.signatures.len(), 2, "both constructors are presented");
    assert_eq!(two.active_signature, Some(1));
    // One argument: the first constructor's exact arity wins.
    let one = signature_help(
        &snapshot,
        &fixture.page,
        position_after(PAGE_TEXT, "new Box(", 0),
    )
    .expect("constructor help");
    assert_eq!(one.active_signature, Some(0));
}

#[test]
fn a_generic_method_group_is_ranked_by_the_shared_rule() {
    let fixture = fixture();
    let snapshot = fixture.snapshot();
    let graph = arkts_lsp::analysis::ModuleGraph::new(&snapshot);
    let main = graph.load(Path::new(PAGE)).expect("the page loads");
    let surface = SdkSurface::new(&snapshot, &graph);
    let resolved = surface
        .member_call_signatures(&main, "Bag", "find")
        .expect("the generic method overload group resolves");
    assert_eq!(resolved.signatures.len(), 2, "both generic overloads merge");
    let shapes = shapes_of(&resolved.signatures);
    let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
    assert_eq!(
        rank_shapes(&shapes, 1, &mut budget).expect("ranked").best,
        Some(0),
        "the one-parameter generic overload"
    );
    let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
    assert_eq!(
        rank_shapes(&shapes, 2, &mut budget).expect("ranked").best,
        Some(1),
        "the two-parameter generic overload"
    );
}

// --------------------------------------------------- project-source signature help

#[test]
fn project_source_signature_help_presents_every_overload_and_the_selection() {
    let fixture = fixture();
    let snapshot = fixture.snapshot();
    // One argument picks the `number` signature; both are presented.
    let one = signature_help(
        &snapshot,
        &fixture.page,
        position_after(PAGE_TEXT, "localOne = route(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(one.signatures.len(), 2);
    assert_eq!(one.active_signature, Some(0));
    assert_eq!(
        one.signatures[0].label, "route(value: number)",
        "the lossless declaration label"
    );
    // Two arguments pick the `string` signature.
    let two = signature_help(
        &snapshot,
        &fixture.page,
        position_after(PAGE_TEXT, "localTwo = route('x', ", 0),
    )
    .expect("inference-backed help");
    assert_eq!(two.signatures.len(), 2);
    assert_eq!(two.active_signature, Some(1));
    assert_eq!(
        two.signatures[1].label,
        "route(value: string, tag?: string)"
    );
}

#[test]
fn the_project_group_declaration_items_are_the_two_signatures() {
    // A small structural check that the fixture is the shape the tests claim:
    // two bodyless signatures and one implementation in the parsed page.
    let parsed =
        arkts_lsp::syntax::parse_with_config(PAGE_TEXT, arkts_lsp::syntax::ParseConfig::arkts());
    let items = function_items(&parsed.module.items, "route");
    assert_eq!(items.len(), 3, "two signatures and one implementation");
    assert_eq!(
        items
            .iter()
            .filter(|item| item.body_range.is_none())
            .count(),
        2,
        "the bodyless declarations are the candidates"
    );
}

// --------------------------------------------------- oracle batch measurement

const CASES: &str = include_str!("../reference/types/type_cases.json");

/// One case's reference polarity and native polarity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Agree,
    FalsePositive,
    FalseNegative,
}

/// Run the whole `function` family through the native checker and classify
/// each case against the reference's polarity. The overload slice must not
/// make the native checker report where the reference stays silent; the
/// negatives it still does not answer are pinned by
/// [`OVERLOAD_DEPENDENT_UNSUPPORTED`].
fn measure_function_family() -> BTreeMap<String, Verdict> {
    let cases: serde_json::Value = serde_json::from_str(CASES).expect("type_cases.json");
    let cases = cases["cases"].as_array().expect("cases");
    let mut measured = BTreeMap::new();
    for case in cases {
        if case["category"].as_str() != Some("function") {
            continue;
        }
        let id = case["id"].as_str().expect("id").to_string();
        let expectation = case["expectation"].as_str().expect("expectation");
        let source = case["source"].as_str().expect("source");
        let parsed =
            arkts_lsp::syntax::parse_with_config(source, arkts_lsp::syntax::ParseConfig::arkts());
        let reports = !arkts_lsp::analysis::ty::diagnostics::type_diagnostics(&parsed).is_empty();
        let reference_reports = expectation == "negative";
        let verdict = match (reports, reference_reports) {
            (true, true) | (false, false) => Verdict::Agree,
            (true, false) => Verdict::FalsePositive,
            (false, true) => Verdict::FalseNegative,
        };
        measured.insert(id, verdict);
    }
    measured
}

/// The `function`-family negatives whose answer needs a rule outside this
/// slice, pinned exactly so a change (in either direction) must update this
/// table in the same commit.
///
/// The overload-dependent negative `fn-overload-no-match` is deliberately
/// **absent**: the shared selection fails closed to `unknown`, and the
/// argument relation the reference reports (2345) is still produced by the
/// checker's own call rule, so the batch agrees there. What remains is the
/// pre-existing function-family gap (implicit `any`, callback parameter
/// relations, and one grammar rule), none of which overload selection owns.
/// `fn-arrow-param-annot-mismatch` left this table when spelled a
/// relation message's parameter descriptions.
const FUNCTION_FAMILY_UNSUPPORTED: &[(&str, &str)] = &[
    (
        "fn-required-after-optional",
        "TS 1016 is a grammar rule, not overload selection",
    ),
    (
        "fn-callback-param-mismatch",
        "relating a function type's parameters (callback relations) is a separate rule",
    ),
    (
        "fn-more-callback-params",
        "relating a function type's parameters is a separate rule",
    ),
    (
        "fn-method-arg-mismatch",
        "relating a method argument through a class declaration's member surface is a separate rule",
    ),
    (
        "fn-implicit-any-param",
        "implicit-`any` reporting (TS 7006) is a separate rule",
    ),
    (
        "fn-arrow-implicit-any",
        "implicit-`any` reporting (TS 7006) is a separate rule",
    ),
];

#[test]
fn the_function_family_is_measured_by_batch_and_never_fabricates() {
    let measured = measure_function_family();
    assert_eq!(measured.len(), 44, "every function case is measured");
    let false_positives: Vec<&String> = measured
        .iter()
        .filter(|(_, verdict)| **verdict == Verdict::FalsePositive)
        .map(|(id, _)| id)
        .collect();
    assert!(
        false_positives.is_empty(),
        "overload selection must never report where the reference is silent: {false_positives:?}"
    );
    let disagreed = measured
        .values()
        .filter(|verdict| **verdict != Verdict::Agree)
        .count();
    assert!(
        disagreed <= FUNCTION_FAMILY_UNSUPPORTED.len(),
        "the family may only leave the documented negatives unanswered, got {disagreed}"
    );
    // The overload-dependent negative is answered: the slice must not regress
    // the one oracle case that names an overload group.
    assert_eq!(
        measured.get("fn-overload-no-match"),
        Some(&Verdict::Agree),
        "the overload no-match negative is answered"
    );
}

#[test]
fn the_measured_function_unsupported_set_is_exactly_the_documented_one() {
    let measured = measure_function_family();
    let measured_unsupported: BTreeSet<String> = measured
        .iter()
        .filter(|(_, verdict)| **verdict == Verdict::FalseNegative)
        .map(|(id, _)| id.clone())
        .collect();
    let documented: BTreeSet<String> = FUNCTION_FAMILY_UNSUPPORTED
        .iter()
        .map(|(id, _)| (*id).to_string())
        .collect();
    assert_eq!(
        measured_unsupported, documented,
        "an unsupported negative changed: update the table (and the report) in the same commit"
    );
    for (id, reason) in FUNCTION_FAMILY_UNSUPPORTED {
        assert!(!reason.is_empty(), "{id}: a reason is required");
    }
}

// ------------------------------- project-source receiver overloads

/// The page's class declarations: the overload groups lowers into
/// the shared query. Every method group has bodyless signatures **and** an
/// implementation, so the tests also pin that the implementation is never a
/// candidate.
const RECEIVER_PAGE: &str = r#"
class Calc {
  run(value: number): string;
  run(value: string): number;
  run(value: boolean): string;
  run(value: number | string | boolean): string { return String(value); }
  opt(a: number): number;
  opt(a: string, b?: string): string;
  opt(a: number | string, b?: string): number | string { return 0; }
  rest(a: number, ...xs: string[]): number;
  rest(a: string): string;
  rest(a: number | string, ...xs: string[]): number | string { return 0; }
  pair<T, U>(x: T, y: U): U;
  pair<T>(x: T): T;
  pair<T, U>(x: T, y?: U): T | U { return x; }
}
const calc = new Calc();
const runNumber = calc.run(1);
const runString = calc.run('x');
const optOne = calc.opt(1);
const optTwo = calc.opt('x', 'y');
const restTail = calc.rest(1, 'a', 'b');
const restHead = calc.rest('x');
const pairBoth = calc.pair(1, 's');
const pairSingle = calc.pair(2);

class BaseCalc {
  pick(value: number): string;
  pick(value: string): number;
  pick(value: number | string): string { return ''; }
}
class SubCalc extends BaseCalc {}
const sub = new SubCalc();
const inherited = sub.pick(1);

class ShadowCalc extends BaseCalc {
  pick(value: boolean): boolean;
  pick(value: bigint): bigint;
  pick(value: boolean | bigint): boolean { return false; }
}
const shadow = new ShadowCalc();
const shadowed = shadow.pick(true);
const shadowedBase = shadow.pick(1);

class Box {
  constructor(value: number);
  constructor(value: string, tag: string);
  constructor(value: number | string, tag?: string) {}
}
const boxOne = new Box(1);
const boxTwo = new Box('x', 'y');

class Ambiguous {
  amb(a: number | string): string;
  amb(a: number | boolean): boolean;
  amb(a: number | string | boolean): string { return ''; }
}
const made = new Ambiguous().amb(1);

class NoMatch {
  only(a: number): number;
  only(a: boolean): boolean;
  only(a: number | boolean): number { return 0; }
}
const wrong = new NoMatch().only('x');
const right = new NoMatch().only(1);

class Fuzzy {
  fuzzy(a: MissingType): string;
  fuzzy(a: string): string;
  fuzzy(a: MissingType): string { return ''; }
}
const unsure = new Fuzzy().fuzzy(1);

function probe(): void {
  const c = new Calc();
  c.run(1);
  c.opt('x', 'y');
  c.pair(1, 's');
  const a = new Ambiguous();
  a.amb(1);
  const n = new NoMatch();
  n.only('x');
  const f = new Fuzzy();
  f.fuzzy(1);
  const m = new Many();
  m.many(1);
}
"#;

/// The SDK surface's declaration of the **same** shapes the page declares, so
/// one comparison test can assert both representations select the same
/// candidate through the one shared query.
const RECEIVER_DTS: &str = r#"
declare class SdkCalc {
  run(value: number): string;
  run(value: string): number;
  run(value: boolean): string;
}
declare class SdkPair {
  pair<T, U>(x: T, y: U): U;
  pair<T>(x: T): T;
}
declare class SdkBox {
  constructor(value: number);
  constructor(value: string, tag: string);
}
"#;

/// The receiver page plus a class whose overload group exceeds the shared
/// per-request candidate budget, appended so the budget test owns its shape
/// without making the shared fixture 40 lines longer.
fn receiver_page() -> String {
    let mut source = String::from(RECEIVER_PAGE);
    source.push_str("class Many {\n");
    for _ in 0..(OverloadBudget::DEFAULT + 8) {
        source.push_str("  many(a: number): number;\n");
    }
    source.push_str("  many(a: number): number { return a; }\n}\n");
    source.push_str("const capped = new Many().many(1);\n");
    // The cleanup probe: one def whose *first* call abandons its request and
    // whose second call must still resolve, so an abandoned request is proved
    // harmless inside a single def and not only across documents.
    source.push_str("function probeAfter(): void {\n");
    source.push_str("  const m = new Many();\n");
    source.push_str("  m.many(1);\n");
    source.push_str("  const c = new Calc();\n");
    source.push_str("  c.run(1);\n");
    source.push_str("}\n");
    source.push_str("const sdkRun = new SdkCalc().run(1);\n");
    source.push_str("const sdkPair = new SdkPair().pair(1, 's');\n");
    source.push_str("const sdkBox = new SdkBox('x', 'y');\n");
    source
}

/// The shared query's answer at the call the `needle` heads, through the
/// snapshot's nominal environment (which is what resolves a class declaration
/// into its member overload groups).
fn receiver_type(fixture: &Fixture, page: &str, needle: &str) -> TypeAt {
    let snapshot = fixture.snapshot();
    let file = snapshot
        .file_id(&fixture.page)
        .expect("the page is published");
    let start = page.match_indices(needle).next().expect("needle present").0 as u32;
    let offset = start + needle.len() as u32 - 1;
    expr_type_in_file(&snapshot, file, TextPosition::new(offset)).expect("a type at the needle")
}

/// The selection of the receiver group behind `needle`.
fn receiver_selection(
    fixture: &Fixture,
    page: &str,
    needle: &str,
) -> (String, Option<usize>, &'static str, usize) {
    let at = receiver_type(fixture, page, needle);
    let overloads = at.overloads.expect("a receiver overload group");
    (
        at.display,
        overloads.selected,
        overloads.outcome,
        overloads.signatures.len(),
    )
}

/// The shared query's overload ledger for a def of the fixture page.
fn receiver_ledger(fixture: &Fixture, function: &str) -> OverloadLedger {
    let snapshot = fixture.snapshot();
    let file = snapshot
        .file_id(&fixture.page)
        .expect("the page is published");
    let parsed = snapshot.parse_id(file).expect("the page parses");
    let lowered = snapshot.lowering_of(&parsed);
    let map = BodyMap::lower_from(&parsed.output, &lowered);
    let id = map
        .def_map()
        .lookup(Space::Value, function)
        .expect("the function is declared")[0];
    let index = map.def_index_of(id).expect("the function owns a def");
    let env = SdkTypeEnv::for_file(&snapshot, file, map.tree().imports.clone()).expect("env");
    let mut interner = TyInterner::new();
    infer_def_with_env(&map, index, &mut interner, &env, Some(&env)).overloads
}

#[test]
fn project_source_method_overloads_are_selected_by_the_shared_rule() {
    let page = receiver_page();
    let fixture = fixture_with(&page, RECEIVER_DTS);
    // (call, expected return type, selected candidate, candidate count)
    let table = [
        ("runNumber = calc.run(1)", "string", 0, 3),
        ("runString = calc.run('x')", "number", 1, 3),
        ("optOne = calc.opt(1)", "number", 0, 2),
        ("optTwo = calc.opt('x', 'y')", "string", 1, 2),
        ("restTail = calc.rest(1, 'a', 'b')", "number", 0, 2),
        ("restHead = calc.rest('x')", "string", 1, 2),
        ("pairBoth = calc.pair(1, 's')", "'s'", 0, 2),
        ("pairSingle = calc.pair(2)", "2", 1, 2),
    ];
    for (call, expected, selected, count) in table {
        let (display, chosen, outcome, candidates) = receiver_selection(&fixture, &page, call);
        assert_eq!(display, expected, "{call}: the selected return type");
        assert_eq!(chosen, Some(selected), "{call}: the selected candidate");
        assert_eq!(outcome, "selected", "{call}: a unique best");
        assert_eq!(candidates, count, "{call}: the implementation is excluded");
    }
}

#[test]
fn inherited_method_groups_select_and_own_declarations_shadow_bases() {
    let page = receiver_page();
    let fixture = fixture_with(&page, RECEIVER_DTS);
    // The group inherited from `BaseCalc` selects by the shared rule.
    let (display, chosen, outcome, count) =
        receiver_selection(&fixture, &page, "inherited = sub.pick(1)");
    assert_eq!(display, "string");
    assert_eq!(chosen, Some(0));
    assert_eq!(outcome, "selected");
    assert_eq!(count, 2, "the base implementation is excluded");
    // `ShadowCalc`'s own group shadows the base's.
    let (display, chosen, outcome, _) =
        receiver_selection(&fixture, &page, "shadowed = shadow.pick(true)");
    assert_eq!(display, "boolean");
    assert_eq!(chosen, Some(0));
    assert_eq!(outcome, "selected");
    // The base's `number` signature is not reachable through the shadowing
    // group: the call fails closed instead of falling back to the base.
    let (display, chosen, outcome, _) =
        receiver_selection(&fixture, &page, "shadowedBase = shadow.pick(1)");
    assert_eq!(display, "unknown");
    assert_eq!(chosen, None);
    assert_eq!(outcome, "no-match");
}

#[test]
fn project_source_constructor_overloads_are_selected_by_the_shared_rule() {
    let page = receiver_page();
    let fixture = fixture_with(&page, RECEIVER_DTS);
    let one = receiver_type(&fixture, &page, "boxOne = new Box(1)");
    // A constructor's identity does not change the instance type, and the
    // selection is observable on the group.
    assert_eq!(one.display, "Box");
    let overloads = one.overloads.expect("the constructor group");
    assert_eq!(overloads.selected, Some(0));
    assert_eq!(overloads.outcome, "selected");
    assert_eq!(
        overloads.signatures.len(),
        2,
        "the implementation is excluded"
    );
    let two = receiver_type(&fixture, &page, "boxTwo = new Box('x', 'y')");
    let overloads = two.overloads.expect("the constructor group");
    assert_eq!(overloads.selected, Some(1));
    assert_eq!(overloads.outcome, "selected");
}

// --------------------------- constructor signature help

/// The constructor shapes presents through the shared query.
///
/// `Box` is the issue's own fixture — two bodyless declarations and an
/// implementation — plus the boundaries the issue names: a refused selection, a
/// call inside a function body, a single declaration, an optional parameter, a
/// zero-parameter declaration, an implementation-only class, and one generic
/// class whose declaration text the unbound instantiation drops (the cleanup
/// path). `SdkBox` is the same two-candidate shape declared in
/// [`RECEIVER_DTS`], called with an argument count that also exercises the SDK
/// surface's own convention.
const CONSTRUCTOR_SIGNATURE_PAGE: &str = r#"
class Box {
  constructor(value: number);
  constructor(value: string, tag: string);
  constructor(value: number | string, tag?: string) {}
}
const boxOne = new Box(1);
const boxTwo = new Box('x', 'y');
const boxRefused = new Box(true);
function boxFactory() {
  return new Box(1);
}

class SingleCtor {
  constructor(value: number);
  constructor(value: number) {}
}
const single = new SingleCtor(1);

class OptionalCtor {
  constructor(a: number, b?: string);
  constructor(a: number, b?: string) {}
}
const optional = new OptionalCtor(1);

class ZeroCtor {
  constructor();
  constructor() {}
}
const zero = new ZeroCtor();

class ImplOnlyCtor {
  constructor(value: number) {}
}
const implOnly = new ImplOnlyCtor(1);

class GenericCtor<T> {
  constructor(value: T);
  constructor(value: T) {}
}
const generic = new GenericCtor(1);

const sdkTooMany = new SdkBox(1, 2);
"#;

/// The acceptance fixture, end to end: every bodyless constructor the shared
/// query modelled is presented in declaration order, labelled with the
/// declaration's own lossless text, and `activeSignature` is the selection the
/// query already made — the index `expr_type_at` publishes for the same call.
///
/// The third row names the call in `boxFactory`'s **function body** rather than
/// a declarator initializer (`const boxOne = ...`), so the presentation is
/// pinned at both positions where the query lowers the call. It is a call of
/// its own: the `new Box(` occurrences are 0 `boxOne`, 1 `boxTwo` and 2
/// `boxRefused`, so the function body's call is occurrence 3, and it never
/// shares a caret with the refused call [`a_refused_project_constructor_selection_presents_every_candidate`]
/// already owns.
#[test]
fn project_source_constructor_signature_help_presents_every_candidate_and_the_selection() {
    let page = CONSTRUCTOR_SIGNATURE_PAGE;
    let fixture = fixture_with(page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    // (caret, its 0-based occurrence, the whole call the query is asked about,
    // the expected active candidate, the expected parameter labels)
    let table = [
        (
            "new Box(",
            0usize,
            "boxOne = new Box(1)",
            0usize,
            &["value: number"][..],
        ),
        (
            "new Box('x', ",
            0,
            "boxTwo = new Box('x', 'y')",
            1,
            &["value: string", "tag: string"][..],
        ),
        (
            "new Box(",
            3,
            "return new Box(1)",
            0,
            &["value: number"][..],
        ),
    ];
    for (caret, occurrence, call, active, parameters) in table {
        let help = signature_help(
            &snapshot,
            &fixture.page,
            position_after(page, caret, occurrence),
        )
        .expect("the constructor group answers");
        assert_eq!(
            signature_labels(&help),
            [
                "constructor(value: number)",
                "constructor(value: string, tag: string)"
            ],
            "{call}: every bodyless candidate, in declaration order, with the \
             declaration's own text — the implementation is not a candidate"
        );
        assert_eq!(
            parameter_labels(&help.signatures[active]),
            parameters,
            "{call}: the declared parameter texts"
        );
        // The one rule, read twice: the presentation marks the candidate the
        // shared query selected for the same call, and presents exactly the
        // candidates the query modelled.
        let group = receiver_type(&fixture, page, call)
            .overloads
            .expect("the shared query modelled the constructor group");
        assert_eq!(
            group.selected,
            Some(active),
            "{call}: the query's own selection"
        );
        assert_eq!(
            group.signatures.len(),
            help.signatures.len(),
            "{call}: the presentation is the whole group, never a subset"
        );
        assert_eq!(
            help.active_signature,
            Some(u32::try_from(active).expect("a candidate index")),
            "{call}: activeSignature is the query's selection"
        );
    }
}

/// The acceptance contrast with the same shape declared as an SDK class: the
/// headers and the per-parameter labels are byte-identical, because both paths
/// render the declaration's own surface — the query's [`CallOverloadCandidate`]
/// text for the project declaration, the surface reader for the SDK one.
///
/// [`CallOverloadCandidate`]: arkts_lsp::analysis::infer::CallOverloadCandidate
#[test]
fn project_constructor_labels_agree_verbatim_with_the_same_shape_sdk_group() {
    let page = CONSTRUCTOR_SIGNATURE_PAGE;
    let fixture = fixture_with(page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    let project = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "new Box(", 0),
    )
    .expect("the project group answers");
    let sdk = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "new SdkBox(", 0),
    )
    .expect("the SDK surface answers");
    assert_eq!(
        signature_labels(&project),
        signature_labels(&sdk),
        "the same shape renders the same headers through either path"
    );
    for index in 0..project.signatures.len() {
        assert_eq!(
            parameter_labels(&project.signatures[index]),
            parameter_labels(&sdk.signatures[index]),
            "candidate {index}: the parameter labels agree verbatim"
        );
    }
    // The surface reader itself answers exactly the headers the project group
    // presents, so the agreement above is the shared declaration surface and
    // not two readers coincidentally agreeing on a rebuild.
    let graph = arkts_lsp::analysis::ModuleGraph::new(&snapshot);
    let main = graph.load(Path::new(PAGE)).expect("the page loads");
    let resolved = SdkSurface::new(&snapshot, &graph)
        .constructor_signatures(&main, "SdkBox")
        .expect("the SDK class declares constructors");
    assert_eq!(
        resolved
            .signatures
            .iter()
            .map(|signature| signature.label.clone())
            .collect::<Vec<_>>(),
        signature_labels(&project),
        "the surface's own headers are the project group's headers"
    );
}

/// The boundaries that must not change: a single bodyless declaration, an
/// optional parameter, a zero-parameter declaration and an implementation-only
/// class each present exactly one signature, labelled with the declaration's
/// own text.
#[test]
fn single_and_implementation_only_project_constructors_keep_one_signature() {
    let page = CONSTRUCTOR_SIGNATURE_PAGE;
    let fixture = fixture_with(page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    let table = [
        (
            "single = new SingleCtor(",
            "constructor(value: number)",
            &["value: number"][..],
        ),
        (
            "optional = new OptionalCtor(",
            "constructor(a: number, b?: string)",
            &["a: number", "b?: string"][..],
        ),
        ("zero = new ZeroCtor(", "constructor()", &[][..]),
        (
            "implOnly = new ImplOnlyCtor(",
            "constructor(value: number)",
            &["value: number"][..],
        ),
    ];
    for (needle, header, parameters) in table {
        let help = signature_help(&snapshot, &fixture.page, position_after(page, needle, 0))
            .expect("the single signature answers");
        assert_eq!(
            signature_labels(&help),
            [header],
            "{needle}: one signature, the declaration's own header"
        );
        assert_eq!(
            parameter_labels(&help.signatures[0]),
            parameters,
            "{needle}: the declared parameter texts"
        );
        assert_eq!(help.active_signature, Some(0), "{needle}: the only one");
    }
    // The single declaration **is** a group of one, so the query
    // modelled it; the implementation-only class declares no bodyless
    // constructor, so no group exists and the structural single signature is
    // what answers.
    assert_eq!(
        receiver_type(&fixture, page, "single = new SingleCtor(1)")
            .overloads
            .expect("the group of one")
            .signatures
            .len(),
        1,
        "one bodyless declaration is a group of one"
    );
    assert!(
        receiver_type(&fixture, page, "implOnly = new ImplOnlyCtor(1)")
            .overloads
            .is_none(),
        "an implementation-only constructor is not a group, so the structural \
         fallback still answers"
    );
}

/// The failure path: a refused selection keeps every candidate on screen and
/// invents no choice — `activeSignature` stays at the first candidate while the
/// query's own `selected` is `None`.
#[test]
fn a_refused_project_constructor_selection_presents_every_candidate() {
    let page = CONSTRUCTOR_SIGNATURE_PAGE;
    let fixture = fixture_with(page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    let help = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "new Box(true", 0),
    )
    .expect("the refused group is still presented");
    assert_eq!(
        signature_labels(&help),
        [
            "constructor(value: number)",
            "constructor(value: string, tag: string)"
        ],
        "every candidate stays presented"
    );
    assert_eq!(
        help.active_signature,
        Some(0),
        "a fail-closed outcome marks no choice, it does not drop a signature"
    );
    let group = receiver_type(&fixture, page, "boxRefused = new Box(true)")
        .overloads
        .expect("the refused group is observable");
    assert_eq!(group.outcome, "no-match", "the refusal reason");
    assert_eq!(group.selected, None, "nothing was chosen");
    assert_eq!(
        group.signatures.len(),
        help.signatures.len(),
        "the presentation is the group the query refused to choose from"
    );
}

/// The cleanup path: a candidate whose declaration text is not faithful for the
/// instantiation — a class type parameter this receiver leaves unbound — drops
/// that text and rebuilds the instantiated displays under the class name, which
/// is deterministic and not a panic.
#[test]
fn a_project_constructor_without_faithful_declaration_text_is_deterministic() {
    let page = CONSTRUCTOR_SIGNATURE_PAGE;
    let fixture = fixture_with(page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    let caret = position_after(page, "generic = new GenericCtor(", 0);
    let help =
        signature_help(&snapshot, &fixture.page, caret).expect("the rebuilt label still answers");
    assert_eq!(
        signature_labels(&help),
        ["GenericCtor(T)"],
        "the unbound instantiation rebuilds under the class name"
    );
    assert_eq!(parameter_labels(&help.signatures[0]), ["T"]);
    assert_eq!(help.active_signature, Some(0));
    let group = receiver_type(&fixture, page, "generic = new GenericCtor(1)")
        .overloads
        .expect("the group is still modelled");
    assert_eq!(
        group.outcome, "unsupported-shape",
        "the unbound type parameter is refused, not guessed"
    );
    assert_eq!(group.selected, None);
    // The refusal is a per-query read, so asking again answers identically.
    let again = signature_help(&snapshot, &fixture.page, caret).expect("the same answer");
    assert_eq!(
        signature_labels(&again),
        signature_labels(&help),
        "a dropped declaration text degrades deterministically"
    );
}

/// The non-goal boundary, on the SDK side: a callee this document does not
/// declare is answered by the SDK surface path, whose own rule is the
/// argument-**count** ranking — so a call whose count fits one candidate while
/// its argument types fit none still marks that candidate. The inference path
/// would fail closed to the first, so this is exactly the answer must not
/// change.
#[test]
fn a_callee_this_document_does_not_declare_keeps_the_surface_path() {
    let page = CONSTRUCTOR_SIGNATURE_PAGE;
    let fixture = fixture_with(page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    let help = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "new SdkBox(1, 2", 0),
    )
    .expect("the surface answers");
    assert_eq!(
        signature_labels(&help),
        [
            "constructor(value: number)",
            "constructor(value: string, tag: string)"
        ],
        "both declared constructors are presented"
    );
    assert_eq!(
        help.active_signature,
        Some(1),
        "the surface's count-based convention, unchanged by "
    );
}

/// The acceptance fixture across a module: the class's declaration and every
/// constructor member live in the other project file, so no answer may depend on
/// *this* document declaring the name.
const CROSS_FILE_CONSTRUCTOR_PAGE: &str = r#"
import { LibBox } from './lib';
const one = new LibBox(1);
const two = new LibBox('x', 'y');
"#;

const CROSS_FILE_CONSTRUCTOR_MODULE: &str = r#"
export class LibBox {
  constructor(value: number);
  constructor(value: string, tag: string);
  constructor(value: number | string, tag?: string) {}
}
"#;

/// a constructor call whose class is declared in **another project
/// file** is answered by the shared query's constructor overload group, exactly
/// like the same-document shape delivered — every bodyless candidate
/// in declaration order, labelled with the declaration's own text, and
/// `activeSignature` the candidate the query already selected with the call's
/// own argument types.
///
/// The route is the group's own **origin** fact, not "does this document
/// declare the name": `a_callee_this_document_does_not_declare_keeps_the_surface_path`
/// is the same shape declared by the SDK and keeps the surface answer.
#[test]
fn a_cross_file_project_class_answers_from_the_shared_group() {
    let page = CROSS_FILE_CONSTRUCTOR_PAGE;
    let fixture = fixture_importing(page, CROSS_FILE_CONSTRUCTOR_MODULE);
    let snapshot = fixture.snapshot();
    // (the call the query is asked about, its caret, the expected active
    // candidate, the declared parameter texts of that candidate)
    let table = [
        (
            "one = new LibBox(1)",
            "new LibBox(",
            0usize,
            &["value: number"][..],
        ),
        (
            "two = new LibBox('x', 'y')",
            "new LibBox('x', ",
            1,
            &["value: string", "tag: string"][..],
        ),
    ];
    for (call, caret, active, parameters) in table {
        let help = signature_help(&snapshot, &fixture.page, position_after(page, caret, 0))
            .expect("the cross-file group answers");
        assert_eq!(
            signature_labels(&help),
            [
                "constructor(value: number)",
                "constructor(value: string, tag: string)"
            ],
            "{call}: the imported class's bodyless candidates, in declaration \
             order, with the declaration's own text — the implementation is not \
             a candidate"
        );
        assert_eq!(
            parameter_labels(&help.signatures[active]),
            parameters,
            "{call}: the declared parameter texts travel with the candidate"
        );
        assert_eq!(
            help.active_signature,
            Some(u32::try_from(active).expect("a candidate index")),
            "{call}: activeSignature is the query's selection"
        );
        // The one rule, read twice, across the file boundary: the presentation
        // marks the candidate the shared query selected for the same call, and
        // presents exactly the candidates the query modelled.
        let group = receiver_type(&fixture, page, call)
            .overloads
            .expect("the shared query modelled the imported class's constructor group");
        assert_eq!(
            group.selected,
            Some(active),
            "{call}: the query's selection"
        );
        assert_eq!(
            group.signatures.len(),
            help.signatures.len(),
            "{call}: the presentation is the whole group"
        );
        assert!(
            group.origin.is_project(),
            "{call}: the group says its declaration is a project file's, which \
             is what let it answer instead of the SDK surface"
        );
    }
}

/// The boundary and failure shapes of the cross-file route, in one fixture: a
/// class with a single bodyless declaration, an optional parameter, a
/// zero-parameter declaration, an implementation-only class and a refused
/// selection.
const CROSS_FILE_SHAPES_PAGE: &str = r#"
import { LibSingle, LibOptional, LibZero, LibImplOnly, LibThree, LibDefaulted, LibGeneric } from './lib';
const single = new LibSingle(1);
const optional = new LibOptional(1);
const zero = new LibZero();
const implOnly = new LibImplOnly(1);
const three = new LibThree('x');
const defaulted = new LibDefaulted();
const generic = new LibGeneric(1);
const refused = new LibThree(1, 2);
"#;

const CROSS_FILE_SHAPES_MODULE: &str = r#"
export class LibSingle {
  constructor(value: number);
  constructor(value: number) {}
}
export class LibOptional {
  constructor(a: number, b?: string);
  constructor(a: number, b?: string) {}
}
export class LibZero {
  constructor();
  constructor() {}
}
export class LibImplOnly {
  constructor(value: number) {}
}
export class LibThree {
  constructor(value: number);
  constructor(value: string);
  constructor(value: boolean);
  constructor(value: number | string | boolean) {}
}
export class LibDefaulted {
  constructor(a: number = 1, b: string = 'x');
  constructor(a: number = 1, b: string = 'x') {}
}
export class LibGeneric<T> {
  constructor(value: T);
  constructor(value: T) {}
}
"#;

#[test]
fn a_cross_file_constructor_group_covers_the_local_boundaries() {
    let page = CROSS_FILE_SHAPES_PAGE;
    let fixture = fixture_importing(page, CROSS_FILE_SHAPES_MODULE);
    let snapshot = fixture.snapshot();
    // A single bodyless declaration is still a group of one, and
    // the declared text — including `?` and a default — is what it presents.
    let table = [
        (
            "single = new LibSingle(1)",
            "new LibSingle(",
            "constructor(value: number)",
            &["value: number"][..],
        ),
        (
            "optional = new LibOptional(1)",
            "new LibOptional(",
            "constructor(a: number, b?: string)",
            &["a: number", "b?: string"][..],
        ),
        (
            "zero = new LibZero()",
            "new LibZero(",
            "constructor()",
            &[][..],
        ),
    ];
    for (call, caret, header, parameters) in table {
        let help = signature_help(&snapshot, &fixture.page, position_after(page, caret, 0))
            .expect("the cross-file signature answers");
        assert_eq!(signature_labels(&help), [header], "{call}: one header");
        assert_eq!(
            parameter_labels(&help.signatures[0]),
            parameters,
            "{call}: the declared parameter texts"
        );
        assert_eq!(help.active_signature, Some(0), "{call}: the only candidate");
        let group = receiver_type(&fixture, page, call)
            .overloads
            .expect("the cross-file group of one");
        assert_eq!(group.selected, Some(0), "{call}: selected");
        assert!(group.origin.is_project(), "{call}: a project declaration");
    }

    // The defaulted declaration keeps its initializers: a nominal candidate
    // presents the declaration's own text verbatim, unlike the
    // lowered path, which hides an initializer.
    let defaulted = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "new LibDefaulted(", 0),
    )
    .expect("the defaulted declaration answers");
    assert_eq!(
        parameter_labels(&defaulted.signatures[0]),
        ["a: number = 1", "b: string = 'x'"],
        "a nominal candidate keeps the declaration's own initializer text"
    );

    // More than two candidates: all three are presented in source order.
    let three = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "new LibThree('x'", 0),
    )
    .expect("the three-candidate group answers");
    assert_eq!(
        signature_labels(&three),
        [
            "constructor(value: number)",
            "constructor(value: string)",
            "constructor(value: boolean)"
        ],
        "every bodyless candidate, in declaration order"
    );
    assert_eq!(three.active_signature, Some(1), "the string candidate");

    // The cleanup path across the file boundary: a class type parameter the
    // inline instantiation leaves unbound drops the declaration text and
    // rebuilds the instantiated displays under the class name, exactly like the
    // same-document shape.
    let generic = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "new LibGeneric(", 0),
    )
    .expect("the unbound generic instantiation still answers");
    assert_eq!(
        signature_labels(&generic),
        ["LibGeneric(T)"],
        "the unbound instantiation rebuilds under the class name"
    );
    assert_eq!(parameter_labels(&generic.signatures[0]), ["T"]);
    let group = receiver_type(&fixture, page, "generic = new LibGeneric(1)")
        .overloads
        .expect("the group is still modelled");
    assert_eq!(group.outcome, "unsupported-shape", "refused, not guessed");
    assert_eq!(group.selected, None);
    assert!(group.origin.is_project(), "still the project file's group");

    // The failure path: a refused selection keeps every candidate on screen and
    // invents no choice, exactly like the same-document shape.
    let refused = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "new LibThree(1, 2", 0),
    )
    .expect("the refused group is still presented");
    assert_eq!(refused.signatures.len(), 3, "no candidate is dropped");
    assert_eq!(
        refused.active_signature,
        Some(0),
        "a refusal marks no choice"
    );
    let group = receiver_type(&fixture, page, "refused = new LibThree(1, 2)")
        .overloads
        .expect("the refused group is observable");
    assert_eq!(group.outcome, "no-match", "the refusal reason");
    assert_eq!(group.selected, None, "nothing was chosen");

    // The implementation-only class declares no bodyless constructor, so no
    // group exists across the file boundary either and the surface path (which
    // renders the declared `constructor` member the class does have) answers.
    assert!(
        receiver_type(&fixture, page, "implOnly = new LibImplOnly(1)")
            .overloads
            .is_none(),
        "an implementation-only constructor is not a group"
    );
    let impl_only = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "new LibImplOnly(", 0),
    )
    .expect("the declared constructor still answers");
    assert_eq!(
        signature_labels(&impl_only),
        ["constructor(value: number)"],
        "the implementation is the only declared constructor"
    );
    assert_eq!(impl_only.active_signature, Some(0));
}

/// A second project file, for the same-name cross-file axis below.
/// The same **name** declared both by an imported project file and by the SDK
/// surface: the project declaration wins the group and the SDK one does not leak
/// into it, because the project binding shadows the ambient group (the shared
/// resolver's own rule) and the group travels with the origin that says so.
///
/// The SDK's `Box` (from [`SIG_DTS_TEXT`], the same class name) declares two
/// bodyless constructors with a different second parameter; a leak would show up
/// as its `constructor(value: string, tag: string)` candidate.
#[test]
fn a_cross_file_project_class_shadowing_an_sdk_name_answers_from_the_project_file() {
    const PAGE_TEXT: &str = r#"
import { Box } from './lib';
const one = new Box(1);
"#;
    const MODULE_TEXT: &str = r#"
export class Box {
  constructor(value: number);
  constructor(value: number) {}
}
"#;
    let fixture = fixture_importing(PAGE_TEXT, MODULE_TEXT);
    let snapshot = fixture.snapshot();
    let help = signature_help(
        &snapshot,
        &fixture.page,
        position_after(PAGE_TEXT, "new Box(", 0),
    )
    .expect("the imported project class answers");
    assert_eq!(
        signature_labels(&help),
        ["constructor(value: number)"],
        "the imported project declaration's own candidate"
    );
    assert_eq!(
        parameter_labels(&help.signatures[0]),
        ["value: number"],
        "and its own declared text"
    );
    assert_eq!(help.active_signature, Some(0));
    let group = receiver_type(&fixture, PAGE_TEXT, "one = new Box(1)")
        .overloads
        .expect("the project declaration's group");
    assert_eq!(group.signatures.len(), 1, "the SDK class did not merge in");
    assert!(
        group.origin.is_project(),
        "the declaration is the project file's"
    );
}

/// The SDK declares the class itself, in the areas the ambient predicate does
/// **not** cover: `api/@ohos.*` module files and `kits/@kit.*` barrels. Both are
/// still the SDK's, so neither may reach the project constructor group — the
/// class keeps the surface path and the surface's parameter-count
/// `activeSignature`.
///
/// The contrast with the project fixture is the whole test: the same two
/// bodyless candidates and the same call answer through the surface here
/// (`activeSignature = Some(1)`) and through the group there (`Some(0)` for
/// `new LibBox(1, 2)`, where the query refuses the call).
#[test]
fn an_sdk_module_class_keeps_the_surface_path() {
    const API_PAGE: &str = r#"
import { ApiBox } from '@ohos.lib_box';
const box = new ApiBox(1, 2);
"#;
    const API_DECLARATION: &str = r#"
export declare class ApiBox {
  constructor(value: number);
  constructor(value: string, tag: string);
}
"#;
    let fixture = fixture_importing_sdk_declaration(API_PAGE, SDK_API_DTS, API_DECLARATION);
    let snapshot = fixture.snapshot();
    let help = signature_help(
        &snapshot,
        &fixture.page,
        position_after(API_PAGE, "new ApiBox(1, 2", 0),
    )
    .expect("the surface answers an SDK module class");
    assert_eq!(
        signature_labels(&help),
        [
            "constructor(value: number)",
            "constructor(value: string, tag: string)"
        ],
        "both declared constructors are presented"
    );
    assert_eq!(
        help.active_signature,
        Some(1),
        "the surface's count-based convention, not the group's query selection"
    );
    // The query models the group for this class as well; the origin is what
    // keeps it on the surface path, so read both facts here.
    let group = receiver_type(&fixture, API_PAGE, "box = new ApiBox(1, 2)")
        .overloads
        .expect("the shared query models the SDK class's group too");
    assert!(
        !group.origin.is_project(),
        "an `api/@ohos.*` declaration is the SDK's, not the project's"
    );
    assert_eq!(
        group.selected, None,
        "the query refuses this call, which is why the surface must answer"
    );

    const KITS_PAGE: &str = r#"
import { KitBox } from '@kit.lib_box';
const box = new KitBox(1, 2);
"#;
    const KITS_DECLARATION: &str = r#"
export declare class KitBox {
  constructor(value: number);
  constructor(value: string, tag: string);
}
"#;
    let fixture = fixture_importing_sdk_declaration(KITS_PAGE, SDK_KITS_DTS, KITS_DECLARATION);
    let snapshot = fixture.snapshot();
    let help = signature_help(
        &snapshot,
        &fixture.page,
        position_after(KITS_PAGE, "new KitBox(1, 2", 0),
    )
    .expect("the surface answers a kit-barrel class");
    assert_eq!(
        signature_labels(&help),
        [
            "constructor(value: number)",
            "constructor(value: string, tag: string)"
        ],
        "the kit barrel declares the class for the SDK"
    );
    assert_eq!(
        help.active_signature,
        Some(1),
        "and the surface's own selection rule still answers"
    );
    assert!(
        !receiver_type(&fixture, KITS_PAGE, "box = new KitBox(1, 2)")
            .overloads
            .expect("the query models the kit class's group too")
            .origin
            .is_project(),
        "a `kits/@kit.*` declaration is the SDK's, not the project's"
    );
}

#[test]
fn receiver_overload_refusals_fail_closed_and_stay_observable() {
    let page = receiver_page();
    let fixture = fixture_with(&page, RECEIVER_DTS);
    let (display, chosen, outcome, count) =
        receiver_selection(&fixture, &page, "made = new Ambiguous().amb(1)");
    assert_eq!(display, "unknown");
    assert_eq!(chosen, None);
    assert_eq!(outcome, "ambiguous");
    assert_eq!(count, 2, "both signatures stay observable");
    let (display, chosen, outcome, _) =
        receiver_selection(&fixture, &page, "wrong = new NoMatch().only('x')");
    assert_eq!(display, "unknown");
    assert_eq!(chosen, None);
    assert_eq!(outcome, "no-match");
    let (display, chosen, outcome, _) =
        receiver_selection(&fixture, &page, "unsure = new Fuzzy().fuzzy(1)");
    assert_eq!(display, "unknown");
    assert_eq!(chosen, None);
    assert_eq!(outcome, "unsupported-shape");
}

#[test]
fn an_exhausted_receiver_budget_fails_closed() {
    let page = receiver_page();
    let fixture = fixture_with(&page, RECEIVER_DTS);
    let at = receiver_type(&fixture, &page, "capped = new Many().many(1)");
    let overloads = at.overloads.expect("the receiver group");
    assert_eq!(at.display, "unknown");
    assert_eq!(overloads.selected, None);
    assert_eq!(overloads.outcome, "budget-exhausted");
    assert_eq!(overloads.signatures.len(), OverloadBudget::DEFAULT + 8);
}

/// The **cleanup** path of the receiver slice: a request the budget abandons
/// leaves no poisoned state behind.
///
/// `OverloadBudget` is a per-request value — a `Copy` remaining-count threaded
/// by `&mut` through one selection and never stored — and the shared query
/// memoizes its result per query, so exhausting one request can neither drain
/// a budget another request reads nor turn into the answer a later request
/// sees. The assertions below are what make that structural claim falsifiable:
/// should the budget ever become sticky or shared (a per-def, per-file or
/// thread-global counter) the abandoned `Many` request would leave it at zero,
/// and the well-formed groups that follow would answer `budget-exhausted` /
/// `unknown` / `None` instead of the pinned answers here. The def-level ledger
/// check is the discriminating half: inside `probeAfter` the two calls share
/// one def, one body walk and one memo scope, so a budget shared at any of
/// those levels shows up there first, and a give-up cached against anything
/// coarser than one call site would poison the second call too.
#[test]
fn an_abandoned_receiver_request_leaves_no_poisoned_state() {
    let page = receiver_page();
    let fixture = fixture_with(&page, RECEIVER_DTS);
    // The give-up itself: recorded first so the later answers can only be read
    // as "the request ended here", not "everything is unknown here".
    let (display, chosen, outcome, _) =
        receiver_selection(&fixture, &page, "capped = new Many().many(1)");
    assert_eq!(display, "unknown");
    assert_eq!(chosen, None);
    assert_eq!(outcome, "budget-exhausted");
    // A well-formed receiver group elsewhere in the same document still answers
    // the query's real selection.
    let (display, chosen, outcome, candidates) =
        receiver_selection(&fixture, &page, "runNumber = calc.run(1)");
    assert_eq!(display, "string", "the cleanup claim: nothing leaked");
    assert_eq!(chosen, Some(0), "the cleanup claim: nothing leaked");
    assert_eq!(outcome, "selected", "the cleanup claim: nothing leaked");
    assert_eq!(
        candidates, 3,
        "the implementation is still excluded after the abandonment"
    );
    // And a call *after* the abandoned one inside a single def, which is where
    // a shared budget or a sticky memo would surface first: the ledger holds
    // the give-up and the resolution side by side.
    let ledger = receiver_ledger(&fixture, "probeAfter");
    assert_eq!(
        ledger.selected, 1,
        "the call after the abandoned request still resolves"
    );
    let reasons: Vec<(&str, usize)> = ledger
        .degraded
        .iter()
        .map(|entry| (entry.reason, entry.count))
        .collect();
    assert_eq!(
        reasons,
        vec![("budget-exhausted", 1)],
        "the abandoned request is recorded, and nothing else is"
    );
}

#[test]
fn the_receiver_ledger_records_every_refusal_and_resolution() {
    let page = receiver_page();
    let fixture = fixture_with(&page, RECEIVER_DTS);
    let ledger = receiver_ledger(&fixture, "probe");
    assert_eq!(ledger.selected, 3, "run, opt and pair resolve");
    let reasons: Vec<(&str, usize)> = ledger
        .degraded
        .iter()
        .map(|entry| (entry.reason, entry.count))
        .collect();
    assert_eq!(
        reasons,
        vec![
            ("ambiguous", 1),
            ("no-match", 1),
            ("unsupported-shape", 1),
            ("budget-exhausted", 1),
        ],
        "reasons are first-seen and counted"
    );
}

#[test]
fn project_methods_and_the_sdk_surface_select_the_same_candidate() {
    let page = receiver_page();
    let fixture = fixture_with(&page, RECEIVER_DTS);
    // The same declared shape in two representations selects the same
    // candidate and answers the same return type.
    //
    // Each side is pinned to the concrete answer the table-driven
    // `project_source_method_overloads_are_selected_by_the_shared_rule` and
    // `project_source_constructor_overloads_are_selected_by_the_shared_rule`
    // already record, and only then compared. Comparing the two alone would
    // still pass with both sides broken the same way — both `unknown`, both
    // `None` — which is exactly the failure mode the issue's "same result for
    // the same shape as the SDK surface" criterion exists to catch.
    let project = receiver_type(&fixture, &page, "runNumber = calc.run(1)");
    let sdk = receiver_type(&fixture, &page, "sdkRun = new SdkCalc().run(1)");
    let project_group = project.overloads.as_ref().expect("project group");
    let sdk_group = sdk.overloads.as_ref().expect("SDK group");
    assert_eq!(
        project.display, "string",
        "the `number` overload's return type"
    );
    assert_eq!(project_group.selected, Some(0), "the `number` overload");
    assert_eq!(project_group.outcome, "selected");
    assert_eq!(
        project_group.signatures.len(),
        3,
        "the implementation is excluded"
    );
    assert_eq!(
        sdk.display, "string",
        "the SDK `number` overload's return type"
    );
    assert_eq!(sdk_group.selected, Some(0), "the SDK `number` overload");
    assert_eq!(sdk_group.outcome, "selected");
    assert_eq!(
        sdk_group.signatures.len(),
        3,
        "the implementation is excluded on the surface path too"
    );
    assert_eq!(project.display, sdk.display, "same selected return type");
    assert_eq!(project_group.selected, sdk_group.selected);
    assert_eq!(project_group.outcome, sdk_group.outcome);
    // A generic method group agrees too.
    let project_pair = receiver_type(&fixture, &page, "pairBoth = calc.pair(1, 's')");
    let sdk_pair = receiver_type(&fixture, &page, "sdkPair = new SdkPair().pair(1, 's')");
    let project_pair_group = project_pair.overloads.as_ref().expect("project");
    let sdk_pair_group = sdk_pair.overloads.as_ref().expect("SDK");
    assert_eq!(
        project_pair.display, "'s'",
        "the instantiated `U` return type"
    );
    assert_eq!(
        project_pair_group.selected,
        Some(0),
        "the two-parameter overload"
    );
    assert_eq!(
        project_pair_group.signatures.len(),
        2,
        "the implementation is excluded"
    );
    assert_eq!(
        sdk_pair.display, "'s'",
        "the SDK instantiated `U` return type"
    );
    assert_eq!(
        sdk_pair_group.selected,
        Some(0),
        "the SDK two-parameter overload"
    );
    assert_eq!(
        sdk_pair_group.signatures.len(),
        2,
        "no implementation on the surface path"
    );
    assert_eq!(project_pair.display, sdk_pair.display);
    assert_eq!(project_pair_group.selected, sdk_pair_group.selected);
    // And a constructor group.
    let project_box = receiver_type(&fixture, &page, "boxTwo = new Box('x', 'y')");
    let sdk_box = receiver_type(&fixture, &page, "sdkBox = new SdkBox('x', 'y')");
    let project_box_group = project_box.overloads.as_ref().expect("project");
    let sdk_box_group = sdk_box.overloads.as_ref().expect("SDK");
    assert_eq!(
        project_box_group.selected,
        Some(1),
        "the two-parameter constructor"
    );
    assert_eq!(project_box_group.outcome, "selected");
    assert_eq!(
        sdk_box_group.selected,
        Some(1),
        "the SDK two-parameter constructor"
    );
    assert_eq!(sdk_box_group.outcome, "selected");
    assert_eq!(project_box_group.selected, sdk_box_group.selected);
    assert_eq!(project_box_group.outcome, sdk_box_group.outcome);
}

#[test]
fn the_sdk_surface_agrees_with_the_project_receiver_group_shape() {
    let page = receiver_page();
    let fixture = fixture_with(&page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    let graph = arkts_lsp::analysis::ModuleGraph::new(&snapshot);
    let main = graph.load(Path::new(PAGE)).expect("the page loads");
    let surface = SdkSurface::new(&snapshot, &graph);
    let run = surface
        .member_call_signatures(&main, "SdkCalc", "run")
        .expect("the SDK member resolves");
    let run_shapes = shapes_of(&run.signatures);
    let project = receiver_type(&fixture, &page, "runNumber = calc.run(1)");
    let project_run_shapes = receiver_shapes(&project);
    assert_eq!(
        project_run_shapes, run_shapes,
        "the project declaration and the SDK declaration expose the same candidate shapes"
    );
    assert_eq!(
        project_run_shapes.len(),
        3,
        "the implementation is not a candidate"
    );
    // `run` cannot carry the ordering equivalence on its own: its three
    // candidates each take exactly one required parameter, so shape ranking
    // ties at one argument (three equal keys, no unique best) and admits
    // nothing at two or three — every count answers `None`, on both sides.
    // What separates `run`'s candidates is `select`'s assignability, pinned
    // concretely by `project_source_method_overloads_are_selected_by_the_shared_rule`.
    // The equivalence below therefore runs on the generic `pair<T, U>(x, y)` /
    // `pair<T>(x)` group, whose candidates accept disjoint arities and so
    // produce a real, differing `best` at each count.
    let pair = surface
        .member_call_signatures(&main, "SdkPair", "pair")
        .expect("the SDK generic member resolves");
    let pair_shapes = shapes_of(&pair.signatures);
    let project_pair_shapes = receiver_shapes(&receiver_type(
        &fixture,
        &page,
        "pairBoth = calc.pair(1, 's')",
    ));
    assert_eq!(
        project_pair_shapes, pair_shapes,
        "the generic group exposes the same candidate shapes on both paths"
    );
    assert_eq!(
        pair_shapes.len(),
        2,
        "the implementation is not a candidate"
    );
    // One argument: only `pair<T>(x)` accepts it (the two-parameter candidate's
    // first parameter is required). Two: only `pair<T, U>(x, y)` does. The
    // concrete indices are the ones
    // `project_source_method_overloads_are_selected_by_the_shared_rule` pins
    // for `pairSingle = calc.pair(2)` and `pairBoth = calc.pair(1, 's')`.
    for (arguments, expected) in [(1usize, Some(1)), (2, Some(0))] {
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        let from_project =
            rank_shapes(&project_pair_shapes, arguments, &mut budget).expect("ranked");
        let mut budget = OverloadBudget::new(OverloadBudget::DEFAULT);
        let from_surface = rank_shapes(&pair_shapes, arguments, &mut budget).expect("ranked");
        assert_eq!(
            from_project.best, expected,
            "argument count {arguments}: the project group's concrete best"
        );
        assert_eq!(
            from_surface.best, expected,
            "argument count {arguments}: the SDK declaration's concrete best"
        );
    }
}

#[test]
fn project_receiver_signature_help_presents_every_overload_and_the_selection() {
    let page = receiver_page();
    let fixture = fixture_with(&page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    // The query models the group, so signature help renders all three
    // candidates and marks the one the shared selection chose. Each label is
    // the declaration's own text, verbatim: the nominal POD
    // carries it as data, so it no longer degrades to `run(number)`.
    let one = signature_help(
        &snapshot,
        &fixture.page,
        position_after(&page, "runNumber = calc.run(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(one.signatures.len(), 3, "every overload is presented");
    assert_eq!(one.active_signature, Some(0));
    assert_eq!(
        signature_labels(&one),
        [
            "run(value: number)",
            "run(value: string)",
            "run(value: boolean)"
        ],
        "the nominal candidates keep their declaration headers"
    );
    for (index, display) in ["number", "string", "boolean"].into_iter().enumerate() {
        assert_eq!(
            parameter_labels(&one.signatures[index]),
            [format!("value: {display}")],
            "candidate {index} keeps its declared parameter name"
        );
    }
    // The same for the other groups the fixture declares: the optional marker,
    // the declared generic header, and the declaration's own `...` spelling all
    // survive.
    let two = signature_help(
        &snapshot,
        &fixture.page,
        position_after(&page, "optTwo = calc.opt('x', ", 0),
    )
    .expect("inference-backed help");
    assert_eq!(two.signatures.len(), 2);
    assert_eq!(two.active_signature, Some(1));
    assert_eq!(two.signatures[1].label, "opt(a: string, b?: string)");
    assert_eq!(
        parameter_labels(&two.signatures[1]),
        ["a: string", "b?: string"]
    );
    let pair = signature_help(
        &snapshot,
        &fixture.page,
        position_after(&page, "pairBoth = calc.pair(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(pair.active_signature, Some(0));
    assert_eq!(pair.signatures[0].label, "pair<T, U>(x: T, y: U)");
    assert_eq!(parameter_labels(&pair.signatures[0]), ["x: T", "y: U"]);
    let rest = signature_help(
        &snapshot,
        &fixture.page,
        position_after(&page, "restTail = calc.rest(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(rest.active_signature, Some(0));
    assert_eq!(rest.signatures[0].label, "rest(a: number, ...xs: string[])");
    assert_eq!(
        parameter_labels(&rest.signatures[0]),
        ["a: number", "...xs: string[]"]
    );
}

/// One method shape declared **twice** over one fixture: as a class method and
/// as a same-scope `function` overload group, with the exact same declaration
/// text. The two inference paths are called through the one feature and their
/// labels compared verbatim; `RECEIVER_DTS`'s `SdkCalc.run` is the third
/// representation of the same shape.
const CONTRAST_PAGE: &str = r#"
class Both {
  run(value: number): string;
  run(value: string): number;
  run(value: number | string): string { return String(value); }
}
function run(value: number): string;
function run(value: string): number;
function run(value: number | string): string { return String(value); }
const fromMethod = new Both().run(1);
const fromFunction = run(1);
// One SDK use, so the loading plan publishes the declaration file the ambient
// index reads; the surface read below is otherwise independent of the page.
const sdkRun = new SdkCalc().run(1);
"#;

#[test]
fn nominal_function_and_surface_overload_labels_agree_verbatim() {
    let fixture = fixture_with(CONTRAST_PAGE, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    // The project method's label through the shared inference query.
    let method = signature_help(
        &snapshot,
        &fixture.page,
        position_after(CONTRAST_PAGE, "fromMethod = new Both().run(", 0),
    )
    .expect("inference-backed help");
    // The same declaration text as a same-scope `function` group.
    let function = signature_help(
        &snapshot,
        &fixture.page,
        position_after(CONTRAST_PAGE, "fromFunction = run(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(
        signature_labels(&method),
        signature_labels(&function),
        "the nominal and lowered paths render the same declaration text"
    );
    assert_eq!(
        signature_labels(&method),
        ["run(value: number)", "run(value: string)"],
        "the project method keeps its declaration headers"
    );
    for (index, display) in ["number", "string"].into_iter().enumerate() {
        assert_eq!(
            parameter_labels(&method.signatures[index]),
            [format!("value: {display}")]
        );
        assert_eq!(
            parameter_labels(&method.signatures[index]),
            parameter_labels(&function.signatures[index]),
            "candidate {index}: the nominal and lowered parameter labels agree"
        );
    }
    // The SDK surface declares the same shape. `SurfaceSignature::label` is
    // the header **plus the declared return type** by design, while a nominal
    // overload header is the header alone, so the return suffix is accounted
    // for before comparing; the per-parameter labels are already directly
    // comparable. `sdk_signature_help`/`signature_help_from_surface` are
    // untouched by, so this only reads the surface.
    //
    // The suffix is stripped from `label` rather than read from the new
    // `SurfaceSignature::declaration_label` on purpose: this file must compile
    // against pre-change `src/` so the red-before-green run is a real assertion
    // failure (`run(number)` vs `run(value: number)`) instead of a compile
    // error. The new field is exercised transitively by the nominal path under
    // test (it is what `NominalSignature::declared` is built from).
    let graph = arkts_lsp::analysis::ModuleGraph::new(&snapshot);
    let main = graph.load(Path::new(PAGE)).expect("the page loads");
    let surface = SdkSurface::new(&snapshot, &graph);
    let sdk = surface
        .member_call_signatures(&main, "SdkCalc", "run")
        .expect("the SDK member resolves");
    assert_eq!(sdk.signatures.len(), 3, "the SDK group is unchanged");
    let sdk_label = sdk.signatures[0].label.clone();
    assert_eq!(sdk_label, "run(value: number): string");
    let sdk_header = sdk_label
        .strip_suffix(": string")
        .expect("the surface label carries the declared return type");
    assert_eq!(
        sdk_header, method.signatures[0].label,
        "the surface header and the nominal header agree"
    );
    assert_eq!(
        sdk.signatures[0].parameters[0].label,
        parameter_labels(&method.signatures[0])[0],
        "the surface and nominal parameter labels agree verbatim"
    );
}

#[test]
fn a_single_declaration_receiver_keeps_its_declaration_label() {
    // The boundary case: a member with exactly **one** bodyless declaration is
    // still a group, so signature help reaches this same nominal
    // path. Every declaration below keeps its own text, including a default
    // initializer and a declared generic list.
    let page = group_of_one_page();
    let fixture = fixture_with(&page, GROUP_OF_ONE_DTS);
    let snapshot = fixture.snapshot();
    // (call needle, expected header, expected parameter labels)
    let table = [
        (
            "oneNumber = new OnlyOne().m(",
            "m(a: number)",
            ["a: number"].as_slice(),
        ),
        (
            "optGiven = new OptionalOne().opt(",
            "opt(a: number, b?: string)",
            ["a: number", "b?: string"].as_slice(),
        ),
        (
            "defaultedExplicit = new DefaultOne().dflt(",
            "dflt(a: number = 0)",
            ["a: number = 0"].as_slice(),
        ),
        (
            "rested = new RestOne().rst(",
            "rst(a: number, ...xs: string[])",
            ["a: number", "...xs: string[]"].as_slice(),
        ),
        (
            "generic = new GenericOne().gen(",
            "gen<T>(x: T)",
            ["x: T"].as_slice(),
        ),
    ];
    for (needle, header, params) in table {
        let help = signature_help(&snapshot, &fixture.page, position_after(&page, needle, 0))
            .expect("inference-backed help");
        assert_eq!(help.signatures.len(), 1, "{needle}: the group of one");
        assert_eq!(help.signatures[0].label, header, "{needle}: the header");
        assert_eq!(
            parameter_labels(&help.signatures[0]),
            params,
            "{needle}: the declared parameter texts"
        );
    }
}

/// A **direct reference to a generic instantiation** (`GenBox<number>`), one
/// member of that declaration that spells no type parameter at all, the same
/// declaration inherited through a generic base (`GenSub extends
/// GenBase<number>`), and the inline `new` site whose receiver type carries no
/// written argument. All four are pinned together because they are the four
/// ways a generic declaration reaches signature help.
const GENERIC_RECEIVER_PAGE: &str = r#"
class GenBox<T> {
  m(x: T): T;
  m(x: T): T { return x; }
  plain(x: number): number;
  plain(x: number): number { return x; }
}
const genBox: GenBox<number> = new GenBox<number>();
const genBoxCall = genBox.m(1);
const plainCall = genBox.plain(1);
const inlineGenBoxCall = new GenBox<number>().m(1);

class GenBase<T> {
  g(x: T): T;
  g(x: T): T { return x; }
}
class GenSub extends GenBase<number> {}
const genSub = new GenSub();
const inheritedGenCall = genSub.g(1);
"#;

/// The token index of the token starting at the first `needle` in `text`: how a
/// test drives the SDK projection at one receiver expression.
fn token_at(text: &str, needle: &str) -> usize {
    let start = text.find(needle).expect("needle present") as u32;
    arkts_lsp::syntax::lex(text)
        .tokens
        .iter()
        .position(|token| u32::from(token.range.start()) == start)
        .expect("a token starts at the needle")
}

/// a **directly referenced** generic instantiation presents the
/// declaration's own text with the reference's arguments substituted —
/// `GenBox<number>`'s `m(x: T)` reaches the user as `m(x: number)` — instead of
/// falling back to the instantiated display (`m(number)`), which lost the
/// declared parameter name. The substituted text is compared **verbatim** with
/// the SDK projection path over the same fixture (`members_of_surface_type` with
/// the written `GenBox<number>`), because the point of the change is that the
/// three sources of one declaration are one rendering, not three.
#[test]
fn a_directly_referenced_generic_instantiation_substitutes_its_declaration_text() {
    let page = GENERIC_RECEIVER_PAGE;
    let fixture = fixture_with(page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    let declared = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "genBoxCall = genBox.m(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(declared.signatures.len(), 1, "the group of one");
    assert_eq!(
        declared.signatures[0].label, "m(x: number)",
        "the class's `T` is substituted inside the declaration text"
    );
    assert_eq!(parameter_labels(&declared.signatures[0]), ["x: number"]);

    // The **SDK projection path** over the same fixture: the receiver's own
    // declared type `GenBox<number>`, read through the surface projection that
    // already substituted the written argument.
    let graph = arkts_lsp::analysis::ModuleGraph::new(&snapshot);
    let main = graph.load(Path::new(PAGE)).expect("the page loads");
    let surface = SdkSurface::new(&snapshot, &graph);
    let tokens = arkts_lsp::syntax::lex(page).tokens;
    let projected = surface
        .project_expression(&main, page, &tokens, token_at(page, "genBox.m(1)"))
        .expect("the receiver projects to its declared type");
    let sdk = projected
        .member_call_signatures("m")
        .expect("the projected type declares `m`");
    // The surface presents the implementation too (its `has_body` filter is the
    // selection's business, not presentation's); the bodyless declaration is the
    // candidate the nominal path under test answers with.
    assert_eq!(sdk.signatures.len(), 2, "declaration plus implementation");
    let sdk_declaration = sdk
        .signatures
        .iter()
        .find(|signature| !signature.has_body)
        .expect("the declaration is presented too");
    assert_eq!(
        sdk_declaration.declaration_label, declared.signatures[0].label,
        "the nominal label and the surface projection are the same rendering"
    );
    assert_eq!(
        sdk_declaration.parameters[0].label,
        parameter_labels(&declared.signatures[0])[0],
        "the parameter labels are the same rendering too"
    );

    // The boundary of the change: a member
    // of the generic declaration that spells **no** type parameter keeps its
    // declared text — it was already faithful, and the substitution must not
    // disturb it.
    let plain = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "plainCall = genBox.plain(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(plain.signatures[0].label, "plain(x: number)");
    assert_eq!(parameter_labels(&plain.signatures[0]), ["x: number"]);

    // The inherited member: the surface substituted `T -> number` on the
    // heritage edge, so the text is faithful and is kept verbatim. The
    // substitution this issue adds must not change that path.
    let inherited = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "inheritedGenCall = genSub.g(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(inherited.signatures.len(), 1);
    assert_eq!(
        inherited.signatures[0].label, "g(x: number)",
        "a generic base's member reaches the user substituted"
    );
    assert_eq!(parameter_labels(&inherited.signatures[0]), ["x: number"]);

    // `new GenBox<number>().m(1)`: the receiver's own type is `(T) => T` in this
    // build — `Expr::New` answers the class **value**'s type, which does not
    // carry the `new` site's written type arguments (the call then types
    // `unknown`) — so this reference supplies no argument and there is nothing
    // to substitute. That is a pre-existing receiver-typing gap, not a label
    // one, and the rule under test still holds: the header that spells the
    // unbound `T` is dropped and the receiver's own display answers.
    let inline = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "inlineGenBoxCall = new GenBox<number>().m(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(inline.signatures.len(), 1, "the group of one");
    assert_eq!(
        inline.signatures[0].label, "m(T)",
        "an unbound parameter is never presented as a substituted text"
    );
    assert_eq!(parameter_labels(&inline.signatures[0]), ["T"]);
}

/// The **boundary** shapes a generic declaration can present: a
/// member the instantiation only partly binds, a method whose own type parameter
/// **shadows** the class's, and an argument the adapter cannot spell as a
/// surface type at all (`1e999` interns as the error type). Each has a stated,
/// deterministic outcome; none may present a declaration text as substituted
/// when the substitution did not happen.
const GENERIC_BOUNDARY_PAGE: &str = r#"
class Pair<A, B> {
  both(x: A, y: B): A;
  both(x: A, y: B): A { return x; }
}
class Shadow<T> {
  m<T>(x: T): T;
  m<T>(x: T): T { return x; }
}
class Unspellable<T> {
  m(x: T): T;
  m(x: T): T { return x; }
}
const partial: Pair<number> = new Pair<number>();
const partialCall = partial.both(1, 'x');
const shadowed: Shadow<number> = new Shadow<number>();
const shadowCall = shadowed.m(1);
const unspellable: Unspellable<1e999> = null;
const unspellableCall = unspellable.m(1);
"#;

#[test]
fn a_partly_bound_instantiation_falls_back_to_the_instantiated_display() {
    let page = GENERIC_BOUNDARY_PAGE;
    let fixture = fixture_with(page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    // `Pair<number>` binds `A` and leaves `B` unbound, so the declaration text
    // `both(x: A, y: B)` is only half substituted. The candidate must not show
    // that half-substituted text as if it were this instantiation's surface: it
    // degrades to the instantiated display, which is what the pre- path
    // answered and what the receiver type actually carries.
    let partial = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "partialCall = partial.both(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(partial.signatures.len(), 1, "the group of one");
    assert_eq!(
        partial.signatures[0].label, "both(number, B)",
        "a parameter this instantiation does not bind drops the declared text"
    );
    assert_eq!(parameter_labels(&partial.signatures[0]), ["number", "B"]);
}

#[test]
fn a_method_type_parameter_that_shadows_the_classs_is_not_substituted() {
    let page = GENERIC_BOUNDARY_PAGE;
    let fixture = fixture_with(page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    // `Shadow<number>`'s `T` and `m`'s own `T` are different parameters: the
    // method declares `T`, so it shadows the class's and the instantiation's
    // `number` must not reach it — neither in the text nor in the candidate's
    // parameter type, which the shared selection reads.
    let shadowed = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "shadowCall = shadowed.m(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(shadowed.signatures.len(), 1, "the group of one");
    assert_eq!(
        shadowed.signatures[0].label, "m<T>(x: T)",
        "the method's own `T` shadows the class's, so it stays as written"
    );
    assert_eq!(parameter_labels(&shadowed.signatures[0]), ["x: T"]);
    // The candidate's parameter type at the call site is bound by the **call's**
    // own argument (`1`), never by the class's `number`: had the class binding
    // reached the shadowed name, the display would read `number`.
    assert_eq!(
        receiver_type(&fixture, page, "shadowCall = shadowed.m(1)")
            .overloads
            .expect("a receiver group")
            .signatures[0]
            .params[0]
            .display,
        "1",
        "the candidate's parameter type is the method's own parameter"
    );
}

/// Members whose declared type the surface reader keeps **verbatim**
/// ([`SurfaceType::Opaque`](arkts_lsp::analysis::sdk_surface::SurfaceType))
/// because it models no such expression: `keyof T`, a conditional type and an
/// indexed access. Substitution cannot reach a type parameter inside one of
/// them, so a declaration text that spells the class's `T` there is **not** a
/// faithful surface for the instantiation — presenting it would leak a bare
/// `T` to the user where the type is really `unknown`.
const OPAQUE_GENERIC_PAGE: &str = r#"
class Opaque<T> {
  keys(x: keyof T): void;
  keys(x: keyof T): void {}
  conditional(x: T extends number ? 1 : 2): void;
  conditional(x: T extends number ? 1 : 2): void {}
  indexed(x: T['a']): void;
  indexed(x: T['a']): void {}
}
const opaque: Opaque<number> = new Opaque<number>();
const keysCall = opaque.keys(1);
const conditionalCall = opaque.conditional(1);
const indexedCall = opaque.indexed(1);
"#;

#[test]
fn a_member_type_the_surface_cannot_substitute_never_leaks_a_type_parameter() {
    let page = OPAQUE_GENERIC_PAGE;
    let fixture = fixture_with(page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    // Each row is one unmodelled type expression whose only content the reader
    // can see is the bare class parameter. The declaration text spells `T` and
    // the substitution cannot rewrite it, so the candidate drops the text and
    // answers with the instantiated display — the pre- rendering, which is
    // what the base answered for all three.
    let table = [
        ("keysCall = opaque.keys(", "keys"),
        ("conditionalCall = opaque.conditional(", "conditional"),
        ("indexedCall = opaque.indexed(", "indexed"),
    ];
    for (needle, callee) in table {
        let help = signature_help(&snapshot, &fixture.page, position_after(page, needle, 0))
            .expect("inference-backed help");
        assert_eq!(help.signatures.len(), 1, "{needle}: the group of one");
        assert_eq!(
            help.signatures[0].label,
            format!("{callee}(unknown)"),
            "{needle}: an unsubstitutable declaration text is dropped, not shown as `T`"
        );
        assert_eq!(
            parameter_labels(&help.signatures[0]),
            ["unknown"],
            "{needle}: the parameter is the instantiated display"
        );
    }
}

/// A generic argument that **mentions a type parameter of its own scope**
/// (`Nested<Array<T>>` inside a generic function): the argument is a type the
/// member's declaration type parameter is bound to, and the member's own text
/// spells it back. This is the shape a single substituted read would corrupt —
/// interning the surface's already-substituted type would apply the binding a
/// second time (`T[][]`) — so it is pinned separately from the plain
/// instantiation.
const NESTED_GENERIC_PAGE: &str = r#"
class Nested<U> {
  m(x: U): U;
  m(x: U): U { return x; }
}
function nest<T>(w: Nested<Array<T>>) {
  const nestedCall = w.m(null);
  return nestedCall;
}
"#;

#[test]
fn a_generic_argument_that_mentions_a_type_parameter_is_substituted_once() {
    let page = NESTED_GENERIC_PAGE;
    let fixture = fixture_with(page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    let help = signature_help(
        &snapshot,
        &fixture.page,
        position_after(page, "nestedCall = w.m(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(help.signatures.len(), 1, "the group of one");
    // The surface renders the substitution exactly as the source wrote the
    // argument (`Array<T>` is a *named* reference in this build; only `T[]`
    // spells a type-core array), so the declared text and the candidate's own
    // display agree verbatim.
    assert_eq!(
        help.signatures[0].label, "m(x: Array<T>)",
        "the class's `U` is replaced by the argument once, in its own spelling"
    );
    assert_eq!(parameter_labels(&help.signatures[0]), ["x: Array<T>"]);
    // The candidate's own parameter type is the argument exactly — not the
    // argument with the class's binding applied a second time (`Array<Array<T>>`
    // in the same spelling).
    assert_eq!(
        receiver_type(&fixture, page, "nestedCall = w.m(null)")
            .overloads
            .expect("a receiver group")
            .signatures[0]
            .params[0]
            .display,
        "Array<T>",
        "the instantiation is applied once"
    );
}

#[test]
fn an_argument_that_cannot_be_spelled_as_a_surface_type_degrades_deterministically() {
    let page = GENERIC_BOUNDARY_PAGE;
    let fixture = fixture_with(page, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    // `1e999` is not a finite number literal, so it interns as the error type —
    // an argument this adapter cannot spell as a surface type. The type
    // parameter stays unbound, the declaration text is dropped, and the
    // instantiated display answers: the answer is defined, and no declaration
    // text is presented as substituted with an argument that was never rendered.
    let query = || {
        signature_help(
            &snapshot,
            &fixture.page,
            position_after(page, "unspellableCall = unspellable.m(", 0),
        )
        .expect("inference-backed help")
    };
    let help = query();
    assert_eq!(help.signatures.len(), 1, "the group of one");
    assert_eq!(help.signatures[0].label, "m(error)");
    assert_eq!(parameter_labels(&help.signatures[0]), ["error"]);
    // The refusal is a per-query read, not a poisoned state: asking again answers
    // the same thing.
    let again = query();
    assert_eq!(
        signature_labels(&again),
        signature_labels(&help),
        "an unspellable argument degrades deterministically"
    );
    assert_eq!(parameter_labels(&again.signatures[0]), ["error"]);
}

/// A zero-parameter nominal candidate beside a one-parameter one — and a
/// zero-parameter **generic** declaration, whose header is the only thing that
/// distinguishes the declaration's own text from the rebuild (a rebuild can
/// only produce `ping()`, never `ping<T>()`).
const ZERO_PARAMETER_PAGE: &str = r#"
class Zero {
  ping(): string;
  ping(a: number): string;
  ping(a?: number): string { return ''; }
}
class ZeroGeneric {
  ping<T>(): T;
  ping<T>(): T { return null as T; }
}
const noArguments = new Zero().ping();
const oneArgument = new Zero().ping(1);
const genericArgument = new ZeroGeneric().ping();
"#;

#[test]
fn a_zero_parameter_candidate_yields_a_deterministic_label() {
    let fixture = fixture_with(ZERO_PARAMETER_PAGE, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    let none = signature_help(
        &snapshot,
        &fixture.page,
        position_after(ZERO_PARAMETER_PAGE, "noArguments = new Zero().ping(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(none.active_signature, Some(0));
    assert_eq!(none.signatures[0].label, "ping()");
    assert_eq!(parameter_labels(&none.signatures[0]), Vec::<String>::new());
    assert_eq!(none.signatures[1].label, "ping(a: number)");
    assert_eq!(parameter_labels(&none.signatures[1]), ["a: number"]);
    let one = signature_help(
        &snapshot,
        &fixture.page,
        position_after(ZERO_PARAMETER_PAGE, "oneArgument = new Zero().ping(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(one.active_signature, Some(1));
    // The implementation's `a?: number` is never a candidate; the bodyless
    // declaration's text is what the group presents.
    assert_eq!(one.signatures[1].label, "ping(a: number)");
    assert_eq!(parameter_labels(&one.signatures[1]), ["a: number"]);
    // A zero-parameter declaration that carries its own type parameters: the
    // declaration text is what answers, and it keeps the `<T>` list the
    // last-resort rebuild could not invent (`ping()`), so this row
    // discriminates the two sources instead of merely pinning determinism.
    let generic = signature_help(
        &snapshot,
        &fixture.page,
        position_after(
            ZERO_PARAMETER_PAGE,
            "genericArgument = new ZeroGeneric().ping(",
            0,
        ),
    )
    .expect("inference-backed help");
    assert_eq!(generic.active_signature, Some(0));
    assert_eq!(
        generic.signatures[0].label, "ping<T>()",
        "the declaration's own text, not the rebuild's `ping()`"
    );
    assert_eq!(
        parameter_labels(&generic.signatures[0]),
        Vec::<String>::new()
    );
}

/// A same-scope `function` group whose only candidate declares **no**
/// parameters: `overload_label` has no first declared span to search for, so the
/// feature's **last-resort** rebuild (`callee(...)` over the instantiated
/// parameter displays) answers. What this test pins is exactly that — a
/// zero-parameter candidate renders deterministically and does not panic — and
/// deliberately nothing more: the rebuild and the declaration text are
/// byte-identical here (`none()`), so the row cannot tell the two sources apart.
/// The "fall back to the parameter types" half of failure path needs
/// a candidate that **has** parameters and still has no recoverable declaration
/// span; that shape is covered by the unbound generic receiver row of
/// `a_directly_referenced_generic_instantiation_substitutes_its_declaration_text`
/// (`m(T)`), and one layer down by the in-module test in
/// `features/signature_help.rs`.
const ZERO_PARAMETER_FUNCTION_PAGE: &str = r#"
function none(): void;
function none(): void {}
const noneCall = none();
"#;

#[test]
fn a_candidate_without_recoverable_declaration_text_is_deterministic() {
    let fixture = fixture_with(ZERO_PARAMETER_FUNCTION_PAGE, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    let help = signature_help(
        &snapshot,
        &fixture.page,
        position_after(ZERO_PARAMETER_FUNCTION_PAGE, "noneCall = none(", 0),
    )
    .expect("inference-backed help");
    assert_eq!(help.signatures.len(), 1);
    // Either the declaration fallback or the last-resort rebuild answers, and
    // both are byte-identical here; the point is that it is deterministic.
    assert_eq!(help.signatures[0].label, "none()");
    assert_eq!(parameter_labels(&help.signatures[0]), Vec::<String>::new());
}

/// A method group whose declarations **repeat a parameter name** (
/// duplicate-name boundary): the declared text is carried per parameter
/// position, so the two `a` entries keep their own annotations instead of one
/// name collapsing the other.
const DUPLICATE_PARAMETER_PAGE: &str = r#"
class Duplicate {
  m(a: number, a: string): string;
  m(a: number, a: boolean): boolean;
  m(a: number, a: string | boolean): string { return ''; }
}
const duplicateText = new Duplicate().m(1, 'x');
"#;

#[test]
fn duplicate_parameter_names_keep_their_own_declared_text() {
    let fixture = fixture_with(DUPLICATE_PARAMETER_PAGE, RECEIVER_DTS);
    let snapshot = fixture.snapshot();
    let help = signature_help(
        &snapshot,
        &fixture.page,
        position_after(
            DUPLICATE_PARAMETER_PAGE,
            "duplicateText = new Duplicate().m(",
            0,
        ),
    )
    .expect("inference-backed help");
    assert_eq!(
        help.signatures.len(),
        2,
        "the implementation is not a candidate"
    );
    assert_eq!(
        help.active_signature,
        Some(0),
        "`m(1, 'x')` picks the string second"
    );
    assert_eq!(help.signatures[0].label, "m(a: number, a: string)");
    assert_eq!(
        parameter_labels(&help.signatures[0]),
        ["a: number", "a: string"],
        "the repeated name does not collapse the two declared texts"
    );
    assert_eq!(help.signatures[1].label, "m(a: number, a: boolean)");
    assert_eq!(
        parameter_labels(&help.signatures[1]),
        ["a: number", "a: boolean"]
    );
}

/// A **defaulted** shape declared three ways — class method, same-scope
/// `function` group, SDK surface — so the contrast test can pin where the
/// nominal and surface paths keep the initializer and the lowered path
/// deliberately hides it.
const DEFAULTED_CONTRAST_PAGE: &str = r#"
class DefaultedBoth {
  opt(a: number = 0): number;
  opt(a: number = 0): number { return a; }
}
function opt(a: number = 0): number;
function opt(a: number = 0): number { return a; }
const fromDefaultedMethod = new DefaultedBoth().opt();
const fromDefaultedFunction = opt();
// One SDK use, so the loading plan publishes the declaration file the ambient
// index reads (see `CONTRAST_PAGE`).
const fromDefaultedSdk = new SdkDefaulted().opt();
"#;

const DEFAULTED_CONTRAST_DTS: &str = r#"
declare class SdkDefaulted {
  opt(a: number = 0): number;
}
"#;

#[test]
fn a_defaulted_shape_keeps_the_initializer_on_the_declared_paths_only() {
    let fixture = fixture_with(DEFAULTED_CONTRAST_PAGE, DEFAULTED_CONTRAST_DTS);
    let snapshot = fixture.snapshot();
    let method = signature_help(
        &snapshot,
        &fixture.page,
        position_after(
            DEFAULTED_CONTRAST_PAGE,
            "fromDefaultedMethod = new DefaultedBoth().opt(",
            0,
        ),
    )
    .expect("inference-backed help");
    let function = signature_help(
        &snapshot,
        &fixture.page,
        position_after(DEFAULTED_CONTRAST_PAGE, "fromDefaultedFunction = opt(", 0),
    )
    .expect("inference-backed help");
    // The headers agree verbatim: both are the declaration's lossless text, so
    // both keep the initializer.
    assert_eq!(method.signatures[0].label, "opt(a: number = 0)");
    assert_eq!(method.signatures[0].label, function.signatures[0].label);
    // The nominal candidate presents the declaration's own parameter text, so
    // it keeps `= 0`; the locked reference rule hides the initializer on the
    // lowered path and renders `name: type` — this divergence is intentional
    // and is the reason the two paths cannot be asserted equal in every shape.
    assert_eq!(
        parameter_labels(&method.signatures[0]),
        ["a: number = 0"],
        "the nominal overload candidate keeps the declaration's parameter text"
    );
    assert_eq!(
        parameter_labels(&function.signatures[0]),
        ["a: number"],
        "the lowered path hides the default initializer (the N6 rule)"
    );
    // The SDK surface is the third representation of the same declaration and
    // keeps the initializer like the nominal candidate does.
    let graph = arkts_lsp::analysis::ModuleGraph::new(&snapshot);
    let main = graph.load(Path::new(PAGE)).expect("the page loads");
    let surface = SdkSurface::new(&snapshot, &graph);
    let sdk = surface
        .member_call_signatures(&main, "SdkDefaulted", "opt")
        .expect("the SDK member resolves");
    assert_eq!(sdk.signatures[0].parameters[0].label, "a: number = 0");
    assert_eq!(
        sdk.signatures[0].parameters[0].label,
        parameter_labels(&method.signatures[0])[0],
        "the surface and nominal parameter labels agree verbatim"
    );
    assert_eq!(
        sdk.signatures[0]
            .label
            .strip_suffix(": number")
            .expect("the surface label carries the declared return type"),
        method.signatures[0].label,
        "the surface header and the nominal header agree"
    );
}

// ------------------------------- the receiver shapes adds
//
//  lowered **project-source** class method / constructor overload
// groups into this shared query, but only for the *local-variable* receiver
// `const c = new C(); c.m(1)`. Four more receiver spellings silently fell
// back to the single-signature path — no error, not even `ambiguous`:
//
// 1. `this.m(1)` — `this` inferred as `unknown` inside a class member body;
// 2. `c?.m(1)` — the optional chain, excluded by the callee shape's
//    `optional: false` arm;
// 3. `c['m'](1)` — an element-access callee, a shape outside `Expr::Member`;
// 4. `import { C } from './lib'` then `new C().m(1)` — the import-boundary
//    branch of the nominal environment, never reached by a same-file fixture.
//    Measured while building the fixture: the *value* receiver
//    (`new Remote().pick(1)`) already resolved before this slice, so that row
//    is a regression pin; the part that needed the change is a `this` receiver
//    in a class whose base is imported, whose group lives entirely in the
//    other file.
//
// Each one now reaches the **same** `Context::callee_overload_group` decision
// and the **same** [`rank_shapes`] ordering as `c.m(1)` and as the SDK
// surface; the tests below pin that agreement rather than a second answer.

/// The class every shape below calls through. `pick` is the group
/// already selected for a local-variable receiver, so the `this` rows are a
/// comparison against a known-good answer and not a fresh expectation.
const SHAPES_PAGE: &str = r#"
import { Remote, RemoteAmb } from './lib';

class Shapes {
  pick(value: number): string;
  pick(value: string): number;
  pick(value: number | string): string { return ''; }
  // `this` in the declaring class's own body.
  viaThis() { return this.pick(1); }
}

class SubShapes extends Shapes {
  // `this` in a subclass: the group is inherited from the base.
  viaBase() { return this.pick('x'); }
}

// A `this` receiver whose whole group lives in **another file**: `Bridge`
// declares no `pick` of its own, so the group `this.pick` names is read from
// the imported base through the import boundary.
class Bridge extends Remote {
  bridgeThis() { return this.pick(2); }
}

class Ambiguous {
  amb(a: number | string): string;
  amb(a: number | boolean): boolean;
  amb(a: number | string | boolean): string { return ''; }
  viaThis() { return this.amb(1); }
}

// A parameter type the model cannot resolve: the relation is undecidable, so
// selection refuses the group instead of accepting or rejecting a candidate.
class Fuzzy {
  fuzzy(a: MissingType): string;
  fuzzy(a: string): string;
  fuzzy(a: MissingType): string { return ''; }
  viaThis() { return this.fuzzy(1); }
}

function shapes(): void {
  const c = new Shapes();
  c.pick(1);
  c.pick('x');
  const subShapes = new SubShapes();
  subShapes.pick('x');
  c?.pick(1);
  c?.pick('x');
  c['pick'](1);
  c['pick']('x');
  // The optional chain's short-circuit case: a receiver that may be absent is
  // not a named reference, so no group is formed at all.
  const maybe: Shapes | undefined = new Shapes();
  maybe?.pick(1);
  // A computed index names no member the declaration could be asked about.
  const key = 'pick';
  c[key](1);
  const a = new Ambiguous();
  a.amb(1);
  a?.amb(1);
  a['amb'](1);
}

/// Every failure mode, in one def, in the order the ledger records them: the
/// three ambiguous receivers, then a group that exhausts the budget, then a
/// well-formed call that must still resolve afterwards.
function shapesFail(): void {
  const a = new Ambiguous();
  a.amb(1);
  a?.amb(1);
  a['amb'](1);
  const f = new Fuzzy();
  f.fuzzy(1);
  f?.fuzzy(1);
  f['fuzzy'](1);
  const m = new Many();
  m.many(1);
  const c = new Shapes();
  c.pick(1);
}

const remoteNumber = new Remote().pick(1);
const remoteText = new Remote().pick('x');
const remoteRefused = new RemoteAmb().amb(1);
"#;

/// The imported module the page's cross-file receiver calls name. The shapes
/// mirror [`SHAPES_PAGE`]'s own groups declaration for declaration, so the two
/// files can be compared like the project/SDK pair already is.
const SHAPES_MODULE: &str = r#"
export class Remote {
  pick(value: number): string;
  pick(value: string): number;
  pick(value: number | string): string { return ''; }
}
export class RemoteAmb {
  amb(a: number | string): string;
  amb(a: number | boolean): boolean;
  amb(a: number | string | boolean): string { return ''; }
}
"#;

/// The shapes page plus a class whose overload group exceeds the shared
/// per-request candidate budget, appended exactly as [`receiver_page`] does so
/// the budget row has the same shape in both fixtures.
fn shapes_page() -> String {
    let mut source = String::from(SHAPES_PAGE);
    source.push_str("class Many {\n");
    for _ in 0..(OverloadBudget::DEFAULT + 8) {
        source.push_str("  many(a: number): number;\n");
    }
    source.push_str("  many(a: number): number { return a; }\n");
    source.push_str("  viaThis() { return this.many(1); }\n");
    source.push_str("}\n");
    source
}

/// The nested-`this` fixture: one class whose `pick` group
/// is reached from a member body three ways — the body's own `this`, an arrow
/// function's captured `this`, and a nested `function` expression's own dynamic
/// `this` — plus the local-variable receiver the first two are read against.
///
/// `viaBoth` writes all three **inside one member body, in that order**, so a
/// restore that failed to put the class `this` back would show up as the later
/// two calls losing their group. It is the scoping half that a def-per-spelling
/// fixture could not prove.
///
/// Every call site spells a **distinct** argument, because the queries below
/// locate a call by the first occurrence of its text: reusing one argument in
/// two places would silently point two assertions at the same call.
fn nested_this_page() -> String {
    let mut source = String::from(SHAPES_PAGE);
    source.push_str("class Nested {\n");
    source.push_str("  pick(value: number): string;\n");
    source.push_str("  pick(value: string): number;\n");
    source.push_str("  pick(value: number | string): string { return ''; }\n");
    source.push_str("  viaThis() { return this.pick(1); }\n");
    source.push_str("  viaArrow() { const inner = () => this.pick(2); return inner(); }\n");
    // One body walk: the nested `function` is inferred, then the arrow, then
    // the body's own `this` — the last two must both still name the group.
    source.push_str("  viaBoth() {\n");
    source.push_str("    function inner() { return this.pick(4); }\n");
    source.push_str("    const arrow = () => this.pick(5);\n");
    source.push_str("    arrow();\n");
    source.push_str("    inner();\n");
    source.push_str("    return this.pick(6);\n");
    source.push_str("  }\n");
    source.push_str("}\n");
    source.push_str("function nestedLocal(): void {\n");
    source.push_str("  const n = new Nested();\n");
    source.push_str("  n.pick(2);\n");
    source.push_str("  n.pick(6);\n");
    source.push_str("}\n");
    source
}

/// The receiver-shape fixture: the page, its imported module, and no SDK
/// declarations (the receiver groups under test are the project's own).
fn shapes_fixture(page: &str) -> Fixture {
    fixture_importing(page, SHAPES_MODULE)
}

/// The whole shared-query answer of a receiver call: its selected return type,
/// the selected candidate, the fail-closed outcome, and the candidate count.
type Answer = (String, Option<usize>, &'static str, usize);

/// The receiver group at `needle`, or `None` when the callee named no group
/// at all (the historical fallback path, which must stay reachable for a
/// receiver this stage cannot model).
fn receiver_answer(fixture: &Fixture, page: &str, needle: &str) -> Option<Answer> {
    let at = receiver_type(fixture, page, needle);
    at.overloads.map(|overloads| {
        (
            at.display,
            overloads.selected,
            overloads.outcome,
            overloads.signatures.len(),
        )
    })
}

/// The receiver group at `needle`, which the caller has already established
/// exists.
fn answer(fixture: &Fixture, page: &str, needle: &str) -> Answer {
    receiver_answer(fixture, page, needle).unwrap_or_else(|| panic!("{needle}: an overload group"))
}

#[test]
fn a_this_receiver_and_a_local_receiver_are_selected_by_the_same_rule() {
    let page = shapes_page();
    let fixture = shapes_fixture(&page);
    // (argument, expected return type, expected candidate) — one row per call
    // the fixture writes twice: once through `this` inside a class member
    // body, once through a local-variable receiver.
    let table = [("1", "string", 0usize), ("'x'", "number", 1)];
    for (argument, display, selected) in table {
        let via_this = answer(&fixture, &page, &format!("this.pick({argument})"));
        let via_local = answer(&fixture, &page, &format!("c.pick({argument})"));
        assert_eq!(
            via_this, via_local,
            "argument {argument}: one rule, two receivers — a `this` receiver \
             and a local-variable receiver must not be told apart"
        );
        assert_eq!(
            via_this,
            (display.to_string(), Some(selected), "selected", 2),
            "argument {argument}"
        );
    }
    // The `this.pick('x')` row is the one inside a **subclass**, where the
    // group is inherited: `this` is `SubShapes` and the group is `Shapes`'s.
    // `subShapes.pick('x')` is the same group reached through a local receiver,
    // so the two must agree for inheritance as well as for ownership.
    assert_eq!(
        answer(&fixture, &page, "this.pick('x')"),
        answer(&fixture, &page, "subShapes.pick('x')"),
        "an inherited group selects the same candidate through either receiver"
    );
}

/// A nested `function` expression declares its **own** dynamic `this`, so the
/// class `this` must not survive into its body.
///
/// This is the counterpart of
/// [`a_this_receiver_and_a_local_receiver_are_selected_by_the_same_rule`]: that
/// test proves a member body's `this` is the class, and this one proves the
/// claim stops at the nested `function` boundary instead of applying at every
/// depth of the member body. An arrow function is the control — it *captures*
/// the enclosing `this`, so it must keep selecting through the very same group.
///
/// The nested call must name **no** group (`None`), not merely fail to select:
/// a dynamic receiver is undecidable, and the only correct answer is the
/// historical single-signature fallback, never a candidate chosen by proving
/// `this` to be the enclosing class.
#[test]
fn a_nested_function_shadows_the_class_this_while_an_arrow_captures_it() {
    let page = nested_this_page();
    let fixture = shapes_fixture(&page);

    // The baseline: the member body's own `this` is the class.
    let baseline = answer(&fixture, &page, "this.pick(1)");
    assert_eq!(
        baseline,
        ("string".to_string(), Some(0), "selected", 2),
        "the member body's own `this` still names the class group"
    );

    // The arrow captures the class `this`, so it answers exactly like a local
    // receiver for the same argument — one rule, one group, one selection.
    assert_eq!(
        answer(&fixture, &page, "this.pick(2)"),
        answer(&fixture, &page, "n.pick(2)"),
        "an arrow captures the enclosing class `this`, so the group is the \
         same one a local receiver names"
    );
    assert_eq!(
        answer(&fixture, &page, "this.pick(2)"),
        baseline,
        "the arrow's `this` is the same class `this` the body itself has"
    );

    // The scoping half, all three inside **one** member body (`viaBoth`), in
    // source order: the nested `function` names no group, and the arrow and
    // the body's own `this` that follow it both still do. A restore that failed
    // to put the class `this` back after the nested body would answer `None`
    // for the latter two and fail here.
    assert_eq!(
        receiver_answer(&fixture, &page, "this.pick(4)"),
        None,
        "a nested `function`'s own dynamic `this` names no overload group — \
         the enclosing class must not be proven into it"
    );
    // The receiver is still typed (as `unknown`), so the fallback path answers
    // rather than the query silently vanishing on the page.
    assert_eq!(
        receiver_type(&fixture, &page, "this.pick(4)").display,
        "unknown",
        "the shadowed receiver is undecidable and stays unknown"
    );
    assert_eq!(
        answer(&fixture, &page, "this.pick(5)"),
        baseline,
        "the arrow after the shadowed body still captures the class `this`"
    );
    assert_eq!(
        answer(&fixture, &page, "this.pick(6)"),
        baseline,
        "the body's own `this` after the shadowed body is unaffected"
    );
    // And a local receiver elsewhere on the page is untouched.
    assert_eq!(
        receiver_ledger(&fixture, "nestedLocal").selected,
        2,
        "both local receivers still resolve alongside the shadowed bodies"
    );
}

#[test]
fn a_optional_chain_receiver_forms_the_same_group_as_a_plain_member_read() {
    let page = shapes_page();
    let fixture = shapes_fixture(&page);
    let table = [
        ("c?.pick(1)", "string", 0usize),
        ("c?.pick('x')", "number", 1),
    ];
    for (needle, display, selected) in table {
        let chained = answer(&fixture, &page, needle);
        let plain = answer(&fixture, &page, &needle.replace("?.", "."));
        assert_eq!(
            chained, plain,
            "{needle}: `?.` is the same member read behind a short-circuit, \
             and answers like one"
        );
        assert_eq!(
            chained,
            (display.to_string(), Some(selected), "selected", 2),
            "{needle}"
        );
    }
    // **Boundary** — the short-circuit case itself. A receiver the chain may
    // find absent is not a named reference, so no group is formed and the call
    // keeps its recovery `unknown` instead of picking a candidate from a
    // receiver that may not be there. This is the fail-closed answer, and it
    // is the *only* difference the chain makes.
    let at = receiver_type(&fixture, &page, "maybe?.pick(1)");
    assert_eq!(at.display, "unknown", "no candidate is invented");
    assert!(
        at.overloads.is_none(),
        "a possibly-absent receiver names no group at all"
    );
}

#[test]
fn an_element_access_receiver_forms_the_same_group_as_a_plain_member_read() {
    let page = shapes_page();
    let fixture = shapes_fixture(&page);
    let table = [
        ("c['pick'](1)", "string", 0usize),
        ("c['pick']('x')", "number", 1),
    ];
    for (needle, display, selected) in table {
        let element = answer(&fixture, &page, needle);
        let plain = answer(&fixture, &page, &needle.replace("['pick']", ".pick"));
        assert_eq!(
            element, plain,
            "{needle}: a spelled-out element access is the same member read"
        );
        assert_eq!(
            element,
            (display.to_string(), Some(selected), "selected", 2),
            "{needle}"
        );
    }
    // **Contrast** — a computed index names no member the declaration could be
    // read through, so it keeps the historical no-group answer.
    let at = receiver_type(&fixture, &page, "c[key](1)");
    assert_eq!(at.display, "unknown");
    assert!(
        at.overloads.is_none(),
        "a computed index is not a member name this stage can ask about"
    );
}

#[test]
fn a_cross_file_imported_receiver_resolves_through_the_import_boundary() {
    let page = shapes_page();
    let fixture = shapes_fixture(&page);
    let table = [
        ("remoteNumber = new Remote().pick(1)", "string", 0usize),
        ("remoteText = new Remote().pick('x')", "number", 1),
    ];
    // These two rows are a **regression pin**, not new behaviour: the value
    // half of the nominal environment already resolved an import binding
    // (`SdkSurface::resolve_group_in`), so `new Remote().pick(1)` formed a
    // group before this slice. They are kept because 's fixtures never
    // reached that branch, and an unpinned import boundary is exactly how it
    // rots. The `this` row above is the new part: a receiver inside a class
    // member body, whose group is inherited from the other file.
    for (call, display, selected) in table {
        assert_eq!(
            answer(&fixture, &page, call),
            (display.to_string(), Some(selected), "selected", 2),
            "{call}: an imported class selects through the same shared rule"
        );
    }
    // The imported class's own method through `this` in a subclass declared in
    // this file: the group is not declared here at all, so it can only be read
    // by resolving `Remote` through `Bridge`'s heritage clause and the import
    // binding — both halves of the import boundary.
    assert_eq!(
        answer(&fixture, &page, "this.pick(2)"),
        ("string".to_string(), Some(0), "selected", 2),
        "a `this` receiver whose group is inherited from an imported base"
    );
    // The imported group's candidate shapes are the **declared** ones, so the
    // one shared ordering reads both the imported and the same-file
    // declaration the same way.
    let imported = receiver_shapes(&receiver_type(
        &fixture,
        &page,
        "remoteNumber = new Remote().pick(1)",
    ));
    let own = receiver_shapes(&receiver_type(&fixture, &page, "c.pick(1)"));
    assert_eq!(
        imported, own,
        "the imported declaration exposes the same candidate shapes"
    );
    // The shape ordering cannot separate this group on its own — both
    // candidates take exactly one required parameter, so every argument count
    // ties — which is why the concrete selections above are the assertion that
    // matters, and they are the same rule the same-file group runs.
}

#[test]
fn every_receiver_shape_fails_closed_and_stays_observable() {
    let page = shapes_page();
    let fixture = shapes_fixture(&page);
    // Each row is one spelling of the *same* ambiguous group: a plain member
    // read (the shape delivered) and the three adds. All four
    // must refuse identically, and stay observable in the ledger.
    let table = [
        ("this.amb(1)", "a `this` receiver"),
        ("a.amb(1)", "a local-variable receiver"),
        ("a?.amb(1)", "an optional-chain receiver"),
        ("a['amb'](1)", "an element-access receiver"),
        (
            "remoteRefused = new RemoteAmb().amb(1)",
            "a cross-file receiver",
        ),
    ];
    for (needle, shape) in table {
        assert_eq!(
            answer(&fixture, &page, needle),
            ("unknown".to_string(), None, "ambiguous", 2),
            "{shape} ({needle}): a tie is a refusal, never a declaration-order \
             pick, and both candidates stay observable"
        );
    }
    // The same three spellings on a group whose parameter relation is
    // undecidable: a candidate the model can neither accept nor reject is
    // reported as an unsupported shape, never as a match.
    for needle in ["f.fuzzy(1)", "f?.fuzzy(1)", "f['fuzzy'](1)"] {
        assert_eq!(
            answer(&fixture, &page, needle),
            ("unknown".to_string(), None, "unsupported-shape", 2),
            "{needle}: an undecidable relation is refused, not guessed"
        );
    }
    // The budget refusal is the same fail-closed contract on a `this` receiver:
    // the group is real, the request is not.
    assert_eq!(
        answer(&fixture, &page, "this.many(1)"),
        (
            "unknown".to_string(),
            None,
            "budget-exhausted",
            OverloadBudget::DEFAULT + 8
        ),
        "a `this` receiver over budget abandons the request"
    );
}

#[test]
fn the_receiver_shape_ledger_records_every_refusal_and_resolution() {
    let page = shapes_page();
    let fixture = shapes_fixture(&page);
    let ledger = receiver_ledger(&fixture, "shapesFail");
    assert_eq!(
        ledger.selected, 1,
        "only the well-formed local-variable receiver resolves"
    );
    let reasons: Vec<(&str, usize)> = ledger
        .degraded
        .iter()
        .map(|entry| (entry.reason, entry.count))
        .collect();
    assert_eq!(
        reasons,
        vec![
            ("ambiguous", 3),
            ("unsupported-shape", 3),
            ("budget-exhausted", 1)
        ],
        "reasons are first-seen and counted"
    );
}

/// The **cleanup** path of this slice: a request the budget abandons must
/// leave nothing behind for the calls that follow it.
///
/// The three new receiver shapes all re-enter the same group query as the
/// local-variable receiver, and each of the four calls in `shapesFail` spends
/// the same per-request budget. Were the budget sticky or shared, the well-formed
/// `c.pick(1)` that runs *after* the abandonment would answer
/// `budget-exhausted`/`unknown`; were a give-up cached against anything coarser
/// than one call site, it would answer `None`. The ledger holds the give-up and
/// the resolution side by side inside **one def**, which is where a shared
/// budget or a sticky memo surfaces first.
#[test]
fn an_abandoned_receiver_shape_request_leaves_no_poisoned_state() {
    let page = shapes_page();
    let fixture = shapes_fixture(&page);
    // The give-up itself.
    assert_eq!(
        answer(&fixture, &page, "this.many(1)").2,
        "budget-exhausted",
        "the request ended here"
    );
    // A well-formed group after it, in the same def and the same body walk.
    assert_eq!(
        answer(&fixture, &page, "c.pick(1)"),
        ("string".to_string(), Some(0), "selected", 2),
        "the call after the abandoned request still resolves"
    );
    let ledger = receiver_ledger(&fixture, "shapesFail");
    assert_eq!(ledger.selected, 1, "and the ledger counts it");
    assert_eq!(
        ledger
            .degraded
            .iter()
            .map(|entry| (entry.reason, entry.count))
            .collect::<Vec<_>>(),
        vec![
            ("ambiguous", 3),
            ("unsupported-shape", 3),
            ("budget-exhausted", 1)
        ],
        "the abandoned request is recorded, and nothing else is"
    );
    // And a member body reached through a `this` receiver is a def of its own,
    // so an abandoned request in one def cannot answer another def's call.
    assert_eq!(
        answer(&fixture, &page, "this.pick(1)"),
        ("string".to_string(), Some(0), "selected", 2),
        "the class member body is unaffected"
    );
}

// ------------------------------- receiver group of one

/// The receiver shape closes: a member with exactly **one**
/// bodyless overload declaration and an implementation whose shape differs.
///
/// Before the fix, `nominal_member_overloads` rerouted a call only when
/// `member.overloads.len() > 1`. With one bodyless declaration the member's
/// `ty` is already the `Intersection` of the declaration and the differing
/// implementation, which is neither `Function` nor `Unknown`, so the historical
/// single-signature path answered `error` where the same-named `function` group
/// and the SDK surface answered the declaration's return type.
///
/// Every class below is one boundary variation of that shape: the differing
/// implementation omits its return annotation (`OnlyOne`), and the sole
/// declaration is optional (`OptionalOne`), defaulted (`DefaultOne`), rest
/// (`RestOne`) or generic (`GenericOne`). `UnsureOne` carries an undecidable
/// parameter type and `ImplOnly`/`ImplOnlyCtor` have **no** bodyless
/// declaration, so they must keep the historical path. `SdkOnlyOne` is the SDK
/// surface's declaration of the same shape, `fnOne` the same-named function
/// group.
const GROUP_OF_ONE_PAGE: &str = r#"
class OnlyOne {
  m(a: number): number;
  m(a: number) { return a; }
}
const oneNumber = new OnlyOne().m(1);
const oneText = new OnlyOne().m('x');

class OptionalOne {
  opt(a: number, b?: string): string;
  opt(a: number, b?: string) { return ''; }
}
const optMissing = new OptionalOne().opt(1);
const optGiven = new OptionalOne().opt(1, 'x');

class DefaultOne {
  dflt(a: number = 0): number;
  dflt(a: number = 0) { return a; }
}
const defaulted = new DefaultOne().dflt();
const defaultedExplicit = new DefaultOne().dflt(2);

class RestOne {
  rst(a: number, ...xs: string[]): number;
  rst(a: number, ...xs: string[]) { return a; }
}
const rested = new RestOne().rst(1, 'a', 'b');

class GenericOne {
  gen<T>(x: T): T;
  gen<T>(x: T) { return x; }
}
const generic = new GenericOne().gen(1);

class UnsureOne {
  fuzzy(a: MissingType): string;
  fuzzy(a: MissingType) { return ''; }
}

class ImplOnly {
  m(a: number): number { return a; }
}
const plain = new ImplOnly().m(1);

class SingleCtor {
  constructor(value: number);
  constructor(value: number | string) {}
}
const madeOne = new SingleCtor(1);

class ImplOnlyCtor {
  constructor(value: number) {}
}
const madePlain = new ImplOnlyCtor(1);

function fnOne(a: number): number;
function fnOne(a: number) { return a; }
const fromFunction = fnOne(1);

const sdkNumber = new SdkOnlyOne().m(1);

function groupOfOneFail(): void {
  new OnlyOne().m(true);
  new UnsureOne().fuzzy(1);
  new OnlyOne().m(2);
}
"#;

/// The SDK surface's declaration of the same single-signature shape: a
/// `declare class` member has one signature and no implementation, so the
/// surface resolved it through the historical `Function` callee before the
/// fix while the project-source member answered `error`.
const GROUP_OF_ONE_DTS: &str = r#"
declare class SdkOnlyOne {
  m(a: number): number;
}
"#;

/// The group-of-one page plus the budget row: a single rest candidate called
/// with 32 arguments spends the whole per-request budget (one candidate plus
/// 32 relations), so `budget-exhausted` is observable on a **one-candidate**
/// group too, not only on a large group.
fn group_of_one_page() -> String {
    let mut source = String::from(GROUP_OF_ONE_PAGE);
    source.push_str("class BudgetOne {\n");
    source.push_str("  cap(...xs: number[]): number;\n");
    source.push_str("  cap(...xs: number[]) { return xs.length; }\n");
    source.push_str("}\n");
    source.push_str("function groupOfOneBudget(): void {\n");
    source.push_str("  new BudgetOne().cap(");
    for index in 0..32 {
        if index > 0 {
            source.push_str(", ");
        }
        source.push_str(&index.to_string());
    }
    source.push_str(");\n");
    source.push_str("}\n");
    source
}

/// The unique best of every group of one, across the declaration boundaries.
#[test]
fn a_receiver_group_of_one_selects_its_only_candidate() {
    let page = group_of_one_page();
    let fixture = fixture_with(&page, GROUP_OF_ONE_DTS);
    // (call, expected return type) — the sole bodyless declaration's return
    // type in every row, and always candidate 0 of exactly one candidate.
    let table = [
        ("oneNumber = new OnlyOne().m(1)", "number"),
        ("optMissing = new OptionalOne().opt(1)", "string"),
        ("optGiven = new OptionalOne().opt(1, 'x')", "string"),
        ("defaulted = new DefaultOne().dflt()", "number"),
        ("defaultedExplicit = new DefaultOne().dflt(2)", "number"),
        ("rested = new RestOne().rst(1, 'a', 'b')", "number"),
        ("generic = new GenericOne().gen(1)", "1"),
    ];
    for (call, expected) in table {
        let (display, chosen, outcome, candidates) = receiver_selection(&fixture, &page, call);
        assert_eq!(display, expected, "{call}: the declaration's return type");
        assert_eq!(chosen, Some(0), "{call}: the only candidate is selected");
        assert_eq!(
            outcome, "selected",
            "{call}: a group of one has a unique best"
        );
        assert_eq!(
            candidates, 1,
            "{call}: the differing implementation is not a candidate"
        );
    }
}

/// The consistency criterion: the project-source group of one resolves like the
/// same-named `function` group and like the SDK surface's one-signature
/// declaration, instead of the `error` the historical receiver path answered.
///
/// Each side is pinned to its concrete answer *before* the comparison, so the
/// test cannot pass with all three sides broken the same way.
#[test]
fn a_receiver_group_of_one_agrees_with_a_function_group_and_the_sdk_surface() {
    let page = group_of_one_page();
    let fixture = fixture_with(&page, GROUP_OF_ONE_DTS);
    let project = receiver_type(&fixture, &page, "oneNumber = new OnlyOne().m(1)");
    let function = receiver_type(&fixture, &page, "fromFunction = fnOne(1)");
    let sdk = receiver_type(&fixture, &page, "sdkNumber = new SdkOnlyOne().m(1)");
    for (label, at) in [
        ("the project-source receiver", &project),
        ("the same-named function group", &function),
        ("the SDK surface member", &sdk),
    ] {
        assert_eq!(at.display, "number", "{label}: the declared return type");
        assert!(!at.is_recovery, "{label}: not a recovery sentinel");
        let group = at
            .overloads
            .as_ref()
            .unwrap_or_else(|| panic!("{label}: a one-candidate group, presented like any group"));
        assert_eq!(group.selected, Some(0), "{label}: the only candidate");
        assert_eq!(group.outcome, "selected", "{label}: a unique best");
        assert_eq!(
            group.signatures.len(),
            1,
            "{label}: the implementation is not a candidate"
        );
    }
    assert_eq!(project.display, function.display);
    assert_eq!(project.display, sdk.display);
    assert_eq!(
        project.overloads.as_ref().map(|group| group.outcome),
        sdk.overloads.as_ref().map(|group| group.outcome),
        "one rule: the project member and the SDK declaration agree"
    );
}

/// The regression criterion: a member with **only** an implementation has no
/// bodyless declaration, so `overloads` is empty and the call keeps the
/// historical single-signature path — no group, no selection, no ledger entry.
#[test]
fn an_implementation_only_member_keeps_the_historical_path() {
    let page = group_of_one_page();
    let fixture = fixture_with(&page, GROUP_OF_ONE_DTS);
    let plain = receiver_type(&fixture, &page, "plain = new ImplOnly().m(1)");
    assert_eq!(plain.display, "number", "the implementation's return type");
    assert!(!plain.is_recovery, "the historical path still resolves");
    assert!(
        plain.overloads.is_none(),
        "an implementation is not a bodyless declaration, so no group exists"
    );
    // The constructor half is symmetric: an implementation-only constructor is
    // not a group either.
    let made = receiver_type(&fixture, &page, "madePlain = new ImplOnlyCtor(1)");
    assert!(
        made.overloads.is_none(),
        "an implementation-only constructor is not a group"
    );
    // The def that owns the plain member records neither a selection nor a
    // refusal: the historical path is not counted as overload work.
    let ledger = receiver_ledger(&fixture, "plain");
    assert_eq!(ledger.selected, 0, "no group was ever selected");
    assert!(
        ledger.degraded.is_empty(),
        "and nothing was refused: {:?}",
        ledger.degraded
    );
}

/// A one-candidate constructor group is routed through the same selection: the
/// class type is unchanged (a constructor's identity never changes the instance
/// type), but the selection and its ledger entry are now observable.
#[test]
fn a_constructor_group_of_one_is_selected_and_accounted() {
    let page = group_of_one_page();
    let fixture = fixture_with(&page, GROUP_OF_ONE_DTS);
    let made = receiver_type(&fixture, &page, "madeOne = new SingleCtor(1)");
    assert_eq!(made.display, "SingleCtor", "the instance type is unchanged");
    let group = made
        .overloads
        .as_ref()
        .expect("the sole bodyless constructor is a group");
    assert_eq!(group.selected, Some(0), "the only constructor candidate");
    assert_eq!(group.outcome, "selected");
    assert_eq!(
        group.signatures.len(),
        1,
        "the implementation constructor is not a candidate"
    );
    let ledger = receiver_ledger(&fixture, "madeOne");
    assert_eq!(
        ledger.selected, 1,
        "the one-candidate constructor group is counted like any group"
    );
}

/// Fail-closed stays observable on a one-candidate group. `ambiguous` and the
/// empty-group `unknown` are structurally impossible for a group of one (a tie
/// needs two viable candidates and the group is non-empty by construction), but
/// `no-match`, `unsupported-shape` and `budget-exhausted` are reachable and are
/// recorded in the same ledger the multi-candidate tests pin.
#[test]
fn a_failing_group_of_one_stays_fail_closed_and_observable() {
    let page = group_of_one_page();
    let fixture = fixture_with(&page, GROUP_OF_ONE_DTS);
    // The sole candidate refuses the argument type: a refusal over one
    // candidate, answered `unknown` and never the implementation's `number`.
    for (call, reason) in [
        ("new OnlyOne().m(true)", "no-match"),
        ("new UnsureOne().fuzzy(1)", "unsupported-shape"),
    ] {
        let at = receiver_type(&fixture, &page, call);
        assert_eq!(at.display, "unknown", "{call}: fail closed");
        assert!(at.is_recovery, "{call}: a recovery sentinel");
        let group = at
            .overloads
            .as_ref()
            .unwrap_or_else(|| panic!("{call}: the group is still presented"));
        assert_eq!(group.selected, None, "{call}: nothing was chosen");
        assert_eq!(group.outcome, reason, "{call}: the refusal reason");
        assert_eq!(
            group.signatures.len(),
            1,
            "{call}: the refusal is over the one candidate"
        );
    }
    // The budget is spent by one candidate plus its 32 argument relations, so
    // an oversized call to a one-candidate rest group is abandoned whole.
    let capped = receiver_type(&fixture, &page, ", 31)");
    assert_eq!(capped.display, "unknown", "the abandoned request");
    let group = capped
        .overloads
        .as_ref()
        .expect("the group is still presented");
    assert_eq!(group.selected, None);
    assert_eq!(group.outcome, "budget-exhausted");
    assert_eq!(group.signatures.len(), 1, "a one-candidate group");
    // The ledger holds both refusals inside one def, first-seen order, and the
    // resolved call that follows counts as selected.
    let recorded = receiver_ledger(&fixture, "groupOfOneFail");
    assert_eq!(recorded.selected, 1, "the well-formed call still resolves");
    assert_eq!(
        recorded
            .degraded
            .iter()
            .map(|entry| (entry.reason, entry.count))
            .collect::<Vec<_>>(),
        vec![("no-match", 1), ("unsupported-shape", 1)],
        "each one-candidate refusal is recorded once, in first-seen order"
    );
    let budgeted = receiver_ledger(&fixture, "groupOfOneBudget");
    assert_eq!(budgeted.selected, 0);
    assert_eq!(
        budgeted
            .degraded
            .iter()
            .map(|entry| (entry.reason, entry.count))
            .collect::<Vec<_>>(),
        vec![("budget-exhausted", 1)],
        "the one-candidate budget give-up is recorded"
    );
}

// ----------------------------------------- nominal generic constraints

/// A constrained generic method and a same-shape constrained generic function
/// must bind type parameters by the same rule and give identical candidate
/// selection results.
const CONSTRAINT_CONTRAST: &str = concat!(
    "class C {\n",
    "  m<T extends string>(x: T): number;\n",
    "  m<T extends number>(x: T): string;\n",
    "  m(x: any) { return x; }\n",
    "}\n",
    "function f<T extends string>(x: T): number;\n",
    "function f<T extends number>(x: T): string;\n",
    "function f(x: any) { return x; }\n",
    "const c = new C();\n",
    "const methodString = c.m('hello');\n",
    "const methodNumber = c.m(42);\n",
    "const funcString = f('hello');\n",
    "const funcNumber = f(42);\n",
);

#[test]
fn constrained_generic_method_and_function_select_identically() {
    let fixture = fixture_with(CONSTRAINT_CONTRAST, "");
    let page = CONSTRAINT_CONTRAST;
    // When the argument satisfies the `extends string` constraint, both method
    // and function select the first overload (returns `number`).
    let method_string = receiver_type(&fixture, page, "c.m('hello')");
    let func_string = receiver_type(&fixture, page, "f('hello')");
    assert_eq!(
        method_string.display, func_string.display,
        "method and function must agree on the string-constrained selection"
    );
    assert_eq!(
        method_string.display, "number",
        "string argument selects the string-constrained overload"
    );

    // When the argument satisfies the `extends number` constraint, both select
    // the second overload (returns `string`).
    let method_number = receiver_type(&fixture, page, "c.m(42)");
    let func_number = receiver_type(&fixture, page, "f(42)");
    assert_eq!(
        method_number.display, func_number.display,
        "method and function must agree on the number-constrained selection"
    );
    assert_eq!(
        method_number.display, "string",
        "number argument selects the number-constrained overload"
    );
}

/// Arguments whose types stay **nominal references** — an `Array<number>` read
/// off a `.d.ts` member, never the `T[]` array shape a page annotation
/// normalizes to (that bridging is assignability's own open question, not this
/// issue's). A member read is the shape the SDK publishes and the only shape
/// the shared selection can argue about positionally: `Array<number>` violates
/// `T extends Array<string>` and satisfies `T extends Array<number>`, while an
/// array-shaped argument relates `Unknown` against either. Every nested
/// constraint call below passes one of these as its argument.
const NESTED_ARGUMENTS_DTS: &str = concat!(
    "declare class Data {\n",
    "  static nums: Array<number>;\n",
    "  static strs: Array<string>;\n",
    "  static ps: Promise<string>;\n",
    "  static pn: Promise<number>;\n",
    "  static mn: Map<string, number>;\n",
    "  static ms: Map<string, string>;\n",
    "}\n",
);

/// A page class method and a same-shape module function, each overload pair
/// distinguished by a nested generic constraint. The token truncation the fix
/// removed read `T extends Array<number>` as the head name `Array` alone, and
/// stopped a constraint carrying an **inner comma** (`Map<string, number>`) at
/// that comma as `Map<string`. The method group then answered
/// `ambiguous`/`unknown` while the same-shape function — whose constraint the
/// checker lowers from the typed AST, whole — selected. Both rows must decide
/// identically now.
const NESTED_METHOD_FUNCTION_PAGE: &str = concat!(
    "class C {\n",
    "  m<T extends Array<number>>(x: T): number;\n",
    "  m<T extends Array<string>>(x: T): string;\n",
    "  p<T extends Promise<string>>(x: T): number;\n",
    "  p<T extends Promise<number>>(x: T): string;\n",
    "  w<T extends Map<string, number>>(x: T): number;\n",
    "  w<T extends Map<string, string>>(x: T): string;\n",
    "  m(x: any) { return x; }\n",
    "  p(x: any) { return x; }\n",
    "  w(x: any) { return x; }\n",
    "}\n",
    "function f<T extends Array<number>>(x: T): number;\n",
    "function f<T extends Array<string>>(x: T): string;\n",
    "function q<T extends Promise<string>>(x: T): number;\n",
    "function q<T extends Promise<number>>(x: T): string;\n",
    "function h<T extends Map<string, number>>(x: T): number;\n",
    "function h<T extends Map<string, string>>(x: T): string;\n",
    "function f(x: any) { return x; }\n",
    "function q(x: any) { return x; }\n",
    "function h(x: any) { return x; }\n",
    "const c = new C();\n",
    "const methodNums = c.m(Data.nums);\n",
    "const methodStrs = c.m(Data.strs);\n",
    "const funcNums = f(Data.nums);\n",
    "const funcStrs = f(Data.strs);\n",
    "const methodPs = c.p(Data.ps);\n",
    "const methodPn = c.p(Data.pn);\n",
    "const funcPs = q(Data.ps);\n",
    "const funcPn = q(Data.pn);\n",
    "const methodMn = c.w(Data.mn);\n",
    "const methodMs = c.w(Data.ms);\n",
    "const funcMn = h(Data.mn);\n",
    "const funcMs = h(Data.ms);\n",
);

/// The shared query's selection of the group behind `needle`, with its
/// outcome spelled: the nested-constraint tests assert the **selection**, not
/// only the display, so an `ambiguous` fail-closed can never masquerade as a
/// parity pass.
fn nested_selection(fixture: &Fixture, page: &str, needle: &str) -> (String, &'static str) {
    let at = receiver_type(fixture, page, needle);
    (
        at.display.clone(),
        at.overloads.as_ref().expect("a receiver group").outcome,
    )
}

#[test]
fn nested_generic_constraints_select_identically_for_method_and_function() {
    let fixture = fixture_with(NESTED_METHOD_FUNCTION_PAGE, NESTED_ARGUMENTS_DTS);
    let page = NESTED_METHOD_FUNCTION_PAGE;
    // (method call, same-shape function call, expected return type, expected
    // selected candidate) — table-driven over `Array<…>`, `Promise<…>` and
    // the inner-comma `Map<string, number>`.
    let table = [
        ("c.m(Data.nums)", "f(Data.nums)", "number", 0),
        ("c.m(Data.strs)", "f(Data.strs)", "string", 1),
        ("c.p(Data.ps)", "q(Data.ps)", "number", 0),
        ("c.p(Data.pn)", "q(Data.pn)", "string", 1),
        ("c.w(Data.mn)", "h(Data.mn)", "number", 0),
        ("c.w(Data.ms)", "h(Data.ms)", "string", 1),
    ];
    for (method_call, func_call, expected, chosen) in table {
        let method = receiver_type(&fixture, page, method_call);
        let func = receiver_type(&fixture, page, func_call);
        let (method_display, method_outcome) = (method.display.clone(), {
            method.overloads.as_ref().expect("a receiver group").outcome
        });
        assert_eq!(
            (method_display.as_str(), method_outcome),
            (expected, "selected"),
            "{method_call}: the nominal surface must carry the nested constraint whole — its head name alone matches nothing provably"
        );
        assert_eq!(
            method.overloads.as_ref().expect("group").selected,
            Some(chosen),
            "{method_call}: the constrained overload the argument satisfies"
        );
        assert_eq!(
            func.display, expected,
            "{func_call}: the function path reads the constraint from the typed AST"
        );
        assert_eq!(
            method_display, func.display,
            "{method_call} vs {func_call}: one shared rule, two spellings"
        );
    }
}

/// The same nested-constraint shapes published as the **SDK surface**: a
/// bodyless `.d.ts` class method and a `.d.ts` namespace function — the
/// declarations the truncation actually starved. Each call must decide like
/// its same-shape page declaration, which is the issue's acceptance contrast
/// (SDK 对照), read end to end through the shared query.
const SDK_NESTED_DTS: &str = concat!(
    "declare class Data {\n",
    "  static nums: Array<number>;\n",
    "  static strs: Array<string>;\n",
    "  static ps: Promise<string>;\n",
    "  static pn: Promise<number>;\n",
    "}\n",
    "declare class SdkBag {\n",
    "  m<T extends Array<number>>(x: T): number;\n",
    "  m<T extends Array<string>>(x: T): string;\n",
    "}\n",
    "declare namespace SdkSig {\n",
    "  function pick<T extends Promise<string>>(x: T): number;\n",
    "  function pick<T extends Promise<number>>(x: T): string;\n",
    "}\n",
);

const SDK_NESTED_PAGE: &str = concat!(
    "class C {\n",
    "  m<T extends Array<number>>(x: T): number;\n",
    "  m<T extends Array<string>>(x: T): string;\n",
    "  m(x: any) { return x; }\n",
    "}\n",
    "const localNums = new C().m(Data.nums);\n",
    "const localStrs = new C().m(Data.strs);\n",
    "const sdkNums = new SdkBag().m(Data.nums);\n",
    "const sdkStrs = new SdkBag().m(Data.strs);\n",
    "const sdkPs = SdkSig.pick(Data.ps);\n",
    "const sdkPn = SdkSig.pick(Data.pn);\n",
);

#[test]
fn nested_generic_constraints_read_identically_from_the_sdk_surface() {
    let fixture = fixture_with(SDK_NESTED_PAGE, SDK_NESTED_DTS);
    let page = SDK_NESTED_PAGE;
    for (needle, expected) in [
        ("new C().m(Data.nums)", "number"),
        ("new C().m(Data.strs)", "string"),
        ("new SdkBag().m(Data.nums)", "number"),
        ("new SdkBag().m(Data.strs)", "string"),
        ("SdkSig.pick(Data.ps)", "number"),
        ("SdkSig.pick(Data.pn)", "string"),
    ] {
        let (display, outcome) = nested_selection(&fixture, page, needle);
        assert_eq!(
            (display.as_str(), outcome),
            (expected, "selected"),
            "{needle}: the .d.ts surface carries the nested constraint whole"
        );
    }
}

/// **Multi-parameter** constrained generics: a constraint terminated by a
/// top-level comma (`Array<number>,`) and a final parameter whose closing
/// angles fuse into one `>>` token (`Array<string>>(`). One reading pins both
/// edges: each parameter keeps **its own** constraint and a list a closer
/// would have dropped stays whole.
const MULTI_PARAM_PAGE: &str = concat!(
    "class P {\n",
    "  q<T extends Array<number>, U extends Array<string>>(x: T, y: U): number;\n",
    "  q<T extends Array<string>, U extends Array<number>>(x: T, y: U): string;\n",
    "  q(x: any, y: any) { return 0; }\n",
    "}\n",
    "function g<T extends Array<number>, U extends Array<string>>(x: T, y: U): number;\n",
    "function g<T extends Array<string>, U extends Array<number>>(x: T, y: U): string;\n",
    "function g(x: any, y: any) { return 0; }\n",
    "const p = new P();\n",
    "const methodNumber = p.q(Data.nums, Data.strs);\n",
    "const methodString = p.q(Data.strs, Data.nums);\n",
    "const funcNumber = g(Data.nums, Data.strs);\n",
    "const funcString = g(Data.strs, Data.nums);\n",
);

#[test]
fn multiple_constrained_parameters_bind_their_own_nested_constraints() {
    let fixture = fixture_with(MULTI_PARAM_PAGE, NESTED_ARGUMENTS_DTS);
    let page = MULTI_PARAM_PAGE;
    // (call, expected return type, expected selected candidate). The two
    // overloads **swap** the nested constraints, so a mispaired column — the
    // truncation binding `T` to `Array` — selects wrong or refuses everything.
    let table = [
        ("p.q(Data.nums, Data.strs)", "number", 0usize),
        ("p.q(Data.strs, Data.nums)", "string", 1),
        ("g(Data.nums, Data.strs)", "number", 0),
        ("g(Data.strs, Data.nums)", "string", 1),
    ];
    for (call, expected, chosen) in table {
        let at = receiver_type(&fixture, page, call);
        let outcome = at.overloads.as_ref().expect("a receiver group").outcome;
        assert_eq!(
            (at.display.as_str(), outcome),
            (expected, "selected"),
            "{call}: each parameter keeps its own nested constraint"
        );
        assert_eq!(
            at.overloads.as_ref().expect("group").selected,
            Some(chosen),
            "{call}: the uniquely matching candidate"
        );
    }
}

// ------------------------------- renamed imports across the module boundary

/// A second project module holding the class a **renamed** import renames, plus
/// the generic class the unbound-instantiation boundary needs.
const ALIAS_LIB: &str = "/overload/project/entry/src/main/ets/alias_lib.ets";
/// A barrel that re-exports one of [`ALIAS_LIB`]'s classes under a second name,
/// so a page can rename a name that is already an alias.
const ALIAS_BARREL: &str = "/overload/project/entry/src/main/ets/alias_barrel.ets";
/// A module that publishes the class under a **second** name, so a namespace
/// import reaches it as `lib.Shelf`: the exported name is the member's, not the
/// declaration's.
const ALIAS_SHELF: &str = "/overload/project/entry/src/main/ets/alias_shelf.ets";
/// Two modules declaring the **same** class name with different constructors:
/// the axis that tells a name-keyed answer from a declaration-keyed one.
const ALIAS_TWIN_A: &str = "/overload/project/entry/src/main/ets/alias_twin_a.ets";
const ALIAS_TWIN_B: &str = "/overload/project/entry/src/main/ets/alias_twin_b.ets";

const ALIAS_LIBRARY: &str = r#"
export class LibBox {
  constructor(value: number);
  constructor(value: string, tag: string);
  constructor(value: number | string, tag?: string) {}
}
export class LibGeneric<T> {
  constructor(value: T);
  constructor(value: T) {}
}
"#;

const ALIAS_BARREL_TEXT: &str = "export { LibBox as MidBox } from './alias_lib';\n";

/// [`ALIAS_LIB`]'s class forwarded through its own import binding under a second
/// name, the row a namespace import answers for.
const ALIAS_SHELF_TEXT: &str = r#"
import { LibBox } from './alias_lib';
export { LibBox as Shelf };
"#;

/// The page importing the class **as itself**: the reference every renamed page
/// below is measured against.
const ALIAS_DIRECT_PAGE: &str = r#"
import { LibBox } from './alias_lib';
const one = new LibBox(1);
const two = new LibBox('x', 'y');
"#;

/// The same two calls through a renamed import (`import { LibBox as Renamed }`).
/// The page binds **only** the alias: a page that also wrote the declaration's own
/// name would resolve it and hide exactly the defect this axis is about.
const ALIAS_RENAMED_PAGE: &str = r#"
import { LibBox as Renamed } from './alias_lib';
const one = new Renamed(1);
const two = new Renamed('x', 'y');
"#;

/// A fixture with several imported project modules beside the page, so an axis
/// whose point is **which** declaration a name resolves to owns every file it
/// needs (the two same-named classes, the re-export barrel).
fn fixture_with_modules(page_text: &str, modules: &[(&str, &str)]) -> Fixture {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, page_text);
    for (path, text) in modules {
        io.add_file(*path, *text);
    }
    io.add_file(SIG_DTS, SIG_DTS_TEXT)
        .add_file(SDK_PKG, SDK_PKG_TEXT);
    open_fixture(io, page_text)
}

/// One constructor call's answer, read through **both** consumers of the shared
/// query: the query's own group (candidates, selection, outcome, origin, display)
/// and the signature help built from it (labels, `activeSignature`).
///
/// The two are asserted together everywhere below so a test can never pass by
/// pinning one consumer while the other still answers from the surface path.
struct CallAnswer {
    display: String,
    labels: Vec<String>,
    active: Option<u32>,
    candidates: usize,
    selected: Option<usize>,
    outcome: &'static str,
    project: bool,
}

fn call_answer(fixture: &Fixture, page: &str, call: &str, caret: &str) -> CallAnswer {
    let at = receiver_type(fixture, page, call);
    let group = at.overloads.expect("the constructor group");
    let help = signature_help(
        &fixture.snapshot(),
        &fixture.page,
        position_after(page, caret, 0),
    )
    .expect("the constructor group answers through signature help");
    CallAnswer {
        display: at.display,
        labels: signature_labels(&help),
        active: help.active_signature,
        candidates: group.signatures.len(),
        selected: group.selected,
        outcome: group.outcome,
        project: group.origin.is_project(),
    }
}

///  main acceptance axis: a renamed import answers **exactly** like
/// the direct import of the same class — every bodyless constructor, in
/// declaration order, with the same selection and the same `activeSignature`.
///
/// Before the fix the renamed page fell back to the surface path, which is not a
/// "smaller" answer but a **different** one: it presented the implementation
/// signature too (`3` candidates, `activeSignature` the surface's count-based
/// guess) and modelled no group at all. The display is the one fact that differs
/// by design: a reference is spelled the way the querying module writes it (the
/// same rule a written annotation has always followed), so the direct page reads
/// `LibBox` and the renamed page `Renamed` — the two spellings of one class.
#[test]
fn an_aliased_import_answers_exactly_like_the_direct_import() {
    let direct = fixture_with_modules(ALIAS_DIRECT_PAGE, &[(ALIAS_LIB, ALIAS_LIBRARY)]);
    let renamed = fixture_with_modules(ALIAS_RENAMED_PAGE, &[(ALIAS_LIB, ALIAS_LIBRARY)]);
    // (direct call, direct caret, renamed call, renamed caret, the selection)
    let table = [
        (
            "one = new LibBox(1)",
            "new LibBox(",
            "one = new Renamed(1)",
            "new Renamed(",
            0usize,
        ),
        (
            "two = new LibBox('x', 'y')",
            "new LibBox('x', ",
            "two = new Renamed('x', 'y')",
            "new Renamed('x', ",
            1,
        ),
    ];
    for (call, caret, alias_call, alias_caret, selected) in table {
        let from_direct = call_answer(&direct, ALIAS_DIRECT_PAGE, call, caret);
        let from_alias = call_answer(&renamed, ALIAS_RENAMED_PAGE, alias_call, alias_caret);
        let expected = [
            "constructor(value: number)",
            "constructor(value: string, tag: string)",
        ];
        assert_eq!(
            from_direct.labels, expected,
            "{call}: the direct import presents the bodyless candidates"
        );
        assert_eq!(
            from_alias.labels, expected,
            "{alias_call}: the renamed import presents the same candidates — the \
             implementation signature is not one of them"
        );
        assert_eq!(
            from_alias.candidates, 2,
            "{alias_call}: two bodyless candidates, not the implementation's three"
        );
        assert_eq!(
            (from_alias.selected, from_alias.outcome),
            (Some(selected), "selected"),
            "{alias_call}: the query's own selection, with the call's own argument types"
        );
        assert_eq!(
            from_alias.active,
            Some(u32::try_from(selected).expect("a candidate index")),
            "{alias_call}: activeSignature is the query's selection, not the surface's \
             argument-count convention"
        );
        // The two pages are one answer read twice: same candidates, same
        // selection, same presentation.
        assert_eq!(
            (from_alias.candidates, from_alias.selected),
            (from_direct.candidates, from_direct.selected),
            "{alias_call}: the renamed import's group is the direct import's group"
        );
        assert_eq!(
            (from_alias.labels.len(), from_alias.active),
            (from_direct.labels.len(), from_direct.active),
            "{alias_call}: the presentation agrees with the direct import"
        );
        assert_eq!(
            from_direct.project, from_alias.project,
            "{alias_call}: both declarations are the project file's"
        );
        assert!(from_alias.project, "{alias_call}: a project declaration");
        // The display is the page's spelling of the class; see the doc comment.
        assert_eq!(from_direct.display, "LibBox", "{call}: the written name");
        assert_eq!(
            from_alias.display, "Renamed",
            "{alias_call}: the renamed page's own spelling"
        );
    }
}

/// The **multi-level** alias boundary: `LibBox` is re-exported as `MidBox` by a
/// barrel and imported as `FinalBox`. Resolution follows the same export chain
/// the direct import does, so the group is the declaring file's and the reference
/// is spelled by the page that wrote the outermost name.
#[test]
fn a_renamed_import_of_a_reexported_class_answers_from_the_declaring_file() {
    const PAGE: &str = r#"
import { MidBox as FinalBox } from './alias_barrel';
const made = new FinalBox('x', 'y');
"#;
    let fixture = fixture_with_modules(
        PAGE,
        &[
            (ALIAS_LIB, ALIAS_LIBRARY),
            (ALIAS_BARREL, ALIAS_BARREL_TEXT),
        ],
    );
    let answer = call_answer(
        &fixture,
        PAGE,
        "made = new FinalBox('x', 'y')",
        "new FinalBox('x', ",
    );
    assert_eq!(
        answer.labels,
        [
            "constructor(value: number)",
            "constructor(value: string, tag: string)"
        ],
        "the barrel forwards the class, not its signatures: the declaring file's bodyless \
         candidates answer"
    );
    assert_eq!(
        answer.candidates, 2,
        "the implementation is not a candidate"
    );
    assert_eq!((answer.selected, answer.outcome), (Some(1), "selected"));
    assert_eq!(answer.active, Some(1), "activeSignature is the selection");
    assert!(answer.project, "the declaring file is a project file");
    assert_eq!(
        answer.display, "FinalBox",
        "the reference is spelled with the name this page imported"
    );
}

/// The **same-name** boundary: two project files declare a class with one name and
/// the page renames both apart. Each call must answer from its *own* declaration.
///
/// This is the case a second name resolution would get wrong: an answer keyed by
/// the imported-or-declared name (`Twin`) cannot tell the two declarations apart,
/// and would show one class's candidates for the other's call. The shapes are
/// deliberately different (arity `1` versus `2`, and a different declared text),
/// so a crossed answer cannot coincide.
#[test]
fn two_same_named_classes_renamed_apart_keep_their_own_groups() {
    const TWIN_A: &str = r#"
export class Twin {
  constructor(value: number);
  constructor(value: number) {}
}
"#;
    const TWIN_B: &str = r#"
export class Twin {
  constructor(value: string, tag: string);
  constructor(value: string, tag: string) {}
}
"#;
    const PAGE: &str = r#"
import { Twin as One } from './alias_twin_a';
import { Twin as Two } from './alias_twin_b';
const one = new One(1);
const two = new Two('x', 'y');
const refused = new One(1, 2);
"#;
    let fixture = fixture_with_modules(PAGE, &[(ALIAS_TWIN_A, TWIN_A), (ALIAS_TWIN_B, TWIN_B)]);
    let one = call_answer(&fixture, PAGE, "one = new One(1)", "new One(");
    assert_eq!(
        one.labels,
        ["constructor(value: number)"],
        "the first class's own single bodyless candidate"
    );
    assert_eq!((one.candidates, one.selected), (1, Some(0)));
    assert_eq!(one.display, "One");
    let two = call_answer(&fixture, PAGE, "two = new Two('x', 'y')", "new Two('x', ");
    assert_eq!(
        two.labels,
        ["constructor(value: string, tag: string)"],
        "the second class's own candidate, not the first's"
    );
    assert_eq!((two.candidates, two.selected), (1, Some(0)));
    assert_eq!(two.display, "Two");
    // The two answers cannot be one cached group behind two names: a call the
    // first class cannot accept fails closed against its **own** single
    // candidate rather than matching the second class's two-parameter one.
    let refused = receiver_type(&fixture, PAGE, "refused = new One(1, 2)")
        .overloads
        .expect("the first class's group");
    assert_eq!(refused.signatures.len(), 1, "still one candidate");
    assert_eq!(refused.outcome, "no-match", "refused, not borrowed");
    assert_eq!(refused.selected, None);
}

/// The **shadowing** boundary: the page renames the imported class to a name the
/// SDK declares too (`Box` is an ambient class in the fixture surface). The
/// import binding shadows the ambient group, so the answer is the project
/// declaration's — and no SDK candidate leaks into it.
///
/// The shapes differ on purpose: the SDK's `Box` declares two constructors, the
/// project class one, so a leak is a visibly longer candidate list.
#[test]
fn a_renamed_import_shadowing_an_ambient_name_answers_from_the_project_file() {
    const LIB: &str = r#"
export class ProjectBox {
  constructor(value: boolean);
  constructor(value: boolean) {}
}
"#;
    const PAGE: &str = r#"
import { ProjectBox as Box } from './alias_lib';
const made = new Box(true);
"#;
    let fixture = fixture_with_modules(PAGE, &[(ALIAS_LIB, LIB)]);
    let answer = call_answer(&fixture, PAGE, "made = new Box(true)", "new Box(");
    assert_eq!(
        answer.labels,
        ["constructor(value: boolean)"],
        "the project declaration's candidate; the ambient `Box`'s two do not leak in"
    );
    assert_eq!(answer.candidates, 1, "the ambient group did not merge in");
    assert_eq!((answer.selected, answer.outcome), (Some(0), "selected"));
    assert!(
        answer.project,
        "the group's declaration is the project file's"
    );
    assert_eq!(answer.display, "Box", "the page's spelling");
}

/// The **namespace import** boundary: `import * as lib` names the class as
/// `lib.LibBox`, and the dotted callee reaches the same constructor group.
///
/// Before the fix this shape answered *nothing*: the class member's type was
/// interned under the declaration's own name (`LibBox`), which this page does not
/// bind, so the query modelled no group and every fallback declined.
#[test]
fn a_namespace_import_reaches_the_group_through_its_dotted_callee() {
    const PAGE: &str = r#"
import * as lib from './alias_lib';
const one = new lib.LibBox(1);
const two = new lib.LibBox('x', 'y');
"#;
    let fixture = fixture_with_modules(PAGE, &[(ALIAS_LIB, ALIAS_LIBRARY)]);
    // (call, caret, the selection)
    let table = [
        ("one = new lib.LibBox(1)", "new lib.LibBox(", 0usize),
        ("two = new lib.LibBox('x', 'y')", "new lib.LibBox('x', ", 1),
    ];
    for (call, caret, selected) in table {
        let answer = call_answer(&fixture, PAGE, call, caret);
        assert_eq!(
            answer.labels,
            [
                "constructor(value: number)",
                "constructor(value: string, tag: string)"
            ],
            "{call}: the same bodyless candidates the direct import presents"
        );
        assert_eq!(
            (answer.selected, answer.outcome),
            (Some(selected), "selected")
        );
        assert_eq!(answer.active, Some(u32::try_from(selected).expect("index")));
        assert!(answer.project, "{call}: a project declaration");
        assert_eq!(
            answer.display, "lib.LibBox",
            "{call}: the dotted callee's own spelling"
        );
    }
    // A module that publishes the class under another name is reached by that
    // name: the row this page resolves is `lib.Shelf`, not the declaration's own.
    const SHELF_PAGE: &str = r#"
import * as lib from './alias_shelf';
const made = new lib.Shelf('x', 'y');
"#;
    let shelf = fixture_with_modules(
        SHELF_PAGE,
        &[(ALIAS_LIB, ALIAS_LIBRARY), (ALIAS_SHELF, ALIAS_SHELF_TEXT)],
    );
    let answer = call_answer(
        &shelf,
        SHELF_PAGE,
        "made = new lib.Shelf('x', 'y')",
        "new lib.Shelf('x', ",
    );
    assert_eq!(
        answer.labels,
        [
            "constructor(value: number)",
            "constructor(value: string, tag: string)"
        ],
        "the forwarded class's bodyless candidates"
    );
    assert_eq!((answer.candidates, answer.selected), (2, Some(1)));
    assert_eq!(answer.active, Some(1));
    assert_eq!(
        answer.display, "lib.Shelf",
        "the exported name is the member's, not the forwarded declaration's"
    );
}

/// The **unbound generic** alias: the class's type parameter is instantiated by
/// no written argument, so the declaration text is not a faithful surface and is
/// dropped. The group is still modelled and the
/// presentation rebuilds under the written name — the renamed page's own name,
/// exactly as the direct page rebuilds under its own.
#[test]
fn an_unbound_generic_renamed_import_fails_closed_under_its_own_name() {
    const PAGE: &str = r#"
import { LibGeneric as Generic } from './alias_lib';
const made = new Generic(1);
"#;
    let fixture = fixture_with_modules(PAGE, &[(ALIAS_LIB, ALIAS_LIBRARY)]);
    let answer = call_answer(&fixture, PAGE, "made = new Generic(1)", "new Generic(");
    assert_eq!(
        (answer.selected, answer.outcome),
        (None, "unsupported-shape"),
        "an unprovable instantiation is refused, not guessed"
    );
    assert_eq!(answer.candidates, 1, "the candidate stays presented");
    assert_eq!(
        answer.labels,
        ["Generic(T)"],
        "the dropped declaration text rebuilds under the name this page wrote"
    );
    assert_eq!(answer.active, Some(0), "a refusal marks no choice");
    assert_eq!(answer.display, "Generic");
}

/// The **failure and cleanup** path: aliases that resolve to no declaration —
/// a name the target module does not export, and a specifier that resolves to no
/// published file — fail closed with the query's own `unknown`, and leave no
/// state behind for the next, resolvable call in the same page.
///
/// The degradation is the shared query's: `unknown` and no group, so signature
/// help declines instead of presenting the implementation signature as a
/// candidate. Nothing is fabricated from the import binding's spelling.
#[test]
fn an_unresolvable_alias_declines_and_leaves_no_poisoned_state() {
    const PAGE: &str = r#"
import { NotExported as Gone } from './alias_lib';
import { Missing as Absent } from './alias_absent';
import { LibBox as Works } from './alias_lib';
const gone = new Gone(1);
const absent = new Absent(1);
const later = new Works('x', 'y');
"#;
    let fixture = fixture_with_modules(PAGE, &[(ALIAS_LIB, ALIAS_LIBRARY)]);
    for (call, caret) in [
        ("gone = new Gone(1)", "new Gone("),
        ("absent = new Absent(1)", "new Absent("),
    ] {
        let at = receiver_type(&fixture, PAGE, call);
        assert_eq!(at.display, "unknown", "{call}: no fabricated type");
        assert!(at.overloads.is_none(), "{call}: no fabricated group");
        assert!(
            signature_help(
                &fixture.snapshot(),
                &fixture.page,
                position_after(PAGE, caret, 0)
            )
            .is_none(),
            "{call}: signature help declines instead of inventing a candidate"
        );
    }
    // The cleanup: the resolvable binding beside them answers normally, so a
    // failed alias neither poisons the value memo nor the shape memo.
    let later = call_answer(
        &fixture,
        PAGE,
        "later = new Works('x', 'y')",
        "new Works('x', ",
    );
    assert_eq!(
        later.labels,
        [
            "constructor(value: number)",
            "constructor(value: string, tag: string)"
        ]
    );
    assert_eq!((later.candidates, later.selected), (2, Some(1)));
    assert_eq!(later.active, Some(1));
}
