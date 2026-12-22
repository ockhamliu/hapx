use arkts_lsp::syntax::{GreenNode, ParseConfig, SyntaxKind, parse, parse_with_config};
use arkts_lsp_test_support::parsing::node_texts;

// divergence: same signature as arkts_lsp_test_support::parsing::assert_clean, but the body means something the shared one must not.
fn assert_clean(source: &str) -> GreenNode {
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    parsed.green
}

fn assert_contains_text(root: &GreenNode, kind: SyntaxKind, expected: &str) {
    let texts = node_texts(root, kind);
    assert!(
        texts.iter().any(|text| text == expected),
        "expected {kind:?} containing {expected:?}, got {texts:?}"
    );
}

fn assert_contains_text_prefix(root: &GreenNode, kind: SyntaxKind, expected: &str) {
    let texts = node_texts(root, kind);
    assert!(
        texts.iter().any(|text| text.starts_with(expected)),
        "expected {kind:?} starting with {expected:?}, got {texts:?}"
    );
}

fn assert_recovery_preserves_next_declaration(source: &str) {
    let parsed = parse(source);
    assert_eq!(
        parsed.green.text(),
        source,
        "the recovered CST must be lossless"
    );
    assert!(
        !parsed.errors.is_empty(),
        "expected an error for {source:?}"
    );
    assert!(
        parsed.green.contains_node(SyntaxKind::Error),
        "malformed type must have an explicit error node"
    );
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after")),
        "type recovery swallowed the following declaration: {source:?}"
    );
}

#[test]
fn type_references_support_qualified_and_nested_generic_types() {
    let tree = assert_clean(
        "type PageResult = Domain.Models.Page<Result<string, Failure>>;\n\
         type Cache = Map<string, Array<Domain.Entity>>;",
    );

    assert_contains_text(
        &tree,
        SyntaxKind::GenericType,
        "Domain.Models.Page<Result<string, Failure>>",
    );
    // The lexer intentionally keeps `>>` as one shift-capable token. Until the
    // event sink supports splitting one token across nested nodes, an inner
    // generic owns the adjacent outer `>` as well; its semantic prefix and the
    // enclosing generic's exact lossless text still establish the nesting.
    assert_contains_text_prefix(&tree, SyntaxKind::GenericType, "Result<string, Failure>");
    assert_contains_text_prefix(&tree, SyntaxKind::GenericType, "Array<Domain.Entity>");
    assert_contains_text(&tree, SyntaxKind::QualifiedType, "Domain.Models.Page");
    assert_contains_text(&tree, SyntaxKind::QualifiedType, "Domain.Entity");
    assert!(tree.contains_node(SyntaxKind::TypeReference));
}

#[test]
fn array_and_tuple_types_preserve_nested_shape() {
    let tree = assert_clean(
        "type Rows = Domain.Row[][];\n\
         type Entry = [string, number, Domain.Row[], [boolean, Error]];",
    );

    assert_contains_text(&tree, SyntaxKind::ArrayType, "Domain.Row[][]");
    assert_contains_text(&tree, SyntaxKind::ArrayType, "Domain.Row[]");
    assert_contains_text(
        &tree,
        SyntaxKind::TupleType,
        "[string, number, Domain.Row[], [boolean, Error]]",
    );
    assert_contains_text(&tree, SyntaxKind::TupleType, "[boolean, Error]");
}

#[test]
fn readonly_labeled_tuple_supports_optional_and_rest_elements() {
    let source = "type Result = readonly [status: number, message?: string, ...details: string[]];";
    let tree = assert_clean(source);

    assert_contains_text(
        &tree,
        SyntaxKind::TupleType,
        "[status: number, message?: string, ...details: string[]]",
    );
    assert_contains_text(&tree, SyntaxKind::ArrayType, "string[]");
    assert_contains_text(
        &tree,
        SyntaxKind::TypeOperator,
        "readonly [status: number, message?: string, ...details: string[]]",
    );
}

#[test]
fn declaration_type_parameters_retain_constraints_and_defaults() {
    let source = "function select<T extends Map<string, Array<number>>, U = T>(value: U): T { return value as T; }\ntype Result<T extends object = {}> = T | undefined;";
    let tree = assert_clean(source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeParameterList),
        [
            "<T extends Map<string, Array<number>>, U = T>",
            "<T extends object = {}>",
        ]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeParameter),
        [
            "T extends Map<string, Array<number>>",
            "U = T",
            "T extends object = {}",
        ]
    );
}

