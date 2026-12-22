//! Static ETS primitive/literal type checks and declaration constraints.
//!
//! Each assertion names the diagnostic code and the exact byte range of its
//! anchor. The ordinary-mode companion asserts the same bytes stay outside the
//! static stage, so the gate cannot be inferred from a `.ets` extension.
//!
//! Syntax and semantic coverage are asserted separately: the syntax fixture
//! keeps its parser diagnostic and the semantic fixture keeps its type
//! diagnostic, and neither stage invents the other's report.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics};
use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, TextPosition, TextRange, path_to_uri};
use arkts_lsp_test_support::sdk_fixture::MODULE_MANIFEST;

const BUILD_PROFILE_STATIC: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \
    \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ],\n  \
    \"products\": [{ \"name\": \"default\", \"modules\": [\"entry\"], \
    \"arkTSVersion\": \"1.2\" }]\n}\n";

const BUILD_PROFILE_ORDINARY: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \
    \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ],\n  \
    \"products\": [{ \"name\": \"default\", \"modules\": [\"entry\"] }]\n}\n";

const PRIMITIVE_ASSIGNMENTS: &str = include_str!("fixtures/types/primitive_assignments.ets");
const DECLARATION_CONSTRAINTS: &str = include_str!("fixtures/types/declaration_constraints.ets");
const FIELD_INITIALIZER: &str = include_str!("fixtures/types/field_initializer.ets");
const NUMBER_ASSIGNMENT: &str = include_str!("fixtures/types/number_assignment.ets");
const CLASS_PROPERTY_INITIALIZER: &str =
    include_str!("fixtures/types/class_property_initializer.ets");
const IDENTIFIER_ASSIGNMENT: &str = include_str!("fixtures/types/identifier_assignment.ets");
const NON_FINITE_NARROWING: &str = include_str!("fixtures/types/non_finite_narrowing.ets");
const SYNTAX_SEMANTIC: &str = include_str!("fixtures/types/syntax_semantic_separation.ets");

struct Project {
    _temp: tempfile::TempDir,
    host: AnalysisHost,
    root: PathBuf,
    texts: BTreeMap<String, String>,
}

impl Project {
    fn static_ets(files: &[(&str, &str)]) -> Project {
        Project::new(files, BUILD_PROFILE_STATIC)
    }

    fn ordinary(files: &[(&str, &str)]) -> Project {
        Project::new(files, BUILD_PROFILE_ORDINARY)
    }

    fn new(files: &[(&str, &str)], build_profile: &str) -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let source = root.join("entry/src/main/ets");
        std::fs::create_dir_all(&source).expect("source root");
        std::fs::write(root.join("build-profile.json5"), build_profile).expect("build profile");
        std::fs::write(root.join("entry/src/main/module.json5"), MODULE_MANIFEST)
            .expect("module manifest");
        let mut texts = BTreeMap::new();
        for (relative, text) in files {
            let path = source.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("fixture directory");
            }
            std::fs::write(&path, text).expect("fixture file");
            texts.insert(path_to_uri(&path), (*text).to_string());
        }
        let project = ProjectModel::discover_with_error(&root)
            .expect("the temporary tree is a HarmonyOS project");
        let mut host = AnalysisHost::new(Arc::new(project), Arc::new(SdkModel::empty()));
        host.preload_project();
        for (uri, text) in &texts {
            let path = arkts_lsp::text::uri_to_path(uri).expect("a file URI");
            let path = path.as_path();
            host.open(Document::from_path(uri.clone(), path, 1, text));
        }
        Project {
            _temp: temp,
            host,
            root,
            texts,
        }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }

    fn uri(&self, relative: &str) -> String {
        path_to_uri(&self.root.join("entry/src/main/ets").join(relative))
    }

    fn text(&self, relative: &str) -> &str {
        self.texts
            .get(&self.uri(relative))
            .map(String::as_str)
            .expect("fixture text")
    }

    fn diagnostics(&self, relative: &str) -> Vec<Diagnostic> {
        let snapshot = self.snapshot();
        let uri = self.uri(relative);
        let id = snapshot.file_id(&uri).expect("a published fixture");
        diagnostics(&snapshot, id, CheckProfile::Semantic)
    }
}

