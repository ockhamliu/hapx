//! the high-confidence unresolved identifier report (TS 2304)
//! over **both production entries** — the publication edge
//! (`textDocument/diagnostic`) and the shared check pipeline `hapx check`
//! consumes — never over a hand-built verdict.
//!
//! Every case here is a contract about *silence* as much as about reporting:
//! the rule accuses a name only while resolution can prove nothing binds it,
//! so each fail-closed branch of [`arkts_lsp::analysis::unresolved_names`] is
//! asserted as "the published report carries no 2304 item", and the positive
//! cases pin the message text and the UTF-16 anchor that
//! `tests/reference/types/type_baseline.json` measures (`Cannot find name '<name>'.`
//! over exactly the name token). The three committed 2304 reference records are
//! all member-body / script-shaped ArkUI forms, so they stay false negatives by
//! design — `arkui_build_body_stays_silent` is that shape reproduced locally,
//! and the per-case oracle harness records them as registered false negatives.
//!
//!  moved the rule from the edge into `analysis::check`'s `Full` profile, so
//! this file now also pins that the two entries answer **one** report: the
//! consistency assertion, the profile gate, the `didOpen`/`didChange`/closed
//! lifecycle and the positive parity table all compare the edge with the
//! pipeline rather than asserting a divergence.
//!
//! The fixture is hermetic: an in-memory SDK whose `@noio.sdk/ambient.d.ts`
//! declares the globals the positive cases must not accuse, one real project
//! file for the import edge, and open buffers for the targets. Nothing touches
//! the filesystem at query time, and `provider_reads` is asserted to stay where
//! the load left it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::InputTransaction;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::diagnostics::{
    document_diagnostics, document_diagnostics_with_profile, internal_diagnostics,
    to_lsp_diagnostic,
};
use arkts_lsp::project::manifest::SdkVersions;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::range_of;
use arkts_lsp_test_support::snapshot::single_module_project;

const CODE_2304: i32 = 2304;

const SDK_ROOT: &str = "/unresolved-sdk/sdk";
const SDK_AMBIENT: &str = "/unresolved-sdk/sdk/openharmony/ets/global.d.ts";
const SDK_AMBIENT_TEXT: &str = "\
declare const console: Console;
declare interface Console {
  log(message: string): void;
}
declare const GlobalThing: number;
";
/// The other two ambient areas the SDK model enumerates on every load. A
/// fixture that leaves one of them unlistable has an **incomplete** ambient
/// surface by construction — the fail-closed case, never a working positive one.
const SDK_COMPONENT: &str = "/unresolved-sdk/sdk/openharmony/ets/component/text.d.ts";
const SDK_COMPONENT_TEXT: &str = "declare const Text: number;\n";
const SDK_API: &str = "/unresolved-sdk/sdk/openharmony/ets/api/global/resource.d.ts";
const SDK_API_TEXT: &str = "declare const resource: number;\n";
/// A candidate whose text lexes with an error: the ambient scan records it as a
/// candidate **and** reports the corruption, so `ambient_index().is_complete()`
/// is false while `candidates` stays positive. This is the fixture that drives
/// the `sdk_ambient_complete()` fail-closed branch specifically — the empty-SDK
/// fixture reaches only the `candidates == 0` gate, because a model with no SDK
/// is trivially "complete".
const SDK_CORRUPT: &str = "/unresolved-sdk/sdk/openharmony/ets/component/broken.d.ts";
const SDK_CORRUPT_TEXT: &str = "declare const Extra: number;\nconst tail = 'unterminated\n";

const SDK_STANDARD: &str = "/unresolved-sdk/sdk/openharmony/ets/build-tools/ets-loader/node_modules/typescript/lib/lib.es5.d.ts";
const SDK_STANDARD_TEXT: &str = "interface Array<T> {}\ninterface Promise<T> {}\ninterface Map<K,V> {}\ninterface Object {}\ninterface Date {}\ninterface Function {}\ninterface Uint8Array {}\ndeclare var Map: Object;\ndeclare var Date: Object;\n";

const PROJECT_ROOT: &str = "/unresolved-sdk/project";
const ETS_ROOT: &str = "/unresolved-sdk/project/entry/src/main/ets";
const LIB: &str = "/unresolved-sdk/project/entry/src/main/ets/lib.ets";
const LIB_TEXT: &str = "export const helper = 1;\n";
const PAGE: &str = "/unresolved-sdk/project/entry/src/main/ets/pages/Index.ets";

