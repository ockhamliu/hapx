//! Contract test for [`arkts_lsp::syntax::typed_ast`] (task
//! `R2-TYPED-AST-CONTRACT`).
//!
//! Original views remain staged migration assets; positioned declarations now
//! have a production consumer in ArkUI builder ownership. This file
//! makes the views a *contracted* asset: over the committed positive corpus it
//! checks, node by node, that
//!
//! * every view a node casts to points at that very node (identity, kind),
//! * the text the view sees is the source slice at the node's CST range
//!   (ranges come from the shared cursor walk, `syntax::tree`), and
//! * every ordered accessor yields exactly the node's own child nodes the
//!   contract names, in source order, with strictly increasing ranges —
//!   compared against the sequence the *ranged* walk produces, so a reordered,
//!   dropped or duplicated child fails here.
//!
//! The corpus is the frozen JSON positive corpus (149 cases the reference
//! oracle is pinned against), loaded by `arkts_lsp_test_support::legacy_corpus`.
//! Each
//! coverage counter is asserted against a literal, so a corpus or parser change
//! that stops exercising a view fails instead of silently emptying the sweep.

use std::collections::BTreeMap;

use arkts_lsp::syntax::ast::ItemKind;
use arkts_lsp::syntax::green::{GreenElement, GreenNode};
use arkts_lsp::syntax::incremental::{IncrementalCounters, reparse_after_edit};
use arkts_lsp::syntax::tree::{children_with_ranges, first_significant_token};
use arkts_lsp::syntax::typed_ast::declarations::{
    ContainerDecl, HeritageRelation, IndexSignatureDecl, InterfaceDecl, Member as ViewMember,
    MemberBody, MemberHead, MemberKind, MemberRole as ViewMemberRole, NodeRef, Parameter, TokenRef,
    annotation_payload, annotation_payload_of,
};
use arkts_lsp::syntax::typed_ast::import_export::{
    ExportAssignment, ExportClause, ExportSpelling, ImportDeclaration, ImportedName,
};
use arkts_lsp::syntax::typed_ast::module_decls::{ModuleDecl, ModuleDeclKind, VariableKind};
use arkts_lsp::syntax::typed_ast::{
    AstNode, BindingElement, BindingPattern, ConstructorType, Declaration, EtsComponentExpression,
    FunctionType, GenericType, SourceFile, SpreadElement, TaggedTemplate, TypeAnnotation, TypeExpr,
    TypeLiteral, TypeMember, TypePredicate, UnionType,
};
use arkts_lsp::syntax::{ParseConfig, SyntaxKind, TokenKind, parse_with_config};
use arkts_lsp::text::{ByteEdit, TextPosition, TextRange};

/// Hand-written shapes for the accessor contracts the corpus does not pin by
/// name (which child is "the base", which is "the return type", …).
const SHAPES: &[&str] = &[
    "type G = Result<Value, Error>;",
    "type U = Ready | Waiting | Failed;",
    "type F = (value: Input) => Output;",
    "type C = new (value: Input) => Model;",
    "type P = { value: string; run(): void; get size(): number; (): P; new (): P; [key: string]: P };",
    "function assertModel(value: unknown): asserts value is Model { return; }",
    "const { value: alias = fallback, [key]: selected, ...rest } = model;",
    "const [head = first, , ...tail] = values;",
    "log(first, ...merged, last);\nconst tagged = tag`x${1}y`;",
    "@Component\nstruct Page { build() { Column({ space: 8 }) { Text('hi') } } }",
    "class Store { value: Result<Input | Error> = source; }",
    "const inline: { a: number; m(): void } = source;",
    "type Nested = { inner: { deep: string } };",
    "function takes(literal: { a: number }): { b: string } { return literal; }",
    // Import/export clause shapes: every clause family the typed
    // views read, including the alias, type-only, namespace, star and
    // export-assignment forms the corpus may not spell.
    "import value, { helper as h, type Only, plain } from './helpers';",
    "import * as ns from './ns';",
    "import type { Typed } from './typed';",
    "import './side-effect';",
    "export { plain, helper as alias };",
    "export type { Typed } from './typed';",
    "export { original as renamed } from './dep';",
    "export * from './extra';",
    "export * as extras from './extra';",
    "declare namespace Thing { const a: number; }\nexport default Thing;",
    "export = Thing;",
    // Struct/class/interface declaration heads and member tables (
    // batch B): generics, both heritage relations, decorators, a constructor,
    // accessor pair, index signature and the interface signature members.
    "@Component\nexport class 页面<T extends Base, U = string> extends Base<T> implements Iface, Other { static count: number = 0; constructor(value: T) {} get size(): number { return 1 } set size(value: number) {} run<U>(value: U): U { return value } [key: string]: unknown; }",
    "interface Iface extends Base<string>, Other { readonly id: string; run(): void; get size(): number; set size(v: number); [key: string]: unknown; (): void; new (): Iface; }",
    "struct Box<T> { value!: T; build() {} }",
    // Function declarations, overload groups and the wrapper-less anonymous
    // default export.
    "function overloaded(value: number): string;\nfunction overloaded(value: string): string;\nfunction overloaded(value: number | string) { return String(value); }",
    "export default name;\nexport default 1 + 2;\nexport default make();",
];

/// The corpus cases whose source parses without a syntax error.
fn corpus_sources() -> Vec<String> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference/syntax");
    arkts_lsp_test_support::legacy_corpus::load(
        &root,
        arkts_lsp_test_support::legacy_corpus::POSITIVE_MANIFEST,
    )
    .expect("migrated positive corpus")
    .into_iter()
    .map(|case| case.source)
    .collect()
}

/// How many typed views of each kind the sweep actually exercised.
#[derive(Default)]
struct Coverage(BTreeMap<&'static str, usize>);

impl Coverage {
    fn hit(&mut self, name: &'static str) {
        *self.0.entry(name).or_default() += 1;
    }

    fn at_least(&self, name: &'static str, minimum: usize) {
        let seen = self.0.get(name).copied().unwrap_or(0);
        assert!(
            seen >= minimum,
            "{name}: the sweep exercised {seen} views, expected at least {minimum} \
             (a corpus or parser change must not silently empty the contract)"
        );
    }
}

/// One CST node with the absolute range the shared cursor walk gives it.
#[derive(Clone)]
struct Ranged {
    node: GreenNode,
    range: TextRange,
}

impl Ranged {
    fn children(&self) -> Vec<Ranged> {
        children_with_ranges(&self.node, self.range.start())
            .into_iter()
            .filter_map(|(child, range)| match child {
                GreenElement::Node(node) => Some(Ranged { node, range }),
                GreenElement::Token(_) => None,
            })
            .collect()
    }

    /// The node's child *nodes* whose kind the contract names, in source order.
    fn children_of(&self, kinds: &[SyntaxKind]) -> Vec<Ranged> {
        self.children()
            .into_iter()
            .filter(|child| kinds.contains(&child.node.kind()))
            .collect()
    }

    /// Whether the node has a direct token child with exactly this text — the
    /// element-level counterpart of [`Self::children`], which drops tokens.
    fn has_direct_token(&self, text: &str) -> bool {
        children_with_ranges(&self.node, self.range.start())
            .iter()
            .any(|(child, _)| match child {
                GreenElement::Token(token) => token.text() == text,
                GreenElement::Node(_) => false,
            })
    }

    fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[u32::from(self.range.start()) as usize..u32::from(self.range.end()) as usize]
    }
}

