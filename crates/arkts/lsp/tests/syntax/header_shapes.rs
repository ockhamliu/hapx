//! The declaration header is not a body: header braces stay header tokens
//! and `const enum` is one enum declaration.
//!
//! A class/struct/interface header can carry braces as type syntax — a type
//! literal in a type-parameter constraint or default, or a type argument in a
//! heritage clause. The parser's header scan used to stop at the first
//! depth-zero `{`, so the type literal became the body: the declaration ended
//! early, the real body became a sibling block, and (for `struct`) the
//! missing `build` fired the ArkUI rules. taught the scan to respect a
//! *paired* `)`, but it was a hand-written table of `(` shapes and contained no
//! `{` row, which is exactly how this gap survived. The corpus below is
//! generated from the type-shape axis instead of listed by hand.
//!
//! The reference answers are from the committed driver
//! (`tests/reference/syntax/typescript_syntax_oracle.js`, DevEco 26.0.0.851,
//! ETS restricted parse). Every generated source was probed: each is a single
//! declaration (the corpus's expected item list) with the real body and zero
//! parse diagnostics.
//!
//! `const enum` is the modifier/declarator-name ambiguity in the same parser
//! family: the reference reads `const` as the enum's modifier in
//! both spellings, so `const\nenum E { A }` is the same single
//! `EnumDeclaration` as the same-line form.
//!
//! Run with `cargo test -p arkts-lsp --test header_shapes -- --nocapture`.

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::diagnostics::DiagnosticCode;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::error::SyntaxErrorKind;
use arkts_lsp::syntax::{Item, ItemKind, parse};
use arkts_lsp::text::{Document, TextRange};

const URI: &str = "file:///workspace/project/page.ets";

// --------------------------------------------------------------- expectations

/// One expected item, recursively. `text` and `body` are exact source spans:
/// finding them by substring keeps the corpus readable and still pins byte
/// positions, like the reference ranges the rows were probed from.
#[derive(Debug)]
struct ExpectedItem {
    kind: ItemKind,
    name: Option<String>,
    text: String,
    body: Option<String>,
    members: Vec<ExpectedItem>,
}

fn item(
    kind: ItemKind,
    name: Option<&str>,
    text: impl Into<String>,
    body: Option<&str>,
    members: Vec<ExpectedItem>,
) -> ExpectedItem {
    ExpectedItem {
        kind,
        name: name.map(str::to_string),
        text: text.into(),
        body: body.map(str::to_string),
        members,
    }
}

fn field(name: &str, text: &str) -> ExpectedItem {
    item(ItemKind::Field, Some(name), text, None, Vec::new())
}

fn method(name: &str, text: &str) -> ExpectedItem {
    item(ItemKind::Function, Some(name), text, Some("{}"), Vec::new())
}

fn enum_member(name: &str, text: &str) -> ExpectedItem {
    item(ItemKind::EnumMember, Some(name), text, None, Vec::new())
}

#[derive(Debug)]
struct Case {
    label: String,
    source: String,
    items: Vec<ExpectedItem>,
}

fn span(source: &str, text: &str) -> TextRange {
    let start = source
        .find(text)
        .unwrap_or_else(|| panic!("{text:?} is not in {source:?}"));
    let start = u32::try_from(start).expect("source offsets fit u32");
    let end = start + u32::try_from(text.len()).expect("text length fits u32");
    TextRange::new(start.into(), end.into())
}

fn assert_item(source: &str, actual: &Item, expected: &ExpectedItem, label: &str) {
    assert_eq!(actual.kind, expected.kind, "{label}: kind {actual:?}");
    assert_eq!(
        actual.name.as_deref(),
        expected.name.as_deref(),
        "{label}: name {actual:?}"
    );
    assert_eq!(actual.range, span(source, &expected.text), "{label}: range");
    assert_eq!(
        actual.body_range,
        expected.body.as_deref().map(|body| span(source, body)),
        "{label}: body {actual:?}"
    );
    assert_eq!(
        actual.members.len(),
        expected.members.len(),
        "{label}: {} members, {actual:?}",
        expected.members.len()
    );
    for (member, expected) in actual.members.iter().zip(&expected.members) {
        assert_item(source, member, expected, label);
    }
}

fn assert_case(case: &Case) {
    let output = parse(&case.source);
    assert_eq!(output.green.text(), case.source, "{}: lossless", case.label);
    assert!(
        output.errors.is_empty(),
        "{}: the reference is zero-diagnostic: {:?}",
        case.label,
        output.errors
    );
    assert_eq!(
        output.module.items.len(),
        case.items.len(),
        "{}: item count {:?}",
        case.label,
        output.module.items
    );
    for (actual, expected) in output.module.items.iter().zip(&case.items) {
        assert_item(&case.source, actual, expected, &case.label);
    }
}

