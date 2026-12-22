use arkts_lsp::syntax::{
    GreenNode, ItemKind, ParseConfig, SyntaxFeature, SyntaxKind, parse, parse_with_config,
};
use arkts_lsp_test_support::parsing::assert_clean;
use arkts_lsp_test_support::parsing::node_texts;

fn assert_clean_typescript(source: &str) -> GreenNode {
    let parsed = parse_with_config(source, ParseConfig::typescript());
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    parsed.green
}

#[test]
fn parenthesized_typed_arrow_uses_type_grammar() {
    let source = "const format = (value: model.Input, radix?: number): string => value.text;";
    let tree = assert_clean(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["(value: model.Input, radix?: number): string => value.text"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::TypeAnnotation),
        [": model.Input", ": number", ": string"]
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::QualifiedType),
        ["model.Input"]
    );
}

#[test]
fn generic_typed_arrow_keeps_nested_type_structure() {
    let source = "const identity = <T extends Base>(value: T): Promise<Result<T>> => value;";
    let tree = assert_clean(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        ["<T extends Base>(value: T): Promise<Result<T>> => value"]
    );
    assert!(node_texts(&tree, SyntaxKind::GenericType).contains(&"Promise<Result<T>>".to_string()));
    assert!(
        node_texts(&tree, SyntaxKind::GenericType)
            .iter()
            .any(|text| text.starts_with("Result<T>"))
    );
}

#[test]
fn typed_arrow_body_is_right_associative() {
    let source = "const curry = (left: number): ((right: number) => number) => (right: number): number => left + right;";
    let tree = assert_clean(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression).len(),
        2
    );
    assert_eq!(node_texts(&tree, SyntaxKind::FunctionType).len(), 1);
    assert!(node_texts(&tree, SyntaxKind::BinaryExpression).contains(&"left + right".to_string()));
}

#[test]
fn typed_arrow_return_type_supports_type_predicates() {
    let source = "const guard = (value: unknown): value is string => typeof value === 'string';";
    let parsed = parse(source);

    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert!(
        parsed
            .green
            .contains_node(SyntaxKind::ArrowFunctionExpression)
    );
    assert!(parsed.green.contains_node(SyntaxKind::TypePredicate));
}

#[test]
fn async_typed_arrow_and_parameter_forms_are_structural() {
    let source = "const load = async (input: Request, retries: number = 2, ...flags: boolean[]): Promise<Response> => await fetch(input);";
    let tree = assert_clean(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::ArrowFunctionExpression),
        [
            "async (input: Request, retries: number = 2, ...flags: boolean[]): Promise<Response> => await fetch(input)"
        ]
    );
    assert_eq!(node_texts(&tree, SyntaxKind::TypeAnnotation).len(), 4);
    assert!(node_texts(&tree, SyntaxKind::ArrayType).contains(&"boolean[]".to_string()));
    assert!(node_texts(&tree, SyntaxKind::GenericType).contains(&"Promise<Response>".to_string()));
}

#[test]
fn parenthesized_expression_with_colon_tokens_is_not_misclassified_as_arrow() {
    let source = "const selected = (ready ? left : right);";
    let tree = assert_clean(source);
    assert!(node_texts(&tree, SyntaxKind::ArrowFunctionExpression).is_empty());
    assert_eq!(
        node_texts(&tree, SyntaxKind::ConditionalExpression),
        ["ready ? left : right"]
    );

    // `(left)` closes its group with `) :`, the token shape a return-type
    // annotation has, and `left` alone is a valid parameter list — but the
    // statement carries no `=>`, so the group stays the conditional's
    // parenthesized branch. The pre-fix rule (`:` after `)` alone) answered
    // arrow for this group, so this input is what the name discriminates on.
    let group = assert_clean("const group = ready ? (left) : right;");
    assert!(node_texts(&group, SyntaxKind::ArrowFunctionExpression).is_empty());
    assert_eq!(
        node_texts(&group, SyntaxKind::ConditionalExpression),
        ["ready ? (left) : right"]
    );

    // The control: the same `) :` shape is an arrow when the group really is a
    // parameter list and the statement really carries the arrow's `=>`.
    let arrow = assert_clean("const guard = (value: T): R => value;");
    assert_eq!(
        node_texts(&arrow, SyntaxKind::ArrowFunctionExpression),
        ["(value: T): R => value"]
    );
}