/// Every CST node of the tree, in source order.
fn all_nodes(root: &GreenNode) -> Vec<Ranged> {
    let mut out = Vec::new();
    let mut stack = vec![Ranged {
        node: root.clone(),
        range: TextRange::new(TextPosition::new(0), root.text_len()),
    }];
    while let Some(current) = stack.pop() {
        let children = current.children();
        out.push(current);
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
    out
}

/// The kinds `TypeExpr::cast` accepts — spelled out here so a type node kind
/// the parser grows but the typed view forgets is a failure of this test, not
/// an invisible omission.
const TYPE_EXPR_KINDS: &[SyntaxKind] = &[
    SyntaxKind::TypeReference,
    SyntaxKind::QualifiedType,
    SyntaxKind::GenericType,
    SyntaxKind::ArrayType,
    SyntaxKind::IndexedAccessType,
    SyntaxKind::TupleType,
    SyntaxKind::UnionType,
    SyntaxKind::IntersectionType,
    SyntaxKind::FunctionType,
    SyntaxKind::ConstructorType,
    SyntaxKind::TypePredicate,
    SyntaxKind::ThisType,
    SyntaxKind::ParenthesizedType,
    SyntaxKind::LiteralType,
    SyntaxKind::TemplateLiteralType,
    SyntaxKind::TypeLiteral,
    SyntaxKind::ConditionalType,
    SyntaxKind::MappedType,
    SyntaxKind::ImportType,
    SyntaxKind::InferType,
    SyntaxKind::TypeOperator,
];

/// The kinds `TypeMember::cast` accepts.
const TYPE_MEMBER_KINDS: &[SyntaxKind] = &[
    SyntaxKind::TypePropertySignature,
    SyntaxKind::TypeMethodSignature,
    SyntaxKind::TypeAccessorSignature,
    SyntaxKind::TypeCallSignature,
    SyntaxKind::TypeConstructSignature,
    SyntaxKind::TypeIndexSignature,
];

/// The shared identity contract every view must satisfy: it points at the CST
/// node it was cast from, reports that node's kind, and sees exactly the text
/// and length of that node's CST range.
fn assert_same_node(node: &GreenNode, expected: &Ranged, source: &str, what: &str) {
    assert!(
        node.is_same_node(&expected.node),
        "{what}: the view must point at the CST node it was cast from"
    );
    assert_eq!(node.kind(), expected.node.kind(), "{what}: the view's kind");
    assert_eq!(
        node.text(),
        expected.text(source),
        "{what}: the view's text must be the source slice at its CST range"
    );
    assert_eq!(
        node.text_len(),
        expected.range.end() - expected.range.start(),
        "{what}: the view's length equals its CST range"
    );
}

/// A clause token must be a real token of its declaration: its span lies in
/// the node's CST range, and that span slices the source back to the token's
/// own text. This is what makes the views "read the arena, not a re-lexed
/// string": a token minted from re-lexed text could keep the same spelling but
/// could not keep the node's ranges.
fn assert_clause_token(
    token: &TokenRef,
    node_range: TextRange,
    source: &str,
    what: &str,
    declaration: &str,
) {
    let range = token.range();
    assert!(
        node_range.contains_range(range),
        "{what}: token {range:?} must lie inside its declaration {node_range:?} ({declaration:?})"
    );
    assert_eq!(
        &source[usize::from(range.start())..usize::from(range.end())],
        token.text(),
        "{what}: the token's span must slice the source back to its own text ({declaration:?})"
    );
}

/// The import view's structural invariants over one node: every binding token
/// belongs to the declaration, the clause spans are token-exact, and the
/// per-element type narrowing cannot be wider than the clause's own.
fn check_import_view(view: &ImportDeclaration, ranged: &Ranged, source: &str, declaration: &str) {
    assert_eq!(view.range(), ranged.range, "ImportDeclaration::range");
    let Some(clause) = view.clause() else {
        return;
    };
    assert_eq!(
        view.is_type_only(),
        clause.is_type_only(),
        "the declaration's modifier is its clause's ({declaration:?})"
    );
    if let Some(specifier) = clause.specifier() {
        assert_eq!(
            specifier.kind(),
            SyntaxKind::Token(arkts_lsp::syntax::TokenKind::String),
            "an import specifier is a string token ({declaration:?})"
        );
        assert_clause_token(
            &specifier,
            ranged.range,
            source,
            "import specifier",
            declaration,
        );
        assert_eq!(clause.specifier_range(), Some(specifier.range()));
        assert_eq!(
            specifier.text(),
            &source[usize::from(specifier.range().start())..usize::from(specifier.range().end())],
            "the specifier token is its own source slice ({declaration:?})"
        );
    }
    if let Some(brace) = clause.brace_range() {
        assert_eq!(
            &source[usize::from(brace.start())..usize::from(brace.start()) + 1],
            "{",
            "a named clause's brace span opens on `{{` ({declaration:?})"
        );
        assert_eq!(
            &source[usize::from(brace.end()) - 1..usize::from(brace.end())],
            "}",
            "a named clause's brace span closes on `}}` ({declaration:?})"
        );
    }
    for binding in clause.bindings() {
        let token = binding.binding();
        assert_clause_token(&token, ranged.range, source, "import binding", declaration);
        if clause.is_type_only() {
            assert!(
                binding.is_type_only(),
                "a type-modified clause narrows every binding ({declaration:?})"
            );
        }
        if let ImportedName::Named(name) = binding.imported() {
            assert_clause_token(name, ranged.range, source, "imported name", declaration);
        }
    }
}

/// The export view's structural invariants over one clause: names and aliases
/// are token-exact source slices inside the clause, and the `{ … }` span is the
/// list's own punctuation.
fn check_export_view(view: &ExportClause, ranged: &Ranged, source: &str, declaration: &str) {
    assert_eq!(view.range(), ranged.range, "ExportClause::range");
    if let Some(specifier) = view.specifier() {
        assert_eq!(
            specifier.kind(),
            SyntaxKind::Token(arkts_lsp::syntax::TokenKind::String),
            "an export specifier is a string token ({declaration:?})"
        );
        assert_clause_token(
            &specifier,
            ranged.range,
            source,
            "export specifier",
            declaration,
        );
    }
    if let Some(alias) = view.star_alias() {
        assert_clause_token(&alias, ranged.range, source, "star alias", declaration);
    }
    if let Some(brace) = view.brace_range() {
        assert_eq!(
            &source[usize::from(brace.start())..usize::from(brace.start()) + 1],
            "{",
            "a named list's brace span opens on `{{` ({declaration:?})"
        );
        assert_eq!(
            &source[usize::from(brace.end()) - 1..usize::from(brace.end())],
            "}",
            "a named list's brace span closes on `}}` ({declaration:?})"
        );
    }
    for name in view.names() {
        assert_clause_token(
            &name.name(),
            ranged.range,
            source,
            "exported name",
            declaration,
        );
        if let Some(alias) = name.alias() {
            assert_clause_token(&alias, ranged.range, source, "export alias", declaration);
            assert_eq!(
                name.effective().range(),
                alias.range(),
                "the alias is the entry's effective token ({declaration:?})"
            );
        } else {
            assert_eq!(
                name.effective().range(),
                name.name().range(),
                "with no alias the name is the entry's effective token ({declaration:?})"
            );
        }
    }
}

/// The per-node half of the contract: identity, kind, text and range, plus the
/// child structure of every ordered accessor.
fn check_node(ranged: Ranged, source: &str, coverage: &mut Coverage) {
    let node = &ranged.node;
    let children = ranged.children();

    if let Some(view) = TypeExpr::at(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("TypeExpr");
        assert_same_node(view.syntax(), &ranged, source, "TypeExpr");
        assert_eq!(view.range(), ranged.range, "TypeExpr::range");
        let expected = ranged.children_of(TYPE_EXPR_KINDS);
        assert_eq!(
            view.children()
                .map(|child| (child.syntax().clone(), child.range()))
                .collect::<Vec<_>>(),
            expected
                .iter()
                .map(|child| (child.node.clone(), child.range))
                .collect::<Vec<_>>(),
            "TypeExpr::children must be the node's type children in source order, with absolute ranges"
        );
    }
    if let Some(view) = Declaration::cast(node) {
        coverage.hit("Declaration");
        assert_same_node(view.syntax(), &ranged, source, "Declaration");
        let expected: Vec<GreenNode> = children
            .iter()
            .filter(|child| child.node.kind().is_declaration())
            .map(|child| child.node.clone())
            .collect();
        assert_eq!(
            view.members()
                .map(|member| member.syntax().clone())
                .collect::<Vec<_>>(),
            expected,
            "Declaration::members must be the declaration's own declaration children"
        );
    }
    if let Some(view) = TypeAnnotation::at(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("TypeAnnotation");
        assert_same_node(view.syntax(), &ranged, source, "TypeAnnotation");
        assert_eq!(view.range(), ranged.range, "TypeAnnotation::range");
        assert_eq!(
            view.ty().map(|ty| (ty.syntax().clone(), ty.range())),
            ranged
                .children_of(TYPE_EXPR_KINDS)
                .first()
                .map(|child| (child.node.clone(), child.range)),
            "TypeAnnotation::ty is the annotation's first type child, with its absolute range"
        );
        let annotation = NodeRef::new(node, ranged.range.start());
        match annotation_payload_of(&annotation) {
            Some(payload) => {
                coverage.hit("AnnotationPayloadOf");
                assert_eq!(
                    Some(payload.range()),
                    annotation.children().next().map(|child| child.range()),
                    "annotation_payload_of is the annotation's first node child"
                );
            }
            None => assert!(
                annotation.children().next().is_none(),
                "an annotation with a node child has a payload"
            ),
        }
    }
    if let Some(view) = BindingPattern::cast(node) {
        coverage.hit("BindingPattern");
        assert_same_node(view.syntax(), &ranged, source, "BindingPattern");
        let expected: Vec<GreenNode> = children
            .iter()
            .filter(|child| child.node.kind() == SyntaxKind::BindingElement)
            .map(|child| child.node.clone())
            .collect();
        assert_eq!(
            view.elements()
                .map(|element| element.syntax().clone())
                .collect::<Vec<_>>(),
            expected,
            "BindingPattern::elements must be the pattern's own binding elements"
        );
        assert_eq!(
            view.hole_count(),
            children
                .iter()
                .filter(|child| child.node.kind() == SyntaxKind::ArrayBindingHole)
                .count(),
            "BindingPattern::hole_count counts the pattern's own holes"
        );
    }
    if let Some(view) = BindingElement::cast(node) {
        coverage.hit("BindingElement");
        assert_same_node(view.syntax(), &ranged, source, "BindingElement");
    }
    if let Some(view) = SpreadElement::cast(node) {
        coverage.hit("SpreadElement");
        assert_same_node(view.syntax(), &ranged, source, "SpreadElement");
        assert_eq!(
            view.operand(),
            children.first().map(|child| child.node.clone()),
            "SpreadElement::operand is the spread's first child node"
        );
    }
    if let Some(view) = TaggedTemplate::cast(node) {
        coverage.hit("TaggedTemplate");
        assert_same_node(view.syntax(), &ranged, source, "TaggedTemplate");
        assert_eq!(
            view.tag(),
            children.first().map(|child| child.node.clone()),
            "TaggedTemplate::tag is the first child node"
        );
        assert_eq!(
            view.template(),
            children
                .iter()
                .find(|child| child.node.kind() == SyntaxKind::TemplateExpression)
                .map(|child| child.node.clone()),
            "TaggedTemplate::template is the template-expression child"
        );
    }
    if let Some(view) = EtsComponentExpression::cast(node) {
        coverage.hit("EtsComponentExpression");
        assert_same_node(view.syntax(), &ranged, source, "EtsComponentExpression");
        assert_eq!(
            view.call(),
            children
                .iter()
                .find(|child| child.node.kind() == SyntaxKind::CallExpression)
                .map(|child| child.node.clone()),
            "EtsComponentExpression::call is the call child"
        );
        assert_eq!(
            view.body(),
            children
                .iter()
                .find(|child| child.node.kind() == SyntaxKind::BlockStatement)
                .map(|child| child.node.clone()),
            "EtsComponentExpression::body is the trailing block child"
        );
        let call = children
            .iter()
            .find(|child| child.node.kind() == SyntaxKind::CallExpression)
            .expect("a component has a call child");
        assert_eq!(
            view.component(),
            first_significant_token(&call.node, call.range.start()).map(|(token, _)| token.text()),
            "EtsComponentExpression::component is the call's first significant token"
        );
    }
    if let Some(view) = TypeLiteral::at(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("TypeLiteral");
        assert_same_node(view.syntax(), &ranged, source, "TypeLiteral");
        assert_eq!(view.range(), ranged.range, "TypeLiteral::range");
        let expected: Vec<GreenNode> = children
            .iter()
            .filter(|child| TYPE_MEMBER_KINDS.contains(&child.node.kind()))
            .map(|child| child.node.clone())
            .collect();
        assert_eq!(
            view.members()
                .map(|member| member.syntax().clone())
                .collect::<Vec<_>>(),
            expected,
            "TypeLiteral::members must be the literal's own members in source order"
        );
    }
    if let Some(view) = TypeMember::cast(node) {
        coverage.hit("TypeMember");
        assert_same_node(view.syntax(), &ranged, source, "TypeMember");
        assert_eq!(view.kind(), node.kind());
    }
    if let Some(view) = GenericType::at(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("GenericType");
        assert_same_node(view.syntax(), &ranged, source, "GenericType");
        assert_eq!(view.range(), ranged.range, "GenericType::range");
        let types = ranged.children_of(TYPE_EXPR_KINDS);
        assert_eq!(
            view.base().map(|base| base.syntax().clone()),
            types.first().map(|child| child.node.clone()),
            "GenericType::base is the first type child"
        );
        assert_eq!(
            view.arguments()
                .map(|arg| arg.syntax().clone())
                .collect::<Vec<_>>(),
            types
                .iter()
                .skip(1)
                .map(|child| child.node.clone())
                .collect::<Vec<_>>(),
            "GenericType::arguments are the type children after the base"
        );
    }
    if let Some(view) = UnionType::at(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("UnionType");
        assert_same_node(view.syntax(), &ranged, source, "UnionType");
        assert_eq!(view.range(), ranged.range, "UnionType::range");
        assert_eq!(
            view.operands()
                .map(|operand| operand.syntax().clone())
                .collect::<Vec<_>>(),
            ranged
                .children_of(TYPE_EXPR_KINDS)
                .iter()
                .map(|child| child.node.clone())
                .collect::<Vec<_>>(),
            "UnionType::operands are every type child in source order"
        );
    }
    if let Some(view) = FunctionType::at(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("FunctionType");
        assert_same_node(view.syntax(), &ranged, source, "FunctionType");
        assert_eq!(view.range(), ranged.range, "FunctionType::range");
        check_callable(
            view.parameter_types()
                .map(|annotation| annotation.syntax().clone())
                .collect(),
            view.return_type().map(|ty| ty.syntax().clone()),
            ranged.clone(),
        );
    }
    if let Some(view) = ConstructorType::at(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("ConstructorType");
        assert_same_node(view.syntax(), &ranged, source, "ConstructorType");
        assert_eq!(view.range(), ranged.range, "ConstructorType::range");
        check_callable(
            view.parameter_types()
                .map(|annotation| annotation.syntax().clone())
                .collect(),
            view.constructed_type().map(|ty| ty.syntax().clone()),
            ranged.clone(),
        );
    }
    if let Some(view) = TypePredicate::at(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("TypePredicate");
        assert_same_node(view.syntax(), &ranged, source, "TypePredicate");
        assert_eq!(view.range(), ranged.range, "TypePredicate::range");
        assert_eq!(
            view.asserted_type().map(|ty| ty.syntax().clone()),
            ranged
                .children_of(TYPE_EXPR_KINDS)
                .last()
                .map(|child| child.node.clone()),
            "TypePredicate::asserted_type is the last type child"
        );
        assert_eq!(
            view.is_assertion(),
            ranged.has_direct_token("asserts"),
            "TypePredicate::is_assertion reads the `asserts` keyword token"
        );
    }
    if let Some(view) = ImportDeclaration::cast(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("ImportDeclaration");
        assert_same_node(view.node().syntax(), &ranged, source, "ImportDeclaration");
        check_import_view(&view, &ranged, source, ranged.text(source));
    }
    if let Some(view) = ExportClause::cast(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("ExportClause");
        assert_same_node(view.node().syntax(), &ranged, source, "ExportClause");
        check_export_view(&view, &ranged, source, ranged.text(source));
    }
    if let Some(view) = ExportAssignment::cast(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("ExportAssignment");
        assert_same_node(view.node().syntax(), &ranged, source, "ExportAssignment");
        assert_eq!(view.range(), ranged.range, "ExportAssignment::range");
        if let Some(identifier) = view.identifier() {
            assert_clause_token(
                &identifier,
                ranged.range,
                source,
                "export-assignment identifier",
                ranged.text(source),
            );
        }
    }
    if let Some(view) = MethodDecl::cast(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("MethodDecl");
        assert_same_node(view.node().syntax(), &ranged, source, "MethodDecl");
        assert_eq!(view.range(), ranged.range, "MethodDecl::range");
        if let Some(parameters) = view.parameters() {
            coverage.hit("MethodParamList");
            assert!(
                parameters.range().start() >= ranged.range.start()
                    && parameters.range().end() <= ranged.range.end(),
                "the parameter list lies inside its callable"
            );
            let mut previous_end = parameters.range().start();
            for parameter in parameters.parameters() {
                coverage.hit("MethodParameter");
                assert!(
                    parameter.range().start() >= previous_end
                        && parameter.range().end() <= parameters.range().end(),
                    "parameter slots are in source order inside the list"
                );
                previous_end = parameter.range().end();
                if let Some(binding) = parameter.binding() {
                    assert!(
                        parameter.range().contains_range(binding.range()),
                        "a parameter binding lies inside its slot"
                    );
                }
                if let Some(name) = parameter.name() {
                    assert!(
                        parameter.range().contains_range(name.range()),
                        "a parameter name lies inside its slot"
                    );
                }
                if let Some(annotation) = parameter.type_annotation() {
                    assert!(
                        parameter.range().contains_range(annotation.range()),
                        "a parameter annotation lies inside its slot"
                    );
                }
                if let Some(declared) = parameter.declared_name() {
                    coverage.hit("ParameterDeclaredName");
                    assert!(
                        parameter.range().contains_range(declared.range()),
                        "a declared name lies inside its slot"
                    );
                    if let Some(name) = parameter.name() {
                        assert_eq!(
                            name.text(),
                            declared.text(),
                            "a named binding is its slot's declared name"
                        );
                    }
                }
                if parameter.type_payload().is_some() {
                    coverage.hit("ParameterTypePayload");
                }
                if parameter.is_optional() {
                    let slot = &source[usize::from(parameter.range().start())
                        ..usize::from(parameter.range().end())];
                    assert!(
                        parameter.initializer().is_some() || slot.contains('?'),
                        "Parameter::is_optional is the slot's own `?`/`=` marker"
                    );
                }
            }
        }
        if let Some(ret) = view.signature_return_type() {
            coverage.hit("MethodSignatureReturn");
            assert!(
                ranged.range.contains_range(ret.range()),
                "the return payload lies inside its callable"
            );
            if let Some(annotation) = view.return_type() {
                assert!(
                    annotation.range().contains_range(ret.range()),
                    "the payload is the return annotation's own first node child"
                );
            }
        }
        if view.has_brace_body() {
            coverage.hit("MethodBraceBody");
        }
        if let Some(body) = view.body() {
            assert!(
                view.has_brace_body(),
                "a matched body is a brace body: {label}",
                label = ranged.text(source)
            );
            assert!(
                body.range().end() <= ranged.range.end(),
                "the body lies inside its callable"
            );
        }
    }
    if let Some(view) = ContainerDecl::cast(NodeRef::new(node, ranged.range.start())) {
        let label = match view.kind() {
            SyntaxKind::StructDeclaration => "StructDecl",
            SyntaxKind::ClassDeclaration => "ClassDecl",
            SyntaxKind::InterfaceDeclaration => "InterfaceDecl",
            _ => unreachable!("ContainerDecl only casts the three families"),
        };
        coverage.hit(label);
        assert_same_node(view.node().syntax(), &ranged, source, label);
        if let Some(name) = view.name() {
            assert_clause_token(
                &name,
                ranged.range,
                source,
                "container declaration name",
                ranged.text(source),
            );
        }
        let header = view.header_range();
        assert_eq!(header.start(), ranged.range.start(), "{label} header start");
        assert!(header.end() <= ranged.range.end(), "{label} header end");
        let body = view.body();
        let body_range = body.as_ref().map(|body| body.range());
        if let Some(body) = body_range {
            assert!(body.start() >= header.start(), "{label} body after header");
            assert!(body.end() <= ranged.range.end(), "{label} body inside node");
        }
        let signature = view.signature_text();
        assert!(!signature.is_empty(), "{label} signature is not empty");
        assert!(
            signature.contains(match view.kind() {
                SyntaxKind::StructDeclaration => "struct",
                SyntaxKind::ClassDeclaration => "class",
                SyntaxKind::InterfaceDeclaration => "interface",
                _ => unreachable!("ContainerDecl only casts the three families"),
            }),
            "{label} signature contains its declaration keyword: {signature}"
        );
        if let Some(name) = view.name() {
            assert!(
                signature.contains(name.text()),
                "{label} signature contains the declared name: {signature}"
            );
        }
        let expected: Vec<GreenNode> = children
            .iter()
            .filter(|child| {
                body_range.is_some_and(|body| {
                    child.range.start() >= body.start() && child.range.end() <= body.end()
                })
            })
            .map(|child| child.node.clone())
            .collect();
        let members: Vec<ViewMember> = view.members();
        assert_eq!(
            members
                .iter()
                .map(|member| member.node().syntax().clone())
                .collect::<Vec<_>>(),
            expected,
            "{label}::members must be every node of the body, in source order"
        );
        for member in &members {
            coverage.hit("ContainerMember");
            coverage.hit(match member.kind() {
                MemberKind::Field => "MemberField",
                MemberKind::Method => "MemberMethod",
                MemberKind::Constructor => "MemberConstructor",
                MemberKind::GetAccessor => "MemberGetAccessor",
                MemberKind::SetAccessor => "MemberSetAccessor",
                MemberKind::IndexSignature => "MemberIndexSignature",
                MemberKind::CallSignature => "MemberCallSignature",
                MemberKind::ConstructSignature => "MemberConstructSignature",
                MemberKind::Other => "MemberOther",
            });
            let member_range = member.node().range();
            if let Some(body) = body_range {
                assert!(
                    body.start() <= member_range.start() && member_range.end() <= body.end(),
                    "{label} member range inside the body"
                );
            }
        }
        for entry in view.heritage() {
            coverage.hit("HeritageEntry");
            assert!(
                header.start() <= entry.range().start() && entry.range().end() <= header.end(),
                "{label} heritage entry inside the header"
            );
            match entry.relation() {
                HeritageRelation::Extends | HeritageRelation::Implements => {}
            }
            if let Some(name) = entry.name() {
                assert!(
                    entry.range().start() <= name.range().start()
                        && name.range().end() <= entry.range().end(),
                    "{label} heritage name inside its entry"
                );
            }
        }
        let parameters = view.type_parameters();
        if let Some(range) = parameters.range() {
            coverage.hit("TypeParamList");
            assert!(
                range.end() <= header.end(),
                "{label} type parameters inside the header"
            );
        }
        for parameter in parameters.params() {
            coverage.hit("TypeParam");
            assert!(
                parameter.range().start() <= parameter.name().range().start()
                    && parameter.name().range().end() <= parameter.range().end(),
                "{label} type parameter name inside its range"
            );
        }
    }
    if let Some(head) = MemberHead::cast(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("MemberHead");
        assert_clause_token(
            &head.name_token(),
            ranged.range,
            source,
            "member head name",
            ranged.text(source),
        );
        if let Some(type_range) = head.type_range() {
            assert!(
                ranged.range.start() <= type_range.start()
                    && type_range.end() <= ranged.range.end(),
                "member annotation payload inside the member"
            );
        }
    }
    if let Some(view) = SourceFile::cast(node) {
        coverage.hit("SourceFile");
        assert_same_node(view.syntax(), &ranged, source, "SourceFile");
        let expected: Vec<GreenNode> = children
            .iter()
            .filter(|child| child.node.kind().is_declaration())
            .map(|child| child.node.clone())
            .collect();
        assert_eq!(
            view.declarations()
                .map(|declaration| declaration.syntax().clone())
                .collect::<Vec<_>>(),
            expected,
            "SourceFile::declarations are the file's own declarations"
        );
        for export in view.anonymous_default_exports() {
            coverage.hit("AnonymousDefaultExport");
            let range = export.range();
            assert!(
                ranged.range.contains_range(range),
                "the default export span lies inside the file"
            );
            let text = &source[usize::from(range.start())..usize::from(range.end())];
            assert!(
                text.starts_with("export default"),
                "the recorded span starts at the export prefix: {text:?}"
            );
            let statement = export.statement();
            assert!(
                range.start() <= statement.range().start()
                    && statement.range().end() <= range.end(),
                "the expression statement lies inside the recorded span"
            );
            if let Some(identifier) = export.identifier() {
                assert_clause_token(
                    &identifier,
                    statement.range(),
                    source,
                    "anonymous default export identifier",
                    text,
                );
            }
        }
    }
    if let Some(view) = FunctionDecl::cast(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("FunctionDecl");
        assert_same_node(view.node().syntax(), &ranged, source, "FunctionDecl");
        assert_eq!(view.range(), ranged.range, "FunctionDecl::range");
        if let Some(name) = view.name() {
            assert_clause_token(
                &name,
                ranged.range,
                source,
                "function declaration name",
                ranged.text(source),
            );
        }
        assert_eq!(
            view.is_anonymous(),
            view.name().is_none(),
            "FunctionDecl::is_anonymous"
        );
        let header = view.header_range();
        assert_eq!(
            header.start(),
            ranged.range.start(),
            "FunctionDecl header start"
        );
        assert!(
            header.end() <= ranged.range.end(),
            "FunctionDecl header end"
        );
        if let Some(body) = view.body_range() {
            assert_eq!(header.end(), body.start(), "the header ends at the body");
            assert!(
                body.end() <= ranged.range.end(),
                "the body lies inside the node"
            );
        }
        let signature = view.signature_text();
        assert!(
            signature.contains("function"),
            "the signature contains its keyword: {signature}"
        );
        if let Some(name) = view.name() {
            assert!(
                signature.contains(name.text()),
                "the signature contains the declared name: {signature}"
            );
        }
        if let Some(parameters) = view.parameters() {
            for parameter in parameters.parameters() {
                assert!(
                    header.contains_range(parameter.range()),
                    "a parameter lies inside the header"
                );
            }
        }
    }
    if let Some(view) = ModuleDecl::cast(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("ModuleDecl");
        assert_same_node(view.node().syntax(), &ranged, source, "ModuleDecl");
        assert_eq!(view.range(), ranged.range, "ModuleDecl::range");
        assert_eq!(
            view.kind().syntax_kind(),
            node.kind(),
            "ModuleDecl::kind must be the node's own kind"
        );
        assert_eq!(
            view.spaces(),
            arkts_lsp::syntax::typed_ast::declarations::DeclarationSpaces::for_kind(node.kind()),
            "ModuleDecl::spaces is the one declaration-space table"
        );
        if let Some(name) = view.name() {
            assert_clause_token(
                &name,
                ranged.range,
                source,
                "module declaration name",
                ranged.text(source),
            );
            assert_eq!(view.name_range(), name.range(), "ModuleDecl::name_range");
        }
        if let Some(body) = view.body_range() {
            assert!(
                ranged.range.contains_range(body),
                "ModuleDecl::body lies inside the node"
            );
            assert_eq!(body.start(), view.body_range().expect("body").start());
        }
        assert!(
            !view.signature_text().is_empty() || ranged.text(source).is_empty(),
            "ModuleDecl::signature_text is never empty for a non-empty node"
        );
        for declarator in view.declarators() {
            assert!(
                ranged.range.contains_range(declarator.range()),
                "a declarator lies inside the declaration"
            );
            if let Some(name) = declarator.name() {
                assert_eq!(
                    declarator.name_range(),
                    name.range(),
                    "VariableDeclarator::name_range"
                );
                assert!(
                    declarator.range().contains_range(name.range()),
                    "a declarator name lies inside its declarator"
                );
            }
        }
        assert_eq!(
            view.variable_kind().is_some(),
            view.kind() == ModuleDeclKind::Variable,
            "only a variable statement answers a variable keyword"
        );
    }
    if let Some(view) = MemberBody::cast(NodeRef::new(node, ranged.range.start())) {
        coverage.hit("MemberBody");
        assert_same_node(view.node().syntax(), &ranged, source, "MemberBody");
        assert_eq!(view.range(), ranged.range, "MemberBody::range");
        let mut previous: Option<TextRange> = None;
        let mut heads = 0usize;
        for head in view.members() {
            heads += 1;
            let member = head.node();
            assert!(
                ranged.range.contains_range(member.range()),
                "MemberBody::members must stay inside the body node"
            );
            assert!(
                previous.is_none_or(|previous| previous.end() <= member.range().start()),
                "MemberBody::members must be in source order without overlap"
            );
            previous = Some(member.range());
            assert!(
                member.range().contains_range(head.name_range()),
                "a member name lies inside its member"
            );
            assert_eq!(
                head.type_range(),
                head.type_annotation().map(|payload| payload.range()),
                "the annotation range is its payload's range"
            );
            if let Some(payload) = head.type_annotation() {
                assert_ne!(
                    payload.syntax().kind(),
                    SyntaxKind::TypeAnnotation,
                    "the payload is the annotation's type node, never the annotation"
                );
                assert_eq!(
                    payload.range(),
                    annotation_payload(&member)
                        .expect("the same payload through the view")
                        .range(),
                    "the annotation payload is one reading"
                );
            }
        }
        assert_eq!(heads, view.members().count(), "members() is deterministic");
    }
}

/// The parameter/return halves shared by function and constructor types.
fn check_callable(parameters: Vec<GreenNode>, result: Option<GreenNode>, ranged: Ranged) {
    let children = ranged.children();
    assert_eq!(
        parameters,
        children
            .iter()
            .filter(|child| child.node.kind() == SyntaxKind::TypeAnnotation)
            .map(|child| child.node.clone())
            .collect::<Vec<_>>(),
        "the parameter types are the node's own annotation children"
    );
    let types = ranged.children_of(TYPE_EXPR_KINDS);
    assert_eq!(
        result,
        types.last().map(|child| child.node.clone()),
        "the result type is the last type child"
    );
    // Ranges increase with source order for every ordered accessor.
    let ranges: Vec<TextRange> = children.iter().map(|child| child.range).collect();
    for pair in ranges.windows(2) {
        assert!(
            pair[0].end() <= pair[1].start(),
            "child ranges must not overlap and must be in source order"
        );
    }
}

/// The corpus-wide sweep.
fn sweep(source: &str, coverage: &mut Coverage) {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert_eq!(
        parsed.green.text(),
        source,
        "the lossless CST must reconstruct its input"
    );
    for ranged in all_nodes(&parsed.green) {
        check_node(ranged, source, coverage);
    }
}

#[test]
fn typed_views_agree_with_the_green_cst_over_the_positive_corpus() {
    let sources = corpus_sources();
    assert!(
        sources.len() >= 149,
        "the positive corpus shrank: {} cases",
        sources.len()
    );
    let mut coverage = Coverage::default();
    for source in &sources {
        sweep(source, &mut coverage);
    }
    for source in SHAPES {
        sweep(source, &mut coverage);
    }
    // Every view must be exercised. The exact number of views each cast
    // produced over the corpus + shapes,
    // was measured when the contract was written: a corpus, parser or view
    // change that stops producing a shape fails here instead of emptying the
    // sweep, and a new shape must raise the number explicitly.
    for (name, minimum) in [
        ("SourceFile", 163),
        ("Declaration", 352),
        ("TypeExpr", 376),
        ("TypeAnnotation", 224),
        ("TypeMember", 12),
        ("TypeLiteral", 6),
        ("GenericType", 26),
        ("UnionType", 7),
        ("FunctionType", 8),
        ("ConstructorType", 2),
        ("TypePredicate", 1),
        ("BindingPattern", 148),
        ("BindingElement", 11),
        ("SpreadElement", 4),
        ("TaggedTemplate", 4),
        ("EtsComponentExpression", 48),
        ("ImportDeclaration", 10),
        ("ExportClause", 9),
        ("ExportAssignment", 1),
        ("StructDecl", 51),
        ("ClassDecl", 13),
        ("InterfaceDecl", 6),
        ("ContainerMember", 157),
        ("MemberField", 62),
        ("MemberMethod", 77),
        ("MemberConstructor", 3),
        ("MemberGetAccessor", 4),
        ("MemberSetAccessor", 4),
        ("MemberIndexSignature", 3),
        ("MemberCallSignature", 2),
        ("MemberConstructSignature", 2),
        ("HeritageEntry", 8),
        ("TypeParamList", 3),
        ("TypeParam", 4),
        ("MemberHead", 118),
        ("FunctionDecl", 39),
        ("AnonymousDefaultExport", 4),
        ("ModuleDecl", 92),
        ("MemberBody", 76),
        ("MethodDecl", 134),
        ("MethodParamList", 134),
        ("MethodParameter", 55),
        ("MethodSignatureReturn", 66),
        ("MethodBraceBody", 115),
        ("ParameterDeclaredName", 55),
        ("ParameterTypePayload", 54),
        ("AnnotationPayloadOf", 248),
    ] {
        coverage.at_least(name, minimum);
    }
}

#[test]
fn the_contract_fails_when_a_view_reports_a_different_node() {
    // The mutation this test file is built to catch, spelled out as a shape:
    // `EtsComponentExpression::body` must be the *block*, never the call, and
    // the two carry different texts and ranges. A view that returned the wrong
    // node would pass a kind-only check but not the text/range agreement the
    // sweep asserts for every view.
    let source = "@Component\nstruct Page { build() { Column({ space: 8 }) { Text('hi') } } }";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let component = all_nodes(&parsed.green)
        .into_iter()
        .find(|ranged| ranged.node.kind() == SyntaxKind::EtsComponentExpression)
        .expect("a component expression");
    let view = EtsComponentExpression::cast(&component.node).expect("typed view");
    assert_eq!(
        view.body().map(|node| node.text()).as_deref(),
        Some("{ Text('hi') }")
    );
    assert_ne!(
        view.body().map(|node| node.text()),
        view.call().map(|node| node.text()),
        "the block and the call are different nodes with different ranges"
    );
    assert_eq!(
        component
            .children()
            .iter()
            .filter(|child| child.node.kind() == SyntaxKind::BlockStatement)
            .count(),
        1,
        "exactly one block child, so the accessor cannot be ambiguous"
    );
}

// positioned declaration views over the existing, sometimes flat CST.
use arkts_lsp::syntax::typed_ast::declarations::{
    AccessorKind as ViewAccessorKind, AnonymousDefaultExport, ClassDecl, DeclarationSpaces,
    FunctionDecl, Member, MethodDecl, StructDecl, overload_groups,
};

fn declaration_nodes(root: &GreenNode) -> Vec<NodeRef> {
    let mut stack = vec![NodeRef::new(root, TextPosition::new(0))];
    let mut nodes = Vec::new();
    while let Some(node) = stack.pop() {
        let mut children: Vec<_> = node.children().collect();
        children.reverse();
        stack.extend(children);
        nodes.push(node);
    }
    nodes
}

fn slice_range(source: &str, range: TextRange) -> &str {
    &source[usize::from(range.start())..usize::from(range.end())]
}

#[test]
fn declaration_views_expose_members_signatures_and_exact_unicode_ranges() {
    let source = "// 😀\r\n@Component({ label: '页面' })\r\nexport struct 页面 {\r\n @State count: number = 0;\r\n @Builder run<T>(value: T, other: string = 'x'): void { Text(other) }\r\n get size(): number { return this.count; }\r\n set size(value: number) { this.count = value; }\r\n get() {}\r\n build() {}\r\n}";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let declaration = declaration_nodes(&parsed.green)
        .into_iter()
        .find_map(StructDecl::cast)
        .unwrap();
    assert_eq!(declaration.name().unwrap().text(), "页面");
    assert_eq!(
        slice_range(source, declaration.name().unwrap().range()),
        "页面"
    );
    let decorator = declaration.decorators().next().unwrap();
    assert_eq!(decorator.name().unwrap().text(), "Component");
    assert_eq!(
        slice_range(source, decorator.arguments().unwrap().range()),
        "({ label: '页面' })"
    );
    let field = declaration.fields().next().unwrap();
    assert_eq!(field.name().unwrap().text(), "count");
    assert_eq!(
        field.decorators().next().unwrap().name().unwrap().text(),
        "State"
    );
    assert_eq!(
        slice_range(source, field.type_annotation().unwrap().range()),
        ": number"
    );
    assert_eq!(
        slice_range(source, field.initializer().unwrap().range()),
        "0"
    );
    let methods: Vec<_> = declaration.methods().collect();
    assert_eq!(
        methods
            .iter()
            .map(|m| m.name().unwrap().text().to_string())
            .collect::<Vec<_>>(),
        ["run", "get", "build"].map(str::to_string)
    );
    let run = methods[0].clone();
    let parameters: Vec<_> = run.parameters().unwrap().parameters().collect();
    assert_eq!(parameters.len(), 2);
    assert_eq!(parameters[0].name().unwrap().text(), "value");
    assert_eq!(
        slice_range(source, parameters[0].type_annotation().unwrap().range()),
        ": T"
    );
    assert_eq!(
        slice_range(source, parameters[1].initializer().unwrap().range()),
        "'x'"
    );
    assert_eq!(
        slice_range(source, run.return_type().unwrap().range()),
        ": void"
    );
    assert_eq!(
        slice_range(source, run.body().unwrap().range()),
        "{ Text(other) }"
    );
    let accessors: Vec<_> = declaration.accessors().collect();
    assert_eq!(
        accessors.iter().map(|a| a.kind()).collect::<Vec<_>>(),
        [ViewAccessorKind::Get, ViewAccessorKind::Set]
    );
    assert_eq!(accessors[0].name().unwrap().text(), "size");
    assert!(accessors[1].method().parameters().is_some());
    let members: Vec<_> = declaration.members().collect();
    assert_eq!(members.len(), 6);
    assert!(
        members
            .windows(2)
            .all(|pair| pair[0].node().range().end() <= pair[1].node().range().start())
    );
    assert!(matches!(members[0], Member::Field(_)));
    assert!(matches!(members[2], Member::Accessor(_)));
    assert_eq!(
        slice_range(source, declaration.body().unwrap().range()),
        &source[source.find("{\r\n @State").unwrap()..]
    );
}

/// Every callable member of `source`, in source order, cast by the member
/// position view.
fn method_views(source: &str) -> Vec<MethodDecl> {
    declaration_nodes(&parse_with_config(source, ParseConfig::arkts()).green)
        .into_iter()
        .filter_map(MethodDecl::cast)
        .collect()
}

fn only_method(source: &str) -> MethodDecl {
    let mut methods = method_views(source);
    assert_eq!(methods.len(), 1, "{source}");
    methods.pop().expect("the callable")
}

#[test]
fn signature_slots_report_optional_rest_and_declared_names() {
    let source =
        "class Store { constructor(private value: number, count?: number, ...rest: string[]) {} }";
    let method = only_method(source);
    let parameters = method.parameters().expect("a parameter list");
    let slots: Vec<_> = parameters.parameters().collect();
    assert_eq!(
        slots
            .iter()
            .map(|slot| slot.name().unwrap().text().to_string())
            .collect::<Vec<_>>(),
        ["value", "count", "rest"]
    );
    assert!(!slots[0].is_optional() && !slots[0].is_rest());
    assert_eq!(
        slice_range(source, slots[0].type_annotation().unwrap().range()),
        ": number"
    );
    assert!(slots[1].is_optional() && !slots[1].is_rest());
    assert_eq!(
        slice_range(source, slots[1].type_annotation().unwrap().range()),
        ": number"
    );
    assert!(slots[2].is_rest() && !slots[2].is_optional());
    assert!(
        slots
            .windows(2)
            .all(|pair| pair[0].range().end() <= pair[1].range().start()),
        "slots are in source order"
    );
}

#[test]
fn a_defaulted_or_destructured_slot_stays_one_slot() {
    // Both commas inside the function-typed annotation and the arrow default
    // are inside child nodes, and the destructured pattern's own comma is
    // inside the pattern: the list has two slots, not five.
    let source = "class Store { constructor(callback: (a: number, b: number) => void = (a, b) => a, { x, y }: Point = fallback) {} }";
    let method = only_method(source);
    let slots: Vec<_> = method
        .parameters()
        .expect("a parameter list")
        .parameters()
        .collect();
    assert_eq!(slots.len(), 2);
    assert_eq!(slots[0].name().unwrap().text(), "callback");
    assert!(slots[0].is_optional());
    assert_eq!(
        slice_range(source, slots[0].initializer().unwrap().range()),
        "(a, b) => a"
    );
    // A destructuring binding contributes no name, and a default still marks
    // the slot optional.
    assert!(slots[1].name().is_none());
    assert_eq!(
        slots[1].binding().unwrap().syntax().kind(),
        SyntaxKind::ObjectBindingPattern
    );
    assert!(slots[1].is_optional());
}

#[test]
fn a_parameter_decorator_stays_inside_its_slot() {
    let source = "class Store { constructor(@Decorate(1, 2) value: number, other?: string) {} }";
    let method = only_method(source);
    let slots: Vec<_> = method
        .parameters()
        .expect("a parameter list")
        .parameters()
        .collect();
    assert_eq!(slots.len(), 2, "a decorator is not a parameter of its own");
    assert_eq!(slots[0].name().unwrap().text(), "value");
    assert_eq!(
        slots[0].decorators().next().unwrap().name().unwrap().text(),
        "Decorate"
    );
    assert!(!slots[0].is_optional());
    assert_eq!(slots[1].name().unwrap().text(), "other");
    assert!(slots[1].is_optional());
}

/// A decorator's **argument list** is not part of the parameter's own run.
///
/// The parser keeps that list as flat tokens of the callable node
/// (`parse_decorators` skips the balanced group without building a node), so a
/// `...`/`=`/`?` inside it used to reach `Parameter::is_rest`/`is_optional`/
/// `initializer`. Those answer the slot after its decorator prefix, and the
/// parameter's own markers still work (the last three shapes).
#[test]
fn decorator_arguments_are_not_parameter_markers() {
    for (source, name, rest, optional) in [
        (
            "class A { constructor(@Dec(...xs) value: number) {} }",
            "value",
            false,
            false,
        ),
        (
            "class A { constructor(@Dec(a = 1) value: number) {} }",
            "value",
            false,
            false,
        ),
        (
            "class A { constructor(@Dec(cond ? 1 : 2) value: number) {} }",
            "value",
            false,
            false,
        ),
        (
            "class A { constructor(@Dec({ x: 1 }) value: number) {} }",
            "value",
            false,
            false,
        ),
        (
            "class A { constructor(@Dec(a = 1) value?: number) {} }",
            "value",
            false,
            true,
        ),
        (
            "class A { constructor(@Dec(a = 1) ...values: number[]) {} }",
            "values",
            true,
            false,
        ),
        (
            "class A { constructor(...rest: number[]) {} }",
            "rest",
            true,
            false,
        ),
        (
            "class A { constructor(value?: number) {} }",
            "value",
            false,
            true,
        ),
        (
            "class A { constructor(value = 1) {} }",
            "value",
            false,
            true,
        ),
    ] {
        let method = only_method(source);
        let slots: Vec<_> = method
            .parameters()
            .expect("a parameter list")
            .parameters()
            .collect();
        assert_eq!(slots.len(), 1, "{source}");
        assert_eq!(slots[0].name().unwrap().text(), name, "{source}");
        assert_eq!(
            (slots[0].is_rest(), slots[0].is_optional()),
            (rest, optional),
            "{source}"
        );
    }
    // The initializer is the slot's own `=` only.
    let method = only_method("class A { constructor(@Dec(a = 1) value: number) {} }");
    let slot = method
        .parameters()
        .expect("a parameter list")
        .parameters()
        .next()
        .expect("the parameter");
    assert!(
        slot.initializer().is_none(),
        "a decorator argument is not the slot's initializer"
    );
    let method = only_method("class A { constructor(value = 1) {} }");
    assert_eq!(
        slice_range(
            "class A { constructor(value = 1) {} }",
            method
                .parameters()
                .expect("a parameter list")
                .parameters()
                .next()
                .expect("the parameter")
                .initializer()
                .expect("the slot's initializer")
                .range()
        ),
        "1"
    );
}

/// `has_brace_body` reads only the slots **after** the parameter list, so a `{`
/// inside a **parameter decorator's** argument list — which the parser keeps as
/// flat tokens of the callable node — is not a body brace.
///
/// This corrects the answer the batch pinned: that test asserted the
/// decorator argument's `{` was the historical body marker, so the overload
/// split read a bodyless signature carrying such a decorator as an
/// implementation. The migration keeps the same overload-split contract
/// (`implementation` = a real body slot) and fixes the marker; the change is
/// intentional and the diagnostic behaviour of the decorated shape is pinned in
/// `analysis::body`'s member-surface oracle.
#[test]
fn has_brace_body_reads_only_the_body_slot_after_the_parameter_list() {
    // A decorator argument's `{` is not the body slot.
    assert!(!only_method("class A { m(@Dec({ x: 1 }) value: number): void; }").has_brace_body());
    assert!(!only_method("class A { m(@Dec(x) value: number): void; }").has_brace_body());
    // A body after the parameter list is still the marker.
    assert!(only_method("class A { m(value: number) {} }").has_brace_body());
    assert!(only_method("class A { m(@Dec({ x: 1 }) value: number): void {} }").has_brace_body());
    assert!(
        only_method("class A { constructor(@Dec({ x: 1 }) value: number) {} }").has_brace_body()
    );
    // A return type literal is a node child, not a direct token; a bodyless
    // signature that returns one has no body slot.
    assert!(!only_method("class A { m(): { value: number }; }").has_brace_body());
    assert!(
        only_method("class A { m(): { value: number } { return { value: 1 }; } }").has_brace_body()
    );
    // A parameter default initializer's braces likewise live before the body
    // slot (and inside its expression node).
    assert!(!only_method("class A { m(value = { x: 1 }): void; }").has_brace_body());
    assert!(only_method("class A { m(value = { x: 1 }): void {} }").has_brace_body());
    // No closed parameter list: no body slot to read, so fail closed as a
    // signature even though a stray `{` token follows.
    assert!(!only_method("class A { m(value: number: void { }").has_brace_body());
}

#[test]
fn signature_return_type_is_the_annotation_payload_and_brace_body_is_the_marker() {
    let source = "class Store { load(): { value: string } { return { value: '' }; } save(value: string): void; }";
    let methods = method_views(source);
    assert_eq!(
        methods
            .iter()
            .map(|method| method.name().unwrap().text().to_string())
            .collect::<Vec<_>>(),
        ["load", "save"]
    );
    // The return type is the annotation's payload, never the annotation itself
    // and never a parameter's type.
    assert_eq!(
        slice_range(source, methods[0].signature_return_type().unwrap().range()),
        "{ value: string }"
    );
    assert_eq!(
        slice_range(source, methods[0].return_type().unwrap().range()),
        ": { value: string }"
    );
    assert_eq!(
        slice_range(source, methods[1].signature_return_type().unwrap().range()),
        "void"
    );
    // An empty body is still a body: the marker is the brace token the parser
    // flattens the statements beside.
    assert!(methods[0].has_brace_body());
    assert!(!methods[1].has_brace_body());
    for source in [
        "class Store { load() {} }",
        "class Store { load(a: number) {} }",
        "class Store { get value(): number { return 1 } }",
    ] {
        assert!(only_method(source).has_brace_body(), "{source}");
    }
    for source in [
        "class Store { load(); }",
        "class Store { load(a: number",
        "class Store { load(a: number): void; }",
    ] {
        let method = only_method(source);
        assert!(!method.has_brace_body(), "{source}");
    }
    // A truncated signature has no return payload, and a parameter annotation
    // is not one either.
    assert!(
        only_method("class Store { load(a: number")
            .signature_return_type()
            .is_none()
    );
    assert!(
        only_method("class Store { load(a: number) {} }")
            .signature_return_type()
            .is_none()
    );
}

#[test]
fn parameter_views_keep_patterns_nested_commas_and_decorators_separate() {
    let source = "class Store { constructor(@Decorate(1, 2) public value: number, {x, y}: Point, callback: (a: number, b: number) => void = (a, b) => a) {} }";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let class = declaration_nodes(&parsed.green)
        .into_iter()
        .find_map(ClassDecl::cast)
        .unwrap();
    assert_eq!(class.name().unwrap().text(), "Store");
    let constructor = class.methods().next().unwrap();
    let parameters: Vec<_> = constructor.parameters().unwrap().parameters().collect();
    assert_eq!(parameters.len(), 3);
    assert_eq!(parameters[0].name().unwrap().text(), "value");
    assert_eq!(
        parameters[0]
            .decorators()
            .next()
            .unwrap()
            .name()
            .unwrap()
            .text(),
        "Decorate"
    );
    assert!(parameters[1].name().is_none());
    assert_eq!(
        parameters[1].binding().unwrap().syntax().kind(),
        SyntaxKind::ObjectBindingPattern
    );
    assert!(parameters[2].initializer().is_some());
    assert_eq!(class.fields().count(), 0);
    assert_eq!(class.accessors().count(), 0);
    assert_eq!(
        slice_range(source, constructor.body().unwrap().range()),
        "{}"
    );
}

#[test]
fn partial_declarations_and_missing_children_are_safe_views() {
    for source in [
        "struct",
        "struct S",
        "struct S {",
        "struct S { build(",
        "struct S { @",
        "class C { field; m(); }",
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        for node in declaration_nodes(&parsed.green) {
            if let Some(declaration) = StructDecl::cast(node.clone()) {
                let _ = declaration.name();
                let _ = declaration.decorators().count();
                for member in declaration.members() {
                    assert!(member.node().range().end() <= declaration.range().end());
                    match member {
                        Member::Field(field) => {
                            let _ = (field.name(), field.type_annotation(), field.initializer());
                        }
                        Member::Method(method) => {
                            let _ = (method.name(), method.return_type(), method.body());
                            if let Some(parameters) = method.parameters() {
                                let _ = parameters.parameters().count();
                            }
                        }
                        Member::Accessor(accessor) => {
                            let _ = accessor.name();
                        }
                        Member::Constructor(_)
                        | Member::IndexSignature(_)
                        | Member::CallSignature(_)
                        | Member::ConstructSignature(_)
                        | Member::Other(_) => (),
                    }
                }
            }
            if let Some(class) = ClassDecl::cast(node) {
                let field = class.fields().next().unwrap();
                assert!(field.type_annotation().is_none());
                assert!(field.initializer().is_none());
                let method = class.methods().next().unwrap();
                assert!(method.body().is_none());
                assert!(method.return_type().is_none());
                assert_eq!(method.parameters().unwrap().parameters().count(), 0);
            }
        }
    }
}

#[test]
fn computed_members_and_literal_names_do_not_fabricate_identifiers() {
    let source = "class C { [key]: number; 'literal': string; [key]() {} constructor {} }";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let class = declaration_nodes(&parsed.green)
        .into_iter()
        .find_map(ClassDecl::cast)
        .unwrap();
    let fields: Vec<_> = class.fields().collect();
    assert!(fields[0].name().is_none());
    assert_eq!(fields[1].name().unwrap().text(), "'literal'");
    assert!(class.methods().next().unwrap().name().is_none());
}

#[test]
fn positions_distinguish_reused_nodes_and_views_do_not_own_them() {
    let parsed = parse_with_config("struct S { value: number; }", ParseConfig::arkts());
    let node = declaration_nodes(&parsed.green)
        .into_iter()
        .find_map(StructDecl::cast)
        .unwrap();
    let first = node.fields().next().unwrap().node();
    let second = NodeRef::new(
        first.syntax(),
        first.range().start() + TextPosition::new(100),
    );
    assert!(
        first.syntax().is_same_node(second.syntax()),
        "both views name the same arena slot, whatever their addresses"
    );
    assert_ne!(first.range(), second.range());
    assert_eq!(
        second.range().start() - first.range().start(),
        TextPosition::new(100)
    );
    assert!(std::mem::size_of::<StructDecl>() <= 4 * std::mem::size_of::<usize>());
}

#[test]
fn production_builder_ownership_uses_positioned_declaration_views() {
    use arkts_lsp::analysis::arkui::ArkUiHir;
    let source = "@Component({ label: 'struct Fake' }) export struct 页面 { @Builder render() { Text('x') } build() {} } class Other { @Builder render() {} }";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let hir = ArkUiHir::lower(&parsed, ParseConfig::arkts());
    assert_eq!(
        hir.builder_defs()
            .iter()
            .map(|d| d.owner.as_deref())
            .collect::<Vec<_>>(),
        [Some("页面"), Some("Other")]
    );
}

#[test]
fn positioned_child_walk_distinguishes_actual_shared_subtrees_without_ownership() {
    let parsed = parse_with_config("struct S { field: number; }", ParseConfig::arkts());
    let shared = parsed
        .green
        .children()
        .iter()
        .find_map(|e| match e {
            GreenElement::Node(node) if node.kind() == SyntaxKind::StructDeclaration => {
                Some(node.clone())
            }
            _ => None,
        })
        .unwrap();
    let root =
        GreenNode::with_children(SyntaxKind::SourceFile, vec![shared.clone(), shared.clone()]);
    let children: Vec<_> = NodeRef::new(&root, TextPosition::new(0))
        .children()
        .collect();
    // Sharing is now a property of the storage, not of a per-subtree refcount:
    // the two children name the same arena slot, so both views see one subtree
    // and neither of them owns a copy.
    assert_eq!(children.len(), 2);
    assert!(children[0].syntax().is_same_node(children[1].syntax()));
    assert_eq!(children[0].range().end(), children[1].range().start());
    let declarations: Vec<_> = children
        .iter()
        .cloned()
        .filter_map(StructDecl::cast)
        .collect();
    for declaration in declarations {
        assert!(declaration.node().ast::<Declaration>().is_some());
        let annotation = declaration
            .fields()
            .next()
            .unwrap()
            .type_annotation()
            .unwrap();
        assert!(annotation.ast::<TypeAnnotation>().unwrap().ty().is_some());
    }
    assert!(
        children[0].syntax().is_same_node(&shared),
        "the rebuilt root names the parse's own slot, so the views see one subtree \
         and no copy of it"
    );
    drop(root);
    assert_eq!(
        shared.text(),
        "struct S { field: number; }",
        "the rebuilt root borrowed the parse's storage; dropping it releases \
         nothing the parse still reads"
    );
}

#[test]
fn nested_declaration_views_preserve_source_context_on_a_deep_body() {
    let source = format!(
        "namespace N {{ @Component struct Outer {{ field = class {{}}; @Builder render() {{ {} }} build() {{}} }} }}",
        "value".to_owned() + &".field".repeat(3000)
    );
    let parsed = parse_with_config(&source, ParseConfig::arkts());
    let declarations = declaration_nodes(&parsed.green);
    let outer = declarations.into_iter().find_map(StructDecl::cast).unwrap();
    assert_eq!(outer.name().unwrap().text(), "Outer");
    assert_eq!(outer.fields().count(), 1);
    assert_eq!(outer.methods().count(), 2);
    let hir = arkts_lsp::analysis::arkui::ArkUiHir::lower(&parsed, ParseConfig::arkts());
    assert_eq!(hir.builder_defs()[0].owner.as_deref(), Some("Outer"));
}

#[test]
fn missing_decorator_names_keep_arguments_and_following_member_names() {
    let source = "@() struct S { @() field: number; @() build() {} }";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert!(!parsed.errors.is_empty());
    let declaration = declaration_nodes(&parsed.green)
        .into_iter()
        .find_map(StructDecl::cast)
        .unwrap();
    let decorator = declaration.decorators().next().unwrap();
    assert!(decorator.name().is_none());
    assert_eq!(slice_range(source, decorator.range()), "@()");
    assert_eq!(
        slice_range(source, decorator.arguments().unwrap().range()),
        "()"
    );
    assert_eq!(declaration.name().unwrap().text(), "S");
    assert_eq!(
        declaration.fields().next().unwrap().name().unwrap().text(),
        "field"
    );
    assert_eq!(
        declaration.methods().next().unwrap().name().unwrap().text(),
        "build"
    );
}

/// A view built on the tree **before** an edit still names the arena slot the
/// splice reused.
///
/// This is the identity half of typed-AST contract: a view is a
/// slot id, not a copy, so an untouched declaration keeps its slot across an
/// incremental reparse while the edited one gets a new slot.
#[test]
fn a_reused_declarations_view_keeps_its_arena_slot_across_a_splice() {
    let source = "function first() { return 1; }\nfunction second() { return 2; }\n";
    let previous = parse_with_config(source, ParseConfig::arkts());
    assert!(previous.errors.is_empty(), "{:?}", previous.errors);
    let before: Vec<Declaration> = SourceFile::cast(&previous.green)
        .expect("a source file")
        .declarations()
        .collect();
    assert_eq!(before.len(), 2, "two declarations");
    let untouched = before[1].syntax().clone();

    let at = source.find("return 1").expect("the first body") + 7;
    let edit = ByteEdit::new(
        TextRange::new((at as u32).into(), ((at + 1) as u32).into()),
        "10".to_string(),
    );
    let outcome = reparse_after_edit(
        &IncrementalCounters::new(),
        &previous,
        source,
        &edit,
        ParseConfig::arkts(),
    );
    assert!(
        outcome.decision.is_incremental(),
        "the edit is inside the first item: {:?}",
        outcome.decision
    );
    assert_eq!(
        outcome.output.green.text(),
        "function first() { return 10; }\nfunction second() { return 2; }\n"
    );

    let after: Vec<Declaration> = SourceFile::cast(&outcome.output.green)
        .expect("the spliced tree is a source file")
        .declarations()
        .collect();
    assert_eq!(after.len(), 2);
    assert!(
        after[1].syntax().is_same_node(&untouched),
        "the untouched declaration must keep its arena slot through the splice, \
         not be copied: a copy is not the same node"
    );
    assert_eq!(after[1].syntax().text(), "function second() { return 2; }");
    assert!(
        !after[0].syntax().is_same_node(before[0].syntax()),
        "the reparsed item is a new slot"
    );
}

/// A tree the public constructor assembled spans two arenas; its views resolve
/// to the slot they name — the shared first child stays in the parse's arena,
/// the imported second child lives in the assembly's own.
#[test]
fn views_over_a_public_constructor_tree_resolve_across_its_arenas() {
    let f = parse_with_config("struct F { value: number; }", ParseConfig::arkts());
    let g = parse_with_config("struct G { name: string; }", ParseConfig::arkts());
    let GreenElement::Node(item_f) = f.green.children().at(0) else {
        panic!("the fixture holds a struct");
    };
    let GreenElement::Node(item_g) = g.green.children().at(0) else {
        panic!("the fixture holds a struct");
    };
    let two =
        GreenNode::with_children(SyntaxKind::SourceFile, vec![item_f.clone(), item_g.clone()]);
    assert_eq!(
        two.arena_count(),
        2,
        "one arena from the parse, one from the assembly"
    );

    let declarations: Vec<Declaration> = SourceFile::cast(&two)
        .expect("a source file")
        .declarations()
        .collect();
    assert_eq!(declarations.len(), 2);
    assert!(
        declarations[0].syntax().is_same_node(&item_f),
        "the child whose arena list is a prefix keeps its slot"
    );
    assert!(
        !declarations[1].syntax().is_same_node(&item_g),
        "the imported child was copied into the assembly's arena, so it is not \
         the other tree's node"
    );
    assert_eq!(declarations[1].kind(), SyntaxKind::StructDeclaration);
    assert_eq!(
        declarations[1].syntax().text(),
        "struct G { name: string; }"
    );
    for declaration in &declarations {
        // The view's length is the arena record's length: the same fact read
        // through the slot it names, not a second copy of the header.
        assert_eq!(
            usize::from(declaration.syntax().text_len()),
            declaration.syntax().text().len()
        );
    }
}

/// The direct child **nodes** of `node`, obtained the way a caller does — from
/// the parent's children, not from any typed view.
fn child_nodes(node: &GreenNode) -> Vec<GreenNode> {
    node.children()
        .into_iter()
        .filter_map(|element| match element {
            GreenElement::Node(child) => Some(child),
            GreenElement::Token(_) => None,
        })
        .collect()
}

/// Views over the E1c chain — a `with_children` tree spliced once, the
/// unreleasable shape — name the slot the **pre-splice tree** held.
///
/// The earlier version of this test compared a view with the very child it was
/// constructed from (`view.syntax().is_same_node(child)`), which is `x == x`
/// and would stay green if the splice copied every subtree. The expectations
/// here come from the tree *before* the splice: the untouched root must be the
/// same node afterwards, and the reparsed root must be a new one. The range
/// half compares the view's range arithmetic with the spliced **source string**
/// — two independent readings — instead of with the node the view already
/// holds.
#[test]
fn a_splice_chain_reuses_the_untouched_root_and_reparses_only_the_edited_one() {
    let f = parse_with_config("function f() { return 1; }", ParseConfig::arkts());
    let g = parse_with_config("function g() { return 2; }", ParseConfig::arkts());
    let GreenElement::Node(item_f) = f.green.children().at(0) else {
        panic!("the fixture holds a function");
    };
    let GreenElement::Node(item_g) = g.green.children().at(0) else {
        panic!("the fixture holds a function");
    };
    let two = GreenNode::with_children(SyntaxKind::SourceFile, vec![item_f, item_g]);
    let GreenElement::Node(inner_g) = two.children().at(1) else {
        panic!("the rebuilt root holds the copied function");
    };
    let three = GreenNode::with_children(SyntaxKind::SourceFile, vec![inner_g, two]);
    assert_eq!(three.arena_count(), 3, "three slots before the splice");
    let before: Vec<GreenNode> = child_nodes(&three);
    assert_eq!(before.len(), 2, "the chain root holds two roots");

    let text = three.text();
    let mut previous = parse_with_config(&text, ParseConfig::arkts());
    previous.green = three;

    // The edit lands in the **first** root's body; the second root is untouched.
    let at = text.find("return 2").expect("the first function's body") + 7;
    let edit = ByteEdit::new(
        TextRange::new((at as u32).into(), ((at + 1) as u32).into()),
        "3".to_string(),
    );
    let outcome = reparse_after_edit(
        &IncrementalCounters::new(),
        &previous,
        &text,
        &edit,
        ParseConfig::arkts(),
    );
    assert!(
        outcome.decision.is_incremental(),
        "the unreleasable chain must still splice: {:?}",
        outcome.decision
    );

    let green = &outcome.output.green;
    let after: Vec<GreenNode> = child_nodes(green);
    assert_eq!(after.len(), 2);

    // Expectations from the pre-splice handles, not from the views: reuse is a
    // property of the two trees, so a splice that deep-copied the untouched
    // root would answer these with two new nodes and fail here.
    assert!(
        after[1].is_same_node(&before[1]),
        "the untouched root must keep its arena slot across the splice"
    );
    assert!(
        !after[0].is_same_node(&before[0]) && !after[0].is_same_node(&before[1]),
        "the reparsed root must be a new slot, not either pre-splice node"
    );
    assert!(after[0].text().contains("return 3"), "the edit landed");
    assert_eq!(
        after[1].text(),
        before[1].text(),
        "the untouched root's text"
    );

    // The range a reader computes slices the spliced source back to the node's
    // own text: the source string and the arena's text_len are independent
    // readings, so this is a real comparison (a wrong slot would slice another
    // node's text).
    let spliced = green.text();
    let mut start = 0usize;
    for child in &after {
        let length = usize::from(child.text_len());
        assert_eq!(
            &spliced[start..start + length],
            child.text(),
            "the child's range must slice the spliced text back to itself"
        );
        start += length;
    }
    assert_eq!(start, spliced.len(), "the ranges cover the whole tree");
}

// ------------------------------------------------- import/export views
//
// The view contract above makes the clause views point at the CST node they
// were cast from over the corpus. These tests pin the *clause facts* a real
// consumer reads: which element is aliased, which space a `type` modifier
// narrows, whether a star is aliased, and where the specifier/brace tokens
// are. They are the success/boundary/failure cases of the new interface, not
// a second reader: every assertion goes through the same accessors
// `analysis::item_tree` uses.

/// Every direct child node of `source`'s file with `kind`, plus its absolute
/// range.
fn top_nodes(source: &str, kind: SyntaxKind) -> Vec<(GreenNode, TextRange)> {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    children_with_ranges(&parsed.green, TextPosition::new(0))
        .into_iter()
        .filter_map(|(child, range)| match child {
            GreenElement::Node(node) if node.kind() == kind => Some((node, range)),
            GreenElement::Node(_) | GreenElement::Token(_) => None,
        })
        .collect()
}

fn import_views(source: &str) -> Vec<ImportDeclaration> {
    top_nodes(source, SyntaxKind::ImportDeclaration)
        .into_iter()
        .map(|(node, range)| {
            ImportDeclaration::cast(NodeRef::new(&node, range.start()))
                .expect("an ImportDeclaration node casts")
        })
        .collect()
}

fn export_clauses(source: &str) -> Vec<ExportClause> {
    top_nodes(source, SyntaxKind::ExportDeclaration)
        .into_iter()
        .filter_map(|(node, range)| ExportClause::cast(NodeRef::new(&node, range.start())))
        .collect()
}

/// The `(binding, imported, type_only)` triple of one import clause, for tests
/// that compare whole clauses at a glance. `imported` is `None` for a default
/// import, `Some("*")` for a namespace and `Some(name)` for a named element.
fn import_shape(
    clause: &arkts_lsp::syntax::typed_ast::import_export::ImportClause,
) -> Vec<(String, Option<String>, bool)> {
    clause
        .bindings()
        .iter()
        .map(|binding| {
            let imported = match binding.imported() {
                ImportedName::Default => None,
                ImportedName::Named(name) => Some(name.text().to_string()),
                ImportedName::Namespace => Some("*".to_string()),
            };
            (
                binding.binding().text().to_string(),
                imported,
                binding.is_type_only(),
            )
        })
        .collect()
}

#[test]
fn import_clause_view_reads_default_named_alias_namespace_and_type_only() {
    let source = "import def from './def';\n\
         import { original as alias, plain, type Only } from './names';\n\
         import * as ns from './ns';\n\
         import type { Typed, type Nested } from './typed';\n\
         import type Default from './typed-default';\n";
    let clauses: Vec<_> = import_views(source)
        .into_iter()
        .map(|view| view.clause().expect("a clause"))
        .collect();
    assert_eq!(clauses.len(), 5);
    assert_eq!(import_shape(&clauses[0]), [(("def".into()), None, false)]);
    assert_eq!(
        import_shape(&clauses[1]),
        [
            ("alias".into(), Some("original".into()), false),
            ("plain".into(), Some("plain".into()), false),
            ("Only".into(), Some("Only".into()), true),
        ]
    );
    assert_eq!(
        import_shape(&clauses[2]),
        [("ns".into(), Some("*".into()), false)]
    );
    assert_eq!(
        import_shape(&clauses[3]),
        [
            ("Typed".into(), Some("Typed".into()), true),
            ("Nested".into(), Some("Nested".into()), true),
        ],
        "a type-modified clause narrows every element, inline or not"
    );
    assert_eq!(import_shape(&clauses[4]), [("Default".into(), None, true)]);
    for (clause, specifier) in clauses.iter().zip([
        "'./def'",
        "'./names'",
        "'./ns'",
        "'./typed'",
        "'./typed-default'",
    ]) {
        let token = clause.specifier().expect("a specifier token");
        assert_eq!(token.text(), specifier, "the specifier keeps its quotes");
        assert_eq!(clause.specifier_range(), Some(token.range()));
    }
    // The named clauses expose the braces a completion edits; the default and
    // namespace clauses do not.
    assert!(clauses[0].brace_range().is_none());
    assert!(clauses[1].brace_range().is_some());
    assert!(clauses[2].brace_range().is_none());
    assert!(clauses[3].brace_range().is_some());
    // A default binding and a namespace alias each have their own span.
    assert_eq!(
        clauses[0].default_binding_range(),
        Some(clauses[0].bindings()[0].binding().range())
    );
    assert_eq!(
        clauses[2].namespace_binding_range(),
        Some(clauses[2].bindings()[0].binding().range())
    );
}

#[test]
fn an_import_type_word_is_the_modifier_only_when_the_clause_continues() {
    // Boundary: `type` is the default binding's name, not the modifier, when
    // nothing that can continue a clause follows it.
    let views = import_views("import type from './dep';\nimport type, { a } from './dep';\n");
    assert_eq!(views.len(), 2);
    for view in &views {
        let clause = view.clause().expect("a clause");
        assert!(!clause.is_type_only(), "`type` is the name here");
        assert_eq!(clause.bindings()[0].binding().text(), "type");
        assert!(!clause.bindings()[0].is_type_only());
    }
    assert!(!views[0].is_type_only());
    assert_eq!(views[0].bindings().len(), 1);
    assert_eq!(views[1].bindings().len(), 2);
}

#[test]
fn export_clause_view_reads_aliases_stars_and_type_modifiers() {
    let source = "export { local, external as alias, type Narrowed };\n\
         export { remote as reexported } from './dep';\n\
         export type { Typed, type Inline } from './typed';\n\
         export * from './star';\n\
         export * as ns from './ns';\n";
    let clauses = export_clauses(source);
    assert_eq!(clauses.len(), 5);

    // A local list: no specifier, entries publish their local names.
    assert!(clauses[0].specifier().is_none());
    assert!(clauses[0].specifier_range().is_none());
    let names = clauses[0].names();
    assert_eq!(names.len(), 3);
    assert_eq!(
        names
            .iter()
            .map(|name| name.effective().text().to_string())
            .collect::<Vec<_>>(),
        ["local", "alias", "Narrowed"]
    );
    assert_eq!(names[1].name().text(), "external");
    assert_eq!(names[1].alias().expect("an alias").text(), "alias");
    assert!(names[2].is_type_only(), "the inline modifier narrows it");
    assert!(!clauses[0].is_type_only());

    // A re-export list names another module's export and spells a specifier.
    assert_eq!(
        clauses[1].specifier().expect("a specifier").text(),
        "'./dep'"
    );
    assert_eq!(clauses[1].names()[0].name().text(), "remote");
    assert_eq!(clauses[1].names()[0].effective().text(), "reexported");

    // `export type { … } from …`: the header narrows every entry, and the
    // inline `type` narrows one entry further.
    assert!(clauses[2].is_type_only());
    assert_eq!(
        clauses[2]
            .names()
            .iter()
            .map(|name| (name.effective().text().to_string(), name.is_type_only()))
            .collect::<Vec<_>>(),
        [("Typed".to_string(), false), ("Inline".to_string(), true)]
    );

    // A fallthrough star and a whole-module alias are distinct shapes.
    assert!(clauses[3].is_star());
    assert!(clauses[3].star_alias().is_none());
    assert_eq!(
        clauses[3].specifier().expect("specifier").text(),
        "'./star'"
    );
    assert!(!clauses[4].is_star());
    assert_eq!(
        clauses[4]
            .star_alias()
            .expect("the alias is the published name")
            .text(),
        "ns"
    );
    assert_eq!(clauses[4].specifier().expect("specifier").text(), "'./ns'");
}

#[test]
fn export_assignment_view_reads_only_a_lone_identifier() {
    let source = "declare namespace Thing { const a: number; }\nexport = Thing;\n";
    let assignments = top_nodes(source, SyntaxKind::ExportAssignment);
    assert_eq!(assignments.len(), 1);
    let view = ExportAssignment::cast(NodeRef::new(&assignments[0].0, assignments[0].1.start()))
        .expect("an export assignment");
    let identifier = view.identifier().expect("the lone identifier");
    assert_eq!(identifier.text(), "Thing");
    assert_eq!(
        &source[usize::from(identifier.range().start())..usize::from(identifier.range().end())],
        "Thing"
    );

    // Boundary and failure: an expression or a member path names no single
    // binding, and the accessor refuses instead of guessing a name.
    for source in [
        "export = 1 + 2;",
        "export = obj.member;",
        "export = { thing: 1 };",
        "export = Thing as Model;",
        "export = Thing satisfies Model;",
        "export = Thing!;",
    ] {
        let nodes = top_nodes(source, SyntaxKind::ExportAssignment);
        assert_eq!(nodes.len(), 1, "{source:?}");
        let view =
            ExportAssignment::cast(NodeRef::new(&nodes[0].0, nodes[0].1.start())).expect("node");
        assert!(
            view.identifier().is_none(),
            "{source:?} is an expression, not a binding reference"
        );
    }
}

#[test]
fn malformed_import_and_export_clauses_keep_visible_names_without_specifiers() {
    // Missing specifier after `from`: the bindings stay visible and the
    // specifier fields answer None — a consumer must not invent a module.
    let views = import_views("import { a } from ;\n");
    let clause = views[0].clause().expect("a clause");
    assert_eq!(
        import_shape(&clause),
        [("a".into(), Some("a".into()), false)]
    );
    assert!(clause.specifier().is_none());
    assert!(clause.specifier_range().is_none());

    // Unclosed brace: the visible name is kept and the brace span ends at the
    // last visible token (no fabricated `}`).
    let views = import_views("import { a, b from './dep';\n");
    let clause = views[0].clause().expect("a clause");
    assert_eq!(
        import_shape(&clause),
        [
            ("a".into(), Some("a".into()), false),
            ("b".into(), Some("b".into()), false),
        ]
    );
    assert_eq!(clause.specifier().expect("specifier").text(), "'./dep'");
    assert!(clause.brace_range().is_some());

    // A star clause with no specifier is not an export clause at all, while an
    // empty named list still is one (it publishes nothing).
    assert!(export_clauses("export * ;\n").is_empty());
    let empty = export_clauses("export { };\n");
    assert_eq!(empty.len(), 1);
    assert!(empty[0].names().is_empty());
    assert!(empty[0].specifier().is_none());
}

#[test]
fn clause_views_slice_unicode_names_from_the_source() {
    let source =
        "import { 名称 as 别名, 普通 } from './模块';\nexport { 别名 as 名称 } from './再导出';\n";
    let import = import_views(source);
    let clause = import[0].clause().expect("a clause");
    assert_eq!(
        import_shape(&clause),
        [
            ("别名".into(), Some("名称".into()), false),
            ("普通".into(), Some("普通".into()), false),
        ]
    );
    for binding in clause.bindings() {
        let token = binding.binding();
        assert_eq!(
            &source[usize::from(token.range().start())..usize::from(token.range().end())],
            token.text(),
            "a multi-byte binding token must slice itself exactly"
        );
    }
    assert_eq!(clause.specifier().expect("specifier").text(), "'./模块'");

    let export = export_clauses(source);
    assert_eq!(export.len(), 1);
    assert_eq!(export[0].names()[0].name().text(), "别名");
    assert_eq!(export[0].names()[0].effective().text(), "名称");
    assert_eq!(
        export[0].specifier().expect("specifier").text(),
        "'./再导出'"
    );
}

#[test]
fn clause_views_refuse_a_node_of_another_kind() {
    // Failure path: a caller that casts the wrong node gets None, not a view
    // that reads the wrong tokens.
    let source = "import { a } from './dep';\nexport { a };\nconst b = 1;\n";
    let imports = top_nodes(source, SyntaxKind::ImportDeclaration);
    let exports = top_nodes(source, SyntaxKind::ExportDeclaration);
    let import_node = NodeRef::new(&imports[0].0, imports[0].1.start());
    let export_node = NodeRef::new(&exports[0].0, exports[0].1.start());
    assert!(ExportClause::cast(import_node).is_none());
    assert!(ExportAssignment::cast(export_node.clone()).is_none());
    assert!(ImportDeclaration::cast(export_node).is_none());
}

/// The compatibility outline (`syntax::ast::Module`) is the parser's own
/// projection: it is written while parsing, before a tree exists, so it cannot
/// consume the typed views and the views cannot consume it. This sweep is the
/// lock that the two readings of one clause cannot drift: for every corpus case
/// and every clause shape, the outline's `import_names`/`export_names` and
/// `module_specifier` must be exactly what the typed views answer.
///
/// One shape is a **known outline gap**, pinned here rather than papered over:
/// `export * as ns from '…'` is read by `parse_export` as a malformed export
/// (it consumes `*` but never `as ns`), so the outline records no name and no
/// specifier while the typed clause view reads both. The lowering and the module
/// graph use the typed view, so the model is correct; the outline's own record
/// is left as the parser contract it is (and any consumer that walks the outline
/// for closure edges misses only that spelling).
#[test]
fn the_compatibility_outline_agrees_with_the_typed_clause_views() {
    let mut sources = corpus_sources();
    sources.extend(SHAPES.iter().map(|shape| (*shape).to_string()));
    sources.extend(
        [
            "export { Named } from",
            "export { as as b };",
            "export {\r\n  名字 as 别名\r\n};\r\n",
            "import 名字 from './名字';",
            "export * as extras from './extra';",
        ]
        .map(str::to_string),
    );
    let (mut imports, mut exports, mut star_aliases) = (0usize, 0usize, 0usize);
    for source in &sources {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let outline = |kind: ItemKind| {
            parsed
                .module
                .items
                .iter()
                .filter(move |item| item.kind == kind)
        };

        let typed_imports = import_views(source);
        let outline_imports: Vec<_> = outline(ItemKind::Import).collect();
        assert_eq!(
            outline_imports.len(),
            typed_imports.len(),
            "{source:?}: one outline import item per import declaration"
        );
        for (item, view) in outline_imports.into_iter().zip(typed_imports) {
            let mut names = Vec::new();
            for binding in view.bindings() {
                match binding.imported() {
                    ImportedName::Default | ImportedName::Namespace => {
                        names.push(binding.binding().text().to_string());
                    }
                    ImportedName::Named(imported) => {
                        names.push(imported.text().to_string());
                        if imported.text() != binding.binding().text() {
                            names.push(binding.binding().text().to_string());
                        }
                    }
                }
            }
            assert_eq!(item.import_names, names, "{source:?}: import names");
            let specifier = view
                .specifier()
                .map(|token| without_quotes(token.text()).to_string());
            assert_eq!(
                item.module_specifier, specifier,
                "{source:?}: import specifier"
            );
            imports += 1;
        }

        let typed_exports = export_clauses(source);
        let outline_exports: Vec<_> = outline(ItemKind::Export).collect();
        assert_eq!(
            outline_exports.len(),
            typed_exports.len(),
            "{source:?}: one outline export item per export clause"
        );
        for (item, view) in outline_exports.into_iter().zip(typed_exports) {
            if let Some(alias) = view.star_alias() {
                star_aliases += 1;
                assert!(
                    item.export_names.is_empty() && item.module_specifier.is_none(),
                    "{source:?}: the known outline gap for `export * as` must not change \
                     silently (outline {:?}/{:?}, view alias {})",
                    item.export_names,
                    item.module_specifier,
                    alias.text(),
                );
                exports += 1;
                continue;
            }
            let mut names = Vec::new();
            for name in view.names() {
                names.push(name.name().text().to_string());
                if let Some(alias) = name.alias() {
                    names.push(alias.text().to_string());
                }
            }
            assert_eq!(item.export_names, names, "{source:?}: export names");
            let specifier = view
                .specifier()
                .map(|token| without_quotes(token.text()).to_string());
            assert_eq!(
                item.module_specifier, specifier,
                "{source:?}: export specifier"
            );
            exports += 1;
        }
    }
    assert!(
        imports > 0 && exports > 0 && star_aliases > 0,
        "the sweep must exercise both clause families and the outline gap \
         (imports {imports}, exports {exports}, star aliases {star_aliases})"
    );
}

/// A module specifier token's text without its quotes, the shape the outline
/// stores (`string_value`). The corpus writes plain literals only.
fn without_quotes(text: &str) -> &str {
    text.strip_prefix(['\'', '"'])
        .and_then(|rest| rest.strip_suffix(['\'', '"']))
        .unwrap_or(text)
}

/// The clause's own identifier tokens, with the spelling contract's answer for
/// each: the input the occurrence reader projects, so aliasing, the written
/// `from` and the local-list shape are pinned here and not re-derived there.
fn export_clause_spellings(clause: &ExportClause) -> Vec<(String, Option<ExportSpelling>)> {
    let node = clause.node();
    children_with_ranges(node.syntax(), node.range().start())
        .into_iter()
        .filter_map(|(child, range)| match child {
            GreenElement::Token(token) if token.kind() == SyntaxKind::Token(TokenKind::Ident) => {
                Some((token.text().to_string(), clause.spelling_of(range)))
            }
            GreenElement::Token(_) | GreenElement::Node(_) => None,
        })
        .collect()
}

#[test]
fn export_clause_spelling_contract_reads_alias_source_and_local_lists() {
    let source = "export { local, local as alias, type Only } from './dep';\n\
                  export { local as alias };\n\
                  export * as ns from './dep';\n\
                  export { Named } from\n\
                  export {\r\n  名字 as 别名\r\n};\r\n";
    let clauses = export_clauses(source);
    assert_eq!(clauses.len(), 5, "one clause view per export declaration");

    // A re-export clause publishes every identifier it lists, the alias side
    // is the alias, and the `type` modifier is part of the clause's spelling.
    assert_eq!(
        export_clause_spellings(&clauses[0]),
        [
            ("export", Some(ExportSpelling::Published)),
            ("local", Some(ExportSpelling::Published)),
            ("local", Some(ExportSpelling::Published)),
            ("as", Some(ExportSpelling::Published)),
            ("alias", Some(ExportSpelling::AliasSide)),
            ("type", Some(ExportSpelling::Published)),
            ("Only", Some(ExportSpelling::Published)),
            ("from", Some(ExportSpelling::Published)),
        ]
        .map(|(text, spelling)| (text.to_string(), spelling))
    );

    // A local list reads the binding it spells; the alias publishes a new name.
    assert_eq!(
        export_clause_spellings(&clauses[1]),
        [
            ("export", Some(ExportSpelling::Local)),
            ("local", Some(ExportSpelling::Local)),
            ("as", Some(ExportSpelling::Local)),
            ("alias", Some(ExportSpelling::AliasSide)),
        ]
        .map(|(text, spelling)| (text.to_string(), spelling))
    );

    // `export * as ns`: the alias side and the source keyword.
    assert_eq!(
        export_clause_spellings(&clauses[2]),
        [
            ("export", Some(ExportSpelling::Published)),
            ("as", Some(ExportSpelling::Published)),
            ("ns", Some(ExportSpelling::AliasSide)),
            ("from", Some(ExportSpelling::Published)),
        ]
        .map(|(text, spelling)| (text.to_string(), spelling))
    );

    // The truncated re-export spells `from` without a specifier token: the
    // name is still published, which is what the fail-closed rename refuses on.
    assert_eq!(
        export_clause_spellings(&clauses[3]),
        [
            ("export", Some(ExportSpelling::Published)),
            ("Named", Some(ExportSpelling::Published)),
            ("from", Some(ExportSpelling::Published)),
        ]
        .map(|(text, spelling)| (text.to_string(), spelling))
    );

    // Unicode names and CRLF trivia do not change the reading.
    assert_eq!(
        export_clause_spellings(&clauses[4]),
        [
            ("export", Some(ExportSpelling::Local)),
            ("名字", Some(ExportSpelling::Local)),
            ("as", Some(ExportSpelling::Local)),
            ("别名", Some(ExportSpelling::AliasSide)),
        ]
        .map(|(text, spelling)| (text.to_string(), spelling))
    );

    // A span the clause does not carry is not a spelling: the caller answers
    // its own fallback instead of pinning this token to some arm.
    let clause = &clauses[1];
    assert!(
        clause
            .spelling_of(TextRange::empty(clause.range().start()))
            .is_none(),
        "a non-token span is not a clause spelling"
    );
}

// ------------------------------------------- struct/class/interface views

/// A node of the given kind, and the view that casts it.
fn container(source: &str, kind: SyntaxKind) -> ContainerDecl {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    all_nodes(&parsed.green)
        .into_iter()
        .find(|ranged| ranged.node.kind() == kind)
        .and_then(|ranged| ContainerDecl::cast(NodeRef::new(&ranged.node, ranged.range.start())))
        .unwrap_or_else(|| panic!("{kind:?} in {source:?}"))
}

fn text_at(source: &str, range: TextRange) -> &str {
    &source[usize::from(range.start())..usize::from(range.end())]
}

#[test]
fn container_views_read_generics_heritage_members_and_unicode_ranges() {
    let source = "@Component\r\nexport class 页面<T extends Base, U = string> extends Base<T> implements Iface, Other {\r\n  static count: number = 0;\r\n  constructor(value: T) {}\r\n  get size(): number { return 1 }\r\n  set size(value: number) {}\r\n  run<U>(value: U): U { return value }\r\n  [key: string]: unknown;\r\n}\r\ninterface Iface extends Base<string>, Other { readonly id: string; run(): void; get size(): number; set size(v: number); [key: string]: unknown; (): void; new (): Iface; }\r\nstruct Box<T> { value!: T; build() {} }";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);

    let class = container(source, SyntaxKind::ClassDeclaration);
    assert_eq!(class.name().unwrap().text(), "页面");
    assert_eq!(text_at(source, class.name().unwrap().range()), "页面");
    assert!(class.is_exported());
    assert!(!class.is_default());
    assert_eq!(
        class
            .type_parameters()
            .params()
            .iter()
            .map(|param| param.name().text().to_string())
            .collect::<Vec<_>>(),
        ["T", "U"]
    );
    let heritage: Vec<(HeritageRelation, Option<String>, bool)> = class
        .heritage()
        .iter()
        .map(|entry| {
            (
                entry.relation(),
                entry.name().map(|name| name.text().to_string()),
                entry.is_plain(),
            )
        })
        .collect();
    assert_eq!(
        heritage,
        [
            (HeritageRelation::Extends, Some("Base".to_string()), true),
            (
                HeritageRelation::Implements,
                Some("Iface".to_string()),
                true
            ),
            (
                HeritageRelation::Implements,
                Some("Other".to_string()),
                true
            ),
        ]
    );
    let members: Vec<MemberKind> = class.members().iter().map(ViewMember::kind).collect();
    assert_eq!(
        members,
        [
            MemberKind::Field,
            MemberKind::Constructor,
            MemberKind::GetAccessor,
            MemberKind::SetAccessor,
            MemberKind::Method,
            MemberKind::IndexSignature,
        ]
    );
    let kinds: Vec<MemberKind> = class.members().iter().map(ViewMember::kind).collect();
    assert_eq!(kinds[0], MemberKind::Field);
    let field = class.fields().into_iter().next().unwrap();
    assert_eq!(field.name().unwrap().text(), "count");
    let constructor = class.constructors().into_iter().next().unwrap();
    assert_eq!(constructor.name().unwrap().text(), "constructor");
    assert_eq!(class.accessors().len(), 2);
    let index = class.index_signatures().into_iter().next().unwrap();
    assert_eq!(index.name().unwrap().text(), "key");
    assert_eq!(index.type_annotations().count(), 2);
    let body = text_at(source, class.body().unwrap().range());
    assert!(body.starts_with("{\r\n  static count"));
    assert!(class.signature_text().contains("class 页面"));
    assert!(class.signature_text().contains("implements Iface , Other"));
    assert!(!class.signature_text().contains("static count"));
    for member in class.members() {
        let range = member.node().range();
        assert!(class.body().unwrap().range().start() <= range.start());
        assert!(range.end() <= class.body().unwrap().range().end());
    }

    let interface = container(source, SyntaxKind::InterfaceDeclaration);
    assert_eq!(interface.name().unwrap().text(), "Iface");
    assert_eq!(
        interface
            .heritage()
            .iter()
            .map(|entry| (entry.relation(), entry.name().unwrap().text().to_string()))
            .collect::<Vec<_>>(),
        [
            (HeritageRelation::Extends, "Base".to_string()),
            (HeritageRelation::Extends, "Other".to_string()),
        ]
    );
    assert_eq!(
        interface
            .members()
            .iter()
            .map(ViewMember::kind)
            .collect::<Vec<_>>(),
        [
            MemberKind::Field,
            MemberKind::Method,
            MemberKind::GetAccessor,
            MemberKind::SetAccessor,
            MemberKind::IndexSignature,
            MemberKind::CallSignature,
            MemberKind::ConstructSignature,
        ]
    );
    assert_eq!(
        interface
            .fields()
            .into_iter()
            .next()
            .unwrap()
            .name()
            .unwrap()
            .text(),
        "id"
    );
    assert_eq!(
        text_at(
            source,
            interface
                .fields()
                .into_iter()
                .next()
                .unwrap()
                .name()
                .unwrap()
                .range()
        ),
        "id"
    );

    let structure = container(source, SyntaxKind::StructDeclaration);
    assert_eq!(structure.name().unwrap().text(), "Box");
    assert_eq!(
        structure
            .type_parameters()
            .params()
            .iter()
            .map(|param| param.name().text().to_string())
            .collect::<Vec<_>>(),
        ["T"]
    );
    assert_eq!(
        structure
            .members()
            .iter()
            .map(ViewMember::kind)
            .collect::<Vec<_>>(),
        [MemberKind::Field, MemberKind::Method]
    );
    assert_eq!(
        text_at(source, structure.body().unwrap().range()),
        "{ value!: T; build() {} }"
    );
}

