//! Hermetic unit tests for document highlight (design §15 M3, gap plan
//! §4.2): the in-file occurrence set the shared navigation core resolves,
//! each occurrence classified as a read, a write, or an undecided textual
//! position.
//!
//! No fixtures on disk and no protocol: an [`AnalysisHost`] over a synthetic
//! project (`SdkModel::empty()`, no source roots — the document language
//! decides the parse mode, per the `unit_features.rs` convention) is queried
//! through the feature function directly. Assertions are exact UTF-16 ranges
//! and kinds; the `range_of`/`position_of` helpers derive them from the
//! inline sources, so nothing depends on absolute paths.
//!
//! Coverage per the repository test contract: success (local reads, writes,
//! updates, and destructuring targets; function and parameter bindings;
//! class/struct members, methods, decorators, and heritage clauses; import
//! bindings; type positions; object-literal keys and values; enum members
//! and export clauses), boundary (keyword, comment, string, template text,
//! number, and whitespace carets; a same-named binding in another scope; a
//! destructuring property key that names no binding), failure (unresolved
//! identifier, invalid URI, unopened document), and recovery (damaged
//! declarations, an unterminated template, out-of-range positions, UTF-16
//! columns, and repeated-query determinism).

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp_test_support::coords::offset_of_any as offset_of;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::snapshot::snapshot_for;
/// The three protocol highlight kinds, named locally for readable vectors.
const WRITE: lsp_types::DocumentHighlightKind = lsp_types::DocumentHighlightKind::WRITE;
const READ: lsp_types::DocumentHighlightKind = lsp_types::DocumentHighlightKind::READ;

const URI: &str = "file:///workspace/project/entry/src/main/ets/page.ets";

/// Local reads, writes, both update forms, and a destructuring assignment
/// target; `pair` is unresolved on purpose (the boundary case).
const SOURCES_LOCALS: &str =
    "let total = 0;\ntotal = total + 1;\ntotal++;\n++total;\n[total] = pair;\n";

/// A function and its parameter: the declaration, a call, and a use of the
/// parameter inside the body.
const SOURCES_FUNCTION: &str = "function bump(step) {\n  return bump(step + 1);\n}\n";

/// Heritage clauses, a field, a method, and its call/read sites.
const SOURCES_CLASS: &str = concat!(
    "class Base {\n  kind: string = 'base';\n}\n",
    "class Box extends Base {\n",
    "  size: number = 0;\n",
    "  grow(step: number): number {\n",
    "    this.size = this.size + step;\n",
    "    this.grow(step);\n",
    "    return this.size;\n",
    "  }\n",
    "}\n",
    "let made: Box = new Box();\n",
);

/// An ArkTS struct with decorated members (the ArkUI shape).
const SOURCES_STRUCT: &str = concat!(
    "@Entry\n@Component\nstruct Panel {\n",
    "  @State count: number = 0\n\n",
    "  build() {\n",
    "    this.count = this.count + 1\n",
    "  }\n",
    "}\n",
);

/// An unaliased and an aliased import binding over an unresolvable module.
const SOURCES_IMPORT: &str = concat!(
    "import { helper } from './module';\n",
    "import { helper as local } from './module';\n",
    "const one = helper();\n",
    "const two = local();\n",
);

/// Type positions (annotation, constructor, assertion) and a class name.
const SOURCES_TYPES: &str = concat!(
    "class Widget {\n  size: number = 0;\n}\n",
    "let one: Widget = new Widget();\n",
    "let two = one as Widget;\n",
);

/// A property key that merely spells the symbol, and a real read of it.
const SOURCES_LITERAL: &str = "const value = 1;\nconst object = { value: 2, other: value };\n";

/// Enum members and export clauses.
const SOURCES_EXPORTS: &str = concat!(
    "enum Color { Red, Green = 2 }\n",
    "const tinted = Color.Red;\n",
    "const shared = 1;\n",
    "export { shared };\n",
    "export { shared as alias };\n",
);

