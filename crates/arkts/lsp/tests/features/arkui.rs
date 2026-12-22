//! ArkUI feature consumption and validity diagnostics (gap plan task package
//! N7 second slice).
//!
//! Two groups:
//!
//! * **Diagnostics** — the rules added to
//!   [`arkts_lsp::features::diagnostics::stages::arkui_diagnostics`], each
//!   backed by a real DevEco `standardIndex` LSP probe (`source: "etsLint"`,
//!   see the stage's doc comment). Every case asserts the code and the exact
//!   byte range, and the file also locks the probe-confirmed **silent**
//!   shapes so a future change cannot invent a rule the reference does not
//!   have.
//! * **Hover** — the hover consumer of the ArkUI HIR: component calls and
//!   attribute names render a deterministic Markdown summary.
//!
//! No fixture corpus and no filesystem: the diagnostics run through the real
//! `AnalysisHost` pipeline on an in-memory document, the hover through the
//! same snapshot façade the server uses.

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::check::stages::arkui_diagnostics;
use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::features::hover::hover;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::parse;
use arkts_lsp::text::Document;
use arkts_lsp_test_support::snapshot::snapshot_for;

const URI: &str = "file:///workspace/project/page.ets";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "unit-arkui-features".to_string(),
    })
}

fn diagnostics_for(source: &str) -> Vec<Diagnostic> {
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::from_lsp(URI, "arkts", 1, source));
    internal_diagnostics(&host.snapshot(), URI)
}

// divergence: same signature as arkts_lsp_test_support::coords::offset_of, but the body means something the shared one must not.
/// Byte offset of the `occurrence`-th (0-based) `needle`.
fn offset_of(source: &str, needle: &str, occurrence: usize) -> usize {
    let mut search = 0usize;
    for index in 0..=occurrence {
        let found = source[search..].find(needle).expect("needle") + search;
        if index == occurrence {
            return found;
        }
        search = found + needle.len();
    }
    unreachable!("occurrence tracked")
}

// divergence: same signature as arkts_lsp_test_support::coords::position_at, but the body means something the shared one must not.
/// LSP position at a byte offset (all sources here are ASCII).
fn position_at(source: &str, offset: usize) -> lsp_types::Position {
    let before = &source[..offset];
    lsp_types::Position {
        line: before.matches('\n').count() as u32,
        character: before.rsplit('\n').next().map_or(0, |line| line.len()) as u32,
    }
}

// divergence: same signature as arkts_lsp_test_support::coords::position_of, but the body means something the shared one must not.
fn position_of(source: &str, needle: &str, occurrence: usize) -> lsp_types::Position {
    position_at(source, offset_of(source, needle, occurrence))
}

/// The hover markdown value, or a panic when there is no hover.
fn hover_value(source: &str, needle: &str, occurrence: usize) -> String {
    let snapshot = snapshot_for(project(), URI, source);
    let hover = hover(&snapshot, URI, position_of(source, needle, occurrence))
        .unwrap_or_else(|| panic!("hover for {needle:?} #{occurrence}"));
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("hover uses markdown contents");
    };
    assert_eq!(markup.kind, lsp_types::MarkupKind::Markdown);
    markup.value
}

/// The ArkUI-stage diagnostics only (7001–7016), so syntax/binder/resolution
/// noise from deliberately malformed recovery inputs cannot mask the result.
fn arkui(source: &str) -> Vec<(DiagnosticCode, u32, u32)> {
    diagnostics_for(source)
        .into_iter()
        .filter(|diagnostic| (7001..=7016).contains(&diagnostic.code.number()))
        .map(|diagnostic| {
            (
                diagnostic.code,
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end()),
            )
        })
        .collect()
}

/// Full ArkUI-stage diagnostics (7001–7016); used when a test asserts
/// code, severity, message, and range together.
fn arkui_full(source: &str) -> Vec<Diagnostic> {
    arkui_records(source, None)
}

/// The two rules of the previous slice only, so the pre-existing 7001-7010
/// reports and the decorator warning family cannot mask them.
fn new_rules(diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
    diagnostics
        .into_iter()
        .filter(|diagnostic| {
            matches!(
                diagnostic.code,
                DiagnosticCode::ArkUiBuildWithParameters
                    | DiagnosticCode::ArkUiStructMissingDecorator
            )
        })
        .collect()
}

/// ArkUI-stage diagnostics for a host whose SDK root declares
/// `api_version` in `<root>/default/sdk-pkg.json`. That metadata is the input
/// the reference builds its `compileSdkLevel` linter option from (see the
/// ArkUI stage doc comment); the temporary root carries no declarations,
/// which is enough because the option never reads them.
fn arkui_with_api_version(source: &str, api_version: u32) -> Vec<Diagnostic> {
    arkui_records(source, Some(api_version))
}

fn arkui_records(source: &str, api_version: Option<u32>) -> Vec<Diagnostic> {
    let mut host = match api_version {
        Some(api_version) => {
            let dir = tempfile::tempdir().expect("temporary SDK root");
            let default = dir.path().join("default");
            std::fs::create_dir_all(&default).expect("SDK default directory");
            let platform = if api_version >= 26 {
                format!("{api_version}.0.0")
            } else {
                "5.0.0".to_string()
            };
            std::fs::write(
                default.join("sdk-pkg.json"),
                format!(
                    "{{\"meta\":{{\"version\":\"1.0.0\"}},\"data\":\
                     {{\"apiVersion\":\"{api_version}\",\"platformVersion\":\"{platform}\"}}}}"
                ),
            )
            .expect("sdk-pkg.json");
            AnalysisHost::new(project(), Arc::new(SdkModel::new(dir.path().to_path_buf())))
        }
        None => AnalysisHost::new(project(), Arc::new(SdkModel::empty())),
    };
    host.open(Document::from_lsp(URI, "arkts", 1, source));
    internal_diagnostics(&host.snapshot(), URI)
        .into_iter()
        .filter(|diagnostic| (7001..=7016).contains(&diagnostic.code.number()))
        .collect()
}

/// The SDK-API-level-driven struct decorator family (7011/7013/7014).
fn decorator_rules(diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
    diagnostics
        .into_iter()
        .filter(|diagnostic| {
            matches!(
                diagnostic.code,
                DiagnosticCode::ArkUiStructMissingDecorator
                    | DiagnosticCode::ArkUiStructNoCustomDecorator
                    | DiagnosticCode::ArkUiStructMissingDecoratorPreApi12
            )
        })
        .collect()
}

/// `(code, start, end)` triples, the compact shape used by most assertions.
fn spans(diagnostics: &[Diagnostic]) -> Vec<(DiagnosticCode, u32, u32)> {
    diagnostics
        .iter()
        .map(|diagnostic| {
            (
                diagnostic.code,
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end()),
            )
        })
        .collect()
}

/// The byte span of the `n`-th occurrence of `needle`.
fn at(source: &str, needle: &str, n: usize) -> (u32, u32) {
    let mut from = 0usize;
    for occurrence in 0..=n {
        let start = source[from..].find(needle).expect("needle") + from;
        let end = start + needle.len();
        if occurrence == n {
            return (start as u32, end as u32);
        }
        from = end;
    }
    unreachable!("needle {needle:?} #{n} exists")
}

// ------------------------------------------------------- decorator target kind

/// Probe `entry_on_class` / `component_on_class` / `entry_on_function` /
/// `component_on_method` / `entry_on_field`: the reference reports
/// `decoratorsSupportedOnStructOnly` (error) on the decorator span for a
/// class, function, method, or field.
#[test]
fn struct_only_decorators_on_class_function_method_and_field_are_reported() {
    let source = "@Component\nclass Page {\n  build() {\n  }\n}\n@Entry\nfunction foo() {\n}\n";
    assert_eq!(
        arkui(source),
        vec![
            (
                DiagnosticCode::ArkUiDecoratorOnNonStruct,
                at(source, "@Component", 0).0,
                at(source, "@Component", 0).1,
            ),
            (
                DiagnosticCode::ArkUiDecoratorOnNonStruct,
                at(source, "@Entry", 0).0,
                at(source, "@Entry", 0).1,
            ),
        ],
        "a class and a function each report their own decorator"
    );

    let member = "@Component\nstruct Page {\n  @State\n  count: number = 0;\n  @Entry\n  build() {\n  }\n}\n";
    assert_eq!(
        arkui(member),
        vec![(
            DiagnosticCode::ArkUiDecoratorOnNonStruct,
            at(member, "@Entry", 0).0,
            at(member, "@Entry", 0).1,
        )],
        "a decorated method reports; a decorated @State field keeps its own valid decorator"
    );

    let field = "@Component\nstruct Page {\n  @Component\n  field: number = 0;\n  @Entry\n  other: string = '';\n  build() {\n  }\n}\n";
    assert_eq!(
        arkui(field),
        vec![
            (
                DiagnosticCode::ArkUiDecoratorOnNonStruct,
                at(field, "@Component", 1).0,
                at(field, "@Component", 1).1,
            ),
            (
                DiagnosticCode::ArkUiDecoratorOnNonStruct,
                at(field, "@Entry", 0).0,
                at(field, "@Entry", 0).1,
            ),
        ],
        "both decorated fields are reported on their own decorator spans"
    );
}

/// Probe-confirmed silent shapes for the struct-only decorators: variables,
/// interfaces, enums, namespaces, and type aliases produce nothing.
#[test]
fn struct_only_decorators_on_other_declarations_stay_silent() {
    for source in [
        "@Entry\nconst x = 1;\n",
        "@Component\nconst y = 1;\n",
        "@Entry\ninterface I {\n}\n",
        "@Component\ninterface J {\n}\n",
        "@Entry\nenum E {\n  A\n}\n",
        "@Component\nenum F {\n  B\n}\n",
        "@Entry\nnamespace N {\n}\n",
        "@Component\nnamespace M {\n}\n",
        "@Entry\ntype T = number;\n",
        "@Component\ntype U = number;\n",
    ] {
        assert!(
            arkui(source).is_empty(),
            "the reference is silent for {source:?}: {:?}",
            arkui(source)
        );
    }
}

// ------------------------------------------------------------------ duplicateEntry

/// Probes `entry_duplicate_on_struct`, `entry_two_structs`, and
/// `entry_twice_same_line`: `duplicateEntry` (error) fires on **every**
/// `@Entry` decorator once the file has more than one.
#[test]
fn duplicate_entry_reports_every_entry_decorator() {
    let same_struct = "@Entry\n@Entry\n@Component\nstruct Page {\n  build() {\n  }\n}\n";
    assert_eq!(
        arkui(same_struct),
        vec![
            (
                DiagnosticCode::ArkUiDuplicateEntry,
                at(same_struct, "@Entry", 0).0,
                at(same_struct, "@Entry", 0).1,
            ),
            (
                DiagnosticCode::ArkUiDuplicateEntry,
                at(same_struct, "@Entry", 1).0,
                at(same_struct, "@Entry", 1).1,
            ),
        ]
    );

    let two_structs = "@Entry\n@Component\nstruct A {\n  build() {\n  }\n}\n@Entry\n@Component\nstruct B {\n  build() {\n  }\n}\n";
    assert_eq!(
        arkui(two_structs),
        vec![
            (
                DiagnosticCode::ArkUiDuplicateEntry,
                at(two_structs, "@Entry", 0).0,
                at(two_structs, "@Entry", 0).1,
            ),
            (
                DiagnosticCode::ArkUiDuplicateEntry,
                at(two_structs, "@Entry", 1).0,
                at(two_structs, "@Entry", 1).1,
            ),
        ],
        "one @Entry per struct is still more than one per file"
    );

    let one = "@Entry\n@Component\nstruct Page {\n  build() {\n  }\n}\n";
    assert!(
        arkui(one).is_empty(),
        "a single @Entry is the clean page shape"
    );
}