#[test]
fn malformed_type_parameter_list_recovers_before_parameters() {
    let source =
        "function broken<T extends string(value: T): T { return value; }\nconst after = 1;";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(!parsed.errors.is_empty());
    assert!(parsed.green.contains_node(SyntaxKind::TypeParameterList));
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after"))
    );
}

#[test]
fn conditional_mapped_and_import_types_have_distinct_nodes() {
    let source = "type Unwrap<T> = T extends Promise<infer Value> ? Value : T;\ntype ReadonlyShape<T> = { readonly [Key in keyof T]?: T[Key] };\ntype External = import('./model').Domain.Value;";
    let tree = assert_clean(source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalType),
        ["T extends Promise<infer Value> ? Value : T"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::MappedType),
        ["{ readonly [Key in keyof T]?: T[Key] }"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::MappedTypeParameter),
        ["[Key in keyof T]"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::MappedTypeValue), ["T[Key]"]);
    assert_eq!(
        node_texts(&tree, SyntaxKind::ImportType),
        ["import('./model').Domain.Value"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::InferType), ["infer Value"]);
}

#[test]
fn infer_type_constraints_do_not_steal_the_outer_conditional() {
    let source = "type TextValue<T> = T extends Promise<infer Value extends string | number> ? Value : never;";
    let tree = assert_clean(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::InferType),
        ["infer Value extends string | number"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::ConditionalType).len(), 1);
    assert_contains_text(&tree, SyntaxKind::UnionType, "string | number");
}

#[test]
fn mapped_type_modifiers_and_key_remapping_are_supported() {
    let source = "type Mutable<T> = { -readonly [Key in keyof T]-?: T[Key] };\ntype Remapped<T> = { [Key in keyof T as Key]: T[Key] };";
    let tree = assert_clean(source);
    assert_eq!(node_texts(&tree, SyntaxKind::MappedType).len(), 2);
    assert_eq!(node_texts(&tree, SyntaxKind::MappedTypeParameter).len(), 2);
    assert_eq!(node_texts(&tree, SyntaxKind::MappedTypeValue).len(), 2);
}

#[test]
fn javascript_mode_reports_type_syntax_without_losing_structure() {
    let source = "const value: Domain.Model<string> = input;\ntype Name = string;";
    let parsed = parse_with_config(source, ParseConfig::javascript());
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.len() >= 2, "{:?}", parsed.errors);
    assert!(parsed.green.contains_node(SyntaxKind::TypeAnnotation));
    assert!(parsed.green.contains_node(SyntaxKind::GenericType));
}

#[test]
fn intersections_bind_more_tightly_than_unions() {
    let tree = assert_clean("type Combined = Base | Left & Right | Fallback;");

    let unions = node_texts(&tree, SyntaxKind::UnionType);
    assert_eq!(
        unions.first().map(String::as_str),
        Some("Base | Left & Right | Fallback")
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::IntersectionType),
        ["Left & Right"]
    );
}

#[test]
fn function_types_parse_parameters_optional_rest_and_return_type() {
    let tree = assert_clean(
        "type Mapper = (input: Source, count?: number, ...flags: boolean[]) => Result<T>;",
    );

    assert_contains_text(
        &tree,
        SyntaxKind::FunctionType,
        "(input: Source, count?: number, ...flags: boolean[]) => Result<T>",
    );
    assert_contains_text(&tree, SyntaxKind::TypeAnnotation, ": Source");
    assert_contains_text(&tree, SyntaxKind::TypeAnnotation, ": number");
    assert_contains_text(&tree, SyntaxKind::TypeAnnotation, ": boolean[]");
    assert_contains_text(&tree, SyntaxKind::ArrayType, "boolean[]");
    assert_contains_text(&tree, SyntaxKind::GenericType, "Result<T>");
}

