//! The nonexistent-member rule end to end: the report a
//! high-confidence member miss produces, and every receiver shape that must
//! stay **silent** rather than be guessed at.
//!
//! The verdict itself lives in `analysis::member_lookup` and the checker arm in
//! `analysis::ty::diagnostics::members`; this file pins the pipelines the
//! issue's acceptance criteria name:
//!
//! * **the proven slice** — a receiver whose interned type is a closed member
//!   set reports `Property '<name>' does not exist on type '<receiver>'.` on the
//!   member's own token, with the UTF-16 range the reference uses: an object
//!   literal written inline, reached through a binding or a parameter's
//!   type-literal annotation, read off a nested property, or returned by a call
//!   or an object method; and — since — a primitive/literal receiver
//!   and the `object` type, whose closed surface is the pinned wrapper
//!   interface plus `Object.prototype`;
//! * **the fail-closed boundary** — a named reference (class/interface
//!   instance, static, enum, imported declaration), a union, an intersection, a
//!   conditional that yields one, an array, a tuple, a function, a type
//!   parameter, `any`, `unknown`, a name inherited from `Object.prototype`, an
//!   **open** literal (one with a spread or computed member), a computed or
//!   quoted access, an optional access chained below the first level, a file in
//!   parse recovery, and a JavaScript file all stay silent, each asserted so the
//!   boundary is pinned rather than implied;
//! * **profile and pipeline agreement** — `semantic` and `full` agree exactly,
//!   `syntax` carries no type stage, the LSP report and the check path name the
//!   same range, and the report is deduplicated, sorted and carries a stable,
//!   `previous`-aware `resultId`;
//! * **overlay lifecycle** — `didOpen`, `didChange` and closing the overlay
//!   agree with the published text the check path reads;
//! * **consumer agreement** — definition and completion never offer a member
//!   the report calls absent.
//!
//! The fixture is hermetic: an in-memory project read through one
//! [`MemLoaderIo`], so every assertion is about the frozen inputs rather than a
//! live installation.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::diagnostics::{
    document_diagnostics, internal_diagnostics, to_lsp_diagnostic,
};
use arkts_lsp::features::rename::rename;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::coords::{position_after, position_of, range_of};
use arkts_lsp_test_support::snapshot::{document_for, single_module_project};

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/nm/project";
const ETS: &str = "/nm/project/entry/src/main/ets";
const PAGE: &str = "/nm/project/entry/src/main/ets/pages/Index.ets";
const JS_PAGE: &str = "/nm/project/entry/src/main/ets/pages/probe.js";

/// A hermetic in-memory project with the page (or a chosen file) opened, its
/// source published, and the recording provider kept so a query's reads can be
/// counted.
struct Fixture {
    host: AnalysisHost,
    io: Arc<MemLoaderIo>,
}

impl Fixture {
    fn new(page: &str) -> Fixture {
        Fixture::with_extra(PAGE, page, &[])
    }

    fn with_extra(path: &str, page: &str, extra: &[(&str, &str)]) -> Fixture {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(path, page);
        for (other, text) in extra {
            io.add_file(*other, *text);
        }
        let project = single_module_project(
            Path::new(ROOT),
            Path::new(ETS),
            &[],
            SdkVersions::default(),
            "nonexistent-member",
        );
        let mut host =
            AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io.clone());
        let load = host.preload_project();
        assert!(
            load.report.failures.is_empty(),
            "the fixture preload reports no failure: {:?}",
            load.report.failures
        );
        let published = host.load_reachable(&[PathBuf::from(path)]);
        assert!(
            published.failures.is_empty(),
            "the file publishes: {:?}",
            published.failures
        );
        host.open(document_for(path, page));
        Fixture { host, io }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// The TS 2339 reports of one file's LSP report, in the order the pipeline
/// finalizes them.
fn reports(fixture: &Fixture, path: &str) -> Vec<Diagnostic> {
    reports_on(&fixture.snapshot(), &path_to_uri(Path::new(path)))
}

fn reports_on(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<Diagnostic> {
    internal_diagnostics(snapshot, uri)
        .into_iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::TypePropertyDoesNotExist)
        .collect()
}

const OBJECT: &str = "Property 'b' does not exist on type '{ a: number; }'.";

// -------------------------------------------------------------- proven slice

/// **Contract.** The report is `Property '<name>' does not exist on type
/// '<receiver>'.` on the member's **own** token, and the token's LSP range is
/// the UTF-16 one (the non-ASCII prefix makes byte and UTF-16 offsets differ, so
/// a byte range would fail this).
#[test]
fn a_missing_literal_member_reports_at_its_name_token_in_utf16() {
    let text = "const s = '中文';\nconst o = { a: 1 };\no.b;\n";
    let fixture = Fixture::new(text);
    let diagnostics = reports(&fixture, PAGE);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].message, OBJECT);
    assert_eq!(diagnostics[0].code.number(), 2339);

    let snapshot = fixture.snapshot();
    let uri = path_to_uri(Path::new(PAGE));
    let document = snapshot.document(&uri).expect("the page is open");
    assert_eq!(
        to_lsp_diagnostic(document, &diagnostics[0]).range,
        range_of(text, "b", 0),
        "the name token only, in UTF-16 units"
    );
}