#[test]
fn container_views_keep_empty_bodies_and_partial_heads_safe() {
    for (source, kind) in [
        ("class Empty {}", SyntaxKind::ClassDeclaration),
        ("interface Empty {}", SyntaxKind::InterfaceDeclaration),
        ("struct Empty {}", SyntaxKind::StructDeclaration),
    ] {
        let view = container(source, kind);
        assert_eq!(view.members().len(), 0);
        assert_eq!(text_at(source, view.body().unwrap().range()), "{}");
        assert!(view.heritage().is_empty());
        assert!(view.type_parameters().is_empty());
        assert!(!view.signature_text().is_empty());
    }

    // No body brace at all: the head is still readable, the body is absent,
    // and no member is forged.
    let headless = container("class NoBody", SyntaxKind::ClassDeclaration);
    assert_eq!(headless.name().unwrap().text(), "NoBody");
    assert!(headless.body().is_none());
    assert_eq!(headless.members().len(), 0);

    // Missing name, then a generic constraint containing a type literal: the
    // header brace must not swallow the real body.
    let anonymous = container("class { value = 1 }", SyntaxKind::ClassDeclaration);
    assert!(anonymous.name().is_none());
    assert_eq!(anonymous.members().len(), 1);

    let constrained_source = "class Constrained<T extends { value: number }> { field: string; }";
    let constrained = container(constrained_source, SyntaxKind::ClassDeclaration);
    assert_eq!(
        constrained
            .type_parameters()
            .params()
            .iter()
            .map(|param| param.name().text().to_string())
            .collect::<Vec<_>>(),
        ["T"]
    );
    assert_eq!(
        text_at(constrained_source, constrained.body().unwrap().range()),
        "{ field: string; }"
    );
    assert_eq!(constrained.members().len(), 1);
}