#[test]
fn function_return_types_support_type_predicates_and_assertion_signatures() {
    let source = "function isText(value: unknown): value is string { return true; }\n\
                  function assertValue<T>(value: unknown): asserts value is T {}";
    let tree = assert_clean(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeAnnotation),
        [
            ": unknown",
            ": value is string",
            ": unknown",
            ": asserts value is T",
        ]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::TypePredicate),
        ["value is string", "asserts value is T"]
    );
}

#[test]
fn constructor_types_support_concrete_and_abstract_new_signatures() {
    let source = "type Factory<T> = new (...args: unknown[]) => T;\n\
                  type AbstractFactory<T> = abstract new (...args: unknown[]) => T;";
    let parsed = parse_with_config(source, ParseConfig::typescript());

    assert_eq!(parsed.green.text(), source, "the CST must remain lossless");
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ConstructorType),
        [
            "new (...args: unknown[]) => T",
            "abstract new (...args: unknown[]) => T",
        ]
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::ArrayType),
        ["unknown[]", "unknown[]"]
    );
}

#[test]
fn this_types_compose_with_intersections_and_indexed_access() {
    let source = "type Fluent = this & { readonly current: this['value'] };\n\
                  type Projected = (this & State)['value'];";
    let tree = assert_clean(source);

    assert_contains_text(
        &tree,
        SyntaxKind::IntersectionType,
        "this & { readonly current: this['value'] }",
    );
    assert_contains_text(&tree, SyntaxKind::IndexedAccessType, "this['value']");
    assert_contains_text(
        &tree,
        SyntaxKind::IndexedAccessType,
        "(this & State)['value']",
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ThisType),
        ["this", "this", "this"]
    );
}

#[test]
fn declaration_type_annotations_share_the_type_grammar() {
    let source = "class Store {\n  current: Domain.Model<string>;\n}\n\
                  function select(value: Domain.Model<string>, fallback?: Error): Domain.Model<string> {}";
    let tree = assert_clean(source);

    assert_eq!(node_texts(&tree, SyntaxKind::TypeAnnotation).len(), 4);
    assert_eq!(
        node_texts(&tree, SyntaxKind::GenericType),
        [
            "Domain.Model<string>",
            "Domain.Model<string>",
            "Domain.Model<string>"
        ]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::QualifiedType),
        ["Domain.Model", "Domain.Model", "Domain.Model"]
    );
}

#[test]
fn parenthesized_literal_operator_and_indexed_access_types_are_composable() {
    let tree = assert_clean(
        "type Key = keyof Domain.Model;\n\
         type Value = Domain.Model[Key];\n\
         type Choice = ('ready' | 'waiting')[];\n\
         type Shape = { value: string; count?: number };",
    );

    assert_contains_text(&tree, SyntaxKind::TypeOperator, "keyof Domain.Model");
    assert_contains_text(&tree, SyntaxKind::IndexedAccessType, "Domain.Model[Key]");
    assert_contains_text(
        &tree,
        SyntaxKind::ParenthesizedType,
        "('ready' | 'waiting')",
    );
    assert_contains_text(&tree, SyntaxKind::LiteralType, "'ready'");
    assert_contains_text(&tree, SyntaxKind::LiteralType, "'waiting'");
    assert_contains_text(
        &tree,
        SyntaxKind::TypeLiteral,
        "{ value: string; count?: number }",
    );
}

#[test]
fn type_literal_property_signatures_support_readonly_optional_and_separators() {
    let source =
        "type Model = { readonly id: number; name?: string, active: boolean\nlabel: string };";
    let tree = assert_clean(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::TypePropertySignature),
        [
            "readonly id: number",
            "name?: string",
            "active: boolean",
            "label: string",
        ]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::TypeAnnotation).len(), 4);
}

/// Every type-literal position the grammar has, each holding one
/// `readonly`-led member. The member has to read the same way everywhere:
/// `readonly` is the modifier and `id` the name.
#[test]
fn readonly_leading_type_literal_members_are_modifiers_in_every_context() {
    let source = "\
type Alias = { readonly id: number };\n\
const annotated: { readonly id: number } = { id: 1 };\n\
function take(input: { readonly id: number }): { readonly id: number } { return input; }\n\
const asserted = { id: 1 } as { readonly id: number };\n\
const tuple: [{ readonly id: number }] = [{ id: 1 }];\n\
const generic: Array<{ readonly id: number }> = [{ id: 1 }];";
    let tree = assert_clean(source);

    // The alias, the annotation, the parameter, the return type, the `as`
    // type, the tuple element and the generic argument all keep `readonly id`
    // as one property signature.
    let signatures = node_texts(&tree, SyntaxKind::TypePropertySignature);
    assert_eq!(signatures.len(), 7, "{signatures:?}");
    assert!(
        signatures.iter().all(|text| text == "readonly id: number"),
        "{signatures:?}"
    );
}