/// **Contract.** A present member, an optional access to a missing member and a
/// chained access each behave as the reference does: silence, one record, and
/// one record on the inner level respectively.
#[test]
fn present_optional_and_chained_accesses() {
    assert!(
        reports(&Fixture::new("const o = { a: 1 };\no.a;\n"), PAGE).is_empty(),
        "a present member is silent"
    );

    let optional = reports(&Fixture::new("const o = { a: 1 };\no?.b;\n"), PAGE);
    assert_eq!(optional.len(), 1, "the optional spelling reports");
    assert_eq!(optional[0].message, OBJECT);

    let chained = reports(&Fixture::new("const o = { a: { b: 1 } };\no.a.c;\n"), PAGE);
    assert_eq!(chained.len(), 1, "one provable level: {chained:?}");
    assert_eq!(
        chained[0].message,
        "Property 'c' does not exist on type '{ b: number; }'."
    );
}

/// **Contract.** The property list is the whole member set however the literal
/// is reached: through a binding, a parameter's type-literal annotation, a
/// nested property, a call result and an object-method result.
#[test]
fn a_literal_reached_through_a_binding_parameter_or_result_reports() {
    let binding = reports(
        &Fixture::new("const o = { a: 1 };\nconst p = o;\np.b;\n"),
        PAGE,
    );
    assert_eq!(binding.len(), 1, "through a binding: {binding:?}");

    let parameter = reports(
        &Fixture::new("function f(p: { a: number }): void { p.b; }\n"),
        PAGE,
    );
    assert_eq!(parameter.len(), 1, "through a parameter: {parameter:?}");
    assert_eq!(parameter[0].message, OBJECT);

    for source in [
        "function mk(): { a: number } { return { a: 1 }; }\nmk().b;\n",
        "function mk() { return { a: 1 }; }\nmk().b;\n",
        "const o = { m() { return { a: 1 }; } };\no.m().b;\n",
    ] {
        let diagnostics = reports(&Fixture::new(source), PAGE);
        assert_eq!(
            diagnostics.len(),
            1,
            "a known literal result reports: {source:?}"
        );
        assert_eq!(diagnostics[0].message, OBJECT, "{source:?}");
    }
}

// ------------------------------------------------------- fail-closed boundary

/// **Contract.** A named reference reaches no nominal environment at the type
/// stage and carries no static side, so class/interface instances, statics and
/// enum members are all silence rather than a wrong code.
#[test]
fn named_static_and_enum_receivers_stay_silent() {
    for source in [
        "class C { a: number = 1; }\nconst c = new C();\nc.b;\n",
        "class C { static a: number = 1; }\nC.b;\n",
        "enum E { A }\nconst x = E.B;\n",
    ] {
        assert!(
            reports(&Fixture::new(source), PAGE).is_empty(),
            "a named receiver is not proven: {source:?}"
        );
    }
}

/// **Contract.** A union (whether written, intersected or produced by a
/// conditional) is answered by the reference with a per-constituent record this
/// rule cannot reproduce, so it reports nothing rather than half a message.
#[test]
fn union_intersection_and_conditional_receivers_stay_silent() {
    for source in [
        "let u: { a: number } | { b: number } = { a: 1 };\nu.c;\n",
        "let u: { a: number } & { b: number } = { a: 1, b: 2 };\nu.c;\n",
        "const c = true;\nconst x = c ? { a: 1 } : { b: 1 };\nx.c;\n",
    ] {
        assert!(
            reports(&Fixture::new(source), PAGE).is_empty(),
            "a union/intersection/conditional receiver is not proven: {source:?}"
        );
    }
}

/// **Contract.** Every other member source this verdict does not read — arrays,
/// tuples, functions, type parameters, `any` and `unknown` — is silence. (The
/// reference reports most of these as TS 2339, so they are registered false
/// negatives, but a wrong code or anchor would be worse than silence.)
#[test]
fn collection_function_type_parameter_any_unknown_receivers_stay_silent() {
    for source in [
        "const a = [1, 2];\na.foo;\n",
        "const t: [number, number] = [1, 2];\nt.foo;\n",
        "function f(): void {}\nf.a;\n",
        "function g<T>(x: T): void { const y = x.a; }\n",
        "const a: any = 1;\na.foo;\n",
        "const a: unknown = 1;\na.foo;\n",
    ] {
        assert!(
            reports(&Fixture::new(source), PAGE).is_empty(),
            "a receiver outside the proven slice is silence: {source:?}"
        );
    }
}

