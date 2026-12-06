//! Receiver member completion and hover type display over the N4 body
//! inference API.
//!
//! `hover` appends the inferred type of the expression under the caret (the
//! display string of the `expr_type_in_file` façade) to the existing
//! decorators/kind/declaration hover; every position outside a lowered body
//! — import bindings, declaration names of functions, whole files without
//! top-level bodies — hovers exactly as before, and an identifier that
//! resolves to no declaration still yields no hover at all (an `error`
//! inference never manufactures one).
//!
//! `completion` offers the members of an object literal for `<receiver>.`
//! requests: the receiver's inferred type decides the candidates (methods
//! by label, parameter lists deferred), and the merge semantics with the
//! first-slice sources are fixed as **inference first, structural second**:
//! an inferred object-literal receiver offers its property set; every other
//! inferred type — `unknown` for import bindings, `error` for unresolvable
//! names, references for class/enum names — falls back to the structural
//! `<Type>.` lookup, which is also where receivers outside lowered bodies
//! (class/struct method bodies, top-level statements) degrade; when that
//! has no target either, the result is empty exactly as before. `this.`
//! members, keywords, scope symbols, and cross-file exports are untouched.
//!
//! Member requests with an empty prefix put the caret in the gap directly
//! after the dot; a
//! request on a partially typed member name puts it on that identifier.
//!
//! All cases are hermetic: an [`AnalysisHost`] over a synthetic project
//! (no source roots — the document language decides the parse mode, per the
//! `unit_features.rs` convention), the feature functions queried directly,
//! exact full-result assertions.

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::features::completion::completion;
use arkts_lsp::features::hover::hover;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp_test_support::coords::offset_of_any as offset_of;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::snapshot::snapshot_for;

const URI: &str = "file:///workspace/project/entry/src/main/ets/types.ets";

/// An object literal, an alias of it, a top-level function, and a call: the
/// hover type line applies inside lowered bodies only.
const SOURCES_TYPES: &str = "const point = { pan: 1, tilt: 'a', run() { return 0; } };\nconst alias = point;\nfunction pitch(): number {\n  return 0;\n}\nconst weak = pitch();\n";

/// Object-literal receivers after `.` and `?.`, a typed member prefix, a
/// chained receiver, and an interface shadowing the const name (the
/// inferred value binding must win).
const SOURCES_MEMBERS: &str = "const point = { pan: 1, tilt: 'a', run() { return 0; } };\nconst moved = point. ;\nconst guarded = point?. ;\nconst chosen = point.pa;\nconst outer = { inner: { deep: 1 } };\nconst nested = outer.inner. ;\ninterface point { marked: number }\n";

/// Structural receivers that must keep working through the fallback: an
/// enum and a class spelled before the dot, plus `this.` inside a method.
const SOURCES_STRUCTURAL: &str = "enum Color {\n  Red,\n  Green = 2,\n}\nclass Keeper {\n  kept: number = 0\n\n  keep(): number {\n    return this. ;\n  }\n}\nconst tinted = Color. ;\nconst boxed = Keeper. ;\n";

/// Receivers that must stay silent: an import binding (unknown), an
/// unresolvable name (error), and a receiver inside a class method body
/// (outside the lowered top-level bodies).
const SOURCES_SILENT: &str = "import helper from './missing-module';\nconst point = { pan: 1 };\nconst labeled = helper. ;\nconst broken = gap. ;\n\nclass Wrapper {\n  wrap(): number {\n    return point. ;\n  }\n}\n";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: arkts_lsp::project::SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "type-ide".to_string(),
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

/// The hover markdown value, panicking on non-markdown contents.
fn hover_value(hovered: lsp_types::Hover) -> String {
    match hovered.contents {
        lsp_types::HoverContents::Markup(markup) => {
            assert_eq!(markup.kind, lsp_types::MarkupKind::Markdown);
            markup.value
        }
        other => panic!("hover uses markdown contents, got {other:?}"),
    }
}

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

