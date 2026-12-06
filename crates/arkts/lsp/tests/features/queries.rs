//! Hermetic unit tests for the navigation features (design §10.1, gap plan
//! §P5): definition, references, hover, rename, and signature help over
//! inline sources.
//!
//! No fixtures on disk and no protocol: an [`AnalysisHost`] over a synthetic
//! project (`SdkModel::empty()`, no source roots — the document language
//! decides the parse mode, per the `unit_diagnostics.rs` convention) is
//! queried through the feature functions directly. Assertions are exact
//! UTF-16 ranges/contents; the `range_of`/`position_of` helpers derive them
//! from the inline sources so nothing depends on absolute paths.
//!
//! Coverage per the repository test contract: success (definition hit at the
//! declaration and at a use site; references with and without the
//! declaration; hover on function, field, and decorated struct; import
//! binding; rename of a declaration with uses across scopes; signature help
//! in nested, method, and constructor calls), boundary (whitespace, keyword,
//! string literal, template text, comment, out-of-range), failure
//! (unresolved identifier and invalid rename names — null/empty or an
//! error, never a panic), and cleanup (repeated calls return identical
//! results).

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::semantics::{Absent, DeclarationSet};
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::lsp_projection::to_lsp_range;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{InvalidRename, RenameError, prepare_rename, rename};
use arkts_lsp::features::signature_help::signature_help;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::text::TextPosition;
use arkts_lsp_test_support::coords::offset_of_any as offset_of;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::snapshot::snapshot_for;

const URI: &str = "file:///workspace/project/entry/src/main/ets/page.ets";

/// Declaration and use of a module const plus a function and its calls.
const SOURCES_OK: &str = "const limit = 1;\nfunction bump(): number {\n  return limit + bump();\n}\nconst next = bump();\n";

/// Import binding, its use, a string occurrence, and an unbound identifier.
const SOURCES_BOUNDARY: &str = "import helper from './module';\nconst label = 'helper';\nconst used = helper();\nconst other = missing;\n";

/// Decorated ArkUI struct with a decorated field and a method member.
const SOURCES_DECORATED: &str = "@Entry\n@Component\nstruct Index {\n  @State count: number = 0\n\n  build(): void {\n    count = count + 1\n  }\n}\n";

/// Nested calls, a class with a method and a constructor, and a rest
/// parameter function, for signature help.
const SOURCES_CALLS: &str = "function outer(a: number, b: string): number {\n  return 0;\n}\nfunction inner(c: number) {\n  return c;\n}\nfunction sum(...values: number[]) {\n  return 0;\n}\nfunction pick(first: number, second: number, third: number) {\n  return first;\n}\nclass Calc {\n  add(a: number, b: number): number {\n    return a + b;\n  }\n  constructor(label: string) {}\n  run(): number {\n    return this.add(1, 2);\n  }\n}\nconst nested = outer(inner(1), 'x');\nconst rest = sum(1, 2, 3);\nconst picked = pick(sum(1, 2), 3, 4);\nconst made = new Calc('calc');\n";

/// Comment, string, and template occurrences of a callable name, an unknown
/// callee, and a keyword "call", for signature help boundaries.
const SOURCES_TRIVIA: &str = "function greet(name: string) {\n  return name;\n}\n// greet(\nconst waved = greet('hi');\nconst templated = `greet(`;\nconst unknown = mystery(1);\nif (waved) {\n  waved;\n}\n";

/// Inference-backed signature help: an annotated top-level function, a
/// parameterless function, a generic function, a rest-parameter arrow held in
/// a const declarator, an object-literal method receiver, nested shadowing
/// declarators, an optional call, and a call following a non-BMP character
/// (UTF-16 accounting).
const SOURCES_TYPED: &str = concat!(
    "function typed(a: number, b: string): number {\n  return a;\n}\n",
    "function bare(): void {}\n",
    "function generic<T>(value: T): T {\n  return value;\n}\n",
    "const held = (left: number, right: string) => left;\n",
    "const spread = (...items: number[]) => items;\n",
    "const literal = { f(a: number, b: string) { return a; } };\n",
    "const typedCall = typed(1, 'x');\n",
    "const bareCall = bare();\n",
    "const genericCall = generic(1);\n",
    "const heldCall = held(1, 'x');\n",
    "const spreadCall = spread(1, 2, 3);\n",
    "const literalCall = literal.f(1, 'x');\n",
    "const optionalCall = held?.(1);\n",
    "const smiley = '\u{1F600}' + typed(1, 'x');\n",
    "const 名前 = (幅: number) => 幅;\n",
    "const namedCall = 名前(1);\n",
    "const shadowed = (outer: number) => outer;\n",
    "function scoped() {\n",
    "  const inner = (step: number, label: string) => step;\n",
    "  const shadowed = (shadow: string) => shadow;\n",
    "  const localLiteral = { m(alpha: number) { return alpha; } };\n",
    "  const nested = () => {\n",
    "    const inner = (other: string) => other;\n",
    "    return inner('x');\n",
    "  };\n",
    "  return inner(1, 'x') + shadowed('x') + localLiteral.m(1) + nested();\n",
    "}\n",
);

/// Broken and unresolvable callees for signature help recovery: an
/// import-bound and an unknown name, an unterminated argument list, a
/// receiver whose members inference cannot model, and damaged declarations
/// (missing body brace) wrapping a healthy call.
const SOURCES_SIG_RECOVERY: &str = concat!(
    "import helper from './module';\n",
    "function intact(a: number) {\n  return a;\n}\n",
    "class Holder {\n  keep(a: number): number {\n    return a;\n  }\n}\n",
    "const unknownCall = mystery(1);\n",
    "const importCall = helper(1);\n",
    "const unterminated = intact(1, ;\n",
    "const classCall = Holder.keep(1);\n",
    "const brokenArrow = (a: number) => { return a;\n",
    "const afterArrow = intact(1);\n",
    "function damagedBody(a: number, b: string) {\n  return a;\n",
);

/// Scope symbols, a class with members, an enum, member receivers (`this.`,
/// an enum name, an unknown object), a comment, and a partial keyword, for
/// completion.
const SOURCES_COMPLETION: &str = "const limit = 1;\nclass Keeper {\n  kept: number = 0\n\n  keep(a: number): number {\n    return this.ke;\n  }\n}\nenum Color {\n  Red,\n  Green = 2,\n}\nconst tinted = Color.Red;\nconst stray = mystery.any;\nconst alt = Color. ;\n// nothing here\nwhi\n";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: arkts_lsp::project::SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "unit-features".to_string(),
    })
}

// divergence: same signature as arkts_lsp_test_support::coords::range_of, but the body means something the shared one must not.
/// Exact UTF-16 range of the `occurrence`-th (0-based) `needle` occurrence.
fn range_of(source: &str, needle: &str, occurrence: usize) -> lsp_types::Range {
    let start = offset_of(source, needle, occurrence);
    let end = start + needle.len();
    lsp_types::Range {
        start: position_at(source, start),
        end: position_at(source, end),
    }
}

// divergence: same signature as arkts_lsp_test_support::coords::position_of, but the body means something the shared one must not.
/// LSP position at the start of the `occurrence`-th (0-based) `needle`.
fn position_of(source: &str, needle: &str, occurrence: usize) -> lsp_types::Position {
    position_at(source, offset_of(source, needle, occurrence))
}

// divergence: same signature as arkts_lsp_test_support::coords::position_after, but the body means something the shared one must not.
/// LSP position directly after the `occurrence`-th (0-based) `needle`.
fn position_after(source: &str, needle: &str, occurrence: usize) -> lsp_types::Position {
    position_at(source, offset_of(source, needle, occurrence) + needle.len())
}

/// The markdown value of a hover, asserting the markdown contents kind.
fn hover_value(
    snapshot: &arkts_lsp::analysis::AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> String {
    let hovered = hover(snapshot, uri, position).expect("hover answers");
    let lsp_types::HoverContents::Markup(markup) = hovered.contents else {
        panic!("hover uses markdown contents");
    };
    assert_eq!(markup.kind, lsp_types::MarkupKind::Markdown);
    markup.value
}

fn document_uri() -> lsp_types::Uri {
    URI.parse().expect("valid URI")
}

fn location(range: lsp_types::Range) -> lsp_types::Location {
    lsp_types::Location {
        uri: document_uri(),
        range,
    }
}

// ---------------------------------------------------------------------------
// Success
// ---------------------------------------------------------------------------

#[test]
fn definition_resolves_at_declaration_and_at_use_site() {
    let snapshot = snapshot_for(project(), URI, SOURCES_OK);
    let declaration = location(range_of(SOURCES_OK, "limit", 0));
    // On the declaration itself...
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_OK, "limit", 0)),
        Some(declaration.clone())
    );
    // ...and on the use site inside `bump` (line 2): same declaration.
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_OK, "limit", 1)),
        Some(declaration)
    );
    // A function reference navigates to its declaration, not the call.
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_OK, "bump", 2)),
        Some(location(range_of(SOURCES_OK, "bump", 0)))
    );
}