/// **Contract.** closed the primitive/literal and `object` surfaces:
/// a name neither the pinned wrapper interface nor `Object.prototype` declares
/// is a proven miss, and the message keeps the receiver's own spelling (`1`,
/// `"x"`, `object`) exactly as the reference prints it.
#[test]
fn primitive_literal_and_object_receivers_report_their_missing_members() {
    for (source, message) in [
        (
            "const s = 'x';\ns.foo;\n",
            "Property 'foo' does not exist on type '\"x\"'.",
        ),
        (
            "const n = 1;\nn.foo;\n",
            "Property 'foo' does not exist on type '1'.",
        ),
        (
            "const o: object = {};\no.foo;\n",
            "Property 'foo' does not exist on type 'object'.",
        ),
    ] {
        let fixture = Fixture::new(source);
        let diagnostics = reports(&fixture, PAGE);
        assert_eq!(diagnostics.len(), 1, "{source:?}: {diagnostics:?}");
        assert_eq!(diagnostics[0].code.number(), 2339, "{source:?}");
        assert_eq!(diagnostics[0].message, message, "{source:?}");
        let snapshot = fixture.snapshot();
        let uri = path_to_uri(Path::new(PAGE));
        let document = snapshot.document(&uri).expect("the page is open");
        assert_eq!(
            to_lsp_diagnostic(document, &diagnostics[0]).range,
            range_of(source, "foo", 0),
            "{source:?}: the name token only"
        );
    }
}

/// **Contract.** A **source** file's own top-level `interface String` is local
/// on the full checker path.
///
/// The committed DevEco LSP (`standardIndex.js`, SHA-256 `9b189bd4…e535`) is
/// authoritative for project/ETS module semantics: a project **source**
/// `.ets`/`.ts` script's top-level `interface String { foo }` does not merge
/// into the global built-in, so `s.foo` is TS 2339 exactly like `s.zzz`. Only
/// `.d.ets`/`.d.ts` declaration files contribute script-level globals (plus a
/// `declare global` block, tested in `primitive_member_types.rs`). The
/// single-file TypeScript `type_oracle` accepts the source spelling because it
/// compiles the file as a global program — a **口径 difference**, not a pass.
#[test]
fn a_source_script_interface_is_local_on_the_full_checker_path() {
    const SOURCE: &str = "interface String { foo(): string; }\nconst s = 'a';\nconst x = s.foo();\nconst y = s.zzz;\n";
    let fixture = Fixture::new(SOURCE);
    let diagnostics = reports(&fixture, PAGE);
    assert_eq!(
        diagnostics.len(),
        2,
        "both accesses report: the source interface is local: {diagnostics:?}"
    );
    assert_eq!(
        diagnostics[0].message,
        "Property 'foo' does not exist on type '\"a\"'."
    );
    assert_eq!(
        diagnostics[1].message,
        "Property 'zzz' does not exist on type '\"a\"'."
    );

    // The declaration-file spelling is the one that augments (control).
    const AUG: &str = "/nm/project/entry/src/main/ets/aug.d.ets";
    let page = "const s = 'a';\nconst x = s.foo();\nconst y = s.zzz;\n";
    let declared = Fixture::with_extra(
        PAGE,
        page,
        &[(AUG, "interface String { foo(): string; }\n")],
    );
    let diagnostics = reports(&declared, PAGE);
    assert_eq!(
        diagnostics.len(),
        1,
        "the `.d.ets` form augments: {diagnostics:?}"
    );
    assert_eq!(
        diagnostics[0].message,
        "Property 'zzz' does not exist on type '\"a\"'."
    );
}

/// **Contract.** An **unrelated** project declaration file does not close the
/// primitive surface. A `.d.ets` that declares
/// `interface UnrelatedType` augments no built-in, so `s.zzz` keeps the
/// reference's 2339 — the earlier filename-only gate suppressed it and was
/// wrong. The declaration file is genuinely read: its item tree contributes
/// only the names it actually declares.
#[test]
fn an_unrelated_project_declaration_file_does_not_close_the_surface() {
    const AUG: &str = "/nm/project/entry/src/main/ets/aug.d.ets";
    let page = "const s = 'a';\nconst x = s.zzz;\n";
    let fixture = Fixture::with_extra(
        PAGE,
        page,
        &[(AUG, "interface UnrelatedType { v: number; }\n")],
    );
    let diagnostics = reports(&fixture, PAGE);
    assert_eq!(
        diagnostics.len(),
        1,
        "an unrelated declaration file leaves the surface reportable: {diagnostics:?}"
    );
    assert_eq!(
        diagnostics[0].message,
        "Property 'zzz' does not exist on type '\"a\"'."
    );
}