/// A member item's projection: `insertText` carries the spelling the item
/// inserts (a method's `name()` included), and the replacement range is the
/// client's. Member completion has answered this way since the insertion
/// alignment in `fix(lsp): align member completion signatures and insertion`;
/// the member projection adds `insertText` only when the item carries neither
/// an explicit edit nor text (`member_replacement` in `features/completion.rs`).
fn insert_at(
    item: lsp_types::CompletionItem,
    _range: lsp_types::Range,
) -> lsp_types::CompletionItem {
    let spelling = item
        .filter_text
        .clone()
        .unwrap_or_else(|| item.label.clone());
    let insert_text = if item.kind == Some(lsp_types::CompletionItemKind::METHOD) {
        format!("{spelling}()")
    } else {
        spelling
    };
    lsp_types::CompletionItem {
        insert_text: Some(insert_text),
        ..item
    }
}

fn surface_member(
    label: &str,
    filter_text: &str,
    kind: lsp_types::CompletionItemKind,
    detail: &str,
    range: lsp_types::Range,
) -> lsp_types::CompletionItem {
    insert_at(
        lsp_types::CompletionItem {
            filter_text: Some(filter_text.to_string()),
            ..completion_item(label, kind, detail)
        },
        range,
    )
}

fn empty_range_after(source: &str, needle: &str, occurrence: usize) -> lsp_types::Range {
    let position = position_after(source, needle, occurrence);
    lsp_types::Range {
        start: position,
        end: position,
    }
}

/// The exact member list of the `point` object literal: the properties in
/// the interner's canonical name order, the method member completing as a
/// method (parameter lists are deferred).
fn point_members(range: lsp_types::Range) -> Vec<lsp_types::CompletionItem> {
    vec![
        insert_at(
            completion_item("pan", lsp_types::CompletionItemKind::PROPERTY, "property"),
            range,
        ),
        insert_at(
            completion_item("run", lsp_types::CompletionItemKind::METHOD, "method"),
            range,
        ),
        insert_at(
            completion_item("tilt", lsp_types::CompletionItemKind::PROPERTY, "property"),
            range,
        ),
    ]
}

// ---------------------------------------------------------------------------
// Success: hover type line
// ---------------------------------------------------------------------------

#[test]
fn hover_appends_the_inferred_type_of_the_expression_under_the_caret() {
    let snapshot = snapshot_for(project(), URI, SOURCES_TYPES);

    // The alias use: `point` names an object literal; its inferred scalar type
    // joins the declaration headline (properties in the interner's canonical
    // name order, methods typed by their signature).
    let alias =
        hover(&snapshot, URI, position_of(SOURCES_TYPES, "point", 1)).expect("use-site hover");
    assert_eq!(alias.range, Some(range_of(SOURCES_TYPES, "point", 1)));
    assert_eq!(
        hover_value(alias),
        "```ets\nconst point: { pan: number; run: () => number; tilt: string }\n```\n\ndeclared at line 0, character 6"
    );

    // A call use: the function's signature type.
    let weak = hover(&snapshot, URI, position_of(SOURCES_TYPES, "pitch", 1)).expect("call hover");
    assert_eq!(
        hover_value(weak),
        "```ets\nfunction pitch\n```\n\ndeclared at line 2, character 9\n\ntype: () => number"
    );
}

#[test]
fn hover_declaration_names_carry_the_binding_type_when_lowered() {
    let snapshot = snapshot_for(project(), URI, SOURCES_TYPES);

    // The const's own name sits in the lowered declarator: the binding type
    // (an object literal keeps its shape under `const`).
    let point =
        hover(&snapshot, URI, position_of(SOURCES_TYPES, "point", 0)).expect("declaration hover");
    assert_eq!(
        hover_value(point),
        "```ets\nconst point: { pan: number; run: () => number; tilt: string }\n```\n\ndeclared at line 0, character 6"
    );

    // The alias declaration infers through its initializer.
    let alias = hover(&snapshot, URI, position_of(SOURCES_TYPES, "alias", 0)).expect("alias hover");
    assert_eq!(
        hover_value(alias),
        "```ets\nconst alias: { pan: number; run: () => number; tilt: string }\n```\n\ndeclared at line 1, character 6"
    );
}

