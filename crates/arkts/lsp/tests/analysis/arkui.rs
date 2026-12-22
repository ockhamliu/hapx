//! Unit tests for the ArkUI semantic HIR (gap plan task package N7 first
//! slice; ra-architecture §3.5): `EtsComponentExpression` lowering into
//! first-class `ComponentCall`/`AttributeCall`/`UiBody` nodes plus
//! declaration-level decorator metadata, reached exclusively through the
//! pure POD query API (`ArkUiHir::lower` and the snapshot façades). No LSP
//! types, no filesystem in the kernel path.
//!
//! Every case asserts concrete structure — component names, argument and
//! attribute order, exact byte ranges, body children — never just emptiness.
//! The snapshot test at the bottom uses a tempdir project like
//! `unit_infer.rs` so the `FileId` façade is covered end to end.

use std::sync::Arc;

use arkts_lsp::analysis::arkui::{
    ArkUiHir, ComponentCall, ComponentDeclKind, ComponentMemberKind, UiChildKind, arkui_components,
    component_at, component_metadata,
};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::item_tree::ItemTree;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::green::{GreenElement, GreenNode};
use arkts_lsp::syntax::kind::SyntaxKind;
use arkts_lsp::syntax::{ParseConfig, SyntaxFeature, parse, parse_with_config};
use arkts_lsp::text::{Document, TextPosition, TextRange, path_to_uri};

/// Lower `source` with the default ArkTS/ArkUI inputs.
fn lower(source: &str) -> ArkUiHir {
    let parsed = parse(source);
    ArkUiHir::lower(&parsed, ParseConfig::arkts())
}

fn component_calls(source: &str) -> Vec<ComponentCall> {
    lower(source).components
}

fn names(calls: &[ComponentCall]) -> Vec<&str> {
    calls.iter().map(|call| call.name.as_str()).collect()
}

/// The exact source text a byte range covers.
fn text(source: &str, range: TextRange) -> &str {
    &source[usize::from(range.start())..usize::from(range.end())]
}

/// Recursively search the CST for a `function <name>` declaration node. Used
/// by the recovery tests where an unclosed brace legitimately nests the
/// following declaration instead of leaving it at the top level.
fn contains_function_named(node: &GreenNode, name: &str) -> bool {
    if node.kind() == SyntaxKind::FunctionDeclaration
        && node.text().contains(&format!("function {name}"))
    {
        return true;
    }
    node.children().iter().any(|child| match child {
        GreenElement::Node(child) => contains_function_named(&child, name),
        GreenElement::Token(_) => false,
    })
}

/// Every component range must stay inside the source text (bounded
/// recovery, no fabricated spans).
fn assert_bounded(calls: &[ComponentCall], source: &str) {
    let len = source.len() as u32;
    for call in calls {
        assert!(u32::from(call.range.end()) <= len, "{call:?}");
        assert!(u32::from(call.name_range.end()) <= len, "{call:?}");
        if let Some(body) = &call.body {
            assert!(u32::from(body.range.end()) <= len, "{body:?}");
        }
    }
}

// ------------------------------------------------------------------ success

#[test]
fn single_component_records_name_call_args_and_body() {
    let source = "@Component\nstruct Page { build() { Column() { Text('hi') } } }";
    let calls = component_calls(source);
    assert_eq!(calls.len(), 1, "{calls:?}");
    let column = &calls[0];
    assert_eq!(column.name, "Column");
    assert_eq!(text(source, column.name_range), "Column");
    assert_eq!(text(source, column.range), "Column() { Text('hi') }");
    assert_eq!(text(source, column.head_range), "Column()");
    assert!(column.args.is_empty());
    assert!(column.attributes.is_empty());
    assert!(column.has_trailing_body());

    let body = column.body.as_ref().expect("trailing UI body");
    assert_eq!(text(source, body.range), "{ Text('hi') }");
    assert_eq!(body.children.len(), 1);
    let child = &body.children[0];
    assert_eq!(child.kind, UiChildKind::Expression);
    assert_eq!(child.text, "Text('hi')");
    assert_eq!(text(source, child.range), "Text('hi')");
    assert!(
        child.component.is_none(),
        "Text('hi') has no trailing block, so it is an ordinary call"
    );
}

#[test]
fn component_arguments_keep_source_order_and_ranges() {
    let source = "@Builder\nfunction f() { Column({ space: 8 }, 'label') { Text('a') } }";
    let calls = component_calls(source);
    assert_eq!(names(&calls), ["Column"]);
    let args = &calls[0].args;
    assert_eq!(args.len(), 2, "{args:?}");
    assert_eq!(args[0].text, "{ space: 8 }");
    assert_eq!(text(source, args[0].range), "{ space: 8 }");
    assert!(!args[0].spread);
    assert_eq!(args[1].text, "'label'");
    assert_eq!(text(source, args[1].range), "'label'");
}

#[test]
fn nested_components_are_flat_in_source_order_and_nested_in_bodies() {
    let source = "@Builder\nfunction f() { Column() { Row() { Text('a') } } }";
    let calls = component_calls(source);
    assert_eq!(names(&calls), ["Column", "Row"]);

    let column = &calls[0];
    let body = column.body.as_ref().expect("Column body");
    assert_eq!(body.children.len(), 1);
    let child = &body.children[0];
    assert_eq!(child.kind, UiChildKind::Component);
    let row = child.component.as_ref().expect("nested Row");
    assert_eq!(row.name, "Row");
    assert_eq!(text(source, row.range), "Row() { Text('a') }");
    let row_body = row.body.as_ref().expect("Row body");
    assert_eq!(row_body.children.len(), 1);
    assert_eq!(row_body.children[0].text, "Text('a')");
    assert_eq!(
        text(source, row_body.range),
        "{ Text('a') }",
        "inner body range"
    );
}