#[test]
fn definition_on_unresolvable_import_binding_stays_in_file() {
    let snapshot = snapshot_for(project(), URI, SOURCES_BOUNDARY);
    // The import specifier './module' resolves to no existing file, so the
    // import binding falls back to the binding token in the import
    // statement — never a wrong cross-file location.
    assert_eq!(
        definition(&snapshot, URI, position_of(SOURCES_BOUNDARY, "helper", 0)),
        Some(location(range_of(SOURCES_BOUNDARY, "helper", 0)))
    );
}

#[test]
fn references_report_uses_with_and_without_the_declaration() {
    let snapshot = snapshot_for(project(), URI, SOURCES_OK);
    let declaration = location(range_of(SOURCES_OK, "limit", 0));
    let use_site = location(range_of(SOURCES_OK, "limit", 1));
    for at in [
        position_of(SOURCES_OK, "limit", 0),
        position_of(SOURCES_OK, "limit", 1),
    ] {
        assert_eq!(
            references(&snapshot, URI, at, true),
            vec![declaration.clone(), use_site.clone()]
        );
        assert_eq!(
            references(&snapshot, URI, at, false),
            vec![use_site.clone()]
        );
    }
}

#[test]
fn references_exclude_other_bindings_and_string_occurrences() {
    let snapshot = snapshot_for(project(), URI, SOURCES_BOUNDARY);
    // `helper` is spelled by the import binding (line 0), the string
    // content (line 1), and the call (line 2). Only the binding is the
    // declaration; the string is not an identifier; the call is the only
    // use.
    let binding = location(range_of(SOURCES_BOUNDARY, "helper", 0));
    let use_site = location(range_of(SOURCES_BOUNDARY, "helper", 2));
    assert_eq!(
        references(
            &snapshot,
            URI,
            position_of(SOURCES_BOUNDARY, "helper", 2),
            true
        ),
        vec![binding.clone(), use_site.clone()]
    );
    // From the binding itself without the declaration: only the call.
    assert_eq!(
        references(
            &snapshot,
            URI,
            position_of(SOURCES_BOUNDARY, "helper", 0),
            false
        ),
        vec![use_site]
    );
}

#[test]
fn hover_renders_function_field_and_decorated_struct() {
    let snapshot = snapshot_for(project(), URI, SOURCES_DECORATED);

    let field =
        hover(&snapshot, URI, position_of(SOURCES_DECORATED, "count", 0)).expect("field hover");
    let lsp_types::HoverContents::Markup(markup) = &field.contents else {
        panic!("hover uses markdown contents");
    };
    assert_eq!(markup.kind, lsp_types::MarkupKind::Markdown);
    assert_eq!(
        markup.value,
        "```ets\n(property) Index.count: number\n```\n\ndeclared at line 3, character 9"
    );
    assert_eq!(field.range, Some(range_of(SOURCES_DECORATED, "count", 0)));

    let build =
        hover(&snapshot, URI, position_of(SOURCES_DECORATED, "build", 0)).expect("method hover");
    let lsp_types::HoverContents::Markup(markup) = &build.contents else {
        panic!("hover uses markdown contents");
    };
    assert_eq!(
        markup.value,
        "```ets\n(method) Index.build(): void\n```\n\ndeclared at line 5, character 2"
    );
    assert_eq!(build.range, Some(range_of(SOURCES_DECORATED, "build", 0)));

    let index =
        hover(&snapshot, URI, position_of(SOURCES_DECORATED, "Index", 0)).expect("struct hover");
    let lsp_types::HoverContents::Markup(markup) = &index.contents else {
        panic!("hover uses markdown");
    };
    assert_eq!(
        markup.value,
        "```ets\n@Entry @Component struct Index\n```\n\ndeclared at line 2, character 7"
    );
}

#[test]
fn hover_type_members_are_owner_qualified_only_when_the_written_shape_is_complete() {
    let source = "class Box<T extends object, U = string> {\n  value?: T\n  get(input: T): U {\n    return input as U;\n  }\n}\nclass Fallback {\n  count = 0\n  build() {\n    this.count += 1\n  }\n}\n";
    let snapshot = snapshot_for(project(), URI, source);

    let value =
        hover(&snapshot, URI, position_of(source, "value", 0)).expect("generic optional property");
    let lsp_types::HoverContents::Markup(markup) = &value.contents else {
        panic!("hover uses markdown");
    };
    assert_eq!(
        markup.value,
        "```ets\n(property) Box<T, U>.value?: T | undefined\n```\n\ndeclared at line 1, character 2"
    );

    let get = hover(&snapshot, URI, position_of(source, "get", 0)).expect("generic method");
    let lsp_types::HoverContents::Markup(markup) = &get.contents else {
        panic!("hover uses markdown");
    };
    assert_eq!(
        markup.value,
        "```ets\n(method) Box<T, U>.get(input: T): U\n```\n\ndeclared at line 2, character 2"
    );

    assert_eq!(
        hover_value(&snapshot, URI, position_of(source, "count", 0)),
        "```ets\nfield count\n```\n\ndeclared at line 7, character 2",
        "an inferred property type keeps the historical binder answer"
    );
    assert_eq!(
        hover_value(&snapshot, URI, position_of(source, "build", 0)),
        "```ets\nfunction build\n```\n\ndeclared at line 8, character 2",
        "an inferred return type keeps the historical binder answer"
    );
    assert_eq!(
        hover(&snapshot, URI, position_of(source, "value", 0)),
        hover(&snapshot, URI, position_of(source, "value", 0)),
        "repeated member hovers are deterministic"
    );
}

#[test]
fn hover_type_members_keep_nested_owners_optional_methods_and_const_parameters() {
    let source = concat!(
        "namespace Outer {\n",
        "  export interface Inner<T> {\n",
        "    value?: string\n",
        "    transform?<U>(input: T): U\n",
        "  }\n",
        "}\n",
        "class Box<const T> {\n",
        "  method(value: T): T { return value }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    let assert_member = |needle: &str, headline: &str, line: u32, character: u32| {
        let hovered =
            hover(&snapshot, URI, position_of(source, needle, 0)).expect("member hover answers");
        let lsp_types::HoverContents::Markup(markup) = &hovered.contents else {
            panic!("hover uses markdown");
        };
        assert_eq!(
            markup.value,
            format!("```ets\n{headline}\n```\n\ndeclared at line {line}, character {character}")
        );
        assert_eq!(hovered.range, Some(range_of(source, needle, 0)));
    };

    assert_member(
        "value",
        "(property) Inner<T>.value?: string | undefined",
        2,
        4,
    );
    assert_member(
        "transform",
        "(method) Inner<T>.transform?<U>(input: T): U",
        3,
        4,
    );
    assert_member("method", "(method) Box<T>.method(value: T): T", 7, 2);
}