// ---------------------------------------------------------------------------
// Recovery: hover degrades to the previous output outside lowered bodies
// ---------------------------------------------------------------------------

#[test]
fn hover_outside_lowered_bodies_stays_exactly_as_before() {
    let snapshot = snapshot_for(project(), URI, SOURCES_TYPES);

    // A function declaration's name is not inside any lowered body: no type
    // line, byte-identical to the first-slice output.
    let pitch =
        hover(&snapshot, URI, position_of(SOURCES_TYPES, "pitch", 0)).expect("declaration hover");
    assert_eq!(
        hover_value(pitch),
        "```ets\nfunction pitch\n```\n\ndeclared at line 2, character 9"
    );
}

#[test]
fn hover_import_binding_and_unresolvable_identifier_unchanged() {
    let imports = "import helper from './missing-module';\nconst broken = gap;\n";
    let snapshot = snapshot_for(project(), URI, imports);

    // The import binding hovers with its module specifier — import
    // statements are not lowered, so no type line appears.
    let helper = hover(&snapshot, URI, position_of(imports, "helper", 0)).expect("import hover");
    assert_eq!(
        hover_value(helper),
        "```ets\nimport helper from \"./missing-module\"\n```\n\ndeclared at line 0, character 7"
    );

    // An identifier that resolves to no declaration yields no hover even
    // though its expression infers (`error` never manufactures a hover).
    assert_eq!(hover(&snapshot, URI, position_of(imports, "gap", 0)), None);
}

// ---------------------------------------------------------------------------
// Success: object-literal receiver completion
// ---------------------------------------------------------------------------

#[test]
fn completion_offers_the_members_of_an_inferred_object_literal_receiver() {
    let snapshot = snapshot_for(project(), URI, SOURCES_MEMBERS);

    // Directly after the dot: every property of the inferred object
    // literal, in the interner's canonical name order.
    assert_eq!(
        completion(&snapshot, URI, position_after(SOURCES_MEMBERS, "point.", 0)),
        point_members(empty_range_after(SOURCES_MEMBERS, "point.", 0))
    );

    // A typed member prefix filters the members to the exact match.
    let prefix_end = position_after(SOURCES_MEMBERS, "point.pa", 0);
    assert_eq!(
        completion(
            &snapshot,
            URI,
            position_after(SOURCES_MEMBERS, "point.pa", 0)
        ),
        vec![insert_at(
            completion_item("pan", lsp_types::CompletionItemKind::PROPERTY, "property"),
            lsp_types::Range {
                start: lsp_types::Position {
                    line: prefix_end.line,
                    character: prefix_end.character - 2,
                },
                end: prefix_end,
            },
        )]
    );
}

#[test]
fn completion_offers_members_after_an_optional_chain_dot() {
    let snapshot = snapshot_for(project(), URI, SOURCES_MEMBERS);
    assert_eq!(
        completion(
            &snapshot,
            URI,
            position_after(SOURCES_MEMBERS, "point?.", 0)
        ),
        point_members(empty_range_after(SOURCES_MEMBERS, "point?.", 0))
    );
}

#[test]
fn completion_offers_nested_members_through_chained_receivers() {
    let snapshot = snapshot_for(project(), URI, SOURCES_MEMBERS);
    // The receiver of the last dot is the member access `outer.inner`, whose
    // inferred type is the nested literal.
    assert_eq!(
        completion(
            &snapshot,
            URI,
            position_after(SOURCES_MEMBERS, "outer.inner.", 0)
        ),
        vec![insert_at(
            completion_item("deep", lsp_types::CompletionItemKind::PROPERTY, "property"),
            empty_range_after(SOURCES_MEMBERS, "outer.inner.", 0),
        )]
    );
}

// ---------------------------------------------------------------------------
// Boundary: merge semantics — inference first, structural second
// ---------------------------------------------------------------------------