/// Probes `entry_field_plus_struct_entry` and `entry_class_plus_struct_entry`:
/// the reference's `duplicateEntry` counts only struct-level `@Entry`
/// decorators. A misplaced `@Entry` on a field or class is reported by
/// `decoratorsSupportedOnStructOnly` alone and must not add a duplicate
/// diagnostic to the valid `@Entry @Component struct`.
#[test]
fn duplicate_entry_counts_only_struct_level_decorators() {
    let field = "@Entry\n@Component\nstruct A {\n  build() {\n  }\n}\n@Component\nstruct B {\n  @Entry\n  field: number = 0;\n  build() {\n  }\n}\n";
    assert_eq!(
        arkui(field),
        vec![(
            DiagnosticCode::ArkUiDecoratorOnNonStruct,
            at(field, "@Entry", 1).0,
            at(field, "@Entry", 1).1,
        )],
        "the field @Entry is a target error, not a duplicate page entry"
    );

    let class = "@Entry\n@Component\nstruct A {\n  build() {\n  }\n}\n@Entry\nclass C {\n}\n";
    assert_eq!(
        arkui(class),
        vec![(
            DiagnosticCode::ArkUiDecoratorOnNonStruct,
            at(class, "@Entry", 1).0,
            at(class, "@Entry", 1).1,
        )],
        "the class @Entry is a target error, not a duplicate page entry"
    );
}

// ------------------------------------------------------------------ duplicateBuild

/// Probes `component_two_build`, `struct_two_build_no_component`,
/// `duplicate_build_one_missing`, and `class_two_build_no_decorator`:
/// `duplicateBuild` (error) fires per `build()` member of a **struct**
/// regardless of `@Component`; a class is silent.
#[test]
fn duplicate_build_reports_every_build_method() {
    let source = "@Component\nstruct Page {\n  build() {\n  }\n  build() {\n  }\n}\n";
    let first = at(source, "build() {\n  }", 0);
    let second = at(source, "build() {\n  }", 1);
    assert_eq!(
        arkui(source),
        vec![
            (DiagnosticCode::ArkUiDuplicateBuild, first.0, first.1),
            (DiagnosticCode::ArkUiDuplicateBuild, second.0, second.1),
        ]
    );

    let undecorated = "struct Page {\n  build() {\n  }\n  build() {\n  }\n}\n";
    let (name, first, second) = (
        at(undecorated, "Page", 0),
        at(undecorated, "build() {\n  }", 0),
        at(undecorated, "build() {\n  }", 1),
    );
    assert_eq!(
        arkui(undecorated),
        vec![
            (
                DiagnosticCode::ArkUiMainStructMissingDecorators,
                name.0,
                name.1
            ),
            (DiagnosticCode::ArkUiDuplicateBuild, first.0, first.1),
            (DiagnosticCode::ArkUiDuplicateBuild, second.0, second.1),
        ],
        "duplicate build is about the struct; the missing main decorator warns too"
    );

    let class = "class Page {\n  build() {\n  }\n  build() {\n  }\n}\n";
    assert!(
        arkui(class).is_empty(),
        "a class with two build() methods is silent in the reference"
    );

    let single = "@Component\nstruct Page {\n  build() {\n  }\n}\n";
    assert!(arkui(single).is_empty());
}

// --------------------------------------------------------------------- @Styles

/// Probes `styles_args`, `styles_method_args`, and `styles_static_args`:
/// `invalidStylesDecorator` (error) anchors on the declared name for a
/// top-level function and for instance/static methods alike.
#[test]
fn styles_with_parameters_reports_the_declared_name() {
    let top = "@Styles\nfunction fancy(x: number) {\n}\n";
    let name = at(top, "fancy", 0);
    assert_eq!(
        arkui(top),
        vec![(DiagnosticCode::ArkUiStylesWithParameters, name.0, name.1)]
    );

    let method =
        "@Component\nstruct Page {\n  @Styles\n  fancy(x: number) {\n  }\n  build() {\n  }\n}\n";
    let name = at(method, "fancy", 0);
    assert_eq!(
        arkui(method),
        vec![(DiagnosticCode::ArkUiStylesWithParameters, name.0, name.1)],
        "the name anchor skips the @Styles decorator line"
    );

    let static_method = "@Component\nstruct Page {\n  @Styles\n  static fancy(x: number) {\n  }\n  build() {\n  }\n}\n";
    let name = at(static_method, "fancy", 0);
    assert_eq!(
        arkui(static_method),
        vec![(DiagnosticCode::ArkUiStylesWithParameters, name.0, name.1)],
        "the static modifier is part of the accepted shape"
    );
}

/// Probes `styles_ok`, `styles_args_empty`, `styles_method`, and
/// `styles_static_method`: the empty parameter list is accepted, and
/// `@Styles` on a class/variable is silent.
#[test]
fn styles_without_parameters_and_other_targets_stay_silent() {
    for source in [
        "@Styles\nfunction fancy() {\n}\n",
        "@Styles\nfunction fancy(): void {\n}\n",
        "@Component\nstruct Page {\n  @Styles\n  fancy() {\n  }\n  build() {\n  }\n}\n",
        "@Component\nstruct Page {\n  @Styles\n  static fancy() {\n  }\n  build() {\n  }\n}\n",
        "@Styles\nclass Foo {\n}\n",
        "@Styles\nconst x = 1;\n",
    ] {
        assert!(
            arkui(source).is_empty(),
            "the reference is silent for {source:?}: {:?}",
            arkui(source)
        );
    }
}

// --------------------------------------------------------------------- @Extend

/// Probes `extend_on_method`, `extend_on_method_no_args`,
/// `extend_in_class_body`, and `animatable_method`: `invalidExtendDecorator`
/// (error) anchors on the decorator span when `@Extend` is written in a member
/// position; namespace scope is still global and silent.
#[test]
fn extend_outside_global_scope_reports_the_decorator() {
    let method =
        "@Component\nstruct Page {\n  @Extend(Text)\n  fancy() {\n  }\n  build() {\n  }\n}\n";
    assert_eq!(
        arkui(method),
        vec![(
            DiagnosticCode::ArkUiExtendOutsideGlobalScope,
            at(method, "@Extend(Text)", 0).0,
            at(method, "@Extend(Text)", 0).1,
        )]
    );

    let bare = "@Component\nstruct Page {\n  @Extend\n  fancy() {\n  }\n  build() {\n  }\n}\n";
    assert_eq!(
        arkui(bare),
        vec![(
            DiagnosticCode::ArkUiExtendOutsideGlobalScope,
            at(bare, "@Extend", 0).0,
            at(bare, "@Extend", 0).1,
        )],
        "the scope rule does not need an argument list"
    );

    let namespaced = "namespace N {\n  @Extend(Text)\n  function fancy() {\n  }\n}\n";
    assert!(
        arkui(namespaced).is_empty(),
        "namespace scope is global scope for @Extend"
    );

    // Probe `animatable_method`: `@AnimatableExtend` shares the scope rule.
    let animatable = "@Component\nstruct Page {\n  @AnimatableExtend(Text)\n  fancy() {\n  }\n  build() {\n  }\n}\n";
    assert_eq!(
        arkui(animatable),
        vec![(
            DiagnosticCode::ArkUiExtendOutsideGlobalScope,
            at(animatable, "@AnimatableExtend(Text)", 0).0,
            at(animatable, "@AnimatableExtend(Text)", 0).1,
        )],
        "the reference reports @AnimatableExtend like @Extend"
    );
}

/// Probes `extend_empty`, `extend_two_args`, `extend_unknown_component`,
/// `extend_ok`, `animatable_empty`, and `animatable_two_args`: `multipleComponentsDecorated` (error) anchors on the decorator
/// when the written argument list is not exactly one argument. A single
/// non-component argument additionally reports in the reference; that needs
/// the SDK component table and is deliberately out of scope here (the stage's
/// doc comment records the gap).
#[test]
fn extend_argument_count_reports_decorators_without_exactly_one_argument() {
    let source = "@Extend()\nfunction empty() {\n}\n@Extend(Text, Column)\nfunction two() {\n}\n@Extend(Text)\nfunction one() {\n}\n@Extend\nfunction bare() {\n}\n";
    assert_eq!(
        arkui(source),
        vec![
            (
                DiagnosticCode::ArkUiExtendArgumentCount,
                at(source, "@Extend()", 0).0,
                at(source, "@Extend()", 0).1,
            ),
            (
                DiagnosticCode::ArkUiExtendArgumentCount,
                at(source, "@Extend(Text, Column)", 0).0,
                at(source, "@Extend(Text, Column)", 0).1,
            ),
        ],
        "`@Extend` without parentheses stays silent"
    );

    let nested_comma = "@Extend({ a: 1, b: 2 })\nfunction objectArgument() {\n}\n";
    assert_eq!(
        arkui(nested_comma),
        vec![],
        "a nested comma stays inside one argument"
    );

    // Probes `animatable_two_args` and `animatable_empty`:
    // `@AnimatableExtend` shares the argument-count rule with `@Extend`.
    let animatable = "@AnimatableExtend(Text, Column)\nfunction two() {\n}\n@AnimatableExtend()\nfunction empty() {\n}\n@AnimatableExtend(Text)\nfunction one() {\n}\n";
    assert_eq!(
        arkui(animatable),
        vec![
            (
                DiagnosticCode::ArkUiExtendArgumentCount,
                at(animatable, "@AnimatableExtend(Text, Column)", 0).0,
                at(animatable, "@AnimatableExtend(Text, Column)", 0).1,
            ),
            (
                DiagnosticCode::ArkUiExtendArgumentCount,
                at(animatable, "@AnimatableExtend()", 0).0,
                at(animatable, "@AnimatableExtend()", 0).1,
            ),
        ],
        "one argument stays silent for @AnimatableExtend too"
    );
}

/// The probe-confirmed silence around repeated `@Builder`/`@Styles`/`@Extend`
/// declarations and `@Builder`/`@Styles` misuse.
#[test]
fn repeated_and_misplaced_definitions_stay_silent() {
    for source in [
        "@Builder\nfunction one() {\n}\n@Builder\nfunction two() {\n}\n",
        "@Styles\nfunction one() {\n}\n@Styles\nfunction two() {\n}\n",
        "@Extend(Text)\nfunction one() {\n}\n@Extend(Text)\nfunction two() {\n}\n",
        "@Builder\nclass Foo {\n}\n",
        "@Builder\nconst x = 1;\n",
        "@Styles\nclass Foo {\n}\n",
        "@Styles\nconst x = 1;\n",
    ] {
        assert!(
            arkui(source).is_empty(),
            "the reference is silent for {source:?}: {:?}",
            arkui(source)
        );
    }
}

// ------------------------------------------------- 7001 requireBuildFunction

/// The reference message of `requireBuildFunction` (probe `e01`); the
/// duplicate-build rule shares the text in the reference.
fn require_build_message(name: &str) -> String {
    format!("The struct '{name}' must have at least and at most one 'build' method.")
}

/// The reference message of `noComponentV2WithReusableV2` (probe `f01`).
const REUSABLE_V2_MESSAGE: &str =
    "@ReusableV2 is only applicable to custom components decorated by @ComponentV2.";
/// The reference message of `dialogMissingController` (probe `g01`).
const DIALOG_CONTROLLER_MESSAGE: &str = "The '@CustomDialog' decorated custom component must contain a property of the CustomDialogController type.";

/// Probes `e01`-`e25`: `requireBuildFunction` (error) fires for **every**
/// struct without a `build` method — no decorator, `@Entry`, `@Reusable`,
/// `@Preview`, unknown decorators, `@Component`, `@ComponentV2`,
/// `@CustomDialog`, `@Entry @Component` — anchored on the struct name and
/// independently of the SDK API level (11 and 26 are identical).
#[test]
fn missing_build_reports_every_struct_without_a_build_method() {
    for decorators in [
        "",
        "@Entry",
        "@Reusable",
        "@Preview",
        "@Foo",
        "@Component",
        "@ComponentV2",
        "@CustomDialog",
        "@Entry\n@Component",
    ] {
        let source = if decorators.is_empty() {
            "struct Index {\n}\n".to_string()
        } else {
            format!("{decorators}\nstruct Index {{\n}}\n")
        };
        let name = at(&source, "Index", 0);
        for api_version in [11, 26] {
            let diagnostics = arkui_with_api_version(&source, api_version);
            let missing: Vec<&Diagnostic> = diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == DiagnosticCode::ArkUiStructMissingBuild)
                .collect();
            assert_eq!(
                missing.len(),
                1,
                "{decorators:?} API {api_version}: {diagnostics:?}"
            );
            assert_eq!(missing[0].severity, Severity::Error);
            assert_eq!(missing[0].message, require_build_message("Index"));
            assert_eq!(
                (
                    u32::from(missing[0].range.start()),
                    u32::from(missing[0].range.end())
                ),
                name,
                "{decorators:?}"
            );
        }
    }
}

