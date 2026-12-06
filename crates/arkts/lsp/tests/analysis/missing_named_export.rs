//! **a local relative module's missing named export is an error**
//! (TS 2305 semantics, code 4007), from the shared check pipeline the LSP and
//! `hapx check` both consume.
//!
//! # The defect
//!
//! ```text
//! // util.ets
//! export const present: number = 1;
//!
//! // Index.ets
//! import { absent } from './util';
//! ```
//!
//! The real ArkTS/Hvigor compile fails with
//! `Module '"./util"' has no exported member 'absent'.`; the shared pipeline
//! exited clean with only the unused-binding warning. The differential
//! oracle recorded this as the `import-missing-named-export` false negative.
//!
//! # What this file pins
//!
//! * the repro's one error, its exact TS 2305 message and its anchor on the
//!   **imported-name** token (not the local alias, not the clause, not the
//!   module string);
//! * the negative control: a published named export, a default import, a
//!   namespace import, a valid `export *` chain, a type-only import and a
//!   local declaration-list export are all silent;
//! * the same rule for a named **re-export** (`export { absent } from './m'`);
//! * distinct codes for a missing module (4001/4002) and a missing member
//!   (4007), and no 4007 when the module itself did not resolve;
//! * the fail-closed surfaces: a target with a syntax error, an `export *` to
//!   an unresolved module, a re-export cycle, and an ambiguous relative ladder
//!   (`./x` beside `x.ets` and `x.ts`) all answer no 4007;
//! * the stage profile: `semantic` and `full` carry the rule, `syntax` does
//!   not (the resolution stage is their boundary);
//! * the LSP projection and the `hapx check` pipeline consume the same report
//!   (same code, severity, range and message), and two queries on one snapshot
//!   are identical with no provider read.
//!
//! The fixture is a hermetic memory loader: project files are published by
//! `preload_project`, the page is an open document, and no query reads the
//! filesystem.

use std::path::Path;
use std::sync::Arc;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::diagnostics::{internal_diagnostics, to_lsp_diagnostic};
use arkts_lsp::project::manifest::SdkVersions;
use arkts_lsp::text::{TextRange, path_to_uri};
use arkts_lsp_test_support::snapshot::{document_for, host_with, single_module_project};

const ROOT: &str = "/missing-export/project";
const ETS_ROOT: &str = "/missing-export/project/entry/src/main/ets";
const PAGE: &str = "/missing-export/project/entry/src/main/ets/pages/Index.ets";
const UTIL: &str = "/missing-export/project/entry/src/main/ets/pages/util.ets";
const BASE: &str = "/missing-export/project/entry/src/main/ets/pages/base.ets";

/// The repro's importer. `absent` is read, so a TS 6133 warning cannot be the
/// only report; every positive assertion filters 4007 explicitly.
const BAD_PAGE: &str = "import { absent } from './util';\nexport const use = absent;\n";
/// A clean importer using a published name.
const GOOD_PAGE: &str = "import { present } from './util';\nexport const use = present;\n";

fn project() -> Arc<arkts_lsp::project::model::ProjectModel> {
    single_module_project(
        Path::new(ROOT),
        Path::new(ETS_ROOT),
        &[],
        SdkVersions::default(),
        "missing-named-export",
    )
}

/// One hermetic host: the named files are the published "disk", the page is an
/// open document, and `preload_project` publishes the target modules.
struct Fixture {
    host: AnalysisHost,
}

impl Fixture {
    fn new(files: &[(&str, &str)], page: &str) -> Fixture {
        let io = Arc::new(MemLoaderIo::new());
        for (path, text) in files {
            io.add_file(*path, (*text).to_string());
        }
        let mut host = host_with(project(), io);
        host.open(document_for(PAGE, page));
        host.preload_project();
        Fixture { host }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }

    fn page_id(&self, snapshot: &AnalysisSnapshot) -> arkts_lsp::base_db::FileId {
        snapshot
            .file_id_for_path(Path::new(PAGE))
            .expect("the open page is in the snapshot table")
    }

    /// The `full` pipeline's report for the open page.
    fn diagnostics(&self) -> Vec<Diagnostic> {
        let snapshot = self.snapshot();
        let page = self.page_id(&snapshot);
        check_diagnostics(&snapshot, page, CheckProfile::Full)
    }
}

/// The 4007 reports, the only ones this file's claims are about.
fn missing_exports(diagnostics: &[Diagnostic]) -> Vec<&Diagnostic> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::ResolutionMissingNamedExport)
        .collect()
}

fn diagnostic_codes(diagnostics: &[Diagnostic]) -> Vec<u32> {
    diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.number())
        .collect()
}

/// One fail-closed fixture: a label, the published files, and the importer.
type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str);

/// The byte span of the `nth` (0-based) whole-word `needle` in `text`.
fn span_of(text: &str, needle: &str, nth: usize) -> TextRange {
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$';
    let bytes = text.as_bytes();
    let mut search = 0usize;
    let mut found = None;
    for _ in 0..=nth {
        let at = loop {
            let at = text[search..].find(needle).expect("needle present") + search;
            let end = at + needle.len();
            let left = at == 0 || !is_word(bytes[at - 1]);
            let right = end == bytes.len() || !is_word(bytes[end]);
            if left && right {
                break at;
            }
            search = at + 1;
        };
        found = Some(at);
        search = at + needle.len();
    }
    let at = found.expect("tracked");
    TextRange::new((at as u32).into(), ((at + needle.len()) as u32).into())
}

// ---------------------------------------------------------------- positive

/// The issue's repro: one error, TS 2305's message, anchored on `absent`'s
/// imported-name token.
#[test]
fn the_repro_reports_the_reference_message_on_the_imported_name() {
    let fixture = Fixture::new(&[(UTIL, "export const present: number = 1;\n")], BAD_PAGE);
    let diagnostics = fixture.diagnostics();
    let missing = missing_exports(&diagnostics);
    assert_eq!(missing.len(), 1, "{:#?}", diagnostic_codes(&diagnostics));
    let diagnostic = missing[0];
    assert_eq!(
        diagnostic.code,
        DiagnosticCode::ResolutionMissingNamedExport,
        "the rule's stable code"
    );
    assert_eq!(diagnostic.code.number(), 4007);
    assert_eq!(diagnostic.severity, Severity::Error);
    assert_eq!(
        diagnostic.range,
        span_of(BAD_PAGE, "absent", 0),
        "the anchor is the ImportSpecifier's imported name"
    );
    assert_eq!(
        diagnostic.message,
        "Module '\"./util\"' has no exported member 'absent'."
    );
}

/// An aliased import reports the **imported** name, not the local alias.
#[test]
fn an_aliased_import_anchors_the_imported_name_not_the_alias() {
    let page = "import { absent as local } from './util';\nexport const use = local;\n";
    let fixture = Fixture::new(&[(UTIL, "export const present: number = 1;\n")], page);
    let diagnostics = fixture.diagnostics();
    let missing = missing_exports(&diagnostics);
    assert_eq!(missing.len(), 1, "{:#?}", diagnostic_codes(&diagnostics));
    assert_eq!(missing[0].range, span_of(page, "absent", 0));
    assert_eq!(
        missing[0].message,
        "Module '\"./util\"' has no exported member 'absent'."
    );
    assert_ne!(missing[0].range, span_of(page, "local", 0));
}

/// The negative control: a name the module publishes is silent.
#[test]
fn a_published_named_export_is_silent() {
    let fixture = Fixture::new(&[(UTIL, "export const present: number = 1;\n")], GOOD_PAGE);
    let diagnostics = fixture.diagnostics();
    assert!(
        missing_exports(&diagnostics).is_empty(),
        "a legal local import must keep the negative control clean: {:#?}",
        diagnostic_codes(&diagnostics)
    );
}