#[test]
fn three_level_nesting_is_preserved() {
    let source = "@Builder\nfunction f() { Column() { Row() { Stack() { Text('a') } } } }";
    let calls = component_calls(source);
    assert_eq!(names(&calls), ["Column", "Row", "Stack"]);
    let row = calls[0]
        .body
        .as_ref()
        .and_then(|body| body.children.first())
        .and_then(|child| child.component.as_ref())
        .expect("Row nested in Column");
    assert_eq!(row.name, "Row");
    let stack = row
        .body
        .as_ref()
        .and_then(|body| body.children.first())
        .and_then(|child| child.component.as_ref())
        .expect("Stack nested three levels deep");
    assert_eq!(stack.name, "Stack");
    assert_eq!(
        stack.body.as_ref().expect("Stack body").children[0].text,
        "Text('a')"
    );
}

#[test]
fn attributes_before_the_block_keep_source_order() {
    let source = "@Builder\nfunction f() { Column().width(12).height(20) { Text('a') } }";
    let calls = component_calls(source);
    assert_eq!(names(&calls), ["Column"]);
    let call = &calls[0];
    assert!(call.args.is_empty());
    assert_eq!(
        call.attributes
            .iter()
            .map(|attribute| attribute.name.as_str())
            .collect::<Vec<_>>(),
        ["width", "height"]
    );
    assert!(
        call.attributes
            .iter()
            .all(|attribute| attribute.before_body)
    );
    let width = &call.attributes[0];
    let height = &call.attributes[1];
    assert_eq!(text(source, width.range), ".width(12)");
    assert_eq!(text(source, width.name_range), "width");
    assert_eq!(width.args.len(), 1);
    assert_eq!(width.args[0].text, "12");
    assert_eq!(text(source, width.receiver_range), "Column()");
    assert_eq!(text(source, height.range), ".height(20)");
    assert_eq!(height.args[0].text, "20");
    assert_eq!(
        text(source, height.receiver_range),
        "Column().width(12)",
        "each attribute receives the chain written before it"
    );
    // The call head spans the whole chain written before the block.
    assert_eq!(
        text(source, call.head_range),
        "Column().width(12).height(20)"
    );
}

#[test]
fn attributes_after_the_block_keep_source_order() {
    let source =
        "@Builder\nfunction f() { Column() { Text('a') }.height(20).backgroundColor(0xFFFFFF) }";
    let calls = component_calls(source);
    assert_eq!(names(&calls), ["Column"]);
    let call = &calls[0];
    assert_eq!(call.attributes.len(), 2);
    let height = &call.attributes[0];
    let background = &call.attributes[1];
    assert_eq!(height.name, "height");
    assert!(!height.before_body);
    assert_eq!(text(source, height.range), ".height(20)");
    assert_eq!(height.args.len(), 1);
    assert_eq!(height.args[0].text, "20");
    assert_eq!(
        text(source, height.receiver_range),
        "Column() { Text('a') }",
        "an after-block attribute receives the component expression so far"
    );
    assert_eq!(background.name, "backgroundColor");
    assert_eq!(text(source, background.range), ".backgroundColor(0xFFFFFF)");
    assert_eq!(background.args[0].text, "0xFFFFFF");
    assert_eq!(
        text(source, background.receiver_range),
        "Column() { Text('a') }.height(20)"
    );
}

#[test]
fn mixed_attribute_chains_stay_in_source_order() {
    let source = "@Builder\nfunction f() { Column().width(12) { Text('a') }.height(20).backgroundColor(0xFFFFFF) }";
    let calls = component_calls(source);
    assert_eq!(names(&calls), ["Column"]);
    let call = &calls[0];
    assert_eq!(
        call.attributes
            .iter()
            .map(|attribute| (attribute.name.as_str(), attribute.before_body))
            .collect::<Vec<_>>(),
        [
            ("width", true),
            ("height", false),
            ("backgroundColor", false)
        ]
    );
    assert_eq!(text(source, call.attributes[0].range), ".width(12)");
    assert_eq!(text(source, call.attributes[1].range), ".height(20)");
    assert_eq!(
        text(source, call.attributes[2].range),
        ".backgroundColor(0xFFFFFF)"
    );
}

#[test]
fn body_children_keep_statements_and_expressions_in_source_order() {
    let source =
        "@Builder\nfunction f() { Column() { Text('a') if (flag) { Text('b') } Row() {} } }";
    let calls = component_calls(source);
    assert_eq!(names(&calls), ["Column", "Row"]);
    let body = calls[0].body.as_ref().expect("Column body");
    assert_eq!(body.children.len(), 3, "{:?}", body.children);
    assert_eq!(body.children[0].kind, UiChildKind::Expression);
    assert_eq!(body.children[0].text, "Text('a')");
    assert_eq!(body.children[1].kind, UiChildKind::Statement);
    assert_eq!(body.children[1].text, "if (flag) { Text('b') }");
    assert_eq!(body.children[2].kind, UiChildKind::Component);
    assert_eq!(
        body.children[2]
            .component
            .as_ref()
            .map(|call| call.name.as_str()),
        Some("Row")
    );
}

#[test]
fn multiple_top_level_components_follow_source_order() {
    let source = "@Component struct A { build() { Column() { Text('a') } } }\n\
                  @Component struct B { build() { Row() { Text('b') } } }";
    assert_eq!(names(&component_calls(source)), ["Column", "Row"]);
}

// ----------------------------------------------------------------- boundary

#[test]
fn empty_body_yields_a_body_with_no_children() {
    let source = "@Builder\nfunction f() { Column() {} }";
    let calls = component_calls(source);
    assert_eq!(names(&calls), ["Column"]);
    let body = calls[0].body.as_ref().expect("body");
    assert_eq!(text(source, body.range), "{}");
    assert!(body.children.is_empty());
    assert!(calls[0].args.is_empty());
    assert!(calls[0].attributes.is_empty());
}

#[test]
fn call_without_a_trailing_block_is_not_a_component() {
    for source in [
        "function f() { Column(); }",
        "const x = Column();",
        "function f() { Column().width(12); }",
        "function f() { Column({ space: 8 }); }",
    ] {
        let calls = component_calls(source);
        assert!(calls.is_empty(), "{source}: {calls:?}");
    }
}

