//! `textDocument/inlayHint` and `inlayHint/resolve` over a hermetic temporary
//! project.
//!
//! The fixture writes real files and drives the same routing entry points the
//! dispatcher serves, so the assertions are protocol `InlayHint`s: the position,
//! the kind, the label, the padding and the versioned `data` are all covered by
//! the answer the editor receives.
//!
//! Coverage per the issue's test requirement:
//! * success — a local binding's inferred type, and the declared parameter names
//!   of a function call, a method call (unique and overloaded), a constructor
//!   call (unique and overloaded), a generic call and a cross-file imported
//!   function;
//! * boundary — half-open range filtering, UTF-16 columns with emoji/CRLF,
//!   empty document, closed project file, multi-line and nested calls,
//!   same-named argument, literal/union display, the exact type-display bound,
//!   parameter properties, rest mapping, ordinary single-parameter calls;
//! * failure — unknown/incomplete type, ambiguous overload, absent SDK,
//!   cancellation, count and label bounds, forged/oversized resolve data, an
//!   over-long tooltip;
//! * cleanup — after `didChange` the old hints are not returned, and a stale
//!   resolve returns the hint unchanged.

use std::collections::BTreeMap;
use std::sync::Arc;

use arkts_lsp::analysis::hints::{MAX_HINTS, MAX_TYPE_DISPLAY_CHARS};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::cancel::CancelToken;
use arkts_lsp::features::routing::{document_inlay_hints, resolve_inlay_hint};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::offset_of_any;
use arkts_lsp_test_support::coords::position_at;
use lsp_types::{
    InlayHint, InlayHintKind, InlayHintLabel, InlayHintParams, InlayHintTooltip, Position, Range,
};

struct Project {
    temp: tempfile::TempDir,
    host: AnalysisHost,
}

impl Project {
    fn new() -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let module = ModuleModel {
            name: "entry".to_string(),
            root: root.clone(),
            source_root: root.clone(),
            language: arkts_lsp::text::LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        };
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![module],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "inlay-hints".to_string(),
        });
        Project {
            temp,
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
        }
    }

    fn open(&mut self, rel: &str, text: &str) -> String {
        let path = self.temp.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    fn write(&mut self, rel: &str, text: &str) -> String {
        let path = self.temp.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
        path_to_uri(&path)
    }

    fn edit(&mut self, uri: &str, text: &str) {
        let path = arkts_lsp::text::uri_to_path(uri).expect("file uri");
        std::fs::write(&path, text).expect("write file");
        let version = self
            .host
            .document(uri)
            .map(|state| state.doc.version() + 1)
            .unwrap_or(1);
        self.host
            .change(
                uri,
                version,
                &[lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_string(),
                }],
            )
            .expect("apply change");
    }

    fn snapshot(&mut self) -> AnalysisSnapshot {
        self.host.preload_project();
        self.host.snapshot()
    }
}

fn params(uri: &str, range: Range) -> InlayHintParams {
    InlayHintParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: uri.parse().expect("valid uri"),
        },
        range,
        work_done_progress_params: Default::default(),
    }
}

/// The whole-document range of `text`.
fn whole(text: &str) -> Range {
    Range {
        start: Position::new(0, 0),
        end: position_at(text, text.len()),
    }
}

/// The hints one request answers.
fn hints(snapshot: &AnalysisSnapshot, params: &InlayHintParams) -> Vec<InlayHint> {
    document_inlay_hints(snapshot, params).hints
}

/// One hint as the assertions read it: `(line, character, kind, label)`.
type View = (u32, u32, InlayHintKind, String);

fn label_of(hint: &InlayHint) -> String {
    match &hint.label {
        InlayHintLabel::String(text) => text.clone(),
        InlayHintLabel::LabelParts(parts) => parts
            .iter()
            .map(|part| part.value.as_str())
            .collect::<String>(),
    }
}

fn view(hints: &[InlayHint]) -> Vec<View> {
    hints
        .iter()
        .map(|hint| {
            (
                hint.position.line,
                hint.position.character,
                hint.kind.expect("every hint declares its kind"),
                label_of(hint),
            )
        })
        .collect()
}

/// A hint's wire value, for the identity comparisons `lsp_types` has no
/// `PartialEq` for.
fn serialized(hint: &InlayHint) -> serde_json::Value {
    serde_json::to_value(hint).expect("an inlay hint serializes")
}

fn type_hints(hints: &[InlayHint]) -> Vec<View> {
    view(hints)
        .into_iter()
        .filter(|(_, _, kind, _)| *kind == InlayHintKind::TYPE)
        .collect()
}

fn parameter_hints(hints: &[InlayHint]) -> Vec<View> {
    view(hints)
        .into_iter()
        .filter(|(_, _, kind, _)| *kind == InlayHintKind::PARAMETER)
        .collect()
}

/// The view of the hint anchored at the `occurrence`-th `needle` in `text`.
fn at(text: &str, needle: &str, occurrence: usize, kind: InlayHintKind, label: &str) -> View {
    let offset = offset_of_any(text, needle, occurrence);
    let position = position_at(text, offset);
    (position.line, position.character, kind, label.to_string())
}

/// The view of the hint anchored at the **end** of the `occurrence`-th
/// `needle`: a type hint follows the name it annotates.
fn after(text: &str, needle: &str, occurrence: usize, kind: InlayHintKind, label: &str) -> View {
    let offset = offset_of_any(text, needle, occurrence) + needle.len();
    let position = position_at(text, offset);
    (position.line, position.character, kind, label.to_string())
}

const LIB: &str = r#"export class Box {
  value = 1;

  constructor(value: number) {
    this.value = value;
  }

  combine(seed: number, fallback: number): number {
    return seed + fallback;
  }
}

const top = 1 + 2;

export function greet(名前: string, punctuation: string): string {
  return 名前 + punctuation;
}
"#;

const TYPES: &str = r#"import { Box, greet } from './lib';

function choice(): string | number {
  return 1;
}

function use(): void {
  const box = new Box(1);
  const total = 1 + 2;
  const exact = 'a';
  const annotated: number = 3;
  let reassigned = box;
  const mixed = choice();
  const missing = unknownValue();
  box.combine(1, 2);
  greet('a', '!');
  console.log(reassigned, mixed, missing, exact);
}
"#;

const CALLS: &str = r#"function pair(left: string, right: number): string {
  return left;
}

function use(): void {
  pair('a', 1);
}
"#;

/// A class's only method and only constructor: neither has a name in the shared
/// inference signature, so the declaration fallback is what names them.
const MEMBERS: &str = r#"class Point {
  constructor(x: number, y: number) {}

  move(dx: number, dy: number): void {}
}

function use(): void {
  const point = new Point(1, 2);
  point.move(3, 4);
}
"#;

const SELECTION: &str = r#"class Over {
  constructor(a: number, c: string);
  constructor(a: string, b: number);
  constructor(a: number | string, b?: number | string) {}

  run(value: number): void;
  run(text: string, flag: boolean): void;
  run(value: number | string, flag?: boolean): void {}
}

function generic<T>(item: T, count: number): T {
  return item;
}

function use(): void {
  const over = new Over('x', 2);
  over.run('y', true);
  generic('z', 3);
}
"#;

const LOW_VALUE: &str = r#"function same(left: number, right: number): void {}