/// Keyword, comment, string, template text, an interpolated template
/// expression, a number, and interior whitespace.
const SOURCES_TRIVIA: &str = concat!(
    "const name = 1;\n",
    "// comment name\n",
    "const text = 'name';\n",
    "const templated = `name ${name}`;\n",
    "const spacing =   name;\n",
);

/// The same name declared in two scopes plus a module-level use.
const SOURCES_SCOPES: &str = concat!(
    "let value = 1;\n",
    "function inner() {\n",
    "  let value = 2;\n",
    "  return value;\n",
    "}\n",
    "const outer = value;\n",
);

/// A healthy declaration ahead of a function with a complete signature and a
/// damaged body, which still yields classified occurrences.
const SOURCES_DAMAGED: &str = "let count = 0;\nfunction broken() {\n  count = count + 1;\n";

/// A non-BMP character before the highlighted statements (UTF-16 columns).
const SOURCES_UTF16: &str = "const face = '\u{1F600}'; let value = 1; value = value + 1;\n";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: arkts_lsp::project::SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "document-highlight".to_string(),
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

/// One expected highlight: the range of `needle`'s `occurrence`-th spelling
/// with its kind.
fn at(
    source: &str,
    needle: &str,
    occurrence: usize,
    kind: lsp_types::DocumentHighlightKind,
) -> (lsp_types::Range, lsp_types::DocumentHighlightKind) {
    (range_of(source, needle, occurrence), kind)
}

/// The highlights for `position` as `(range, kind)` pairs; every highlight
/// must carry a kind, so a missing one fails loudly instead of silently
/// comparing `None`.
fn highlights(
    snapshot: &AnalysisSnapshot,
    position: lsp_types::Position,
) -> Vec<(lsp_types::Range, lsp_types::DocumentHighlightKind)> {
    document_highlight(snapshot, URI, position)
        .into_iter()
        .map(|highlight| {
            (
                highlight.range,
                highlight.kind.expect("every highlight carries a kind"),
            )
        })
        .collect()
}

/// Every range lies inside the document and the vector is in ascending
/// order.
fn assert_bounded(
    source: &str,
    highlights: &[(lsp_types::Range, lsp_types::DocumentHighlightKind)],
) {
    let end = position_at(source, source.len());
    for (range, _) in highlights {
        assert!(
            range.start <= range.end,
            "reversed range {range:?} in {source:?}"
        );
        assert!(
            range.end <= end,
            "range {range:?} leaves the document {end:?}"
        );
    }
    for pair in highlights.windows(2) {
        assert!(
            pair[0].0.start <= pair[1].0.start,
            "highlights must be in ascending range order: {highlights:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Success
// ---------------------------------------------------------------------------

#[test]
fn local_reads_writes_updates_and_destructuring_targets() {
    let snapshot = snapshot_for(project(), URI, SOURCES_LOCALS);
    let expected = vec![
        at(SOURCES_LOCALS, "total", 0, WRITE),
        at(SOURCES_LOCALS, "total", 1, WRITE),
        at(SOURCES_LOCALS, "total", 2, READ),
        at(SOURCES_LOCALS, "total", 3, WRITE),
        at(SOURCES_LOCALS, "total", 4, WRITE),
        at(SOURCES_LOCALS, "total", 5, WRITE),
    ];
    // The same set answers from the declaration, a write, a read, an
    // update, and the destructuring target.
    for occurrence in 0..6 {
        let found = highlights(&snapshot, position_of(SOURCES_LOCALS, "total", occurrence));
        assert_eq!(found, expected, "caret on occurrence {occurrence}");
        assert_bounded(SOURCES_LOCALS, &found);
    }
}

#[test]
fn function_declaration_and_parameter_bindings() {
    let snapshot = snapshot_for(project(), URI, SOURCES_FUNCTION);
    // The function declaration and its call site.
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_FUNCTION, "bump", 0)),
        vec![
            at(SOURCES_FUNCTION, "bump", 0, WRITE),
            at(SOURCES_FUNCTION, "bump", 1, READ),
        ]
    );
    // The parameter's use resolves to the parameter declaration, and the
    // declaration token itself sits in the parameter list: the function-body
    // scope covers the signature too (N1 follow-up), so both carets answer
    // the same set — the declaration writes, the body use reads. The
    // reference agrees: a caret on `step` in `function bump(step)` answers
    // the declaration and both body uses (probe, `standardIndex.js`
    // `26.0.0.821`, 2026-09-19).
    let parameter = vec![
        at(SOURCES_FUNCTION, "step", 0, WRITE),
        at(SOURCES_FUNCTION, "step", 1, READ),
    ];
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_FUNCTION, "step", 1)),
        parameter
    );
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_FUNCTION, "step", 0)),
        parameter,
        "the parameter declaration binds from the parameter list"
    );
}