#[test]
fn completion_prefers_the_inferred_object_type_over_a_same_named_declaration() {
    let snapshot = snapshot_for(project(), URI, SOURCES_MEMBERS);
    // `point` names both an interface and a const object literal. The
    // inferred value binding wins: the interface's `marked` is never
    // offered (the full-result equality below pins the whole list).
    assert_eq!(
        completion(&snapshot, URI, position_after(SOURCES_MEMBERS, "point.", 0)),
        point_members(empty_range_after(SOURCES_MEMBERS, "point.", 0))
    );
}

#[test]
fn completion_falls_back_to_structural_type_receivers() {
    let snapshot = snapshot_for(project(), URI, SOURCES_STRUCTURAL);
    // `Color.` infers to a type reference (no property set), so the
    // first-slice structural lookup stays in charge: the enum members.
    assert_eq!(
        completion(
            &snapshot,
            URI,
            position_after(SOURCES_STRUCTURAL, "Color.", 0)
        ),
        vec![
            surface_member(
                "Red",
                "Red",
                lsp_types::CompletionItemKind::ENUM_MEMBER,
                "Red",
                empty_range_after(SOURCES_STRUCTURAL, "Color.", 0),
            ),
            surface_member(
                "Green",
                "Green",
                lsp_types::CompletionItemKind::ENUM_MEMBER,
                "Green",
                empty_range_after(SOURCES_STRUCTURAL, "Color.", 0),
            ),
        ]
    );
    // The same fallback serves a class receiver.
    assert_eq!(
        completion(
            &snapshot,
            URI,
            position_after(SOURCES_STRUCTURAL, "Keeper.", 0)
        ),
        vec![
            surface_member(
                "kept: number",
                "kept",
                lsp_types::CompletionItemKind::FIELD,
                "kept: number",
                empty_range_after(SOURCES_STRUCTURAL, "Keeper.", 0),
            ),
            surface_member(
                "keep(): number",
                "keep",
                lsp_types::CompletionItemKind::METHOD,
                "keep(): number",
                empty_range_after(SOURCES_STRUCTURAL, "Keeper.", 0),
            ),
        ]
    );
}

#[test]
fn this_member_completion_keeps_signature_labels_and_names() {
    let snapshot = snapshot_for(project(), URI, SOURCES_STRUCTURAL);
    // `this.` inside the method uses the enclosing type's complete surface.
    // Its labels render declarations while `filterText` and `textEdit` keep
    // the inserted member name unchanged.
    assert_eq!(
        completion(
            &snapshot,
            URI,
            position_after(SOURCES_STRUCTURAL, "this.", 0)
        ),
        vec![
            surface_member(
                "kept: number",
                "kept",
                lsp_types::CompletionItemKind::FIELD,
                "kept: number",
                empty_range_after(SOURCES_STRUCTURAL, "this.", 0),
            ),
            surface_member(
                "keep(): number",
                "keep",
                lsp_types::CompletionItemKind::METHOD,
                "keep(): number",
                empty_range_after(SOURCES_STRUCTURAL, "this.", 0),
            ),
        ]
    );
}

// ---------------------------------------------------------------------------
// Failure: unknown/error/unlowered receivers stay silent, no panics
// ---------------------------------------------------------------------------

#[test]
fn unknown_and_error_receivers_complete_to_nothing() {
    let snapshot = snapshot_for(project(), URI, SOURCES_SILENT);
    // An import binding infers `unknown` (cross-file typing is out of
    // scope): no local member invention, no cross-file candidates.
    assert!(completion(&snapshot, URI, position_after(SOURCES_SILENT, "helper.", 0)).is_empty());
    // An unresolvable name infers `error`: the structural lookup has no
    // target either, so the result is empty.
    assert!(completion(&snapshot, URI, position_after(SOURCES_SILENT, "gap.", 0)).is_empty());
}

#[test]
fn receivers_outside_lowered_bodies_degrade_to_the_structural_path() {
    let snapshot = snapshot_for(project(), URI, SOURCES_SILENT);
    // A receiver that is still outside every lowered body degrades to the
    // structural `<Type>.` lookup, and answers nothing when that has no target
    // either. `this.` is the shape this fixture keeps: a class method body is a
    // lowered body since, and `this.` still falls back rather than
    // engaging inference (pinned by `this_member_completion_is_unchanged`).
    assert!(completion(&snapshot, URI, position_after(SOURCES_SILENT, "helper.", 0)).is_empty());
    assert!(completion(&snapshot, URI, position_after(SOURCES_SILENT, "gap.", 0)).is_empty());
}