function rest(first: number, ...tail: string[]): void {}

function use(left: number): void {
  const right = 1;
  same(left, 2);
  rest(left, 'a', 'b');
}
"#;

const MULTILINE: &str = r#"function pair(left: string, right: number): number {
  return right;
}

function use(): void {
  pair(
    'a',
    pair('b', 1) as unknown as number,
  );
}
"#;

fn fixture_snapshot(files: &[(&str, &str)]) -> (Project, Vec<String>, AnalysisSnapshot) {
    let mut project = Project::new();
    let mut uris = Vec::new();
    for (rel, text) in files {
        uris.push(project.open(rel, text));
    }
    let snapshot = project.snapshot();
    (project, uris, snapshot)
}

#[test]
fn a_local_binding_shows_the_shared_inferred_type() {
    let (_project, uris, snapshot) =
        fixture_snapshot(&[("entry/lib.ets", LIB), ("entry/main.ets", TYPES)]);
    let hints = hints(&snapshot, &params(&uris[1], whole(TYPES)));
    let types = type_hints(&hints);

    // A cross-file construction: the display is the imported declaration's
    // name, and the anchor is the end of the binding.
    assert!(
        types.contains(&after(TYPES, "box", 0, InlayHintKind::TYPE, ": Box")),
        "an unannotated binding is hinted with its inferred type: {types:?}"
    );
    assert!(
        types.contains(&after(TYPES, "total", 0, InlayHintKind::TYPE, ": number")),
        "a widened numeric expression is hinted: {types:?}"
    );
    assert!(
        types.contains(&after(TYPES, "exact", 0, InlayHintKind::TYPE, ": 'a'")),
        "a literal type is shown as the shared renderer spells it: {types:?}"
    );
    assert!(
        types.contains(&after(
            TYPES,
            "mixed",
            0,
            InlayHintKind::TYPE,
            ": number | string"
        )),
        "a union display is shown whole: {types:?}"
    );
}

#[test]
fn an_annotated_binding_never_repeats_its_annotation() {
    let (_project, uris, snapshot) =
        fixture_snapshot(&[("entry/lib.ets", LIB), ("entry/main.ets", TYPES)]);
    let hints = hints(&snapshot, &params(&uris[1], whole(TYPES)));
    let types = type_hints(&hints);

    assert!(
        !types.contains(&after(
            TYPES,
            "annotated",
            0,
            InlayHintKind::TYPE,
            ": number"
        )),
        "the annotated declarator has no hint: {types:?}"
    );
}

#[test]
fn an_unknown_initializer_stays_silent() {
    let (_project, uris, snapshot) =
        fixture_snapshot(&[("entry/lib.ets", LIB), ("entry/main.ets", TYPES)]);
    let hints = hints(&snapshot, &params(&uris[1], whole(TYPES)));
    let types = type_hints(&hints);

    assert!(
        !types
            .iter()
            .any(|(_, _, _, label)| label.contains("unknown")),
        "a recovery type is never published: {types:?}"
    );
}

#[test]
fn call_argument_hints_name_the_declared_parameters() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", CALLS)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(CALLS)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(CALLS, "'a'", 0, InlayHintKind::PARAMETER, "left:")),
        "the first argument names its declaration's parameter: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(CALLS, "1)", 0, InlayHintKind::PARAMETER, "right:")),
        "the second argument names its declaration's parameter: {parameters:?}"
    );
    let hint = hints
        .iter()
        .find(|hint| label_of(hint) == "left:")
        .expect("the left hint");
    assert_eq!(
        hint.padding_right,
        Some(true),
        "a parameter hint is separated from the argument it names"
    );
    assert!(
        hint.data.is_some(),
        "every hint carries the versioned data `inlayHint/resolve` validates"
    );
}

#[test]
fn a_module_level_binding_is_hinted() {
    // A module-level `const` is its own lowered declarator body, so the shared
    // pattern answer covers it exactly like a function-body local. The module
    // *body* itself (statements no declaration owns) is the boundary the PR
    // records, not this shape.
    const TOP: &str = "const top = 1 + 2;\n";
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", TOP)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(TOP)));
    assert!(
        type_hints(&hints).contains(&after(TOP, "top", 0, InlayHintKind::TYPE, ": number")),
        "a module-level binding is hinted: {hints:?}"
    );
}

#[test]
fn a_unique_method_call_names_its_declared_parameters() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", MEMBERS)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(MEMBERS)));
    let parameters = parameter_hints(&hints);

    // The class's only method: the shared signature answer has no names, and
    // the declaration's own parameter list supplies them.
    assert!(
        parameters.contains(&at(MEMBERS, "3, 4", 0, InlayHintKind::PARAMETER, "dx:")),
        "the unique method's first parameter is named from its declaration: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(MEMBERS, "4)", 0, InlayHintKind::PARAMETER, "dy:")),
        "the unique method's second parameter is named from its declaration: {parameters:?}"
    );
}

#[test]
fn a_unique_constructor_names_its_declared_parameters() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", MEMBERS)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(MEMBERS)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(MEMBERS, "1, 2", 0, InlayHintKind::PARAMETER, "x:")),
        "the unique constructor's first parameter is named: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(MEMBERS, "2)", 0, InlayHintKind::PARAMETER, "y:")),
        "the unique constructor's second parameter is named: {parameters:?}"
    );
}

#[test]
fn an_imported_function_names_its_declared_parameters() {
    let (_project, uris, snapshot) =
        fixture_snapshot(&[("entry/lib.ets", LIB), ("entry/main.ets", TYPES)]);
    let hints = hints(&snapshot, &params(&uris[1], whole(TYPES)));
    let parameters = parameter_hints(&hints);

    // `greet` is a cross-file import, so the shared signature answer has no
    // names; the resolved declaration's own (Unicode) names are used.
    assert!(
        parameters.contains(&at(TYPES, "'a', '!'", 0, InlayHintKind::PARAMETER, "名前:")),
        "the imported function's parameter is named from its declaration: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(
            TYPES,
            "'!'",
            0,
            InlayHintKind::PARAMETER,
            "punctuation:"
        )),
        "the imported function's second parameter is named: {parameters:?}"
    );
    // A method of an imported class: the receiver's type name resolves back to
    // the imported declaration, whose own member list names its parameters.
    assert!(
        parameters.contains(&at(TYPES, "1, 2);", 0, InlayHintKind::PARAMETER, "seed:")),
        "the imported class method's parameter is named from its declaration: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(TYPES, "2);", 0, InlayHintKind::PARAMETER, "fallback:")),
        "the imported class method's second parameter is named: {parameters:?}"
    );
    // The single-parameter imported constructor keeps the value's declared
    // name, and the argument position is ordinary (not setter-like).
    assert!(
        parameters.iter().any(|(_, _, _, label)| label == "value:"),
        "a single-parameter constructor names its parameter: {parameters:?}"
    );
}

#[test]
fn a_plain_single_parameter_call_names_its_parameter() {
    const SINGLE: &str = r#"function format(value: number): string {
  return '';
}

function use(): void {
  format(1);
}
"#;
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", SINGLE)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(SINGLE)));
    assert!(
        parameter_hints(&hints).contains(&at(SINGLE, "1)", 0, InlayHintKind::PARAMETER, "value:")),
        "an ordinary one-parameter call is not treated as a setter: {hints:?}"
    );
}