#[test]
fn hover_type_members_keep_declaration_owners_under_same_name_interference() {
    let source = concat!(
        "class Alpha<in T, out U> {\n",
        "  count: string\n",
        "  transform?<R>(input: T): R { return input as R }\n",
        "}\n",
        "class Beta<const T, in U, out V> {\n",
        "  count: number\n",
        "  transform?<R>(input: U): R { return input as R }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    let assert_declaration =
        |needle: &str, occurrence: usize, headline: &str, line: u32, character: u32| {
            let hovered = hover(&snapshot, URI, position_of(source, needle, occurrence))
                .expect("declaration hover answers");
            let lsp_types::HoverContents::Markup(markup) = &hovered.contents else {
                panic!("hover uses markdown");
            };
            assert_eq!(
                markup.value,
                format!(
                    "```ets\n{headline}\n```\n\ndeclared at line {line}, character {character}"
                )
            );
            assert_eq!(
                hovered.range,
                Some(range_of(source, needle, occurrence)),
                "the declaration's own range stays the hover range"
            );
        };

    assert_declaration("count", 0, "(property) Alpha<T, U>.count: string", 1, 2);
    assert_declaration("count", 1, "(property) Beta<T, U, V>.count: number", 5, 2);
    assert_declaration(
        "transform",
        0,
        "(method) Alpha<T, U>.transform?<R>(input: T): R",
        2,
        2,
    );
    assert_declaration(
        "transform",
        1,
        "(method) Beta<T, U, V>.transform?<R>(input: U): R",
        6,
        2,
    );
}

#[test]
fn hover_on_import_binding_shows_module_specifier() {
    let snapshot = snapshot_for(project(), URI, SOURCES_BOUNDARY);
    let import =
        hover(&snapshot, URI, position_of(SOURCES_BOUNDARY, "helper", 0)).expect("import hover");
    let lsp_types::HoverContents::Markup(markup) = &import.contents else {
        panic!("hover uses markdown");
    };
    assert_eq!(
        markup.value,
        "```ets\nimport helper from \"./module\"\n```\n\ndeclared at line 0, character 7"
    );
}

// ---------------------------------------------------------------------------
// Boundary + failure
// ---------------------------------------------------------------------------

#[test]
fn boundary_positions_yield_null_and_empty_results() {
    let snapshot = snapshot_for(project(), URI, SOURCES_BOUNDARY);
    // Inside the string literal on line 1.
    let string = position_of(SOURCES_BOUNDARY, "helper", 1);
    // A reserved word: `const` on line 2.
    let keyword = position_of(SOURCES_BOUNDARY, "const", 2);
    // Whitespace between the `=` and `missing` on line 3.
    let between = lsp_types::Position {
        line: 3,
        character: 13,
    };
    for position in [string, between] {
        assert_eq!(definition(&snapshot, URI, position), None);
        assert_eq!(hover(&snapshot, URI, position), None);
        assert!(references(&snapshot, URI, position, true).is_empty());
    }

    // A `const` caret is a statement keyword: definition and hover stay null,
    // but references answer the declaration the statement introduces. The
    // product returns `other`'s set for this caret (fixed 1,000-point cases
    // `192f660271df84a0`, `4efe048d07091364`, `65a611dd623c197e`), so the old
    // empty expectation encoded pre- behaviour.
    assert_eq!(definition(&snapshot, URI, keyword), None);
    assert_eq!(hover(&snapshot, URI, keyword), None);
    assert_eq!(
        references(&snapshot, URI, keyword, true),
        vec![location(range_of(SOURCES_BOUNDARY, "other", 0))]
    );
}

#[test]
fn unresolved_identifiers_yield_null_and_empty_without_panicking() {
    let snapshot = snapshot_for(project(), URI, SOURCES_BOUNDARY);
    let unresolved = position_of(SOURCES_BOUNDARY, "missing", 0);
    assert_eq!(definition(&snapshot, URI, unresolved), None);
    assert_eq!(hover(&snapshot, URI, unresolved), None);
    assert_eq!(
        references(&snapshot, URI, unresolved, true),
        Vec::<lsp_types::Location>::new()
    );
    // Out-of-range positions clamp instead of panicking.
    let beyond = lsp_types::Position {
        line: 99,
        character: 99,
    };
    assert_eq!(definition(&snapshot, URI, beyond), None);
    assert_eq!(hover(&snapshot, URI, beyond), None);
    assert!(references(&snapshot, URI, beyond, true).is_empty());
}

// ---------------------------------------------------------------------------
// Rename + prepareRename
// ---------------------------------------------------------------------------

// divergence: no shared counterpart; no shared counterpart under this name.
/// The document's edits of a workspace edit, asserting the edit is keyed by
/// exactly the document URI.
fn edits_of(edit: lsp_types::WorkspaceEdit) -> Vec<lsp_types::TextEdit> {
    let mut documents = edit
        .changes
        .expect("changes keyed by document URI")
        .into_iter()
        .collect::<Vec<_>>();
    assert_eq!(documents.len(), 1, "one renamed document");
    let (document, edits) = documents.pop().expect("document edits");
    assert_eq!(document, document_uri(), "edits keyed by the document URI");
    edits
}

fn text_edit(range: lsp_types::Range, new_text: &str) -> lsp_types::TextEdit {
    lsp_types::TextEdit {
        range,
        new_text: new_text.to_string(),
    }
}

#[test]
fn rename_rewrites_declaration_and_use_sites_with_exact_edits() {
    let snapshot = snapshot_for(project(), URI, SOURCES_OK);
    let edit = rename(&snapshot, URI, position_of(SOURCES_OK, "limit", 0), "cap")
        .expect("valid new name")
        .expect("renamable symbol");
    assert_eq!(
        edits_of(edit),
        vec![
            text_edit(range_of(SOURCES_OK, "limit", 0), "cap"),
            text_edit(range_of(SOURCES_OK, "limit", 1), "cap"),
        ]
    );
}

#[test]
fn rename_covers_member_and_body_occurrences_across_scopes() {
    let snapshot = snapshot_for(project(), URI, SOURCES_DECORATED);
    // Renaming from the use site inside `build` reaches the field
    // declaration (line 3) and both occurrences in the method body (the
    // assignment target and the read).
    let edit = rename(
        &snapshot,
        URI,
        position_of(SOURCES_DECORATED, "count", 1),
        "hits",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    assert_eq!(
        edits_of(edit),
        vec![
            text_edit(range_of(SOURCES_DECORATED, "count", 0), "hits"),
            text_edit(range_of(SOURCES_DECORATED, "count", 1), "hits"),
            text_edit(range_of(SOURCES_DECORATED, "count", 2), "hits"),
        ]
    );
}

#[test]
fn rename_without_references_still_renames_the_declaration() {
    let snapshot = snapshot_for(project(), URI, SOURCES_BOUNDARY);
    let edit = rename(
        &snapshot,
        URI,
        position_of(SOURCES_BOUNDARY, "used", 0),
        "consumed",
    )
    .expect("valid new name")
    .expect("renamable declaration");
    assert_eq!(
        edits_of(edit),
        vec![text_edit(range_of(SOURCES_BOUNDARY, "used", 0), "consumed")]
    );
}

#[test]
fn prepare_rename_reports_range_and_placeholder_from_any_occurrence() {
    let snapshot = snapshot_for(project(), URI, SOURCES_OK);
    // The reported range is the identifier under the caret (the range a
    // client selects), with the symbol name as placeholder.
    let from =
        |occurrence| prepare_rename(&snapshot, URI, position_of(SOURCES_OK, "bump", occurrence));
    assert_eq!(
        from(0),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: range_of(SOURCES_OK, "bump", 0),
            placeholder: "bump".to_string(),
        })
    );
    assert_eq!(
        from(2),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: range_of(SOURCES_OK, "bump", 2),
            placeholder: "bump".to_string(),
        })
    );
}

#[test]
fn rename_rejects_reserved_word_targets_and_names_as_errors() {
    let snapshot = snapshot_for(project(), URI, SOURCES_BOUNDARY);
    // The target under the caret is a reserved word: protocol error.
    assert_eq!(
        rename(
            &snapshot,
            URI,
            position_of(SOURCES_BOUNDARY, "const", 2),
            "value"
        ),
        Err(RenameError::Invalid(InvalidRename(
            "cannot rename the reserved word 'const'".to_string()
        )))
    );
    // A valid target but a reserved new name: protocol error.
    assert_eq!(
        rename(
            &snapshot,
            URI,
            position_of(SOURCES_BOUNDARY, "used", 0),
            "class"
        ),
        Err(RenameError::Invalid(InvalidRename(
            "'class' is a reserved word and cannot be used as a name".to_string()
        )))
    );
    // A new name that is not an identifier at all.
    assert_eq!(
        rename(
            &snapshot,
            URI,
            position_of(SOURCES_BOUNDARY, "used", 0),
            "1abc"
        ),
        Err(RenameError::Invalid(InvalidRename(
            "'1abc' is not a valid ArkTS identifier".to_string()
        )))
    );
    assert_eq!(
        rename(&snapshot, URI, position_of(SOURCES_BOUNDARY, "used", 0), ""),
        Err(RenameError::Invalid(InvalidRename(
            "'' is not a valid ArkTS identifier".to_string()
        )))
    );
}

#[test]
fn unresolvable_positions_rename_to_null_like_the_other_features() {
    let snapshot = snapshot_for(project(), URI, SOURCES_BOUNDARY);
    // Whitespace between the `=` and `missing` on line 3.
    let between = lsp_types::Position {
        line: 3,
        character: 13,
    };
    // No identifier under the caret, and an identifier without a
    // declaration: null, never an error.
    assert_eq!(rename(&snapshot, URI, between, "value"), Ok(None));
    assert_eq!(
        rename(
            &snapshot,
            URI,
            position_of(SOURCES_BOUNDARY, "missing", 0),
            "value"
        ),
        Ok(None)
    );
    // prepareRename agrees, plus the keyword and string cases it must
    // decline.
    assert_eq!(prepare_rename(&snapshot, URI, between), None);
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(SOURCES_BOUNDARY, "missing", 0)),
        None
    );
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(SOURCES_BOUNDARY, "const", 2)),
        None
    );
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(SOURCES_BOUNDARY, "helper", 1)),
        None
    );
}

// ---------------------------------------------------------------------------
// Signature help
// ---------------------------------------------------------------------------

/// The expected single-signature [`lsp_types::SignatureHelp`].
fn signature(
    label: &str,
    parameters: &[&str],
    active_parameter: Option<u32>,
) -> lsp_types::SignatureHelp {
    lsp_types::SignatureHelp {
        signatures: vec![lsp_types::SignatureInformation {
            label: label.to_string(),
            documentation: None,
            parameters: Some(
                parameters
                    .iter()
                    .map(|text| lsp_types::ParameterInformation {
                        label: lsp_types::ParameterLabel::Simple((*text).to_string()),
                        documentation: None,
                    })
                    .collect(),
            ),
            active_parameter: None,
        }],
        active_signature: Some(0),
        active_parameter,
    }
}

#[test]
fn nested_calls_pick_the_innermost_call() {
    let snapshot = snapshot_for(project(), URI, SOURCES_CALLS);
    // Cursor inside `inner(1)` within `outer(inner(1), 'x')`.
    assert_eq!(
        signature_help(&snapshot, URI, position_after(SOURCES_CALLS, "inner(", 1)),
        Some(signature("inner(c: number)", &["c: number"], Some(0)))
    );
    // Cursor directly after the `outer(` call shows the outer signature.
    assert_eq!(
        signature_help(&snapshot, URI, position_after(SOURCES_CALLS, "outer(", 1)),
        Some(signature(
            "outer(a: number, b: string)",
            &["a: number", "b: string"],
            Some(0)
        ))
    );
    // The declared parameter list of `pick` shows its own signature.
    assert_eq!(
        signature_help(&snapshot, URI, position_after(SOURCES_CALLS, "pick(", 0)),
        Some(signature(
            "pick(first: number, second: number, third: number)",
            &["first: number", "second: number", "third: number"],
            Some(0)
        ))
    );
}