// ------------------------------------------------------------------ generator

/// The header type forms from the issue's matrix. Each one is *type syntax*
/// that can contain braces, brackets or a `?`/`:` pair.
#[derive(Clone, Copy, Debug)]
enum TypeShape {
    Object,
    Function,
    Tuple,
    Array,
    Conditional,
}

impl TypeShape {
    const ALL: [TypeShape; 5] = [
        TypeShape::Object,
        TypeShape::Function,
        TypeShape::Tuple,
        TypeShape::Array,
        TypeShape::Conditional,
    ];

    fn text(self) -> &'static str {
        match self {
            TypeShape::Object => "{ x: number }",
            TypeShape::Function => "(x: number) => void",
            TypeShape::Tuple => "[number, string]",
            TypeShape::Array => "number[]",
            TypeShape::Conditional => "U extends V ? X : Y",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeclarationKind {
    Class,
    Struct,
    Interface,
}

impl DeclarationKind {
    fn keyword(self) -> &'static str {
        match self {
            DeclarationKind::Class => "class",
            DeclarationKind::Struct => "struct",
            DeclarationKind::Interface => "interface",
        }
    }

    fn name(self) -> &'static str {
        match self {
            DeclarationKind::Class => "A",
            DeclarationKind::Struct => "S",
            DeclarationKind::Interface => "I",
        }
    }

    fn item_kind(self) -> ItemKind {
        match self {
            DeclarationKind::Class => ItemKind::Class,
            DeclarationKind::Struct => ItemKind::Struct,
            DeclarationKind::Interface => ItemKind::Interface,
        }
    }