#[test]
fn container_views_refuse_other_kinds_and_truncated_nodes_do_not_panic() {
    let source = "import { a } from './dep';\nstruct S {}\nclass C {}\ninterface I {}";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let nodes = all_nodes(&parsed.green);
    let import = nodes
        .iter()
        .find(|ranged| ranged.node.kind() == SyntaxKind::ImportDeclaration)
        .unwrap();
    assert!(
        ContainerDecl::cast(NodeRef::new(&import.node, import.range.start())).is_none(),
        "an import is not a container declaration"
    );
    let structure = nodes
        .iter()
        .find(|ranged| ranged.node.kind() == SyntaxKind::StructDeclaration)
        .unwrap();
    let structure = NodeRef::new(&structure.node, structure.range.start());
    assert!(ClassDecl::cast(structure.clone()).is_none());
    assert!(InterfaceDecl::cast(structure).is_none());

    // Truncated input: the views answer with what the node still carries.
    for source in [
        "class Broken { field: string;",
        "interface Broken<T extends",
        "struct Broken<T extends { value: number } { field!: T;",
        "class Broken<T, U extends { x: number }> implements",
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let view = all_nodes(&parsed.green).into_iter().find_map(|ranged| {
            ContainerDecl::cast(NodeRef::new(&ranged.node, ranged.range.start()))
        });
        let _ = view.map(|view| {
            let _ = view.name();
            let _ = view.signature_text();
            let _ = view.heritage();
            let _ = view.type_parameters().params();
            view.members().len()
        });
    }

    // Member heads refuse signature members and index signatures.
    for (source, kind) in [
        (
            "type X = { [key: string]: number };",
            SyntaxKind::TypeIndexSignature,
        ),
        ("type X = { (): void };", SyntaxKind::TypeCallSignature),
        (
            "type X = { new (): X };",
            SyntaxKind::TypeConstructSignature,
        ),
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let node = all_nodes(&parsed.green)
            .into_iter()
            .find(|ranged| ranged.node.kind() == kind)
            .unwrap();
        assert!(MemberHead::cast(NodeRef::new(&node.node, node.range.start())).is_none());
    }
}