/// The counterpart: a member genuinely *named* `readonly` keeps its name. The
/// parser's lookahead keeps the keyword out of the modifier position before
/// `:`, `?` and `(`, in every type-literal context.
#[test]
fn readonly_named_members_keep_their_name_in_every_context() {
    let property = "{ readonly: number }";
    let optional = "{ readonly?: number }";
    let method = "{ readonly(): void }";
    let source = format!(
        "\
type Alias = {property};\n\
const annotated: {property} = {{ readonly: 1 }};\n\
function take(input: {optional}): {method} {{ return input; }}\n\
const asserted = {{ readonly: 1 }} as {property};\n\
const tuple: [{optional}] = [{{}}];\n\
const generic: Array<{method}> = [];"
    );
    let tree = assert_clean(&source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::TypePropertySignature),
        [
            "readonly: number",
            "readonly: number",
            "readonly?: number",
            "readonly: number",
            "readonly?: number",
        ]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeMethodSignature),
        ["readonly(): void", "readonly(): void"]
    );
}

#[test]
fn type_literal_method_signatures_support_optional_and_generic_methods() {
    let source = "type Service = { start(): void; stop?(reason?: string): boolean; map<T extends Input, U = T>(value: T): Result<U> };";
    let tree = assert_clean(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeMethodSignature),
        [
            "start(): void",
            "stop?(reason?: string): boolean",
            "map<T extends Input, U = T>(value: T): Result<U>",
        ]
    );
    assert_contains_text(
        &tree,
        SyntaxKind::TypeParameterList,
        "<T extends Input, U = T>",
    );
    assert_contains_text(&tree, SyntaxKind::GenericType, "Result<U>");
}

#[test]
fn type_literal_call_and_construct_signatures_support_generics() {
    let source = "type Factory = { <T extends Input>(value: T): Result<T>; new <T = Default>(value?: T): Box<T> };";
    let tree = assert_clean(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeCallSignature),
        ["<T extends Input>(value: T): Result<T>"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeConstructSignature),
        ["new <T = Default>(value?: T): Box<T>"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::TypeParameterList).len(), 2);
    assert_contains_text(&tree, SyntaxKind::GenericType, "Result<T>");
    assert_contains_text(&tree, SyntaxKind::GenericType, "Box<T>");
}

#[test]
fn type_literal_index_signatures_support_readonly_and_generic_value_types() {
    let source = "type Lookup<T> = { readonly [key: string]: T; [index: number]: Result<T> };";
    let tree = assert_clean(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeIndexSignature),
        ["readonly [key: string]: T", "[index: number]: Result<T>",]
    );
    assert_contains_text(&tree, SyntaxKind::GenericType, "Result<T>");
}

#[test]
fn type_literal_computed_members_and_accessors_are_structural() {
    let source = "type Collection<T> = { readonly [Symbol.iterator](): Iterator<T>; ['value']?: T; get size(): number; set size(value: number) };";
    let tree = assert_clean(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeMethodSignature),
        ["readonly [Symbol.iterator](): Iterator<T>"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::TypePropertySignature),
        ["['value']?: T"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeAccessorSignature),
        ["get size(): number", "set size(value: number)"]
    );
}

#[test]
fn malformed_type_literal_member_recovers_at_the_next_member_and_declaration() {
    let source = "type Broken = { broken(: string; valid?: number };\nconst after = ready;";
    let parsed = parse(source);

    assert_eq!(
        parsed.green.text(),
        source,
        "the recovered CST must be lossless"
    );
    assert!(
        !parsed.errors.is_empty(),
        "the malformed method must be diagnosed"
    );
    assert!(
        parsed.green.contains_node(SyntaxKind::Error),
        "the malformed member must have an explicit error node"
    );
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::TypePropertySignature),
        ["valid?: number"],
        "member recovery swallowed the following property"
    );
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after")),
        "member recovery swallowed the following declaration"
    );
}