/// Probes `e02`, `e14`, `e19`, `e21`: a `build` **method** satisfies the rule
/// in its instance, `static`, and accessor forms; two `build` methods keep
/// only `duplicateBuild`; classes and interfaces never report it.
#[test]
fn build_method_forms_and_non_structs_are_silent() {
    for body in [
        "  build() {\n    Column() {}\n  }\n",
        "  get build() {\n    return 1;\n  }\n",
        "  static build() {\n  }\n",
    ] {
        let source = format!("@Component\nstruct Index {{\n{body}}}\n");
        assert!(
            !spans(&arkui_full(&source))
                .iter()
                .any(|(code, _, _)| *code == DiagnosticCode::ArkUiStructMissingBuild),
            "a build method is present in {source:?}"
        );
    }

    let two = "@Component\nstruct Index {\n  build() {\n  }\n  build() {\n  }\n}\n";
    assert_eq!(
        spans(&arkui_full(two))
            .iter()
            .map(|(code, _, _)| *code)
            .collect::<Vec<_>>(),
        vec![
            DiagnosticCode::ArkUiDuplicateBuild,
            DiagnosticCode::ArkUiDuplicateBuild
        ],
        "two builds report duplicateBuild instead of the missing-build error"
    );

    for source in ["class Index {\n}\n", "interface Index {\n}\n"] {
        assert!(
            !spans(&arkui_full(source))
                .iter()
                .any(|(code, _, _)| *code == DiagnosticCode::ArkUiStructMissingBuild),
            "the rule hooks structs only: {source:?}"
        );
    }
}

/// Probes `e11`, `e20`, `e23`: a `build` *field* (arrow function) and a
/// computed-literal member `['build']()` do not count as a `build` method, so
/// the error fires; a `constructor` is not a `build` either.
#[test]
fn non_method_build_declarations_do_not_satisfy_the_rule() {
    for body in [
        "  build = (a: number) => {\n  };\n",
        "  ['build']() {\n  }\n",
        "  constructor() {\n  }\n",
    ] {
        let source = format!("struct Index {{\n{body}}}\n");
        assert_eq!(
            spans(&arkui_full(&source))
                .iter()
                .filter(|(code, _, _)| *code == DiagnosticCode::ArkUiStructMissingBuild)
                .count(),
            1,
            "{source:?}"
        );
    }
}

/// Probes `e15`-`e17`, `e24`: the rule reaches namespace members,
/// function-body structs and exported structs and reports once per struct
/// without a `build` (the sibling with a `build` stays silent).
#[test]
fn missing_build_covers_nested_exported_and_multiple_structs() {
    let nested = "namespace N {\n  struct Inner {\n  }\n}\n";
    assert!(spans(&arkui_full(nested)).contains(&(
        DiagnosticCode::ArkUiStructMissingBuild,
        at(nested, "Inner", 0).0,
        at(nested, "Inner", 0).1
    )));

    let in_function = "function f() {\n  struct Inner {\n  }\n}\n";
    assert!(spans(&arkui_full(in_function)).contains(&(
        DiagnosticCode::ArkUiStructMissingBuild,
        at(in_function, "Inner", 0).0,
        at(in_function, "Inner", 0).1
    )));

    let exported = "export struct Named {\n}\n";
    assert!(spans(&arkui_full(exported)).contains(&(
        DiagnosticCode::ArkUiStructMissingBuild,
        at(exported, "Named", 0).0,
        at(exported, "Named", 0).1
    )));

    let pair = "struct A {\n  build() {\n    Column() {}\n  }\n}\nstruct B {\n}\n";
    assert_eq!(
        spans(&arkui_full(pair))
            .iter()
            .filter(|(code, _, _)| *code == DiagnosticCode::ArkUiStructMissingBuild)
            .cloned()
            .collect::<Vec<_>>(),
        vec![(
            DiagnosticCode::ArkUiStructMissingBuild,
            at(pair, "B", 0).0,
            at(pair, "B", 0).1
        )],
        "only the struct without build reports"
    );
}

// ------------------------------------- 7015 noComponentV2WithReusableV2

/// Probes `f01`, `f03`-`f13`: `@ReusableV2` without `@ComponentV2` is an
/// error on the struct name, at every API level (11/12/16/20/26 identical);
/// `@ComponentV2 @ReusableV2` is the clean shape.
#[test]
fn reusable_v2_requires_component_v2() {
    for decorators in [
        "@ReusableV2",
        "@ReusableV2\n@Component",
        "@ReusableV2\n@Entry",
        "@Reusable\n@ReusableV2",
    ] {
        let source =
            format!("{decorators}\nstruct Index {{\n  build() {{\n    Column() {{}}\n  }}\n}}\n");
        let name = at(&source, "Index", 0);
        for api_version in [11, 12, 16, 20, 26] {
            let diagnostics = arkui_with_api_version(&source, api_version);
            let reports: Vec<&Diagnostic> = diagnostics
                .iter()
                .filter(|diagnostic| {
                    diagnostic.code == DiagnosticCode::ArkUiReusableV2WithoutComponentV2
                })
                .collect();
            assert_eq!(
                reports.len(),
                1,
                "{decorators:?} API {api_version}: {diagnostics:?}"
            );
            assert_eq!(reports[0].severity, Severity::Error);
            assert_eq!(reports[0].message, REUSABLE_V2_MESSAGE);
            assert_eq!(
                (
                    u32::from(reports[0].range.start()),
                    u32::from(reports[0].range.end())
                ),
                name
            );
        }
    }

    // Probe `f02`: the pair is the accepted shape on every level.
    let clean = "@ComponentV2\n@ReusableV2\nstruct Index {\n  build() {\n    Column() {}\n  }\n}\n";
    for api_version in [11, 16, 26] {
        assert!(
            !spans(&arkui_with_api_version(clean, api_version))
                .iter()
                .any(|(code, _, _)| *code == DiagnosticCode::ArkUiReusableV2WithoutComponentV2),
            "API {api_version}"
        );
    }

    // Probe `f06`: a class is not a struct declaration.
    let class = "@ReusableV2\nclass Index {\n}\n";
    assert!(
        !spans(&arkui_with_api_version(class, 26))
            .iter()
            .any(|(code, _, _)| *code == DiagnosticCode::ArkUiReusableV2WithoutComponentV2),
        "the rule hooks structs only"
    );
}

// ---------------------------------------------- 7016 dialogMissingController

/// Probes `g01`-`g20`: a bare `@CustomDialog` struct needs a property whose
/// declared type is the identifier `CustomDialogController`; every other
/// shape (wrong type, union, array, qualified name, alias, method, computed
/// key, generic parameter, optional, private, with or without an initializer,
/// any property name) is accepted, and the CallExpression form
/// `@CustomDialog(...)` is never checked.
#[test]
fn custom_dialog_requires_a_controller_typed_property() {
    let offenders = [
        ("", "g01 empty"),
        (
            "  controller: CustomDialogController | undefined\n",
            "g05 union",
        ),
        ("  controller: number\n", "g06 wrong type"),
        (
            "  lib: number\n  controller: lib.CustomDialogController\n",
            "g08 qualified",
        ),
        (
            "  controller(): CustomDialogController {\n    return this.controller;\n  }\n",
            "g09 method",
        ),
        (
            "  ['controller']: CustomDialogController\n",
            "g10 computed key",
        ),
        ("  controllers: CustomDialogController[]\n", "g19 array"),
    ];
    for (members, label) in offenders {
        let source = format!(
            "@CustomDialog\nstruct Index {{\n{members}  build() {{\n    Column() {{}}\n  }}\n}}\n"
        );
        let diagnostics = arkui_full(&source);
        let reports: Vec<&Diagnostic> = diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.code == DiagnosticCode::ArkUiCustomDialogMissingController
            })
            .collect();
        assert_eq!(reports.len(), 1, "{label}: {diagnostics:?}");
        assert_eq!(reports[0].severity, Severity::Error);
        assert_eq!(reports[0].message, DIALOG_CONTROLLER_MESSAGE);
        assert_eq!(
            (
                u32::from(reports[0].range.start()),
                u32::from(reports[0].range.end())
            ),
            at(&source, "Index", 0),
            "{label}"
        );
    }

    let accepted = [
        ("  controller: CustomDialogController\n", "g02 typed"),
        (
            "  controller: CustomDialogController = new CustomDialogController({ builder: Column() })\n",
            "g03 typed with initializer",
        ),
        ("  controller?: CustomDialogController\n", "g04 optional"),
        (
            "  private controller: CustomDialogController\n",
            "g07 private",
        ),
        ("  ctrl: CustomDialogController\n", "g15 other name"),
        (
            "  controller: CustomDialogController<string>\n",
            "g20 generic",
        ),
        (
            "  counter: number = 0\n  controller: CustomDialogController\n",
            "g17 one typed member among others",
        ),
    ];
    for (members, label) in accepted {
        let source = format!(
            "@CustomDialog\nstruct Index {{\n{members}  build() {{\n    Column() {{}}\n  }}\n}}\n"
        );
        assert!(
            !spans(&arkui_full(&source))
                .iter()
                .any(|(code, _, _)| *code == DiagnosticCode::ArkUiCustomDialogMissingController),
            "{label} is accepted: {source:?}"
        );
    }

    // Probe `g16`: a type alias is not the identifier itself.
    let alias = "type Ctrl = CustomDialogController;\n@CustomDialog\nstruct Index {\n  controller: Ctrl\n  build() {\n    Column() {}\n  }\n}\n";
    assert_eq!(
        spans(&arkui_full(alias))
            .iter()
            .filter(|(code, _, _)| *code == DiagnosticCode::ArkUiCustomDialogMissingController)
            .count(),
        1,
        "a type alias is not accepted"
    );

    // Probes `g11`/`h04`: the reference only reads `decorator.name.name`, so
    // neither `@CustomDialog({...})` nor `@CustomDialog()` is checked.
    for decorator in ["@CustomDialog({ autoCancel: true })", "@CustomDialog()"] {
        let source =
            format!("{decorator}\nstruct Index {{\n  build() {{\n    Column() {{}}\n  }}\n}}\n");
        assert!(
            !spans(&arkui_full(&source))
                .iter()
                .any(|(code, _, _)| *code == DiagnosticCode::ArkUiCustomDialogMissingController),
            "the call form is never checked: {decorator}"
        );
    }

    // Probe `g12`: the rule is scoped to `@CustomDialog` structs.
    let other = "struct Index {\n  controller: number\n  build() {\n    Column() {}\n  }\n}\n";
    assert!(
        !spans(&arkui_full(other))
            .iter()
            .any(|(code, _, _)| *code == DiagnosticCode::ArkUiCustomDialogMissingController)
    );
}

// ---------------------------------------------------------- rule combinations