#[test]
fn attributes_without_arguments_are_recorded_with_empty_args() {
    let source = "@Builder\nfunction f() { Column() { Text('a') }.width().height }";
    let calls = component_calls(source);
    assert_eq!(names(&calls), ["Column"]);
    let attributes = &calls[0].attributes;
    assert_eq!(
        attributes
            .iter()
            .map(|attribute| attribute.name.as_str())
            .collect::<Vec<_>>(),
        ["width", "height"]
    );
    assert!(attributes[0].args.is_empty());
    assert_eq!(text(source, attributes[0].range), ".width()");
    assert!(attributes[1].args.is_empty());
    assert_eq!(text(source, attributes[1].range), ".height");
}

#[test]
fn expression_position_components_stay_statement_scoped() {
    // The parser only builds `EtsComponentExpression` for a trailing block
    // written after a *statement-level* call. A trailing block in return,
    // assignment or conditional position never reaches that path, so these
    // calls stay ordinary expressions.
    for source in [
        "@Builder\nfunction f() { return Column() { Text('a') } }",
        "@Builder\nfunction f() { const x = Column() { Text('a') }; }",
        "@Builder\nfunction f() { const b = flag ? Column() { Text('a') } : Row() { Text('b') }; }",
        "@Builder\nfunction f() { g(Column()); }",
    ] {
        let calls = component_calls(source);
        assert!(calls.is_empty(), "{source}: {calls:?}");
    }

    // An argument-position trailing block is attached by the statement path
    // to the *outer* call (`g(...)`), which is the only structural reading
    // of the CST the parser produces; the HIR reports that faithfully and
    // never claims `Column` is a component here.
    let source = "@Builder\nfunction f() { g(Column() { Text('a') }); }";
    let calls = component_calls(source);
    assert_eq!(names(&calls), ["g"]);
    let body = calls[0].body.as_ref().expect("body");
    assert_eq!(body.children.len(), 1);
    assert_eq!(body.children[0].text, "Text('a')");
}

// ---------------------------------------------------------- failure/recovery

#[test]
fn unclosed_component_block_is_bounded_and_keeps_later_declarations() {
    let source = "@Component struct P { build() { Column() { Text('a')\nfunction after() {}";
    let parsed = parse(source);
    let calls = ArkUiHir::lower(&parsed, ParseConfig::arkts()).components;
    assert_eq!(names(&calls), ["Column"]);
    assert_bounded(&calls, source);
    let body = calls[0].body.as_ref().expect("body");
    assert_eq!(
        body.children.len(),
        2,
        "the unclosed component block swallows the next declaration as a statement child"
    );
    assert_eq!(body.children[1].kind, UiChildKind::Statement);
    assert!(body.children[1].text.contains("function after"));
    assert!(
        contains_function_named(&parsed.green, "after"),
        "the following declaration must stay in the tree"
    );
}

#[test]
fn missing_close_brace_keeps_the_following_declaration() {
    let source = "@Component struct P { build() { Column() { Text('a') }\nfunction after() {}";
    let parsed = parse(source);
    let calls = ArkUiHir::lower(&parsed, ParseConfig::arkts()).components;
    assert_eq!(names(&calls), ["Column"]);
    assert_bounded(&calls, source);
    assert!(
        contains_function_named(&parsed.green, "after"),
        "an unclosed block must not drop the next declaration node"
    );
}

#[test]
fn unterminated_call_inside_the_body_is_bounded_and_keeps_siblings() {
    // `Text('hi'` never closes its argument list; the component, build and
    // struct blocks all close, so the following `after` declaration is still
    // a top-level sibling.
    let source = "@Component struct P { build() { Column() { Text('hi' } } }\nfunction after() {}";
    let parsed = parse(source);
    assert!(!parsed.errors.is_empty(), "recovery input reports");
    let calls = ArkUiHir::lower(&parsed, ParseConfig::arkts()).components;
    assert_eq!(names(&calls), ["Column"]);
    assert_bounded(&calls, source);
    let body = calls[0].body.as_ref().expect("body");
    assert_eq!(body.children.len(), 1);
    assert_eq!(body.children[0].text, "Text('hi'");
    assert!(
        ItemTree::lower(&parsed).find_by_name("after").is_some(),
        "the sibling top-level declaration stays visible"
    );
}

#[test]
fn garbage_after_the_block_is_not_part_of_the_body() {
    let source =
        "@Component struct P { build() { Column() { Text('a') } garbage } }\nfunction after() {}";
    let parsed = parse(source);
    assert!(!parsed.errors.is_empty(), "recovery input reports");
    let hir = ArkUiHir::lower(&parsed, ParseConfig::arkts());
    assert_eq!(names(&hir.components), ["Column"]);
    let body = hir.components[0].body.as_ref().expect("body");
    assert_eq!(body.children.len(), 1);
    assert_eq!(body.children[0].text, "Text('a')");
    assert!(
        !text(source, hir.components[0].range).contains("garbage"),
        "the stray token stays outside the component expression"
    );
    assert!(
        ItemTree::lower(&parsed).find_by_name("after").is_some(),
        "the sibling top-level declaration stays visible"
    );
}

#[test]
fn malformed_attribute_arguments_stay_bounded() {
    let source =
        "@Component struct P { build() { Column() { Text('a') }.width(;) } }\nfunction after() {}";
    let parsed = parse(source);
    let hir = ArkUiHir::lower(&parsed, ParseConfig::arkts());
    assert_eq!(names(&hir.components), ["Column"]);
    assert_bounded(&hir.components, source);
    let attributes = &hir.components[0].attributes;
    assert_eq!(attributes.len(), 1);
    assert_eq!(attributes[0].name, "width");
    assert_eq!(text(source, attributes[0].range), ".width(;)");
    assert_eq!(attributes[0].args.len(), 1);
    assert_eq!(attributes[0].args[0].text, ";");
    assert!(
        ItemTree::lower(&parsed).find_by_name("after").is_some(),
        "the sibling top-level declaration stays visible"
    );
}

// ----------------------------------------------------------------- metadata