/// The same rule covers a named **re-export** from a local module, with the
/// same message and the re-export's imported-name anchor.
#[test]
fn a_named_reexport_of_a_local_module_is_checked() {
    let page = "export { absent as present } from './util';\n";
    let fixture = Fixture::new(&[(UTIL, "export const present: number = 1;\n")], page);
    let diagnostics = fixture.diagnostics();
    let missing = missing_exports(&diagnostics);
    assert_eq!(missing.len(), 1, "{:#?}", diagnostic_codes(&diagnostics));
    assert_eq!(missing[0].range, span_of(page, "absent", 0));
    assert_eq!(
        missing[0].message,
        "Module '\"./util\"' has no exported member 'absent'."
    );
}

/// A valid re-export is silent.
#[test]
fn a_published_named_reexport_is_silent() {
    let page = "export { present } from './util';\n";
    let fixture = Fixture::new(&[(UTIL, "export const present: number = 1;\n")], page);
    assert!(
        missing_exports(&fixture.diagnostics()).is_empty(),
        "{:#?}",
        diagnostic_codes(&fixture.diagnostics())
    );
}

// ---------------------------------------------------------------- boundaries

/// Default and namespace imports name no member: they never receive 4007, even
/// when the target publishes no default and no member of the namespace.
#[test]
fn default_and_namespace_imports_are_not_member_accusations() {
    for (label, page) in [
        (
            "default import with no default export",
            "import missing from './util';\nexport const use = missing;\n",
        ),
        (
            "namespace import with no such member",
            "import * as ns from './util';\nexport const use = ns.absent;\n",
        ),
    ] {
        let fixture = Fixture::new(&[(UTIL, "export const present: number = 1;\n")], page);
        let diagnostics = fixture.diagnostics();
        assert!(
            missing_exports(&diagnostics).is_empty(),
            "{label}: {:#?}",
            diagnostic_codes(&diagnostics)
        );
    }
}

/// A valid type-only import and a type-only missing import: the former is
/// silent, the latter is the same missing-member error (the rule asks whether
/// the target **publishes** the name, not which meaning it publishes).
#[test]
fn type_only_imports_keep_their_presence_semantics() {
    let fixture = Fixture::new(
        &[(UTIL, "export type Present = number;\n")],
        "import type { Present } from './util';\nexport let value: Present | undefined;\n",
    );
    assert!(
        missing_exports(&fixture.diagnostics()).is_empty(),
        "a published type-only name is present"
    );

    let page = "import type { Absent } from './util';\nexport let value: Absent | undefined;\n";
    let fixture = Fixture::new(&[(UTIL, "export type Present = number;\n")], page);
    let diagnostics = fixture.diagnostics();
    let missing = missing_exports(&diagnostics);
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].range, span_of(page, "Absent", 0));
}

/// A relative directory import resolves its `index.ets`, and the rule reads
/// that module's surface.
#[test]
fn an_index_target_is_checked_through_its_entry() {
    let index = "/missing-export/project/entry/src/main/ets/pages/dir/index.ets";
    let page = "import { absent } from './dir';\nexport const use = absent;\n";
    let fixture = Fixture::new(&[(index, "export const present: number = 1;\n")], page);
    let diagnostics = fixture.diagnostics();
    let missing = missing_exports(&diagnostics);
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].range, span_of(page, "absent", 0));
}

/// A JSON target is not an ArkTS module and is out of the rule's scope; the
/// resolution stage may still explain the import, but no 4007 is invented.
#[test]
fn a_json_target_never_receives_a_member_error() {
    let data = "/missing-export/project/entry/src/main/ets/pages/data.json";
    let page = "import { absent } from './data.json';\nexport const use = absent;\n";
    let fixture = Fixture::new(&[(data, "{\"present\": 1}\n")], page);
    assert!(missing_exports(&fixture.diagnostics()).is_empty());
}