    /// The declaration's real member list. `T` is the type parameter the
    /// header declares, so the body is a genuine use of the header's name.
    fn body(self) -> (&'static str, Vec<ExpectedItem>) {
        match self {
            DeclarationKind::Class => ("{ y!: T }", vec![field("y", "y!: T")]),
            DeclarationKind::Struct => (
                "{ v!: T; build() {} }",
                // A struct member's span includes its `;`.
                vec![field("v", "v!: T;"), method("build", "build() {}")],
            ),
            DeclarationKind::Interface => ("{ y: T }", vec![field("y", "y: T")]),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum HeaderSlot {
    Constraint,
    Default,
    HeritageTypeArgument,
    ImplementsTypeArgument,
    DirectHeritage,
}

fn header_case(kind: DeclarationKind, shape: TypeShape, slot: HeaderSlot) -> Case {
    let (keyword, name) = (kind.keyword(), kind.name());
    let header = match slot {
        HeaderSlot::Constraint => format!("{keyword} {name}<T extends {}>", shape.text()),
        HeaderSlot::Default => format!("{keyword} {name}<T = {}>", shape.text()),
        HeaderSlot::HeritageTypeArgument => {
            format!("{keyword} {name} extends Base<{}>", shape.text())
        }
        HeaderSlot::ImplementsTypeArgument => {
            format!("{keyword} {name} implements Base<{}>", shape.text())
        }
        HeaderSlot::DirectHeritage => format!("interface {name} extends {}", shape.text()),
    };
    let (body, members) = kind.body();
    let source = format!("{header} {body}");
    Case {
        label: format!(
            "{keyword} header: {shape:?} in {slot:?} (\"{}\")",
            shape.text()
        ),
        source: source.clone(),
        items: vec![item(
            kind.item_kind(),
            Some(name),
            source,
            Some(body),
            members,
        )],
    }
}

/// `enum`/`namespace`/`module` have no type-parameter or heritage grammar, so
/// the reference splits `enum E<T …>` instead of keeping one declaration
/// (probed; see the module docs). The matrix cell for those kinds therefore
/// puts the type shape where the kind *can* hold it — a nested class in a
/// namespace/module body, or a sibling class after the enum — while the pinned
/// invariant stays the same: the first `{` is the body, and the shaped header
/// that follows never swallows it.
fn body_brace_case(kind: &str, shape: TypeShape) -> Case {
    let shaped_class = format!("class C<T extends {}> {{ y!: T }}", shape.text());
    let shaped_members = vec![field("y", "y!: T")];
    match kind {
        "enum" => {
            let enum_text = "enum E { A }";
            let source = format!("{enum_text}\n{shaped_class}");
            Case {
                label: format!("enum header is a body brace, then {shape:?} sibling"),
                source: source.clone(),
                items: vec![
                    item(
                        ItemKind::Enum,
                        Some("E"),
                        enum_text,
                        Some("{ A }"),
                        vec![enum_member("A", "A")],
                    ),
                    item(
                        ItemKind::Class,
                        Some("C"),
                        shaped_class,
                        Some("{ y!: T }"),
                        shaped_members,
                    ),
                ],
            }
        }
        "namespace" | "module" => {
            let (keyword, name) = if kind == "namespace" {
                ("namespace", "N")
            } else {
                ("module", "M")
            };
            let body = format!("{{ {shaped_class} }}");
            let source = format!("{keyword} {name} {body}");
            Case {
                label: format!("{kind} body holds a {shape:?}-shaped nested class"),
                source: source.clone(),
                items: vec![item(
                    ItemKind::Namespace,
                    Some(name),
                    source,
                    Some(body.as_str()),
                    vec![item(
                        ItemKind::Class,
                        Some("C"),
                        shaped_class,
                        Some("{ y!: T }"),
                        shaped_members,
                    )],
                )],
            }
        }
        other => panic!("unexpected body-brace kind {other}"),
    }
}

fn generated_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for shape in TypeShape::ALL {
        for kind in [
            DeclarationKind::Class,
            DeclarationKind::Struct,
            DeclarationKind::Interface,
        ] {
            for slot in [
                HeaderSlot::Constraint,
                HeaderSlot::Default,
                HeaderSlot::HeritageTypeArgument,
            ] {
                cases.push(header_case(kind, shape, slot));
            }
            if kind != DeclarationKind::Interface {
                cases.push(header_case(kind, shape, HeaderSlot::ImplementsTypeArgument));
            }
        }
        if matches!(shape, TypeShape::Object) {
            cases.push(header_case(
                DeclarationKind::Interface,
                shape,
                HeaderSlot::DirectHeritage,
            ));
        }
        for kind in ["enum", "namespace", "module"] {
            cases.push(body_brace_case(kind, shape));
        }
    }
    cases
}

// ------------------------------------------------------------------ test

/// generated type shape × declaration kind. Every row must be one
/// declaration whose body is the real member list; a header brace read as a
/// body fails the item count, the range and the member assertions together.
#[test]
fn header_type_literals_never_become_the_declaration_body() {
    let cases = generated_cases();
    assert!(
        cases.len() >= 60,
        "the matrix covers every kind: {} cases",
        cases.len()
    );
    for case in &cases {
        assert_case(case);
    }
}

/// A class expression takes the same header: its type arguments and defaults
/// are header tokens, and the first brace in *body* position is the body. The
/// expression is a `Const` declarator's attached `ClassExpression` item.
///
/// The matrix is 's type-shape axis (five shapes × constraint, default,
/// heritage type argument) plus the cell found missing: the
/// heritage slot's **direct object type literal**
/// (`class extends { x: number } { m() {} }`). The direct spelling is only
/// valid for a type literal — the other four shapes are heritage *type
/// arguments* — so that row is object-only; it still goes through the same
/// brace test as the declaration path, which is what the last test below
/// pins.
fn class_expression_case(header: &str, label: String) -> Case {
    let body = "{ m() {} }";
    let source = format!("const C = {header} {body}");
    let declarator = format!("C = {header} {body}");
    let expression = format!("{header} {body}");
    Case {
        label,
        source: source.clone(),
        items: vec![item(
            ItemKind::Const,
            Some("C"),
            source,
            None,
            vec![
                item(ItemKind::Const, Some("C"), declarator, None, Vec::new()),
                item(
                    ItemKind::ClassExpression,
                    None,
                    expression,
                    Some(body),
                    vec![method("m", "m() {}")],
                ),
            ],
        )],
    }
}

fn class_expression_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for shape in TypeShape::ALL {
        for header in [
            format!("class<T extends {}>", shape.text()),
            format!("class<T = {}>", shape.text()),
            format!("class extends Base<{}>", shape.text()),
        ] {
            let label = format!("class expression header with {shape:?} (\"{header}\")");
            cases.push(class_expression_case(&header, label));
        }
    }
    // The heritage cell left out: a direct object type literal.
    let direct = "class extends { x: number }";
    cases.push(class_expression_case(
        direct,
        format!("class expression direct heritage object literal (\"{direct}\")"),
    ));
    cases
}

/// The `ClassExpression` item a declarator's `Const` item attaches, if any.
fn find_class_expression(item: &Item) -> Option<&Item> {
    if item.kind == ItemKind::ClassExpression {
        return Some(item);
    }
    item.members.iter().find_map(find_class_expression)
}

#[test]
fn class_expression_header_type_arguments_keep_their_body() {
    let cases = class_expression_cases();
    assert_eq!(
        cases.len(),
        TypeShape::ALL.len() * 3 + 1,
        "five shapes × three slots, plus the direct heritage object literal"
    );
    for case in &cases {
        assert_case(case);
    }
}

/// Boundaries of the heritage brace test on the expression path: a nested
/// literal, a literal with a method member, an object literal inside a
/// heritage type argument, a parenthesised conditional heritage, an object
/// literal inside a heritage call and an empty literal. All are
/// reference-clean (`FirstStatement` over the whole source, zero parse
/// diagnostics, probed with the committed driver).
#[test]
fn class_expression_heritage_literals_keep_their_body() {
    for header in [
        "class extends { a: { b: 1 } }",
        "class extends { f(): void }",
        "class extends Base<{ a: 1 }>",
        "class extends (condition ? Base : Other)",
        "class extends mixin({ a: 1 })",
    ] {
        let case =
            class_expression_case(header, format!("class expression boundary (\"{header}\")"));
        assert_case(&case);
    }

    // The empty literal is the one row where the heritage brace group and the
    // body are both `{}`, so the expected-item helper's first-substring `span`
    // is ambiguous; pin the body on the last brace group directly.
    let source = "const C = class extends {} { m() {} }";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{source}: {:?}", output.errors);
    let expression = find_class_expression(&output.module.items[0])
        .unwrap_or_else(|| panic!("{source}: class expression"));
    let body_start = source.rfind("{ m() {} }").expect("the body group");
    assert_eq!(
        expression.body_range,
        Some(TextRange::new(
            (body_start as u32).into(),
            (source.len() as u32).into()
        )),
        "{source}: the body is the last brace group, not the empty heritage"
    );
    assert_eq!(
        expression.members.len(),
        1,
        "{source}: {:?}",
        expression.members
    );
    assert_eq!(expression.members[0].name.as_deref(), Some("m"), "{source}");
}

/// The unconditional shapes keep the body they always had: no heritage
/// (`class {…}`), a plain heritage (`extends Base`), a heritage call
/// (`extends mixin(Base)`) and the clause-less `class implements {}`, where
/// `implements` is the class's *name* and its `{}` is the body — the shared
/// brace test's header-start guard.
#[test]
fn class_expression_headers_without_type_shapes_keep_their_body() {
    for header in ["class", "class extends Base", "class extends mixin(Base)"] {
        let case = class_expression_case(
            header,
            format!("class expression regression (\"{header}\")"),
        );
        assert_case(&case);
    }

    let source = "const D = class implements {};";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    let expression = find_class_expression(&output.module.items[0])
        .unwrap_or_else(|| panic!("{source}: class expression"));
    assert_eq!(expression.name.as_deref(), Some("implements"));
    assert_eq!(expression.body_range, Some(span(source, "{}")));
    assert!(expression.members.is_empty(), "{:?}", expression.members);
}

/// A class expression with no body at all still fails closed: `body_range`
/// stays `None` and the existing missing-brace report fires once. (The
/// brace-only `class extends {}` recovery is pinned separately in
/// `class_expression_heritage.rs`; this test guards the no-brace shapes.)
#[test]
fn a_class_expression_without_a_body_does_not_fabricate_one() {
    for source in ["const C = class;", "const C = class extends Base;"] {
        let output = parse(source);
        assert_eq!(output.green.text(), source, "{source}: lossless");
        let expression = find_class_expression(&output.module.items[0])
            .unwrap_or_else(|| panic!("{source}: class expression"));
        assert_eq!(expression.body_range, None, "{source}: no fabricated body");
        assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
        assert_eq!(
            output.errors[0].kind,
            Some(SyntaxErrorKind::MissingBrace),
            "{source}: {:?}",
            output.errors
        );
    }
}

/// The criterion the fix exists for: the declaration path and the class
/// expression path must reach the **same conclusion** for the same header
/// shape — the header brace stays header syntax and the trailing brace is the
/// body. Both call `Parser::header_brace_starts_body`; this pins that the two
/// call sites (declaration scan at `self.cursor`, class-expression body pass
/// at `self.cursor + index`) agree.
#[test]
fn declaration_and_expression_paths_agree_on_header_braces() {
    let rows = [
        (
            "class A extends { x: number } { y!: number }",
            "const C = class extends { x: number } { m() {} }",
            "{ y!: number }",
            "{ m() {} }",
        ),
        (
            "class A extends Base<{ a: number }> { y!: number }",
            "const C = class extends Base<{ a: number }> { m() {} }",
            "{ y!: number }",
            "{ m() {} }",
        ),
        (
            "class A<T extends { x: number }> { y!: T }",
            "const C = class<T extends { x: number }> { m() {} }",
            "{ y!: T }",
            "{ m() {} }",
        ),
    ];
    for (declaration, expression, declaration_body, expression_body) in rows {
        let declaration_output = parse(declaration);
        assert!(
            declaration_output.errors.is_empty(),
            "{declaration}: {:?}",
            declaration_output.errors
        );
        assert_eq!(declaration_output.module.items.len(), 1, "{declaration}");
        assert_eq!(
            declaration_output.module.items[0].body_range,
            Some(span(declaration, declaration_body)),
            "{declaration}: declaration body"
        );

        let expression_output = parse(expression);
        assert!(
            expression_output.errors.is_empty(),
            "{expression}: {:?}",
            expression_output.errors
        );
        let class_expression = find_class_expression(&expression_output.module.items[0])
            .unwrap_or_else(|| panic!("{expression}: class expression"));
        assert_eq!(
            class_expression.body_range,
            Some(span(expression, expression_body)),
            "{expression}: expression body"
        );
    }
}

/// Boundaries of the same brace test: nested literal, method member, empty
/// literal, a default next to a constraint, and a conditional type whose
/// branches are both literals. All are reference-clean.
#[test]
fn nested_and_combined_header_braces_stay_in_the_header() {
    let rows = [
        (
            "class A<T extends { a: { b: number } }> { y!: T }",
            DeclarationKind::Class,
            "{ y!: T }",
            vec![field("y", "y!: T")],
        ),
        (
            "class A<T extends { f(): void }> { y!: T }",
            DeclarationKind::Class,
            "{ y!: T }",
            vec![field("y", "y!: T")],
        ),
        (
            "class A<T extends {}> { y!: T }",
            DeclarationKind::Class,
            "{ y!: T }",
            vec![field("y", "y!: T")],
        ),
        (
            "class A<T extends { x: number } = { x: 1 }> { y!: T }",
            DeclarationKind::Class,
            "{ y!: T }",
            vec![field("y", "y!: T")],
        ),
        (
            "class A<T extends U extends V ? { x: number } : { y: string }> { z!: T }",
            DeclarationKind::Class,
            "{ z!: T }",
            vec![field("z", "z!: T")],
        ),
        (
            "interface I<U extends Map<string, { x: number }>> { y: U }",
            DeclarationKind::Interface,
            "{ y: U }",
            vec![field("y", "y: U")],
        ),
    ];
    for (source, kind, body, members) in rows {
        let case = Case {
            label: source.to_string(),
            source: source.to_string(),
            items: vec![item(
                kind.item_kind(),
                Some(kind.name()),
                source,
                Some(body),
                members,
            )],
        };
        assert_case(&case);
    }
}

/// A header whose type literal ends the file still fails closed: the literal
/// is header syntax, so there is no body to take, and the existing EOF
/// missing-brace report fires once. (The reference anchors its TS 1005 on the
/// same byte; this layer's registered EOF report is `MissingBrace` — the
/// `class A`/`struct A` divergence pinned by `unit_syntax`.)
#[test]
fn a_header_type_literal_alone_is_not_a_body() {
    for (source, kind) in [
        ("class A<T extends { x: number }>", ItemKind::Class),
        ("struct S<T extends { x: number }>", ItemKind::Struct),
        ("interface I<T extends { x: number }>", ItemKind::Interface),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source, "lossless: {source}");
        assert_eq!(
            output.module.items.len(),
            1,
            "{source}: {:?}",
            output.errors
        );
        let declaration = &output.module.items[0];
        assert_eq!(declaration.kind, kind, "{source}");
        assert_eq!(declaration.body_range, None, "{source}: no fake body");
        assert_eq!(
            declaration.range,
            TextRange::new(0u32.into(), (source.len() as u32).into()),
            "{source}: the declaration covers the whole header"
        );
        assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
        assert_eq!(
            output.errors[0].kind,
            Some(SyntaxErrorKind::MissingBrace),
            "{source}: the registered EOF report"
        );
        let end = source.len() as u32;
        assert_eq!(
            output.errors[0].range,
            TextRange::new(end.into(), end.into()),
            "{source}: zero-width at end of file"
        );
    }
}

