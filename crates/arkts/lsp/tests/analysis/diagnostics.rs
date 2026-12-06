//! Hermetic unit tests for the diagnostic pipeline (design §8.1, §13).
//!
//! No golden loops: `tests/fixtures/diagnostics` projects are copied into
//! tempdirs, discovered with [`ProjectModel::discover_with_error`], opened in
//! an [`AnalysisHost`] with `SdkModel::empty()`, and asserted on internal
//! diagnostics (codes, not paths/messages, so runs are path-independent).
//!
//! Pipeline coverage per fixture group: lexical (1xxx), syntax (2xxx),
//! binder (3xxx), resolution (4xxx), ArkTS restrictions (6xxx), ArkUI (7xxx);
//! a `mixed` fixture combines stages. The end-to-end fixture tests parse
//! documents and therefore fail until the `syntax` backend lands (the parse
//! entry point is currently another agent's `todo!()`); stage-level tests in
//! the crate's `features::diagnostics` module cover the pure mappings.
//!
//! Fixture discovery and copying come from the shared `arkts-lsp-test-support`
//! harness, so this binary carries no local copy of the walker.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::features::diagnostics::stages;
use arkts_lsp::features::diagnostics::to_lsp_diagnostic;
use arkts_lsp::project::manifest::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::lex;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::fixtures::{copy_dir, fixture_root_in, load_cases_in};
use serde::Deserialize;

// ---------------------------------------------------------------------------
// Fixture metadata (`case.json`); strict JSON per design §7.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct Case {
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    entry: Option<String>,
    request: String,
}

// ---------------------------------------------------------------------------
// Fixture helpers
// ---------------------------------------------------------------------------

/// `tests/fixtures/diagnostics`, resolved against this crate's manifest dir.
fn fixture_root() -> PathBuf {
    fixture_root_in(env!("CARGO_MANIFEST_DIR"), "diagnostics")
}

/// All fixture case dirs, sorted by name.
fn load_cases() -> Vec<PathBuf> {
    load_cases_in(&fixture_root())
}

/// Copy `project/` of the named fixture into a fresh tempdir, discover the
/// project, open the entry document, and return
/// `(tempdir, snapshot, entry_uri)`.
fn run_fixture(name: &str) -> (tempfile::TempDir, AnalysisSnapshot, String) {
    let case_dir = fixture_root().join(name);
    assert!(
        case_dir.is_dir(),
        "fixture `{name}` missing at {}",
        case_dir.display()
    );
    let temp = tempfile::tempdir().expect("tempdir");
    copy_dir(&case_dir.join("project"), temp.path());

    let project = Arc::new(
        ProjectModel::discover_with_error(temp.path()).unwrap_or_else(|err| {
            panic!("fixture `{name}` failed discovery: {err:#}");
        }),
    );
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    let entry = Path::new("entry/src/main/ets/pages/Index.ets");
    let path = temp.path().join(entry);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("fixture `{name}` entry unreadable: {err}"));
    let uri = path_to_uri(&path);
    host.open(Document::from_path(uri.clone(), &path, 1, text));
    (temp, host.snapshot(), uri)
}

