//! An anonymous class expression's heritage clauses are type syntax.
//!
//! `class_header_type_spans` reads a class/struct header off the flat token run
//! the parser produces (the declaration header). It used to take the first
//! `Ident`-kind token after `class`/`struct` as the declaration *name*; for an
//! anonymous class expression (`const C = class extends Box<Iface> { … }`)
//! that token is the `extends` keyword — heritage keywords are `Ident`-kind
//! contextual keywords — so the type-parameter check went looking at `Box` and
//! the clause searches never saw `extends`. The `<Iface>` group and the whole
//! `implements` clause stayed in the value namespace: a
//! `definition`/`references`/`rename` at the token answered nothing, and with a
//! same-named value in scope a rename of that value rewrote the type position.
//! The scan now derives "no name here" from the token stream, so the anonymous
//! header classifies exactly like a named one.
//!
//! The reference language service agrees on every shape pinned here: an
//! anonymous `extends Box<Iface>` / `implements A, B` header parses with zero
//! diagnostics, a definition at a heritage type token answers the interface
//! declaration, the token joins the interface's occurrence set, and a rename
//! from either side rewrites every type occurrence. Named declarations and
//! named class expressions keep the same answers. A heritage callee stays a
//! value occurrence while its type arguments are types, and a clause-less
//! keyword-shaped header or a member named like a heritage keyword keeps its
//! value classification. One residual parser limitation is pinned fail-closed:
//! an `implements`-only header is recorded as a class named `implements`, whose
//! name token is never navigable.

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::namespace::NamespaceIndex;
use arkts_lsp::analysis::scope::{ScopeKind, bind_parsed};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::analysis::symbol::{Namespace, SymbolKind};
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::rename;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::syntax::parse;
use arkts_lsp::text::TextPosition;
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;
use arkts_lsp_test_support::snapshot::snapshot_for;

const URI: &str = "file:///workspace/project/entry/src/main/ets/pages/Index.ets";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: arkts_lsp::project::SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "class-expression-heritage".to_string(),
    })
}

// ---------------------------------------------------------------- positions

fn location(source: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: URI.parse().expect("valid URI"),
        range: range_of(source, needle, occurrence),
    }
}

// ------------------------------------------------------------------ queries