#[test]
fn entry_and_component_decorators_keep_name_args_and_order() {
    let source = "@Entry\n@Component\nstruct Bar { build() {} }";
    let hir = lower(source);
    assert_eq!(hir.metadata.len(), 1);
    let component = &hir.metadata[0];
    assert_eq!(component.kind, ComponentDeclKind::Struct);
    assert_eq!(component.name.as_deref(), Some("Bar"));
    assert_eq!(text(source, component.name_range), "Bar");
    assert_eq!(text(source, component.range), source);
    assert_eq!(
        component
            .decorators
            .iter()
            .map(|decorator| decorator.name.as_str())
            .collect::<Vec<_>>(),
        ["Entry", "Component"]
    );
    assert!(component.decorators[0].arguments.is_empty());
    assert_eq!(text(source, component.decorators[0].range), "@Entry");
    assert_eq!(text(source, component.decorators[1].range), "@Component");
    assert_eq!(
        text(source, component.decorators[1].name_range),
        "Component"
    );
    assert!(component.has_decorator("Component"));
    assert!(!component.has_decorator("Reusable"));
    assert_eq!(component.members.len(), 1);
    assert_eq!(component.members[0].kind, ComponentMemberKind::Method);
    assert_eq!(component.members[0].name.as_deref(), Some("build"));
}

#[test]
fn field_decorators_are_recorded_per_member() {
    let source =
        "@Component struct Foo { @State count: number = 0; @Prop name: string = ''; build() {} }";
    let hir = lower(source);
    let members = &hir.metadata[0].members;
    assert_eq!(
        members
            .iter()
            .map(|member| (member.kind, member.name.as_deref()))
            .collect::<Vec<_>>(),
        [
            (ComponentMemberKind::Field, Some("count")),
            (ComponentMemberKind::Field, Some("name")),
            (ComponentMemberKind::Method, Some("build")),
        ]
    );
    assert_eq!(members[0].decorators.len(), 1);
    assert_eq!(members[0].decorators[0].name, "State");
    assert_eq!(text(source, members[0].decorators[0].range), "@State");
    assert_eq!(text(source, members[0].decorators[0].name_range), "State");
    assert_eq!(members[1].decorators[0].name, "Prop");
    assert!(members[2].decorators.is_empty());
    assert_eq!(text(source, members[0].range), "@State count: number = 0;");
    assert_eq!(text(source, members[0].name_range), "count");
}

#[test]
fn modifier_keywords_used_as_member_names_are_not_skipped() {
    // `get`/`set` are modifiers only when a declared name follows them; used
    // as a declared member name (`get: number`) they must be reported as the
    // name, not as the following annotation identifier. The same lookahead
    // applies to every member modifier keyword: the parser now keeps
    // `static: number = 4` as a member named `static` (see
    // `unit_syntax::member_modifier_keywords_used_as_names_parse_as_the_member_name`),
    // so the metadata sees the keyword token itself.
    let source = "class C { get: number = 1; set: number = 2; set() {} \
                  static value: number = 3; get real(): number { return 1; } \
                  static: number = 4; }";
    let hir = lower(source);
    let members = &hir.metadata[0].members;
    assert_eq!(
        members
            .iter()
            .map(|member| member.name.as_deref())
            .collect::<Vec<_>>(),
        [
            Some("get"),
            Some("set"),
            Some("set"),
            Some("value"),
            Some("real"),
            Some("static"),
        ],
        "{members:?}"
    );
    assert_eq!(text(source, members[0].name_range), "get");
    assert_eq!(text(source, members[1].name_range), "set");
    assert_eq!(text(source, members[5].name_range), "static");
    assert_eq!(text(source, members[5].range), "static: number = 4;");
}

#[test]
fn component_v2_local_and_param_decorators_are_recorded() {
    let source = "@ComponentV2\n@Reusable\nstruct Card { \
                  @Local value: number = 0; @Param title: string = ''; build() {} }";
    let hir = lower(source);
    let component = &hir.metadata[0];
    assert_eq!(
        component
            .decorators
            .iter()
            .map(|decorator| decorator.name.as_str())
            .collect::<Vec<_>>(),
        ["ComponentV2", "Reusable"]
    );
    assert!(component.has_decorator("ComponentV2"));
    assert!(component.has_decorator("Reusable"));
    assert_eq!(text(source, component.decorators[0].range), "@ComponentV2");
    assert_eq!(
        component
            .members
            .iter()
            .map(|member| (member.name.as_deref(), member.decorators.len()))
            .collect::<Vec<_>>(),
        [(Some("value"), 1), (Some("title"), 1), (Some("build"), 0),]
    );
    assert_eq!(component.members[0].decorators[0].name, "Local");
    assert_eq!(component.members[1].decorators[0].name, "Param");
    assert!(component.members[2].decorators.is_empty());
}

#[test]
fn unknown_decorators_are_preserved_verbatim() {
    let source =
        "@Component\n@CustomThing({ x: 1 })\nstruct Foo { @Weird('a', 'b') v: number = 0; }";
    let hir = lower(source);
    let component = &hir.metadata[0];
    assert_eq!(
        component
            .decorators
            .iter()
            .map(|decorator| decorator.name.as_str())
            .collect::<Vec<_>>(),
        ["Component", "CustomThing"],
        "unknown decorators are kept, not filtered"
    );
    let custom = &component.decorators[1];
    assert_eq!(text(source, custom.range), "@CustomThing({ x: 1 })");
    assert_eq!(custom.arguments.len(), 1);
    assert_eq!(custom.arguments[0].text, "{ x: 1 }");
    assert_eq!(text(source, custom.arguments[0].range), "{ x: 1 }");

    let field = &component.members[0];
    assert_eq!(field.decorators.len(), 1);
    assert_eq!(field.decorators[0].name, "Weird");
    assert_eq!(text(source, field.decorators[0].range), "@Weird('a', 'b')");
    assert_eq!(
        field.decorators[0]
            .arguments
            .iter()
            .map(|argument| argument.text.as_str())
            .collect::<Vec<_>>(),
        ["'a'", "'b'"]
    );
}