#[test]
fn assertion_operators_parse_their_rhs_as_types() {
    let source = "const converted = value as Source as target.Output;\nconst checked = config satisfies Config<string> & Enabled;";
    let tree = assert_clean_typescript(source);

    assert_eq!(
        node_texts(&tree, SyntaxKind::QualifiedType),
        ["target.Output"]
    );
    assert!(node_texts(&tree, SyntaxKind::GenericType).contains(&"Config<string>".to_string()));
    assert!(
        node_texts(&tree, SyntaxKind::IntersectionType)
            .contains(&"Config<string> & Enabled".to_string())
    );
}

#[test]
fn assertion_type_owns_union_and_intersection_tokens() {
    let source = "const union = value as A | B;\nconst intersection = value satisfies A & B;";
    let tree = assert_clean_typescript(source);

    assert_eq!(node_texts(&tree, SyntaxKind::UnionType), ["A | B"]);
    assert_eq!(node_texts(&tree, SyntaxKind::IntersectionType), ["A & B"]);
}

#[test]
fn arkts_mode_accepts_as_assertions_with_type_structure() {
    let source = "const converted = value as Source | Fallback;";
    let tree = assert_clean(source);
    assert_eq!(
        node_texts(&tree, SyntaxKind::UnionType),
        ["Source | Fallback"]
    );
}

#[test]
fn malformed_typed_expressions_recover_before_following_declaration() {
    for (source, config) in [
        (
            "const broken = value as;\nconst after = ready;",
            ParseConfig::arkts(),
        ),
        (
            "const broken = value satisfies;\nconst after = ready;",
            ParseConfig::typescript(),
        ),
        (
            "const broken = (value: ) => value;\nconst after = ready;",
            ParseConfig::arkts(),
        ),
        (
            "const broken = (value: Input): => value;\nconst after = ready;",
            ParseConfig::arkts(),
        ),
        (
            "const broken = value as A |;\nconst after = ready;",
            ParseConfig::arkts(),
        ),
        (
            "const broken = value as\nconst after = ready;",
            ParseConfig::arkts(),
        ),
        (
            "const broken = value satisfies\nconst after = ready;",
            ParseConfig::typescript(),
        ),
        (
            "const broken = (value: Input):\nconst after = ready;",
            ParseConfig::arkts(),
        ),
        (
            "const broken = <T extends Base(value: T): T => value;\nconst after = ready;",
            ParseConfig::arkts(),
        ),
    ] {
        let parsed = parse_with_config(source, config);
        assert_eq!(parsed.green.text(), source, "source: {source}");
        assert!(!parsed.errors.is_empty(), "source: {source}");
        assert!(
            parsed.green.contains_node(SyntaxKind::Error),
            "source: {source}"
        );
        assert!(
            parsed
                .module
                .items
                .iter()
                .any(|item| item.name.as_deref() == Some("after")),
            "following declaration was swallowed: {source}"
        );
    }
}

#[test]
fn satisfies_remains_rejected_by_default_arkts_compatibility_mode() {
    let source = "const checked = value satisfies Contract;";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert_eq!(parsed.green.text(), source);
    assert!(
        !parsed.errors.is_empty(),
        "DevEco's ETS parser rejects `satisfies`; ArkTS mode must preserve that boundary"
    );
}

#[test]
fn javascript_mode_rejects_typescript_assertion_operators() {
    for source in [
        "const converted = value as Contract;",
        "const checked = value satisfies Contract;",
    ] {
        let parsed = parse_with_config(source, ParseConfig::javascript());
        assert_eq!(parsed.green.text(), source);
        assert!(!parsed.errors.is_empty(), "source: {source}");
    }
}