#[test]
fn active_parameter_follows_top_level_commas() {
    let snapshot = snapshot_for(project(), URI, SOURCES_CALLS);
    // Comma order: outer's and pick's declared parameter lists (-), the
    // `add` declaration, `this.add(1, 2)`, `outer(inner(1), 'x')`
    // `sum(1, 2, 3)` (, ), `pick(sum(1, 2), 3, 4)` (-).
    // On the call separator of `outer(inner(1), 'x')`: still the first
    // argument.
    let separator = offset_of(SOURCES_CALLS, ",", 5);
    assert_eq!(
        signature_help(&snapshot, URI, position_at(SOURCES_CALLS, separator)),
        Some(signature(
            "outer(a: number, b: string)",
            &["a: number", "b: string"],
            Some(0)
        ))
    );
    // Directly after it: the second parameter.
    assert_eq!(
        signature_help(&snapshot, URI, position_at(SOURCES_CALLS, separator + 1)),
        Some(signature(
            "outer(a: number, b: string)",
            &["a: number", "b: string"],
            Some(1)
        ))
    );
    // In `pick(sum(1, 2), 3, 4)` the comma inside `sum(...)` does not count:
    // after the first separator the active parameter is `second`, not
    // `third`.
    let after_nested = offset_of(SOURCES_CALLS, ",", 9) + 1;
    assert_eq!(
        signature_help(&snapshot, URI, position_at(SOURCES_CALLS, after_nested)),
        Some(signature(
            "pick(first: number, second: number, third: number)",
            &["first: number", "second: number", "third: number"],
            Some(1)
        ))
    );
    // After the second separator: `third`.
    let after_second = offset_of(SOURCES_CALLS, ",", 10) + 1;
    assert_eq!(
        signature_help(&snapshot, URI, position_at(SOURCES_CALLS, after_second)),
        Some(signature(
            "pick(first: number, second: number, third: number)",
            &["first: number", "second: number", "third: number"],
            Some(2)
        ))
    );
}

#[test]
fn method_and_constructor_calls_show_their_declared_signature() {
    let snapshot = snapshot_for(project(), URI, SOURCES_CALLS);
    // `this.add(1, 2)`: the method signature.
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(SOURCES_CALLS, "this.add(", 0)
        ),
        Some(signature(
            "add(a: number, b: number)",
            &["a: number", "b: number"],
            Some(0)
        ))
    );
    let separator = offset_of(SOURCES_CALLS, ",", 4);
    assert_eq!(
        signature_help(&snapshot, URI, position_at(SOURCES_CALLS, separator + 1)),
        Some(signature(
            "add(a: number, b: number)",
            &["a: number", "b: number"],
            Some(1)
        ))
    );
    // `new Calc('calc')`: the constructor member's signature.
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(SOURCES_CALLS, "new Calc(", 0)
        ),
        Some(signature(
            "constructor(label: string)",
            &["label: string"],
            Some(0)
        ))
    );
}

#[test]
fn rest_parameters_clamp_the_active_parameter_to_the_last_one() {
    let snapshot = snapshot_for(project(), URI, SOURCES_CALLS);
    // `sum(1, 2, 3)`: every argument belongs to the single rest parameter.
    for after_comma in [
        offset_of(SOURCES_CALLS, ",", 6) + 1,
        offset_of(SOURCES_CALLS, ",", 7) + 1,
    ] {
        assert_eq!(
            signature_help(&snapshot, URI, position_at(SOURCES_CALLS, after_comma)),
            Some(signature(
                "sum(...values: number[])",
                &["...values: number[]"],
                Some(0)
            ))
        );
    }
}

#[test]
fn signature_help_is_null_in_comments_strings_templates_and_on_keywords() {
    let snapshot = snapshot_for(project(), URI, SOURCES_TRIVIA);
    // Inside the line comment on line 3 (`// greet(`).
    assert_eq!(
        signature_help(&snapshot, URI, position_of(SOURCES_TRIVIA, "greet", 1)),
        None
    );
    // Inside the string argument `'hi'`.
    assert_eq!(
        signature_help(&snapshot, URI, position_of(SOURCES_TRIVIA, "hi", 0)),
        None
    );
    // Inside the template text on line 5.
    assert_eq!(
        signature_help(&snapshot, URI, position_of(SOURCES_TRIVIA, "greet", 3)),
        None
    );
    // A reserved word "callee": the `if (` condition.
    assert_eq!(
        signature_help(&snapshot, URI, position_after(SOURCES_TRIVIA, "if (", 0)),
        None
    );
    // A callee without a declaration in the file.
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(SOURCES_TRIVIA, "mystery(", 0)
        ),
        None
    );
    // The real call on line 4 still resolves in the same file.
    assert_eq!(
        signature_help(&snapshot, URI, position_after(SOURCES_TRIVIA, "greet(", 2)),
        Some(signature("greet(name: string)", &["name: string"], Some(0)))
    );
}

// ---------------------------------------------------------------------------
// Signature help over body inference
// ---------------------------------------------------------------------------

#[test]
fn inferred_signatures_render_parameter_types_from_body_inference() {
    let snapshot = snapshot_for(project(), URI, SOURCES_TYPED);
    // The annotated top-level function: parameter names and types both come
    // from the inference façade.
    assert_eq!(
        signature_help(&snapshot, URI, position_after(SOURCES_TYPED, "typed(", 1)),
        Some(signature(
            "typed(a: number, b: string)",
            &["a: number", "b: string"],
            Some(0)
        ))
    );
    // A function held in a const declarator has no outline declaration, so
    // only body inference can answer the call at all.
    assert_eq!(
        signature_help(&snapshot, URI, position_after(SOURCES_TYPED, "held(", 0)),
        Some(signature(
            "held(left: number, right: string)",
            &["left: number", "right: string"],
            Some(0)
        ))
    );
    // An object-literal receiver method: the member's inferred function type
    // is the declaration, and no outline item spells `f`.
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(SOURCES_TYPED, "literal.f(", 0)
        ),
        Some(signature(
            "f(a: number, b: string)",
            &["a: number", "b: string"],
            Some(0)
        ))
    );
    // A declarator local to the calling body resolves through the binding
    // inference actually used, not the module space: the nested call sees
    // the nested declarator, the outer call the outer one.
    assert_eq!(
        signature_help(&snapshot, URI, position_after(SOURCES_TYPED, "inner(", 0)),
        Some(signature(
            "inner(other: string)",
            &["other: string"],
            Some(0)
        ))
    );
    assert_eq!(
        signature_help(&snapshot, URI, position_after(SOURCES_TYPED, "inner(", 1)),
        Some(signature(
            "inner(step: number, label: string)",
            &["step: number", "label: string"],
            Some(0)
        ))
    );
    // A local object-literal receiver resolves like a module-level one.
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(SOURCES_TYPED, "localLiteral.m(", 0)
        ),
        Some(signature("m(alpha: number)", &["alpha: number"], Some(0)))
    );
    // A body-local declarator that shadows a module-level one wins.
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(SOURCES_TYPED, "shadowed(", 0)
        ),
        Some(signature(
            "shadowed(shadow: string)",
            &["shadow: string"],
            Some(0)
        ))
    );
}

#[test]
fn inferred_signatures_cover_arity_and_utf16_boundaries() {
    let snapshot = snapshot_for(project(), URI, SOURCES_TYPED);
    // A parameterless function reports no active parameter.
    assert_eq!(
        signature_help(&snapshot, URI, position_after(SOURCES_TYPED, "bare(", 1)),
        Some(signature("bare()", &[], None))
    );
    // A generic parameter keeps its inferred type parameter display; the
    // signature label keeps the declared type-parameter list.
    assert_eq!(
        signature_help(&snapshot, URI, position_after(SOURCES_TYPED, "generic(", 0)),
        Some(signature("generic<T>(value: T)", &["value: T"], Some(0)))
    );
    // Before the first argument, directly after the separator, and after the
    // last argument.
    let held_call = offset_of(SOURCES_TYPED, "held(1, 'x')", 0);
    for (offset, active) in [
        (held_call + "held(".len(), 0),
        (held_call + "held(1,".len(), 1),
        (held_call + "held(1, 'x'".len(), 1),
    ] {
        assert_eq!(
            signature_help(&snapshot, URI, position_at(SOURCES_TYPED, offset)),
            Some(signature(
                "held(left: number, right: string)",
                &["left: number", "right: string"],
                Some(active)
            ))
        );
    }
    // A rest parameter keeps its marker and clamps every extra argument to
    // the last declared parameter.
    let spread_call = offset_of(SOURCES_TYPED, "spread(1, 2, 3)", 0);
    for offset in [
        spread_call + "spread(1,".len(),
        spread_call + "spread(1, 2,".len(),
        spread_call + "spread(1, 2, 3".len(),
    ] {
        assert_eq!(
            signature_help(&snapshot, URI, position_at(SOURCES_TYPED, offset)),
            Some(signature(
                "spread(...items: number[])",
                &["...items: number[]"],
                Some(0)
            ))
        );
    }
    // The comma count is a byte scan behind a UTF-16 position: the non-BMP
    // character before the call must not shift the answer.
    let smiley_call = offset_of(SOURCES_TYPED, "'\u{1F600}' + typed(1, 'x')", 0);
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_at(SOURCES_TYPED, smiley_call + "'\u{1F600}' + typed(1,".len())
        ),
        Some(signature(
            "typed(a: number, b: string)",
            &["a: number", "b: string"],
            Some(1)
        ))
    );
    // A non-ASCII callee: the query offset stays byte-based behind the
    // UTF-16 LSP position and the rendered label keeps the declared text.
    assert_eq!(
        signature_help(&snapshot, URI, position_after(SOURCES_TYPED, "名前(", 0)),
        Some(signature("名前(幅: number)", &["幅: number"], Some(0)))
    );
    // An optional call (`?.(`) resolves its callee like a plain call.
    assert_eq!(
        signature_help(&snapshot, URI, position_after(SOURCES_TYPED, "held?.(", 0)),
        Some(signature(
            "held(left: number, right: string)",
            &["left: number", "right: string"],
            Some(0)
        ))
    );
    // A position that is not inside any argument list answers null.
    assert_eq!(
        signature_help(&snapshot, URI, position_of(SOURCES_TYPED, "typedCall", 0)),
        None
    );
}