#[test]
fn constructor_method_and_generic_hints_follow_the_shared_selection() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", SELECTION)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(SELECTION)));
    let parameters = parameter_hints(&hints);

    // The `(string, number)` constructor was selected, so *its* names appear —
    // not the first candidate's `a`/`c`.
    assert!(
        parameters.contains(&at(SELECTION, "'x'", 0, InlayHintKind::PARAMETER, "a:")),
        "the selected constructor's first parameter is named: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(SELECTION, "2)", 0, InlayHintKind::PARAMETER, "b:")),
        "the selected constructor's second parameter is named: {parameters:?}"
    );
    assert!(
        !parameters.iter().any(|(_, _, _, label)| label == "c:"),
        "the unselected constructor's parameter name is not published: {parameters:?}"
    );
    // The same rule for a method overload group.
    assert!(
        parameters.contains(&at(SELECTION, "'y'", 0, InlayHintKind::PARAMETER, "text:")),
        "the selected method overload's parameter is named: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(SELECTION, "true", 0, InlayHintKind::PARAMETER, "flag:")),
        "the selected method overload's second parameter is named: {parameters:?}"
    );
    assert!(
        !parameters.iter().any(|(_, _, _, label)| label == "value:"),
        "the unselected method overload's parameter name is not published: {parameters:?}"
    );
    // A generic call keeps its declared parameter names.
    assert!(
        parameters.contains(&at(SELECTION, "'z'", 0, InlayHintKind::PARAMETER, "item:")),
        "a generic function's parameter is named: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(SELECTION, "3)", 0, InlayHintKind::PARAMETER, "count:")),
        "a generic function's second parameter is named: {parameters:?}"
    );
}

#[test]
fn low_value_arguments_stay_silent() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", LOW_VALUE)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(LOW_VALUE)));
    let parameters = parameter_hints(&hints);

    // The argument `left` already spells the parameter name; `2` does not.
    assert!(
        parameters.contains(&at(LOW_VALUE, "2)", 0, InlayHintKind::PARAMETER, "right:")),
        "a distinct argument is named: {parameters:?}"
    );
    assert!(
        !parameters.contains(&at(
            LOW_VALUE,
            "left, 2",
            0,
            InlayHintKind::PARAMETER,
            "left:"
        )),
        "the same-named argument is not repeated: {parameters:?}"
    );
    // Every argument of a rest parameter stays silent, including its first.
    assert!(
        !parameters.iter().any(|(_, _, _, label)| label == "tail:"),
        "a rest mapping is not published: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(
            LOW_VALUE,
            "left, 'a'",
            0,
            InlayHintKind::PARAMETER,
            "first:"
        )),
        "a fixed parameter of a rest signature is still named: {parameters:?}"
    );
}

const MULTILINE_EXPECTED: [&str; 4] = ["left:", "right:", "left:", "right:"];

#[test]
fn multi_line_and_nested_calls_get_their_own_hints() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", MULTILINE)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(MULTILINE)));
    let parameters = parameter_hints(&hints);

    assert_eq!(
        parameters
            .iter()
            .map(|(_, _, _, label)| label.as_str())
            .collect::<Vec<_>>(),
        MULTILINE_EXPECTED.to_vec(),
        "each call contributes its own hints in position order: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(MULTILINE, "'b'", 0, InlayHintKind::PARAMETER, "left:")),
        "the nested call's own argument is anchored at its own position: {parameters:?}"
    );
}

#[test]
fn a_degenerate_range_answers_nothing() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", CALLS)]);
    let point = position_at(CALLS, offset_of_any(CALLS, "'a'", 0));
    let hints = hints(&snapshot, &params(&uris[0], Range::new(point, point)));
    assert!(
        hints.is_empty(),
        "an empty range names no insertion point: {hints:?}"
    );
}

#[test]
fn a_range_is_half_open_at_both_ends() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", CALLS)]);
    let anchor = offset_of_any(CALLS, "'a'", 0);
    let anchor_position = position_at(CALLS, anchor);
    // Ending exactly at the anchor excludes it.
    let ending_before = hints(
        &snapshot,
        &params(&uris[0], Range::new(Position::new(0, 0), anchor_position)),
    );
    assert!(
        !parameter_hints(&ending_before)
            .iter()
            .any(|(_, _, _, label)| label == "left:"),
        "the half-open end excludes the hint exactly at it: {ending_before:?}"
    );
    // Starting exactly at the anchor includes it.
    let starting_at = hints(
        &snapshot,
        &params(&uris[0], Range::new(anchor_position, whole(CALLS).end)),
    );
    assert!(
        parameter_hints(&starting_at)
            .iter()
            .any(|(_, _, _, label)| label == "left:"),
        "the range's start is inclusive: {starting_at:?}"
    );
}

const UTF16: &str =
    "// 🦀 CJK 中文\r\nfunction use(): void {\r\n  const s = '🦀', box = 1;\r\n}\r\n";

#[test]
fn utf16_columns_and_crlf_lines_are_projected_correctly() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", UTF16)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(UTF16)));
    let types = type_hints(&hints);

    // Line 2 is `  const s = '🦀', box = 1;`. The emoji occupies two UTF-16
    // units but four UTF-8 bytes, so the columns are the UTF-16 ones: `s` ends
    // at 9 and `box` at 21.
    assert!(
        types.contains(&(2, 9, InlayHintKind::TYPE, ": '🦀'".to_string())),
        "the first declarator's hint sits at its UTF-16 column: {types:?}"
    );
    assert!(
        types.contains(&(2, 21, InlayHintKind::TYPE, ": 1".to_string())),
        "the later declarator's hint counts the emoji as two UTF-16 units: {types:?}"
    );
    assert_eq!(
        types.len(),
        2,
        "both unannotated declarators are hinted: {types:?}"
    );
}

#[test]
fn an_empty_document_answers_nothing() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", "")]);
    let hints = hints(&snapshot, &params(&uris[0], whole("")));
    assert!(hints.is_empty(), "an empty document has no hint: {hints:?}");
}

#[test]
fn a_closed_project_file_answers_from_the_published_input() {
    let mut project = Project::new();
    let closed = project.write("entry/closed.ets", CALLS);
    let snapshot = project.snapshot();
    let hints = hints(&snapshot, &params(&closed, whole(CALLS)));
    assert!(
        parameter_hints(&hints)
            .iter()
            .any(|(_, _, _, label)| label == "left:"),
        "a published but unopened file answers the same hints: {hints:?}"
    );
}

#[test]
fn a_non_source_document_answers_nothing() {
    let config = "{ \"name\": \"entry\" }\n";
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/module.json5", config)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(config)));
    assert!(
        hints.is_empty(),
        "the configuration pipeline has no ArkTS hint: {hints:?}"
    );
}

#[test]
fn an_ambiguous_overload_stays_silent() {
    // Both candidates accept `(number, string)` with the same shape, so the
    // shared selection cannot choose one and publishes no group selection.
    const AMBIGUOUS: &str = r#"function over(a: number, b: string): void;
function over(a: number, b: string): void;
function over(a: number | string, b: string): void {}

function use(): void {
  over(1, 'x');
}
"#;
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", AMBIGUOUS)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(AMBIGUOUS)));
    assert!(
        parameter_hints(&hints).is_empty(),
        "an undecided overload group publishes no parameter name: {hints:?}"
    );
}