#[test]
fn class_members_methods_and_heritage_clauses() {
    let snapshot = snapshot_for(project(), URI, SOURCES_CLASS);
    // The superclass declaration and the `extends` reference.
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_CLASS, "Base", 0)),
        vec![
            at(SOURCES_CLASS, "Base", 0, WRITE),
            at(SOURCES_CLASS, "Base", 1, READ),
        ]
    );
    // The class declaration, its type annotation, and its constructor call.
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_CLASS, "Box", 0)),
        vec![
            at(SOURCES_CLASS, "Box", 0, WRITE),
            at(SOURCES_CLASS, "Box", 1, READ),
            at(SOURCES_CLASS, "Box", 2, READ),
        ]
    );
    // The field declaration, the assignment target, the operand of the
    // addition, and the returned read.
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_CLASS, "size", 0)),
        vec![
            at(SOURCES_CLASS, "size", 0, WRITE),
            at(SOURCES_CLASS, "size", 1, WRITE),
            at(SOURCES_CLASS, "size", 2, READ),
            at(SOURCES_CLASS, "size", 3, READ),
        ]
    );
    // The method declaration and its call through `this`.
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_CLASS, "grow", 0)),
        vec![
            at(SOURCES_CLASS, "grow", 0, WRITE),
            at(SOURCES_CLASS, "grow", 1, READ),
        ]
    );
    // A field with a single occurrence still answers its declaration.
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_CLASS, "kind", 0)),
        vec![at(SOURCES_CLASS, "kind", 0, WRITE)]
    );
}

#[test]
fn decorated_struct_members_keep_their_read_write_kinds() {
    let snapshot = snapshot_for(project(), URI, SOURCES_STRUCT);
    // `@State count` is a writing declaration; `this.count = ...` writes and
    // `this.count + 1` reads. The decorator name `State` never joins in.
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_STRUCT, "count", 0)),
        vec![
            at(SOURCES_STRUCT, "count", 0, WRITE),
            at(SOURCES_STRUCT, "count", 1, WRITE),
            at(SOURCES_STRUCT, "count", 2, READ),
        ]
    );
}

#[test]
fn import_bindings_and_their_uses() {
    let snapshot = snapshot_for(project(), URI, SOURCES_IMPORT);
    let expected = vec![
        at(SOURCES_IMPORT, "helper", 0, WRITE),
        at(SOURCES_IMPORT, "helper", 2, READ),
    ];
    // Both the binding token and the call answer the same in-file set.
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_IMPORT, "helper", 0)),
        expected
    );
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_IMPORT, "helper", 2)),
        vec![
            at(SOURCES_IMPORT, "helper", 0, WRITE),
            at(SOURCES_IMPORT, "helper", 2, READ),
        ]
    );
    // The alias of `import { helper as local }` is the local binding: its
    // own token writes and its use reads; the imported name (a distinct
    // specifier spelling the same word) is not part of the local set.
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_IMPORT, "local", 0)),
        vec![
            at(SOURCES_IMPORT, "local", 0, WRITE),
            at(SOURCES_IMPORT, "local", 1, READ),
        ]
    );
    // The module specifier is a string, not an identifier.
    assert!(
        highlights(
            &snapshot,
            position_at(SOURCES_IMPORT, offset_of(SOURCES_IMPORT, "./module", 0) + 3)
        )
        .is_empty()
    );
}