/// **Contract.** A project **`.d.ets`** augmentation closes only its names, on
/// the full checker path.
///
/// Declaration files are global scripts, so `interface String { foo }` in
/// `aug.d.ets` merges into the built-in: the reference accepts `s.foo()` and
/// still reports `s.zzz` (measured with the pinned `standardIndex.js`: only the
/// 2339 for `zzz`). The page is a valid script source, so the full pipeline
/// runs on it.
#[test]
fn a_project_dets_augmentation_closes_only_its_names() {
    const AUG: &str = "/nm/project/entry/src/main/ets/aug.d.ets";
    let page = "const s = 'a';\nconst x = s.foo();\nconst y = s.zzz;\n";
    let fixture = Fixture::with_extra(
        PAGE,
        page,
        &[(AUG, "interface String { foo(): string; }\n")],
    );
    let diagnostics = reports(&fixture, PAGE);
    assert_eq!(
        diagnostics.len(),
        1,
        "the `.d.ets` augmentation closes `foo` only: {diagnostics:?}"
    );
    assert_eq!(
        diagnostics[0].message,
        "Property 'zzz' does not exist on type '\"a\"'."
    );
}

/// **Contract.** A cross-file **source** script's top-level interface is local
/// too. `Aug.ets` writes `interface
/// String { foo }`, but only declaration files contribute script-level
/// globals, so the page reports both `s.foo` and `s.zzz` — the committed
/// standardIndex oracle's polarity.
#[test]
fn a_cross_file_source_script_interface_is_local() {
    const AUG: &str = "/nm/project/entry/src/main/ets/Aug.ets";
    let page = "const s = 'a';\nconst x = s.foo();\nconst y = s.zzz;\n";
    let fixture = Fixture::with_extra(
        PAGE,
        page,
        &[(AUG, "interface String { foo(): string; }\n")],
    );
    let diagnostics = reports(&fixture, PAGE);
    assert_eq!(
        diagnostics.len(),
        2,
        "a source script's interface is local across files: {diagnostics:?}"
    );
    assert_eq!(
        diagnostics[0].message,
        "Property 'foo' does not exist on type '\"a\"'."
    );
    assert_eq!(
        diagnostics[1].message,
        "Property 'zzz' does not exist on type '\"a\"'."
    );
}

/// **Contract.** Only a **script's top level** and a `declare global` block are
/// global: a `namespace` member and a module-local
/// interface do not merge into the built-in, so both `s.foo` and `s.zzz` report
/// the reference's 2339.
#[test]
fn a_namespace_member_and_a_module_local_interface_are_not_global() {
    const NAMESPACE: &str = "namespace N { interface String { foo(): string; } }\nconst s = 'a';\nconst x = s.foo();\nconst y = s.zzz;\n";
    let fixture = Fixture::new(NAMESPACE);
    let diagnostics = reports(&fixture, PAGE);
    assert_eq!(
        diagnostics.len(),
        2,
        "a namespace member is not global: {diagnostics:?}"
    );
    assert_eq!(
        diagnostics[0].message,
        "Property 'foo' does not exist on type '\"a\"'."
    );
    assert_eq!(
        diagnostics[1].message,
        "Property 'zzz' does not exist on type '\"a\"'."
    );

    const MODULE_LOCAL: &str = "export const marker = 1;\ninterface String { foo(): string; }\nconst s = 'a';\nconst x = s.foo();\n";
    let fixture = Fixture::new(MODULE_LOCAL);
    let diagnostics = reports(&fixture, PAGE);
    assert_eq!(
        diagnostics.len(),
        1,
        "a module-local interface is no augmentation: {diagnostics:?}"
    );
    assert_eq!(
        diagnostics[0].message,
        "Property 'foo' does not exist on type '\"a\"'."
    );
}

/// **Contract.** The augmentation fact is built **once per snapshot**, and a
/// project whose files cannot contribute a global interface builds nothing
///
/// Forty plain source files and one source script carrying `interface String`
/// contribute no augmentation: a source script's top-level interface is local,
/// so the fact skips them without parsing (the text has no `declare`). The
/// second ask returns the same value, no provider is read, and the page's
/// `s.zzz` still reports the pinned surface's 2339.
#[test]
fn the_augmentation_fact_is_built_once_and_reads_nothing() {
    const SOURCE: &str = "/nm/project/entry/src/main/ets/Aug.ets";
    let page = "const s = 'a';\nconst x = s.zzz;\n";
    let mut extras: Vec<(String, String)> = (0..40)
        .map(|index| {
            (
                format!("/nm/project/entry/src/main/ets/plain{index}.ets"),
                format!("export const value{index} = {index};\n"),
            )
        })
        .collect();
    extras.push((
        SOURCE.to_string(),
        "interface String { foo(): string; }\n".to_string(),
    ));
    let borrowed: Vec<(&str, &str)> = extras
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let fixture = Fixture::with_extra(PAGE, page, &borrowed);
    let snapshot = fixture.snapshot();
    let reads_before = snapshot.provider_reads();
    let parses_before = snapshot.query_stat(QueryKind::Parse).executions;
    let first = snapshot.builtin_augmentations();
    let parses_after = snapshot.query_stat(QueryKind::Parse).executions;
    let second = snapshot.builtin_augmentations();
    assert!(
        std::sync::Arc::ptr_eq(&first, &second),
        "the fact is built once per snapshot, not once per file"
    );
    assert!(first.is_complete(), "the fact was fully observed");
    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "the fact reads published inputs only"
    );
    assert_eq!(
        parses_after - parses_before,
        0,
        "a source script's interface is local, so no candidate is parsed"
    );
    let diagnostics = reports(&fixture, PAGE);
    assert_eq!(
        diagnostics.len(),
        1,
        "the pinned surface still reports: {diagnostics:?}"
    );
}