fn definition_at(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Option<lsp_types::Location> {
    definition(snapshot, URI, position_of(source, needle, occurrence))
}

fn reference_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    let mut ranges: Vec<lsp_types::Range> =
        references(snapshot, URI, position_of(source, needle, occurrence), true)
            .into_iter()
            .map(|found| found.range)
            .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

/// The `(range, new_text)` edits a rename from the caret writes, ascending.
fn rename_edits(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<(lsp_types::Range, String)> {
    let edit = rename(
        snapshot,
        URI,
        position_of(source, needle, occurrence),
        "renamed",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    let mut edits: Vec<(lsp_types::Range, String)> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flat_map(|edits| {
            edits
                .into_iter()
                .map(|edit| (edit.range, edit.new_text))
                .collect::<Vec<_>>()
        })
        .collect();
    edits.sort_by_key(|(range, _)| (range.start.line, range.start.character));
    edits
}

/// The ranges a rename from the caret on `needle` rewrites, ascending.
fn rename_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    rename_edits(snapshot, source, needle, occurrence)
        .into_iter()
        .map(|(range, _)| range)
        .collect()
}

/// The namespace the index gives the `occurrence`-th `needle` token.
fn namespace_of(source: &str, needle: &str, occurrence: usize) -> Namespace {
    let index = NamespaceIndex::build(&parse(source).green);
    let offset = u32::try_from(offset_of(source, needle, occurrence)).expect("offset fits u32");
    index.namespace_at(TextPosition::from(offset))
}

/// The codes of this crate's own diagnostics for `source`, in report order.
fn diagnostic_codes(source: &str) -> Vec<String> {
    internal_diagnostics(&snapshot_for(project(), URI, source), URI)
        .into_iter()
        .map(|diagnostic| format!("{:?}", diagnostic.code))
        .collect()
}

// ---------------------------------------------------------------------------
// The defect: an anonymous class expression's heritage type syntax
// ---------------------------------------------------------------------------

/// `const C = class extends Box<Iface> { m() {} };` — the reference parses this
/// with zero diagnostics, resolves `Iface` to the interface declaration
/// (`getDefinitionAtPosition`), puts the heritage token in the interface's
/// occurrence set (`findReferences`: declaration + token) and rewrites it from
/// either side (`findRenameLocations`). Before the fix the whole `<…>` group was
/// value syntax because the header scan read `extends` as the expression's
/// name; the anonymous spelling is the idiomatic one, so the user-visible
/// damage was a rename of the interface that silently left the type argument
/// stale.
#[test]
fn an_anonymous_extends_type_argument_resolves_as_a_type() {
    let source = concat!(
        "class Box<T> { v!: T; }\n",
        "interface Iface { x: number; }\n",
        "const C = class extends Box<Iface> { m() {} };\n",
    );
    assert!(
        diagnostic_codes(source).is_empty(),
        "the reference parses this shape clean"
    );
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        namespace_of(source, "Iface", 1),
        Namespace::Type,
        "the type argument is type syntax"
    );
    assert_eq!(
        definition_at(&snapshot, source, "Iface", 1),
        Some(location(source, "Iface", 0)),
        "a definition at the token answers the interface"
    );
    assert_eq!(
        reference_ranges(&snapshot, source, "Iface", 1),
        vec![range_of(source, "Iface", 0), range_of(source, "Iface", 1)],
        "the token joins the interface's occurrence set"
    );
    let edits = vec![
        (range_of(source, "Iface", 0), "renamed".to_string()),
        (range_of(source, "Iface", 1), "renamed".to_string()),
    ];
    assert_eq!(
        rename_edits(&snapshot, source, "Iface", 1),
        edits,
        "a rename from the token rewrites the declaration and the token"
    );
    assert_eq!(
        rename_edits(&snapshot, source, "Iface", 0),
        edits,
        "and from the declaration it reaches the type argument"
    );
}

/// `const C = class implements A, B { … };` — legal and parse-clean in the
/// reference, an anonymous class expression whose `implements` clause resolves
/// each interface as a type. The clause used to be invisible to the header
/// scan: the parser records `implements` as the expression's name, and the scan
/// landed on the same token as the name.
#[test]
fn an_anonymous_implements_clause_resolves_as_a_type() {
    let single = concat!(
        "interface Iface { x: number; }\n",
        "const C = class implements Iface { m() {} };\n",
    );
    assert!(
        diagnostic_codes(single).is_empty(),
        "the reference parses this shape clean"
    );
    let single_snapshot = snapshot_for(project(), URI, single);
    assert_eq!(
        namespace_of(single, "Iface", 1),
        Namespace::Type,
        "the implemented interface is type syntax"
    );
    assert_eq!(
        definition_at(&single_snapshot, single, "Iface", 1),
        Some(location(single, "Iface", 0)),
        "a definition at the token answers the interface"
    );
    assert_eq!(
        rename_ranges(&single_snapshot, single, "Iface", 0),
        vec![range_of(single, "Iface", 0), range_of(single, "Iface", 1)],
        "renaming the interface rewrites its clause token"
    );

    let list = concat!(
        "interface A { a(): void; }\n",
        "interface B { b(): void; }\n",
        "const C = class implements A, B { a() {} b() {} };\n",
    );
    assert!(
        diagnostic_codes(list).is_empty(),
        "the reference parses this shape clean"
    );
    let list_snapshot = snapshot_for(project(), URI, list);
    for (needle, occurrence) in [("A", 1), ("B", 1)] {
        assert_eq!(
            namespace_of(list, needle, occurrence),
            Namespace::Type,
            "each interface of the clause is type syntax"
        );
        assert_eq!(
            definition_at(&list_snapshot, list, needle, occurrence),
            Some(location(list, needle, 0)),
            "a definition at the token answers that interface"
        );
    }
    assert_eq!(
        rename_ranges(&list_snapshot, list, "A", 0),
        vec![range_of(list, "A", 0), range_of(list, "A", 1)],
        "renaming an implemented interface rewrites its clause token"
    );
    assert_eq!(
        rename_ranges(&list_snapshot, list, "B", 0),
        vec![range_of(list, "B", 0), range_of(list, "B", 1)],
        "renaming either implemented interface rewrites its clause token"
    );
    // The keyword itself is not a name and not a type: it stays a plain value
    // occurrence (the reference refuses a rename of it, like any reserved word).
    assert_eq!(namespace_of(list, "implements", 0), Namespace::Value);
}

/// The heritage callee keeps its value classification in the anonymous
/// spelling, exactly as in the named one: the reference merges the `extends`
/// operand into the base constructor's occurrence set (`findReferences` at
/// `Base` = declaration + clause token) while the clause's *type arguments* are
/// types. Both clauses at once (`class extends Base<Iface> implements Iface`)
/// therefore put `Iface`'s three tokens in one type occurrence set.
#[test]
fn an_anonymous_heritage_callee_keeps_its_value_occurrence() {
    let plain = concat!(
        "class Base { b() {} }\n",
        "interface Iface { x: number; }\n",
        "const C = class extends Base implements Iface { m() {} };\n",
    );
    let plain_snapshot = snapshot_for(project(), URI, plain);
    assert_eq!(namespace_of(plain, "Base", 1), Namespace::Value);
    assert_eq!(namespace_of(plain, "Iface", 1), Namespace::Type);
    assert_eq!(
        reference_ranges(&plain_snapshot, plain, "Base", 1),
        vec![range_of(plain, "Base", 0), range_of(plain, "Base", 1)],
        "the callee joins the value declaration's occurrence set"
    );
    assert_eq!(
        reference_ranges(&plain_snapshot, plain, "Iface", 1),
        vec![range_of(plain, "Iface", 0), range_of(plain, "Iface", 1)],
        "the implemented interface joins its own occurrence set"
    );
    assert_eq!(
        rename_ranges(&plain_snapshot, plain, "Iface", 0),
        vec![range_of(plain, "Iface", 0), range_of(plain, "Iface", 1)],
        "renaming the interface rewrites the clause token"
    );

    let generic = concat!(
        "class Base<T> { v!: T; }\n",
        "interface Iface { x: number; }\n",
        "const C = class extends Base<Iface> implements Iface { m() {} };\n",
    );
    let generic_snapshot = snapshot_for(project(), URI, generic);
    assert_eq!(
        namespace_of(generic, "Base", 1),
        Namespace::Value,
        "the extends callee names the base constructor"
    );
    assert_eq!(
        reference_ranges(&generic_snapshot, generic, "Base", 1),
        vec![range_of(generic, "Base", 0), range_of(generic, "Base", 1)],
        "the callee joins the value declaration's occurrence set"
    );
    let all = vec![
        range_of(generic, "Iface", 0),
        range_of(generic, "Iface", 1),
        range_of(generic, "Iface", 2),
    ];
    for occurrence in 0..3 {
        assert_eq!(
            reference_ranges(&generic_snapshot, generic, "Iface", occurrence),
            all,
            "the type argument and the implements clause share the interface's set"
        );
        assert_eq!(
            rename_ranges(&generic_snapshot, generic, "Iface", occurrence),
            all,
            "a rename from any type occurrence rewrites all three"
        );
    }
}

/// The wrong-target half the defect caused: with `const Iface = 1` in scope the
/// heritage token used to bind the value, so renaming the const rewrote the
/// type position and renaming the interface left it. The reference renames the
/// const alone (the token belongs to the interface), and answers the interface
/// *and* the const for a definition at the token — both spaces — while this
/// crate answers the type declaration, the answer the rename discipline needs.
#[test]
fn a_same_named_value_does_not_capture_the_heritage_token() {
    let source = concat!(
        "class Box<T> { v!: T; }\n",
        "interface Iface { x: number; }\n",
        "const Iface = 1;\n",
        "const C = class extends Box<Iface> { m() {} };\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        namespace_of(source, "Iface", 2),
        Namespace::Type,
        "the heritage token is type syntax even with a same-named value"
    );
    assert_eq!(
        definition_at(&snapshot, source, "Iface", 2),
        Some(location(source, "Iface", 0)),
        "the caret reaches the interface, not the same-named const"
    );
    assert_eq!(
        rename_ranges(&snapshot, source, "Iface", 1),
        vec![range_of(source, "Iface", 1)],
        "renaming the const leaves the type argument alone"
    );
    assert_eq!(
        rename_ranges(&snapshot, source, "Iface", 2),
        vec![range_of(source, "Iface", 0), range_of(source, "Iface", 2)],
        "a caret on the token renames the interface and its type argument"
    );
    assert_eq!(
        rename_ranges(&snapshot, source, "Iface", 0),
        vec![range_of(source, "Iface", 0), range_of(source, "Iface", 2)],
        "renaming the interface rewrites the type argument"
    );
    // The value/type pair is **not** a duplicate: a `const` and an `interface`
    // of one name live in different declaration spaces and the reference
    // reports nothing for the pair (DevEco 26.0.0.821 probe of
    // `const Iface = 1; interface Iface { x: number }` through the committed
    // `tests/reference/types/type_oracle.js`: zero semantic diagnostics). The
    // module-scope check used to report TS 2300 here; it now merges, which is
    // what the rename answers above already assumed.
    assert!(
        diagnostic_codes(source).is_empty(),
        "the same-named value/interface pair merges: {:?}",
        diagnostic_codes(source)
    );
}

// ---------------------------------------------------------------------------
// The named shapes must not regress
// ---------------------------------------------------------------------------

/// The named controls, unchanged by the fix and agreeing with the reference: a
/// class declaration (`class Named extends Box<Iface> implements Iface`) and a
/// named class expression (`const C = class CNamed extends Box<Iface>`) both
/// resolve the type argument, and the interface owns every type occurrence of
/// both headers (reference `findRenameLocations`: declaration, type argument
/// and implements clause). The fix cannot mis-detect these names: the name
/// token is the first identifier after the keyword, and a header with a clause
/// never spells its name `extends`/`implements`.
#[test]
fn a_named_class_declaration_and_expression_resolve_the_same_way() {
    let source = concat!(
        "class Box<T> { v!: T; }\n",
        "interface Iface { x: number; }\n",
        "class Named extends Box<Iface> implements Iface { m() {} }\n",
        "const C = class CNamed extends Box<Iface> { m() {} };\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    for occurrence in 1..=3 {
        assert_eq!(
            definition_at(&snapshot, source, "Iface", occurrence),
            Some(location(source, "Iface", 0)),
            "occurrence #{occurrence} answers the interface"
        );
    }
    let all = vec![
        range_of(source, "Iface", 0),
        range_of(source, "Iface", 1),
        range_of(source, "Iface", 2),
        range_of(source, "Iface", 3),
    ];
    assert_eq!(
        reference_ranges(&snapshot, source, "Iface", 1),
        all,
        "the declaration owns every type occurrence of both headers"
    );
    assert_eq!(
        rename_ranges(&snapshot, source, "Iface", 1),
        all,
        "the declaration's rename covers both clauses"
    );
    assert_eq!(
        rename_ranges(&snapshot, source, "Iface", 3),
        all,
        "a rename from the named expression's type argument rewrites all four"
    );
}

/// `struct` headers take the same token path as `class` headers, and the
/// reference classifies them the same way (`StructDeclaration` with a heritage
/// clause; `getDefinitionAtPosition` at `Iface` answers the interface for both
/// `struct S extends Base<Iface>` and `struct T2 implements Iface`). This is
/// the crate half of that agreement.
#[test]
fn a_struct_heritage_classifies_like_a_class_heritage() {
    let source = concat!(
        "class Base { b() {} }\n",
        "interface Iface { x: number; }\n",
        "@Component\n",
        "struct S extends Base<Iface> { build() { } }\n",
        "@Component\n",
        "struct T2 implements Iface { build() { } }\n",
    );
    assert!(
        diagnostic_codes(source).is_empty(),
        "the fixture itself must be clean: {:?}",
        diagnostic_codes(source)
    );
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(namespace_of(source, "Base", 1), Namespace::Value);
    assert_eq!(namespace_of(source, "Iface", 1), Namespace::Type);
    assert_eq!(
        definition_at(&snapshot, source, "Iface", 1),
        Some(location(source, "Iface", 0))
    );
    assert_eq!(namespace_of(source, "Iface", 2), Namespace::Type);
    assert_eq!(
        definition_at(&snapshot, source, "Iface", 2),
        Some(location(source, "Iface", 0))
    );
}

/// The mis-detection guard for the shape that gave the header its name: a
/// clause-less `class implements {}` names the class `implements`, so the
/// header scan must open no type span there; and an identifier spelled like a
/// heritage keyword *after* the body brace is a member name, not a clause. A
/// trailing-trivia span or a member-name span would misclassify those tokens.
#[test]
fn a_clause_less_keyword_shaped_header_opens_no_type_span() {
    let clause_less = "const D = class implements {};\n";
    assert_eq!(
        namespace_of(clause_less, "implements", 0),
        Namespace::Value,
        "the keyword with no clause is a name, not type syntax"
    );
    assert_eq!(diagnostic_codes(clause_less), Vec::<String>::new());
    let clause_less_snapshot = snapshot_for(project(), URI, clause_less);
    assert_eq!(
        definition_at(&clause_less_snapshot, clause_less, "implements", 0),
        None,
        "the recorded name token is not navigable"
    );
    assert!(
        rename(
            &clause_less_snapshot,
            URI,
            position_of(clause_less, "implements", 0),
            "renamed"
        )
        .is_err(),
        "the reserved word is refused, not renamed"
    );

    let member = concat!(
        "class Base { b() {} }\n",
        "const C = class extends Base { implements() { return 1; } };\n",
        "class D { extends() { return 1; } }\n",
    );
    assert!(diagnostic_codes(member).is_empty());
    let member_snapshot = snapshot_for(project(), URI, member);
    assert_eq!(
        namespace_of(member, "implements", 0),
        Namespace::Value,
        "a member name after the body brace is not a clause"
    );
    assert_eq!(namespace_of(member, "extends", 0), Namespace::Value);
    assert_eq!(
        namespace_of(member, "Base", 1),
        Namespace::Value,
        "the extends callee of that header is still the base constructor"
    );
    assert_eq!(
        definition_at(&member_snapshot, member, "Base", 1),
        Some(location(member, "Base", 0))
    );
    assert_eq!(
        definition_at(&member_snapshot, member, "implements", 0),
        None,
        "a reserved-word member name is not navigable either"
    );

    // A clause-less header with an empty extends operand stays diagnostic-free
    // here; the reference reports TS 1097/1211 on that shape.
    assert_eq!(
        diagnostic_codes("const C = class extends {};\n"),
        Vec::<String>::new()
    );
}

// ---------------------------------------------------------------------------
// Comments, nesting and damaged headers
// ---------------------------------------------------------------------------

/// Comments between the keyword and the name, a decorated declaration, a nested
/// class expression and a stray-angle header all keep the answers the fix did
/// not touch.
#[test]
fn comments_nesting_and_damaged_headers_keep_their_answers() {
    let commented = concat!(
        "class Box<T> { v!: T; }\n",
        "interface Iface { x: number; }\n",
        "const C = class /*c*/ Named extends Box<Iface> { m() {} };\n",
        "class /*d*/ D extends Box<Iface> { m() {} }\n",
    );
    let commented_snapshot = snapshot_for(project(), URI, commented);
    assert_eq!(
        definition_at(&commented_snapshot, commented, "Iface", 1),
        Some(location(commented, "Iface", 0))
    );
    assert_eq!(
        definition_at(&commented_snapshot, commented, "Iface", 2),
        Some(location(commented, "Iface", 0))
    );

    let decorated = concat!(
        "function dec(v: number): ClassDecorator { return () => {}; }\n",
        "class Box<T> { v!: T; }\n",
        "interface Iface { x: number; }\n",
        "@dec\n",
        "class D extends Box<Iface> { m() {} }\n",
    );
    let decorated_snapshot = snapshot_for(project(), URI, decorated);
    assert_eq!(
        definition_at(&decorated_snapshot, decorated, "Iface", 1),
        Some(location(decorated, "Iface", 0))
    );

    let nested = concat!(
        "class Box<T> { v!: T; }\n",
        "interface Iface { x: number; }\n",
        "const C = class { m() { const D = class extends Box<Iface> {}; } };\n",
    );
    let nested_snapshot = snapshot_for(project(), URI, nested);
    assert_eq!(
        definition_at(&nested_snapshot, nested, "Iface", 1),
        Some(location(nested, "Iface", 0)),
        "a nested anonymous expression is classified like a top-level one"
    );

    // A stray-angle header keeps the flat-header fallback: no type span is
    // fabricated for the damaged clause.
    let stray = "class Base { b() {} }\nconst C = class < extends Base {};\n";
    assert_eq!(namespace_of(stray, "Base", 1), Namespace::Value);
    assert_eq!(diagnostic_codes(stray), Vec::<String>::new());

    // An object-literal member value is a structured expression now (issue
    // so its class expression's heritage is classified like any other
    // and the `Iface` reference resolves.
    let literal = concat!(
        "class Box<T> { v!: T; }\n",
        "interface Iface { x: number; }\n",
        "interface Holder { k: object; }\n",
        "const o: Holder = { k: class extends Box<Iface> {} };\n",
    );
    assert_eq!(diagnostic_codes(literal), Vec::<String>::new());
    let literal_snapshot = snapshot_for(project(), URI, literal);
    assert_eq!(
        definition_at(&literal_snapshot, literal, "Iface", 1),
        Some(location(literal, "Iface", 0)),
        "an object-literal member value is classified like any other expression"
    );
}

/// A heritage callee may be a namespace member: the reference resolves
/// `ns.Base` through its namespace and keeps the type argument beside it a
/// type. A regression that treated the whole heritage operand as type syntax
/// would misclassify the callee.
#[test]
fn a_namespace_member_heritage_callee_stays_a_value_occurrence() {
    let source = concat!(
        "namespace ns { export class Base { b() {} } }\n",
        "interface Iface { x: number; }\n",
        "const C = class extends ns.Base<Iface> { m() {} };\n",
    );
    assert!(
        diagnostic_codes(source).is_empty(),
        "the fixture must be clean: {:?}",
        diagnostic_codes(source)
    );
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        namespace_of(source, "Base", 1),
        Namespace::Value,
        "a namespace member callee is a value"
    );
    assert_eq!(
        definition_at(&snapshot, source, "Base", 1),
        Some(location(source, "Base", 0))
    );
    assert_eq!(namespace_of(source, "Iface", 1), Namespace::Type);
    assert_eq!(
        definition_at(&snapshot, source, "Iface", 1),
        Some(location(source, "Iface", 0))
    );
}