// ------------------------------------------------------------------ test

/// `const` is the enum's modifier in both spellings. The reference
/// table (committed driver) is one `EnumDeclaration` for every row, with the
/// `const` inside its span; the same-line and line-break forms are structurally
/// identical. A `const` declaration keeps the ordinary declarator path.
#[test]
fn const_enum_is_one_enum_declaration() {
    for (source, body, members) in [
        ("const enum E { A }", "{ A }", &["A"][..]),
        ("const\nenum E { A }", "{ A }", &["A"][..]),
        ("const enum E { A, B }", "{ A, B }", &["A", "B"][..]),
        ("const enum E {}", "{}", &[][..]),
        ("export const enum E { A }", "{ A }", &["A"][..]),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source, "lossless: {source}");
        assert!(
            output.errors.is_empty(),
            "{source}: the reference is zero-diagnostic: {:?}",
            output.errors
        );
        assert_eq!(output.module.items.len(), 1, "{source}: one declaration");
        let declaration = &output.module.items[0];
        assert_eq!(declaration.kind, ItemKind::Enum, "{source}");
        assert_eq!(declaration.name.as_deref(), Some("E"), "{source}");
        assert_eq!(
            declaration.range,
            TextRange::new(0u32.into(), (source.len() as u32).into()),
            "{source}: the span includes the modifier"
        );
        assert_eq!(
            declaration.body_range,
            Some(span(source, body)),
            "{source}: the real body"
        );
        assert_eq!(
            declaration.members.len(),
            members.len(),
            "{source}: {:?}",
            declaration.members
        );
        for (member, name) in declaration.members.iter().zip(members) {
            assert_eq!(member.kind, ItemKind::EnumMember, "{source}");
            assert_eq!(member.name.as_deref(), Some(*name), "{source}");
        }
    }

    // The issue's point: the line break does not change the structure.
    let same_line = parse("const enum E { A }");
    let line_break = parse("const\nenum E { A }");
    assert!(
        same_line.errors.is_empty() && line_break.errors.is_empty(),
        "{:?} / {:?}",
        same_line.errors,
        line_break.errors
    );
    assert_eq!(
        same_line.module.items, line_break.module.items,
        "`const enum` and `const\\nenum` are the same single declaration"
    );

    // Without `const`, the enum path is untouched.
    let plain = parse("enum E { A }");
    assert!(plain.errors.is_empty(), "{:?}", plain.errors);
    assert_eq!(plain.module.items.len(), 1);
    assert_eq!(plain.module.items[0].kind, ItemKind::Enum);
    assert_eq!(
        plain.module.items[0].body_range,
        Some(span("enum E { A }", "{ A }"))
    );
}