#[test]
fn undecorated_structs_and_classes_are_recorded() {
    let source = "struct Plain { value: number = 1; }\nclass Klass { run() {} }";
    let hir = lower(source);
    assert_eq!(hir.metadata.len(), 2);
    assert_eq!(hir.metadata[0].kind, ComponentDeclKind::Struct);
    assert_eq!(hir.metadata[0].name.as_deref(), Some("Plain"));
    assert!(hir.metadata[0].decorators.is_empty());
    assert_eq!(
        text(source, hir.metadata[0].range),
        "struct Plain { value: number = 1; }"
    );
    assert_eq!(
        hir.metadata[0]
            .members
            .iter()
            .map(|member| (member.kind, member.name.as_deref()))
            .collect::<Vec<_>>(),
        [(ComponentMemberKind::Field, Some("value"))]
    );
    assert_eq!(hir.metadata[1].kind, ComponentDeclKind::Class);
    assert_eq!(hir.metadata[1].name.as_deref(), Some("Klass"));
    assert!(hir.metadata[1].decorators.is_empty());
    assert_eq!(
        hir.metadata[1]
            .members
            .iter()
            .map(|member| (member.kind, member.name.as_deref()))
            .collect::<Vec<_>>(),
        [(ComponentMemberKind::Method, Some("run"))]
    );
}

#[test]
fn decorator_arguments_keep_text_and_ranges() {
    let source = "@Component struct Foo { @Watch('handler') @State amount: number = 0; \
                  @Monitor('a', 'b') value: number = 1; build() {} }";
    let hir = lower(source);
    let members = &hir.metadata[0].members;
    let amount = &members[0];
    assert_eq!(
        amount
            .decorators
            .iter()
            .map(|decorator| decorator.name.as_str())
            .collect::<Vec<_>>(),
        ["Watch", "State"]
    );
    assert_eq!(
        text(source, amount.decorators[0].range),
        "@Watch('handler')"
    );
    assert_eq!(amount.decorators[0].arguments.len(), 1);
    assert_eq!(amount.decorators[0].arguments[0].text, "'handler'");
    assert_eq!(
        text(source, amount.decorators[0].arguments[0].range),
        "'handler'"
    );
    assert_eq!(amount.name.as_deref(), Some("amount"));

    let value = &members[1];
    assert_eq!(value.decorators[0].name, "Monitor");
    assert_eq!(
        value.decorators[0]
            .arguments
            .iter()
            .map(|argument| argument.text.as_str())
            .collect::<Vec<_>>(),
        ["'a'", "'b'"]
    );
}

#[test]
fn state_and_builder_decorator_families_are_all_preserved() {
    let source = "@Component struct Widget { \
                  @Link count: number; \
                  @Provide('key') provided: number = 1; \
                  @Consume('key') consumed: number = 2; \
                  @ObjectLink item: Model; \
                  @BuilderParam content: () => void; \
                  @Builder custom() {} \
                  @Styles static shared() {} \
                  @Extend(Text) function fancy() {} \
                  build() {} }";
    let hir = lower(source);
    let members = &hir.metadata[0].members;
    assert_eq!(
        members
            .iter()
            .map(|member| (
                member.kind,
                member.name.as_deref(),
                member
                    .decorators
                    .iter()
                    .map(|decorator| decorator.name.as_str())
                    .collect::<Vec<_>>(),
            ))
            .collect::<Vec<_>>(),
        [
            (ComponentMemberKind::Field, Some("count"), vec!["Link"]),
            (
                ComponentMemberKind::Field,
                Some("provided"),
                vec!["Provide"]
            ),
            (
                ComponentMemberKind::Field,
                Some("consumed"),
                vec!["Consume"]
            ),
            (ComponentMemberKind::Field, Some("item"), vec!["ObjectLink"]),
            (
                ComponentMemberKind::Field,
                Some("content"),
                vec!["BuilderParam"]
            ),
            (ComponentMemberKind::Method, Some("custom"), vec!["Builder"]),
            (ComponentMemberKind::Method, Some("shared"), vec!["Styles"]),
            // `@Extend(Text) function fancy() {}` inside a body is *not* a
            // member declaration: after the decorators the token is the
            // `function` keyword followed by a name, which is not a member
            // continuation, so the decorated run is member-start junk that
            // reports TS 1005 `';' expected.` on `function` and the following
            // `fancy()` becomes its own member (DevEco 26.0.0.821 probe: the
            // same 1005 at the same token, and `@Extend(Text) fancy() {}` — the
            // member form — is clean). The metadata therefore sees the junk
            // member (a `FieldDeclaration` named by the `function` token, which
            // is the first name after the decorators) and `fancy` as a method.
            (ComponentMemberKind::Field, Some("function"), vec!["Extend"]),
            (ComponentMemberKind::Method, Some("fancy"), vec![]),
            (ComponentMemberKind::Method, Some("build"), vec![]),
        ]
    );
    assert_eq!(members[1].decorators[0].arguments[0].text, "'key'");
    assert_eq!(text(source, members[6].decorators[0].range), "@Styles");
}

#[test]
fn metadata_follows_source_order_across_declarations_and_namespaces() {
    let source = "@Component struct A { build() {} }\n\
                  class B { run() {} }\n\
                  namespace N { struct C { v: number = 1; } }";
    let hir = lower(source);
    assert_eq!(
        hir.metadata
            .iter()
            .map(|component| (component.kind, component.name.as_deref()))
            .collect::<Vec<_>>(),
        [
            (ComponentDeclKind::Struct, Some("A")),
            (ComponentDeclKind::Class, Some("B")),
            (ComponentDeclKind::Struct, Some("C")),
        ],
        "declaration order is stable and namespace contents are reached"
    );
}

// --------------------------------------------------------------- gating