#[test]
fn container_views_keep_type_parameters_after_trivia_and_bodyless_heritage() {
    // Whitespace and comments between the declared name and `<…>` are trivia
    // tokens, not a reason to drop the parameter list. Each shape parses with
    // zero errors.
    for (source, kind) in [
        ("class A <T> { y: T }", SyntaxKind::ClassDeclaration),
        ("class A/*c*/<T> { y: T }", SyntaxKind::ClassDeclaration),
        ("struct S <T> { v!: T }", SyntaxKind::StructDeclaration),
        (
            "interface I <T> { m(): T }",
            SyntaxKind::InterfaceDeclaration,
        ),
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        assert!(parsed.errors.is_empty(), "{source}: {:?}", parsed.errors);
        let view = container(source, kind);
        assert_eq!(
            view.type_parameters()
                .params()
                .iter()
                .map(|param| param.name().text().to_string())
                .collect::<Vec<_>>(),
            ["T"],
            "{source}: the list survives trivia before `<`"
        );
    }

    // A bodyless declaration still spells heritage (the ordinary shape while
    // typing `class A extends B`). The view reports the edge so the constructor
    // relation can follow it instead of falling back to an implicit zero-arg
    // constructor.
    let bodyless = container("class A extends B", SyntaxKind::ClassDeclaration);
    assert!(bodyless.body().is_none());
    assert_eq!(
        bodyless
            .heritage()
            .iter()
            .map(|entry| (
                entry.relation(),
                entry.name().unwrap().text().to_string(),
                entry.is_plain()
            ))
            .collect::<Vec<_>>(),
        [(HeritageRelation::Extends, "B".to_string(), true)]
    );
    assert!(bodyless.signature_text().contains("extends B"));

    let bodyless_mix = container(
        "class C extends Base implements I, J",
        SyntaxKind::ClassDeclaration,
    );
    assert_eq!(
        bodyless_mix
            .heritage()
            .iter()
            .map(|entry| (entry.relation(), entry.name().unwrap().text().to_string()))
            .collect::<Vec<_>>(),
        [
            (HeritageRelation::Extends, "Base".to_string()),
            (HeritageRelation::Implements, "I".to_string()),
            (HeritageRelation::Implements, "J".to_string()),
        ]
    );

    // A missing name with a type-parameter list: the parser names no class
    // (the old ItemTree token walk fabricated `T` as the name). The parameters
    // belong to no declaration here, so the view answers none.
    let unnamed = container("class <T> {}", SyntaxKind::ClassDeclaration);
    assert!(unnamed.name().is_none());
    assert!(unnamed.type_parameters().is_empty());
    assert_eq!(unnamed.members().len(), 0);
}

#[test]
fn heritage_views_expose_the_published_target_spelling() {
    type ExpectedRow = (HeritageRelation, &'static str, &'static str);
    type ExpectedRows = &'static [ExpectedRow];
    let cases: &[(&str, SyntaxKind, ExpectedRows)] = &[
        (
            "class C extends Base {}",
            SyntaxKind::ClassDeclaration,
            &[(HeritageRelation::Extends, "Base", "Base")],
        ),
        (
            "class C extends Base implements A, B<string> {}",
            SyntaxKind::ClassDeclaration,
            &[
                (HeritageRelation::Extends, "Base", "Base"),
                (HeritageRelation::Implements, "A", "A"),
                (HeritageRelation::Implements, "B", "B<string>"),
            ],
        ),
        (
            "class C extends Base<A, B> {}",
            SyntaxKind::ClassDeclaration,
            &[(HeritageRelation::Extends, "Base", "Base<A , B>")],
        ),
        (
            "class C extends Base < A , B > {}",
            SyntaxKind::ClassDeclaration,
            &[(HeritageRelation::Extends, "Base", "Base < A , B >")],
        ),
        (
            "class C extends ns.Base {}",
            SyntaxKind::ClassDeclaration,
            &[(HeritageRelation::Extends, "ns", "ns.Base")],
        ),
        (
            "class C extends (Base) {}",
            SyntaxKind::ClassDeclaration,
            &[(HeritageRelation::Extends, "(Base)", "(Base)")],
        ),
        (
            "class C extends mixin(Base) {}",
            SyntaxKind::ClassDeclaration,
            &[(HeritageRelation::Extends, "mixin(Base)", "mixin(Base)")],
        ),
        (
            "class C extends {}",
            SyntaxKind::ClassDeclaration,
            &[(HeritageRelation::Extends, "", "")],
        ),
        (
            "class C extends implements I {}",
            SyntaxKind::ClassDeclaration,
            &[
                (HeritageRelation::Extends, "", ""),
                (HeritageRelation::Implements, "I", "I"),
            ],
        ),
        (
            "struct S extends Base {}",
            SyntaxKind::StructDeclaration,
            &[(HeritageRelation::Extends, "Base", "Base")],
        ),
        (
            "interface I<T> extends J<T>, K {}",
            SyntaxKind::InterfaceDeclaration,
            &[
                (HeritageRelation::Extends, "J", "J<T>"),
                (HeritageRelation::Extends, "K", "K"),
            ],
        ),
        (
            "class C extends Base<A<B, C>, D> {}",
            SyntaxKind::ClassDeclaration,
            &[(HeritageRelation::Extends, "Base", "Base<A<B , C> , D>")],
        ),
        (
            "@Component\r\nclass 页面 extends 基类<参数> implements 接口 {}\r\n",
            SyntaxKind::ClassDeclaration,
            &[
                (HeritageRelation::Extends, "基类", "基类<参数>"),
                (HeritageRelation::Implements, "接口", "接口"),
            ],
        ),
        (
            "class C<T extends Base> extends Base {}",
            SyntaxKind::ClassDeclaration,
            &[(HeritageRelation::Extends, "Base", "Base")],
        ),
        (
            "class C extends Base",
            SyntaxKind::ClassDeclaration,
            &[(HeritageRelation::Extends, "Base", "Base")],
        ),
        (
            "class C implements I, J {}",
            SyntaxKind::ClassDeclaration,
            &[
                (HeritageRelation::Implements, "I", "I"),
                (HeritageRelation::Implements, "J", "J"),
            ],
        ),
    ];
    for (source, kind, expected) in cases {
        let view = container(source, *kind);
        let rows: Vec<(HeritageRelation, String, String)> = view
            .heritage()
            .into_iter()
            .map(|entry| (entry.relation(), entry.target_name(), entry.target_text()))
            .collect();
        let expected: Vec<(HeritageRelation, String, String)> = expected
            .iter()
            .map(|(relation, name, target)| (*relation, (*name).to_string(), (*target).to_string()))
            .collect();
        assert_eq!(rows, expected, "{source}");
    }

    for relation in [HeritageRelation::Extends, HeritageRelation::Implements] {
        assert_eq!(HeritageRelation::from_tag(relation.tag()), Some(relation));
    }
    assert_eq!(HeritageRelation::from_tag(0), None);
    assert_eq!(HeritageRelation::from_tag(3), None);
}

//  batch C: function declarations, overload grouping, declaration spaces
// and the wrapper-less anonymous default export.