/// Probes `e01`, `e09`, `f12`, `g01`: the error rules added here coexist with
/// the decorator warnings and the build rules, one report per rule, in the
/// deterministic `finalize` order (start offset, then code).
#[test]
fn new_error_rules_coexist_with_the_existing_family() {
    let bare = "struct Index {\n}\n";
    assert_eq!(
        spans(&arkui_with_api_version(bare, 26)),
        vec![
            (
                DiagnosticCode::ArkUiStructMissingBuild,
                at(bare, "Index", 0).0,
                at(bare, "Index", 0).1
            ),
            (
                DiagnosticCode::ArkUiMainStructMissingDecorators,
                at(bare, "Index", 0).0,
                at(bare, "Index", 0).1
            ),
            (
                DiagnosticCode::ArkUiStructMissingDecorator,
                at(bare, "Index", 0).0,
                at(bare, "Index", 0).1
            ),
        ],
        "missing build, missing main decorator and the API12 error share the name span"
    );

    let dialog = "@CustomDialog\nstruct Index {\n}\n";
    assert_eq!(
        spans(&arkui_with_api_version(dialog, 26)),
        vec![
            (
                DiagnosticCode::ArkUiStructMissingBuild,
                at(dialog, "Index", 0).0,
                at(dialog, "Index", 0).1
            ),
            (
                DiagnosticCode::ArkUiCustomDialogMissingController,
                at(dialog, "Index", 0).0,
                at(dialog, "Index", 0).1
            ),
        ],
        "@CustomDialog satisfies both decorator families, so only build and controller report"
    );

    let reusable = "@ReusableV2\nstruct Index {\n}\n";
    assert_eq!(
        spans(&arkui_with_api_version(reusable, 26))
            .iter()
            .map(|(code, _, _)| *code)
            .collect::<Vec<_>>(),
        vec![
            DiagnosticCode::ArkUiStructMissingBuild,
            DiagnosticCode::ArkUiMainStructMissingDecorators,
            DiagnosticCode::ArkUiStructMissingDecorator,
            DiagnosticCode::ArkUiReusableV2WithoutComponentV2,
        ],
        "ReusableV2 adds the componentV2 pairing error"
    );
}

/// Recovery: damaged declarations before a later struct never hide its build
/// or controller reports, and every anchored range stays inside the file.
#[test]
fn new_error_rules_recovery_is_bounded_and_keeps_later_declarations() {
    let malformed = "@CustomDialog\nstruct Broken {\n  controller: CustomDialogController |\n";
    let length = malformed.len() as u32;
    for diagnostic in arkui_full(malformed) {
        let (start, end) = (
            u32::from(diagnostic.range.start()),
            u32::from(diagnostic.range.end()),
        );
        assert!(
            start <= end && end <= length,
            "bounded range: {diagnostic:?}"
        );
    }

    let later = "@Extend(,)\nfunction broken() {\n}\nstruct Later {\n}\n";
    assert_eq!(
        spans(&arkui_full(later)),
        vec![
            (
                DiagnosticCode::ArkUiExtendArgumentCount,
                at(later, "@Extend(,)", 0).0,
                at(later, "@Extend(,)", 0).1
            ),
            (
                DiagnosticCode::ArkUiStructMissingBuild,
                at(later, "Later", 0).0,
                at(later, "Later", 0).1
            ),
            (
                DiagnosticCode::ArkUiMainStructMissingDecorators,
                at(later, "Later", 0).0,
                at(later, "Later", 0).1
            ),
        ],
        "the malformed decorator list does not swallow the later struct"
    );
}

/// The three rules of this slice follow the stage gating: ArkTS with
/// `SyntaxFeature::ArkUiDsl` on, TypeScript documents and feature-off ArkTS
/// source roots never receive them.
#[test]
fn new_error_rules_require_arkts_with_the_arkui_dsl_feature() {
    use arkts_lsp::base_db::{SourceRootConfig, SourceRootId};
    use arkts_lsp::syntax::SyntaxFeature;

    let source =
        "@CustomDialog\nstruct Dialog {\n}\n@ReusableV2\nstruct Reused {\n  build() {\n  }\n}\n";
    let ts_uri = "file:///workspace/project/page.ts";

    let codes_for = |host: &AnalysisHost, uri: &str| -> Vec<DiagnosticCode> {
        internal_diagnostics(&host.snapshot(), uri)
            .into_iter()
            .filter(|diagnostic| (7001..=7016).contains(&diagnostic.code.number()))
            .map(|diagnostic| diagnostic.code)
            .collect()
    };

    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::from_lsp(ts_uri, "typescript", 1, source));
    assert!(codes_for(&host, ts_uri).is_empty(), "TypeScript document");

    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    let root = SourceRootId::from_raw(1);
    host.open(Document::from_lsp(URI, "arkts", 1, source));
    host.set_file_source_root(URI, root);
    host.set_source_root_config(
        root,
        SourceRootConfig {
            syntax_features: SourceRootConfig::arkts()
                .syntax_features
                .without(SyntaxFeature::ArkUiDsl),
            ..SourceRootConfig::arkts()
        },
    );
    assert!(codes_for(&host, URI).is_empty(), "feature-off ArkTS");

    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::from_lsp(URI, "arkts", 1, source));
    let codes = codes_for(&host, URI);
    for code in [
        DiagnosticCode::ArkUiStructMissingBuild,
        DiagnosticCode::ArkUiCustomDialogMissingController,
        DiagnosticCode::ArkUiReusableV2WithoutComponentV2,
    ] {
        assert!(codes.contains(&code), "{code:?} missing from {codes:?}");
    }
}

// ------------------------------------------- 7003 mainStructMissingDecorators

/// The reference message of `mainStructMissingDecorators` (probe `a01`); the
/// API12 error (7011) uses the same text.
const MAIN_DECORATOR_MESSAGE: &str =
    "Decorator '@Component', '@ComponentV2', or '@CustomDialog' is missing for struct '";
/// The reference message of `structNoCustomDecorator` (probe `a05`).
const NO_CUSTOM_DECORATOR_MESSAGE: &str = "The struct '";
/// The reference message of the pre-API-12 `structMissingDecorator` (probe
/// `b-11-bare`).
const LEGACY_DECORATOR_MESSAGE: &str =
    "Decorator '@Component' or '@CustomDialog' is missing for struct '";

/// Probes `a01`-`a16`, `b-11-*`-`b-20-*`: `mainStructMissingDecorators`
/// (warning) fires for every struct that carries none of `@Component`,
/// `@ComponentV2`, `@CustomDialog`, on every API level, anchored on the
/// struct name and independently of the API-gated error family.
#[test]
fn main_struct_missing_decorators_warns_for_every_other_decorator_shape() {
    let body = "  build() {\n    Column() {}\n  }\n}\n";
    for (decorators, expected) in [
        ("", true),
        ("@Entry", true),
        ("@Reusable", true),
        ("@Preview", true),
        ("@Foo", true),
        ("@Foo()", true),
        ("@Observed", true),
        ("@AnimatableExtend(Text)", true),
        ("@ReusableV2", true),
        ("@InsightIntentPage", true),
        ("@Component", false),
        ("@ComponentV2", false),
        ("@CustomDialog", false),
        ("@Entry\n@Component", false),
        ("@ComponentV2\n@Entry", false),
    ] {
        let source = if decorators.is_empty() {
            format!("struct Index {{\n{body}")
        } else {
            format!("{decorators}\nstruct Index {{\n{body}")
        };
        for api_version in [11, 26] {
            let diagnostics = arkui_with_api_version(&source, api_version);
            let warnings: Vec<&Diagnostic> = diagnostics
                .iter()
                .filter(|diagnostic| {
                    diagnostic.code == DiagnosticCode::ArkUiMainStructMissingDecorators
                })
                .collect();
            match expected {
                true => {
                    assert_eq!(warnings.len(), 1, "{decorators:?} API {api_version}");
                    let name = at(&source, "Index", 0);
                    assert_eq!(
                        spans(&[warnings[0].clone()]),
                        vec![(
                            DiagnosticCode::ArkUiMainStructMissingDecorators,
                            name.0,
                            name.1
                        )],
                        "{decorators:?}"
                    );
                    assert_eq!(warnings[0].severity, Severity::Warning);
                    assert_eq!(
                        warnings[0].message,
                        format!("{MAIN_DECORATOR_MESSAGE}Index'.")
                    );
                }
                false => assert!(
                    warnings.is_empty(),
                    "{decorators:?} is a main decorator: {warnings:?}"
                ),
            }
        }
    }
}

/// Probes `a02`/`a16`/`a20`/`a21`/`a22`/`a28`: the warning reaches
/// namespace members, function-body structs, exported structs, and every
/// struct of a file; only struct-level decorators count (a `@State` member
/// does not).
#[test]
fn main_struct_missing_decorators_covers_nested_and_exported_structs() {
    let nested =
        "namespace N {\n  struct Inner {\n    build() {\n      Column() {}\n    }\n  }\n}\n";
    assert_eq!(
        spans(&arkui_with_api_version(nested, 26)),
        vec![
            (
                DiagnosticCode::ArkUiMainStructMissingDecorators,
                at(nested, "Inner", 0).0,
                at(nested, "Inner", 0).1
            ),
            (
                DiagnosticCode::ArkUiStructMissingDecorator,
                at(nested, "Inner", 0).0,
                at(nested, "Inner", 0).1
            ),
        ]
    );

    let in_function =
        "function f() {\n  struct Inner {\n    build() {\n      Column() {}\n    }\n  }\n}\n";
    assert!(spans(&arkui_with_api_version(in_function, 26)).contains(&(
        DiagnosticCode::ArkUiMainStructMissingDecorators,
        at(in_function, "Inner", 0).0,
        at(in_function, "Inner", 0).1
    )));

    let exported = "export struct Named {\n  build() {\n    Column() {}\n  }\n}\n";
    assert!(spans(&arkui_with_api_version(exported, 26)).contains(&(
        DiagnosticCode::ArkUiMainStructMissingDecorators,
        at(exported, "Named", 0).0,
        at(exported, "Named", 0).1
    )));

    let default_export = "export default struct Named {\n  build() {\n    Column() {}\n  }\n}\n";
    assert!(
        spans(&arkui_with_api_version(default_export, 26)).contains(&(
            DiagnosticCode::ArkUiMainStructMissingDecorators,
            at(default_export, "Named", 0).0,
            at(default_export, "Named", 0).1
        ))
    );

    let member_decorated =
        "struct Index {\n  @State x: number = 1;\n  build() {\n    Column() {}\n  }\n}\n";
    assert!(
        spans(&arkui_with_api_version(member_decorated, 26)).contains(&(
            DiagnosticCode::ArkUiMainStructMissingDecorators,
            at(member_decorated, "Index", 0).0,
            at(member_decorated, "Index", 0).1
        ))
    );
}

/// Probes `a17`-`a19`: the warning hooks `StructDeclaration` only, so a
/// `class` or `interface` stays silent even without decorators.
#[test]
fn main_struct_missing_decorators_ignores_classes_and_interfaces() {
    for source in [
        "class Index {\n}\n",
        "class Index {\n  build() {\n  }\n}\n",
        "interface Index {\n}\n",
        "interface Index {\n  build(): void;\n}\n",
    ] {
        assert!(
            spans(&arkui_with_api_version(source, 26)).is_empty(),
            "the reference is silent for {source:?}"
        );
    }
}

// ------------------------------------------------- 7013 structNoCustomDecorator