#[test]
fn signature_help_falls_back_when_inference_has_no_signature() {
    let snapshot = snapshot_for(project(), URI, SOURCES_SIG_RECOVERY);
    // An unknown callee: inference answers `error` and no declaration spells
    // `mystery`.
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(SOURCES_SIG_RECOVERY, "mystery(", 0)
        ),
        None
    );
    // An import binding stays `unknown` in v1 inference and has no in-file
    // declaration either.
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(SOURCES_SIG_RECOVERY, "helper(", 0)
        ),
        None
    );
    // An unterminated argument list never panics and keeps the declaration
    // path's clamped answer.
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(SOURCES_SIG_RECOVERY, "unterminated = intact(1,", 0)
        ),
        Some(signature("intact(a: number)", &["a: number"], Some(0)))
    );
    // A `<Type>.` receiver has no inferred member table: inference answers
    // `unknown` and the declaration match takes over.
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(SOURCES_SIG_RECOVERY, "classCall = Holder.keep(", 0)
        ),
        Some(signature("keep(a: number)", &["a: number"], Some(0)))
    );
    // The healthy call swallowed by a damaged arrow body still resolves.
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(SOURCES_SIG_RECOVERY, "afterArrow = intact(", 0)
        ),
        Some(signature("intact(a: number)", &["a: number"], Some(0)))
    );
}

#[test]
fn repeated_inferred_signature_queries_are_identical() {
    let snapshot = snapshot_for(project(), URI, SOURCES_TYPED);
    let position = position_after(SOURCES_TYPED, "literal.f(", 0);
    let expected = Some(signature(
        "f(a: number, b: string)",
        &["a: number", "b: string"],
        Some(0),
    ));
    assert_eq!(signature_help(&snapshot, URI, position), expected);
    for _ in 0..2 {
        assert_eq!(signature_help(&snapshot, URI, position), expected);
    }
}

#[test]
fn inferred_signatures_keep_optional_destructured_and_default_surface_syntax() {
    // The inferred path renders `name: type` for a single bound name and
    // falls back to the declared text for the surface syntax the type core
    // erases *inside the binding span* (`?`, `...`, destructuring patterns);
    // a declared initializer sits past that span, so it survives only in the
    // lossless header label (see
    // `inferred_parameter_labels_hide_initializers_while_the_header_keeps_them`).
    let source = concat!(
        "function optional(a: number, b?: string) {}\n",
        "function destructured({ left, right }: { left: number, right: number }) {}\n",
        "function defaulted(a: number = 1, ...rest: string[]) {}\n",
        "const optionalCall = optional(1);\n",
        "const destructuredCall = destructured({ left: 1, right: 2 });\n",
        "const defaultedCall = defaulted();\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(source, "optionalCall = optional(", 0)
        ),
        Some(signature(
            "optional(a: number, b?: string)",
            &["a: number", "b?: string"],
            Some(0)
        ))
    );
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(source, "destructuredCall = destructured(", 0)
        ),
        Some(signature(
            "destructured({ left, right }: { left: number, right: number })",
            &["{ left, right }"],
            Some(0)
        ))
    );
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(source, "defaultedCall = defaulted(", 0)
        ),
        Some(signature(
            "defaulted(a: number = 1, ...rest: string[])",
            // The binding span ends at its annotation, so the inferred
            // per-parameter label drops the default; the declaration label
            // above still shows it.
            &["a: number", "...rest: string[]"],
            Some(0)
        ))
    );
}

/// A member callee takes the inferred path when inference has a frame for its
/// receiver, and the declaration fallback when it does not.
///
/// `<Type>.f(` at module scope has a frame: the receiver types as the class
/// reference and the nominal environment answers the receiver's own member
/// table, so the answer is `Holder.f` — the receiver's own `only: string`
/// signature, with the declaration's parameter name, and never the decoy.
///
/// `this.f(` used to be the one member callee with **no** frame at all (a class
/// member body was not a lowered body). lowered it, so `this.` has a
/// frame too and the answer is `Holder.f` — the same one the class-name
/// receiver already gave, which is exactly what one receiver rule means.
///
/// A `struct` method body is still not a lowered body (the ArkUI shape of issue
/// so `this.f(` there reaches the declaration fallback instead of the
/// inferred path. That fallback reads the member's identity from the navigation
/// core, so it answers the enclosing struct's own `f` and never the decoy
/// either — see [`member_callee_declarations_follow_the_receiver_identity`].
#[test]
fn member_callees_resolve_the_receiver_only_when_inference_has_a_frame() {
    let source = concat!(
        "class Decoy {\n",
        "  f(a: number, b: number, c: number) {\n",
        "    return a;\n",
        "  }\n",
        "}\n",
        "class Holder {\n",
        "  f(only: string) {\n",
        "    return only;\n",
        "  }\n",
        "  m() {\n",
        "    return this.f(1);\n",
        "  }\n",
        "}\n",
        "const classCall = Holder.f(1);\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    let decoy = Some(signature(
        "f(a: number, b: number, c: number)",
        &["a: number", "b: number", "c: number"],
        Some(0),
    ));
    assert_eq!(
        signature_help(&snapshot, URI, position_after(source, "this.f(", 0)),
        Some(signature("f(only: string)", &["only: string"], Some(0))),
        "a `this.` call has a lowered body now, and answers like the \
         class-name receiver"
    );
    assert_eq!(
        signature_help(&snapshot, URI, position_after(source, "Holder.f(", 0)),
        Some(signature("f(only: string)", &["only: string"], Some(0))),
        "a class-name receiver resolves to its own member, not the decoy"
    );
    // Both receiver spellings name `Holder.f`, so neither may fall back to the
    // same-named `Decoy.f` the name-only lookup would have found.
    for needle in ["this.f(", "Holder.f("] {
        assert_ne!(
            signature_help(&snapshot, URI, position_after(source, needle, 0)),
            decoy,
            "{needle}: the receiver's own member, never the decoy"
        );
    }
}

/// A member callee's declaration follows the **receiver's identity**, not the
/// first same-named declaration of the file: the navigation core proves which
/// body the receiver names ([`RequestContext::declaration_at`], the declaration
/// set `definition` projects), so the item rendered is that body's own member.
///
/// An optional-chain receiver (`literal?.f(`) is the boundary this rule had to
/// grow through: the chain types as a union with `undefined`, so inference has
/// no callable signature and the feature used to fall back to the first
/// same-named declaration — `Decoy.f` here, a member the receiver never had.
/// The receiver's declaration still proves the member, so the identity answer
/// stands with or without a callable inferred type.
///
/// The name-keyed fallback survives exactly where the core proves nothing: a
/// receiver whose declared type the model cannot read names no type body, so
/// the first declaration of the name is the only answer left.
#[test]
fn member_callee_declarations_follow_the_receiver_identity() {
    let source = concat!(
        "class Decoy {\n",
        "  f(a: number, b: number, c: number) {\n",
        "    return a;\n",
        "  }\n",
        "}\n",
        "const literal = {\n",
        "  f(only: string) {\n",
        "    return only;\n",
        "  }\n",
        "};\n",
        "declare const loose: any;\n",
        "const plainCall = literal.f(1);\n",
        "const chainCall = literal?.f(1);\n",
        "const looseCall = loose.f(1);\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        signature_help(&snapshot, URI, position_after(source, "literal.f(", 0)),
        Some(signature("f(only: string)", &["only: string"], Some(0))),
        "the plain member call infers the object literal's method"
    );
    assert_eq!(
        signature_help(&snapshot, URI, position_after(source, "literal?.f(", 0)),
        Some(signature("f(only: string)", &["only: string"], Some(0))),
        "the optional-chain member call answers the receiver's own method, not \
         the same-named decoy"
    );
    assert_eq!(
        signature_help(&snapshot, URI, position_after(source, "loose.f(", 0)),
        Some(signature(
            "f(a: number, b: number, c: number)",
            &["a: number", "b: number", "c: number"],
            Some(0)
        )),
        "a receiver the model cannot place keeps the name-keyed declaration match"
    );
}

/// Per-parameter labels never print an initializer. The reference signature
/// help hides defaults the same way (it renders a defaulted parameter as
/// `x?: T` instead), so the *content* is aligned; the reference's `?` marker
/// is the recorded divergence, and the lossless header deliberately keeps the
/// declaration text verbatim (`a: number = 1`). Both halves are locked here:
/// see the module doc's "Parameter labels vs the reference" note for why the
/// marker is not synthesized.
#[test]
fn inferred_parameter_labels_hide_initializers_while_the_header_keeps_them() {
    let source = concat!(
        "function defaulted(a: number = 1, b?: string, ...rest: number[]) {}\n",
        "const call = defaulted();\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        signature_help(
            &snapshot,
            URI,
            position_after(source, "call = defaulted(", 0)
        ),
        Some(signature(
            "defaulted(a: number = 1, b?: string, ...rest: number[])",
            // `b?` keeps the declaration's own marker; `a`'s default is only
            // in the header, never in the parameter label.
            &["a: number", "b?: string", "...rest: number[]"],
            Some(0)
        ))
    );
}