/// The `const`-enum route must not disturb the ordinary `const` declaration
/// path, the truncated forms, or the other variable keywords.
#[test]
fn const_declarations_and_other_keywords_are_unchanged() {
    for (source, name) in [("const x = 1;", "x"), ("const\nx = 1;", "x")] {
        let output = parse(source);
        assert!(output.errors.is_empty(), "{source}: {:?}", output.errors);
        assert_eq!(output.module.items.len(), 1, "{source}");
        let declaration = &output.module.items[0];
        assert_eq!(declaration.kind, ItemKind::Const, "{source}");
        assert_eq!(declaration.name.as_deref(), Some(name), "{source}");
        assert_eq!(
            declaration.range,
            TextRange::new(0u32.into(), (source.len() as u32).into()),
            "{source}"
        );
    }

    let bare = parse("const");
    assert!(bare.errors.is_empty(), "{:?}", bare.errors);
    assert_eq!(bare.module.items.len(), 1);
    assert_eq!(bare.module.items[0].kind, ItemKind::Const);
    assert_eq!(bare.module.items[0].name, None);
    assert_eq!(bare.module.items[0].body_range, None);

    // Truncated enum headers fail closed instead of fabricating a body; the
    // same-position dedupe keeps `const enum` at one report.
    let truncated = parse("const enum E");
    assert_eq!(truncated.module.items.len(), 1);
    assert_eq!(truncated.module.items[0].kind, ItemKind::Enum);
    assert_eq!(truncated.module.items[0].name.as_deref(), Some("E"));
    assert_eq!(truncated.module.items[0].body_range, None);
    assert_eq!(truncated.errors.len(), 1, "{:?}", truncated.errors);
    assert_eq!(
        truncated.errors[0].kind,
        Some(SyntaxErrorKind::MissingBrace)
    );

    let nameless = parse("const enum");
    assert_eq!(nameless.module.items.len(), 1);
    assert_eq!(nameless.module.items[0].kind, ItemKind::Enum);
    assert_eq!(nameless.module.items[0].name, None);
    assert_eq!(nameless.errors.len(), 1, "{:?}", nameless.errors);

    // `let`/`var` never modify an enum: the zero-declarator list ends at the
    // keyword and the enum stays a sibling.
    for source in ["let\nenum E { A }", "var\nenum E { A }"] {
        let output = parse(source);
        assert!(output.errors.is_empty(), "{source}: {:?}", output.errors);
        assert_eq!(
            output.module.items.len(),
            2,
            "{source}: {:?}",
            output.module.items
        );
        assert_eq!(output.module.items[1].kind, ItemKind::Enum, "{source}");
    }
}