#[test]
fn generic_type_missing_close_recovers_before_following_declaration() {
    assert_recovery_preserves_next_declaration(
        "type Broken = Result<string;\nconst after = ready;",
    );
}

#[test]
fn tuple_type_missing_close_recovers_before_following_declaration() {
    assert_recovery_preserves_next_declaration(
        "type Broken = [string, number;\nconst after = ready;",
    );
}

#[test]
fn function_type_missing_return_recovers_before_following_declaration() {
    assert_recovery_preserves_next_declaration(
        "type Broken = (value: string) =>;\nconst after = ready;",
    );
}

#[test]
fn type_predicate_missing_target_recovers_before_following_declaration() {
    assert_recovery_preserves_next_declaration(
        "type Guard = (value: unknown) => value is;\nconst after = ready;",
    );
}

#[test]
fn constructor_type_missing_return_recovers_before_following_declaration() {
    assert_recovery_preserves_next_declaration(
        "type Broken = new (...args: unknown[]) =>;\nconst after = ready;",
    );
}

#[test]
fn union_type_missing_rhs_recovers_before_following_declaration() {
    assert_recovery_preserves_next_declaration("type Broken = Left |;\nconst after = ready;");
}

/// Negative numeric literal types (gap plan §9.17 leftover): DevEco parses a
/// `-` followed by a numeric literal into a `LiteralType` in every type
/// position (probes: `let x: -1;`, `let x: -1 = -1;`, `type T = -1;`,
/// `let x: Array<-1>;`, `let x: Foo<-1>;`, `let x: -1 | 1;`, `let x: - 1;`,
/// `let x: -1.5;`, `let x: -1n;`, `let x: -0x10;`,
/// `function f(a: -1): -1 { return -1; }`, `interface I { x: -1 }`,
/// `let x: -1[];`, `let x: (-1);`, `let x = 1 as -1;`,
/// `let x: Map<string, -1>;` all parse with zero diagnostics). Rust used to
/// report TS 1110 "Type expected." on the `-`.
#[test]
fn negative_numeric_literal_types_parse_as_literal_types() {
    for (source, literal) in [
        ("let x: -1;", "-1"),
        ("type T = -1;", "-1"),
        ("let x: Array<-1>;", "-1"),
        ("let x: Foo<-1>;", "-1"),
        ("let x: -1 | 1;", "-1"),
        ("let x: - 1;", "- 1"),
        ("let x: -1.5;", "-1.5"),
        ("let x: -1n;", "-1n"),
        ("let x: -0x10;", "-0x10"),
        ("interface I { x: -1 }", "-1"),
        ("type T = (-1);", "-1"),
        ("let x: Map<string, -1>;", "-1"),
    ] {
        let tree = assert_clean(source);
        assert!(
            node_texts(&tree, SyntaxKind::LiteralType).contains(&literal.to_string()),
            "{source}: {:?}",
            node_texts(&tree, SyntaxKind::LiteralType)
        );
    }

    // The initializer and the return expression stay prefix-unary
    // expressions, not literal types.
    let source = "let x: -1 = -1;";
    let tree = assert_clean(source);
    assert_eq!(node_texts(&tree, SyntaxKind::LiteralType), ["-1"]);
    assert_eq!(node_texts(&tree, SyntaxKind::PrefixUnaryExpression), ["-1"]);

    let source = "function f(a: -1): -1 { return -1; }";
    let tree = assert_clean(source);
    assert_eq!(node_texts(&tree, SyntaxKind::LiteralType), ["-1", "-1"]);
    assert_eq!(node_texts(&tree, SyntaxKind::PrefixUnaryExpression), ["-1"]);

    let source = "let x = 1 as -1;";
    let tree = assert_clean(source);
    assert_eq!(node_texts(&tree, SyntaxKind::LiteralType), ["-1"]);
}