#[test]
fn lowering_requires_arkts_and_the_arkui_dsl_feature() {
    let source = "@Builder\nfunction f() { Column() { Text('a') } }";
    let parsed = parse(source);
    assert_eq!(
        ArkUiHir::lower(&parsed, ParseConfig::arkts())
            .components
            .len(),
        1
    );
    // A caller that pairs an ArkTS parse with a non-ArkTS config must not see
    // the calls classified as components.
    assert!(
        ArkUiHir::lower(&parsed, ParseConfig::typescript())
            .components
            .is_empty()
    );
    assert!(
        ArkUiHir::lower(&parsed, ParseConfig::javascript())
            .components
            .is_empty()
    );
    assert!(
        ArkUiHir::lower(
            &parsed,
            ParseConfig::arkts().without_feature(SyntaxFeature::ArkUiDsl)
        )
        .components
        .is_empty(),
        "the feature gate suppresses classification even when the CST has nodes"
    );

    let metadata_source = "@Component struct Foo { @State count: number = 0; build() {} }";
    let metadata_parsed = parse(metadata_source);
    assert_eq!(
        ArkUiHir::lower(&metadata_parsed, ParseConfig::arkts())
            .metadata
            .len(),
        1
    );
    assert!(
        ArkUiHir::lower(
            &metadata_parsed,
            ParseConfig::arkts().without_feature(SyntaxFeature::ArkUiDsl)
        )
        .metadata
        .is_empty()
    );
}

#[test]
fn typescript_and_javascript_parses_lower_nothing() {
    let source = "function f() { Column() { Text('a') } }";
    for config in [ParseConfig::typescript(), ParseConfig::javascript()] {
        let parsed = parse_with_config(source, config);
        let hir = ArkUiHir::lower(&parsed, config);
        assert!(hir.components.is_empty(), "{config:?}: {hir:?}");
        assert!(hir.metadata.is_empty(), "{config:?}");
    }
    let config = ParseConfig::arkts().without_feature(SyntaxFeature::ArkUiDsl);
    let parsed = parse_with_config(source, config);
    assert!(ArkUiHir::lower(&parsed, config).components.is_empty());
}

// ----------------------------------------------------- snapshot + determinism

fn project_for(root: &std::path::Path) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.to_path_buf(),
        workspace_uri: path_to_uri(root),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "unit-arkui".to_string(),
    })
}

#[test]
fn snapshot_queries_read_a_file_and_are_deterministic() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let source = "@Component struct P { @State count: number = 0; \
                  build() { Column() { Row() { Text('a') } } } }";
    let path = root.join("main.ets");
    std::fs::write(&path, source).expect("write fixture");
    let uri = path_to_uri(&path);
    let mut host = AnalysisHost::new(project_for(&root), Arc::new(SdkModel::empty()));
    host.open(Document::from_path(uri.clone(), &path, 1, source));
    let snapshot = host.snapshot();
    let file = snapshot.file_id(&uri).expect("opened file");

    let first = arkui_components(&snapshot, file);
    let second = arkui_components(&snapshot, file);
    assert_eq!(names(&first), ["Column", "Row"]);
    assert_eq!(
        format!("{first:?}"),
        format!("{second:?}"),
        "repeated component queries are byte-identical"
    );

    let metadata = component_metadata(&snapshot, file);
    let metadata_again = component_metadata(&snapshot, file);
    assert_eq!(metadata.len(), 1);
    assert_eq!(metadata[0].name.as_deref(), Some("P"));
    assert_eq!(metadata[0].decorators[0].name, "Component");
    assert_eq!(format!("{metadata:?}"), format!("{metadata_again:?}"));

    let inner = source.find("Text('a')").expect("needle") as u32 + 5;
    let at = component_at(&snapshot, file, TextPosition::new(inner)).expect("innermost component");
    assert_eq!(at.name, "Row");
    let at_again = component_at(&snapshot, file, TextPosition::new(inner)).expect("repeat");
    assert_eq!(format!("{at:?}"), format!("{at_again:?}"));

    // No component covers the `@Component` decorator.
    assert!(component_at(&snapshot, file, TextPosition::new(0)).is_none());
}

#[test]
fn component_at_finds_the_innermost_component() {
    let source = "@Builder\nfunction f() { Column() { Row() { Stack() { Text('a') } } } }";
    let hir = lower(source);
    let column_offset = source.find("Column").expect("needle") as u32 + 1;
    let row_offset = source.find("Row").expect("needle") as u32 + 1;
    let stack_offset = source.find("Stack").expect("needle") as u32 + 1;
    let text_offset = source.find("Text").expect("needle") as u32 + 1;
    assert_eq!(
        hir.component_at(TextPosition::new(column_offset))
            .map(|call| call.name.clone()),
        Some("Column".to_string())
    );
    assert_eq!(
        hir.component_at(TextPosition::new(row_offset))
            .map(|call| call.name.clone()),
        Some("Row".to_string())
    );
    assert_eq!(
        hir.component_at(TextPosition::new(stack_offset))
            .map(|call| call.name.clone()),
        Some("Stack".to_string()),
        "the innermost component wins"
    );
    assert_eq!(
        hir.component_at(TextPosition::new(text_offset))
            .map(|call| call.name.clone()),
        Some("Stack".to_string()),
        "an offset inside a nested body resolves to the innermost component"
    );
    assert!(
        hir.component_at(TextPosition::new(source.len() as u32))
            .is_none()
    );
}

#[test]
fn snapshot_typescript_file_lowers_nothing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let source = "function f() { Column() { Text('a') } }";
    let path = root.join("main.ts");
    std::fs::write(&path, source).expect("write fixture");
    let uri = path_to_uri(&path);
    let mut host = AnalysisHost::new(project_for(&root), Arc::new(SdkModel::empty()));
    host.open(Document::from_path(uri.clone(), &path, 1, source));
    let snapshot = host.snapshot();
    let file = snapshot.file_id(&uri).expect("opened file");
    assert!(arkui_components(&snapshot, file).is_empty());
    assert!(component_metadata(&snapshot, file).is_empty());
    assert!(component_at(&snapshot, file, TextPosition::new(0)).is_none());
}

// --------------------------------- builder / styles / extend definition lowering