// divergence: the signature differs from arkts_lsp_test_support::answers::codes (arity or return type).
fn codes(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<DiagnosticCode> {
    internal_diagnostics(snapshot, uri)
        .into_iter()
        .map(|diagnostic| diagnostic.code)
        .collect()
}

// ---------------------------------------------------------------------------
// Fixture corpus assertions
// ---------------------------------------------------------------------------

/// Fixture -> codes that the diagnostics must contain. Kept in one table so
/// additions to the corpus require an assertion (see
/// `every_fixture_directory_is_asserted`).
const EXPECTED: &[(&str, &[DiagnosticCode])] = &[
    (
        "lex-invalid-character",
        &[DiagnosticCode::LexInvalidCharacter],
    ),
    (
        "lex-unterminated-string",
        &[DiagnosticCode::LexUnterminatedString],
    ),
    (
        "lex-unterminated-template",
        &[DiagnosticCode::LexUnterminatedTemplate],
    ),
    (
        "lex-invalid-number",
        &[DiagnosticCode::LexBigIntMustBeInteger],
    ),
    (
        "lex-unterminated-comment",
        &[DiagnosticCode::LexUnterminatedComment],
    ),
    // `const a = 1 const b = 2`: DevEco anchors the missing declarator
    // separator on `const` (TS 1005, oracle probe) instead of a zero-width
    // missing-`;` report.
    (
        "syntax-missing-semicolon",
        &[DiagnosticCode::LexCommaExpected],
    ),
    ("syntax-missing-brace", &[DiagnosticCode::LexCommaExpected]),
    // `function f( { … }`: DevEco recovers the unclosed parameter list with
    // the continue-the-list shape — ':'-expected inside the pattern run and
    // "')' expected." zero-width at end of file, all TS 1005 (oracle probe)
    // — instead of the previous missing-closing-delimiter report.
    (
        "syntax-missing-paren",
        &[
            DiagnosticCode::LexCommaExpected,
            DiagnosticCode::LexCommaExpected,
            DiagnosticCode::LexCommaExpected,
        ],
    ),
    (
        "syntax-malformed-import",
        &[DiagnosticCode::SyntaxMalformedImport],
    ),
    (
        "syntax-malformed-export",
        &[DiagnosticCode::SyntaxMalformedExport],
    ),
    (
        "syntax-unexpected-eof",
        &[DiagnosticCode::SyntaxUnexpectedEof],
    ),
    (
        "syntax-unexpected-token",
        &[DiagnosticCode::SyntaxVariableDeclarationExpected],
    ),
    (
        "binder-duplicate-const",
        &[DiagnosticCode::DeclarationDuplicateName],
    ),
    (
        "binder-duplicate-function",
        &[DiagnosticCode::DeclarationDuplicateName],
    ),
    (
        "binder-duplicate-class",
        &[DiagnosticCode::DeclarationDuplicateName],
    ),
    // Type-body (interface / type literal) member duplicates: the reference
    // reports TS 2300 on both member names plus TS 2717 on the later one
    // (`type_members` module docs carry the probe records). The class/struct
    // path above keeps its historical code.
    (
        "type-member-duplicate-prop",
        &[
            DiagnosticCode::DeclarationDuplicateTypeMember,
            DiagnosticCode::DeclarationDuplicateTypeMember,
            DiagnosticCode::TypeSubsequentPropertyMismatch,
        ],
    ),
    (
        "binder-duplicate-namespace",
        &[DiagnosticCode::DeclarationDuplicateName],
    ),
    (
        "resolution-relative-missing",
        &[DiagnosticCode::ResolutionFileNotFound],
    ),
    (
        "resolution-module-missing",
        &[DiagnosticCode::ResolutionModuleNotFound],
    ),
    (
        "resolution-side-effect-missing",
        &[DiagnosticCode::ResolutionFileNotFound],
    ),
    (
        "resolution-escape",
        &[DiagnosticCode::ResolutionModuleNotFound],
    ),
    (
        "restriction-any-annotation",
        &[DiagnosticCode::RestrictionExplicitAny],
    ),
    (
        "restriction-unknown-annotation",
        &[DiagnosticCode::RestrictionUnknownType],
    ),
    (
        "restriction-any-generic",
        &[DiagnosticCode::RestrictionExplicitAny],
    ),
    (
        "restriction-union-any",
        &[DiagnosticCode::RestrictionExplicitAny],
    ),
    (
        "restriction-inferred-any-unknown",
        &[
            DiagnosticCode::RestrictionExplicitAny,
            DiagnosticCode::RestrictionUnknownType,
        ],
    ),
    (
        "arkui-component-missing-build",
        &[DiagnosticCode::ArkUiStructMissingBuild],
    ),
    (
        "arkui-entry-outside-component",
        &[DiagnosticCode::ArkUiMainStructMissingDecorators],
    ),
    (
        "mixed-multi-stage",
        &[
            DiagnosticCode::DeclarationDuplicateName,
            DiagnosticCode::ResolutionFileNotFound,
            DiagnosticCode::RestrictionExplicitAny,
            DiagnosticCode::ArkUiStructMissingBuild,
            DiagnosticCode::ArkUiMainStructMissingDecorators,
        ],
    ),
];

/// Fixtures that must produce *no* diagnostics at all.
const CLEAN: &[&str] = &[
    "binder-clean-file",
    "resolution-ok-relative",
    "resolution-ok-builtin",
    "restriction-safe-comments-strings",
    "arkui-component-with-build-ok",
    "arkui-entry-component-ok",
    "empty-file",
    // a semicolon-less declarator whose initializer is complete at
    // the end of the line must end there. The entry is the three real shapes
    // the checker flagged on `sample-project` (a call,
    // a `return` and an `await` follow their declarations) plus the `if`
    // neighbour. The reference parser is silent for all of them and hvigor's
    // `CompileArkTS` accepts them, so the fixture is clean only while the
    // declaration list keeps its automatic-semicolon-insertion terminator.
    "syntax-declaration-asi",
];

#[test]
fn at_least_30_diagnostics_fixtures_exist() {
    let cases = load_cases();
    assert!(
        cases.len() >= 30,
        "fixture corpus too small: {} (need >= 30)",
        cases.len()
    );
}

#[test]
fn every_fixture_directory_is_asserted() {
    let expected_names: Vec<&str> = EXPECTED
        .iter()
        .map(|(name, _)| *name)
        .chain(CLEAN.iter().copied())
        .chain(PRELOADED.iter().copied())
        .collect();
    let cases = load_cases();
    assert_eq!(
        expected_names.len(),
        cases.len(),
        "assertion table and corpus disagree in size"
    );
    for case in &cases {
        let name = case
            .file_name()
            .and_then(|name| name.to_str())
            .expect("utf-8 fixture name");
        assert!(
            expected_names.contains(&name),
            "fixture `{name}` has no assertion; add it to EXPECTED or CLEAN"
        );
    }
}

/// Every fixture: `case.json` parses, `project/` discovers cleanly, the
/// entry file exists, and no `expected.json` is committed (these fixtures use
/// direct assertions).
#[test]
fn fixture_projects_discover_and_open_cleanly() {
    for case in load_cases() {
        let name = case
            .file_name()
            .and_then(|name| name.to_str())
            .expect("utf-8 fixture name");
        assert!(
            !case.join("expected.json").exists(),
            "fixture `{name}` must not commit expected.json"
        );
        let case_meta: Case = serde_json::from_str(
            &std::fs::read_to_string(case.join("case.json"))
                .unwrap_or_else(|err| panic!("fixture `{name}` case.json unreadable: {err}")),
        )
        .unwrap_or_else(|err| panic!("fixture `{name}` bad case.json: {err}"));
        assert_eq!(case_meta.request, "diagnostics");
        assert!(
            !case_meta.tags.is_empty(),
            "fixture `{name}` must declare at least one tag"
        );
        assert_eq!(
            case_meta.entry.as_deref(),
            Some("entry/src/main/ets/pages/Index.ets")
        );
        // Discovery + open exercise the full intended path; the tempdir must
        // outlive the snapshot (it does: the tuple owns it).
        let (_temp, _snapshot, uri) = run_fixture(name);
        assert!(uri.ends_with("entry/src/main/ets/pages/Index.ets"));
    }
}

#[test]
fn fixture_diagnostics_contain_expected_codes() {
    for (name, expected) in EXPECTED {
        let (_temp, snapshot, uri) = run_fixture(name);
        let found = codes(&snapshot, &uri);
        for code in *expected {
            assert!(
                found.contains(code),
                "fixture `{name}`: expected {code:?} but codes were {found:?}"
            );
        }
    }
}

#[test]
fn clean_fixtures_have_no_diagnostics() {
    for name in CLEAN {
        let (_temp, snapshot, uri) = run_fixture(name);
        let found = codes(&snapshot, &uri);
        assert!(
            found.is_empty(),
            "clean fixture `{name}` produced diagnostics: {found:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// `strictMode.caseSensitiveCheck` over a **preloaded** project
// ---------------------------------------------------------------------------

/// The fixtures whose diagnostic depends on the project's own
/// `strictMode.caseSensitiveCheck`, and therefore on a host that has actually
/// loaded the project.
///
/// They are kept out of [`EXPECTED`] and [`CLEAN`] on purpose: those tables are
/// answered over a snapshot whose inputs no load has published, so the
/// `build-profile.json5` the resolver must read simply is not there yet — and a
/// manifest nobody published is exactly the "flag off" state, not a failure.
/// Loading the project first is what makes the manifest an input. Their codes
/// are asserted by the two dedicated tests below, which preload the project.
const PRELOADED: &[&str] = &[
    // The sample's shape: `../routerModule` for a real `RouterModule`, and
    // `../util/UtilTools` for a real `Util/UtilTools.ets`. Both are refused
    // even though a case-insensitive filesystem answers them.
    "resolution-case-sensitive-miss",
    // The same project with the exact spellings stays clean under the same
    // flag: the rule refuses a mis-spelling, never a correct one.
    "resolution-case-sensitive-ok",
];

/// Copy the fixture into a tempdir, discover it, **preload** the project and
/// then open the entry document, so the snapshot's frozen inputs hold the
/// manifests a load reads — the build profile among them.
fn run_preloaded_fixture(name: &str) -> (tempfile::TempDir, AnalysisSnapshot, String) {
    let case_dir = fixture_root().join(name);
    assert!(
        case_dir.is_dir(),
        "fixture `{name}` missing at {}",
        case_dir.display()
    );
    let temp = tempfile::tempdir().expect("tempdir");
    copy_dir(&case_dir.join("project"), temp.path());

    let project = Arc::new(
        ProjectModel::discover_with_error(temp.path()).unwrap_or_else(|err| {
            panic!("fixture `{name}` failed discovery: {err:#}");
        }),
    );
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    host.preload_project();
    let entry = Path::new("entry/src/main/ets/pages/Index.ets");
    let path = temp.path().join(entry);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("fixture `{name}` entry unreadable: {err}"));
    let uri = path_to_uri(&path);
    host.open(Document::from_path(uri.clone(), &path, 1, text));
    (temp, host.snapshot(), uri)
}

#[test]
fn a_preloaded_case_sensitive_project_reports_every_mis_cased_import() {
    let (_temp, snapshot, uri) = run_preloaded_fixture("resolution-case-sensitive-miss");
    let found = internal_diagnostics(&snapshot, &uri);
    let unresolved: Vec<&Diagnostic> = found
        .iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::ResolutionFileNotFound)
        .collect();
    assert_eq!(
        unresolved.len(),
        2,
        "both mis-cased imports must be reported, got {found:?}"
    );
    // The resolution stage anchors each diagnostic on the whole import item
    // (`item.range`), so the two ranges must be exactly the two import
    // statements and nothing else — proven by slicing the entry document rather
    // than a hard-coded offset that would silently rot with the fixture.
    let document = snapshot.document(&uri).expect("entry document");
    let text = document.text();
    let mut ranges: Vec<(u32, u32)> = unresolved
        .iter()
        .map(|diagnostic| {
            (
                diagnostic.range.start().into(),
                diagnostic.range.end().into(),
            )
        })
        .collect();
    ranges.sort_unstable();
    let anchored: Vec<&str> = ranges
        .iter()
        .map(|(start, end)| &text[*start as usize..*end as usize])
        .collect();
    assert_eq!(
        anchored,
        vec![
            "import { RouterModule } from '../routerModule';",
            "import { UtilTools } from '../util/UtilTools';",
        ],
        "one diagnostic per mis-cased import, each anchored on its own statement"
    );
    for diagnostic in &unresolved {
        assert_eq!(diagnostic.severity, Severity::Error, "{diagnostic:?}");
        assert!(
            diagnostic.message.contains("cannot resolve import"),
            "{diagnostic:?}"
        );
    }
}

#[test]
fn a_preloaded_case_sensitive_project_accepts_the_exact_spellings() {
    let (_temp, snapshot, uri) = run_preloaded_fixture("resolution-case-sensitive-ok");
    assert!(
        internal_diagnostics(&snapshot, &uri).is_empty(),
        "the exact spellings resolve under the same flag: {:?}",
        internal_diagnostics(&snapshot, &uri)
    );
}

/// Determinism: analyzing the same snapshot twice yields byte-identical
/// diagnostics (design §8.5 invariant).
#[test]
fn analysis_is_deterministic() {
    let (_temp, snapshot, uri) = run_fixture("mixed-multi-stage");
    let first = internal_diagnostics(&snapshot, &uri);
    let second = internal_diagnostics(&snapshot, &uri);
    assert_eq!(first, second);
}

/// The numeric-separator and unicode-escape lexical diagnostics reproduce the
/// committed DevEco baseline shapes exactly: TypeScript code, UTF-16
/// line/character range, and message (gap plan §7.3).
#[test]
fn lexical_separator_and_escape_diagnostics_match_deveco_shapes() {
    for (source, code, start, end, message) in [
        (
            "const a = 1__2;",
            6189,
            (0, 12),
            (0, 13),
            "Multiple consecutive numeric separators are not permitted.",
        ),
        (
            "const a = 1_;",
            6188,
            (0, 11),
            (0, 12),
            "Numeric separators are not allowed here.",
        ),
        (
            "const a = 1_.5;",
            6188,
            (0, 11),
            (0, 12),
            "Numeric separators are not allowed here.",
        ),
        (
            "const \\u12x = 1;",
            1127,
            (0, 6),
            (0, 6),
            "Invalid character.",
        ),
    ] {
        let document = Document::new("file:///workspace/project/a.ets", 1, source);
        let diagnostics = stages::syntax_diagnostics(&lex(source).errors);
        assert_eq!(
            diagnostics.len(),
            1,
            "source: {source:?}, diagnostics: {diagnostics:?}"
        );
        let lsp = to_lsp_diagnostic(&document, &diagnostics[0]);
        assert_eq!(lsp.code, Some(lsp_types::NumberOrString::Number(code)));
        assert_eq!(lsp.message, message, "message for {source:?}");
        assert_eq!(
            lsp.range,
            lsp_types::Range {
                start: lsp_types::Position {
                    line: start.0,
                    character: start.1,
                },
                end: lsp_types::Position {
                    line: end.0,
                    character: end.1,
                },
            },
            "range for {source:?}"
        );
        assert_eq!(lsp.severity, Some(lsp_types::DiagnosticSeverity::ERROR));
        assert_eq!(lsp.source.as_deref(), Some("arkts"));
    }
}

/// Cleanup: a malformed literal is one recovery token, so the surrounding
/// statements parse cleanly and the whole pipeline reports only the anchored
/// separator error.
#[test]
fn separator_error_keeps_surrounding_statements_clean() {
    let source = "const a = 1_;\nconst after = 2;\n";
    let mut host = AnalysisHost::new(
        Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "separator-cleanup".to_string(),
        }),
        Arc::new(SdkModel::empty()),
    );
    let uri = "file:///workspace/project/a.ets";
    host.open(Document::new(uri, 1, source));
    let diagnostics = internal_diagnostics(&host.snapshot(), uri);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(
        diagnostics[0].code,
        DiagnosticCode::LexNumericSeparatorNotAllowed
    );
    assert_eq!(
        diagnostics[0].message,
        "Numeric separators are not allowed here."
    );
    let lsp = to_lsp_diagnostic(
        host.snapshot().document(uri).expect("document"),
        &diagnostics[0],
    );
    assert_eq!(
        lsp.range,
        lsp_types::Range {
            start: lsp_types::Position {
                line: 0,
                character: 11,
            },
            end: lsp_types::Position {
                line: 0,
                character: 12,
            },
        },
        "6188 stays anchored on the separator character on line 0"
    );
}