#[test]
fn a_cancelled_request_publishes_nothing() {
    let (project, uris, _snapshot) = fixture_snapshot(&[("entry/main.ets", CALLS)]);
    let token = CancelToken::new();
    token.cancel();
    let snapshot = project.host.snapshot().with_cancellation(token);
    let hints = hints(&snapshot, &params(&uris[0], whole(CALLS)));
    assert!(
        hints.is_empty(),
        "a cancelled request answers nothing rather than a prefix: {hints:?}"
    );
}

#[test]
fn the_count_bound_is_a_source_order_prefix_and_the_answer_says_so() {
    let mut source = String::from("function pair(left: number, right: number): void {}\n");
    source.push_str("function use(): void {\n");
    for index in 0..(MAX_HINTS / 2 + 4) {
        source.push_str(&format!("  pair({index}, {index});\n"));
    }
    source.push_str("}\n");
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", source.as_str())]);
    let answer = document_inlay_hints(&snapshot, &params(&uris[0], whole(source.as_str())));
    assert_eq!(answer.hints.len(), MAX_HINTS, "the answer is bounded");
    assert!(
        answer.truncated,
        "the bound's truncation travels with the protocol answer, so the session can report it"
    );
    let mut anchors: Vec<_> = answer.hints.iter().map(|hint| hint.position.line).collect();
    let sorted = anchors.clone();
    anchors.sort_unstable();
    assert_eq!(anchors, sorted, "the prefix is in source order");
}

#[test]
fn an_over_long_type_is_omitted_rather_than_cut() {
    // The shared renderer spells a string literal type as `'…'`, so a 59-byte
    // literal is a 61-character display: over the bound and omitted. A 58-byte
    // literal is exactly 60 characters: shown. The label the editor sees adds
    // the `: ` prefix, which the bound deliberately excludes.
    let exact = "x".repeat(MAX_TYPE_DISPLAY_CHARS - 2);
    let over = "y".repeat(MAX_TYPE_DISPLAY_CHARS - 1);
    let source = format!(
        "function use(): void {{\n  const exact = '{exact}';\n  const over = '{over}';\n}}\n"
    );
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", source.as_str())]);
    let hints = hints(&snapshot, &params(&uris[0], whole(source.as_str())));
    let types = type_hints(&hints);

    let exact_label = format!(": '{exact}'");
    assert!(
        types.contains(&after(
            source.as_str(),
            "exact",
            0,
            InlayHintKind::TYPE,
            &exact_label
        )),
        "a display of exactly the bound is published: {types:?}"
    );
    assert!(
        !types
            .iter()
            .any(|(_, _, _, label)| label.starts_with(": 'yyy")),
        "an over-bound display is omitted rather than truncated: {types:?}"
    );
}

#[test]
fn a_stale_resolve_returns_the_hint_unchanged() {
    let (mut project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", SELECTION)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(SELECTION)));
    let hint = hints
        .iter()
        .find(|hint| label_of(hint) == "text:")
        .expect("the selected method overload's hint")
        .clone();

    // A resolve against the same revision attaches the declaration's signature.
    let resolved = resolve_inlay_hint(&snapshot, &hint);
    match &resolved.tooltip {
        Some(InlayHintTooltip::String(text)) => assert_eq!(
            text, "run(text: string, flag: boolean)",
            "the selected declaration's header becomes the tooltip"
        ),
        other => panic!("the resolved hint must carry the declaration's header: {other:?}"),
    }

    // The same request against a later revision must not attach content it did
    // not prove, and the client's hint comes back exactly as it was.
    project.edit(&uris[0], &format!("{SELECTION}\n// edited\n"));
    let edited = project.snapshot();
    let stale = resolve_inlay_hint(&edited, &hint);
    assert_eq!(
        serialized(&stale),
        serialized(&hint),
        "a stale data payload returns the hint unchanged"
    );
}

#[test]
fn a_forged_or_oversized_data_payload_is_ignored() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", CALLS)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(CALLS)));
    let hint = hints.first().expect("the fixture produces hints").clone();

    // A data payload whose URI is far past the accepted size, and one with an
    // extra field, are both ignored: the client's hint comes back unchanged.
    for data in [
        serde_json::json!({
            "v": 1,
            "uri": format!("file:///{}", "a".repeat(16 * 1024)),
            "revision": snapshot.revision,
            "kind": "parameter",
        }),
        serde_json::json!({
            "v": 1,
            "uri": uris[0],
            "revision": snapshot.revision,
            "kind": "parameter",
            "extra": "x".repeat(16 * 1024),
        }),
        serde_json::json!({ "v": 1, "uri": uris[0] }),
    ] {
        let mut forged = hint.clone();
        forged.data = Some(data);
        let resolved = resolve_inlay_hint(&snapshot, &forged);
        assert_eq!(
            serialized(&resolved),
            serialized(&forged),
            "a payload outside the schema is answered unchanged: {resolved:?}"
        );
    }
}

#[test]
fn an_over_long_signature_tooltip_is_bounded() {
    const LONG: &str = r#"class Long {
  configure(alpha_parameter: string, beta_parameter: string, gamma_parameter: string, delta_parameter: string, epsilon_parameter: string, zeta_parameter: string, eta_parameter: string, theta_parameter: string): void {}
}

function use(): void {
  const long = new Long();
  long.configure('a', 'b', 'c', 'd', 'e', 'f', 'g', 'h');
}
"#;
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", LONG)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(LONG)));
    let hint = hints
        .iter()
        .find(|hint| label_of(hint) == "alpha_parameter:")
        .expect("the first parameter hint")
        .clone();
    let resolved = resolve_inlay_hint(&snapshot, &hint);
    match &resolved.tooltip {
        Some(InlayHintTooltip::String(text)) => {
            assert_eq!(
                text.chars().count(),
                201,
                "the tooltip is the bound plus one marker character"
            );
            assert!(
                text.ends_with('…'),
                "the cut tooltip says it was cut: {text}"
            );
        }
        other => panic!("the long declaration must produce a bounded tooltip: {other:?}"),
    }
}

#[test]
fn a_did_change_removes_the_previous_hints() {
    let (mut project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", CALLS)]);
    let before = hints(&snapshot, &params(&uris[0], whole(CALLS)));
    assert!(!before.is_empty(), "the fixture must produce hints");

    project.edit(&uris[0], "function main(): void {}\n");
    let after_snapshot = project.snapshot();
    let after = hints(
        &after_snapshot,
        &params(&uris[0], whole("function main(): void {}\n")),
    );
    assert!(
        after.is_empty(),
        "a changed buffer no longer answers the previous hints: {after:?}"
    );
    // A resolve of the old answer is refused on the new revision.
    let stale = resolve_inlay_hint(&after_snapshot, &before[0]);
    assert_eq!(
        serialized(&stale),
        serialized(&before[0]),
        "the stale hint is returned unchanged"
    );
}

#[test]
fn parameter_properties_and_decorators_are_not_read_as_names() {
    // The declaration fallback reads the AST's structured binding, so a
    // visibility modifier, a `readonly` marker or a decorator can never become
    // the published name.
    const DECORATED: &str = r#"class Styled {
  constructor(@Prop value: number, public readonly count: number) {}
}

function use(): void {
  const styled = new Styled(1, 2);
  console.log(styled);
}
"#;
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", DECORATED)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(DECORATED)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(
            DECORATED,
            "1, 2",
            0,
            InlayHintKind::PARAMETER,
            "value:"
        )),
        "a decorated parameter is named by its binding: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(DECORATED, "2)", 0, InlayHintKind::PARAMETER, "count:")),
        "a parameter property is named by its binding: {parameters:?}"
    );
    assert!(
        !parameters
            .iter()
            .any(|(_, _, _, label)| matches!(label.as_str(), "Prop:" | "public:" | "readonly:")),
        "a modifier or decorator is never published as a name: {parameters:?}"
    );
}