#[test]
fn type_positions_read_while_the_declaration_writes() {
    let snapshot = snapshot_for(project(), URI, SOURCES_TYPES);
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_TYPES, "Widget", 0)),
        vec![
            at(SOURCES_TYPES, "Widget", 0, WRITE),
            at(SOURCES_TYPES, "Widget", 1, READ),
            at(SOURCES_TYPES, "Widget", 2, READ),
            at(SOURCES_TYPES, "Widget", 3, READ),
        ]
    );
}

/// FLIPPED PIN (`R0-MEMBER-OCCURRENCE-SCOPE`, `R0-OBJECT-PROPERTY-SYMBOL`). The
/// pin used to record the object literal's property name as a `Text` highlight
/// of the binding. The reference gives that name a *property* symbol of its own
/// — r551 (probe `/tmp/hapx-probe-b/probe2.js`, group
/// `module_key_access_separation`) answers `kind = property` for `{ route: 1 }`'s
/// key and `obj.route` with the pair `[4:15, 5:17]`, never the binding's tokens
/// — so the key is excluded from the binding's occurrence set by proof, and its
/// own caret names the property it declares.
#[test]
fn object_literal_key_is_no_occurrence_of_the_binding() {
    let snapshot = snapshot_for(project(), URI, SOURCES_LITERAL);
    // `value: 2` names a property: not an occurrence of the binding, in any
    // kind. `other: value` is a real read.
    let expected = vec![
        at(SOURCES_LITERAL, "value", 0, WRITE),
        at(SOURCES_LITERAL, "value", 2, READ),
    ];
    for occurrence in [0, 2] {
        assert_eq!(
            highlights(&snapshot, position_of(SOURCES_LITERAL, "value", occurrence)),
            expected,
            "caret on occurrence {occurrence}"
        );
    }
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_LITERAL, "value", 1)),
        vec![at(SOURCES_LITERAL, "value", 1, WRITE)],
        "the key's own caret names the property symbol it declares"
    );
}

#[test]
fn nested_object_literal_key_is_no_occurrence_either() {
    // The property-name rule is scope-independent: the same `value: 2` key
    // inside a function body is no occurrence of the body-local binding, while
    // the declaration writes and the shorthand read reads. The key's own caret
    // names the property, not the local.
    const SOURCE: &str =
        "function make() {\n  let value = 1;\n  return { value: 2, other: value };\n}\n";
    let snapshot = snapshot_for(project(), URI, SOURCE);
    let expected = vec![at(SOURCE, "value", 0, WRITE), at(SOURCE, "value", 2, READ)];
    for occurrence in [0, 2] {
        assert_eq!(
            highlights(&snapshot, position_of(SOURCE, "value", occurrence)),
            expected,
            "caret on nested occurrence {occurrence}"
        );
    }
    assert_eq!(
        highlights(&snapshot, position_of(SOURCE, "value", 1)),
        vec![at(SOURCE, "value", 1, WRITE)],
        "and the key's own caret is the property symbol"
    );
}

#[test]
fn enum_members_and_export_clauses() {
    let snapshot = snapshot_for(project(), URI, SOURCES_EXPORTS);
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_EXPORTS, "Red", 0)),
        vec![
            at(SOURCES_EXPORTS, "Red", 0, WRITE),
            at(SOURCES_EXPORTS, "Red", 1, READ),
        ]
    );
    // `export { shared }` and `export { shared as alias }` both read the
    // local binding; the exported alias names no occurrence of the symbol.
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_EXPORTS, "shared", 0)),
        vec![
            at(SOURCES_EXPORTS, "shared", 0, WRITE),
            at(SOURCES_EXPORTS, "shared", 1, READ),
            at(SOURCES_EXPORTS, "shared", 2, READ),
        ]
    );
}

// ---------------------------------------------------------------------------
// Boundary
// ---------------------------------------------------------------------------