// ---------------------------------------------------------------------------
// Completion
// ---------------------------------------------------------------------------

fn completion_item(
    label: &str,
    kind: lsp_types::CompletionItemKind,
    detail: &str,
) -> lsp_types::CompletionItem {
    lsp_types::CompletionItem {
        label: label.to_string(),
        kind: Some(kind),
        detail: Some(detail.to_string()),
        ..lsp_types::CompletionItem::default()
    }
}

fn completion_item_with_replacement(
    label: &str,
    kind: lsp_types::CompletionItemKind,
    detail: &str,
    range: lsp_types::Range,
) -> lsp_types::CompletionItem {
    lsp_types::CompletionItem {
        text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
            range,
            new_text: label.to_string(),
        })),
        ..completion_item(label, kind, detail)
    }
}

fn member_completion_item(
    label: &str,
    member_name: &str,
    kind: lsp_types::CompletionItemKind,
    detail: &str,
) -> lsp_types::CompletionItem {
    let insert_text = if kind == lsp_types::CompletionItemKind::METHOD {
        format!("{member_name}()")
    } else {
        member_name.to_string()
    };
    lsp_types::CompletionItem {
        label: label.to_string(),
        kind: Some(kind),
        detail: Some(detail.to_string()),
        filter_text: Some(member_name.to_string()),
        insert_text: Some(insert_text),
        ..lsp_types::CompletionItem::default()
    }
}

/// The kind of the item spelling `label`, if any.
fn kind_of(
    items: &[lsp_types::CompletionItem],
    label: &str,
) -> Option<lsp_types::CompletionItemKind> {
    items
        .iter()
        .find(|item| label_head(&item.label) == label)
        .and_then(|item| item.kind)
}

/// The declaration name an item's label starts with: a scope item's rendered
/// label keeps the plain name first (`alpha: number`, `demo(): void`).
fn label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}

#[test]
fn completion_offers_scope_symbols_keywords_and_imports() {
    let snapshot = snapshot_for(project(), URI, SOURCES_COMPLETION);
    // Plain completion position (before the `1` initializer): the whole
    // scope plus the keyword list, no prefix filter.
    let items = completion(
        &snapshot,
        URI,
        position_after(SOURCES_COMPLETION, "const limit = ", 0),
    );
    assert_eq!(
        kind_of(&items, "limit"),
        Some(lsp_types::CompletionItemKind::CONSTANT)
    );
    assert_eq!(
        kind_of(&items, "Keeper"),
        Some(lsp_types::CompletionItemKind::CLASS)
    );
    assert_eq!(
        kind_of(&items, "Color"),
        Some(lsp_types::CompletionItemKind::ENUM)
    );
    assert_eq!(
        kind_of(&items, "tinted"),
        Some(lsp_types::CompletionItemKind::CONSTANT)
    );
    assert_eq!(
        kind_of(&items, "const"),
        Some(lsp_types::CompletionItemKind::KEYWORD)
    );
    assert_eq!(
        kind_of(&items, "while"),
        Some(lsp_types::CompletionItemKind::KEYWORD)
    );
    // Scope symbols come before the keywords; each label is a real word.
    assert!(items.iter().all(|item| !item.label.is_empty()));
    let keyword_position = items
        .iter()
        .position(|item| item.kind == Some(lsp_types::CompletionItemKind::KEYWORD))
        .expect("keywords present");
    assert!(
        items[..keyword_position]
            .iter()
            .all(|item| item.kind != Some(lsp_types::CompletionItemKind::KEYWORD))
    );

    // Import bindings complete as modules.
    let imported = snapshot_for(project(), URI, SOURCES_BOUNDARY);
    let items = completion(
        &imported,
        URI,
        position_after(SOURCES_BOUNDARY, "const label ", 0),
    );
    assert_eq!(
        kind_of(&items, "helper"),
        Some(lsp_types::CompletionItemKind::MODULE)
    );
}

#[test]
fn completion_filters_by_the_word_under_the_caret() {
    let snapshot = snapshot_for(project(), URI, SOURCES_COMPLETION);
    // The partial keyword at end of file: exactly the matching keyword (no
    // other keyword scatters to the subsequence of `whi`).
    assert_eq!(
        completion(&snapshot, URI, position_after(SOURCES_COMPLETION, "whi", 0)),
        vec![completion_item_with_replacement(
            "while",
            lsp_types::CompletionItemKind::KEYWORD,
            "keyword",
            range_of(SOURCES_COMPLETION, "whi", 0),
        )]
    );
    // The partial member name in `this.ke`: the class members spelling it.
    assert_eq!(
        completion(&snapshot, URI, position_of(SOURCES_COMPLETION, "ke", 2)),
        vec![
            member_completion_item(
                "kept: number",
                "kept",
                lsp_types::CompletionItemKind::FIELD,
                "kept: number",
            ),
            member_completion_item(
                "keep(a: number): number",
                "keep",
                lsp_types::CompletionItemKind::METHOD,
                "keep(a: number): number",
            ),
        ]
    );
    // At the enum member use's trailing edge the receiver-owned member is the
    // only match. The declaration occurrence itself is silent, and the token's
    // leading edge has no typed prefix and is covered below.
    let red_end = offset_of(SOURCES_COMPLETION, "Red", 1) + "Red".len();
    assert_eq!(
        completion(&snapshot, URI, position_at(SOURCES_COMPLETION, red_end)),
        vec![member_completion_item(
            "Red",
            "Red",
            lsp_types::CompletionItemKind::ENUM_MEMBER,
            "Red",
        )]
    );
}

#[test]
fn completion_at_an_identifier_right_boundary_replaces_the_whole_token() {
    let source = "const ready = 1;\nconst result = ready;";
    let snapshot = snapshot_for(project(), URI, source);
    let ready_end = offset_of(source, "ready", 1) + "ready".len();
    let items = completion(&snapshot, URI, position_at(source, ready_end));
    let item = items
        .iter()
        .find(|item| label_head(&item.label) == "ready")
        .expect("the scope candidate at the right boundary");
    let Some(lsp_types::CompletionTextEdit::Edit(edit)) = &item.text_edit else {
        panic!("the right-boundary candidate has a text edit: {item:#?}");
    };
    assert_eq!(edit.range, range_of(source, "ready", 1));
    assert_eq!(edit.new_text, "ready");

    let start = offset_of(source, "ready", 1);
    let mut applied = source.to_string();
    applied.replace_range(start..ready_end, &edit.new_text);
    assert_eq!(applied, "const ready = 1;\nconst result = ready;");
}