/// **Contract.** A **declaration-file** candidate is parsed once and closes its
/// names. The `.d.ets` script-level
/// `interface String` is a global, so `foo` is accepted while `zzz` reports,
/// and the fact's one build parses exactly the one candidate.
#[test]
fn a_declaration_file_candidate_is_parsed_once() {
    const AUG: &str = "/nm/project/entry/src/main/ets/aug.d.ets";
    let page = "const s = 'a';\nconst x = s.foo();\nconst y = s.zzz;\n";
    let mut extras: Vec<(String, String)> = (0..40)
        .map(|index| {
            (
                format!("/nm/project/entry/src/main/ets/plain{index}.ets"),
                format!("export const value{index} = {index};\n"),
            )
        })
        .collect();
    extras.push((
        AUG.to_string(),
        "interface String { foo(): string; }\n".to_string(),
    ));
    let borrowed: Vec<(&str, &str)> = extras
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let fixture = Fixture::with_extra(PAGE, page, &borrowed);
    let snapshot = fixture.snapshot();
    let parses_before = snapshot.query_stat(QueryKind::Parse).executions;
    let fact = snapshot.builtin_augmentations();
    let parses_after = snapshot.query_stat(QueryKind::Parse).executions;
    assert!(fact.is_complete());
    assert_eq!(
        parses_after - parses_before,
        1,
        "only the declaration-file candidate is parsed"
    );
    let diagnostics = reports(&fixture, PAGE);
    assert_eq!(
        diagnostics.len(),
        1,
        "the `.d.ets` augmentation closes `foo` only: {diagnostics:?}"
    );
    assert_eq!(
        diagnostics[0].message,
        "Property 'zzz' does not exist on type '\"a\"'."
    );
}

/// **Contract.** An **incomplete** fact fails every name closed (
/// residual coverage). A declaration file with a syntax error may have declared
/// a name the recovery tree dropped, so the fact is incomplete and no
/// primitive/`object` absence is published — the same path
/// `MAX_AUGMENTATION_FILES` and a truncated project load take. The reference
/// would still report `zzz` over the broken declaration file; this is the
/// documented conservative direction, not a pass.
#[test]
fn an_incomplete_augmentation_fact_fails_closed() {
    const BROKEN: &str = "/nm/project/entry/src/main/ets/aug.d.ets";
    let page = "const s = 'a';\nconst x = s.zzz;\nconst n = (1).length;\n";
    let fixture = Fixture::with_extra(
        PAGE,
        page,
        &[(BROKEN, "interface String { foo(): string\n")],
    );
    let snapshot = fixture.snapshot();
    let fact = snapshot.builtin_augmentations();
    assert!(
        !fact.is_complete(),
        "a parse-erroring declaration file may have dropped a declaration"
    );
    assert!(
        reports(&fixture, PAGE).is_empty(),
        "an incomplete fact suppresses every primitive/`object` absence"
    );
}

/// **Contract.** An **index signature** in a declaration file opens the
/// surface: the reference accepts any name, so no 2339 is
/// published. Measured with the pinned standardIndex oracle: `s.zzz` is
/// accepted over a `.d.ets` `interface String { [k: string]: number }`.
#[test]
fn a_dets_index_signature_opens_the_surface() {
    const AUG: &str = "/nm/project/entry/src/main/ets/aug.d.ets";
    let page = "const s = 'a';\nconst z = s.zzz;\n";
    let fixture = Fixture::with_extra(
        PAGE,
        page,
        &[(AUG, "interface String { [k: string]: number; }\n")],
    );
    assert!(
        reports(&fixture, PAGE).is_empty(),
        "an index signature adds an unbounded name set"
    );
}

/// **Contract.** An **`extends`** clause in a declaration file opens the
/// surface: this fact does not resolve heritage, so it fails
/// closed for the whole surface rather than guessing which base members it
/// adds. The standardIndex oracle accepts the inherited `bar` and still
/// reports `zzz`; the conservative `zzz` silence is the documented open-surface
/// direction, not a pass.
#[test]
fn a_dets_heritage_opens_the_surface() {
    const AUG: &str = "/nm/project/entry/src/main/ets/aug.d.ets";
    let page = "const s = 'a';\nconst b = s.bar;\nconst z = s.zzz;\n";
    let fixture = Fixture::with_extra(
        PAGE,
        page,
        &[(
            AUG,
            "interface Base { bar: number; }\ninterface String extends Base { foo(): string; }\n",
        )],
    );
    assert!(
        reports(&fixture, PAGE).is_empty(),
        "heritage opens the surface (the inherited `bar` is accepted)"
    );
}