// ---------------------------------------------------------------------------
// Residuals
// ---------------------------------------------------------------------------

/// Current parser limitation, pinned fail-closed: `const C = class implements
/// A, B { … };` is recorded as a class named `implements` — the header-name
/// scan reads the contextual keyword as an identifier — while the reference
/// names the class `implements` too and reports TS 1213 on it. Navigation never
/// exposes the bogus name, so the mis-naming cannot answer a wrong symbol, and
/// the clause still classifies as type syntax.
#[test]
fn an_implements_only_header_records_the_keyword_as_its_name() {
    let source = concat!(
        "interface A { a(): void; }\n",
        "interface B { b(): void; }\n",
        "const C = class implements A, B { a() {} b() {} };\n",
    );
    let parsed = parse(source);
    let scope = bind_parsed(&parsed);
    let class_scope = scope
        .child_scopes
        .iter()
        .find(|scope| scope.kind == ScopeKind::Block)
        .expect("the class expression opens a block scope");
    assert_eq!(
        class_scope
            .symbols
            .iter()
            .map(|symbol| (symbol.name.as_str(), symbol.kind))
            .collect::<Vec<_>>(),
        [("implements", SymbolKind::Class)],
        "the anonymous header's recorded name is the keyword"
    );

    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(definition_at(&snapshot, source, "implements", 0), None);
    assert_eq!(namespace_of(source, "A", 1), Namespace::Type);
    assert_eq!(namespace_of(source, "B", 1), Namespace::Type);
}