fn function_views(source: &str) -> Vec<FunctionDecl> {
    top_nodes(source, SyntaxKind::FunctionDeclaration)
        .into_iter()
        .filter_map(|(node, range)| FunctionDecl::cast(NodeRef::new(&node, range.start())))
        .collect()
}

#[test]
fn function_views_read_heads_bodies_and_the_anonymous_form() {
    for (source, name, exported, default, body, signature) in [
        (
            "function area(x: number): number { return x; }",
            Some("area"),
            false,
            false,
            Some("{ return x; }"),
            "function area ( x : number ) : number",
        ),
        (
            "@Component\nexport function build(value: string = 'x'): void {}",
            Some("build"),
            true,
            false,
            Some("{}"),
            "@ Component export function build ( value : string = 'x' ) : void",
        ),
        (
            "export default function greet() {}",
            Some("greet"),
            true,
            true,
            Some("{}"),
            "export default function greet ( )",
        ),
        (
            "export default function () {}",
            None,
            true,
            true,
            Some("{}"),
            "export default function ( )",
        ),
        (
            "function* gen<T>(value: T): T { return value }",
            Some("gen"),
            false,
            false,
            Some("{ return value }"),
            "function * gen < T > ( value : T ) : T",
        ),
        (
            "function 函数(): void {}",
            Some("函数"),
            false,
            false,
            Some("{}"),
            "function 函数 ( ) : void",
        ),
        (
            "function signature(value: number): void;",
            Some("signature"),
            false,
            false,
            None,
            "function signature ( value : number ) : void ;",
        ),
    ] {
        let declarations = function_views(source);
        assert_eq!(declarations.len(), 1, "{source}");
        let view = &declarations[0];
        assert_eq!(
            view.name().map(|name| name.text().to_string()).as_deref(),
            name,
            "{source}: name"
        );
        assert_eq!(view.is_exported(), exported, "{source}: export");
        assert_eq!(view.is_default(), default, "{source}: default");
        assert_eq!(view.is_anonymous(), name.is_none(), "{source}: anonymous");
        assert_eq!(
            view.body_range().map(|range| slice_range(source, range)),
            body,
            "{source}: body"
        );
        assert_eq!(view.signature_text(), signature, "{source}: signature");
        if let Some(name) = view.name() {
            assert_eq!(slice_range(source, name.range()), name.text());
        }
    }

    // A return-type literal is a child node, never the body: a signature with
    // no brace body stays a signature.
    let literal_return = function_views("function make(): { value: number };");
    let view = &literal_return[0];
    assert!(view.body().is_none());
    assert!(!view.has_body());
    assert_eq!(
        view.signature_text(),
        "function make ( ) : { value : number } ;"
    );

    // Truncated and keyword-only heads stay safe views (fail-closed).
    for source in ["function", "function broken(", "function broken(value:"] {
        let declarations = function_views(source);
        for declaration in declarations {
            assert!(declaration.body().is_none(), "{source}");
            assert!(!declaration.signature_text().is_empty() || declaration.range().is_empty());
        }
    }
}

#[test]
fn an_anonymous_default_export_keeps_the_expression_without_its_wrapper() {
    let source = "declare namespace Thing { const a: number }\nexport default Thing;\nexport default 1 + 2;\nexport default call();\nexport default class { m() {} }\nexport default function () {}\nexport = Thing;\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let file = SourceFile::cast(&parsed.green).expect("source file");
    let exports: Vec<AnonymousDefaultExport> = file.anonymous_default_exports();
    assert_eq!(exports.len(), 3, "only the wrapper-less expressions");
    assert_eq!(
        slice_range(source, exports[0].range()),
        "export default Thing;"
    );
    assert_eq!(
        exports[0]
            .identifier()
            .map(|token| token.text().to_string()),
        Some("Thing".to_string())
    );
    assert_eq!(
        slice_range(source, exports[0].statement().range()),
        "Thing;"
    );
    assert_eq!(
        slice_range(source, exports[1].range()),
        "export default 1 + 2;"
    );
    assert!(exports[1].identifier().is_none());
    assert_eq!(
        slice_range(source, exports[2].range()),
        "export default call();"
    );
    assert!(exports[2].identifier().is_none());
    // The declaration-wrapped forms keep their declaration nodes, so they are
    // absent from this list: the three above are the wrapper-less statements.
}

#[test]
fn overload_groups_split_signatures_from_the_implementation_in_source_order() {
    let source = "function route(value: number): string;\nfunction route(value: string): string;\nfunction route(value: number | string) { return String(value); }";
    let declarations = function_views(source);
    assert_eq!(declarations.len(), 3);
    let groups = overload_groups(&declarations);
    assert_eq!(groups.len(), 1);
    let group = &groups[0];
    assert_eq!(group.name(), "route");
    assert_eq!(group.len(), 3);
    assert!(group.is_overloaded());
    assert_eq!(
        group
            .signatures()
            .map(FunctionDecl::range)
            .collect::<Vec<_>>(),
        vec![declarations[0].range(), declarations[1].range()],
        "signatures stay in source order"
    );
    assert_eq!(
        group.implementation().map(FunctionDecl::range),
        Some(declarations[2].range())
    );
    assert_eq!(
        slice_range(source, group.signatures().next().unwrap().header_range()),
        "function route(value: number): string;"
    );

    // A group with no bodyless declaration still groups at the syntax layer;
    // the selection rule is the caller's.
    let implementations = function_views("function twice() {}\nfunction twice() {}");
    let groups = overload_groups(&implementations);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].signatures().count(), 0);
    assert_eq!(
        groups[0].implementation().map(FunctionDecl::range),
        Some(implementations[0].range())
    );

    // Anonymous declarations form no group; distinct names keep appearance
    // order.
    let mixed =
        function_views("function first() {}\nexport default function () {}\nfunction second() {}");
    assert_eq!(
        overload_groups(&mixed)
            .iter()
            .map(|group| group.name().to_string())
            .collect::<Vec<_>>(),
        ["first", "second"].map(str::to_string)
    );
}

#[test]
fn declaration_spaces_classify_the_declaration_kinds() {
    assert_eq!(
        DeclarationSpaces::for_kind(SyntaxKind::FunctionDeclaration),
        DeclarationSpaces::VALUE
    );
    assert_eq!(
        DeclarationSpaces::for_kind(SyntaxKind::VariableDeclaration),
        DeclarationSpaces::VALUE
    );
    let class = DeclarationSpaces::for_kind(SyntaxKind::ClassDeclaration);
    assert!(class.contains(DeclarationSpaces::VALUE | DeclarationSpaces::TYPE));
    assert_eq!(
        DeclarationSpaces::for_kind(SyntaxKind::StructDeclaration),
        class
    );
    assert_eq!(
        DeclarationSpaces::for_kind(SyntaxKind::InterfaceDeclaration),
        DeclarationSpaces::TYPE
    );
    assert_eq!(
        DeclarationSpaces::for_kind(SyntaxKind::TypeAliasDeclaration),
        DeclarationSpaces::TYPE
    );
    assert_eq!(
        DeclarationSpaces::for_kind(SyntaxKind::AnnotationDeclaration),
        DeclarationSpaces::TYPE
    );
    let enum_spaces = DeclarationSpaces::for_kind(SyntaxKind::EnumDeclaration);
    assert!(enum_spaces.contains(
        DeclarationSpaces::VALUE | DeclarationSpaces::TYPE | DeclarationSpaces::NAMESPACE
    ));
    let namespace = DeclarationSpaces::for_kind(SyntaxKind::NamespaceDeclaration);
    assert!(namespace.contains(DeclarationSpaces::VALUE | DeclarationSpaces::NAMESPACE));
    assert!(!namespace.contains(DeclarationSpaces::TYPE));
    assert!(DeclarationSpaces::for_kind(SyntaxKind::SourceFile).is_empty());
}

// --------------------------------------- module declaration views

/// Every top-level module-declaration view of `source`, in source order.
fn module_decls(source: &str) -> Vec<ModuleDecl> {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    children_with_ranges(&parsed.green, TextPosition::new(0))
        .into_iter()
        .filter_map(|(child, range)| match child {
            GreenElement::Node(node) => ModuleDecl::cast(NodeRef::new(&node, range.start())),
            GreenElement::Token(_) => None,
        })
        .collect()
}

#[test]
fn module_decl_variable_views_read_declarators_and_keywords() {
    let source = "const a = 1, b: number = 2;\nlet c;\nvar 名字 = '值';\n";
    let views = module_decls(source);
    assert_eq!(views.len(), 3, "one view per variable statement");
    assert_eq!(views[0].kind(), ModuleDeclKind::Variable);
    assert_eq!(views[0].variable_kind(), Some(VariableKind::Const));
    assert_eq!(views[1].variable_kind(), Some(VariableKind::Let));
    assert_eq!(views[2].variable_kind(), Some(VariableKind::Var));
    assert_eq!(views[0].spaces(), DeclarationSpaces::VALUE);
    assert!(
        views[0].name().is_none(),
        "a variable statement names its declarators, not itself"
    );
    assert_eq!(
        views[0].name_range(),
        TextRange::empty(views[0].range().start())
    );
    for view in &views {
        assert_eq!(view.body_range(), None, "a variable statement has no body");
        assert!(
            view.declarators()
                .iter()
                .all(|declarator| declarator.name().is_some())
        );
    }
    let declarators = views[0].declarators();
    assert_eq!(declarators.len(), 2, "one declarator per binding");
    assert_eq!(text_at(source, declarators[0].range()), "a = 1");
    assert_eq!(text_at(source, declarators[1].range()), "b: number = 2");
    assert_eq!(
        text_at(source, declarators[1].name().expect("name").range()),
        "b"
    );
    assert_eq!(
        declarators[1].name_range(),
        declarators[1].name().expect("name").range()
    );
    assert_eq!(text_at(source, views[1].declarators()[0].range()), "c");
    assert_eq!(
        text_at(
            source,
            views[2].declarators()[0].name().expect("name").range()
        ),
        "名字"
    );
    assert_eq!(views[0].signature_text(), "const a = 1 , b : number = 2 ;");

    // A destructured declarator keeps the historical nameless entry: no name
    // token, and the empty span at the declarator's own start.
    let destructured = module_decls("export const { p, q } = obj;\n");
    assert!(destructured[0].is_exported());
    let declarators = destructured[0].declarators();
    assert_eq!(declarators.len(), 1);
    assert!(declarators[0].name().is_none());
    assert_eq!(
        declarators[0].name_range(),
        TextRange::empty(declarators[0].range().start())
    );
}

#[test]
fn module_decl_views_read_names_bodies_and_spaces_per_family() {
    let source = "export enum E { A }\n\
                  namespace A.B { }\n\
                  module M { }\n\
                  type T = number;\n\
                  @interface I { a: number }\n";
    let views = module_decls(source);
    assert_eq!(views.len(), 5, "one view per declaration");
    let (enum_, namespace, module, alias, annotation) =
        (&views[0], &views[1], &views[2], &views[3], &views[4]);

    assert_eq!(enum_.kind(), ModuleDeclKind::Enum);
    assert_eq!(enum_.name().expect("name").text(), "E");
    assert_eq!(text_at(source, enum_.body_range().expect("body")), "{ A }");
    assert!(enum_.is_exported() && !enum_.is_default());
    assert!(enum_.spaces().contains(
        DeclarationSpaces::VALUE | DeclarationSpaces::TYPE | DeclarationSpaces::NAMESPACE
    ));

    assert_eq!(namespace.kind(), ModuleDeclKind::Namespace);
    assert_eq!(namespace.name().expect("name").text(), "A");
    assert_eq!(
        text_at(source, namespace.body_range().expect("body")),
        "{ }"
    );
    assert!(namespace.spaces().contains(DeclarationSpaces::NAMESPACE));
    assert!(!namespace.spaces().contains(DeclarationSpaces::TYPE));

    assert_eq!(module.kind(), ModuleDeclKind::Namespace);
    assert_eq!(module.name().expect("name").text(), "M");

    assert_eq!(alias.kind(), ModuleDeclKind::TypeAlias);
    assert_eq!(alias.name().expect("name").text(), "T");
    assert_eq!(alias.body_range(), None, "a type alias has no brace body");
    assert_eq!(alias.signature_text(), "type T = number ;");
    assert_eq!(alias.spaces(), DeclarationSpaces::TYPE);

    assert_eq!(annotation.kind(), ModuleDeclKind::Annotation);
    assert_eq!(annotation.name().expect("name").text(), "I");
    assert_eq!(
        text_at(source, annotation.body_range().expect("body")),
        "{ a: number }"
    );
    assert!(!annotation.is_exported());
    assert_eq!(annotation.spaces(), DeclarationSpaces::TYPE);
}

/// `export @interface` and `export declare @interface` are exported module
/// declarations, not statements: the typed module-declaration view reads the
/// same modifier, name and body ranges as for the other four families.
#[test]
fn module_decl_annotation_view_reads_the_export_modifier_and_keeps_its_body() {
    let source = "export @interface Exported { a: number }\nexport declare @interface Ambient {}\n";
    let views = module_decls(source);
    assert_eq!(views.len(), 2, "one view per declaration");
    for (view, name, body) in [
        (&views[0], "Exported", "{ a: number }"),
        (&views[1], "Ambient", "{}"),
    ] {
        assert_eq!(view.kind(), ModuleDeclKind::Annotation);
        assert_eq!(view.name().expect("name").text(), name);
        assert_eq!(text_at(source, view.body_range().expect("body")), body);
        assert!(view.is_exported() && !view.is_default());
        assert_eq!(view.spaces(), DeclarationSpaces::TYPE);
    }
}

#[test]
fn module_decl_views_keep_unicode_and_crlf_ranges_on_the_source() {
    let source = "enum 名字 {\r\n  值,\r\n}\r\nnamespace 模块 { const x = 1; }\r\n";
    let views = module_decls(source);
    assert_eq!(views.len(), 2);
    assert_eq!(views[0].name().expect("name").text(), "名字");
    assert_eq!(
        text_at(source, views[0].body_range().expect("body")),
        "{\r\n  值,\r\n}"
    );
    assert_eq!(views[0].signature_text(), "enum 名字");
    assert_eq!(views[1].name().expect("name").text(), "模块");
    assert_eq!(views[1].signature_text(), "namespace 模块");
    for view in &views {
        assert!(
            view.range().start() <= view.name_range().start()
                && view.name_range().end() <= view.range().end(),
            "the name span lies inside the declaration"
        );
    }
}

#[test]
fn module_decl_views_answer_absence_on_truncated_heads() {
    // A bare keyword: no name, no body, the keyword alone is the signature.
    for (source, text) in [
        ("const", "const"),
        ("let", "let"),
        ("enum", "enum"),
        ("namespace", "namespace"),
        ("type", "type"),
    ] {
        let views = module_decls(source);
        assert_eq!(views.len(), 1, "{source}: one declaration");
        let view = &views[0];
        assert!(view.name().is_none(), "{source}: no name");
        assert_eq!(
            view.name_range(),
            TextRange::empty(view.range().start()),
            "{source}: empty name span at the declaration start"
        );
        assert_eq!(view.body_range(), None, "{source}: no body");
        assert_eq!(view.signature_text(), text, "{source}: signature");
    }
    assert_eq!(
        module_decls("const")[0].variable_kind(),
        Some(VariableKind::Const)
    );
    assert!(module_decls("const")[0].declarators().is_empty());

    // An unclosed body still runs from its `{` to the node end (the ItemTree
    // contract), and the signature stops at that brace.
    let broken = module_decls("enum E { A");
    assert_eq!(
        text_at("enum E { A", broken[0].body_range().expect("body")),
        "{ A"
    );
    assert_eq!(broken[0].signature_text(), "enum E");
    let namespace = module_decls("namespace A {");
    assert_eq!(
        text_at("namespace A {", namespace[0].body_range().expect("body")),
        "{"
    );
}

#[test]
fn module_decl_views_refuse_every_other_node_kind() {
    let source = "class C { }\nfunction f() {}\nimport { a } from './m';\nconst x = 1;\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let mut other = 0usize;
    let mut module_decls_seen = 0usize;
    for (child, range) in children_with_ranges(&parsed.green, TextPosition::new(0)) {
        let GreenElement::Node(node) = child else {
            continue;
        };
        let view = ModuleDecl::cast(NodeRef::new(&node, range.start()));
        match node.kind() {
            SyntaxKind::ClassDeclaration
            | SyntaxKind::FunctionDeclaration
            | SyntaxKind::ImportDeclaration => {
                assert!(view.is_none(), "{:?} must not cast", node.kind());
                other += 1;
            }
            SyntaxKind::VariableDeclaration => {
                assert!(view.is_some());
                module_decls_seen += 1;
            }
            _ => {}
        }
    }
    assert_eq!(other, 3, "three foreign declaration kinds were exercised");
    assert_eq!(module_decls_seen, 1);
}

// ------------------------------ member bodies and annotation payloads

/// Every member-body view of `source`, in source order.
fn member_bodies(source: &str) -> Vec<MemberBody> {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    all_nodes(&parsed.green)
        .into_iter()
        .filter_map(|ranged| MemberBody::cast(NodeRef::new(&ranged.node, ranged.range.start())))
        .collect()
}

#[test]
fn member_body_views_enumerate_member_heads_in_source_order() {
    let source = "interface I<T> extends Base<T> {\n\
                  \x20 readonly a: number;\n\
                  \x20 b?: string;\n\
                  \x20 m(value: T): void;\n\
                  \x20 get g(): number;\n\
                  \x20 set g(value: number);\n\
                  \x20 [key: string]: unknown;\n\
                  \x20 (): void;\n\
                  \x20 new (): I<T>;\n\
                  }\n";
    let bodies = member_bodies(source);
    assert_eq!(bodies.len(), 1, "one interface body");
    let heads: Vec<MemberHead> = bodies[0].members().collect();
    // Each head points at the member node the parser built, of the kind that
    // node has in an interface body; the index, call and construct signatures
    // are not heads at all.
    // The parser lowers an interface body's members to the same node kinds a
    // class body uses: a property is a `FieldDeclaration`, a method and an
    // accessor are `FunctionDeclaration` (the head's role separates them).
    let expected_kinds = [
        SyntaxKind::FieldDeclaration,
        SyntaxKind::FieldDeclaration,
        SyntaxKind::FunctionDeclaration,
        SyntaxKind::FunctionDeclaration,
        SyntaxKind::FunctionDeclaration,
    ];
    assert_eq!(heads.len(), expected_kinds.len(), "member head count");
    for (head, expected) in heads.iter().zip(expected_kinds) {
        assert_eq!(
            head.node().syntax().kind(),
            expected,
            "a head points at the member node of that kind"
        );
        assert!(
            bodies[0].range().contains_range(head.node().range()),
            "a head node lies inside its body"
        );
        assert_eq!(
            text_at(source, head.name_range()),
            head.name_text(),
            "the name range slices the member name as written"
        );
    }
    assert_eq!(
        heads
            .iter()
            .map(|head| (head.name_value().to_string(), head.role()))
            .collect::<Vec<_>>(),
        [
            ("a".to_string(), ViewMemberRole::Property),
            ("b".to_string(), ViewMemberRole::Property),
            ("m".to_string(), ViewMemberRole::Callable),
            ("g".to_string(), ViewMemberRole::Callable),
            ("g".to_string(), ViewMemberRole::Callable),
        ],
        "property/method/accessor heads in source order; index, call and construct \
         signatures are not member heads"
    );
    // A property head carries its annotation payload; a callable head does not,
    // even though the method has a return annotation.
    assert_eq!(
        heads[0]
            .type_annotation()
            .map(|payload| text_at(source, payload.range())),
        Some("number")
    );
    assert_eq!(
        heads[1]
            .type_annotation()
            .map(|payload| text_at(source, payload.range())),
        Some("string")
    );
    assert!(heads[2].type_annotation().is_none());
    assert_eq!(
        heads[0].type_range(),
        heads[0].type_annotation().map(|payload| payload.range()),
        "the published range is the payload's range"
    );
    // The standalone reader answers the same payload for a member node.
    assert_eq!(
        annotation_payload(&heads[0].node()).map(|payload| text_at(source, payload.range())),
        Some("number")
    );
    // The node-level reader is positional — `the first annotation child's
    // payload` — exactly the rule the analysis surface had before batch F; for
    // a callable that is its **first parameter** annotation, which is why every
    // production caller gates on the head's role before reading it.
    assert_eq!(
        annotation_payload(&heads[2].node()).map(|payload| text_at(source, payload.range())),
        Some("T")
    );
}

#[test]
fn member_body_views_cover_type_literals_and_container_bodies() {
    let source = "type Alias = { a: string; m(): void };\n\
                  const inline: { b: number } = value;\n\
                  class C { x: number; m() {} }\n\
                  struct S { s: string; }\n\
                  const Expr = class { e(): void {} };\n";
    let bodies = member_bodies(source);
    let heads: Vec<String> = bodies
        .iter()
        .flat_map(|body| body.members().map(|head| head.name_value().to_string()))
        .collect();
    assert_eq!(
        heads,
        ["a", "m", "b", "x", "m", "s", "e"],
        "a type literal, an inline type literal, a class, a struct and a class expression"
    );
    // Every head node is inside the body node, and every body node is one of the
    // five member-body kinds.
    for body in &bodies {
        assert!(matches!(
            body.node().syntax().kind(),
            SyntaxKind::InterfaceDeclaration
                | SyntaxKind::TypeLiteral
                | SyntaxKind::ClassDeclaration
                | SyntaxKind::StructDeclaration
                | SyntaxKind::ClassExpression
        ));
        for head in body.members() {
            assert!(
                body.range().contains_range(head.node().range()),
                "a member head lies inside its body"
            );
        }
    }
}