/// A missing module keeps its own resolution code; the missing-member rule is
/// silent because the module itself did not resolve.
#[test]
fn a_missing_module_and_a_missing_member_are_distinct_codes() {
    let page = "import { absent } from './nope';\nexport const use = absent;\n";
    let fixture = Fixture::new(&[], page);
    let diagnostics = fixture.diagnostics();
    assert!(
        diagnostic_codes(&diagnostics).contains(&4002),
        "the missing module is the resolution stage's 4002: {:#?}",
        diagnostic_codes(&diagnostics)
    );
    assert!(
        missing_exports(&diagnostics).is_empty(),
        "a module that did not resolve must not also be a missing member"
    );
}

/// A bare package specifier is outside this rule; the import may be resolved or
/// reported by its own dependency rules, but no 4007 is created here.
#[test]
fn a_package_import_is_out_of_scope() {
    let page = "import { absent } from 'pkg';\nexport const use = absent;\n";
    let fixture = Fixture::new(&[], page);
    assert!(missing_exports(&fixture.diagnostics()).is_empty());
}

/// An `export *` chain publishes names it reaches; a name absent from every
/// reachable module is reported, and a name one hop publishes is silent.
#[test]
fn export_star_chains_publish_and_are_not_guessed() {
    let page = "import { present } from './util';\nexport const use = present;\n";
    let fixture = Fixture::new(
        &[
            (UTIL, "export * from './base';\n"),
            (BASE, "export const present: number = 1;\n"),
        ],
        page,
    );
    assert!(missing_exports(&fixture.diagnostics()).is_empty());

    let bad = "import { absent } from './util';\nexport const use = absent;\n";
    let fixture = Fixture::new(
        &[
            (UTIL, "export * from './base';\n"),
            (BASE, "export const present: number = 1;\n"),
        ],
        bad,
    );
    assert_eq!(missing_exports(&fixture.diagnostics()).len(), 1);
}

/// Every unproven surface fails closed: a target with a syntax error, an
/// unresolved `export *` hop, a re-export cycle, and a relative ladder that
/// established two candidates.
#[test]
fn unproven_export_surfaces_are_silent() {
    let cases: [Case<'_>; 6] = [
        (
            "target syntax error",
            &[(UTIL, "export const present: number = ;\n")],
            "import { absent } from './util';\nexport const use = absent;\n",
        ),
        (
            "unresolved export star",
            &[(UTIL, "export * from './nope';\n")],
            "import { absent } from './util';\nexport const use = absent;\n",
        ),
        (
            "re-export cycle",
            &[
                (UTIL, "export * from './base';\n"),
                (BASE, "export * from './util';\n"),
            ],
            "import { absent } from './util';\nexport const use = absent;\n",
        ),
        (
            "ambiguous relative candidates",
            &[
                (UTIL, "export const present: number = 1;\n"),
                (
                    "/missing-export/project/entry/src/main/ets/pages/util.ts",
                    "export const present: number = 1;\n",
                ),
            ],
            "import { absent } from './util';\nexport const use = absent;\n",
        ),
        (
            "CommonJS export assignment",
            &[(UTIL, "const present: number = 1;\nexport = present;\n")],
            "import { absent } from './util';\nexport const use = absent;\n",
        ),
        (
            "JavaScript target",
            &[(
                "/missing-export/project/entry/src/main/ets/pages/util.js",
                "export const present = 1;\n",
            )],
            "import { absent } from './util.js';\nexport const use = absent;\n",
        ),
    ];
    for (label, files, page) in cases {
        let fixture = Fixture::new(files, page);
        let diagnostics = fixture.diagnostics();
        assert!(
            missing_exports(&diagnostics).is_empty(),
            "{label} must fail closed: {:#?}",
            diagnostic_codes(&diagnostics)
        );
    }
}