/// The absolute byte range of `needle`'s `occurrence`-th match.
fn byte_range(text: &str, needle: &str, occurrence: usize) -> TextRange {
    let start = text
        .match_indices(needle)
        .nth(occurrence)
        .unwrap_or_else(|| panic!("fixture does not contain {needle:?} #{occurrence}"))
        .0;
    let end = start + needle.len();
    TextRange::new(
        TextPosition::from(u32::try_from(start).expect("fixture offset")),
        TextPosition::from(u32::try_from(end).expect("fixture offset")),
    )
}

/// The range of `needle` inside the `occurrence`-th match of `context`.
fn sub_range(text: &str, context: &str, needle: &str, occurrence: usize) -> TextRange {
    let outer = byte_range(text, context, occurrence);
    let offset = context
        .find(needle)
        .unwrap_or_else(|| panic!("{context:?} does not contain {needle:?}"));
    let start = usize::from(outer.start()) + offset;
    let end = start + needle.len();
    TextRange::new(
        TextPosition::from(u32::try_from(start).expect("fixture offset")),
        TextPosition::from(u32::try_from(end).expect("fixture offset")),
    )
}

fn assert_diagnostic(
    diagnostics: &[Diagnostic],
    code: DiagnosticCode,
    range: TextRange,
    message: &str,
) {
    let found = diagnostics.iter().find(|diagnostic| {
        diagnostic.code == code && diagnostic.range == range && diagnostic.message == message
    });
    assert!(
        found.is_some(),
        "missing {code:?} {}..{} {message:?} in {:#?}",
        u32::from(range.start()),
        u32::from(range.end()),
        diagnostics
    );
}

fn assert_no_static_diagnostics(diagnostics: &[Diagnostic]) {
    let static_codes = [
        DiagnosticCode::StaticEtsTypeNotAssignable,
        DiagnosticCode::StaticEtsExtendingFinal,
        DiagnosticCode::StaticEtsNativeFunctionBody,
        DiagnosticCode::StaticEtsNativeConstructorBody,
    ];
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| !static_codes.contains(&diagnostic.code)),
        "ordinary mode must not publish static ETS semantics: {diagnostics:#?}"
    );
}

#[test]
fn primitive_and_literal_assignments_carry_expected_codes_and_anchors() {
    let project = Project::static_ets(&[("primitive_assignments.ets", PRIMITIVE_ASSIGNMENTS)]);
    let text = project.text("primitive_assignments.ets");
    let diagnostics = project.diagnostics("primitive_assignments.ets");
    assert_eq!(diagnostics.len(), 10, "{diagnostics:#?}");

    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(text, "1.5", 0),
        "Type 'double' cannot be assigned to type 'int'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(text, "128", 0),
        "Type 'int' cannot be assigned to type 'byte'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        sub_range(text, "let flag: boolean = 1;", "1", 0),
        "Type 'int' cannot be assigned to type 'boolean'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        sub_range(text, "let text: string = 1;", "1", 0),
        "Type 'int' cannot be assigned to type 'String'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(text, "\"off\"", 0),
        "Type '\"off\"' cannot be assigned to type '\"on\"'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(text, "c'a'", 1),
        "Type 'char' cannot be assigned to type 'String'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(text, "1e300", 0),
        "Type 'double' cannot be assigned to type 'float'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(text, "\"one\"", 0),
        "Type '\"one\"' cannot be assigned to type 'int'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        sub_range(text, "text = 2", "2", 0),
        "Type 'int' cannot be assigned to type 'String'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        sub_range(text, "let badBoolean: int = true;", "true", 0),
        "Type 'boolean' cannot be assigned to type 'int'",
    );
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code.number() == 2318)
    );

    let ordinary = Project::ordinary(&[("primitive_assignments.ets", PRIMITIVE_ASSIGNMENTS)]);
    assert_no_static_diagnostics(&ordinary.diagnostics("primitive_assignments.ets"));
}