/// Probes `a05`-`a09`, `a30`: `structNoCustomDecorator` (warning) is one
/// report **per struct decorator** the reference does not accept for the SDK
/// API level, anchored on the whole decorator span, argument list included;
/// the message names the struct.
#[test]
fn struct_no_custom_decorator_reports_each_decorator_span() {
    for (decorator, span) in [
        ("@Foo", "@Foo"),
        ("@Foo()", "@Foo()"),
        ("@Foo(1, 'x')", "@Foo(1, 'x')"),
        ("@Observed", "@Observed"),
        ("@AnimatableExtend(Text)", "@AnimatableExtend(Text)"),
    ] {
        let source =
            format!("{decorator}\nstruct Index {{\n  build() {{\n    Column() {{}}\n  }}\n}}\n");
        let diagnostics = decorator_rules(arkui_with_api_version(&source, 26));
        let reported: Vec<&Diagnostic> = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::ArkUiStructNoCustomDecorator)
            .collect();
        assert_eq!(reported.len(), 1, "{decorator}: {diagnostics:?}");
        assert_eq!(reported[0].severity, Severity::Warning);
        assert_eq!(
            reported[0].message,
            format!("{NO_CUSTOM_DECORATOR_MESSAGE}Index' use invalid decorator.")
        );
        let (start, end) = at(&source, span, 0);
        assert_eq!(
            (
                u32::from(reported[0].range.start()),
                u32::from(reported[0].range.end())
            ),
            (start, end),
            "the anchor is the whole decorator for {decorator}"
        );
    }

    // Probe `a30`: two unknown decorators are two independent reports.
    let two = "@Foo\n@Bar\nstruct Index {\n  build() {\n    Column() {}\n  }\n}\n";
    assert_eq!(
        spans(&decorator_rules(arkui_with_api_version(two, 26))),
        vec![
            (
                DiagnosticCode::ArkUiStructNoCustomDecorator,
                at(two, "@Foo", 0).0,
                at(two, "@Foo", 0).1
            ),
            (
                DiagnosticCode::ArkUiStructNoCustomDecorator,
                at(two, "@Bar", 0).0,
                at(two, "@Bar", 0).1
            ),
            (
                DiagnosticCode::ArkUiStructMissingDecorator,
                at(two, "Index", 0).0,
                at(two, "Index", 0).1
            ),
        ]
    );

    // Probe `a24`/`c6`: an accepted decorator next to an unknown one is
    // silent, and only the unknown decorator is reported.
    for source in [
        "@Foo\n@Component\nstruct Index {\n  build() {\n    Column() {}\n  }\n}\n",
        "@Entry\n@Foo\nstruct Index {\n  build() {\n    Column() {}\n  }\n}\n",
    ] {
        assert_eq!(
            spans(&decorator_rules(arkui_with_api_version(source, 26))),
            vec![(
                DiagnosticCode::ArkUiStructNoCustomDecorator,
                at(source, "@Foo", 0).0,
                at(source, "@Foo", 0).1
            )],
            "{source:?}"
        );
    }
}

/// Probes `b-11-*`-`b-20-*` and `d-13`/`d-15`/`d-19`: the accepted
/// decorator list grows with the SDK API level — `@ComponentV2` from 12,
/// `@ReusableV2` from 16, `@InsightIntentPage` from 20 — so the same source
/// flips between silence and a warning.
#[test]
fn struct_no_custom_decorator_follows_the_api_dependent_accept_list() {
    let source = |decorator: &str| {
        format!("{decorator}\nstruct Index {{\n  build() {{\n    Column() {{}}\n  }}\n}}\n")
    };
    let reports = |decorator: &str, api_version: u32| -> bool {
        decorator_rules(arkui_with_api_version(&source(decorator), api_version))
            .iter()
            .any(|diagnostic| diagnostic.code == DiagnosticCode::ArkUiStructNoCustomDecorator)
    };

    for (decorator, reporting_apis) in [
        ("@ComponentV2", vec![9, 11]),
        ("@ReusableV2", vec![9, 11, 12, 13, 15]),
        ("@InsightIntentPage", vec![9, 11, 12, 13, 15, 16, 19]),
    ] {
        for api_version in [9, 11, 12, 13, 15, 16, 19, 20, 26] {
            assert_eq!(
                reports(decorator, api_version),
                reporting_apis.contains(&api_version),
                "{decorator} at API {api_version}"
            );
        }
    }

    // The five classic decorators are accepted on every level.
    for decorator in [
        "@Entry",
        "@Preview",
        "@Component",
        "@CustomDialog",
        "@Reusable",
    ] {
        for api_version in [9, 11, 12, 13, 15, 16, 19, 20, 26] {
            assert!(
                !reports(decorator, api_version),
                "{decorator} at API {api_version}"
            );
        }
    }
}

/// The custom-decorator list is API-gated as well: without SDK metadata the
/// reference session reports nothing at all, so the Rust stage stays silent.
#[test]
fn struct_no_custom_decorator_is_silent_without_a_known_sdk_level() {
    let source = "@Foo\nstruct Index {\n  build() {\n    Column() {}\n  }\n}\n";
    let diagnostics = arkui_full(source);
    assert_eq!(
        spans(&diagnostics),
        vec![(
            DiagnosticCode::ArkUiMainStructMissingDecorators,
            at(source, "Index", 0).0,
            at(source, "Index", 0).1
        )],
        "only the API-independent warning remains: {diagnostics:?}"
    );
}

// ------------------------------------ 7014 structMissingDecorator (pre-API-12)

/// Probes `b-11-bare`, `b-11-foo`, `b-11-observed`, `c2`: below API 12 the
/// reference switches the `struct-missing-decorator` rule to the legacy
/// `structMissingDecorator` id and a two-decorator message, at the same
/// error severity and struct-name anchor; the API12 id is never emitted
/// there (they are mutually exclusive).
#[test]
fn pre_api12_struct_missing_decorator_uses_the_legacy_id_and_message() {
    let source = "struct Index {\n  build() {\n    Column() {}\n  }\n}\n";
    let name = at(source, "Index", 0);
    for api_version in [9, 11] {
        let diagnostics = arkui_with_api_version(source, api_version);
        assert_eq!(
            spans(&diagnostics),
            vec![
                (
                    DiagnosticCode::ArkUiMainStructMissingDecorators,
                    name.0,
                    name.1
                ),
                (
                    DiagnosticCode::ArkUiStructMissingDecoratorPreApi12,
                    name.0,
                    name.1
                ),
            ],
            "API {api_version}"
        );
        assert!(
            !spans(&diagnostics)
                .iter()
                .any(|(code, _, _)| { *code == DiagnosticCode::ArkUiStructMissingDecorator }),
            "the API12 id is not emitted below API 12"
        );
        assert_eq!(diagnostics[1].severity, Severity::Error);
        assert_eq!(
            diagnostics[1].message,
            format!("{LEGACY_DECORATOR_MESSAGE}Index'.")
        );
    }
}

/// Probes `b-11-componentv2`: at API 11 `@ComponentV2` suppresses the
/// legacy `structMissingDecorator` (it is in the rule's whitelist) while
/// `structNoCustomDecorator` flags it (the API-11 accept list predates
/// `@ComponentV2`), so only the warning is emitted.
#[test]
fn pre_api12_componentv2_is_whitelisted_for_one_rule_and_invalid_for_the_other() {
    let source = "@ComponentV2\nstruct Index {\n  build() {\n    Column() {}\n  }\n}\n";
    assert_eq!(
        spans(&decorator_rules(arkui_with_api_version(source, 11))),
        vec![(
            DiagnosticCode::ArkUiStructNoCustomDecorator,
            at(source, "@ComponentV2", 0).0,
            at(source, "@ComponentV2", 0).1
        )]
    );
    assert!(
        decorator_rules(arkui_with_api_version(source, 12)).is_empty(),
        "at API 12 the same decorator is accepted everywhere"
    );
}

// ------------------------------------------------------------ rule combinations

/// Probes `a25`/`a26`/`a27`/`c7`: the decorator warning family, the build
/// parameter rule and the API-gated error coexist; `finalize` keeps their
/// order stable (by start offset, then code), which differs from the
/// reference's emission order (`structNoCustomDecorator`,
/// `structMissingDecoratorAPI12`, `mainStructMissingDecorators`,
/// `noParamsForBuildFunction` — see the stage doc comment).
#[test]
fn decorator_and_build_rules_coexist_with_a_stable_order() {
    let bare = "struct Index {\n  build(a: number) {\n    Column() {}\n  }\n}\n";
    assert_eq!(
        arkui_with_api_version(bare, 26),
        vec![
            Diagnostic::new(
                DiagnosticCode::ArkUiMainStructMissingDecorators,
                Severity::Warning,
                arkts_lsp::text::TextRange::new(
                    at(bare, "Index", 0).0.into(),
                    at(bare, "Index", 0).1.into()
                ),
                format!("{MAIN_DECORATOR_MESSAGE}Index'."),
            ),
            Diagnostic::new(
                DiagnosticCode::ArkUiStructMissingDecorator,
                Severity::Error,
                arkts_lsp::text::TextRange::new(
                    at(bare, "Index", 0).0.into(),
                    at(bare, "Index", 0).1.into()
                ),
                format!("{MAIN_DECORATOR_MESSAGE}Index'."),
            ),
            Diagnostic::new(
                DiagnosticCode::ArkUiBuildWithParameters,
                Severity::Error,
                arkts_lsp::text::TextRange::new(
                    at(bare, "a: number", 0).0.into(),
                    at(bare, "a: number", 0).1.into()
                ),
                BUILD_PARAMETERS_MESSAGE,
            ),
        ]
    );

    let observed = "@Observed\nstruct Index {\n  build(a: number) {\n    Column() {}\n  }\n}\n";
    assert_eq!(
        spans(&arkui_with_api_version(observed, 26)),
        vec![
            (
                DiagnosticCode::ArkUiStructNoCustomDecorator,
                at(observed, "@Observed", 0).0,
                at(observed, "@Observed", 0).1
            ),
            (
                DiagnosticCode::ArkUiMainStructMissingDecorators,
                at(observed, "Index", 0).0,
                at(observed, "Index", 0).1
            ),
            (
                DiagnosticCode::ArkUiStructMissingDecorator,
                at(observed, "Index", 0).0,
                at(observed, "Index", 0).1
            ),
            (
                DiagnosticCode::ArkUiBuildWithParameters,
                at(observed, "a: number", 0).0,
                at(observed, "a: number", 0).1
            ),
        ]
    );
}

/// Recovery: damaged declarations before a later struct never hide its
/// decorator warnings, and every anchored range stays inside the file.
#[test]
fn decorator_rule_family_recovery_is_bounded_and_keeps_later_declarations() {
    let malformed = "@Foo({{\nstruct Broken {\n  build() {\n";
    let length = malformed.len() as u32;
    for diagnostic in arkui_with_api_version(malformed, 26) {
        let (start, end) = (
            u32::from(diagnostic.range.start()),
            u32::from(diagnostic.range.end()),
        );
        assert!(
            start <= end && end <= length,
            "bounded range: {diagnostic:?}"
        );
    }

    let later = "@Extend(,)\nfunction broken() {\n}\n@Foo\nstruct Later {\n  build() {\n    Column() {}\n  }\n}\n";
    assert_eq!(
        spans(&arkui_with_api_version(later, 26)),
        vec![
            (
                DiagnosticCode::ArkUiExtendArgumentCount,
                at(later, "@Extend(,)", 0).0,
                at(later, "@Extend(,)", 0).1
            ),
            (
                DiagnosticCode::ArkUiStructNoCustomDecorator,
                at(later, "@Foo", 0).0,
                at(later, "@Foo", 0).1
            ),
            (
                DiagnosticCode::ArkUiMainStructMissingDecorators,
                at(later, "Later", 0).0,
                at(later, "Later", 0).1
            ),
            (
                DiagnosticCode::ArkUiStructMissingDecorator,
                at(later, "Later", 0).0,
                at(later, "Later", 0).1
            ),
        ],
        "the malformed decorator list does not swallow the later struct"
    );
}

// ------------------------------------------------------- noParamsForBuildFunction

/// The reference message for `noParamsForBuildFunction` (probe: `nb-02`),
/// shared by every assertion below.
const BUILD_PARAMETERS_MESSAGE: &str = "The 'build' method can not have arguments.";
/// The reference message for `structMissingDecoratorAPI12` (probe `smd-01`;
/// the struct name is interpolated).
const STRUCT_DECORATOR_MESSAGE: &str =
    "Decorator '@Component', '@ComponentV2', or '@CustomDialog' is missing for struct '";

/// Probe `nb-02`: a `build(a: number)` in an `@Entry @Component struct` is
/// one `noParamsForBuildFunction` error anchored on the **parameter** span
/// (not on the method, the name, or the list).
#[test]
fn build_with_a_parameter_reports_the_parameter_span() {
    let source =
        "@Entry\n@Component\nstruct Page {\n  build(a: number) {\n    Column() {}\n  }\n}\n";
    let diagnostics = arkui_full(source);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic.code, DiagnosticCode::ArkUiBuildWithParameters);
    assert_eq!(diagnostic.severity, Severity::Error);
    assert_eq!(diagnostic.message, BUILD_PARAMETERS_MESSAGE);
    let parameter = at(source, "a: number", 0);
    assert_eq!(
        (
            u32::from(diagnostic.range.start()),
            u32::from(diagnostic.range.end())
        ),
        parameter,
        "the anchor is the parameter span, not the method"
    );
}