#[test]
fn a_refused_constructor_overload_stays_silent() {
    // The shared group has two arity-two candidates and the call's argument
    // types fit neither, so the selection refuses one (`no-match`). The
    // declaration fallback must not publish a name the selection refused.
    const REFUSED: &str = r#"class Refused {
  constructor(first: number, second: string);
  constructor(first: string, second: number);
  constructor(first: number | string, second?: number | string) {}
}

function use(): void {
  const refused = new Refused(true, true);
  console.log(refused);
}
"#;
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", REFUSED)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(REFUSED)));
    assert!(
        parameter_hints(&hints)
            .iter()
            .all(|(_, _, _, label)| !matches!(label.as_str(), "first:" | "second:")),
        "a refused constructor overload group publishes no parameter name: {hints:?}"
    );
}

#[test]
fn a_nominal_receiver_reads_the_declaration_its_type_names() {
    // The imported class's display name is shadowed by a local class with a
    // same-named, same-arity member. The member lookup follows the receiver's
    // nominal identity, so the imported declaration's names win -- and the
    // shadowed local names never appear.
    const SHADOWED: &str = r#"import { Box as ImportedBox } from './lib';

class Box {
  combine(wrong_seed: number, wrong_fallback: number): void {}
}

function use(): void {
  const box = new ImportedBox(1);
  box.combine(2, 3);
}
"#;
    let (_project, uris, snapshot) =
        fixture_snapshot(&[("entry/lib.ets", LIB), ("entry/main.ets", SHADOWED)]);
    let hints = hints(&snapshot, &params(&uris[1], whole(SHADOWED)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(SHADOWED, "2, 3", 0, InlayHintKind::PARAMETER, "seed:")),
        "the receiver's own declaration names the parameter: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(
            SHADOWED,
            "3)",
            0,
            InlayHintKind::PARAMETER,
            "fallback:"
        )),
        "the receiver's own second parameter is named: {parameters:?}"
    );
    assert!(
        !parameters
            .iter()
            .any(|(_, _, _, label)| label.starts_with("wrong_")),
        "a same-named local class must not supply the names: {parameters:?}"
    );
}

const MODULE_BODY: &str = r#"function pair(left: string, right: number): number {
  return right;
}

class Point {
  constructor(x: number, y: number) {}
}

pair('a', 1);

if (true) {
  const inner = 1 + 2;
}

new Point(3, 4);
"#;

#[test]
fn a_top_level_call_names_its_declared_parameters() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", MODULE_BODY)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(MODULE_BODY)));
    let parameters = parameter_hints(&hints);
    assert!(
        parameters.contains(&at(
            MODULE_BODY,
            "'a'",
            0,
            InlayHintKind::PARAMETER,
            "left:"
        )),
        "a top-level call's first argument is named: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(
            MODULE_BODY,
            "1)",
            0,
            InlayHintKind::PARAMETER,
            "right:"
        )),
        "a top-level call's second argument is named: {parameters:?}"
    );
}

#[test]
fn a_top_level_block_binding_shows_its_type() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", MODULE_BODY)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(MODULE_BODY)));
    assert!(
        type_hints(&hints).contains(&after(
            MODULE_BODY,
            "inner",
            0,
            InlayHintKind::TYPE,
            ": number"
        )),
        "a `const` inside a top-level statement block is hinted: {hints:?}"
    );
}

#[test]
fn a_top_level_new_names_its_declared_parameters() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", MODULE_BODY)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(MODULE_BODY)));
    let parameters = parameter_hints(&hints);
    assert!(
        parameters.contains(&at(MODULE_BODY, "3, 4", 0, InlayHintKind::PARAMETER, "x:")),
        "a top-level `new` names its first argument: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(MODULE_BODY, "4)", 0, InlayHintKind::PARAMETER, "y:")),
        "a top-level `new` names its second argument: {parameters:?}"
    );
}

#[test]
fn the_shared_caret_entry_keeps_its_module_body_boundary() {
    // The historical `expr_type_in_file` keeps the `defs`-only lookup: this
    // pins that widening the hint layer changed no other consumer's answer.
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", MODULE_BODY)]);
    let file = snapshot.file_id(&uris[0]).expect("file id");
    let offset = arkts_lsp::text::TextPosition::new(
        u32::try_from(offset_of_any(MODULE_BODY, "'a'", 0)).expect("offset"),
    );
    assert!(
        arkts_lsp::analysis::infer::expr_type_in_file(&snapshot, file, offset).is_none(),
        "the historical caret entry still answers nothing inside the module body"
    );
    assert!(
        arkts_lsp::analysis::infer::expr_type_in_file_with_module_body(&snapshot, file, offset)
            .is_some(),
        "the hint layer's widened entry answers the same position"
    );
}

#[test]
fn a_constructor_with_optional_or_rest_parameters_names_what_was_supplied() {
    // A unique constructor accepts fewer arguments than it declares when the
    // omitted trailing parameters are omittable, and more when it ends in a
    // rest parameter; both calls still name the parameters they do supply.
    const OPTIONAL_CTORS: &str = r#"class OptionalCtor {
  constructor(first: number, second?: string) {}
}

class DefaultedCtor {
  constructor(first: number, second: string = 'x') {}
}

class RestCtor {
  constructor(first: number, ...rest: string[]) {}
}

function use(): void {
  const optional = new OptionalCtor(1);
  const defaulted = new DefaultedCtor(2);
  const rest = new RestCtor(3, 'a', 'b');
  console.log(optional, defaulted, rest);
}
"#;
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", OPTIONAL_CTORS)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(OPTIONAL_CTORS)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(
            OPTIONAL_CTORS,
            "1)",
            0,
            InlayHintKind::PARAMETER,
            "first:"
        )),
        "an optional trailing parameter does not silence the supplied one: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(
            OPTIONAL_CTORS,
            "2)",
            0,
            InlayHintKind::PARAMETER,
            "first:"
        )),
        "a defaulted trailing parameter does not silence the supplied one: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(
            OPTIONAL_CTORS,
            "3, 'a'",
            0,
            InlayHintKind::PARAMETER,
            "first:"
        )),
        "a rest-tail constructor names its fixed parameter: {parameters:?}"
    );
    assert!(
        !parameters.iter().any(|(_, _, _, label)| label == "rest:"),
        "the rest mapping itself is not published: {parameters:?}"
    );
}

#[test]
fn a_resolve_asks_for_its_own_hint_family() {
    // No declaration shape puts a type hint and a parameter hint at one anchor
    // (a declarator's name end and an argument's start cannot coincide), so the
    // kind filter is pinned directly: each anchor answers its own family and
    // nothing for the other.
    const MIXED: &str = r#"function pair(left: string, right: number): number {
  return right;
}