// -------------------------------------------------------------- / pins

/// The red lines this change must not move: 's paired-`)` headers and
/// 's reserved-word/zero-declarator split. Each row is the expectation
/// already pinned by `unit_syntax`; running it here keeps the header-scan
/// change from being reviewed against a stale copy.
#[test]
fn header_scan_red_lines_from_724_and_739_are_unchanged() {
    let output = parse("class A<T extends (x: number) => void> { x!: T }");
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items.len(), 1);
    let declaration = &output.module.items[0];
    assert_eq!(declaration.kind, ItemKind::Class);
    assert_eq!(
        declaration.body_range,
        Some(span(
            "class A<T extends (x: number) => void> { x!: T }",
            "{ x!: T }"
        ))
    );
    assert_eq!(declaration.members.len(), 1);
    assert_eq!(declaration.members[0].name.as_deref(), Some("x"));

    let output = parse("class A extends mixin(Base) { m() {} }");
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items.len(), 1);
    assert_eq!(output.module.items[0].kind, ItemKind::Class);
    assert_eq!(
        output.module.items[0].body_range,
        Some(span("class A extends mixin(Base) { m() {} }", "{ m() {} }"))
    );

    // An unmatched `)` still ends the header: one TS 1005 on the `)`, and the
    // following braces stay a sibling Block.
    let output = parse("class A ) {}");
    let declaration = output
        .module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Class)
        .expect("class declaration");
    assert_eq!(declaration.range, span("class A ) {}", "class A"));
    assert_eq!(declaration.body_range, None);
    let block = output
        .module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Block)
        .expect("sibling block");
    assert_eq!(block.range, span("class A ) {}", "{}"));
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::LexTokenExpected)
    );
    assert_eq!(output.errors[0].range, span("class A ) {}", ")"));

    // `class`/`struct` inside a parameter list: the header ends at the `)`.
    for (source, kind, declaration_text) in [
        ("function f(a class) {}", ItemKind::Class, "class"),
        ("function f(a struct) {}", ItemKind::Struct, "struct"),
    ] {
        let output = parse(source);
        let declaration = output
            .module
            .items
            .iter()
            .find(|item| item.kind == kind)
            .unwrap_or_else(|| panic!("{source}: {kind:?}"));
        assert_eq!(
            declaration.range,
            span(source, declaration_text),
            "{source}"
        );
        assert_eq!(declaration.body_range, None, "{source}");
        assert_eq!(output.errors.len(), 2, "{source}: {:?}", output.errors);
        assert_eq!(
            output.errors[0].kind,
            Some(SyntaxErrorKind::LexCommaExpected),
            "{source}"
        );
        assert_eq!(
            output.errors[1].kind,
            Some(SyntaxErrorKind::LexTokenExpected),
            "{source}"
        );
    }

    // a reserved word after a line break ends the zero-declarator list.
    let output = parse("var\nfunction f() {}");
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items.len(), 2, "{:?}", output.module.items);
    assert_eq!(output.module.items[0].kind, ItemKind::Var);
    assert_eq!(
        output.module.items[0].range,
        span("var\nfunction f() {}", "var")
    );
    assert_eq!(output.module.items[1].kind, ItemKind::Function);

    // 's `f(a var\n) {}`: the var list stays zero-declarator, the `)` is
    // 1128 and `{}` remains a sibling Block.
    let source = "function f(a var\n) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 3, "{:?}", output.errors);
    assert_eq!(output.module.items[0].kind, ItemKind::Function);
    assert_eq!(output.module.items[1].kind, ItemKind::Var);
    assert_eq!(
        output.module.items[1].range,
        span(source, "var"),
        "the declaration ends at `var`"
    );
    assert!(output.module.items[1].members.is_empty());
    assert_eq!(output.module.items[2].kind, ItemKind::Block);
    assert_eq!(output.module.items[2].range, span(source, "{}"));
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::LexCommaExpected)
    );
    assert_eq!(output.errors[0].range, span(source, "var"));
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::DeclarationExpected)
    );
    assert_eq!(output.errors[1].range, span(source, ")"));
}