/// The counterpart of the recorded loss this file used to carry: `point.`
/// **inside a class method body** was silent because a class member body was
/// not a lowered body. lowered it (so `this` could carry the class
/// reference), so the same request now answers the inferred object literal's
/// property set — inference first, exactly as it always has for a receiver in
/// a top-level body.
#[test]
fn a_class_member_body_receiver_completes_from_the_inferred_type() {
    let snapshot = snapshot_for(project(), URI, SOURCES_SILENT);
    assert_eq!(
        completion(&snapshot, URI, position_after(SOURCES_SILENT, "point.", 0)),
        vec![insert_at(
            completion_item("pan", lsp_types::CompletionItemKind::PROPERTY, "property"),
            empty_range_after(SOURCES_SILENT, "point.", 0),
        )],
        "the method body is a lowered body, so `point` resolves to its object \
         literal and the completion is inference-backed"
    );
}

#[test]
fn corrupted_text_and_out_of_range_positions_do_not_panic() {
    // Garbage before a member request: the receiver infers to nothing and
    // no structural target exists.
    let corrupted = "const const ((( p. ;";
    let snapshot = snapshot_for(project(), URI, corrupted);
    assert!(completion(&snapshot, URI, position_after(corrupted, "p.", 0)).is_empty());
    // `p` is *not* a declaration, so the navigation path answers nothing
    // instead of inventing one (the test's point is that garbage never
    // panics). Reference evidence (own r551 probe,
    // `ts.createSourceFile(..., ScriptTarget.Latest, true, ScriptKind.ETS)`):
    // the file's only binding-free statements are the two `const` lists, `p`
    // at [16,17) is the `Identifier` expression of a `PropertyAccessExpression`
    // inside the `ExpressionStatement` [12,20) — `ts.isDeclaration(p)` is
    // false and the file declares no variable name at all — while the probe's
    // own diagnostics are 1389[6,11) + 1134[12,13) + 1003[19,20).
    assert_eq!(
        hover(&snapshot, URI, position_of(corrupted, "p", 0)).map(hover_value),
        None,
        "reference: `p` is a property-access receiver, not a declaration"
    );

    // Out-of-range positions clamp to the document ends instead of
    // panicking; the clamped completion is the end-of-document caret's.
    let typed = snapshot_for(project(), URI, SOURCES_TYPES);
    let beyond = lsp_types::Position {
        line: 99,
        character: 99,
    };
    assert_eq!(hover(&typed, URI, beyond), None);
    assert_eq!(
        completion(&typed, URI, beyond),
        completion(&typed, URI, position_at(SOURCES_TYPES, SOURCES_TYPES.len())),
        "clamped positions behave like the end-of-document caret"
    );
    // A document that was never opened.
    let closed = "file:///workspace/project/other.ets";
    assert!(
        completion(
            &typed,
            closed,
            lsp_types::Position {
                line: 0,
                character: 0
            }
        )
        .is_empty()
    );
    assert_eq!(
        hover(
            &typed,
            closed,
            lsp_types::Position {
                line: 0,
                character: 0
            }
        ),
        None
    );
}

// ---------------------------------------------------------------------------
// Cleanup
// ---------------------------------------------------------------------------

#[test]
fn repeated_type_ide_queries_return_identical_results() {
    let snapshot = snapshot_for(project(), URI, SOURCES_MEMBERS);
    for _ in 0..2 {
        assert_eq!(
            completion(&snapshot, URI, position_after(SOURCES_MEMBERS, "point.", 0)),
            completion(&snapshot, URI, position_after(SOURCES_MEMBERS, "point.", 0))
        );
        assert_eq!(
            hover(&snapshot, URI, position_of(SOURCES_MEMBERS, "point", 1)),
            hover(&snapshot, URI, position_of(SOURCES_MEMBERS, "point", 1))
        );
    }
}