/// A local declaration-list export (`export { present }`) publishes the name.
/// The rule reads the target's export table, not the spelling of the export
/// declaration, so the import is silent even though the target's own local
/// reference is a separate rule's concern.
#[test]
fn a_local_declaration_list_export_publishes_the_name() {
    let fixture = Fixture::new(
        &[(UTIL, "const present: number = 1;\nexport { present };\n")],
        GOOD_PAGE,
    );
    assert!(missing_exports(&fixture.diagnostics()).is_empty());
}

// ---------------------------------------------------------------- pipeline

/// The rule is a resolution-stage rule: `semantic` and `full` carry it,
/// `syntax` does not.
#[test]
fn the_rule_follows_the_resolution_stage_profile_gate() {
    let fixture = Fixture::new(&[(UTIL, "export const present: number = 1;\n")], BAD_PAGE);
    let snapshot = fixture.snapshot();
    let page = fixture.page_id(&snapshot);
    assert!(
        missing_exports(&check_diagnostics(
            &snapshot,
            page,
            CheckProfile::SyntaxOnly
        ))
        .is_empty(),
        "the syntax stage has no resolution"
    );
    assert_eq!(
        missing_exports(&check_diagnostics(&snapshot, page, CheckProfile::Semantic)).len(),
        1
    );
    assert_eq!(
        missing_exports(&check_diagnostics(&snapshot, page, CheckProfile::Full)).len(),
        1
    );
}

/// The LSP publication edge projects the pipeline's one report: same code,
/// severity, byte range and message, mapped to the document's UTF-16 range.
#[test]
fn the_lsp_projection_consumes_the_same_report() {
    let fixture = Fixture::new(&[(UTIL, "export const present: number = 1;\n")], BAD_PAGE);
    let snapshot = fixture.snapshot();
    let page = fixture.page_id(&snapshot);
    let pipeline = check_diagnostics(&snapshot, page, CheckProfile::Full);
    let lsp = internal_diagnostics(&snapshot, &path_to_uri(Path::new(PAGE)));
    let pipeline_missing = missing_exports(&pipeline);
    let lsp_missing: Vec<_> = lsp
        .iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::ResolutionMissingNamedExport)
        .collect();
    assert_eq!(pipeline_missing.len(), 1);
    assert_eq!(lsp_missing.len(), 1);
    assert_eq!(
        (
            lsp_missing[0].code,
            lsp_missing[0].severity,
            lsp_missing[0].range,
            &lsp_missing[0].message
        ),
        (
            pipeline_missing[0].code,
            pipeline_missing[0].severity,
            pipeline_missing[0].range,
            &pipeline_missing[0].message
        )
    );

    let document = snapshot
        .document_by_id(page)
        .expect("the open page has a document");
    let projected = to_lsp_diagnostic(document, lsp_missing[0]);
    assert_eq!(projected.range.start.line, 0);
    assert_eq!(projected.range.start.character, 9);
    assert_eq!(projected.range.end.character, 15);
    assert_eq!(
        projected.code,
        Some(lsp_types::NumberOrString::Number(4007))
    );
}

/// Repeated queries on one snapshot answer identically and perform no provider
/// read: the rule consumes the frozen inputs the load already published.
#[test]
fn the_query_is_repeatable_and_reads_no_provider() {
    let fixture = Fixture::new(&[(UTIL, "export const present: number = 1;\n")], BAD_PAGE);
    let snapshot = fixture.snapshot();
    let page = fixture.page_id(&snapshot);
    let before = snapshot.provider_reads();
    let first = check_diagnostics(&snapshot, page, CheckProfile::Full);
    let second = check_diagnostics(&snapshot, page, CheckProfile::Full);
    assert_eq!(
        diagnostic_codes(&first),
        diagnostic_codes(&second),
        "one snapshot, one answer"
    );
    assert_eq!(
        snapshot.provider_reads(),
        before,
        "the rule must not turn a query into an unbudgeted read"
    );
}