#[test]
fn completion_uses_the_text_before_the_caret_at_a_scope_tokens_leading_edge() {
    let snapshot = snapshot_for(project(), URI, SOURCES_COMPLETION);
    let word_start = offset_of(SOURCES_COMPLETION, "whi", 0);
    let catalog_builds_before = snapshot.import_catalog_builds();
    let path_builds_before = snapshot.import_path_index_builds();
    let parse_before = snapshot.parse_cache().stats();
    let member_stats_before = snapshot.member_candidate_stats();

    // Success: no character has been typed at the identifier's leading edge.
    // Semantic scope candidates remain, while keywords stay fallback-only and
    // the empty prefix does not build the cross-file import catalog.
    let at_start = completion(&snapshot, URI, position_at(SOURCES_COMPLETION, word_start));
    assert!(
        kind_of(&at_start, "Keeper").is_some(),
        "leading edge offers semantic scope symbols: {at_start:#?}"
    );
    assert!(
        kind_of(&at_start, "while").is_none(),
        "leading edge keeps keywords out of a non-empty first screen: {at_start:#?}"
    );
    assert!(
        kind_of(&at_start, "const").is_none(),
        "leading edge does not use all keywords as filler: {at_start:#?}"
    );
    let catalog_builds_first = snapshot.import_catalog_builds();
    let path_builds_first = snapshot.import_path_index_builds();
    let parse_first = snapshot.parse_cache().stats();
    let member_stats_first = snapshot.member_candidate_stats();
    assert_eq!(
        catalog_builds_first, catalog_builds_before,
        "an empty prefix does not build the import catalog"
    );
    let repeated = completion(&snapshot, URI, position_at(SOURCES_COMPLETION, word_start));
    assert_eq!(at_start, repeated, "one revision answers one byte string");
    assert_eq!(
        snapshot.import_catalog_builds(),
        catalog_builds_first,
        "a repeated leading-edge query still does not build the import catalog"
    );
    assert_eq!(
        snapshot.import_path_index_builds(),
        path_builds_first,
        "a repeated leading-edge query reuses the path index"
    );
    let parse_repeated = snapshot.parse_cache().stats();
    assert_eq!(
        parse_repeated.entries, parse_first.entries,
        "a repeated leading-edge query admits no new parse"
    );
    assert_eq!(
        parse_repeated.accounted_bytes, parse_first.accounted_bytes,
        "a repeated leading-edge query retains the same parsed bytes"
    );
    assert_eq!(
        parse_repeated.hits,
        parse_first.hits + 2,
        "the repeated query reads the scope and contextual-empty parse cache entries"
    );
    assert_eq!(
        member_stats_first, member_stats_before,
        "non-member completion runs no member-candidate scan"
    );
    assert_eq!(
        snapshot.member_candidate_stats(),
        member_stats_first,
        "the repeated non-member query runs no member-candidate scan"
    );
    eprintln!(
        "leading-edge deterministic counters: items={} catalog_builds={}->{}->{} \
         path_builds={}->{}->{} parse_entries={}->{}->{} parse_hits={}->{}->{} \
         parse_bytes={}->{}->{}",
        at_start.len(),
        catalog_builds_before,
        catalog_builds_first,
        snapshot.import_catalog_builds(),
        path_builds_before,
        path_builds_first,
        snapshot.import_path_index_builds(),
        parse_before.entries,
        parse_first.entries,
        parse_repeated.entries,
        parse_before.hits,
        parse_first.hits,
        parse_repeated.hits,
        parse_before.accounted_bytes,
        parse_first.accounted_bytes,
        parse_repeated.accounted_bytes
    );

    // Boundary: once the caret is inside the word, its leading `w` filters the
    // answer while the bare `whi` at its trailing edge still resolves by the
    // complete spelling in the sibling filtering test above.
    let inside = completion(
        &snapshot,
        URI,
        position_at(SOURCES_COMPLETION, word_start + 1),
    );
    assert!(kind_of(&inside, "while").is_some());
    assert!(
        kind_of(&inside, "const").is_none(),
        "typed text still filters scope symbols: {inside:#?}"
    );

    // Failure/quiet path: an identifier-shaped word in a comment is not a
    // completion position at all.
    assert!(
        completion(
            &snapshot,
            URI,
            position_of(SOURCES_COMPLETION, "nothing", 0)
        )
        .is_empty()
    );
}

#[test]
fn member_completion_follows_the_receiver_before_the_dot() {
    let snapshot = snapshot_for(project(), URI, SOURCES_COMPLETION);
    // Directly after `Color.`: every enum member.
    let after_dot = offset_of(SOURCES_COMPLETION, "Color. ", 0) + "Color.".len();
    assert_eq!(
        completion(&snapshot, URI, position_at(SOURCES_COMPLETION, after_dot)),
        vec![
            member_completion_item(
                "Red",
                "Red",
                lsp_types::CompletionItemKind::ENUM_MEMBER,
                "Red",
            ),
            member_completion_item(
                "Green",
                "Green",
                lsp_types::CompletionItemKind::ENUM_MEMBER,
                "Green",
            ),
        ]
    );
    // An object with no same-file type declaration has no structural
    // members to offer.
    assert!(
        completion(
            &snapshot,
            URI,
            position_after(SOURCES_COMPLETION, "mystery.", 0)
        )
        .is_empty()
    );
}