/// Probe `nb-03`, `nb-04`, `nb-05`, `nb-06`, `nb-07`, `nb-08`, `nb-09`,
/// `nb-20`: the rule fires once per parameter and the span is the exact
/// parameter node — `?`, `...`, the type annotation, and the default
/// initializer included, leading comments excluded.
#[test]
fn build_parameter_spans_cover_every_parameter_shape() {
    let cases: &[(&str, &[&str])] = &[
        (
            "@Component\nstruct Page {\n  build(a: number, b: string) {\n    Column() {}\n  }\n}\n",
            &["a: number", "b: string"],
        ),
        (
            "@Component\nstruct Page {\n  build(a?: number) {\n    Column() {}\n  }\n}\n",
            &["a?: number"],
        ),
        (
            "@Component\nstruct Page {\n  build(...rest: number[]) {\n    Column() {}\n  }\n}\n",
            &["...rest: number[]"],
        ),
        (
            "@Component\nstruct Page {\n  build(a: number = 1) {\n    Column() {}\n  }\n}\n",
            &["a: number = 1"],
        ),
        (
            "@Component\nstruct Page {\n  build({ a }: { a: number }) {\n    Column() {}\n  }\n}\n",
            &["{ a }: { a: number }"],
        ),
        (
            "@Component\nstruct Page {\n  build(input) {\n    Column() {}\n  }\n}\n",
            &["input"],
        ),
        (
            "@Component\nstruct Page {\n  build(/* p */ a: number) {\n    Column() {}\n  }\n}\n",
            &["a: number"],
        ),
        (
            "@Component\nstruct Page {\n  static build(a: number) {\n    Column() {}\n  }\n}\n",
            &["a: number"],
        ),
        (
            "namespace N {\n  @Component\n  struct Page {\n    build(a: number) {\n      Column() {}\n    }\n  }\n}\n",
            &["a: number"],
        ),
    ];
    for (source, needles) in cases {
        let expected: Vec<(DiagnosticCode, u32, u32)> = needles
            .iter()
            .map(|needle| {
                let (start, end) = at(source, needle, 0);
                (DiagnosticCode::ArkUiBuildWithParameters, start, end)
            })
            .collect();
        assert_eq!(arkui(source), expected, "source {source:?}");
    }
}

/// Probes `nb-10` (`@Component` only), `nb-11` (no decorator), `nb-12`
/// (`@Entry` only), `nb-17` (namespace member), `nb-21` (`@ComponentV2`),
/// `nb-22` (`@Builder`-decorated member): the rule is about a `build`
/// *method of a struct* and ignores which decorators the struct carries.
#[test]
fn build_with_parameters_fires_for_every_struct_decorator_shape() {
    let body = "  build(a: number) {\n    Column() {}\n  }\n}\n";
    for prefix in [
        "@Component\nstruct Page {\n",
        "struct Page {\n",
        "@Entry\nstruct Page {\n",
        "@ComponentV2\nstruct Page {\n",
        "@Component\nstruct Page {\n  @Builder\n",
    ] {
        let source = format!("{prefix}{body}");
        assert_eq!(
            new_rules(arkui_full(&source)).len(),
            1,
            "the reference reports the struct shape {prefix:?}: {:?}",
            arkui_full(&source)
        );
    }
}

/// Probes `nb-01`, `nb-13`, `nb-14`, `nb-15`, `nb-16`, `nb-18`, `nb-19`: the
/// reference is silent for a parameterless `build()`, for a `class` (even a
/// decorated one), for a top-level function or arrow named `build`, and for a
/// `build` *field* holding an arrow function.
#[test]
fn parameterless_build_and_non_method_build_are_silent() {
    for source in [
        "@Entry\n@Component\nstruct Page {\n  build() {\n    Column() {}\n  }\n}\n",
        "@Component\nclass Page {\n  build(a: number) {\n  }\n}\n",
        "class Page {\n  build(a: number) {\n  }\n}\n",
        "function build(a: number) {\n}\n",
        "const build = (a: number) => {\n};\n",
        "@Builder\nfunction build(a: number) {\n}\n",
        "struct Page {\n  build = (a: number) => {\n  };\n}\n",
    ] {
        assert!(
            new_rules(arkui_full(source)).is_empty(),
            "the reference is silent for {source:?}: {:?}",
            arkui_full(source)
        );
    }
}

/// Recovery: a truncated parameter list still reports inside bounded ranges,
/// and a malformed declaration before a later one never hides the later
/// struct's own diagnostics.
#[test]
fn build_parameters_recovery_is_bounded_and_keeps_later_declarations() {
    let truncated = "@Component\nstruct Broken {\n  build(input: number\n";
    let length = truncated.len() as u32;
    let diagnostics = arkui_full(truncated);
    assert!(
        !diagnostics.is_empty(),
        "the truncated parameter list still reports"
    );
    for diagnostic in &diagnostics {
        let (start, end) = (
            u32::from(diagnostic.range.start()),
            u32::from(diagnostic.range.end()),
        );
        assert!(
            start <= end && end <= length,
            "bounded range: {diagnostic:?}"
        );
    }

    let later = "@Extend(,)\nfunction broken() {\n}\nstruct Later {\n  build() {\n    Column() {}\n  }\n}\n";
    let name = at(later, "Later", 0);
    assert!(
        arkui_with_api_version(later, 26).iter().any(|diagnostic| {
            diagnostic.code == DiagnosticCode::ArkUiStructMissingDecorator
                && (
                    u32::from(diagnostic.range.start()),
                    u32::from(diagnostic.range.end()),
                ) == name
        }),
        "the malformed decorator argument list does not swallow the later struct"
    );
}

// --------------------------------------------------- structMissingDecoratorAPI12

/// Probe `smd-01`/`smd-03`/`smd-05` (project variants, SDK API 12+): a
/// `struct` without any accepted struct decorator reports
/// `structMissingDecoratorAPI12` (error) anchored on the struct **name**.
#[test]
fn undecorated_struct_reports_the_missing_decorator_on_the_name() {
    let source = "struct Index {\n  build() {\n    Column() {}\n  }\n}\n";
    let name = at(source, "Index", 0);
    for api_version in [12, 13, 16, 20, 26] {
        let diagnostics = arkui_with_api_version(source, api_version);
        // The reference emits the API12 error and the warning together
        // (probe `a01`); our finalize sorts equal ranges by code, so 7003
        // comes first.
        assert_eq!(
            spans(&diagnostics),
            vec![
                (
                    DiagnosticCode::ArkUiMainStructMissingDecorators,
                    name.0,
                    name.1
                ),
                (DiagnosticCode::ArkUiStructMissingDecorator, name.0, name.1),
            ],
            "API {api_version}"
        );
        assert_eq!(
            diagnostics[1].message,
            format!("{STRUCT_DECORATOR_MESSAGE}Index'.")
        );
        assert_eq!(
            diagnostics
                .iter()
                .map(|diagnostic| diagnostic.severity)
                .collect::<Vec<_>>(),
            vec![Severity::Warning, Severity::Error]
        );
        assert_eq!(
            diagnostics[0].message,
            format!("{STRUCT_DECORATOR_MESSAGE}Index'."),
            "both ids share the reference message text"
        );
    }
}

/// Probes `api-bare` under SDK roots whose `sdk-pkg.json` reports API 9 and
/// API 11: at API < 12 the reference emits the *other* rule
/// (`structMissingDecorator`, not implemented here), and a session without an
/// SDK index reports nothing at all (`unknown-sdk-bare`, indexTime 0). The
/// Rust stage stays silent in both cases rather than guessing.
#[test]
fn struct_missing_decorator_is_silent_below_api12_and_without_an_sdk() {
    let source = "struct Index {\n  build() {\n    Column() {}\n  }\n}\n";
    let name = at(source, "Index", 0);
    for api_version in [9, 11] {
        // The pre-API-12 branch uses the legacy `structMissingDecorator` id;
        // the API12 error is not emitted there (they are mutually exclusive).
        assert_eq!(
            spans(&arkui_with_api_version(source, api_version)),
            vec![
                (
                    DiagnosticCode::ArkUiMainStructMissingDecorators,
                    name.0,
                    name.1
                ),
                (
                    DiagnosticCode::ArkUiStructMissingDecoratorPreApi12,
                    name.0,
                    name.1
                ),
            ],
            "API {api_version}"
        );
    }
    assert_eq!(
        spans(&arkui_full(source)),
        vec![(
            DiagnosticCode::ArkUiMainStructMissingDecorators,
            name.0,
            name.1
        )],
        "without SDK metadata the API-gated family stays silent"
    );
}

/// Probes `smd-10`, `smd-11`, `smd-12`, `smd-13`, `smd-23`, `whitelist-*`:
/// the reference's accepted struct decorators are exactly `@Entry`,
/// `@Component`, `@ComponentV2`, `@Preview`, `@CustomDialog`, and
/// `@Reusable`, each with or without an argument list. An unknown (`@Foo`) or
/// non-struct decorator does not suppress the rule.
#[test]
fn accepted_struct_decorators_suppress_the_rule() {
    for decorator in [
        "@Component",
        "@ComponentV2",
        "@Entry",
        "@Reusable",
        "@Preview",
        "@CustomDialog",
        "@Entry({ routeName: 'x' })",
        "@Preview({ title: 'x' })",
        "@CustomDialog({ controller: this.ctrl })",
        "@Component({ freezeWhenInactive: true })",
    ] {
        let source =
            format!("{decorator}\nstruct Index {{\n  build() {{\n    Column() {{}}\n  }}\n}}\n");
        assert!(
            new_rules(arkui_with_api_version(&source, 26)).is_empty(),
            "the reference accepts {decorator}: {:?}",
            arkui_with_api_version(&source, 26)
        );
    }

    for decorator in ["@Foo", "@AnimatableExtend(Text)", "@Observed"] {
        let source =
            format!("{decorator}\nstruct Index {{\n  build() {{\n    Column() {{}}\n  }}\n}}\n");
        assert_eq!(
            new_rules(arkui_with_api_version(&source, 26)).len(),
            1,
            "the reference does not accept {decorator}"
        );
    }
}

/// Probes `smd-01`, `smd-20`, `smd-21`, `smd-22`: the rule covers namespace
/// members, exported structs, several structs in one file (one report each),
/// and reaches structs declared anywhere in the file.
#[test]
fn struct_missing_decorator_covers_namespace_export_and_multiple_structs() {
    let namespaced =
        "namespace N {\n  struct Index {\n    build() {\n      Column() {}\n    }\n  }\n}\n";
    let namespaced_name = at(namespaced, "Index", 0);
    assert_eq!(
        arkui_with_api_version(namespaced, 26),
        vec![
            Diagnostic::new(
                DiagnosticCode::ArkUiMainStructMissingDecorators,
                Severity::Warning,
                arkts_lsp::text::TextRange::new(namespaced_name.0.into(), namespaced_name.1.into()),
                format!("{STRUCT_DECORATOR_MESSAGE}Index'."),
            ),
            Diagnostic::new(
                DiagnosticCode::ArkUiStructMissingDecorator,
                Severity::Error,
                arkts_lsp::text::TextRange::new(namespaced_name.0.into(), namespaced_name.1.into()),
                format!("{STRUCT_DECORATOR_MESSAGE}Index'."),
            ),
        ]
    );

    let exported = "export struct Index {\n  build() {\n    Column() {}\n  }\n}\n";
    let exported_name = at(exported, "Index", 0);
    assert_eq!(
        spans(&arkui_with_api_version(exported, 26)),
        vec![
            (
                DiagnosticCode::ArkUiMainStructMissingDecorators,
                exported_name.0,
                exported_name.1
            ),
            (
                DiagnosticCode::ArkUiStructMissingDecorator,
                exported_name.0,
                exported_name.1
            ),
        ]
    );

    let two = "struct A {\n  build() {\n    Column() {}\n  }\n}\n\nstruct B {\n  build() {\n    Column() {}\n  }\n}\n";
    assert_eq!(
        spans(&arkui_with_api_version(two, 26)),
        vec![
            (
                DiagnosticCode::ArkUiMainStructMissingDecorators,
                at(two, "A", 0).0,
                at(two, "A", 0).1
            ),
            (
                DiagnosticCode::ArkUiStructMissingDecorator,
                at(two, "A", 0).0,
                at(two, "A", 0).1
            ),
            (
                DiagnosticCode::ArkUiMainStructMissingDecorators,
                at(two, "B", 0).0,
                at(two, "B", 0).1
            ),
            (
                DiagnosticCode::ArkUiStructMissingDecorator,
                at(two, "B", 0).0,
                at(two, "B", 0).1
            ),
        ]
    );
}