/// The fixture's SDK is real enough to have **observed** an ambient surface:
/// the rule's own gate reads `discovery().candidates`, and a model that never
/// looked is the case the fail-closed test needs to stay distinguishable.
struct Fixture {
    host: AnalysisHost,
    io: Arc<MemLoaderIo>,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture::with_ambient(SDK_AMBIENT, SDK_AMBIENT_TEXT)
    }

    /// The same project against an SDK whose observed ambient surface is empty
    /// (`SdkModel::empty()`): trivially "complete", but never observed.
    fn without_observed_ambient() -> Fixture {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(SDK_AMBIENT, SDK_AMBIENT_TEXT);
        let project = single_module_project(
            Path::new(PROJECT_ROOT),
            Path::new(ETS_ROOT),
            &[],
            SdkVersions {
                compile: Some("5.0.0(12)".to_string()),
                compatible: None,
                target: None,
            },
            "unresolved-names",
        );
        let mut host =
            AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io.clone());
        let mut transaction = InputTransaction::new();
        transaction.set_file(LIB, Arc::from(LIB_TEXT), None, None);
        host.apply(transaction);
        Fixture { host, io }
    }

    /// The same observed project, but with one **malformed** ambient candidate in
    /// a recorded area: the surface is *observed* (`candidates > 0`, so the
    /// unobserved gate is not the one that fires) yet **incomplete**
    /// (`ambient_index().is_complete()` is false, and therefore
    /// `AnalysisSnapshot::sdk_ambient_complete()` is false). This reaches the
    /// `sdk_ambient_complete()` fail-closed branch that the empty-SDK fixture
    /// above cannot distinguish from the `candidates == 0` branch.
    fn with_incomplete_ambient() -> Fixture {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(SDK_AMBIENT, SDK_AMBIENT_TEXT)
            .add_file(SDK_COMPONENT, SDK_COMPONENT_TEXT)
            .add_file(SDK_API, SDK_API_TEXT)
            .add_file(SDK_CORRUPT, SDK_CORRUPT_TEXT);
        let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
        assert!(
            sdk.ambient_index().discovery().candidates > 0,
            "the surface is observed (candidates recorded), so this fixture is \
             not exercising the unobserved gate: {:?}",
            sdk.ambient_index().discovery()
        );
        assert!(
            !sdk.ambient_index().is_complete(),
            "the malformed candidate makes the observed surface incomplete: {:?}",
            sdk.ambient_index().discovery()
        );
        let project = single_module_project(
            Path::new(PROJECT_ROOT),
            Path::new(ETS_ROOT),
            &[],
            SdkVersions {
                compile: Some("5.0.0(12)".to_string()),
                compatible: None,
                target: None,
            },
            "unresolved-names",
        );
        let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
        let mut transaction = InputTransaction::new();
        transaction.set_file(SDK_AMBIENT, Arc::from(SDK_AMBIENT_TEXT), None, None);
        transaction.set_file(SDK_COMPONENT, Arc::from(SDK_COMPONENT_TEXT), None, None);
        transaction.set_file(SDK_API, Arc::from(SDK_API_TEXT), None, None);
        transaction.set_file(SDK_CORRUPT, Arc::from(SDK_CORRUPT_TEXT), None, None);
        transaction.set_file(LIB, Arc::from(LIB_TEXT), None, None);
        host.apply(transaction);
        Fixture { host, io }
    }

    fn with_ambient(ambient_path: &str, ambient_text: &str) -> Fixture {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(ambient_path, ambient_text)
            .add_file(SDK_COMPONENT, SDK_COMPONENT_TEXT)
            .add_file(SDK_API, SDK_API_TEXT)
            .add_file(SDK_STANDARD, SDK_STANDARD_TEXT);
        let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
        assert!(
            sdk.ambient_index().is_complete(),
            "every ambient area the model enumerates is listable here, so the \
             surface counts as observed"
        );
        assert!(
            sdk.ambient_index().discovery().candidates > 0,
            "the fixture must actually observe an ambient surface, or every \
             positive case below would be testing the unobserved gate"
        );
        assert!(
            sdk.ambient_index().get("console").is_some(),
            "the fixture's ambient global is what keeps `console` unreportable"
        );
        let project = single_module_project(
            Path::new(PROJECT_ROOT),
            Path::new(ETS_ROOT),
            &[],
            SdkVersions {
                compile: Some("5.0.0(12)".to_string()),
                compatible: None,
                target: None,
            },
            "unresolved-names",
        );
        let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
        let mut transaction = InputTransaction::new();
        transaction.set_file(ambient_path, Arc::from(ambient_text), None, None);
        transaction.set_file(SDK_STANDARD, Arc::from(SDK_STANDARD_TEXT), None, None);
        transaction.set_file(SDK_COMPONENT, Arc::from(SDK_COMPONENT_TEXT), None, None);
        transaction.set_file(SDK_API, Arc::from(SDK_API_TEXT), None, None);
        transaction.set_file(LIB, Arc::from(LIB_TEXT), None, None);
        host.apply(transaction);
        Fixture { host, io }
    }

    /// Open `text` at `path` and answer its URI.
    fn open(&mut self, path: &str, text: &str) -> String {
        let uri = path_to_uri(Path::new(path));
        self.host
            .open(Document::from_path(uri.clone(), Path::new(path), 1, text));
        uri
    }

    /// Publish `text` as `path`'s closed input, so closing the overlay returns
    /// to it exactly as `hapx check`'s published text would.
    fn publish(&mut self, path: &str, text: &str) {
        let mut transaction = InputTransaction::new();
        transaction.set_file(path, Arc::from(text), None, None);
        self.host.apply(transaction);
    }

    /// Open `text` at the project page and return the published report's 2304
    /// items as `(message, range)` pairs, in publication order.
    fn reports(&mut self, text: &str) -> Vec<(String, lsp_types::Range)> {
        let uri = self.open(PAGE, text);
        let snapshot = self.snapshot();
        unresolved_items(&snapshot, &uri)
    }

    fn complete_reports(&mut self, text: &str) -> Vec<(String, lsp_types::Range)> {
        self.io.add_file(LIB, LIB_TEXT).add_file(PAGE, text);
        self.host.preload_project();
        self.reports(text)
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// The 2304 items of the report the protocol would send, with their UTF-16
/// ranges. Filtering by code is what keeps the *other* stages' reports (an
/// unresolved module specifier, say) out of these assertions without teaching
/// the fixture to suppress anything.
fn unresolved_items(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<(String, lsp_types::Range)> {
    let (_id, items) = document_diagnostics(snapshot, uri, None);
    items
        .iter()
        .filter(|item| {
            matches!(item.code, Some(lsp_types::NumberOrString::Number(code)) if code == CODE_2304)
        })
        .map(|item| (item.message.clone(), item.range, item.severity))
        .map(|(message, range, severity)| {
            assert_eq!(
                severity,
                Some(lsp_types::DiagnosticSeverity::ERROR),
                "TS 2304 is an error, the reference's category for it: {message}"
            );
            (message, range)
        })
        .collect()
}

/// The same report through the **check pipeline** — the entry `hapx check`
/// consumes. The byte-range [`Diagnostic`]s are filtered by code so the
/// assertion is about this rule, not about a fixture with nothing else to say.
fn pipeline_2304(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<Diagnostic> {
    let file_id = snapshot
        .file_id(uri)
        .expect("the fixture's file is interned in the snapshot");
    check_diagnostics(snapshot, file_id, CheckProfile::Full)
        .into_iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::CannotFindName)
        .collect()
}

/// [`pipeline_2304`] projected exactly as the protocol would carry it: the same
/// message and the same UTF-16 range the LSP item has.
fn pipeline_2304_utf16(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<(String, lsp_types::Range)> {
    let document = snapshot
        .document(uri)
        .expect("the fixture's document is open for the projection");
    pipeline_2304(snapshot, uri)
        .iter()
        .map(|diagnostic| {
            (
                diagnostic.message.clone(),
                to_lsp_diagnostic(document, diagnostic).range,
            )
        })
        .collect()
}

// ------------------------------------------------------------------- positive

/// A value-namespace occurrence at a module top level and inside a function
/// body, with every other name in the file bound somewhere: the two accusations
/// the envelope proves, in source order, anchored on the name token.
#[test]
fn reports_names_resolution_proves_unbound() {
    let source = "\
import { helper } from './lib';

export const total = helper + missingOperand;

export function compute(seed: number): number {
  return seed * unavailableFunction();
}
";
    let reports = Fixture::new().reports(source);
    assert_eq!(
        reports,
        vec![
            (
                "Cannot find name 'missingOperand'.".to_string(),
                range_of(source, "missingOperand", 0)
            ),
            (
                "Cannot find name 'unavailableFunction'.".to_string(),
                range_of(source, "unavailableFunction", 0)
            ),
        ],
        "one report per proved name, the reference's message over exactly the name token"
    );
}

/// **Boundary.** The anchor is the name token in UTF-16, so a line whose prefix
/// carries an astral character (4 UTF-8 bytes, 2 UTF-16 units) must not shift
/// it: the byte offset, the UTF-16 column and the reference's own anchor are
/// three different numbers, and only the last two may agree.
#[test]
fn anchors_in_utf16_over_a_multibyte_prefix() {
    let source = "\
import { helper } from './lib';
export const banner: string = helper + \"\u{1F6A7}\" + astralNameOffset;
";
    let reports = Fixture::new().reports(source);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0].1, range_of(source, "astralNameOffset", 0));
}

/// The same request twice answers the same items: the report is a projection of
/// frozen inputs, so no ordering or cache state can move it.
#[test]
fn publication_is_deterministic() {
    let source = "\
import { helper } from './lib';
export const total = helper + first + second;
";
    let mut fixture = Fixture::new();
    let uri = fixture.open(PAGE, source);
    let snapshot = fixture.snapshot();
    let first_run = unresolved_items(&snapshot, &uri);
    let second_run = unresolved_items(&snapshot, &uri);
    assert_eq!(first_run, second_run);
    assert_eq!(first_run.len(), 2, "{first_run:?}");
}

/// **Cleanup / no new IO.** The rule runs inside the hot document pull, so it
/// may only read what the load already published. Isolated from the pipeline
/// (whose own resolution stage has its own, already-guarded budget in
/// `tests/database/no_query_io.rs`): one direct call over a cold snapshot and a second
/// over the same one must both record zero provider reads.
#[test]
fn query_time_adds_no_provider_read() {
    let source = "\
import { helper } from './lib';
export const total = helper + unboundHere;
";
    let mut fixture = Fixture::new();
    let uri = fixture.open(PAGE, source);
    let snapshot = fixture.snapshot();
    let file_id = snapshot
        .file_id(&uri)
        .expect("the opened document has a FileId");
    let before = snapshot.provider_reads();
    let reports = arkts_lsp::analysis::unresolved_names::diagnostics(&snapshot, file_id);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(
        snapshot.provider_reads(),
        before,
        "the unresolved-name rule is pure over the snapshot's frozen inputs"
    );
    let second = arkts_lsp::analysis::unresolved_names::diagnostics(&snapshot, file_id);
    assert_eq!(second, reports, "and it answers the same way twice");
    assert_eq!(
        snapshot.provider_reads(),
        before,
        "a repeat request reads nothing either"
    );
}

// ------------------------------------------------------------------- silence

/// An ambient name and a name the file binds somewhere are not accusations,
/// even where the position-aware lookup path does not offer them.
#[test]
fn ambient_and_bound_names_stay_silent() {
    let source = "\
import { helper } from './lib';

export function emit(): number {
  console.log('x');
  return GlobalThing + helper + helper;
}

function far() {
  let later = 1;
  return later;
}
";
    assert!(
        Fixture::new().reports(source).is_empty(),
        "an observed ambient name and every name the binder bound are not provably missing"
    );
}

/// **Not covered: an unproven scope — the `binds_name_anywhere` boundary.**
/// `deferredName` is read before the block that binds it, so the occurrence's
/// own position-aware lookup path (`resolve_name`) answers `Missing` — but the
/// binder *did* bind that name in a sibling block, and a name bound somewhere in
/// the file is never accused (envelope gate 13, `binds_name_anywhere`). The
/// control `trulyMissing`, bound nowhere, keeps the file inside the envelope:
/// were any file-wide gate firing, that name would be silent too, so an empty
/// report could not pass this assertion for the wrong reason. This is the only
/// shape that reaches gate 13 — with it removed, this file carries two 2304
/// items instead of one.
#[test]
fn a_name_bound_in_an_unreached_scope_is_silent() {
    let source = "\
import { helper } from './lib';

export const opened = helper + trulyMissing;

export function probe(): number {
  const r = deferredName;
  { let deferredName = 1; }
  return r;
}
";
    let reports = Fixture::new().reports(source);
    assert_eq!(
        reports,
        vec![(
            "Cannot find name 'trulyMissing'.".to_string(),
            range_of(source, "trulyMissing", 0)
        )],
        "a name the binder bound in an unreached sibling block stays silent, \
         while a name bound nowhere in the same in-envelope file is reported"
    );
}

/// **Not covered: the type namespace.** `MissingType` is unbound in the type
/// namespace, which this envelope leaves to its own rule. This is a
/// **known-gap** row (inventory §3.1 R-NAV-24), not a success: the silence is
/// asserted, and the value-namespace control below proves the envelope is
/// still running, so a whole-file silence regression cannot masquerade as the
/// registered type-namespace gap.
#[test]
fn type_namespace_occurrences_are_not_covered() {
    let source = "\
import { helper } from './lib';
export const value: MissingType = helper;
";
    assert!(
        Fixture::new().reports(source).is_empty(),
        "a type-namespace occurrence is outside this envelope"
    );
    // The same envelope, one namespace over: an unbound *value* is reported
    // with its exact message and range. A gate that went silent everywhere
    // would pass the assertion above and fail this one.
    let value = "\
import { helper } from './lib';
export const value = missingValue + helper;
";
    assert_eq!(
        Fixture::new().reports(value),
        vec![(
            "Cannot find name 'missingValue'.".to_string(),
            range_of(value, "missingValue", 0)
        )],
        "the value namespace is covered; only the type namespace is the known gap"
    );
}

/// **Not covered: a type-only binding used as a value.** The cross-namespace
/// verdict belongs to TS 2693, and one occurrence is never accused twice.
#[test]
fn cross_namespace_use_is_left_to_its_own_rule() {
    let source = "\
import type { OnlyType } from './lib';
export const value = OnlyType;
";
    let reports = Fixture::new().reports(source);
    assert!(
        !reports
            .iter()
            .any(|(message, _)| message.contains("OnlyType")),
        "the other namespace does bind this name: {reports:?}"
    );
}

/// **Not covered: script-shaped files.** Without a top-level `import`/`export`
/// the file's globals merge across the program, which no per-file answer proves.
#[test]
fn script_shaped_documents_are_silent() {
    let source = "\
const total = helper + missingInScript;
function helper() { return 1; }
";
    assert!(
        Fixture::new().reports(source).is_empty(),
        "a script-shaped file has no provable global surface"
    );
}

/// **Not covered: recovery regions.** A file with a syntax error has no
/// trustworthy scope structure to resolve inside, so the whole file is silent.
#[test]
fn recovery_regions_are_silent() {
    let source = "\
import { helper } from './lib';
export const total = helper + missingOne;
export function broken( {
  return 1;
}
export const after = missingTwo;
";
    assert!(
        Fixture::new().reports(source).is_empty(),
        "one recovery region silences the file rather than part of it"
    );
}

/// **Not covered: `with`.** Its body resolves bare names against an object this
/// analysis does not model, so nothing in the file is provable.
#[test]
fn dynamic_scope_is_silent() {
    let source = "\
import { helper } from './lib';
with ({ provided: 1 }) {
  export const value = helper + provided + neverBound;
}
";
    assert!(
        Fixture::new().reports(source).is_empty(),
        "a `with` body makes the whole file's lookup unprovable"
    );
}

/// **Not covered: JavaScript.** A JavaScript-mode file has no annotation layer
/// and its global surface is not modelled here, so the whole file is fail-closed
/// silent — even the exact bytes the rule reports when it reads them as ArkTS.
/// The control opens the identical text as a module (one report) so the mode is
/// the only thing that can silence the JavaScript case below.
#[test]
fn javascript_mode_is_silent() {
    let source = "\
import { helper } from './lib';
export const total = helper + missingOperand;
";
    let mut fixture = Fixture::new();

    // Control: the same text is inside the envelope and does report once when it
    // is not JavaScript — so an empty answer below is about the mode, not the
    // text or the ambient gate.
    let ets_uri = fixture.open(PAGE, source);
    assert_eq!(
        unresolved_items(&fixture.snapshot(), &ets_uri).len(),
        1,
        "the identical bytes are reportable as ArkTS; only the mode can silence"
    );

    // The JavaScript boundary: a `.js` path derives `LanguageMode::JavaScript`,
    // and the fail-closed guard answers empty for the whole file.
    let js_uri = fixture.open(&format!("{ETS_ROOT}/pages/legacy.js"), source);
    let snapshot = fixture.snapshot();
    let js_id = snapshot
        .file_id(&js_uri)
        .expect("the opened document has a FileId");
    assert_eq!(
        snapshot
            .parse_config(js_id)
            .map(|config| config.language_mode),
        Some(arkts_lsp::syntax::LanguageMode::JavaScript),
        "the fixture really opened a JavaScript-mode file"
    );
    assert!(
        unresolved_items(&snapshot, &js_uri).is_empty(),
        "JavaScript has no modelled ambient surface, so nothing is provable"
    );
}

/// **Not covered: member bodies.** The reference's own three 2304 records are
/// this shape — an unknown component, an unknown decorator, an unknown value in
/// `build()` — and they stay false negatives, because the binder hangs members
/// on the symbol rather than opening a lookup scope for the body, so a sibling
/// member would be accused as missing.
#[test]
fn arkui_build_body_stays_silent() {
    let source = "\
import { helper } from './lib';

@Entry
@Component
struct Page {
  label: string = NopeProperty;
  @State counter: number = helper;

  build() {
    Column() {
      NopeComponent()
    }
    .width(NopeArg)
  }
}

enum Kind {
  A,
  B = A,
}

namespace Group {
  export const inner = outsideReference;
}
";
    assert!(
        Fixture::new().reports(source).is_empty(),
        "struct/enum/namespace bodies are the shapes this envelope refuses to resolve"
    );
}

/// **Not covered: heritage clauses and decorators on a class.** Both sit inside
/// the declaration's own range, which the member-body gate refuses wholesale.
#[test]
fn class_declarations_stay_silent() {
    let source = "\
import { helper } from './lib';
@MissingDecorator
export class Widget extends MissingBase {
  constructor(public value: number) { super(value); }
}
export const used = helper;
";
    assert!(
        Fixture::new().reports(source).is_empty(),
        "a class body and its head are not lookup scopes this rule reads"
    );
}

/// A **declaration file the project owns** is an ambient source a per-file
/// answer cannot see into, so the file that uses one of its names stays silent.
#[test]
fn project_declaration_files_disable_the_rule() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(SDK_AMBIENT, SDK_AMBIENT_TEXT)
        .add_file(SDK_COMPONENT, SDK_COMPONENT_TEXT)
        .add_file(SDK_API, SDK_API_TEXT);
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    let project = single_module_project(
        Path::new(PROJECT_ROOT),
        Path::new(ETS_ROOT),
        &[],
        SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        "unresolved-names",
    );
    let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
    let mut transaction = InputTransaction::new();
    transaction.set_file(SDK_AMBIENT, Arc::from(SDK_AMBIENT_TEXT), None, None);
    transaction.set_file(SDK_COMPONENT, Arc::from(SDK_COMPONENT_TEXT), None, None);
    transaction.set_file(SDK_API, Arc::from(SDK_API_TEXT), None, None);
    transaction.set_file(LIB, Arc::from(LIB_TEXT), None, None);
    // The project's own ambient surface: `declare const fromTypings`.
    transaction.set_file(
        format!("{}/types/extra.d.ts", ETS_ROOT).as_str(),
        Arc::from("declare const fromTypings: number;\n") as Arc<str>,
        None,
        None,
    );
    host.apply(transaction);
    let source = "\
import { helper } from './lib';
export const total = helper + fromTypings;
";
    let uri = {
        let uri = path_to_uri(Path::new(PAGE));
        host.open(Document::from_path(uri.clone(), Path::new(PAGE), 1, source));
        uri
    };
    assert!(
        unresolved_items(&host.snapshot(), &uri).is_empty(),
        "a published project declaration file means the ambient surface this \
         file can see is not the whole one"
    );
}

/// **An ambient surface that was never observed** is not a proved absence of
/// ambient names: with no SDK declarations recorded at all, even a name the file
/// never binds stays unreported.
#[test]
fn an_unobserved_ambient_surface_is_silent() {
    let source = "\
import { helper } from './lib';
export const total = helper + console + definitelyNotBoundAnywhere;
";
    assert!(
        Fixture::without_observed_ambient()
            .reports(source)
            .is_empty(),
        "no observed ambient surface means no provably missing name"
    );
}

/// **The other fail-closed ambient branch.** The unobserved-empty fixture above
/// only reaches the `discovery().candidates == 0` gate (an empty SDK counts as
/// trivially "complete"); this case keeps `candidates > 0` but observes an
/// **incomplete** surface — a malformed ambient candidate — so the guard that
/// must fire here is `AnalysisSnapshot::sdk_ambient_complete()`, not the
/// empty-surface gate. A name the incomplete index does not hold may simply be
/// *unobserved*, so it is never accused.
#[test]
fn an_incomplete_ambient_surface_is_silent() {
    let source = "\
import { helper } from './lib';
export const total = helper + definitelyNotBoundAnywhere;
";
    let mut fixture = Fixture::with_incomplete_ambient();
    assert!(
        !fixture.snapshot().sdk_ambient_complete(),
        "the fixture drives the incomplete-surface branch, not the empty one"
    );
    assert!(
        fixture.reports(source).is_empty(),
        "an observed-but-incomplete ambient surface cannot prove a name absent \
         from it, so the whole file stays silent"
    );
}

/// **Contract.** One rule, one report. The publication edge must
/// answer exactly the check pipeline's result — not that result plus its own
/// copy of the rule — and the same file carries exactly one TS 2304 item on
/// both. Before the edge appended the rule by itself and the pipeline
/// carried nothing, so the two entries disagreed; this test is the
/// consistency assertion that replaces the old divergence pin.
#[test]
fn the_check_pipeline_and_the_publication_edge_answer_one_report() {
    let source = "\
import { helper } from './lib';
export const total = helper + missingOperand;
";
    let mut fixture = Fixture::new();
    let uri = fixture.open(PAGE, source);
    let snapshot = fixture.snapshot();
    let file_id = snapshot
        .file_id(&uri)
        .expect("the opened document has a FileId");

    assert_eq!(
        internal_diagnostics(&snapshot, &uri),
        check_diagnostics(&snapshot, file_id, CheckProfile::Full),
        "the LSP edge publishes exactly the pipeline's result; it appends no rule"
    );
    let published = unresolved_items(&snapshot, &uri);
    assert_eq!(
        published.len(),
        1,
        "one report per site, no duplicate: {published:?}"
    );
    assert_eq!(
        pipeline_2304_utf16(&snapshot, &uri),
        published,
        "same code, message and UTF-16 range on the LSP edge and the check pipeline"
    );
}

/// **Contract.** Only the `Full`
/// prefix carries the report: a `semantic` or `syntax` session never observed
/// the ambient/module surface name resolution needs, so it must stay silent
/// rather than accuse every SDK global.
#[test]
fn narrower_profiles_do_not_carry_the_report() {
    let source = "\
import { helper } from './lib';
export const total = helper + missingOperand;
";
    let mut fixture = Fixture::new();
    let uri = fixture.open(PAGE, source);
    let snapshot = fixture.snapshot();
    let file_id = snapshot
        .file_id(&uri)
        .expect("the opened document has a FileId");

    for profile in [CheckProfile::SyntaxOnly, CheckProfile::Semantic] {
        let found = check_diagnostics(&snapshot, file_id, profile);
        assert!(
            !found
                .iter()
                .any(|diagnostic| diagnostic.code == DiagnosticCode::CannotFindName),
            "{profile:?} must not carry the Full-only report: {found:?}"
        );
    }
    let (_, semantic_items) =
        document_diagnostics_with_profile(&snapshot, &uri, None, CheckProfile::Semantic);
    assert!(
        !semantic_items.iter().any(|item| {
            matches!(item.code, Some(lsp_types::NumberOrString::Number(code)) if code == CODE_2304)
        }),
        "the LSP pull under `semantic` must not publish it either"
    );
    assert_eq!(
        pipeline_2304(&snapshot, &uri).len(),
        1,
        "the control: the same file is in the Full envelope"
    );
}

// ------------------------------------------------------- overlay lifecycle

/// **Contract.** `didOpen` reports, `didChange` to the fix
/// silences it, a further edit re-introduces it, and closing the overlay
/// returns to the published text the **closed-file** check path reads — the
/// same code, message and UTF-16 range throughout. The `🚧` prefix makes the
/// UTF-16 column differ from the byte offset, so a byte-anchored range cannot
/// pass.
#[test]
fn didopen_change_and_closed_file_check_agree() {
    let broken = "\
import { helper } from './lib';
export const banner: string = helper + \"\u{1F6A7}\" + astralMissing;
";
    let fixed = "\
import { helper } from './lib';
export const banner: string = helper + \"\u{1F6A7}\" + helper;
";
    let change = |text: &str| lsp_types::TextDocumentContentChangeEvent {
        range: None,
        range_length: None,
        text: text.to_string(),
    };

    let mut fixture = Fixture::new();
    // The closed input is the same text, so closing the overlay leaves the
    // published text `hapx check` would examine.
    fixture.publish(PAGE, broken);
    let uri = fixture.open(PAGE, broken);
    let snapshot = fixture.snapshot();

    let opened = unresolved_items(&snapshot, &uri);
    assert_eq!(opened.len(), 1, "didOpen reports: {opened:?}");
    assert_eq!(
        opened[0].1,
        range_of(broken, "astralMissing", 0),
        "the UTF-16 anchor is the name token after an astral prefix"
    );
    let opened_pipeline = pipeline_2304(&snapshot, &uri);
    assert_eq!(
        pipeline_2304_utf16(&snapshot, &uri),
        opened,
        "didOpen: the LSP edge and the check pipeline agree"
    );
    let byte_column = broken[..broken.find("astralMissing").unwrap()]
        .rsplit('\n')
        .next()
        .unwrap()
        .len();
    assert_ne!(
        opened[0].1.start.character as usize, byte_column,
        "the astral character makes the UTF-16 column differ from the byte column"
    );

    // The result id is stable for the same text and moves when the report does.
    let (first_id, first_items) = document_diagnostics(&snapshot, &uri, None);
    let first_id = first_id.expect("the first pull carries a result id");
    assert_eq!(
        first_items
            .iter()
            .filter(|item| {
                matches!(item.code, Some(lsp_types::NumberOrString::Number(code)) if code == CODE_2304)
            })
            .count(),
        1,
        "the pull carries the report"
    );
    let (repeat_id, repeat_items) = document_diagnostics(&snapshot, &uri, Some(first_id.as_str()));
    assert!(repeat_id.is_none(), "the same text answers Unchanged");
    assert!(repeat_items.is_empty(), "Unchanged carries no items");

    // didChange to the repair: both entries go silent, and the id moves.
    fixture
        .host
        .change(&uri, 2, &[change(fixed)])
        .expect("the overlay edit applies");
    let snapshot = fixture.snapshot();
    assert!(
        unresolved_items(&snapshot, &uri).is_empty(),
        "didChange to the fix is silent on the LSP edge"
    );
    assert!(
        pipeline_2304(&snapshot, &uri).is_empty(),
        "and silent through the check pipeline"
    );
    let (fixed_id, fixed_items) = document_diagnostics(&snapshot, &uri, None);
    let fixed_id = fixed_id.expect("the repaired text still has a result id");
    assert!(
        fixed_items
            .iter()
            .all(|item| item.code != Some(lsp_types::NumberOrString::Number(CODE_2304))),
        "the repaired pull carries no 2304"
    );
    assert_ne!(
        fixed_id, first_id,
        "a text change that repairs the report moves the result id"
    );

    // The edit re-introduces it: one item again, on both entries.
    fixture
        .host
        .change(&uri, 3, &[change(broken)])
        .expect("the overlay edit applies");
    let snapshot = fixture.snapshot();
    let reintroduced = unresolved_items(&snapshot, &uri);
    assert_eq!(reintroduced.len(), 1, "the edit re-introduces the report");
    assert_eq!(
        reintroduced, opened,
        "the reintroduced report is the same report"
    );
    assert_eq!(
        pipeline_2304_utf16(&snapshot, &uri),
        reintroduced,
        "the two entries agree after the second change"
    );

    // Closing the overlay falls back to the published text, which the closed
    // check path reads. That is `hapx check`'s input.
    assert!(fixture.host.close(&uri), "the page closes");
    let snapshot = fixture.snapshot();
    assert!(
        snapshot.document(&uri).is_none(),
        "the overlay is gone after the close"
    );
    assert_eq!(
        pipeline_2304(&snapshot, &uri),
        opened_pipeline,
        "the closed published text reproduces the didOpen report exactly"
    );
}

// ------------------------------------------------------ positive parity table

/// **Contract.** The positive shapes the issue names — module
/// level, function body, nested scope, an import alias, a type-only import and
/// an observed ambient/SDK name — answer the **same single** report on both
/// entries: same code (filtered to 2304), same message, same UTF-16 range. Each
/// case carries a name bound in the shape and one name bound nowhere, so a
/// whole-file silence regression cannot pass.
#[test]
fn positive_shapes_answer_the_same_report_on_both_entries() {
    let cases = [
        (
            "module-level",
            "import { helper } from './lib';\nexport const total = helper + moduleMissing;\n",
            "moduleMissing",
        ),
        (
            "function-body",
            "import { helper } from './lib';\nexport function run(seed: number): number { return seed + functionMissing; }\n",
            "functionMissing",
        ),
        (
            "nested-scope",
            "import { helper } from './lib';\nexport function outer(): number { { const inner = helper; } return nestedMissing; }\n",
            "nestedMissing",
        ),
        (
            "import-alias",
            "import { helper as aliasHelper } from './lib';\nexport const total = aliasHelper + aliasMissing;\n",
            "aliasMissing",
        ),
        (
            "type-only-import",
            "import type { helper } from './lib';\nexport const value: number = helper + typeOnlyMissing;\n",
            "typeOnlyMissing",
        ),
        (
            "ambient-sdk",
            "import { helper } from './lib';\nexport function emit(): number { console.log('x'); return helper + sdkMissing; }\n",
            "sdkMissing",
        ),
    ];
    for (id, source, missing) in cases {
        let mut fixture = Fixture::new();
        let uri = fixture.open(PAGE, source);
        let snapshot = fixture.snapshot();
        let published = unresolved_items(&snapshot, &uri);
        assert_eq!(
            published,
            pipeline_2304_utf16(&snapshot, &uri),
            "{id}: the LSP edge and `hapx check`'s pipeline agree"
        );
        assert_eq!(
            published.len(),
            1,
            "{id}: only the name bound nowhere is reported: {published:?}"
        );
        assert_eq!(
            published[0].0,
            format!("Cannot find name '{missing}'."),
            "{id}: the reference message over the name token"
        );
        assert_eq!(
            published[0].1,
            range_of(source, missing, 0),
            "{id}: the UTF-16 range is the name token"
        );
    }
}

// ----------------------------------------------------------- oracle batch

/// The committed checker oracle: the case manifest and its blessed reference
/// results (the same files `tests/analysis/nonexistent_member.rs` reads).
const ORACLE_CASES: &str = include_str!("../reference/types/type_cases.json");
const ORACLE_BASELINE: &str = include_str!("../reference/types/type_baseline.json");

/// One committed oracle case joined to its blessed reference verdict.
struct ReferenceCase {
    id: String,
    category: String,
    source: String,
    /// Whether the **blessed reference result** carries TS 2304. Read from the
    /// baseline, not from the case's coarse `expectation`: a negative case may
    /// be negative for another code, and a 2304 measure must not mistake that
    /// for this rule firing.
    reference_reports_2304: bool,
}

/// **Every** committed oracle case, with the reference's 2304 verdict. The
/// whole corpus (not just the reference's 2304 observations) is the batch: a
/// false positive can only be observed on a case whose reference result does
/// *not* carry 2304, so selecting only the three positives would make `fp=0`
/// an empty-set tautology.
fn all_reference_cases() -> Vec<ReferenceCase> {
    let manifest: serde_json::Value = serde_json::from_str(ORACLE_CASES).expect("type_cases.json");
    let baseline: serde_json::Value =
        serde_json::from_str(ORACLE_BASELINE).expect("type_baseline.json");
    let results = baseline["results"].as_array().expect("results");
    let reference_reports: std::collections::BTreeMap<String, bool> = results
        .iter()
        .map(|result| {
            let id = result["id"].as_str().expect("id").to_string();
            let reports = result["semanticDiagnostics"]
                .as_array()
                .expect("semanticDiagnostics")
                .iter()
                .any(|diagnostic| diagnostic["code"].as_u64() == Some(2304));
            (id, reports)
        })
        .collect();
    assert_eq!(
        reference_reports.len(),
        results.len(),
        "every baseline result has a unique id"
    );
    manifest["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .map(|case| {
            let id = case["id"].as_str().expect("id").to_string();
            let reference_reports_2304 = *reference_reports
                .get(&id)
                .unwrap_or_else(|| panic!("oracle case {id} has no blessed reference result"));
            ReferenceCase {
                id,
                category: case["category"].as_str().expect("category").to_string(),
                source: case["source"].as_str().expect("source").to_string(),
                reference_reports_2304,
            }
        })
        .collect()
}