#[test]
fn trivia_keywords_and_literals_answer_empty() {
    let snapshot = snapshot_for(project(), URI, SOURCES_TRIVIA);
    // Keyword, comment text, string content, template text, number literal,
    // and interior whitespace hold no binding.
    for position in [
        position_of(SOURCES_TRIVIA, "const", 0),
        position_of(SOURCES_TRIVIA, "name", 1),
        position_of(SOURCES_TRIVIA, "name", 2),
        position_of(SOURCES_TRIVIA, "name", 3),
        position_of(SOURCES_TRIVIA, "1", 0),
        position_at(SOURCES_TRIVIA, offset_of(SOURCES_TRIVIA, "=   ", 0) + 2),
    ] {
        assert!(
            highlights(&snapshot, position).is_empty(),
            "position {position:?} must not highlight"
        );
    }
    // A template's interpolated expression is a real reference, unlike its
    // text: the declaration writes, and the interpolation (occurrence 4) and
    // the trailing statement's use (occurrence 5) read.
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_TRIVIA, "name", 4)),
        vec![
            at(SOURCES_TRIVIA, "name", 0, WRITE),
            at(SOURCES_TRIVIA, "name", 4, READ),
            at(SOURCES_TRIVIA, "name", 5, READ),
        ]
    );
}

#[test]
fn same_name_in_another_scope_is_not_mixed_in() {
    let snapshot = snapshot_for(project(), URI, SOURCES_SCOPES);
    // The module binding: its declaration and the module-level use only.
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_SCOPES, "value", 0)),
        vec![
            at(SOURCES_SCOPES, "value", 0, WRITE),
            at(SOURCES_SCOPES, "value", 3, READ),
        ]
    );
    // The body-local binding stays separate: the inner declaration and the
    // inner use resolving to it — never the module occurrences.
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_SCOPES, "value", 1)),
        vec![
            at(SOURCES_SCOPES, "value", 1, WRITE),
            at(SOURCES_SCOPES, "value", 2, READ),
        ]
    );
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_SCOPES, "value", 2)),
        vec![
            at(SOURCES_SCOPES, "value", 1, WRITE),
            at(SOURCES_SCOPES, "value", 2, READ),
        ]
    );
}

#[test]
fn destructuring_declarators_bind_their_leaf_targets() {
    // A destructuring declarator binds every leaf target: the shorthand
    // property `plain` and the renamed target `alias` write at their leaf.
    // The property key `renamed` names no binding of its own, so a caret
    // there answers nothing rather than degrading into a whole-file name
    // match. The reference reports exactly these sets for the same
    // declaration (probe, `standardIndex.js` `26.0.0.821`, 2026-09-19).
    const SOURCE: &str = "const { plain, renamed: alias } = source;\n";
    let snapshot = snapshot_for(project(), URI, SOURCE);
    for name in ["plain", "alias"] {
        assert_eq!(
            highlights(&snapshot, position_of(SOURCE, name, 0)),
            vec![at(SOURCE, name, 0, WRITE)],
            "the destructured name {name:?} binds its leaf"
        );
    }
    assert!(
        highlights(&snapshot, position_of(SOURCE, "renamed", 0)).is_empty(),
        "the property key names no binding"
    );
}

// ---------------------------------------------------------------------------
// Failure
// ---------------------------------------------------------------------------

#[test]
fn unresolved_identifiers_and_unopened_documents_answer_empty() {
    const SOURCE: &str = "const other = missing;\n";
    let snapshot = snapshot_for(project(), URI, SOURCE);
    // No declaration of the same name and nothing to bind to: empty, and
    // never a file-wide string match.
    assert!(highlights(&snapshot, position_of(SOURCE, "missing", 0)).is_empty());
    // A document that was never opened, an invalid URI, and an empty URI all
    // answer empty without panicking.
    let position = position_of(SOURCE, "other", 0);
    assert_eq!(
        highlights(&snapshot, position),
        vec![at(SOURCE, "other", 0, WRITE)]
    );
    for uri in [
        "file:///workspace/project/entry/src/main/ets/other.ets",
        "not a uri",
        "",
    ] {
        assert!(
            document_highlight(&snapshot, uri, position).is_empty(),
            "{uri:?} must not resolve"
        );
    }
}

// ---------------------------------------------------------------------------
// Recovery
// ---------------------------------------------------------------------------