/// Only numeric literals may follow the `-`: every other operand keeps TS 1110
/// "Type expected." anchored on the `-` (probes `let x: +1;`,
/// `let x: -"a";`, `let x: -true;`, `let x: -null;`), and the rest of the
/// line stays outside the annotation.
#[test]
fn non_numeric_minus_in_type_position_keeps_ts_1110() {
    for (source, anchor) in [
        ("let x: +1;", "+"),
        ("let x: -\"a\";", "-"),
        ("let x: -true;", "-"),
        ("let x: -null;", "-"),
    ] {
        let parsed = parse(source);
        assert_eq!(parsed.errors.len(), 1, "{source}: {:?}", parsed.errors);
        assert_eq!(
            parsed.errors[0].kind,
            Some(arkts_lsp::syntax::error::SyntaxErrorKind::TypeExpected),
            "{source}"
        );
        assert_eq!(parsed.errors[0].message, "Type expected.", "{source}");
        let text = &source[usize::from(parsed.errors[0].range.start())
            ..usize::from(parsed.errors[0].range.end())];
        assert_eq!(text, anchor, "{source}");
    }
}

/// Documented exclusion for the non-numeric operand shapes of the same
/// lookahead. DevEco probes `let x: - -1;`, `let x: -(1);`, `let x: -x;` and
/// `let x: +1;`: one TS 1110 "Type expected." anchored on the `-`/`+`, and the
/// reference then *ends* the variable declaration at the annotation, so the
/// remainder (`-1;`, `(1);`, `x;`, `1;`) is re-parsed as a sibling statement
/// (probe `let x: +1;` is a `VariableStatement` spanning `0..6` plus an
/// `ExpressionStatement` from `7`). This parser reports the same TS 1110 at
/// the same offset but keeps the remainder inside the declaration item, so the
/// statement split is not reproduced. That is pre-existing (identical at the
/// baseline for `let x: +1;`, which the negative-literal slice does not touch)
/// and belongs to the abandoned-expression recovery, not the type grammar.
#[test]
fn failed_type_annotation_keeps_the_declaration_span_honest() {
    for (source, anchor) in [
        ("let x: - -1;", "-"),
        ("let x: -(1);", "-"),
        ("let x: -x;", "-"),
        ("let x: +1;", "+"),
    ] {
        let parsed = parse(source);
        assert_eq!(parsed.errors.len(), 1, "{source}: {:?}", parsed.errors);
        assert_eq!(
            parsed.errors[0].kind,
            Some(arkts_lsp::syntax::error::SyntaxErrorKind::TypeExpected),
            "{source}"
        );
        assert_eq!(parsed.errors[0].message, "Type expected.", "{source}");
        let text = &source[usize::from(parsed.errors[0].range.start())
            ..usize::from(parsed.errors[0].range.end())];
        assert_eq!(text, anchor, "{source}");
        // Honest current behaviour: the declaration keeps the whole line.
        assert_eq!(
            parsed.module.items.len(),
            1,
            "{source}: {:?}",
            parsed.module
        );
        assert_eq!(
            u32::from(parsed.module.items[0].range.end()),
            u32::try_from(source.len()).expect("source length fits u32")
        );
    }
}

// ------------------------------------------- where a type alias is a statement