function use(): void {
  const box = pair('a', 1);
}
"#;
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", MIXED)]);
    let file = snapshot.file_id(&uris[0]).expect("file id");
    let type_anchor = arkts_lsp::text::TextPosition::new(
        u32::try_from(offset_of_any(MIXED, "box", 0) + "box".len()).expect("offset"),
    );
    let parameter_anchor = arkts_lsp::text::TextPosition::new(
        u32::try_from(offset_of_any(MIXED, "'a'", 0)).expect("offset"),
    );
    assert!(
        arkts_lsp::analysis::hints::hint_at(
            &snapshot,
            file,
            type_anchor,
            arkts_lsp::analysis::hints::HintKind::Type,
        )
        .is_some(),
        "the type anchor answers the type family"
    );
    assert!(
        arkts_lsp::analysis::hints::hint_at(
            &snapshot,
            file,
            type_anchor,
            arkts_lsp::analysis::hints::HintKind::Parameter,
        )
        .is_none(),
        "the type anchor answers nothing for the parameter family"
    );
    assert!(
        arkts_lsp::analysis::hints::hint_at(
            &snapshot,
            file,
            parameter_anchor,
            arkts_lsp::analysis::hints::HintKind::Parameter,
        )
        .is_some(),
        "the argument anchor answers the parameter family"
    );
    assert!(
        arkts_lsp::analysis::hints::hint_at(
            &snapshot,
            file,
            parameter_anchor,
            arkts_lsp::analysis::hints::HintKind::Type,
        )
        .is_none(),
        "the argument anchor answers nothing for the type family"
    );
}

#[test]
fn a_repeated_hint_request_does_not_re_infer_the_module_body() {
    // The module body is keyed in the inference memo like any other body: a
    // second request over the same snapshot answers every module-body
    // candidate from the cache instead of re-running the whole module body per
    // candidate (the pre-fix behaviour, where `def_body_span` refused the
    // module-body index).
    use arkts_lsp::analysis::query::QueryKind;

    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", MODULE_BODY)]);
    let first = hints(&snapshot, &params(&uris[0], whole(MODULE_BODY)));
    assert!(!first.is_empty(), "the fixture must produce hints");
    let after_first = snapshot.query_executions(QueryKind::Inference);
    let second = hints(&snapshot, &params(&uris[0], whole(MODULE_BODY)));
    assert_eq!(view(&second), view(&first), "the answer is unchanged");
    assert_eq!(
        snapshot.query_executions(QueryKind::Inference),
        after_first,
        "a repeated request runs no inference: the module body is memoized"
    );
}

const UTF16_MODULE: &str = "if (true) {\r\n  const s = '🦀', box = 1;\r\n}\r\n";

#[test]
fn utf16_columns_and_crlf_lines_are_projected_inside_a_top_level_block() {
    // The same UTF-16/CRLF projection as the function-body fixture, but over
    // the module body's own block: a top-level statement block's declarations
    // go through the widened def lookup, and their columns must be the UTF-16
    // ones.
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", UTF16_MODULE)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(UTF16_MODULE)));
    let types = type_hints(&hints);

    // Line 1 is `  const s = '🦀', box = 1;`: `s` ends at UTF-16 column 9 and
    // `box` at 21, even though the emoji is four UTF-8 bytes.
    assert!(
        types.contains(&(1, 9, InlayHintKind::TYPE, ": '🦀'".to_string())),
        "the first top-level block binding sits at its UTF-16 column: {types:?}"
    );
    assert!(
        types.contains(&(1, 21, InlayHintKind::TYPE, ": 1".to_string())),
        "the second top-level block binding counts the emoji as two units: {types:?}"
    );
    assert_eq!(
        types.len(),
        2,
        "both unannotated top-level block declarators are hinted: {types:?}"
    );
}

// ------------------------------------------------------- inherited members

const HERITAGE: &str = r#"class Base {
  move(dx: number, dy: number): void {}

  rename(value: string): void {}
}

class Mid extends Base {}

class Leaf extends Mid {
  own(flag: boolean): void {}
}

interface Deliverer {
  deliver(payload: string, count: number): void {}
}

class UsesDefault implements Deliverer {}

function use(leaf: Leaf, uses: UsesDefault): void {
  leaf.move(1, 2);
  leaf.rename('a');
  uses.deliver('b', 3);
}
"#;

#[test]
fn inherited_member_parameters_name_the_base_declaration() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", HERITAGE)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(HERITAGE)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(HERITAGE, "1, 2", 0, InlayHintKind::PARAMETER, "dx:")),
        "an extends-chain member names the base declaration's first parameter: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(HERITAGE, "2);", 0, InlayHintKind::PARAMETER, "dy:")),
        "an extends-chain member names the base declaration's second parameter: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(HERITAGE, "'a'", 0, InlayHintKind::PARAMETER, "value:")),
        "a member two extends levels up still names its declaration: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(
            HERITAGE,
            "'b'",
            0,
            InlayHintKind::PARAMETER,
            "payload:"
        )),
        "an interface default implementation names its declaration: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(HERITAGE, "3);", 0, InlayHintKind::PARAMETER, "count:")),
        "an interface default implementation names every parameter: {parameters:?}"
    );
    assert_eq!(
        parameters.len(),
        5,
        "only the five call arguments are parameter hints: {parameters:?}"
    );

    let hint = hints
        .iter()
        .find(|hint| label_of(hint) == "dx:")
        .expect("the inherited first-parameter hint");
    let resolved = resolve_inlay_hint(&snapshot, hint);
    match resolved.tooltip {
        Some(InlayHintTooltip::String(header)) => assert_eq!(
            header, "move(dx: number, dy: number)",
            "resolve attaches the inherited declaration's own header"
        ),
        other => panic!("resolve must attach a string tooltip, got {other:?}"),
    }
}

const INTERFACE_HERITAGE: &str = r#"interface Task {
  run(value: number, flag: boolean): void {}
}

interface SubTask extends Task {}

class Impl implements SubTask {}

class Override {
  act(base: number): void {}
}

class Overriding extends Override {
  act(derived: string): void {}
}

function use(impl: Impl, overriding: Overriding): void {
  impl.run(1, true);
  overriding.act('x');
}
"#;

#[test]
fn interface_defaults_follow_the_extends_chain_and_an_override_shadows_its_base() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", INTERFACE_HERITAGE)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(INTERFACE_HERITAGE)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(
            INTERFACE_HERITAGE,
            "1, true",
            0,
            InlayHintKind::PARAMETER,
            "value:"
        )),
        "a default implementation inherited through interface extends is named: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(
            INTERFACE_HERITAGE,
            "true);",
            0,
            InlayHintKind::PARAMETER,
            "flag:"
        )),
        "the default implementation's second parameter is named: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(
            INTERFACE_HERITAGE,
            "'x'",
            0,
            InlayHintKind::PARAMETER,
            "derived:"
        )),
        "the nearest override supplies the parameter name, not its base: {parameters:?}"
    );
    assert!(
        !parameters.iter().any(|(_, _, _, label)| label == "base:"),
        "the shadowed base declaration is never published: {parameters:?}"
    );
}