#[test]
fn damaged_text_highlights_stay_bounded() {
    let snapshot = snapshot_for(project(), URI, SOURCES_DAMAGED);
    // The healthy declaration, then the assignment inside the damaged
    // function: the write and the read are still classified, and every range
    // stays inside the document.
    let count = highlights(&snapshot, position_of(SOURCES_DAMAGED, "count", 0));
    assert_eq!(
        count,
        vec![
            at(SOURCES_DAMAGED, "count", 0, WRITE),
            at(SOURCES_DAMAGED, "count", 1, WRITE),
            at(SOURCES_DAMAGED, "count", 2, READ),
        ]
    );
    assert_bounded(SOURCES_DAMAGED, &count);
    // Every caret of the damaged file answers a bounded vector.
    for occurrence in 0..3 {
        assert_bounded(
            SOURCES_DAMAGED,
            &highlights(&snapshot, position_of(SOURCES_DAMAGED, "count", occurrence)),
        );
    }
}

#[test]
fn utf16_columns_survive_a_non_bmp_prefix() {
    let snapshot = snapshot_for(project(), URI, SOURCES_UTF16);
    // The byte offsets are exact even though the emoji before the statements
    // is one character and two UTF-16 units wide.
    let value = highlights(&snapshot, position_of(SOURCES_UTF16, "value", 0));
    assert_eq!(
        value,
        vec![
            at(SOURCES_UTF16, "value", 0, WRITE),
            at(SOURCES_UTF16, "value", 1, WRITE),
            at(SOURCES_UTF16, "value", 2, READ),
        ]
    );
    assert_bounded(SOURCES_UTF16, &value);
}

#[test]
fn unterminated_constructs_and_out_of_range_positions_answer_empty() {
    // An unterminated template swallows the rest of the file: the tokens
    // after it are template text, so no identifier resolves and nothing
    // panics.
    const TEMPLATE: &str = "const text = `unterminated\nlet value = 1;\nvalue = value + 1;\n";
    let snapshot = snapshot_for(project(), URI, TEMPLATE);
    assert!(highlights(&snapshot, position_of(TEMPLATE, "value", 0)).is_empty());

    // Positions past the end clamp and then fail; no panic, no highlight.
    for position in [
        lsp_types::Position::new(99, 99),
        lsp_types::Position::new(0, 1000),
        lsp_types::Position::new(2, 0),
    ] {
        assert!(
            highlights(&snapshot, position).is_empty(),
            "out-of-range position {position:?}"
        );
    }
}

#[test]
fn repeated_queries_are_identical_and_ordered() {
    let snapshot = snapshot_for(project(), URI, SOURCES_CLASS);
    let position = position_of(SOURCES_CLASS, "size", 1);
    let first = highlights(&snapshot, position);
    assert!(!first.is_empty());
    assert_bounded(SOURCES_CLASS, &first);
    for _ in 0..3 {
        assert_eq!(
            highlights(&snapshot, position),
            first,
            "repeated queries must be byte-identical"
        );
    }
}

// ---------------------------------------------------------------------------
// The shared syntax-role classifier
// ---------------------------------------------------------------------------

/// A declaration, a write target and a read of one binding.
const SOURCES_ROLES: &str = "let value = 0;\nvalue = value + 1;\n";

/// A label declaration and a label reference: the reference is the shape the
/// shared classifier cannot decide.
const SOURCES_UNDECIDED: &str = "label: while (true) { break label; }\n";

/// A read in an enum member's initializer.
const SOURCES_ENUM_INITIALIZER: &str = "const marker = 1;\nenum Color { Red = marker }\n";

/// A read in the ArkUI leading-dot tolerance element inside a rendering
/// context.
const SOURCES_LEADING_DOT: &str =
    "const marker = 1;\n@Builder function f() { const style = { .width(marker) }; }\n";

/// A read in an ArkUI component's attribute tail.
const SOURCES_ATTRIBUTE: &str = concat!(
    "const marker = 1;\n",
    "@Component struct X { build() { Column() { Text('a') }.width(marker) } }\n",
);