/// Probes `smd-17`, `smd-18`: the reference rule hooks `StructDeclaration`
/// only, so a `class` or `interface` is silent even at API 26.
#[test]
fn class_and_interface_never_report_the_struct_decorator_rule() {
    for source in [
        "class Index {\n}\n",
        "class Index {\n  build() {\n  }\n}\n",
        "interface Index {\n}\n",
        "interface Index {\n  build(): void;\n}\n",
    ] {
        assert!(
            new_rules(arkui_with_api_version(source, 26)).is_empty(),
            "the reference is silent for {source:?}"
        );
    }
}

/// Recovery: a malformed struct head keeps the file diagnosable and the
/// anchored range bounded; the following struct is still reported.
#[test]
fn struct_missing_decorator_recovery_keeps_later_declarations() {
    let source = "struct Broken {\n  build() {\n    Column() {}\n\nstruct Later {\n  build() {\n    Column() {}\n  }\n}\n";
    let diagnostics = arkui_with_api_version(source, 26);
    let length = source.len() as u32;
    for diagnostic in &diagnostics {
        let (start, end) = (
            u32::from(diagnostic.range.start()),
            u32::from(diagnostic.range.end()),
        );
        assert!(
            start <= end && end <= length,
            "bounded range: {diagnostic:?}"
        );
    }
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.code == DiagnosticCode::ArkUiStructMissingDecorator
                && u32::from(diagnostic.range.start()) == at(source, "Later", 0).0
        }),
        "the later struct is still reported: {diagnostics:?}"
    );
}

/// The two new rules follow the same gating as the rest of the stage: ArkTS
/// with `SyntaxFeature::ArkUiDsl` on, TypeScript documents and feature-off
/// ArkTS source roots never receive them.
#[test]
fn new_arkui_rules_require_arkts_with_the_arkui_dsl_feature() {
    use arkts_lsp::base_db::{SourceRootConfig, SourceRootId};
    use arkts_lsp::syntax::SyntaxFeature;

    let source = "struct Page {\n  build(a: number) {\n    Column() {}\n  }\n}\n";
    let ts_uri = "file:///workspace/project/page.ts";

    let with_api_26_sdk = || {
        let dir = tempfile::tempdir().expect("temporary SDK root");
        let default = dir.path().join("default");
        std::fs::create_dir_all(&default).expect("SDK default directory");
        std::fs::write(
            default.join("sdk-pkg.json"),
            "{\"data\":{\"apiVersion\":\"26\",\"platformVersion\":\"26.0.0\"}}",
        )
        .expect("sdk-pkg.json");
        Arc::new(SdkModel::new(dir.path().to_path_buf()))
    };

    let arkui_codes = |host: &AnalysisHost, uri: &str| -> Vec<DiagnosticCode> {
        internal_diagnostics(&host.snapshot(), uri)
            .into_iter()
            .filter(|diagnostic| (7001..=7016).contains(&diagnostic.code.number()))
            .map(|diagnostic| diagnostic.code)
            .collect()
    };

    let mut host = AnalysisHost::new(project(), with_api_26_sdk());
    host.open(Document::from_lsp(ts_uri, "typescript", 1, source));
    assert!(
        arkui_codes(&host, ts_uri).is_empty(),
        "a TypeScript document never receives ArkUI rules"
    );

    let mut host = AnalysisHost::new(project(), with_api_26_sdk());
    let root = SourceRootId::from_raw(1);
    host.open(Document::from_lsp(URI, "arkts", 1, source));
    host.set_file_source_root(URI, root);
    host.set_source_root_config(
        root,
        SourceRootConfig {
            syntax_features: SourceRootConfig::arkts()
                .syntax_features
                .without(SyntaxFeature::ArkUiDsl),
            ..SourceRootConfig::arkts()
        },
    );
    assert!(
        arkui_codes(&host, URI).is_empty(),
        "feature-off ArkTS suppresses the ArkUI stage"
    );

    let mut host = AnalysisHost::new(project(), with_api_26_sdk());
    host.open(Document::from_lsp(URI, "arkts", 1, source));
    let codes = arkui_codes(&host, URI);
    assert!(
        codes.contains(&DiagnosticCode::ArkUiBuildWithParameters)
            && codes.contains(&DiagnosticCode::ArkUiStructMissingDecorator)
            && codes.contains(&DiagnosticCode::ArkUiMainStructMissingDecorators),
        "the same source with the feature enabled reports the whole family: {codes:?}"
    );
}

// ------------------------------------------------------------------ clean + recovery

/// Severity parity with the reference probe (gap plan §9.16 P2): `@Entry` on a
/// struct without `@Component` is the reference `etsLint` rule
/// `mainStructMissingDecorators`, which DevEco 26.0.0.821 `standardIndex`
/// reports with `severity: 2` (Warning) — not the error the historical 7003
/// carried. Every other ArkUI rule stays an error, locked here so relaxing one
/// is a deliberate change rather than a drive-by edit.
#[test]
fn entry_without_component_is_a_warning_and_the_other_rules_stay_errors() {
    use arkts_lsp::analysis::diagnostics::Severity;

    // `@Entry struct` without `@Component` and without `build()` is the
    // reference's `mainStructMissingDecorators` (Warning) plus
    // `requireBuildFunction` (Error) on the same name span — never a duplicate
    // entry (7006 needs a second `@Entry`) or a non-struct decorator (7005).
    let entry = diagnostics_for("@Entry\nstruct Page {\n}\n");
    assert_eq!(
        entry
            .iter()
            .map(|diagnostic| (diagnostic.code, diagnostic.severity))
            .collect::<Vec<_>>(),
        vec![
            (DiagnosticCode::ArkUiStructMissingBuild, Severity::Error),
            (
                DiagnosticCode::ArkUiMainStructMissingDecorators,
                Severity::Warning
            ),
        ]
    );

    for (source, code) in [
        (
            "@Component\nstruct Page {\n}\n",
            DiagnosticCode::ArkUiStructMissingBuild,
        ),
        (
            "@Entry\nclass C {\n}\n",
            DiagnosticCode::ArkUiDecoratorOnNonStruct,
        ),
        (
            "@Entry\nstruct A {\n}\n@Entry\n@Component\nstruct B {\n  build() {\n  }\n}\n",
            DiagnosticCode::ArkUiDuplicateEntry,
        ),
        (
            "@Component\nstruct A {\n  build() {\n  }\n  build() {\n  }\n}\n",
            DiagnosticCode::ArkUiDuplicateBuild,
        ),
        (
            "@Styles\nfunction styled(a: number) {\n}\n",
            DiagnosticCode::ArkUiStylesWithParameters,
        ),
        (
            "@Component\nstruct A {\n  build() {\n  }\n}\nclass C {\n  @Extend(Text)\n  m() {\n  }\n}\n",
            DiagnosticCode::ArkUiExtendOutsideGlobalScope,
        ),
        (
            "@Extend()\nfunction styled() {\n}\n",
            DiagnosticCode::ArkUiExtendArgumentCount,
        ),
    ] {
        let found = diagnostics_for(source);
        let diagnostic = found
            .iter()
            .find(|diagnostic| diagnostic.code == code)
            .unwrap_or_else(|| panic!("{code:?} missing from {found:?}"));
        assert_eq!(
            diagnostic.severity,
            Severity::Error,
            "{code:?} keeps the error severity"
        );
    }
}

/// The same 7003 answer through the LSP conversion the server publishes:
/// severity `2` (`DiagnosticSeverity::WARNING`), code 7003, source `arkts`.
#[test]
fn entry_without_component_publishes_warning_severity_over_lsp() {
    use arkts_lsp::features::diagnostics::{document_diagnostics, to_lsp_diagnostic};

    let source = "@Entry\nstruct Page {\n}\n";
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::from_lsp(URI, "arkts", 1, source));
    let snapshot = host.snapshot();

    let (_, published) = document_diagnostics(&snapshot, URI, None);
    let warning = published
        .iter()
        .find(|diagnostic| diagnostic.code == Some(lsp_types::NumberOrString::Number(7003)))
        .unwrap_or_else(|| panic!("7003 missing from {published:?}"));
    assert_eq!(
        warning.severity,
        Some(lsp_types::DiagnosticSeverity::WARNING)
    );
    assert_eq!(
        published
            .iter()
            .find(|diagnostic| diagnostic.code == Some(lsp_types::NumberOrString::Number(7001)))
            .and_then(|diagnostic| diagnostic.severity),
        Some(lsp_types::DiagnosticSeverity::ERROR),
        "the missing build stays an error next to the warning: {published:?}"
    );

    // The internal → LSP mapping is the only severity channel (no per-rule
    // override downstream), so the direct mapping answers the same.
    let internal = diagnostics_for(source);
    let warning = internal
        .iter()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::ArkUiMainStructMissingDecorators)
        .expect("7003 report");
    let mapped = to_lsp_diagnostic(snapshot.document(URI).expect("open document"), warning);
    assert_eq!(
        mapped.severity,
        Some(lsp_types::DiagnosticSeverity::WARNING)
    );
}

#[test]
fn clean_component_shapes_have_no_arkui_diagnostics() {
    let source = "@Entry\n@Component\nstruct Page {\n  @State count: number = 0;\n\n  build() {\n    Column() {\n      Text('hi')\n    }\n  }\n}\n";
    assert!(arkui(source).is_empty(), "{:?}", arkui(source));
}

#[test]
fn exported_entry_struct_waits_for_a_known_compile_level() {
    let source = "@Entry\n@Component\nexport struct Page {\n  build() {}\n}\n";
    let parsed = parse(source);
    let unknown = arkui_diagnostics(&parsed.module, source, None);
    assert!(
        !unknown
            .iter()
            .any(|diagnostic| diagnostic.code == DiagnosticCode::ArkUiEntryStructExported),
        "an unknown compile level cannot prove the 7018 branch: {unknown:?}"
    );
    let known = arkui_diagnostics(&parsed.module, source, Some(10));
    assert_eq!(
        known
            .iter()
            .filter(|diagnostic| { diagnostic.code == DiagnosticCode::ArkUiEntryStructExported })
            .count(),
        1,
        "the known level enables the rule: {known:?}"
    );
}

/// The ArkUI stage is gated exactly like `ArkUiHir::lower`: a
/// TypeScript/JavaScript document, or an ArkTS source root whose
/// `SyntaxFeature::ArkUiDsl` is disabled, receives no ArkUI rule at all.
#[test]
fn arkui_rules_require_arkts_with_the_arkui_dsl_feature() {
    use arkts_lsp::base_db::{SourceRootConfig, SourceRootId};
    use arkts_lsp::syntax::SyntaxFeature;

    let source = "@Component\nclass C {\n}\n";
    let ts_uri = "file:///workspace/project/page.ts";

    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::from_lsp(ts_uri, "typescript", 1, source));
    assert!(
        internal_diagnostics(&host.snapshot(), ts_uri).is_empty(),
        "a TypeScript document never receives ArkUI rules"
    );

    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    let root = SourceRootId::from_raw(1);
    host.open(Document::from_lsp(URI, "arkts", 1, source));
    host.set_file_source_root(URI, root);
    host.set_source_root_config(
        root,
        SourceRootConfig {
            syntax_features: SourceRootConfig::arkts()
                .syntax_features
                .without(SyntaxFeature::ArkUiDsl),
            ..SourceRootConfig::arkts()
        },
    );
    assert!(
        internal_diagnostics(&host.snapshot(), URI).is_empty(),
        "feature-off ArkTS suppresses the ArkUI stage"
    );

    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::from_lsp(URI, "arkts", 1, source));
    assert!(
        !internal_diagnostics(&host.snapshot(), URI).is_empty(),
        "the same source with the feature enabled reports"
    );
}