#[test]
fn static_mode_changes_the_anchor_while_ordinary_mode_keeps_its_own() {
    let source = "let flag: boolean = 1;\n";
    let static_project = Project::static_ets(&[("gate.ets", source)]);
    let static_diagnostics = static_project.diagnostics("gate.ets");
    assert_eq!(static_diagnostics.len(), 1, "{static_diagnostics:#?}");
    assert_eq!(
        static_diagnostics[0].code,
        DiagnosticCode::StaticEtsTypeNotAssignable
    );
    assert_eq!(static_diagnostics[0].code.number(), 2318);
    assert_eq!(static_diagnostics[0].range, byte_range(source, "1", 0));
    assert_eq!(
        static_diagnostics[0].message,
        "Type 'int' cannot be assigned to type 'boolean'"
    );

    let ordinary = Project::ordinary(&[("gate.ets", source)]);
    let ordinary_diagnostics = ordinary.diagnostics("gate.ets");
    assert_no_static_diagnostics(&ordinary_diagnostics);
    let ts = ordinary_diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::TypeNotAssignable)
        .expect("the ordinary type stage still reports 2322");
    assert_eq!(ts.code.number(), 2322);
    assert_eq!(ts.range, byte_range(source, "flag", 0));
    assert_eq!(
        ts.message,
        "Type 'number' is not assignable to type 'boolean'."
    );
}

#[test]
fn native_bodies_and_final_inheritance_are_declaration_constraints() {
    let project = Project::static_ets(&[("declaration_constraints.ets", DECLARATION_CONSTRAINTS)]);
    let text = project.text("declaration_constraints.ets");
    let diagnostics = project.diagnostics("declaration_constraints.ets");
    assert_eq!(diagnostics.len(), 6, "{diagnostics:#?}");

    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsExtendingFinal,
        byte_range(text, "Base", 1),
        "Cannot inherit with 'final' modifier.",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsExtendingFinal,
        byte_range(text, "Unrelated", 1),
        "Cannot inherit with 'final' modifier.",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsExtendingFinal,
        byte_range(text, "Later", 0),
        "Cannot inherit with 'final' modifier.",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsNativeFunctionBody,
        sub_range(
            text,
            "native function implemented(value: int): int {",
            "{",
            0,
        ),
        "Native, Abstract and Declare methods cannot have body.",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsNativeConstructorBody,
        sub_range(text, "native constructor(value: int) {", "{", 0),
        "Native constructor declaration cannot have a body.",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsNativeFunctionBody,
        sub_range(text, "native method(value: int): int {", "{", 0),
        "Native, Abstract and Declare methods cannot have body.",
    );

    let ordinary = Project::ordinary(&[("declaration_constraints.ets", DECLARATION_CONSTRAINTS)]);
    assert_no_static_diagnostics(&ordinary.diagnostics("declaration_constraints.ets"));
}

#[test]
fn fields_and_this_assignments_use_the_declared_field_type() {
    let project = Project::static_ets(&[("field_initializer.ets", FIELD_INITIALIZER)]);
    let text = project.text("field_initializer.ets");
    let diagnostics = project.diagnostics("field_initializer.ets");
    assert_eq!(diagnostics.len(), 4, "{diagnostics:#?}");

    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(text, "7", 0),
        "Type 'int' cannot be assigned to type 'boolean'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(text, "\"x\"", 0),
        "Type '\"x\"' cannot be assigned to type 'int'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(text, "2", 0),
        "Type 'int' cannot be assigned to type 'String'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(text, "\"y\"", 0),
        "Type '\"y\"' cannot be assigned to type 'int'",
    );

    let ordinary = Project::ordinary(&[("field_initializer.ets", FIELD_INITIALIZER)]);
    assert_no_static_diagnostics(&ordinary.diagnostics("field_initializer.ets"));
}

#[test]
fn number_assignment_keeps_the_code_message_and_range() {
    let project = Project::static_ets(&[("number_assignment.ets", NUMBER_ASSIGNMENT)]);
    let text = project.text("number_assignment.ets");
    let diagnostics = project.diagnostics("number_assignment.ets");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code.number(), 2318);
    assert_eq!(
        diagnostics[0].message,
        "Type '\"hello\"' cannot be assigned to type 'double'"
    );
    assert_eq!(diagnostics[0].range, byte_range(text, "\"hello\"", 0));
}