/// A `type` alias is a **statement** form: it parses where a statement list
/// parses declarations (module, namespace, block body) and nowhere else.
///
/// Reference evidence (DevEco 26.0.0.821, customized TypeScript
/// `4.9.5-h1.AllScenario.devcostudio.r578`, ETS, parse-only through
/// `tests/reference/syntax/typescript_syntax_oracle.js`): `type A = string;`, `namespace
/// N { type A = string; }` and `function f() { type A = string; }` are
/// `TypeAliasDeclaration`s with zero diagnostics. A class/struct/interface body
/// has no type aliases, so the same spelling there is member-start junk
/// (`class A { type Alias = string }` reports TS 1068 on `type` plus a stray
/// `}`), and a *member named* `type` is an ordinary member (`members.rs`).
/// This test owns the statement half: every context that really holds an alias
/// still produces the `TypeAliasDeclaration` node, and the alias body is not
/// disturbed by the member rule.
#[test]
fn type_aliases_parse_in_every_statement_context() {
    for source in [
        "type A = string;",
        "type A = { type: string };",
        "export type A = Array<number>;",
        "declare type A = keyof B;",
        "namespace N { type A = string; }",
        "namespace N { export type A = string; }",
        "module M { type A = string; }",
        "function f() { type A = string; }",
        "function f() { type A = string; return 1; }",
        "if (a) { type A = string; }",
        "for (;;) { type A = string; break; }",
    ] {
        let tree = assert_clean(source);
        let aliases = node_texts(&tree, SyntaxKind::TypeAliasDeclaration);
        assert!(
            aliases.iter().any(|text| text.contains("type A =")),
            "{source}: expected a TypeAliasDeclaration naming A, got {aliases:?}"
        );
        // The alias is a first-class item of its list, never a statement
        // fragment: its own module/namespace/block records it by name.
        assert!(
            tree.contains_node(SyntaxKind::TypeAliasDeclaration),
            "{source}"
        );
    }

    // The alias body keeps a *member* named `type`: the two rules do not
    // interfere in either direction.
    let tree = assert_clean("type A = { type: string; other: number };");
    assert_contains_text_prefix(
        &tree,
        SyntaxKind::TypeAliasDeclaration,
        "type A = { type: string; other: number }",
    );

    // A recovered alias does not swallow its sibling declaration.
    let parsed = parse("type = string;\nconst after = 1;\n");
    assert_eq!(parsed.green.text(), "type = string;\nconst after = 1;\n");
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after")),
        "the following declaration survives: {:?}",
        parsed
            .module
            .items
            .iter()
            .map(|item| (item.kind, item.name.clone()))
            .collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------------------------
// Declaration-heavy cases
// ---------------------------------------------------------------------------
//
// These declarations are the generic/indexed/mapped/conditional shapes that
// occur in HarmonyOS `.d.ts` inputs (callback interfaces, `keyof` constraints,
// mapped option bags and `infer` unwrapping). HAPX must keep the declaration
// forms losslessly rather than approximating them as type literals or arrays.
//
// Coverage: the two `sdk_declaration_*` / `malformed_sdk_conditional_*`
// tests below.

#[test]
fn sdk_declaration_heavy_generic_indexed_mapped_and_conditional_forms_parse_losslessly() {
    let source = "\
export interface Resource<T = void> {
  (value: T): void;
  readonly id: number;
}
export type Keys<T> = keyof T;
export type ValueAt<T, K extends keyof T> = T[K];
export type Copy<T> = { readonly [K in keyof T]?: T[K] };
export type Unwrap<T> = T extends Promise<infer Value> ? Value : T;
export type ReturnOf<T> = T extends (...args: never[]) => infer Result ? Result : never;
export declare function map<T, U>(value: T, transform: (input: T) => U): U;
export declare function pick<T, K extends keyof T>(value: T, key: K): T[K];
";
    let tree = assert_clean(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeAliasDeclaration).len(),
        5,
        "the five declaration aliases are distinct statements"
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalType),
        [
            "T extends Promise<infer Value> ? Value : T",
            "T extends (...args: never[]) => infer Result ? Result : never",
        ]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::MappedType),
        ["{ readonly [K in keyof T]?: T[K] }"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::MappedTypeParameter),
        ["[K in keyof T]"]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::MappedTypeValue), ["T[K]"]);
    assert_eq!(
        node_texts(&tree, SyntaxKind::IndexedAccessType),
        ["T[K]", "T[K]", "T[K]"],
        "the alias RHS, the mapped value and the generic function return are indexed accesses"
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::InferType),
        ["infer Value", "infer Result"]
    );
    assert_contains_text(&tree, SyntaxKind::TypeOperator, "keyof T");
    assert_contains_text(&tree, SyntaxKind::GenericType, "Promise<infer Value>");
    assert_contains_text_prefix(
        &tree,
        SyntaxKind::InterfaceDeclaration,
        "export interface Resource<T = void>",
    );
}

#[test]
fn malformed_sdk_conditional_declaration_recovers_before_the_next_export() {
    // The missing false branch must be reported, and the parser must keep the
    // next export as a top-level declaration rather than swallowing it into
    // the conditional's recovered body.
    assert_recovery_preserves_next_declaration(
        "export type Broken<T> = T extends Promise<infer V> ? { [K in keyof V]: V[K] } : ;\nexport const after = 1;\n",
    );
}