/// **Contract.** An object literal inherits `Object.prototype`'s members, so a
/// name among them is never provably absent — the reference answers 2339=0 for
/// each — while `__proto__` (which the reference *does* report) and an ordinary
/// typo stay reportable.
#[test]
fn an_object_prototype_member_is_never_provably_absent() {
    for name in [
        "toString",
        "hasOwnProperty",
        "valueOf",
        "constructor",
        "toLocaleString",
        "isPrototypeOf",
        "propertyIsEnumerable",
    ] {
        let source = format!("const o = {{ a: 1 }};\no.{name};\n");
        assert!(
            reports(&Fixture::new(&source), PAGE).is_empty(),
            "{name} is inherited from Object.prototype and must stay silent: {source:?}"
        );
    }
    // The reference reports these, so they stay reportable.
    for name in ["__proto__", "__defineGetter__", "zzz"] {
        let source = format!("const o = {{ a: 1 }};\no.{name};\n");
        let diagnostics = reports(&Fixture::new(&source), PAGE);
        assert_eq!(
            diagnostics.len(),
            1,
            "{name} is reported by the reference: {source:?} {diagnostics:?}"
        );
    }
}

/// **Contract.** A spread (`...`) or computed (`[k]`) member leaves the named
/// properties a lower bound — the reference merges the spread source's own
/// properties in — so the literal is **open** and every name is silence rather
/// than a guess.
#[test]
fn an_open_literal_receiver_stays_silent() {
    for source in [
        "const x = { b: 1 };\nconst o = { ...x, a: 1 };\no.b;\n",
        "const x = { b: 1 };\nconst o = { ...x, a: 1 };\no.zzz;\n",
        "const o = { ...{ a: 1 } };\no.a;\n",
        "let k: string;\nconst o = { [k]: 1 };\no.zzz;\n",
    ] {
        assert!(
            reports(&Fixture::new(source), PAGE).is_empty(),
            "an open literal proves nothing absent: {source:?}"
        );
    }
    // A closed literal with the same named property still reports its typo.
    assert_eq!(
        reports(&Fixture::new("const o = { a: 1 };\no.zzz;\n"), PAGE).len(),
        1,
        "only the open literal is refused"
    );
}

/// **Contract.** The anchor reader is deliberately narrow: a computed
/// (`o['b']`) or quoted (`o."b"`) access has no name token to anchor on, and an
/// optional access chained below the first level is not lowered to a provable
/// receiver, so all are silence.
#[test]
fn computed_quoted_and_nested_optional_accesses_stay_silent() {
    for source in [
        "const o = { a: 1 };\no['b'];\n",
        "const o = { a: 1 };\nconst x = o.\"b\";\n",
        "const o = { a: { b: 1 } };\no?.a?.c;\n",
    ] {
        assert!(
            reports(&Fixture::new(source), PAGE).is_empty(),
            "an unanchorable access is silence: {source:?}"
        );
    }
}

/// **Contract.** A file that does not parse cleanly publishes nothing: a
/// recovered body is not a proof of a complete member set.
#[test]
fn a_recovered_file_stays_silent() {
    assert!(
        reports(
            &Fixture::new("function f( { const o = { a: 1 }; o.b; }\n"),
            PAGE
        )
        .is_empty(),
        "a file in recovery is silence"
    );
}

/// **Contract.** JavaScript mode has no type stage, so a member miss in a `.js`
/// file is silence (the same member in an `.ets` file reports).
#[test]
fn javascript_mode_stays_silent() {
    let source = "const o = { a: 1 };\no.b;\n";
    let fixture = Fixture::with_extra(JS_PAGE, source, &[]);
    assert!(
        reports(&fixture, JS_PAGE).is_empty(),
        "the type stage is gated off in JavaScript"
    );
    assert_eq!(
        reports(&Fixture::new(source), PAGE).len(),
        1,
        "the same source in ArkTS reports"
    );
}

// ------------------------------------------------ profiles, paths and result id

/// **Contract.** `semantic` and `full` report the same one record; the LSP
/// report and the check path name the same range; a repeat answers `Unchanged`.
#[test]
fn the_pipeline_profiles_the_check_path_and_the_result_id_agree() {
    let text = "const o = { a: 1 };\no.b;\n";
    let fixture = Fixture::new(text);
    let snapshot = fixture.snapshot();
    let uri = path_to_uri(Path::new(PAGE));
    let file_id = snapshot.file_id(&uri).expect("the page is interned");

    let semantic = check_diagnostics(&snapshot, file_id, CheckProfile::Semantic);
    let full = check_diagnostics(&snapshot, file_id, CheckProfile::Full);
    // The fixture's receiver is an untyped object literal, so the `full`
    // profile also publishes the restriction (6004) that `semantic`
    // stops before. The type-stage report is the one this contract is about.
    let full_type: Vec<Diagnostic> = full
        .iter()
        .filter(|diagnostic| diagnostic.code != DiagnosticCode::RestrictionUntypedObjectLiteral)
        .cloned()
        .collect();
    assert_eq!(
        semantic, full_type,
        "semantic and full agree on the type stage; full adds only the restriction"
    );

    let lsp = reports(&fixture, PAGE);
    let mine: Vec<&Diagnostic> = full
        .iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::TypePropertyDoesNotExist)
        .collect();
    assert_eq!(mine.len(), 1, "{full:?}");
    assert_eq!(lsp.len(), 1, "{lsp:?}");
    assert_eq!(
        lsp[0].range, mine[0].range,
        "the LSP and check ranges agree"
    );

    let (id, _) = document_diagnostics(&snapshot, &uri, None);
    let (repeat_id, repeat) = document_diagnostics(&snapshot, &uri, id.as_deref());
    assert!(repeat_id.is_none(), "the same report answers Unchanged");
    assert!(repeat.is_empty(), "Unchanged carries no items");
}