#[test]
fn class_property_initializer_uses_the_value_anchor() {
    let project =
        Project::static_ets(&[("class_property_initializer.ets", CLASS_PROPERTY_INITIALIZER)]);
    let text = project.text("class_property_initializer.ets");
    let diagnostics = project.diagnostics("class_property_initializer.ets");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(text, "7", 0),
        "Type 'int' cannot be assigned to type 'boolean'",
    );
}

#[test]
fn identifier_assignment_and_non_finite_narrowing_match() {
    let project = Project::static_ets(&[
        ("identifier_assignment.ets", IDENTIFIER_ASSIGNMENT),
        ("non_finite_narrowing.ets", NON_FINITE_NARROWING),
    ]);
    let assignment = project.diagnostics("identifier_assignment.ets");
    assert_eq!(assignment.len(), 1, "{assignment:#?}");
    assert_diagnostic(
        &assignment,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(IDENTIFIER_ASSIGNMENT, "\"foo\"", 0),
        "Type '\"foo\"' cannot be assigned to type 'int'",
    );

    let non_finite = project.diagnostics("non_finite_narrowing.ets");
    assert_eq!(non_finite.len(), 2, "{non_finite:#?}");
    assert_diagnostic(
        &non_finite,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(NON_FINITE_NARROWING, "1.0 / 0.0", 1),
        "Type 'double' cannot be assigned to type 'byte'",
    );
    assert_diagnostic(
        &non_finite,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(NON_FINITE_NARROWING, "1.0 / 0.0", 2),
        "Type 'double' cannot be assigned to type 'short'",
    );
}

#[test]
fn syntax_and_semantic_stages_report_separately() {
    let project = Project::static_ets(&[("syntax_semantic_separation.ets", SYNTAX_SEMANTIC)]);
    let text = project.text("syntax_semantic_separation.ets");
    let diagnostics = project.diagnostics("syntax_semantic_separation.ets");
    let syntax: Vec<&Diagnostic> = diagnostics
        .iter()
        .filter(|diagnostic| {
            !matches!(
                diagnostic.code,
                DiagnosticCode::StaticEtsTypeNotAssignable
                    | DiagnosticCode::StaticEtsExtendingFinal
                    | DiagnosticCode::StaticEtsNativeFunctionBody
                    | DiagnosticCode::StaticEtsNativeConstructorBody
            )
        })
        .collect();
    assert_eq!(
        syntax.len(),
        1,
        "the syntax stage still reports: {diagnostics:#?}"
    );
    assert_eq!(syntax[0].code, DiagnosticCode::SyntaxExpressionExpected);
    assert_eq!(syntax[0].range.start(), TextPosition::from(18));
    assert_eq!(syntax[0].range.end(), TextPosition::from(19));
    assert_eq!(
        syntax[0].range,
        sub_range(text, "let broken: int = ;", ";", 0)
    );
    assert_eq!(syntax[0].message, "Expression expected.");
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(text, "\"text\"", 0),
        "Type '\"text\"' cannot be assigned to type 'int'",
    );
    let semantic = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.number() == 2318)
        .count();
    assert_eq!(semantic, 1, "{diagnostics:#?}");
}

#[test]
fn unresolved_names_and_named_types_fail_closed() {
    let source = "let unknownSource: int = missing;\n\
                  let named: Box = 1;\n\
                  class A {\n\
                    x: int = 1;\n\
                    m(): void {\n\
                      let x = missing;\n\
                      x = \"s\";\n\
                    }\n\
                  }\n";
    let project = Project::static_ets(&[("closed.ets", source)]);
    let diagnostics = project.diagnostics("closed.ets");
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code.number() != 2318),
        "an unprovable relation must stay silent: {diagnostics:#?}"
    );
}