/// Every def range must stay inside the source text.
fn assert_defs_bounded(hir: &ArkUiHir, source: &str) {
    let len = source.len() as u32;
    for def in &hir.builder_defs {
        assert!(u32::from(def.range.end()) <= len, "{def:?}");
        assert!(u32::from(def.name_range.end()) <= len, "{def:?}");
        assert!(u32::from(def.parameters_range.end()) <= len, "{def:?}");
    }
    for def in &hir.styles_defs {
        assert!(u32::from(def.range.end()) <= len, "{def:?}");
        assert!(u32::from(def.parameters_range.end()) <= len, "{def:?}");
    }
    for def in &hir.extend_defs {
        assert!(u32::from(def.range.end()) <= len, "{def:?}");
        assert!(u32::from(def.component_range.end()) <= len, "{def:?}");
    }
}

#[test]
fn builder_function_records_parameters_and_return_type() {
    let source = "@Builder\nfunction fancy(a: number, b: string): void {\n  Text('x')\n}\n";
    let hir = lower(source);
    assert_eq!(hir.builder_defs().len(), 1, "{hir:?}");
    let def = &hir.builder_defs()[0];
    assert_eq!(def.name.as_deref(), Some("fancy"));
    assert_eq!(text(source, def.name_range), "fancy");
    assert_eq!(def.decorator.name, "Builder");
    assert_eq!(text(source, def.decorator.range), "@Builder");
    assert_eq!(text(source, def.parameters_range), "(a: number, b: string)");
    assert_eq!(
        def.parameters
            .iter()
            .map(|parameter| parameter.text.as_str())
            .collect::<Vec<_>>(),
        ["a: number", "b: string"]
    );
    assert_eq!(
        def.return_type_range.map(|range| text(source, range)),
        Some("void")
    );
    assert!(!def.is_static);
    assert_eq!(def.owner, None, "a top-level builder has no owner");
    assert_defs_bounded(&hir, source);
}

#[test]
fn builder_method_records_owner_and_static_shape() {
    let source = "@Component\nstruct Page {\n  @Builder\n  static fancy(x: number) {\n    Text('x')\n  }\n  build() {\n  }\n}\n";
    let hir = lower(source);
    assert_eq!(hir.builder_defs().len(), 1, "{hir:?}");
    let def = &hir.builder_defs()[0];
    assert_eq!(def.name.as_deref(), Some("fancy"));
    assert_eq!(def.owner.as_deref(), Some("Page"));
    assert!(def.is_static);
    assert_eq!(text(source, def.parameters_range), "(x: number)");
    assert_eq!(def.parameters.len(), 1);
    assert_eq!(def.return_type_range, None);
    assert!(
        text(source, def.range).starts_with("@Builder"),
        "the def span starts at the decorator: {:?}",
        text(source, def.range)
    );
    assert_defs_bounded(&hir, source);
}

#[test]
fn local_builder_is_lowered_with_its_own_decorator_name() {
    let source = "@Component\nstruct Page {\n  @LocalBuilder\n  fancy() {\n    Text('x')\n  }\n  build() {\n  }\n}\n";
    let hir = lower(source);
    assert_eq!(hir.builder_defs().len(), 1, "{hir:?}");
    let def = &hir.builder_defs()[0];
    assert_eq!(def.name.as_deref(), Some("fancy"));
    assert_eq!(def.decorator.name, "LocalBuilder");
    assert_eq!(def.owner.as_deref(), Some("Page"));
    assert!(def.parameters.is_empty());
    assert_eq!(text(source, def.parameters_range), "()");
}

#[test]
fn styles_function_and_static_method_keep_order_and_shape() {
    let source = "@Styles\nfunction fancy(): void {\n}\n@Component\nstruct Page {\n  @Styles\n  static other(): void {\n  }\n  build() {\n  }\n}\n";
    let hir = lower(source);
    assert_eq!(
        hir.styles_defs()
            .iter()
            .map(|def| def.name.as_deref())
            .collect::<Vec<_>>(),
        [Some("fancy"), Some("other")]
    );
    let first = &hir.styles_defs()[0];
    assert_eq!(first.decorator.name, "Styles");
    assert_eq!(first.owner, None);
    assert!(!first.is_static);
    assert!(first.parameters.is_empty());
    assert_eq!(text(source, first.parameters_range), "()");
    assert_eq!(
        first.return_type_range.map(|range| text(source, range)),
        Some("void")
    );
    let second = &hir.styles_defs()[1];
    assert_eq!(second.owner.as_deref(), Some("Page"));
    assert!(second.is_static);
    assert_defs_bounded(&hir, source);
}

#[test]
fn extend_function_records_component_parameter_and_range() {
    let source = "@Extend(Text)\nfunction fancy(size: number) {\n  Text('x').fontSize(size)\n}\n";
    let hir = lower(source);
    assert_eq!(hir.extend_defs().len(), 1, "{hir:?}");
    let def = &hir.extend_defs()[0];
    assert_eq!(def.name.as_deref(), Some("fancy"));
    assert_eq!(def.component.as_deref(), Some("Text"));
    assert_eq!(text(source, def.component_range), "Text");
    assert_eq!(def.decorator.name, "Extend");
    assert_eq!(text(source, def.decorator.range), "@Extend(Text)");
    assert_eq!(text(source, def.parameters_range), "(size: number)");
    assert_eq!(def.parameters.len(), 1);
    assert_eq!(def.return_type_range, None);
    assert!(def.owner.is_none());
    assert_defs_bounded(&hir, source);
}

#[test]
fn animatable_extend_shares_the_extend_shape() {
    let source = "@AnimatableExtend(Text)\nfunction fancy() {\n}\n";
    let hir = lower(source);
    assert_eq!(hir.extend_defs().len(), 1, "{hir:?}");
    let def = &hir.extend_defs()[0];
    assert_eq!(def.decorator.name, "AnimatableExtend");
    assert_eq!(def.component.as_deref(), Some("Text"));
}