/// **Contract.** Two distinct misses are two records, sorted by position; an
/// identical-range duplicate would collapse but distinct accesses never do.
#[test]
fn distinct_misses_are_two_sorted_records() {
    let text = "const o = { a: 1 };\no.b;\no.a;\no.c;\n";
    let fixture = Fixture::new(text);
    let diagnostics = reports(&fixture, PAGE);
    assert_eq!(
        diagnostics.len(),
        2,
        "b and c, not the present a: {diagnostics:?}"
    );
    assert!(
        diagnostics[0].range.start() < diagnostics[1].range.start(),
        "stable order by position: {diagnostics:?}"
    );
}

// ------------------------------------------------------------- overlay lifecycle

/// **Contract.** `didOpen` reports, `didChange` to the fix silences it, a
/// further edit re-introduces it, and closing the overlay returns to the
/// published text — which reports — so the open overlay and the closed check
/// path agree.
#[test]
fn didopen_change_and_close_agree_with_the_published_text() {
    let broken = "const o = { a: 1 };\no.b;\n";
    let fixed = "const o = { a: 1 };\no.a;\n";
    let mut host = Fixture::new(broken).host;
    let uri = path_to_uri(Path::new(PAGE));
    let change = |text: &str| lsp_types::TextDocumentContentChangeEvent {
        range: None,
        range_length: None,
        text: text.to_string(),
    };

    assert_eq!(
        reports_on(&host.snapshot(), &uri).len(),
        1,
        "didOpen reports"
    );
    host.change(&uri, 2, &[change(fixed)])
        .expect("the overlay edit applies");
    assert!(
        reports_on(&host.snapshot(), &uri).is_empty(),
        "didChange to the fix is silent"
    );
    host.change(&uri, 3, &[change(broken)])
        .expect("the overlay edit applies");
    assert_eq!(
        reports_on(&host.snapshot(), &uri).len(),
        1,
        "the edit re-introduces the report"
    );
    assert!(host.close(&uri), "the page closes");
    let snapshot = host.snapshot();
    assert!(snapshot.document(&uri).is_none(), "the overlay is gone");
    // After the close the LSP report has no open document to project, so the
    // closed-file parity is asked through the check path, which reads the
    // published text (`hapx check`'s entry).
    let file_id = snapshot
        .file_id(&uri)
        .expect("the published file is interned");
    let closed = check_diagnostics(&snapshot, file_id, CheckProfile::Full);
    assert_eq!(
        closed
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::TypePropertyDoesNotExist)
            .count(),
        1,
        "the closed file's published text reports through the check path: {closed:?}"
    );
}

// ----------------------------------------------------------- consumer agreement

/// **Contract.** The consumers never offer a member the report calls absent: a
/// present member resolves (definition) and renames, completion lists it; an
/// absent member does not resolve and completion omits it.
#[test]
fn the_consumers_agree_with_the_verdict() {
    let present = "const o = { a: 1 };\no.a;\n";
    let fixture = Fixture::new(present);
    let snapshot = fixture.snapshot();
    let uri = path_to_uri(Path::new(PAGE));
    assert!(
        !definitions(&snapshot, &uri, position_of(present, "a", 1)).is_empty(),
        "the present member resolves"
    );
    let edit = rename(&snapshot, &uri, position_of(present, "a", 1), "renamed")
        .expect("the rename is safe")
        .expect("the present member renames");
    assert!(
        edit.changes.is_some_and(|changes| !changes.is_empty()),
        "the rename carries edits"
    );
    assert!(
        reports(&fixture, PAGE).is_empty(),
        "and the report is silent"
    );

    let broken = "const o = { a: 1 };\no.b;\n";
    let fixture = Fixture::new(broken);
    let snapshot = fixture.snapshot();
    let uri = path_to_uri(Path::new(PAGE));
    assert!(
        definitions(&snapshot, &uri, position_of(broken, "b", 0)).is_empty(),
        "the absent member does not resolve"
    );
    assert_eq!(reports(&fixture, PAGE).len(), 1, "and the report names it");

    let membership = "const o = { a: 1 };\nconst x = o.\n";
    let fixture = Fixture::new(membership);
    let snapshot = fixture.snapshot();
    let uri = path_to_uri(Path::new(PAGE));
    let labels: Vec<String> = completion(&snapshot, &uri, position_after(membership, ".", 0))
        .into_iter()
        .map(|item| item.label)
        .collect();
    assert!(
        labels.iter().any(|label| label == "a"),
        "a is offered: {labels:?}"
    );
    assert!(
        !labels.iter().any(|label| label == "b"),
        "b is not: {labels:?}"
    );
}