#[test]
fn declarations_named_native_and_implements_heads_stay_silent() {
    let source = "function native(): int { return 1; }\n\
                  class A { native(): int { return 1; } }\n\
                  class I {}\n\
                  class B implements I { value: int = 1; }\n";
    let project = Project::static_ets(&[("names.ets", source)]);
    let diagnostics = project.diagnostics("names.ets");
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn const_and_readonly_write_targets_stay_silent() {
    let source = "const c: int = 1;\n\
                  class A {\n\
                    readonly r: int = 1;\n\
                    m(): void {\n\
                      c = \"x\";\n\
                      this.r = \"x\";\n\
                    }\n\
                  }\n";
    let project = Project::static_ets(&[("writes.ets", source)]);
    let diagnostics = project.diagnostics("writes.ets");
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn parameter_annotations_constrain_defaults_and_assignments() {
    let source = "function f(x: int = 1.5): void {\n\
                    x = \"s\";\n\
                  }\n\
                  const g = (y: char): void => {\n\
                    y = 65;\n\
                    y = 65.5;\n\
                  };\n\
                  function h(b: short): void {\n\
                    let x: short = 1 + b;\n\
                  }\n";
    let project = Project::static_ets(&[("parameters.ets", source)]);
    let diagnostics = project.diagnostics("parameters.ets");
    assert_eq!(diagnostics.len(), 4, "{diagnostics:#?}");
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(source, "1.5", 0),
        "Type 'double' cannot be assigned to type 'int'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(source, "\"s\"", 0),
        "Type '\"s\"' cannot be assigned to type 'int'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(source, "65.5", 0),
        "Type 'double' cannot be assigned to type 'char'",
    );
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        byte_range(source, "1 + b", 0),
        "Type 'int' cannot be assigned to type 'short'",
    );
}

#[test]
fn const_inference_preserves_the_constant_and_let_widens_it() {
    let source = "const constant = 1;\n\
                  let variable = 1;\n\
                  let good: byte = constant;\n\
                  let bad: byte = variable;\n";
    let project = Project::static_ets(&[("constants.ets", source)]);
    let diagnostics = project.diagnostics("constants.ets");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_diagnostic(
        &diagnostics,
        DiagnosticCode::StaticEtsTypeNotAssignable,
        sub_range(source, "let bad: byte = variable;", "variable", 0),
        "Type 'int' cannot be assigned to type 'byte'",
    );
}

const BOUNDARIES: &str = include_str!("fixtures/types/boundaries.ets");

#[test]
fn integral_boundaries_char_arithmetic_and_annotated_consts() {
    let project = Project::static_ets(&[("boundaries.ets", BOUNDARIES)]);
    let text = project.text("boundaries.ets");
    let diagnostics = project.diagnostics("boundaries.ets");
    assert_eq!(diagnostics.len(), 10, "{diagnostics:#?}");
    for (context, needle, message) in [
        (
            "let byteOver: byte = 128;",
            "128",
            "Type 'int' cannot be assigned to type 'byte'",
        ),
        (
            "let byteUnder: byte = -129;",
            "-129",
            "Type 'int' cannot be assigned to type 'byte'",
        ),
        (
            "let shortOver: short = 32768;",
            "32768",
            "Type 'int' cannot be assigned to type 'short'",
        ),
        (
            "let shortUnder: short = -32769;",
            "-32769",
            "Type 'int' cannot be assigned to type 'short'",
        ),
        (
            "let intOver: int = 2147483648;",
            "2147483648",
            "Type 'long' cannot be assigned to type 'int'",
        ),
        (
            "let intUnder: int = -2147483649;",
            "-2147483649",
            "Type 'long' cannot be assigned to type 'int'",
        ),
        (
            "let longOver: long = 1e19;",
            "1e19",
            "Type 'double' cannot be assigned to type 'long'",
        ),
        (
            "let charOver: char = 65536;",
            "65536",
            "Type 'int' cannot be assigned to type 'char'",
        ),
        (
            "let charUnder: char = -1;",
            "-1",
            "Type 'int' cannot be assigned to type 'char'",
        ),
        (
            "let charFloat: char = 65.5;",
            "65.5",
            "Type 'double' cannot be assigned to type 'char'",
        ),
    ] {
        assert_diagnostic(
            &diagnostics,
            DiagnosticCode::StaticEtsTypeNotAssignable,
            sub_range(text, context, needle, 0),
            message,
        );
    }
}