// -------------------------------------------------------------- ArkUI consequence

fn diagnostics_for(source: &str) -> Vec<arkts_lsp::analysis::diagnostics::Diagnostic> {
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "header-shapes".to_string(),
    });
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    host.open(Document::from_lsp(URI, "arkts", 1, source));
    internal_diagnostics(&host.snapshot(), URI)
}

fn arkui_codes(source: &str) -> Vec<DiagnosticCode> {
    diagnostics_for(source)
        .into_iter()
        .filter(|diagnostic| (7001..=7016).contains(&diagnostic.code.number()))
        .map(|diagnostic| diagnostic.code)
        .collect()
}

/// A legal `struct` whose constraint is an object type literal keeps its real
/// body, so `build` is a member and the header literal is not a member list.
/// Before the literal `{ x: number }` was the body: `build` disappeared
/// and `ArkUiStructMissingBuild` fired on a struct that has one.
///
/// The issue's probe also listed `ArkUiMainStructMissingDecorators` there. That
/// rule (7003) is decorator-only — it fires on **every** struct without
/// `@Component`/`@ComponentV2`/`@CustomDialog`, whatever its body parses as
/// (`analysis::check`'s comment and `tests/features/arkui.rs` pin it). It is
/// therefore not a parser consequence and stays for the undecorated spelling;
/// the fixed shape is checked twice: decorated (the whole ArkUI stage is
/// silent) and undecorated (the build report is gone, 7003 remains the normal
/// warning).
#[test]
fn struct_with_a_type_literal_constraint_keeps_build_and_arkui_quiet() {
    let body = "{ v!: T; build() {} }";
    let decorated = format!("@Component\nstruct S<T extends {{ x: number }}> {body}");
    assert_eq!(
        arkui_codes(&decorated),
        Vec::<DiagnosticCode>::new(),
        "a decorated struct with a type-literal constraint is ArkUI-clean"
    );
    assert_shape(&decorated, body);

    let undecorated = format!("struct S<T extends {{ x: number }}> {body}");
    let arkui = arkui_codes(&undecorated);
    assert!(
        !arkui.contains(&DiagnosticCode::ArkUiStructMissingBuild),
        "the header literal must not hide `build`: {arkui:?}"
    );
    assert!(
        arkui.contains(&DiagnosticCode::ArkUiMainStructMissingDecorators),
        "7003 is the decorator-only rule and is not a parser consequence: {arkui:?}"
    );
    assert_shape(&undecorated, body);
}