/// The three roles the shared classifier answers project to the highlight's
/// own kinds: a declaration and a write are `Write`, a read is `Read`.
#[test]
fn the_shared_roles_project_to_the_highlight_kinds() {
    let snapshot = snapshot_for(project(), URI, SOURCES_ROLES);
    let expected = vec![
        at(SOURCES_ROLES, "value", 0, WRITE),
        at(SOURCES_ROLES, "value", 1, WRITE),
        at(SOURCES_ROLES, "value", 2, READ),
    ];
    for occurrence in 0..3 {
        assert_eq!(
            highlights(&snapshot, position_of(SOURCES_ROLES, "value", occurrence)),
            expected,
            "caret on occurrence {occurrence}"
        );
    }
}

/// A position whose syntax role the classifier cannot decide renders `Text`,
/// never a guessed `Read`. A label reference is one: it names a label, not a
/// binding, and the highlight's own policy for the shared
/// `SyntaxRole::Undecidable` is `Text`.
#[test]
fn an_undecided_position_renders_text() {
    let snapshot = snapshot_for(project(), URI, SOURCES_UNDECIDED);
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_UNDECIDED, "label", 0)),
        vec![
            at(SOURCES_UNDECIDED, "label", 0, WRITE),
            (
                range_of(SOURCES_UNDECIDED, "label", 1),
                lsp_types::DocumentHighlightKind::TEXT
            ),
        ],
        "the label reference stays Text"
    );
}

/// The flat-run reads the highlight used to answer `Text` for — before the
/// convergence it had no arm for any of them — are `Read` now,
/// which is the answer the unused-import rule already proved for the same
/// tokens.
#[test]
fn flat_run_reads_are_reads() {
    for (label, source) in [
        ("enum initializer", SOURCES_ENUM_INITIALIZER),
        ("arkui leading-dot argument", SOURCES_LEADING_DOT),
        ("arkui attribute argument", SOURCES_ATTRIBUTE),
    ] {
        let snapshot = snapshot_for(project(), URI, source);
        assert_eq!(
            highlights(&snapshot, position_of(source, "marker", 1)),
            vec![
                at(source, "marker", 0, WRITE),
                at(source, "marker", 1, READ)
            ],
            "{label}: the initializer/argument read is a Read"
        );
    }
}

/// A mapped type's parameter and an `infer` clause's name are declarations, so
/// the highlight renders them `Write`.
///
/// The converged classifier answers `Declaration` for both binding names (its
/// `declares_name` arm), and a declaration projects to `Write`. Before the
/// convergence the highlight's `is_type_position` arm answered `Read` for every
/// token inside type syntax, so these two were the **only** `Read -> Write`
/// moves of the convergence: the names they bind are declarations, and the
/// conditional type's `T` *use* in the true branch stays `Read` — the pair is
/// pinned together so a mapping that flattened the distinction would redden.
const SOURCES_MAPPED_TYPE: &str =
    "import { T } from './m';\ntype X = { [T in keyof O]: number };\n";
const SOURCES_INFER: &str = "import { T } from './m';\ntype Y = C extends infer T ? T : never;\n";

#[test]
fn a_mapped_type_parameter_and_an_infer_name_are_writes() {
    let snapshot = snapshot_for(project(), URI, SOURCES_MAPPED_TYPE);
    assert_eq!(
        highlights(&snapshot, position_of(SOURCES_MAPPED_TYPE, "T", 1)),
        vec![
            at(SOURCES_MAPPED_TYPE, "T", 0, WRITE),
            at(SOURCES_MAPPED_TYPE, "T", 1, WRITE),
        ],
        "a mapped type parameter is a declaration, so it is a Write"
    );

    let snapshot = snapshot_for(project(), URI, SOURCES_INFER);
    let expected = vec![
        at(SOURCES_INFER, "T", 0, WRITE),
        at(SOURCES_INFER, "T", 1, WRITE),
        at(SOURCES_INFER, "T", 2, READ),
    ];
    for occurrence in 1..3 {
        assert_eq!(
            highlights(&snapshot, position_of(SOURCES_INFER, "T", occurrence)),
            expected,
            "the `infer` name is a Write and its use in the branch a Read"
        );
    }
}