const AMBIGUOUS_DEFAULTS: &str = r#"interface Left {
  pick(value: number): void {}
}

interface Right {
  pick(value: number): void {}
}

class Both implements Left, Right {}

function use(both: Both): void {
  both.pick(1);
}
"#;

#[test]
fn two_interface_defaults_are_ambiguous_and_stay_silent() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", AMBIGUOUS_DEFAULTS)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(AMBIGUOUS_DEFAULTS)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.is_empty(),
        "two inherited default implementations do not prove one declaration: {parameters:?}"
    );
}

const CROSS_FILE_HERITAGE: &str = r#"export class Base {
  combine(seed: number, fallback: number): void {}
}
"#;

const CROSS_FILE_USE: &str = r#"import { Base } from './lib';

class Child extends Base {}

function use(child: Child): void {
  child.combine(1, 2);
}
"#;

#[test]
fn a_cross_file_inherited_member_names_its_base() {
    let (_project, uris, snapshot) = fixture_snapshot(&[
        ("entry/lib.ets", CROSS_FILE_HERITAGE),
        ("entry/main.ets", CROSS_FILE_USE),
    ]);
    let hints = hints(&snapshot, &params(&uris[1], whole(CROSS_FILE_USE)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(
            CROSS_FILE_USE,
            "1, 2",
            0,
            InlayHintKind::PARAMETER,
            "seed:"
        )),
        "a base imported from another project file is read: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(
            CROSS_FILE_USE,
            "2);",
            0,
            InlayHintKind::PARAMETER,
            "fallback:"
        )),
        "every inherited parameter is named: {parameters:?}"
    );
}

const BINDINGS: &str = r#"class Box {
  value = 1;
}

function use(source: Box, items: number[]): void {
  const box = source;
  const { value } = source;
  const [first] = items;
  for (const item of items) {
    item;
  }
  try {
    source;
  } catch (error) {
    error;
  }
}
"#;

#[test]
fn destructuring_loop_and_catch_bindings_stay_silent() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", BINDINGS)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(BINDINGS)));
    let types = type_hints(&hints);

    // The positive control: the scan really ran and inferred this binding.
    assert!(
        types.contains(&after(BINDINGS, "box", 0, InlayHintKind::TYPE, ": Box")),
        "the plain binding in the same body is still hinted: {types:?}"
    );
    assert_eq!(
        types.len(),
        1,
        "no destructuring, for-of or catch binding gains a guessed type: {types:?}"
    );
    for (needle, binding) in [
        ("value }", "value"),
        ("first]", "first"),
        ("item of", "item"),
        ("error)", "error"),
    ] {
        let start = offset_of_any(BINDINGS, needle, 0);
        let anchor = position_at(BINDINGS, start + binding.len());
        assert!(
            !hints
                .iter()
                .any(|hint| (hint.position.line, hint.position.character)
                    == (anchor.line, anchor.character)),
            "`{binding}` names no single structured binding and must stay silent"
        );
    }
}

const DESTRUCTURED_PARAMETER: &str = r#"class Box {
  value = 1;
}

function destructured({ value }: Box): void {}

function use(source: Box): void {
  destructured(source);
}
"#;

#[test]
fn a_destructured_callee_parameter_has_no_name_and_stays_silent() {
    let (_project, uris, snapshot) =
        fixture_snapshot(&[("entry/main.ets", DESTRUCTURED_PARAMETER)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(DESTRUCTURED_PARAMETER)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.is_empty(),
        "a destructuring pattern is not a declared parameter name: {parameters:?}"
    );
}

const INHERITED_OVERLOAD: &str = r#"class OverBase {
  run(value: number): void;
  run(text: string, flag: boolean): void;
  run(value: number | string, flag?: boolean): void {}
}

class OverChild extends OverBase {}

function use(child: OverChild): void {
  child.run('y', true);
}
"#;

#[test]
fn an_inherited_overload_names_the_selected_candidate() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", INHERITED_OVERLOAD)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(INHERITED_OVERLOAD)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(
            INHERITED_OVERLOAD,
            "'y'",
            0,
            InlayHintKind::PARAMETER,
            "text:"
        )),
        "the selected inherited overload's first parameter is named: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(
            INHERITED_OVERLOAD,
            "true",
            0,
            InlayHintKind::PARAMETER,
            "flag:"
        )),
        "the selected inherited overload's second parameter is named: {parameters:?}"
    );
    assert!(
        !parameters.iter().any(|(_, _, _, label)| label == "value:"),
        "the unselected inherited overload is not published: {parameters:?}"
    );
}

const INTERFACE_RECEIVER: &str = r#"interface Runner {
  run(value: number, flag: boolean): void {}
}

function use(runner: Runner): void {
  runner.run(1, true);
}
"#;

#[test]
fn an_interface_typed_receiver_names_its_declaration() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", INTERFACE_RECEIVER)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(INTERFACE_RECEIVER)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(
            INTERFACE_RECEIVER,
            "1, true",
            0,
            InlayHintKind::PARAMETER,
            "value:"
        )),
        "a call through an interface type names its declaration: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(
            INTERFACE_RECEIVER,
            "true);",
            0,
            InlayHintKind::PARAMETER,
            "flag:"
        )),
        "every interface parameter is named: {parameters:?}"
    );
}

const UNKNOWN_RECEIVER: &str = r#"function use(source: UnknownType): void {
  source.move(1, 2);
}
"#;

#[test]
fn an_unresolved_receiver_never_invents_parameter_names() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", UNKNOWN_RECEIVER)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(UNKNOWN_RECEIVER)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.is_empty(),
        "no declaration is proven for an unresolved receiver: {parameters:?}"
    );
}

// ------------------------------------------------ fail-closed shadowing

/// A parameter whose type the shared model cannot resolve shadows a top-level
/// function of the same name: the call's callee is the parameter, so a
/// declaration read by that name would publish another binding's parameter.
const UNKNOWN_CALLEE_SHADOW: &str = r#"function handler(value: number): void {}

function pair(left: number): void {}

function use(handler: UnknownType): void {
  handler(1);
  pair(2);
}
"#;

#[test]
fn an_unknown_typed_parameter_shadowing_a_function_stays_silent() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", UNKNOWN_CALLEE_SHADOW)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(UNKNOWN_CALLEE_SHADOW)));
    let parameters = parameter_hints(&hints);

    // The positive control: the scan ran and named the ordinary local call.
    assert!(
        parameters.contains(&at(
            UNKNOWN_CALLEE_SHADOW,
            "2);",
            0,
            InlayHintKind::PARAMETER,
            "left:"
        )),
        "the local function call is still named: {parameters:?}"
    );
    assert!(
        !parameters.iter().any(|(_, _, _, label)| label == "value:"),
        "a callee shadowed by an unknown-typed parameter names no module function: {parameters:?}"
    );
    assert_eq!(
        parameters.len(),
        1,
        "only the provable call argument gains a parameter hint: {parameters:?}"
    );
}

/// A generic type parameter shadowing a top-level function: the callee is the
/// binding, whose call signature the model cannot read.
const GENERIC_CALLEE_SHADOW: &str = r#"function handler(value: number): void {}

function pair(left: number): void {}

function use<T>(handler: T): void {
  handler(1);
  pair(2);
}
"#;