/// Recovery: a malformed declaration before a later one never hides the
/// later declaration's diagnostics, and the anchored ranges stay bounded.
#[test]
fn recovery_keeps_later_declarations_diagnosable() {
    let source = "@Unknown\nfunction first() {\n}\n@Component\nstruct Later {\n}\n";
    let later = at(source, "Later", 0);
    assert_eq!(
        arkui(source),
        vec![(DiagnosticCode::ArkUiStructMissingBuild, later.0, later.1)]
    );

    let malformed = "@Extend(,)\nfunction broken() {\n}\n@Component\nstruct Later {\n}\n";
    let later = at(malformed, "Later", 0);
    assert_eq!(
        arkui(malformed),
        vec![
            (
                DiagnosticCode::ArkUiExtendArgumentCount,
                at(malformed, "@Extend(,)", 0).0,
                at(malformed, "@Extend(,)", 0).1,
            ),
            (DiagnosticCode::ArkUiStructMissingBuild, later.0, later.1),
        ],
        "the malformed decorator argument list does not swallow the following struct"
    );

    let len = source.len() as u32;
    for (_, start, end) in arkui(source) {
        assert!(end <= len, "bounded range");
        assert!(start <= end, "ordered range");
    }
}

// ---------------------------------------------------------------- ArkUI hover

const COMPONENT_SOURCE: &str = "@Entry\n@Component\nstruct Page {\n  build() {\n    Column({ space: 8 }) {\n      Text('hi')\n    }\n    .width('100%')\n    .height('100%')\n  }\n}\n";

#[test]
fn hover_on_component_callee_reports_body_attributes_and_metadata() {
    let value = hover_value(COMPONENT_SOURCE, "Column", 0);
    assert_eq!(
        value,
        "```ets\nArkUI component Column\n```\n\n\
         trailing body: present\n\
         attributes (2): width, height\n\
         component: @Entry @Component struct Page"
    );

    let snapshot = snapshot_for(project(), URI, COMPONENT_SOURCE);
    let position = position_of(COMPONENT_SOURCE, "Column", 0);
    let hover = hover(&snapshot, URI, position).expect("component hover");
    assert_eq!(
        hover.range,
        Some(lsp_types::Range {
            start: position,
            end: position_at(
                COMPONENT_SOURCE,
                offset_of(COMPONENT_SOURCE, "Column", 0) + 6
            ),
        }),
        "the hover range covers the component name token"
    );
}

#[test]
fn hover_on_attribute_reports_receiver_side_and_argument_count() {
    let after = hover_value(COMPONENT_SOURCE, "width", 0);
    assert_eq!(
        after,
        "```ets\nArkUI attribute width\n```\n\n\
         applies to component: Column\n\
         written: after the trailing body\n\
         arguments: 1"
    );
    let height = hover_value(COMPONENT_SOURCE, "height", 0);
    assert!(
        height.contains("applies to component: Column")
            && height.contains("written: after the trailing body"),
        "{height}"
    );

    let before = "@Builder\nfunction f() {\n  Column().width(12) {\n    Text('a')\n  }\n}\n";
    assert_eq!(
        hover_value(before, "width", 0),
        "```ets\nArkUI attribute width\n```\n\n\
         applies to component: Column\n\
         written: before the trailing body\n\
         arguments: 1"
    );
    // A component outside any component metadata has no `component:` line.
    assert_eq!(
        hover_value(before, "Column", 0),
        "```ets\nArkUI component Column\n```\n\n\
         trailing body: present\n\
         attributes (1): width"
    );
}

#[test]
fn hover_on_nested_component_resolves_the_innermost_call() {
    let source = "@Component\nstruct Page {\n  build() {\n    Column() {\n      Row() {\n        Text('a')\n      }\n      .height(10)\n    }\n  }\n}\n";
    assert_eq!(
        hover_value(source, "Row", 0),
        "```ets\nArkUI component Row\n```\n\n\
         trailing body: present\n\
         attributes (1): height\n\
         component: @Component struct Page"
    );
    assert!(
        hover_value(source, "height", 0).contains("applies to component: Row"),
        "the attribute is reported against its own component"
    );
    assert_eq!(
        hover_value(source, "Column", 0),
        "```ets\nArkUI component Column\n```\n\n\
         trailing body: present\n\
         attributes (0): none\n\
         component: @Component struct Page"
    );
}

#[test]
fn arkui_attribute_hover_wins_over_a_same_named_field() {
    let source = "@Component\nstruct Page {\n  @State width: number = 0\n\n  build() {\n    Column() {\n      Text('a')\n    }\n    .width(12)\n  }\n}\n";
    // The declaration keeps the symbol hover...
    let declaration = hover_value(source, "width", 0);
    assert!(
        declaration.contains("(property) Page.width: number")
            && declaration.contains("declared at line 2, character 9"),
        "the field declaration still hovers as a symbol: {declaration}"
    );
    // ...while the member position renders the ArkUI attribute.
    let attribute = hover_value(source, "width", 1);
    assert!(
        attribute.starts_with("```ets\nArkUI attribute width\n```"),
        "the member position wins over the same-named field: {attribute}"
    );
}

#[test]
fn component_callee_with_an_in_file_declaration_keeps_the_declaration_hover() {
    let source = "@Component\nstruct Child {\n  build() {\n  }\n}\n@Component\nstruct Parent {\n  build() {\n    Child() {\n    }\n  }\n}\n";
    let value = hover_value(source, "Child", 1);
    assert!(
        value.contains("@Component struct Child") && value.contains("declared at line"),
        "a declared component callee keeps the declaration hover: {value}"
    );
    assert!(
        !value.contains("ArkUI component"),
        "the ArkUI summary never overrides a real declaration: {value}"
    );
}

#[test]
fn calls_without_a_trailing_block_and_trivia_positions_have_no_hover() {
    let snapshot = snapshot_for(project(), URI, COMPONENT_SOURCE);
    // `Text('hi')` has no trailing block, so it is not an ArkUI component.
    assert_eq!(
        hover(&snapshot, URI, position_of(COMPONENT_SOURCE, "Text", 0)),
        None
    );
    // Inside the string literal.
    assert_eq!(
        hover(&snapshot, URI, position_of(COMPONENT_SOURCE, "hi", 0)),
        None
    );
    // A line comment spelling the component and attribute names has no hover;
    // the code occurrences in the same verified rendering context still do.
    let commented = "@Builder\n// Column .width\nfunction f() {\n  Column() {\n    Text('a')\n  }\n  .width(1)\n}\n";
    let parsed = parse(commented);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let commented_snapshot = snapshot_for(project(), URI, commented);
    for (needle, expected) in [
        ("Column", "ArkUI component Column"),
        ("width", "ArkUI attribute width"),
    ] {
        assert_eq!(
            hover(&commented_snapshot, URI, position_of(commented, needle, 0)),
            None,
            "a comment occurrence has no hover: {needle}"
        );
        let code = hover(&commented_snapshot, URI, position_of(commented, needle, 1))
            .unwrap_or_else(|| panic!("a code occurrence must hover: {needle}"));
        let lsp_types::HoverContents::Markup(markup) = code.contents else {
            panic!("hover uses markdown contents");
        };
        assert!(markup.value.contains(expected), "{needle}: {markup:?}");
    }
    // Beyond the end of the document.
    assert_eq!(
        hover(
            &snapshot,
            URI,
            lsp_types::Position {
                line: 99,
                character: 0,
            }
        ),
        None
    );
}

#[test]
fn arkui_hover_is_deterministic_and_bounded_on_malformed_input() {
    let snapshot = snapshot_for(project(), URI, COMPONENT_SOURCE);
    let first = hover(&snapshot, URI, position_of(COMPONENT_SOURCE, "Column", 0));
    let second = hover(&snapshot, URI, position_of(COMPONENT_SOURCE, "Column", 0));
    assert_eq!(format!("{first:?}"), format!("{second:?}"));

    let malformed = "function f() {\n  Column().width(12) {\n    Text('a')\n";
    let snapshot = snapshot_for(project(), URI, malformed);
    for needle in ["Column", "width", "Text"] {
        if let Some(hover) = hover(&snapshot, URI, position_of(malformed, needle, 0)) {
            let lsp_types::HoverContents::Markup(markup) = hover.contents else {
                panic!("markdown");
            };
            assert!(!markup.value.is_empty());
            let range = hover.range.expect("range");
            assert!(
                (range.end.line as usize) <= malformed.lines().count() + 1,
                "bounded range for {needle}: {range:?}"
            );
        }
    }
}

/// **Contract.** The hover lowers the file's ArkUI HIR exactly for the name
/// tokens the HIR can answer. The two shapes whose component name is *not* the
/// syntactic callee still get their summary, because the gate follows the
/// HIR's own reading of the call's first token rather than a lexical guess.
#[test]
fn malformed_component_heads_keep_their_summary() {
    // `foo.bar()` is the head chain's outermost call; the HIR names the
    // component by that call's first token (`foo`) and keeps `bar` as an
    // attribute.
    let chained = "@Builder\nfunction f() {\n  foo.bar() {\n    Text('a')\n  }\n}\n";
    assert_eq!(
        hover_value(chained, "foo", 0),
        "```ets\nArkUI component foo\n```\n\n\
         trailing body: present\n\
         attributes (1): bar"
    );
    // A non-null callee is still named by the call's first token.
    let asserted = "@Builder\nfunction f() {\n  Foo!() {\n    Text('a')\n  }\n}\n";
    assert_eq!(
        hover_value(asserted, "Foo", 0),
        "```ets\nArkUI component Foo\n```\n\n\
         trailing body: present\n\
         attributes (0): none"
    );
    // A member token in the body is no attribute: the historical answer (the
    // declaration or `None`) is unchanged, never an ArkUI summary.
    let page = "@Component\nstruct Page {\n  @State title: string = ''\n\n  build() {\n    Column() {\n      Text(this.title)\n    }\n  }\n}\n";
    assert!(
        hover_value(page, "title", 1).contains("(property) Page.title: string"),
        "the member token in the body keeps its declaration hover"
    );
}

/// Probe `nb-23`: both rules reach a `struct` declared inside a function
/// body, with the same anchors as a top-level struct (byte offsets as the
/// reference reported them).
#[test]
fn rules_reach_structs_declared_inside_function_bodies() {
    let source = "function f() {\n  struct Index {\n    build(a: number) {\n      Column() {}\n    }\n  }\n}\n";
    assert_eq!(
        new_rules(arkui_with_api_version(source, 26))
            .iter()
            .map(|diagnostic| (
                diagnostic.code,
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end()),
            ))
            .collect::<Vec<_>>(),
        vec![
            (DiagnosticCode::ArkUiStructMissingDecorator, 24, 29),
            (DiagnosticCode::ArkUiBuildWithParameters, 42, 51),
        ]
    );
}

/// Probe `smd-19`: a decorated *member* (`@State`) does not satisfy the
/// struct-level decorator rule; only the struct's own decorators count.
#[test]
fn member_decorators_do_not_satisfy_the_struct_decorator_rule() {
    let source = "struct Index {\n  @State x: number = 1;\n  build() {\n    Column() {}\n  }\n}\n";
    let diagnostics = new_rules(arkui_with_api_version(source, 26));
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(
        (
            u32::from(diagnostics[0].range.start()),
            u32::from(diagnostics[0].range.end())
        ),
        at(source, "Index", 0)
    );
}