#[test]
fn member_completion_uses_reference_signature_and_insertion_contract() {
    let source = concat!(
        "namespace common {\n",
        "  export interface UIAbilityContext {}\n",
        "}\n",
        "class DemoItem {}\n",
        "interface Holder {\n",
        "  items: DemoItem[];\n",
        "  abilityContext?: common.UIAbilityContext;\n",
        "  build();\n",
        "  keep(value: Array<number>): Array<string>;\n",
        "}\n",
        "const values = Holder.\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    let after_dot = offset_of(source, "Holder.", 0) + "Holder.".len();
    let items = completion(&snapshot, URI, position_at(source, after_dot));

    let field = items
        .iter()
        .find(|item| item.filter_text.as_deref() == Some("items"))
        .expect("array field");
    assert_eq!(field.label, "items: DemoItem[]");
    assert_eq!(field.insert_text.as_deref(), Some("items"));
    assert_eq!(field.text_edit, None);

    let optional = items
        .iter()
        .find(|item| item.filter_text.as_deref() == Some("abilityContext"))
        .expect("optional field");
    assert_eq!(
        optional.label,
        "abilityContext?: UIAbilityContext | undefined"
    );
    assert_eq!(optional.insert_text.as_deref(), Some("abilityContext"));
    assert_eq!(optional.text_edit, None);

    let build = items
        .iter()
        .find(|item| item.filter_text.as_deref() == Some("build"))
        .expect("implicitly void method");
    assert_eq!(build.label, "build(): void");
    assert_eq!(build.insert_text.as_deref(), Some("build()"));
    assert_eq!(build.text_edit, None);

    let keep = items
        .iter()
        .find(|item| item.filter_text.as_deref() == Some("keep"))
        .expect("typed method");
    assert_eq!(keep.label, "keep(value: number[]): string[]");
    assert_eq!(keep.insert_text.as_deref(), Some("keep()"));
    assert_eq!(keep.text_edit, None);
}

#[test]
fn accessor_members_and_real_overloads_use_distinct_completion_contracts() {
    let source = concat!(
        "class Accessors {\n",
        "  get getterValue(): string { return ''; }\n",
        "  set setterValue(value: string) {}\n",
        "  get pairValue(): string { return ''; }\n",
        "  set pairValue(value: string) {}\n",
        "  overloadValue(): string;\n",
        "  overloadValue(value: number): string;\n",
        "  overloadValue(value?: number): string { return ''; }\n",
        "  probe(): void { this. }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    let after_dot = offset_of(source, "this.", 0) + "this.".len();
    let items = completion(&snapshot, URI, position_at(source, after_dot));

    for (name, label) in [
        ("getterValue", "getterValue: string"),
        ("setterValue", "setterValue: string"),
        ("pairValue", "pairValue: string"),
    ] {
        let item = items
            .iter()
            .find(|item| item.filter_text.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("missing {name} accessor"));
        assert_eq!(item.label, label);
        assert_eq!(item.kind, Some(lsp_types::CompletionItemKind::PROPERTY));
        assert_eq!(item.insert_text.as_deref(), Some(name));
        assert_eq!(item.text_edit, None);
    }

    let overload = items
        .iter()
        .find(|item| item.filter_text.as_deref() == Some("overloadValue"))
        .expect("real method overload");
    assert_eq!(overload.label, "overloadValue(): string (+1 overload)");
    assert_eq!(overload.kind, Some(lsp_types::CompletionItemKind::METHOD));
    assert_eq!(overload.insert_text.as_deref(), Some("overloadValue()"));
    assert_eq!(overload.text_edit, None);
}

#[test]
fn completion_is_empty_in_comments_strings_and_off_document() {
    let snapshot = snapshot_for(project(), URI, SOURCES_COMPLETION);
    // Inside the line comment on the second-to-last line.
    assert!(
        completion(
            &snapshot,
            URI,
            position_of(SOURCES_COMPLETION, "nothing", 0)
        )
        .is_empty()
    );
    // Inside the string literal of the boundary fixture.
    let strings = snapshot_for(project(), URI, SOURCES_BOUNDARY);
    assert!(completion(&strings, URI, position_of(SOURCES_BOUNDARY, "helper", 1)).is_empty());
    // A URI that was never opened.
    assert!(
        completion(
            &snapshot,
            "file:///workspace/project/other.ets",
            lsp_types::Position {
                line: 0,
                character: 0
            }
        )
        .is_empty()
    );
}

#[test]
fn completion_is_empty_in_template_text() {
    // The template literal's TEXT region (`greet(` between the backticks
    // on the `templated` line): like comments and string literals, no
    // token is offered inside it.
    let snapshot = snapshot_for(project(), URI, SOURCES_TRIVIA);
    assert!(completion(&snapshot, URI, position_of(SOURCES_TRIVIA, "greet", 3)).is_empty());
}

/// The labels of the scope (non-keyword) completion items, in item order.
fn scope_labels(items: &[lsp_types::CompletionItem]) -> Vec<&str> {
    items
        .iter()
        .take_while(|item| item.kind != Some(lsp_types::CompletionItemKind::KEYWORD))
        .map(|item| item.label.as_str())
        .collect()
}

/// Module declarations whose members must not leak into plain scope
/// completion: a class (fields/methods), an enum (members), and a namespace
/// (functions). The caret sits at the end of the file.
const SOURCES_SCOPE_LEAK: &str = "class Box {\n  sealed: number = 0\n\n  seal(): void {}\n}\nenum Mood {\n  Glad,\n}\nnamespace Shell {\n  function inner(): void {}\n}\nconst used = Mood.Glad;\n";

#[test]
fn scope_completion_offers_only_the_lexical_scope_not_type_children() {
    let snapshot = snapshot_for(project(), URI, SOURCES_SCOPE_LEAK);
    let items = completion(
        &snapshot,
        URI,
        position_at(SOURCES_SCOPE_LEAK, SOURCES_SCOPE_LEAK.len()),
    );
    // Module-level bindings in source order: the class/namespace NAMES are
    // module symbols and the enum's members complete unqualified (TypeScript
    // baseline), but the type-body members themselves — the class's fields
    // and methods, and the namespace's functions — are not lexical bindings
    // and are never offered in plain scope completion.
    assert_eq!(
        scope_labels(&items),
        ["Box", "Mood", "Glad", "Shell", "used"],
        "class/namespace children leaked into scope completion"
    );
    assert_eq!(
        kind_of(&items, "Shell"),
        Some(lsp_types::CompletionItemKind::MODULE)
    );
}

/// A function parameter and locals, a nested block shadowing the local, and
/// later module declarations — with the caret inside the nested block.
const SOURCES_FUNCTION_SCOPE: &str = "const alpha = 1;\nfunction demo(alpha: number) {\n  var beta = 2;\n  {\n    let beta = 3;\n    \n  }\n}\nconst gamma = 0;\n";

#[test]
fn scope_completion_tracks_parameters_locals_and_shadowing() {
    let snapshot = snapshot_for(project(), URI, SOURCES_FUNCTION_SCOPE);
    // Caret on the blank line inside the nested block: the nested block's
    // `let beta` shadows the function body's `var beta`, the parameter
    // `alpha` shadows the module `const alpha`, and the later module
    // `const gamma` is module-level and therefore visible.
    let items = completion(
        &snapshot,
        URI,
        position_after(SOURCES_FUNCTION_SCOPE, "let beta = 3;\n    ", 0),
    );
    let keyword_position = items
        .iter()
        .position(|item| item.kind == Some(lsp_types::CompletionItemKind::KEYWORD))
        .expect("keywords present");
    assert_eq!(
        items[..keyword_position]
            .iter()
            .map(|item| (
                item.label.as_str(),
                item.detail.as_deref().expect("scope item detail"),
            ))
            .collect::<Vec<_>>(),
        [
            ("demo(alpha: number): void", "function"),
            ("alpha: number", "parameter"),
            ("beta: number", "let"),
            ("gamma: 0", "const"),
        ],
        "inner bindings must shadow outer ones and params/locals must be offered"
    );
}

/// Two sibling function bodies and a closed sibling block: their locals are
/// out of scope for a caret in `second`'s body after the block ends.
const SOURCES_SIBLINGS: &str = "function first() {\n  let lone = 1;\n}\nfunction second() {\n  {\n    let nested = 2;\n  }\n  const tail = 3;\n  \n}\n";

#[test]
fn scope_completion_excludes_sibling_scopes() {
    let snapshot = snapshot_for(project(), URI, SOURCES_SIBLINGS);
    // Caret at the end of `second`'s body, after the nested block closed:
    // the block's `nested` and the sibling function's `lone` are out of
    // scope; the enclosing body's `tail` and the outer declarations are not.
    let items = completion(
        &snapshot,
        URI,
        position_after(SOURCES_SIBLINGS, "const tail = 3;\n  ", 0),
    );
    assert_eq!(
        scope_labels(&items),
        ["first(): void", "second(): void", "tail: 3"],
        "sibling scope declarations leaked into scope completion"
    );
}

// ---------------------------------------------------------------------------
// Cleanup
// ---------------------------------------------------------------------------

#[test]
fn repeated_navigation_calls_return_identical_results() {
    let snapshot = snapshot_for(project(), URI, SOURCES_DECORATED);
    let at_field = position_of(SOURCES_DECORATED, "count", 1);
    let expected_definition = Some(location(range_of(SOURCES_DECORATED, "count", 0)));
    for _ in 0..2 {
        assert_eq!(
            definition(&snapshot, URI, at_field),
            expected_definition.clone()
        );
        assert_eq!(
            hover(&snapshot, URI, at_field),
            hover(&snapshot, URI, at_field)
        );
        assert_eq!(
            references(&snapshot, URI, at_field, true),
            references(&snapshot, URI, at_field, true)
        );
        assert_eq!(
            prepare_rename(&snapshot, URI, at_field),
            prepare_rename(&snapshot, URI, at_field)
        );
        assert_eq!(
            rename(&snapshot, URI, at_field, "hits"),
            rename(&snapshot, URI, at_field, "hits")
        );
        assert_eq!(
            signature_help(
                &snapshot,
                URI,
                position_after(SOURCES_DECORATED, "count + ", 0)
            ),
            signature_help(
                &snapshot,
                URI,
                position_after(SOURCES_DECORATED, "count + ", 0)
            )
        );
        assert_eq!(
            completion(&snapshot, URI, at_field),
            completion(&snapshot, URI, at_field)
        );
    }
}

/// The adjudicated navigation differential: a merged `var` group's
/// second declaration token keeps navigation's group identity while `def_at`
/// answers the single declaration token; a label is answered by navigation and
/// by the facade's label query (never by `def_at`); the function/var use
/// precedence agrees. These are the decisions the migration is allowed to keep,
/// with exact ranges, not a claim that the two APIs are interchangeable.
#[test]
fn the_navigation_differential_matrix_adjudicates_merged_groups_labels_and_priority() {
    let source = "var state = 1;\nvar state = 2;\nfunction read(): number { return state; }\nouter: for (let i = 0; i < 1; i++) { break outer; }\n";
    let snapshot = snapshot_for(project(), URI, source);
    let file = snapshot.file_id(URI).expect("the fixture is published");

    let doc = snapshot.document(URI).expect("the fixture document");

    let second = offset_of(source, "state", 1);
    let at = TextPosition::new(u32::try_from(second).expect("fits"));
    let DeclarationSet::One(def) = snapshot.semantics().def_at(file, at) else {
        panic!("def_at names the second declaration's own site");
    };
    assert_eq!(
        to_lsp_range(doc, def.site().name_range),
        range_of(source, "state", 1),
        "def_at answers the second declaration's own token"
    );
    let navigation = definition(&snapshot, URI, position_at(source, second))
        .expect("navigation answers the merged group");
    assert_eq!(
        navigation.range,
        range_of(source, "state", 0),
        "navigation keeps the group's first declaration position: {navigation:?}"
    );

    let label = offset_of(source, "outer", 1);
    assert!(
        matches!(
            snapshot
                .semantics()
                .def_at(file, TextPosition::new(u32::try_from(label).expect("fits"))),
            DeclarationSet::Absent(Absent::NoBinding)
        ),
        "labels are not binder/outline declarations; navigation owns them"
    );
    let label_navigation = definition(&snapshot, URI, position_at(source, label))
        .expect("navigation answers the label declaration");
    assert_eq!(
        label_navigation.range,
        range_of(source, "outer", 0),
        "navigation answers the label declaration's own token"
    );
    let label_site = snapshot
        .semantics()
        .label_at(file, TextPosition::new(u32::try_from(label).expect("fits")))
        .expect("the facade answers the label from the host label index");
    assert_eq!(
        to_lsp_range(doc, label_site.name_range),
        label_navigation.range,
        "navigation and the facade label query answer one label declaration"
    );
}

/// The use-site precedence adjudication: navigation prefers a function over a
/// same-scope `var` (the probed TypeScript order), while `def_at`'s binder walk
/// answers the first visible declaration. The feature answer is authoritative
/// for navigation; the single-declaration query keeps its own contract.
#[test]
fn navigation_priority_matrix_keeps_the_feature_answer() {
    let source = "var f = 1;\nfunction f() {}\nconst read = f;\n";
    let snapshot = snapshot_for(project(), URI, source);
    let file = snapshot.file_id(URI).expect("the fixture is published");
    let at = offset_of(source, "f", 2);
    let def = snapshot
        .semantics()
        .def_at(file, TextPosition::new(u32::try_from(at).expect("fits")));
    let nav =
        definition(&snapshot, URI, position_at(source, at)).expect("navigation answers the use");
    let DeclarationSet::One(def) = def else {
        panic!("the use names the function declaration");
    };
    let function_at = offset_of(source, "function f", 0) + "function ".len();
    let function_range = lsp_types::Range {
        start: position_at(source, function_at),
        end: position_at(source, function_at + 1),
    };
    assert_eq!(
        nav.range, function_range,
        "navigation answers the function declaration, not the same-scope var"
    );
    assert_eq!(
        to_lsp_range(
            snapshot.document(URI).expect("the fixture document"),
            def.site().name_range
        ),
        function_range,
        "the binder answers the same function declaration for this use"
    );
}