fn assert_shape(source: &str, body: &str) {
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items.len(), 1, "{:?}", output.module.items);
    let declaration = &output.module.items[0];
    assert_eq!(declaration.kind, ItemKind::Struct);
    assert_eq!(declaration.body_range, Some(span(source, body)));
    assert_eq!(
        declaration
            .members
            .iter()
            .map(|member| (member.kind, member.name.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            (ItemKind::Field, Some("v")),
            (ItemKind::Function, Some("build"))
        ]
    );
}

/// The generated corpus itself is checked for shape, so a later change cannot
/// silently drop a row from the product.
#[test]
fn the_generated_matrix_covers_every_shape_and_kind() {
    let cases = generated_cases();
    let shapes = TypeShape::ALL.len();
    assert_eq!(
        cases.len(),
        shapes * (3 * 3 + 2 + 3) + 1,
        "class/struct/interface × three slots, class/struct implements, \
         the three body-brace kinds, and the interface's object heritage"
    );
    let labels = cases
        .iter()
        .map(|case| case.label.as_str())
        .collect::<Vec<_>>();
    for shape in TypeShape::ALL {
        assert!(
            labels
                .iter()
                .any(|label| label.contains(&format!("{shape:?}"))),
            "shape {shape:?} is missing from the matrix"
        );
    }
    for keyword in [
        "class",
        "struct",
        "interface",
        "enum",
        "namespace",
        "module",
    ] {
        assert!(
            labels.iter().any(|label| label.contains(keyword)),
            "kind {keyword} is missing from the matrix"
        );
    }
}