#[test]
fn defs_are_lowered_in_source_order_across_kinds() {
    let source = "@Builder\nfunction one() {\n}\n@Styles\nfunction two() {\n}\n@Extend(Text)\nfunction three() {\n}\n@Component\nstruct Page {\n  @Builder\n  four() {\n  }\n  @Styles\n  five() {\n  }\n  build() {\n  }\n}\n";
    let hir = lower(source);
    assert_eq!(
        hir.builder_defs()
            .iter()
            .map(|def| def.name.as_deref())
            .collect::<Vec<_>>(),
        [Some("one"), Some("four")]
    );
    assert_eq!(
        hir.styles_defs()
            .iter()
            .map(|def| def.name.as_deref())
            .collect::<Vec<_>>(),
        [Some("two"), Some("five")]
    );
    assert_eq!(
        hir.extend_defs()
            .iter()
            .map(|def| def.name.as_deref())
            .collect::<Vec<_>>(),
        [Some("three")]
    );
    assert_defs_bounded(&hir, source);
}

#[test]
fn malformed_and_unknown_decorators_do_not_swallow_later_defs() {
    // A balanced but empty argument list, an unknown decorator, and a
    // multi-argument `@Extend` all still leave every following declaration
    // visible (`@Extend` without parentheses keeps an empty component).
    let source = "@Extend(,)\nfunction emptyArgs() {\n}\n@Unknown @Builder\nfunction known() {\n}\n@Extend(Text, Column)\nfunction multi() {\n}\n@Extend\nfunction bare() {\n}\n@Styles\nfunction styled() {\n}\n";
    let hir = lower(source);
    assert_eq!(
        hir.extend_defs()
            .iter()
            .map(|def| def.name.as_deref())
            .collect::<Vec<_>>(),
        [Some("emptyArgs"), Some("multi"), Some("bare")]
    );
    assert_eq!(
        hir.extend_defs()[0].component,
        None,
        "an empty argument list has no component"
    );
    assert!(
        hir.extend_defs()[0].component_range.is_empty(),
        "an absent component argument keeps a zero-width span"
    );
    assert_eq!(
        hir.extend_defs()[1].component.as_deref(),
        Some("Text"),
        "multi-argument extend still records the first argument"
    );
    assert_eq!(
        hir.builder_defs()
            .iter()
            .map(|def| def.name.as_deref())
            .collect::<Vec<_>>(),
        [Some("known")],
        "the unknown decorator does not hide the builder next to it"
    );
    assert_eq!(
        hir.styles_defs()
            .iter()
            .map(|def| def.name.as_deref())
            .collect::<Vec<_>>(),
        [Some("styled")]
    );
    assert_defs_bounded(&hir, source);
}

#[test]
fn defs_inside_namespaces_and_classes_keep_their_owner() {
    let source = "namespace N {\n  @Builder\n  function inNamespace() {\n  }\n}\nclass C {\n  @Builder\n  method() {\n  }\n}\n";
    let hir = lower(source);
    assert_eq!(hir.builder_defs().len(), 2, "{hir:?}");
    assert_eq!(hir.builder_defs()[0].owner, None);
    assert_eq!(hir.builder_defs()[1].owner.as_deref(), Some("C"));
}

#[test]
fn empty_and_non_function_inputs_lower_no_defs() {
    let empty = lower("");
    assert!(empty.builder_defs().is_empty());
    assert!(empty.styles_defs().is_empty());
    assert!(empty.extend_defs().is_empty());

    // The decorators are preserved by declaration metadata; they are not
    // builder/styles/extend definitions.
    let source =
        "@Builder\nconst notAFunction = 1;\n@Component\nstruct Page {\n  build() {\n  }\n}\n";
    let hir = lower(source);
    assert!(hir.builder_defs().is_empty(), "{hir:?}");
    assert_eq!(hir.metadata().len(), 1);
    assert_eq!(hir.metadata()[0].decorators[0].name, "Component");
}

#[test]
fn defs_follow_the_arkui_feature_gate() {
    let source = "@Builder\nfunction fancy() {\n}\n@Extend(Text)\nfunction extended() {\n}\n";
    let parsed = parse_with_config(source, ParseConfig::typescript());
    for config in [
        ParseConfig::typescript(),
        ParseConfig::javascript(),
        ParseConfig::arkts().without_feature(SyntaxFeature::ArkUiDsl),
    ] {
        let hir = ArkUiHir::lower(&parsed, config);
        assert!(hir.builder_defs().is_empty(), "{config:?}");
        assert!(hir.extend_defs().is_empty(), "{config:?}");
    }
    let enabled = ArkUiHir::lower(&parsed, ParseConfig::arkts());
    assert_eq!(enabled.builder_defs().len(), 1);
    assert_eq!(enabled.extend_defs().len(), 1);
}

/// Component children stay separate whatever their statement separator is: a
/// newline or a semicolon both keep two expression children, and a semicolon
/// after a nested component keeps both `UiChildKind::Component` children.
#[test]
fn component_child_separators_keep_each_child_and_its_kind() {
    for source in [
        "struct Page { build() { Column() {\n  Text('a')\n  Text('b')\n} } }",
        "struct Page { build() { Column() { Text('a'); Text('b') } } }",
    ] {
        let calls = component_calls(source);
        assert_eq!(names(&calls), ["Column"], "{source:?}");
        let body = calls[0].body.as_ref().expect("Column body");
        assert_eq!(body.children.len(), 2, "{source:?}: {body:?}");
        assert!(
            body.children
                .iter()
                .all(|child| child.kind == UiChildKind::Expression),
            "{source:?}: {body:?}"
        );
        for (child, expected) in body.children.iter().zip(["Text('a')", "Text('b')"]) {
            assert_eq!(
                child.text, expected,
                "{source:?}: the separator is not part of the child expression"
            );
            assert_eq!(
                text(source, child.range),
                expected,
                "{source:?}: the child range is the expression only"
            );
        }
    }

    let source =
        "struct Page { build() { Column() { Row() { Text('a') }; Row() { Text('b') } } } }";
    let calls = component_calls(source);
    assert_eq!(names(&calls), ["Column", "Row", "Row"]);
    let body = calls[0].body.as_ref().expect("Column body");
    assert_eq!(body.children.len(), 2, "{body:?}");
    assert!(
        body.children.iter().all(|child| {
            child.kind == UiChildKind::Component
                && child
                    .component
                    .as_ref()
                    .is_some_and(|call| call.name == "Row")
        }),
        "{body:?}"
    );
}