/// An ArkUI trailing-block component statement is a first-class
/// `EtsComponentExpression` node (plan §7.9 item 3): the component call, its
/// trailing child block, and any attribute chain written around the block all
/// nest inside one node, and a nested component is its own component
/// expression.
#[test]
fn arkui_component_trailing_blocks_are_first_class_component_expressions() {
    let tree = assert_clean("@Component\nstruct ProbePage { build() { Column() { Text('hi') } } }");
    assert_eq!(
        node_texts(&tree, SyntaxKind::EtsComponentExpression),
        ["Column() { Text('hi') }"]
    );

    // Arguments plus a nested component: both levels get the node.
    let tree = assert_clean(
        "@Component\nstruct ProbeArgs { build() { Column({ space: 8 }) { Row() { Text('a') } } } }",
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::EtsComponentExpression),
        [
            "Column({ space: 8 }) { Row() { Text('a') } }",
            "Row() { Text('a') }"
        ]
    );

    // An attribute chain before the trailing block stays part of the call.
    let tree = assert_clean(
        "@Component\nstruct ProbeChain { build() { Column().width(12) { Text('a') } } }",
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::EtsComponentExpression),
        ["Column().width(12) { Text('a') }"]
    );

    // An attribute chain after the trailing block stays inside the node.
    let tree = assert_clean(
        "@Component\nstruct ProbeTail { build() { Column() { Text('a') }.width('100%') } }",
    );
    assert_eq!(
        node_texts(&tree, SyntaxKind::EtsComponentExpression),
        ["Column() { Text('a') }.width('100%')"]
    );
}

/// The trailing block stays gated behind the ArkUI DSL feature: plain
/// JavaScript/TypeScript (or ArkTS without the feature) report the gate
/// error and generate no `EtsComponentExpression` node.
#[test]
fn arkui_component_trailing_blocks_stay_feature_gated() {
    let source = "@Builder\nfunction build() { Column() { Text('value') } }";
    let arkts = parse(source);
    assert!(arkts.errors.is_empty(), "{:?}", arkts.errors);
    assert_eq!(
        node_texts(&arkts.green, SyntaxKind::EtsComponentExpression),
        ["Column() { Text('value') }"]
    );

    for config in [
        ParseConfig::javascript(),
        ParseConfig::typescript(),
        ParseConfig::arkts().without_feature(SyntaxFeature::ArkUiDsl),
    ] {
        let parsed = parse_with_config(source, config);
        assert!(
            !parsed
                .green
                .contains_node(SyntaxKind::EtsComponentExpression),
            "{config:?}: the component node must stay feature gated"
        );
        assert!(
            parsed
                .errors
                .iter()
                .any(|error| error.message.contains("ArkUI DSL")),
            "{config:?}: {:?}",
            parsed.errors
        );
    }
}

/// A malformed component body recovers locally: the TS 1005 missing
/// separator (baseline `arkui-component-expression-missing-close`) is
/// anchored on the block close, the component expression still owns its
/// recovered body, and the following component stays its own sibling
/// statement instead of being swallowed.
#[test]
fn arkui_component_malformed_body_recovers_without_swallowing_siblings() {
    let source = "@Component\nstruct ProbeBad { build() { Column() { Text('x' }\nText('ok') } }";
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(parsed.errors[0].message, "',' expected.");
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::EtsComponentExpression),
        ["Column() { Text('x' }"]
    );
    assert!(
        node_texts(&parsed.green, SyntaxKind::CallExpression).contains(&"Text('ok')".to_string()),
        "the following component must stay its own statement: {:?}",
        node_texts(&parsed.green, SyntaxKind::CallExpression)
    );
}

/// The component call exposes its nested block to the outline binder.
#[test]
fn arkui_component_statements_project_the_nested_block() {
    let source =
        "@Component\nstruct ProbeLegacy { build() { Column({ space: 8 }) { Text('hi') } } }";
    let parsed = parse(source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let page = &parsed.module.items[0];
    assert_eq!(page.kind, ItemKind::Struct);
    let build = page
        .members
        .iter()
        .find(|member| member.name.as_deref() == Some("build"))
        .expect("build method");
    let component = &build.members[0];
    assert_eq!(component.kind, ItemKind::Call);
    // Call statements project without a name (legacy statement items keep
    // `name: None`).
    assert_eq!(component.name, None);
    assert_eq!(component.members.len(), 1);
    assert_eq!(component.members[0].kind, ItemKind::Block);
    assert_eq!(
        node_texts(&parsed.green, SyntaxKind::EtsComponentExpression),
        ["Column({ space: 8 }) { Text('hi') }"]
    );
}