#[test]
fn member_body_views_classify_signature_members_from_the_same_sequence() {
    let source = "type T = { a: string; m(): void; get g(): number; set g(v: number); \
                  [key: string]: unknown; (): void; new (): T; readonly r: number };";
    let bodies = member_bodies(source);
    assert_eq!(bodies.len(), 1, "one type literal body");
    let kinds: Vec<MemberKind> = bodies[0]
        .member_declarations()
        .map(|member| member.kind())
        .collect();
    assert_eq!(
        kinds,
        [
            MemberKind::Field,
            MemberKind::Method,
            MemberKind::GetAccessor,
            MemberKind::SetAccessor,
            MemberKind::IndexSignature,
            MemberKind::CallSignature,
            MemberKind::ConstructSignature,
            MemberKind::Field,
        ],
        "the one member table classifies properties, callables and signatures"
    );
    // The head projection is the same sequence minus the members it cannot name.
    let heads: Vec<String> = bodies[0]
        .members()
        .map(|head| head.name_value().to_string())
        .collect();
    assert_eq!(heads, ["a", "m", "g", "g", "r"]);
    let declarations: Vec<String> = bodies[0]
        .member_declarations()
        .map(|member| {
            let range = member.node().range();
            text_at(source, range).to_string()
        })
        .collect();
    assert!(declarations[4].starts_with("[key: string]"));
    assert!(declarations[5].starts_with("()"));
    assert!(declarations[6].starts_with("new ()"));
}

#[test]
fn index_signature_views_read_readonly_only_as_a_modifier() {
    // The type-literal form: a leading `readonly` is a modifier, a member
    // *named* `readonly` is not.
    let source = "type T = { readonly [key: string]: number; [readonly: string]: number };";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let signatures: Vec<IndexSignatureDecl> = all_nodes(&parsed.green)
        .into_iter()
        .filter_map(|ranged| {
            IndexSignatureDecl::cast(NodeRef::new(&ranged.node, ranged.range.start()))
        })
        .collect();
    assert_eq!(signatures.len(), 2);
    assert!(signatures[0].is_readonly());
    assert!(!signatures[1].is_readonly());
    assert_eq!(signatures[0].name().unwrap().text(), "key");
    assert_eq!(signatures[1].name().unwrap().text(), "readonly");
    assert_eq!(signatures[0].type_annotations().count(), 2);

    // The class/interface member form uses a `FieldDeclaration` wrapper. The
    // rule is the same two-token one: only a `readonly` **first** token is a
    // modifier, so a word before it keeps the historical conservative answer.
    let source = "class C { readonly [key: string]: number; [plain: string]: number; }";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let signatures: Vec<IndexSignatureDecl> = all_nodes(&parsed.green)
        .into_iter()
        .filter_map(|ranged| {
            IndexSignatureDecl::cast(NodeRef::new(&ranged.node, ranged.range.start()))
        })
        .collect();
    assert_eq!(signatures.len(), 2);
    assert!(signatures[0].is_readonly());
    assert!(!signatures[1].is_readonly());
    assert_eq!(signatures[0].name().unwrap().text(), "key");
    assert_eq!(signatures[1].name().unwrap().text(), "plain");

    // A modifier written before `readonly` keeps the historical conservative
    // `is_readonly` answer, and the view's name is still the declared key: the
    // token after `[`. The old analysis helper (first `Ident` after its
    // two-token check) would have answered `public` here, but the body
    // lowering only calls that helper for a type-literal `TypeIndexSignature`
    // node, never for this class-member `FieldDeclaration` shape.
    let source = "class C { public readonly [key: string]: number; }";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let signature = all_nodes(&parsed.green)
        .into_iter()
        .find_map(|ranged| {
            IndexSignatureDecl::cast(NodeRef::new(&ranged.node, ranged.range.start()))
        })
        .expect("a class-member index signature");
    assert!(!signature.is_readonly(), "{source}");
    assert_eq!(signature.name().unwrap().text(), "key", "{source}");

    // Truncated members keep their readable facts without panicking.
    for source in [
        "type T = { readonly [key: string",
        "class C { readonly [key",
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        for ranged in all_nodes(&parsed.green) {
            if let Some(signature) =
                IndexSignatureDecl::cast(NodeRef::new(&ranged.node, ranged.range.start()))
            {
                let _ = signature.is_readonly();
                let _ = signature.name();
                let _ = signature.type_annotations().count();
            }
        }
    }
}

#[test]
fn member_body_views_keep_unicode_crlf_and_truncated_bodies_on_the_source() {
    let source = "interface 接口 {\r\n  名字: string;\r\n}\r\n";
    let bodies = member_bodies(source);
    assert_eq!(bodies.len(), 1);
    let heads: Vec<_> = bodies[0].members().collect();
    assert_eq!(heads.len(), 1);
    assert_eq!(heads[0].name_value(), "名字");
    assert_eq!(
        heads[0]
            .type_annotation()
            .map(|payload| text_at(source, payload.range())),
        Some("string")
    );
    // A body the parser never closes still enumerates the members it did build.
    let truncated = member_bodies("interface I { a: number;");
    assert_eq!(truncated.len(), 1);
    assert_eq!(truncated[0].members().count(), 1);
}

#[test]
fn member_body_views_refuse_nodes_that_are_not_member_bodies() {
    let source =
        "enum E { A }\nfunction f() {}\nnamespace N { }\nimport { a } from './m';\nconst x = 1;\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let mut refused = 0usize;
    for (child, range) in children_with_ranges(&parsed.green, TextPosition::new(0)) {
        let GreenElement::Node(node) = child else {
            continue;
        };
        match node.kind() {
            SyntaxKind::EnumDeclaration
            | SyntaxKind::FunctionDeclaration
            | SyntaxKind::NamespaceDeclaration
            | SyntaxKind::ImportDeclaration
            | SyntaxKind::VariableDeclaration => {
                assert!(
                    MemberBody::cast(NodeRef::new(&node, range.start())).is_none(),
                    "{:?} must not cast as a member body",
                    node.kind()
                );
                refused += 1;
            }
            _ => {}
        }
    }
    assert_eq!(refused, 5, "five foreign node kinds were exercised");
}

// --------------------------- declared parameter names and annotation payloads

/// The slots of every callable in `source`, in source order.
fn parameter_slots(source: &str) -> Vec<Parameter> {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    all_nodes(&parsed.green)
        .into_iter()
        .filter_map(|ranged| MethodDecl::cast(NodeRef::new(&ranged.node, ranged.range.start())))
        .flat_map(|method| {
            method
                .parameters()
                .into_iter()
                .flat_map(|list| list.parameters().collect::<Vec<_>>())
        })
        .collect()
}

/// A slot's declared name is its binding's identifier, or — for a type-side
/// signature, which spells parameters as bare tokens — the first non-modifier
/// identifier. A destructuring pattern and a recovered junk slot declare none.
#[test]
fn parameter_declared_name_is_the_binding_or_the_bare_type_side_name() {
    for (source, expected) in [
        ("class A { constructor(value: number) {} }", Some("value")),
        (
            "class A { constructor(public value: number) {} }",
            Some("value"),
        ),
        ("class A { constructor(public: number) {} }", Some("public")),
        ("class A { constructor({ value }: Model) {} }", None),
        ("class A { constructor([first]: number[]) {} }", None),
        ("class A { constructor(= 1) {} }", None),
        ("class A { constructor(123) {} }", None),
        ("class A { constructor(in: number) {} }", None),
        ("class A { constructor(for: number) {} }", None),
        ("type T = { m(value: number): void };", Some("value")),
        ("type T = { m(public: number): void };", None),
        ("type T = { m(in: number): void };", None),
        (
            "type T = { m(value: number = fallback): void };",
            Some("value"),
        ),
        ("type T = { m(: number = fallback): void };", None),
        ("interface I { (value: number): void; }", Some("value")),
    ] {
        let slots = parameter_slots(source);
        assert_eq!(slots.len(), 1, "{source}");
        let declared = slots[0].declared_name();
        assert_eq!(
            declared.as_ref().map(|name| name.text()),
            expected,
            "{source}"
        );
        if let Some(name) = declared {
            assert_eq!(
                text_at(source, name.range()),
                name.text(),
                "{source}: the name is the source token it names"
            );
            assert!(
                slots[0].range().contains_range(name.range()),
                "{source}: the name lies inside its slot"
            );
        }
    }
}

/// A type-side parameter has no `BindingIdentifier`; its declared name and its
/// type payload must still be answered from the bare slot (`m(value: number)`).
#[test]
fn a_type_side_parameter_keeps_its_bare_name_and_type_payload() {
    let source = "type T = { m(value: number, other?: string): void };";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let method = all_nodes(&parsed.green)
        .into_iter()
        .find_map(|ranged| MethodDecl::cast(NodeRef::new(&ranged.node, ranged.range.start())))
        .expect("the type-side method");
    let slots: Vec<Parameter> = method
        .parameters()
        .expect("parameter list")
        .parameters()
        .collect();
    assert_eq!(slots.len(), 2);
    for (slot, name, payload) in [
        (&slots[0], "value", "number"),
        (&slots[1], "other", "string"),
    ] {
        assert!(
            slot.name().is_none(),
            "a type-side parameter has no BindingIdentifier"
        );
        assert_eq!(slot.declared_name().expect("bare name").text(), name);
        let ty = slot.type_payload().expect("type payload");
        assert_eq!(text_at(source, ty.range()), payload);
    }
}

/// [`annotation_payload_of`] is the **annotation node's** first node child — the
/// same reading [`annotation_payload`] performs after finding the annotation —
/// and never the annotation itself.
#[test]
fn annotation_payload_of_is_the_annotation_payload() {
    let source = "class Store { value: Result<Input | Error> = source; }";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let mut checked = 0usize;
    for ranged in all_nodes(&parsed.green) {
        if ranged.node.kind() != SyntaxKind::TypeAnnotation {
            continue;
        }
        let annotation = NodeRef::new(&ranged.node, ranged.range.start());
        let payload = annotation_payload_of(&annotation).expect("annotation payload");
        assert_eq!(
            payload.range(),
            annotation
                .children()
                .next()
                .map(|c| c.range())
                .unwrap_or_default()
        );
        assert_eq!(payload.syntax().kind(), SyntaxKind::GenericType);
        assert!(ranged.range.contains_range(payload.range()));
        checked += 1;
    }
    assert_eq!(checked, 1, "the property annotation");
    let leaf = all_nodes(&parsed.green)
        .into_iter()
        .find(|ranged| ranged.node.kind() == SyntaxKind::TypeReference)
        .expect("a leaf type reference");
    assert!(
        annotation_payload_of(&NodeRef::new(&leaf.node, leaf.range.start())).is_none(),
        "a node with no node child has no payload"
    );
}

// -------------------------------------- statement/item stream (§28, G)

/// The statement stream is a projection of the CST's own item list: every
/// top-level statement of the file is one `Statement`, in source order, and its
/// kind/range are the direct child node's.
#[test]
fn the_statement_stream_lists_the_source_files_own_items() {
    let source = concat!(
        "import { helper } from './helpers';\n",
        "const kept = helper();\n",
        "function run(a: number) { return a; }\n",
        "if (kept) { const inner = kept; }\n",
    );
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let file = SourceFile::cast(&parsed.green).expect("a source file");
    let statements = file.statements();
    let expected: Vec<Ranged> = all_nodes(&parsed.green)
        .into_iter()
        .find(|ranged| ranged.node.kind() == SyntaxKind::SourceFile)
        .map(|root| root.children())
        .unwrap_or_default()
        .into_iter()
        .filter(|child| {
            child.node.kind().is_statement()
                || child.node.kind().is_declaration()
                || child.node.kind() == SyntaxKind::ExportAssignment
        })
        .collect();
    assert_eq!(statements.len(), expected.len());
    for (statement, expected) in statements.iter().zip(expected.iter()) {
        assert_eq!(statement.kind(), expected.node.kind());
        assert_eq!(statement.range(), expected.range);
        assert_eq!(
            &source[usize::from(statement.range().start())..usize::from(statement.range().end())],
            expected.text(source),
        );
    }
    // The function statement answers the callable and declaration views.
    let function = statements
        .iter()
        .find(|statement| statement.kind() == SyntaxKind::FunctionDeclaration)
        .expect("the function statement");
    let callable = function.callable().expect("a callable view");
    assert_eq!(callable.range(), function.range());
    assert!(function.declaration().is_some());

    // The control statement's direct statement children are its body block,
    // and the block's own statements are reachable through the block view.
    let control = statements
        .iter()
        .find(|statement| statement.kind() == SyntaxKind::IfStatement)
        .expect("the if statement");
    let block_statement = control
        .statements()
        .into_iter()
        .find(|statement| statement.kind() == SyntaxKind::BlockStatement)
        .expect("the if's block");
    let block = block_statement.block().expect("a block view");
    assert_eq!(block.range(), block_statement.range());
    let inner = block.statements();
    assert_eq!(inner.len(), 1);
    assert_eq!(inner[0].kind(), SyntaxKind::VariableDeclaration);
}

/// The callable projection yields every callable node of the tree in source
/// order — including the ones in expression position, which no statement list
/// contains directly.
#[test]
fn the_callable_stream_lists_every_callable_in_source_order() {
    let mut sources: Vec<String> = SHAPES.iter().map(|s| s.to_string()).collect();
    sources.extend([
        "const f = (x) => x;\nconst g = function (y) { return y; };\n".to_string(),
        "class C { m(a: number) {} }\nconst c = class { n(b: string) {} };\n".to_string(),
        "function outer() { function inner(a: number) {} const arrow = (b) => b; }\n".to_string(),
        "namespace N { export function f(a: number) {} }\n".to_string(),
        "const literal = { make(a: number) { return a; } };\n".to_string(),
        "interface I { m(a: number): void; }\n".to_string(),
        "declare function ambient(a: number): void;\n".to_string(),
        "function decorated(@Dec(1, 2) value: number) {}\n".to_string(),
        "const nested = () => { const deeper = (x: number) => x; };\n".to_string(),
        "async function asyncFunction(a: number) {}\n".to_string(),
    ]);
    let mut callables = 0usize;
    for source in &sources {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let file = SourceFile::cast(&parsed.green).expect("a source file");
        let expected: Vec<TextRange> = all_nodes(&parsed.green)
            .into_iter()
            .filter(|ranged| {
                matches!(
                    ranged.node.kind(),
                    SyntaxKind::FunctionDeclaration
                        | SyntaxKind::FunctionExpression
                        | SyntaxKind::ArrowFunctionExpression
                )
            })
            .map(|ranged| ranged.range)
            .collect();
        let views = file.callables();
        assert_eq!(
            views.len(),
            expected.len(),
            "one view per callable node ({source:?})",
        );
        for (view, range) in views.iter().zip(expected.iter()) {
            assert_eq!(view.range(), *range, "source order ({source:?})");
            assert_eq!(
                view.node().syntax().text(),
                source[usize::from(range.start())..usize::from(range.end())],
            );
        }
        callables += views.len();
    }
    assert_eq!(
        callables, 31,
        "the callable stream's exercised count is measured; a view or shape change must \
         update it explicitly",
    );
}

/// The outermost binding patterns of a tree: a pattern whose ancestors are not
/// patterns, so a nested pattern's leaves are not counted twice.
fn outermost_binding_patterns(parsed: &arkts_lsp::syntax::ParseOutput) -> Vec<Ranged> {
    let mut patterns = Vec::new();
    let mut stack = vec![Ranged {
        node: parsed.green.clone(),
        range: TextRange::new(TextPosition::new(0), parsed.green.text_len()),
    }];
    while let Some(current) = stack.pop() {
        if BindingPattern::can_cast(current.node.kind()) {
            patterns.push(current);
            continue;
        }
        for child in current.children().into_iter().rev() {
            stack.push(child);
        }
    }
    patterns
}

/// A binding pattern's leaves are exactly the names it declares, in source
/// order, with token spans — including nested patterns, rest elements,
/// defaults, computed keys, and the parser's recovered key-without-`:` shape
/// (which declares nothing).
#[test]
fn binding_pattern_leaves_are_the_declared_names() {
    let cases: &[(&str, &[&str])] = &[
        ("const { x, y: z, [k]: w } = v;", &["x", "z", "w"]),
        ("const { a: { b: [c, { d }] } } = v;", &["c", "d"]),
        ("const [a, , b = 1, ...tail] = v;", &["a", "b", "tail"]),
        ("const { ...rest } = v;", &["rest"]),
        ("const { a, b } = v;", &["a", "b"]),
        (
            "const { 'key': value, 1: numeric } = v;",
            &["value", "numeric"],
        ),
        ("const { [computed]: target } = v;", &["target"]),
        ("const { 1 value } = v;", &[]),
        ("const { a { b } } = v;", &["a", "b"]),
        ("const { } = v;", &[]),
        ("const [ ] = v;", &[]),
        (
            "function f({ x, y: z }, [a, ...rest]) {}",
            &["x", "z", "a", "rest"],
        ),
    ];
    for (source, expected) in cases {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let patterns = outermost_binding_patterns(&parsed);
        assert!(!patterns.is_empty(), "no binding pattern in {source:?}");
        let mut leaves = Vec::new();
        for ranged in &patterns {
            let pattern = BindingPattern::at(NodeRef::new(&ranged.node, ranged.range.start()))
                .expect("a binding pattern");
            for leaf in pattern.leaves() {
                assert_eq!(
                    &source[usize::from(leaf.range().start())..usize::from(leaf.range().end())],
                    leaf.text(),
                    "the leaf token's span must slice the source to its own text",
                );
                leaves.push(leaf.text().to_string());
            }
        }
        assert_eq!(leaves, expected.to_vec(), "the leaves in {source:?}");
    }
}

/// A generic arrow's type-parameter prefix is **flat tokens** (the parser has
/// no `TypeParameterList` node for arrows), and it may contain a parenthesised
/// function type. The callable's parameter list must therefore be read after
/// the whole `<…>` prefix; reading the first `(` would find the nested type
/// (`<T extends Promise<(x: number) => void>>(value: T) => …`).
#[test]
fn a_generic_arrow_parameter_list_skips_the_flat_type_parameter_prefix() {
    use arkts_lsp::syntax::typed_ast::declarations::Callable;

    fn outline_callables(
        items: &[arkts_lsp::syntax::Item],
        out: &mut Vec<arkts_lsp::syntax::Item>,
    ) {
        for item in items {
            if matches!(
                item.kind,
                arkts_lsp::syntax::ItemKind::Function | arkts_lsp::syntax::ItemKind::ArrowFunction
            ) {
                out.push(item.clone());
            }
            outline_callables(&item.members, out);
        }
    }

    let cases: &[(&str, &str)] = &[
        (
            "const h = <T extends Promise<(x: number) => void>>(value: T) => { return value; };",
            "(value: T)",
        ),
        ("const t = <T>(value: T) => value;", "(value: T)"),
        ("const c = <T,>(x: T) => x;", "(x: T)"),
        (
            "const p = (a: number, b: string) => a;",
            "(a: number, b: string)",
        ),
        (
            "const q = (a: Array<Map<string, number>>) => a;",
            "(a: Array<Map<string, number>>)",
        ),
    ];
    for (source, expected) in cases {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let arrows: Vec<Ranged> = all_nodes(&parsed.green)
            .into_iter()
            .filter(|ranged| ranged.node.kind() == SyntaxKind::ArrowFunctionExpression)
            .collect();
        assert_eq!(arrows.len(), 1, "one arrow in {source:?}");
        let callable = Callable::at(NodeRef::new(&arrows[0].node, arrows[0].range.start()))
            .expect("a callable view");
        let parameters = callable.parameters().expect("a parameter list");
        assert_eq!(
            &source[usize::from(parameters.range().start())..usize::from(parameters.range().end())],
            *expected,
            "the arrow's parameter list in {source:?}",
        );
        let mut items = Vec::new();
        outline_callables(&parsed.module.items, &mut items);
        let outline = items
            .iter()
            .find(|item| item.kind == arkts_lsp::syntax::ItemKind::ArrowFunction)
            .expect("the outline arrow item");
        assert_eq!(
            parameters.range(),
            outline
                .signature
                .as_ref()
                .expect("the arrow's outline signature")
                .parameters_range,
            "the view and the outline agree on the parameter span ({source:?})",
        );
        // Arrow type parameters stay unrecorded on both sides: the parser
        // writes them as flat tokens, so the outline has no declaration for
        // them either.
        assert!(
            callable.type_parameters().is_empty(),
            "the arrow records no type-parameter declaration ({source:?})",
        );
        assert!(callable.is_expression());
        assert_eq!(callable.kind(), SyntaxKind::ArrowFunctionExpression);
    }

    // A function declaration is not an expression and keeps its declaration
    // head out of the parameter lookup.
    let parsed = parse_with_config(
        "function f<T>(value: T) { return value; }",
        ParseConfig::arkts(),
    );
    let function = all_nodes(&parsed.green)
        .into_iter()
        .find(|ranged| ranged.node.kind() == SyntaxKind::FunctionDeclaration)
        .expect("a function declaration");
    let callable = Callable::at(NodeRef::new(&function.node, function.range.start()))
        .expect("a callable view");
    assert!(!callable.is_expression());
    assert_eq!(
        &"function f<T>(value: T) { return value; }"[usize::from(
            callable.parameters().expect("parameters").range().start()
        )
            ..usize::from(callable.parameters().expect("parameters").range().end())],
        "(value: T)",
    );
    assert_eq!(callable.type_parameters().len(), 1);
}

/// A **top-level** expression statement is an `ExpressionStatement` node and
/// is part of the file's statement stream.
#[test]
fn a_top_level_call_statement_is_an_expression_statement() {
    let source = "work();\nconst kept = 1;\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let file = SourceFile::cast(&parsed.green).expect("a source file");
    let statements = file.statements();
    assert_eq!(statements[0].kind(), SyntaxKind::ExpressionStatement);
    assert_eq!(
        &source
            [usize::from(statements[0].range().start())..usize::from(statements[0].range().end())],
        "work();",
    );
    assert_eq!(statements[1].kind(), SyntaxKind::VariableDeclaration);
}