/// **Oracle batch.** Replay the committed corpus through the
/// real report pipeline and classify every case by
/// `(engine reports 2304, reference reports 2304)`:
///
/// * `(true, true)` / `(false, false)` — **agree/silent**;
/// * `(true, false)` — **false positive**, a name the reference resolves;
/// * `(false, true)` — **false negative**, a reference 2304 this envelope keeps
///   silent by design.
///
/// The whole corpus is the batch, so `fp=0` is measured rather than asserted
/// over an empty set. Every case is also compared between the LSP publication
/// edge and `analysis::check`'s `Full` pipeline, so the batch cannot pass by
/// replaying a different entry. The three committed 2304 observations are
/// member-body or script-shaped ArkUI forms, outside 's envelope by design:
/// they stay registered false negatives, not silently reclassified as
/// agreement. Anything else is a regression.
#[test]
fn every_committed_reference_case_measures_the_2304_batch() {
    use std::collections::BTreeSet;

    let cases = all_reference_cases();
    assert_eq!(
        cases.len(),
        383,
        "the committed corpus shrank or grew; register the new scope before \
         trusting the batch"
    );
    let arkui = cases.iter().filter(|case| case.category == "arkui").count();
    assert!(
        arkui >= 61,
        "the ArkUI family (the rule's member-body surface) shrank: {arkui}"
    );

    // The fp measure is only meaningful if the same fixture can report at all:
    // an always-silent rule would produce fp=0 over every case for free.
    let mut control = Fixture::new();
    let control_uri = control.open(
        PAGE,
        "import { helper } from './lib';\nexport const control = helper + batchMissing;\n",
    );
    let control_snapshot = control.snapshot();
    assert_eq!(
        unresolved_items(&control_snapshot, &control_uri).len(),
        1,
        "the batch fixture reports an in-envelope name, so fp=0 is measured"
    );

    let mut agree = BTreeSet::new();
    let mut silent = BTreeSet::new();
    let mut false_positives = BTreeSet::new();
    let mut false_negatives = BTreeSet::new();
    for case in &cases {
        let mut fixture = Fixture::new();
        let uri = fixture.open(PAGE, &case.source);
        let snapshot = fixture.snapshot();
        let published = unresolved_items(&snapshot, &uri);
        assert_eq!(
            published,
            pipeline_2304_utf16(&snapshot, &uri),
            "{}: the LSP edge and the check pipeline must agree on every case",
            case.id
        );
        let engine_reports_2304 = !published.is_empty();
        match (engine_reports_2304, case.reference_reports_2304) {
            (true, true) => {
                agree.insert(case.id.clone());
            }
            (false, false) => {
                silent.insert(case.id.clone());
            }
            (true, false) => {
                false_positives.insert(case.id.clone());
            }
            (false, true) => {
                false_negatives.insert(case.id.clone());
            }
        }
    }

    let expected_false_negatives: BTreeSet<String> = [
        "arkui-unknown-component",
        "arkui-unknown-decorator",
        "arkui-unknown-value-in-build",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(
        false_negatives, expected_false_negatives,
        "the member-body/script-shaped reference cases are the only registered \
         misses; a new one is a regression to register or fix"
    );
    assert!(
        false_positives.is_empty(),
        "the rule must never report a name the reference resolves: {false_positives:?}"
    );
    assert!(
        agree.is_empty(),
        "none of the reference's three 2304 observations is inside 's \
         envelope; widening the rule to agree would be a different issue: {agree:?}"
    );
    assert_eq!(
        agree.len() + silent.len() + false_positives.len() + false_negatives.len(),
        cases.len(),
        "every case is classified exactly once"
    );
    assert_eq!(
        silent.len(),
        cases.len() - expected_false_negatives.len(),
        "every other committed case is silent on both sides"
    );
}

/// An SDK-owned declaration is not a diagnostic target at all, so nothing is
/// published for it even when its own text names something unbound.
#[test]
fn sdk_owned_declarations_publish_nothing() {
    let mut fixture = Fixture::new();
    let uri = fixture.open(
        SDK_AMBIENT,
        "declare const ok: number;\nconst gone = notInAnyIndex;\n",
    );
    let snapshot = fixture.snapshot();
    let (_id, items) = document_diagnostics(&snapshot, &uri, None);
    assert!(
        items.is_empty(),
        "the SDK-owned-document gate already covers this: {items:?}"
    );
}

#[test]
fn missing_function_signature_types_report_without_accusing_generic_bindings() {
    let source =
        "import { helper } from './lib';\nfunction f<T>(x: T, page: Nav): T { return x; }\n";
    assert_eq!(
        Fixture::new().complete_reports(source),
        vec![(
            "Cannot find name 'Nav'.".to_string(),
            range_of(source, "Nav", 0)
        )]
    );
    let valid = "import { helper } from './lib';\nfunction f<T>(x: T): T { return x; }\ntype Alias<T> = T;\ntype Map<T> = { [K in keyof T]: T[K] };\ntype Infer<T> = T extends infer U ? U : never;\nfunction nested<T>(x: { [K in keyof T]: T[K] }, y: <U>(u: U) => U): number { return 1; }\n";
    assert!(Fixture::new().complete_reports(valid).is_empty());
}

#[test]
fn module_declarations_do_not_mask_errors_but_global_augmentations_do() {
    for (declaration, reports) in [
        ("export interface DependencyType {}\n", true),
        ("export interface Nav {}\n", true),
        (
            "export as namespace Nav; declare function dependency(): void;\n",
            false,
        ),
        (r"declare interface \u004eav {}", false),
        (
            r"export {}; declare \u0067lobal { interface Nav {} }",
            false,
        ),
        (r"export as na\u006despace Nav;", false),
        ("export {}; declare global { interface Nav {} }\n", false),
        ("declare interface Nav {}\n", false),
    ] {
        let mut fixture = Fixture::new();
        let mut transaction = InputTransaction::new();
        transaction.set_file(
            Path::new(ETS_ROOT).join("extra.d.ts"),
            Arc::from(declaration),
            None,
            None,
        );
        fixture.host.apply(transaction);
        fixture
            .io
            .add_file(Path::new(ETS_ROOT).join("extra.d.ts"), declaration);
        let source =
            "import { helper } from './lib';\nfunction f(page: Nav): number { return helper; }\n";
        assert_eq!(
            !fixture.complete_reports(source).is_empty(),
            reports,
            "{declaration}"
        );
    }
}

#[test]
fn incomplete_projects_and_escaped_type_bindings_are_not_accused() {
    let missing = "import { helper } from './lib';\nfunction f(x: Nav) { return helper; }\n";
    assert!(
        Fixture::new().reports(missing).is_empty(),
        "project names were not enumerated"
    );
    let escaped = r"import { helper } from './lib';
function f<\u0054>(x: T): T { return x; }
";
    assert!(Fixture::new().complete_reports(escaped).is_empty());
}

#[test]
fn unrelated_module_local_types_do_not_hide_a_missing_type() {
    let mut fixture = Fixture::new();
    fixture.io.add_file(
        Path::new(ETS_ROOT).join("other.ets"),
        "export class Nav {}\n",
    );
    let source = "import { helper } from './lib';\nfunction f(x: Nav) { return helper; }\n";
    assert_eq!(
        fixture.complete_reports(source),
        vec![(
            "Cannot find name 'Nav'.".to_string(),
            range_of(source, "Nav", 0)
        )]
    );
}

#[test]
fn js_typedef_and_unsaved_global_buffers_keep_type_absence_unproven() {
    let source = "import { helper } from './lib';\nfunction f(x: Nav) { return helper; }\n";
    let mut fixture = Fixture::new();
    fixture.io.add_file(
        Path::new(ETS_ROOT).join("globals.js"),
        "/** @typedef {number} Nav */\n",
    );
    assert!(fixture.complete_reports(source).is_empty());
    let mut fixture = Fixture::new();
    assert_eq!(fixture.complete_reports(source).len(), 1);
    fixture.open(&format!("{ETS_ROOT}/Unsaved.ets"), "interface Nav {}\n");
    assert!(fixture.reports(source).is_empty());
}

#[test]
fn global_changes_invalidate_pull_reports_without_changing_the_target() {
    use arkts_lsp::features::diagnostics::{document_diagnostics, result_id_for};
    let mut fixture = Fixture::new();
    let globals = format!("{ETS_ROOT}/globals.ets");
    fixture.io.add_file(&globals, "interface Other {}\n");
    let source = "import { helper } from './lib';\nfunction f(x: Nav) { return helper; }\n";
    assert_eq!(fixture.complete_reports(source).len(), 1);
    let uri = path_to_uri(Path::new(PAGE));
    let base = result_id_for(&fixture.snapshot(), &uri);
    let (missing_id, missing) = document_diagnostics(&fixture.snapshot(), &uri, None);
    assert!(
        missing
            .iter()
            .any(|d| d.message == "Cannot find name 'Nav'.")
    );
    fixture.open(&globals, "interface Nav {}\n");
    assert_eq!(result_id_for(&fixture.snapshot(), &uri), base);
    let (clean_id, clean) = document_diagnostics(&fixture.snapshot(), &uri, missing_id.as_deref());
    assert!(
        clean_id.is_some(),
        "a changed global proof needs a full empty report"
    );
    assert!(
        !clean.iter().any(|d| d.message == "Cannot find name 'Nav'."),
        "{clean:?}"
    );
    fixture.open(&globals, "interface Other {}\n");
    let (restored_id, restored) =
        document_diagnostics(&fixture.snapshot(), &uri, clean_id.as_deref());
    assert!(restored_id.is_some());
    assert!(
        restored
            .iter()
            .any(|d| d.message == "Cannot find name 'Nav'.")
    );
}

#[test]
fn compiler_standard_library_names_are_not_missing_but_typos_still_are() {
    let source = "import { helper } from './lib';\nfunction f(a: Array<number>, p: Promise<Object>, m: Map<string, Date>, b: Uint8Array, cb: Function, missing: MissingType): Object { return new Date(); }\nexport function g() { return new Map(); }\n";
    let mut fixture = Fixture::new();
    assert_eq!(
        fixture.complete_reports(source),
        vec![(
            "Cannot find name 'MissingType'.".to_string(),
            range_of(source, "MissingType", 0)
        )]
    );
    let snapshot = fixture.snapshot();
    let uri = path_to_uri(Path::new(PAGE));
    let before = fixture.io.read_count();
    assert_eq!(
        unresolved_items(&snapshot, &uri),
        pipeline_2304_utf16(&snapshot, &uri)
    );
    assert_eq!(
        fixture.io.read_count(),
        before,
        "standard names need no query-time IO"
    );
}