/// **Contract.** The rule is pure over the frozen snapshot: answering the
/// question performs no provider read (roadmap `R1-NO-QUERY-IO`).
#[test]
fn answering_the_question_reads_no_provider() {
    let fixture = Fixture::new("const o = { a: 1 };\no.b;\n");
    let snapshot = fixture.snapshot();
    let uri = path_to_uri(Path::new(PAGE));
    let before = fixture.io.log().len();
    let diagnostics = internal_diagnostics(&snapshot, &uri);
    assert_eq!(
        fixture.io.log().len(),
        before,
        "the report reads no provider"
    );
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::TypePropertyDoesNotExist)
            .count(),
        1
    );
}

// ------------------------------------------------------- oracle batch (D3)

/// The committed checker oracle: the case manifest and its blessed reference
/// results.
const ORACLE_CASES: &str = include_str!("../reference/types/type_cases.json");
const ORACLE_BASELINE: &str = include_str!("../reference/types/type_baseline.json");

/// Every `object`-category oracle case as `(id, source, reference emits 2339)`.
///
/// An object literal is the rule's one reporting shape, so its `object` family
/// is where a false positive would surface; the reference polarity is read from
/// the blessed baseline rather than the case's coarse `expectation`, because a
/// negative case may be negative for a *different* code (2322, 2540, …) and the
/// 2339 measure must not mistake that for the rule firing.
fn object_oracle_cases() -> Vec<(String, String, bool)> {
    let manifest: serde_json::Value = serde_json::from_str(ORACLE_CASES).expect("type_cases.json");
    let baseline: serde_json::Value =
        serde_json::from_str(ORACLE_BASELINE).expect("type_baseline.json");
    let reference: std::collections::BTreeMap<String, bool> = baseline["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|result| {
            let id = result["id"].as_str().expect("id").to_string();
            let reports = result["semanticDiagnostics"]
                .as_array()
                .expect("semanticDiagnostics")
                .iter()
                .any(|diagnostic| diagnostic["code"].as_u64() == Some(2339));
            (id, reports)
        })
        .collect();
    manifest["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .filter(|case| case["category"].as_str() == Some("object"))
        .map(|case| {
            let id = case["id"].as_str().expect("id").to_string();
            let source = case["source"].as_str().expect("source").to_string();
            let reports = *reference
                .get(&id)
                .unwrap_or_else(|| panic!("oracle case {id} has no blessed reference result"));
            (id, source, reports)
        })
        .collect()
}

/// **D3.** The oracle's `object` family is the rule's own reporting surface, so
/// replay every case through the real report pipeline and compare the **presence
/// of TS 2339** with the blessed reference — a false positive or a false
/// negative is counted rather than hidden behind one hand-built fixture. The
/// reference answers 2339 for exactly five of them (the literal hit/miss trio,
/// the prototype lookalike, and the interface-member typo); the engine must
/// reproduce the proven literals and may stay silent only on the two receivers
/// this slice deliberately does not model, named here with the reason rather
/// than left implicit.
#[test]
fn the_object_oracle_cases_measure_the_reporting_surface() {
    let mut agree = BTreeSet::new();
    let mut false_positives = BTreeSet::new();
    let mut false_negatives = BTreeSet::new();
    let cases = object_oracle_cases();
    for (id, source, reference_reports_2339) in &cases {
        let fixture = Fixture::new(source);
        let engine_reports_2339 = !reports(&fixture, PAGE).is_empty();
        match (engine_reports_2339, reference_reports_2339) {
            (true, true) | (false, false) => {
                agree.insert(id.clone());
            }
            (true, false) => {
                false_positives.insert(id.clone());
            }
            (false, true) => {
                false_negatives.insert(id.clone());
            }
        }
    }

    // The two honest misses: a named interface receiver (no nominal environment
    // reaches this type stage) and an **open** literal whose spread source this
    // slice does not read. Both are registered follow-up work, not the rule's
    // reporting surface.
    let expected_false_negatives: BTreeSet<String> =
        ["obj-unknown-prop-read", "obj-spread-member-missing"]
            .into_iter()
            .map(str::to_string)
            .collect();
    assert_eq!(
        false_negatives, expected_false_negatives,
        "the engine's honest misses on the object family changed"
    );
    assert!(
        false_positives.is_empty(),
        "the rule must never misreport an object literal: {false_positives:?}"
    );
    assert_eq!(
        agree.len(),
        cases.len() - expected_false_negatives.len(),
        "every other object case agrees with the reference: agree={agree:?}"
    );
}