#[test]
fn a_generic_parameter_shadowing_a_function_stays_silent() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", GENERIC_CALLEE_SHADOW)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(GENERIC_CALLEE_SHADOW)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(
            GENERIC_CALLEE_SHADOW,
            "2);",
            0,
            InlayHintKind::PARAMETER,
            "left:"
        )),
        "the local function call is still named: {parameters:?}"
    );
    assert!(
        !parameters.iter().any(|(_, _, _, label)| label == "value:"),
        "a callee shadowed by a generic parameter names no module function: {parameters:?}"
    );
    assert_eq!(
        parameters.len(),
        1,
        "only the provable call argument gains a parameter hint: {parameters:?}"
    );
}

/// A cyclic `extends` chain that also declares an interface default: the cycle
/// refuses the chain, so the default must not answer in the chain's place.
const CYCLIC_HERITAGE_WITH_DEFAULT: &str = r#"interface Deliverer {
  deliver(payload: string): void {}
}

class A extends B implements Deliverer {}

class B extends A {}

class Fine implements Deliverer {}

function use(a: A, fine: Fine): void {
  a.deliver(1);
  fine.deliver('x');
}
"#;

#[test]
fn a_cyclic_base_chain_does_not_fall_through_to_an_interface_default() {
    let (_project, uris, snapshot) =
        fixture_snapshot(&[("entry/main.ets", CYCLIC_HERITAGE_WITH_DEFAULT)]);
    let hints = hints(
        &snapshot,
        &params(&uris[0], whole(CYCLIC_HERITAGE_WITH_DEFAULT)),
    );
    let parameters = parameter_hints(&hints);

    // The positive control: an unrelated, well-formed implementor keeps its
    // default's name.
    assert!(
        parameters.contains(&at(
            CYCLIC_HERITAGE_WITH_DEFAULT,
            "'x'",
            0,
            InlayHintKind::PARAMETER,
            "payload:"
        )),
        "the well-formed default implementation is still named: {parameters:?}"
    );
    assert!(
        !parameters.contains(&at(
            CYCLIC_HERITAGE_WITH_DEFAULT,
            "1);",
            0,
            InlayHintKind::PARAMETER,
            "payload:"
        )),
        "the refused chain's call argument is not named by the interface default: {parameters:?}"
    );
    assert_eq!(
        parameters.len(),
        1,
        "only the well-formed receiver's argument is named: {parameters:?}"
    );
}

/// A `levels`-class chain `C0 extends C1 ...` whose deepest class declares the
/// member, plus a provable local call as the positive control.
fn heritage_chain(levels: usize) -> String {
    let mut source = String::new();
    for index in 0..levels - 1 {
        source.push_str(&format!("class C{index} extends C{} {{}}\n", index + 1));
    }
    source.push_str(&format!(
        "class C{} {{\n  move(step: number): void {{}}\n}}\n\n\
         function pair(left: number): void {{}}\n\n\
         function use(c: C0): void {{\n  c.move(1);\n  pair(2);\n}}\n",
        levels - 1
    ));
    source
}

#[test]
fn a_member_sixteen_bases_up_is_named() {
    let source = heritage_chain(16);
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", source.as_str())]);
    let hints = hints(&snapshot, &params(&uris[0], whole(source.as_str())));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(
            source.as_str(),
            "1);",
            0,
            InlayHintKind::PARAMETER,
            "step:"
        )),
        "a declaration exactly at the depth bound is named: {parameters:?}"
    );
    assert!(
        parameters.contains(&at(
            source.as_str(),
            "2);",
            0,
            InlayHintKind::PARAMETER,
            "left:"
        )),
        "the positive control call is still named: {parameters:?}"
    );
    assert_eq!(
        parameters.len(),
        2,
        "both provable call arguments are named: {parameters:?}"
    );
}

#[test]
fn a_member_seventeen_bases_up_is_refused() {
    let source = heritage_chain(17);
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", source.as_str())]);
    let hints = hints(&snapshot, &params(&uris[0], whole(source.as_str())));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(
            source.as_str(),
            "2);",
            0,
            InlayHintKind::PARAMETER,
            "left:"
        )),
        "the positive control call is still named: {parameters:?}"
    );
    assert!(
        !parameters.contains(&at(
            source.as_str(),
            "1);",
            0,
            InlayHintKind::PARAMETER,
            "step:"
        )),
        "a declaration beyond the depth bound is refused, not guessed: {parameters:?}"
    );
    assert_eq!(
        parameters.len(),
        1,
        "only the provable call argument gains a parameter hint: {parameters:?}"
    );
}

/// A field and a get/set pair hide a base method of the same name: the call's
/// declaration is a property, not that method.
const SHADOWED_BY_PROPERTIES: &str = r#"class Base {
  deliver(payload: string): void {}
}

class FieldShadow extends Base {
  deliver = 1;
}

class AccessorShadow extends Base {
  get deliver(): number {
    return 1;
  }

  set deliver(payload: string) {}
}

class Plain extends Base {}

function use(field: FieldShadow, accessor: AccessorShadow, plain: Plain): void {
  field.deliver('x');
  accessor.deliver('y');
  plain.deliver('z');
}
"#;

#[test]
fn a_property_shadowing_a_base_method_stays_silent() {
    let (_project, uris, snapshot) =
        fixture_snapshot(&[("entry/main.ets", SHADOWED_BY_PROPERTIES)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(SHADOWED_BY_PROPERTIES)));
    let parameters = parameter_hints(&hints);

    for (needle, message) in [
        (
            "'x'",
            "a field shadowing the base method names no parameter",
        ),
        (
            "'y'",
            "an accessor shadowing the base method names no parameter",
        ),
    ] {
        assert!(
            !parameters.contains(&at(
                SHADOWED_BY_PROPERTIES,
                needle,
                0,
                InlayHintKind::PARAMETER,
                "payload:"
            )),
            "{message}: {parameters:?}"
        );
    }
    // The positive control: an unrelated subclass still reads the base method.
    assert!(
        parameters.contains(&at(
            SHADOWED_BY_PROPERTIES,
            "'z'",
            0,
            InlayHintKind::PARAMETER,
            "payload:"
        )),
        "the plain subclass is still named from the base: {parameters:?}"
    );
    assert_eq!(
        parameters.len(),
        1,
        "only the provable call argument gains a parameter hint: {parameters:?}"
    );
}

/// A base the surface cannot resolve might declare the member: the shorter
/// chain is not a proof.
const UNRESOLVED_BASE: &str = r#"class Child extends MissingBase {}

function pair(left: number): void {}

function use(child: Child): void {
  child.move(1);
  pair(2);
}
"#;

#[test]
fn an_unresolved_base_never_invents_parameter_names() {
    let (_project, uris, snapshot) = fixture_snapshot(&[("entry/main.ets", UNRESOLVED_BASE)]);
    let hints = hints(&snapshot, &params(&uris[0], whole(UNRESOLVED_BASE)));
    let parameters = parameter_hints(&hints);

    assert!(
        parameters.contains(&at(
            UNRESOLVED_BASE,
            "2);",
            0,
            InlayHintKind::PARAMETER,
            "left:"
        )),
        "the positive control call is still named: {parameters:?}"
    );
    assert_eq!(
        parameters.len(),
        1,
        "an unresolved base leaves the member's parameter unnamed: {parameters:?}"
    );
}