/// A **nested call-shaped** expression statement is the bare expression node,
/// so the statement stream does not hold it; other nested expression statements
/// keep their `ExpressionStatement` wrapper and do.
#[test]
fn a_nested_call_statement_stays_out_of_the_statement_stream() {
    let source = "function f() { g(); x = 1; }\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let file = SourceFile::cast(&parsed.green).expect("a source file");
    let function = file
        .statements()
        .into_iter()
        .find(|statement| statement.kind() == SyntaxKind::FunctionDeclaration)
        .expect("the function statement");
    let body = function.statements();
    assert_eq!(body.len(), 1, "only the assignment has a statement node");
    assert_eq!(body[0].kind(), SyntaxKind::ExpressionStatement);
    assert_eq!(
        &source[usize::from(body[0].range().start())..usize::from(body[0].range().end())],
        "x = 1;",
    );
    // The bare call is still a child node of the function, just not a statement.
    assert!(
        function
            .node()
            .children()
            .any(|child| child.syntax().kind() == SyntaxKind::CallExpression),
        "the call-shaped statement is the bare expression node",
    );
}

/// A function declaration's or class method's body is **flat** (its statements
/// are direct children of the callable), while an object-literal method's body
/// is one `BlockStatement` child — the two callable-body shapes the statement
/// projection must keep distinct.
#[test]
fn callable_bodies_are_flat_except_object_literal_methods() {
    let source = "function f() { return 1; }\nclass C { m() { return 2; } }\nconst o = { make() { return 3; } };\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let file = SourceFile::cast(&parsed.green).expect("a source file");

    let function = file
        .statements()
        .into_iter()
        .find(|statement| statement.kind() == SyntaxKind::FunctionDeclaration)
        .expect("the function");
    assert_eq!(function.statements().len(), 1);
    assert_eq!(function.statements()[0].kind(), SyntaxKind::ReturnStatement);

    let class = file
        .statements()
        .into_iter()
        .find(|statement| statement.kind() == SyntaxKind::ClassDeclaration)
        .expect("the class");
    let method = class
        .statements()
        .into_iter()
        .find(|member| member.kind() == SyntaxKind::FunctionDeclaration)
        .expect("the class method");
    assert_eq!(method.statements().len(), 1);
    assert_eq!(method.statements()[0].kind(), SyntaxKind::ReturnStatement);

    let callables = file.callables();
    let object_method = callables
        .iter()
        .find(|callable| {
            source[usize::from(callable.range().start())..usize::from(callable.range().end())]
                .starts_with("make() {")
        })
        .expect("the object literal's method");
    let direct: Vec<SyntaxKind> = object_method
        .node()
        .children()
        .map(|child| child.syntax().kind())
        .collect();
    assert_eq!(
        direct,
        [SyntaxKind::BlockStatement],
        "an object-literal method body is a block child",
    );
}

/// An arrow whose flat `<…>` type-parameter prefix never closes answers **no**
/// parameter list: the parser has no signature there either, and a group found
/// inside the truncated prefix would bind the wrong slots. The binder's
/// signature region then falls back to the outline's `parameters_range`.
#[test]
fn an_unclosed_arrow_type_parameter_prefix_answers_no_parameter_list() {
    use arkts_lsp::syntax::typed_ast::declarations::Callable;

    let source = "const h = <T(value: T) => value;";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let arrows: Vec<Ranged> = all_nodes(&parsed.green)
        .into_iter()
        .filter(|ranged| ranged.node.kind() == SyntaxKind::ArrowFunctionExpression)
        .collect();
    assert_eq!(arrows.len(), 1, "one recovered arrow in {source:?}");
    let callable = Callable::at(NodeRef::new(&arrows[0].node, arrows[0].range.start()))
        .expect("a callable view");
    assert!(
        callable.parameters().is_none(),
        "an unclosed type-parameter prefix must not lend a parameter group ({source:?})",
    );
    assert!(callable.type_parameters().is_empty());
}

/// The binder's slot source is [`ParamList::declared_slots`], and its slots
/// are the parser's: a missing comma starts the next parameter where the
/// parser re-entered it, an unclosed list keeps the recovered tail out of the
/// last declared slot, and a decorator run/modifier/`...` belongs to the slot
/// it introduces. The single-parameter arrow without parentheses is the one
/// callable the typed list does not answer — the parser synthesises its slot —
/// and it reports `None` instead of inventing a group.
#[test]
fn declared_slots_are_the_parsers_declared_parameter_slots() {
    use arkts_lsp::syntax::typed_ast::BindingPattern;
    use arkts_lsp::syntax::typed_ast::declarations::Callable;

    /// One expected slot: span start, span end, and the declared name (a bare
    /// name, `pattern:<leaf,leaf>`, or empty for a slot that declares none).
    type ExpectedSlot = (u32, u32, &'static str);

    const SHAPES: &[(&str, &[ExpectedSlot])] = &[
        ("function f(a b) {}", &[(11, 12, "a"), (13, 14, "b")]),
        (
            "function f(a { x }) {}",
            &[(11, 12, "a"), (13, 18, "pattern:x")],
        ),
        ("function f(123) {}", &[(11, 14, "")]),
        ("function f(= 1) {}", &[(11, 14, "")]),
        (
            "function f(value: number { return value; }",
            &[(11, 24, "value"), (25, 42, "pattern")],
        ),
        ("function f(export) {}", &[(11, 11, "")]),
        ("function f({ 1 value }) {}", &[(11, 22, "pattern")]),
        ("function f(a? b) {}", &[(11, 13, "a"), (14, 15, "b")]),
        ("function f(@D x) {}", &[(11, 15, "x")]),
        (
            "function f({a} [b]) {}",
            &[(11, 14, "pattern:a"), (15, 18, "pattern:b")],
        ),
        ("function f(a public b) {}", &[(11, 12, "a"), (13, 21, "b")]),
        ("function f(a,) {}", &[(11, 12, "a")]),
        ("function f(...rest) {}", &[(11, 18, "rest")]),
        (
            "function f(a: number, b = 1) {}",
            &[(11, 20, "a"), (22, 27, "b")],
        ),
        ("function f(@Dec(1, 2) x = (1, 2)) {}", &[(11, 32, "x")]),
        (
            "function f(a b c) {}",
            &[(11, 12, "a"), (13, 14, "b"), (15, 16, "c")],
        ),
        (
            "function f(a b c d) {}",
            &[(11, 12, "a"), (13, 14, "b"), (15, 16, "c"), (17, 18, "d")],
        ),
        (
            "function f(a = 1 b c) {}",
            &[(11, 16, "a"), (17, 18, "b"), (19, 20, "c")],
        ),
        (
            "function f(a, b c) {}",
            &[(11, 12, "a"), (14, 15, "b"), (16, 17, "c")],
        ),
        (
            "function f(a b, c) {}",
            &[(11, 12, "a"), (13, 14, "b"), (16, 17, "c")],
        ),
        (
            "function f({a} {b} {c}) {}",
            &[
                (11, 14, "pattern:a"),
                (15, 18, "pattern:b"),
                (19, 22, "pattern:c"),
            ],
        ),
        (
            "function f(a: number b: string c: boolean) {}",
            &[(11, 20, "a"), (21, 30, "b"), (31, 41, "c")],
        ),
        (
            "function f(a 123 b) {}",
            &[(11, 12, "a"), (13, 16, ""), (17, 18, "b")],
        ),
        (
            "function f(a = 1 123 b) {}",
            &[(11, 16, "a"), (17, 20, ""), (21, 22, "b")],
        ),
        (
            "function f(123 a b) {}",
            &[(11, 14, ""), (15, 16, "a"), (17, 18, "b")],
        ),
        (
            "function f(a: number 123 b) {}",
            &[(11, 20, "a"), (21, 24, ""), (25, 26, "b")],
        ),
        (
            "function f(a 123 b c 456 d) {}",
            &[
                (11, 12, "a"),
                (13, 16, ""),
                (17, 18, "b"),
                (19, 20, "c"),
                (21, 24, ""),
                (25, 26, "d"),
            ],
        ),
        (
            "function f(@D a 123 b) {}",
            &[(11, 15, "a"), (16, 19, ""), (20, 21, "b")],
        ),
        (
            "function f(a, 123, b) {}",
            &[(11, 12, "a"), (14, 17, ""), (19, 20, "b")],
        ),
        // A decorator is part of its parameter's declaration head, including
        // in the missing-comma recovery: the decorator run and the binding
        // share one slot, as the parser records them.
        ("function f(a @D b) {}", &[(11, 12, "a"), (13, 17, "b")]),
        (
            "function f(a @D b c) {}",
            &[(11, 12, "a"), (13, 17, "b"), (18, 19, "c")],
        ),
        ("function f(a @D(1) b) {}", &[(11, 12, "a"), (13, 20, "b")]),
        ("function f(a @D @E b) {}", &[(11, 12, "a"), (13, 20, "b")]),
        ("function f(a @D b = 1) {}", &[(11, 12, "a"), (13, 21, "b")]),
        ("function f(a @dec b) {}", &[(11, 12, "a"), (13, 19, "b")]),
        ("function f(123 @D a) {}", &[(11, 14, ""), (15, 19, "a")]),
        ("function f(@D a @E b) {}", &[(11, 15, "a"), (16, 20, "b")]),
        ("function f(@D a, @E b) {}", &[(11, 15, "a"), (17, 21, "b")]),
        ("function f(@D(1) ...rest) {}", &[(11, 24, "rest")]),
        ("function f(@D({ x: 1 }) value) {}", &[(11, 29, "value")]),
        (
            "function f(a @D({ x: 1 }) b) {}",
            &[(11, 12, "a"), (13, 27, "b")],
        ),
        ("class C { m(a @D b) {} }", &[(12, 13, "a"), (14, 18, "b")]),
        ("struct S { m(a @D b) {} }", &[(13, 14, "a"), (15, 19, "b")]),
        (
            "function f(a @D @E(1, 2) b) {}",
            &[(11, 12, "a"), (13, 26, "b")],
        ),
        (
            "function f(123 @D a b) {}",
            &[(11, 14, ""), (15, 19, "a"), (20, 21, "b")],
        ),
        // A rest marker's binding recovery: the parser consumes one junk
        // token after `...`; a decorator run directly after it is junk, and
        // the following binding starts its own slot (`...@D a` → D, a). The
        // view keeps the junk elements as nameless slots; the binder
        // adjudicates the symbol-bearing slots against the parser's recorded
        // parameters (§31).
        (
            "function f(...@D a) {}",
            &[(11, 15, ""), (15, 16, "D"), (17, 18, "a")],
        ),
        (
            "function f(...@D(1) a) {}",
            &[(11, 15, ""), (15, 16, "D"), (16, 19, "")],
        ),
        (
            "function f(...@D ...a) {}",
            &[(11, 15, ""), (15, 16, "D"), (17, 20, ""), (20, 21, "a")],
        ),
        (
            "function f(...@D {a}) {}",
            &[(11, 15, ""), (15, 16, "D"), (17, 20, "pattern:a")],
        ),
        (
            "function f(...@D [a]) {}",
            &[(11, 15, ""), (15, 16, "D"), (17, 20, "pattern:a")],
        ),
        (
            "function f(...@D a @E b) {}",
            &[(11, 15, ""), (15, 16, "D"), (17, 18, "a"), (19, 23, "b")],
        ),
        (
            "function f(...@D<T>() a) {}",
            &[
                (11, 15, ""),
                (15, 16, "D"),
                (16, 17, ""),
                (17, 18, "T"),
                (18, 21, ""),
            ],
        ),
        (
            "function f(...@ns.D a) {}",
            &[
                (11, 15, ""),
                (15, 17, "ns"),
                (17, 18, ""),
                (18, 19, "D"),
                (20, 21, "a"),
            ],
        ),
        (
            "function f(...@D a = 1) {}",
            &[(11, 15, ""), (15, 16, "D"), (17, 22, "a")],
        ),
        ("function f(... ...@D a) {}", &[(11, 20, ""), (21, 22, "a")]),
        (
            "function f(a ... a) {}",
            &[(11, 12, "a"), (13, 16, ""), (17, 18, "a")],
        ),
        ("function f(... ... a) {}", &[(11, 18, ""), (19, 20, "a")]),
        ("function f(123 ... a) {}", &[(11, 18, ""), (19, 20, "a")]),
        (
            "function f(a =1 : number) {}",
            &[(11, 15, "a"), (16, 17, ""), (18, 24, "number")],
        ),
        (
            "function f(a : number : number) {}",
            &[(11, 21, "a"), (22, 23, ""), (24, 30, "number")],
        ),
        (
            "function f(: number : number) {}",
            &[(11, 12, ""), (13, 28, "number")],
        ),
        (
            "function f(... ... ... a) {}",
            &[(11, 22, ""), (23, 24, "a")],
        ),
        (
            "function f(a, ...@D b) {}",
            &[(11, 12, "a"), (14, 18, ""), (18, 19, "D"), (20, 21, "b")],
        ),
    ];

    fn describe(slot: arkts_lsp::syntax::typed_ast::declarations::Parameter) -> (u32, u32, String) {
        if let Some(name) = slot.name() {
            return (
                u32::from(slot.range().start()),
                u32::from(slot.range().end()),
                name.text().to_string(),
            );
        }
        let Some(pattern) = slot.binding().and_then(BindingPattern::at) else {
            return (
                u32::from(slot.range().start()),
                u32::from(slot.range().end()),
                String::new(),
            );
        };
        let leaves: Vec<String> = pattern
            .leaves()
            .iter()
            .map(|leaf| leaf.text().to_string())
            .collect();
        let mut described = String::from("pattern");
        if !leaves.is_empty() {
            described.push(':');
            described.push_str(&leaves.join(","));
        }
        (
            u32::from(slot.range().start()),
            u32::from(slot.range().end()),
            described,
        )
    }

    let mut slots = 0usize;
    for (source, expected) in SHAPES {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        let callable = all_nodes(&parsed.green)
            .into_iter()
            .find(|ranged| {
                matches!(
                    ranged.node.kind(),
                    SyntaxKind::FunctionDeclaration | SyntaxKind::ArrowFunctionExpression
                )
            })
            .expect("a callable");
        let callable = Callable::at(NodeRef::new(&callable.node, callable.range.start()))
            .expect("a callable view");
        let list = callable.parameters().expect("a parameter list");
        let actual: Vec<(u32, u32, String)> =
            list.declared_slots().into_iter().map(describe).collect();
        assert_eq!(
            actual,
            expected
                .iter()
                .map(|(start, end, name)| (*start, *end, (*name).to_string()))
                .collect::<Vec<_>>(),
            "declared slots for {source:?}",
        );
        slots += actual.len();
    }
    let arrow = "const arrow = a => a;";
    let parsed = parse_with_config(arrow, ParseConfig::arkts());
    let arrow_node = all_nodes(&parsed.green)
        .into_iter()
        .find(|ranged| ranged.node.kind() == SyntaxKind::ArrowFunctionExpression)
        .expect("the arrow");
    let callable = Callable::at(NodeRef::new(&arrow_node.node, arrow_node.range.start()))
        .expect("a callable view");
    assert!(
        callable.parameters().is_none(),
        "the parser synthesises the single-parameter arrow's slot; the CST has no group",
    );
    assert_eq!(SHAPES.len(), 63, "the shape matrix is pinned");
    assert_eq!(slots, 156, "the declared-slot count is measured");
}

/// Over the committed positive corpus, every slot `declared_slots` answers is
/// the outline's own declared slot: same span for a named slot, same leaf
/// names and spans for a destructured one. The outline is the parser's record
/// of the slots, so this differential is what lets the binder drop its
/// `signature.parameters` read without changing a symbol.
#[test]
fn declared_slots_agree_with_the_outline_over_the_positive_corpus() {
    use arkts_lsp::syntax::ast::{Item, ItemKind};
    use arkts_lsp::syntax::typed_ast::BindingPattern;

    fn outline_items(items: &[Item], out: &mut Vec<Item>) {
        for item in items {
            out.push(item.clone());
            outline_items(&item.members, out);
        }
    }

    let mut callables = 0usize;
    let mut slots = 0usize;
    for source in corpus_sources() {
        let parsed = parse_with_config(&source, ParseConfig::arkts());
        let file = SourceFile::cast(&parsed.green).expect("a source file");
        let views = file.callables();
        let mut items = Vec::new();
        outline_items(&parsed.module.items, &mut items);
        for item in items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::Function | ItemKind::ArrowFunction))
        {
            let Some(signature) = &item.signature else {
                continue;
            };
            let Some(callable) = views
                .iter()
                .find(|callable| callable.range().start() == item.range.start())
            else {
                continue;
            };
            let Some(list) = callable.parameters() else {
                continue;
            };
            callables += 1;
            let mut expected: Vec<(TextRange, String)> = Vec::new();
            for parameter in &signature.parameters {
                match (
                    &parameter.binding.name,
                    parameter.binding_targets.is_empty(),
                ) {
                    (Some(name), _) => expected.push((parameter.range, name.clone())),
                    (None, false) => expected.extend(
                        parameter
                            .binding_targets
                            .iter()
                            .map(|(name, range)| (*range, name.clone())),
                    ),
                    (None, true) => {}
                }
            }
            let mut actual: Vec<(TextRange, String)> = Vec::new();
            for slot in list.declared_slots() {
                if let Some(name) = slot.name() {
                    actual.push((slot.range(), name.text().to_string()));
                } else if let Some(pattern) = slot.binding().and_then(BindingPattern::at) {
                    actual.extend(
                        pattern
                            .leaves()
                            .iter()
                            .map(|leaf| (leaf.range(), leaf.text().to_string())),
                    );
                }
            }
            assert_eq!(
                actual, expected,
                "declared slots disagree with the outline for {source:?}",
            );
            slots += actual.len();
        }
    }
    assert_eq!(
        callables, 144,
        "the corpus callables with a list are measured"
    );
    assert_eq!(slots, 65, "the corpus's declared slots are measured");
}

/// A block's scope span starts at its own `{`: a class-body `static { … }`
/// member is a `BlockStatement` whose node begins at the keyword, so
/// [`BlockStatement::body_range`] is the brace span the binder has always
/// used. Every other block starts at its own brace, where this equals the
/// node's range.
#[test]
fn a_blocks_body_range_starts_at_its_own_brace() {
    use arkts_lsp::syntax::typed_ast::statements::BlockStatement;

    // A class method's body is flat (no block node); the static block and a
    // nested block inside the method are the two block *nodes* here.
    let source = "class C { static { let a; } m() { { let b; } } }\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    let blocks: Vec<Ranged> = all_nodes(&parsed.green)
        .into_iter()
        .filter(|ranged| ranged.node.kind() == SyntaxKind::BlockStatement)
        .collect();
    assert_eq!(
        blocks.len(),
        2,
        "the static block and the nested block: {source:?}"
    );
    let static_block = BlockStatement::at(NodeRef::new(&blocks[0].node, blocks[0].range.start()))
        .expect("the static block");
    assert_eq!(
        &source[usize::from(static_block.range().start())
            ..usize::from(static_block.range().start()) + 6],
        "static",
        "the node starts at the keyword",
    );
    assert_eq!(
        &source[usize::from(static_block.body_range().start())
            ..usize::from(static_block.body_range().start()) + 1],
        "{",
        "the scope starts at the brace",
    );
    assert_eq!(
        static_block.body_range().end(),
        static_block.range().end(),
        "and runs to the node's end",
    );
    for block in &blocks[1..] {
        let block = BlockStatement::at(NodeRef::new(&block.node, block.range.start()))
            .expect("a body block");
        assert_eq!(
            block.body_range(),
            block.range(),
            "an ordinary block's span is its range ({source:?})",
        );
    }
}

/// The struct analogue of the class/interface heritage contract: a generic
/// constraint carrying a type literal must not become the declaration body,
/// and the `extends` / `implements` rows keep their target spelling, type
/// arguments and plain-base names.
#[test]
fn generic_struct_heritage_keeps_its_body_type_parameters_and_heritage_entries() {
    let source = "struct Grid<T extends { x: number }> extends Base<Array<T>> implements First<T>, Second { value: T }\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);

    let decl = container(source, SyntaxKind::StructDeclaration);
    assert_eq!(decl.name().unwrap().text(), "Grid");
    assert_eq!(
        decl.type_parameters()
            .params()
            .iter()
            .map(|param| param.name().text().to_string())
            .collect::<Vec<_>>(),
        ["T"]
    );
    assert_eq!(
        text_at(source, decl.body().expect("real body").range()),
        "{ value: T }",
        "the type-literal constraint is header syntax, not the body"
    );
    let heritage: Vec<_> = decl
        .heritage()
        .iter()
        .map(|entry| {
            (
                entry.relation(),
                entry.name().map(|name| name.text().to_string()),
                entry.is_plain(),
                entry.target_text(),
            )
        })
        .collect();
    assert_eq!(
        heritage,
        [
            (
                HeritageRelation::Extends,
                Some("Base".to_string()),
                true,
                "Base<Array<T>>".to_string()
            ),
            (
                HeritageRelation::Implements,
                Some("First".to_string()),
                true,
                "First<T>".to_string()
            ),
            (
                HeritageRelation::Implements,
                Some("Second".to_string()),
                true,
                "Second".to_string()
            ),
        ]
    );
    let type_arguments: Vec<&str> = decl.heritage()[0]
        .type_argument_ranges()
        .into_iter()
        .map(|range| text_at(source, range))
        .collect();
    assert_eq!(type_arguments, ["<Array<T>>"]);
}
