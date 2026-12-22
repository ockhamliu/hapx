//! Typed, zero-copy views over immutable green nodes.
//!
//! These views intentionally expose syntax only. Names, symbols, types and
//! project data belong to later lowering/query layers.
//!
//! # Role and current consumers
//!
//! This is the CST's typed view: `SourceFile`/`Declaration`/`TypeExpr`/
//! `TypeMember`/… are the one place that says which node kinds a type, a
//! declaration or a binding pattern is, so lowering code can traverse type
//! syntax without matching raw [`SyntaxKind`] values throughout the codebase
//! (the parser migration's `M2` destination, design §11).
//!
//! Positioned declaration views in [`declarations`] are used by ArkUI builder
//! ownership, by `ItemTree`'s declaration lowering (function heads, overload
//! groups, declaration spaces and anonymous default exports, batch
//! C), and by `analysis/body`'s class member surface: it enumerates members
//! through `MemberBody`, and reads a callable's parameter slots and return type
//! through `MethodDecl::parameters`/`signature_return_type` ( batch
//! G); the import/export clause views in [`import_export`] are the structural
//! reader for the import and export tables. Other consumers still read raw CST
//! or the compatibility outline; migration is staged through –.
//! These views hold no semantic data and do not replace the parser's outline or
//! incrementality contract.
//!
//! # How these views consume the arena
//!
//! A view stores one [`GreenNode`] handle — itself an `Arc<GreenTree>` plus the
//! node's `(arena, slot)` id — and nothing else, so a view *is* the id, not a
//! copy of the node. Everything a view reads goes through that id:
//!
//! * ordered accessors walk the node's child **slots** and read a child's kind
//!   and text length straight from the arena record (`GreenNode::kind_at`,
//!   `GreenNode::text_len_at`); a handle is minted
//!   only for a child that becomes a view, never for the tokens or the
//!   non-declarations a walk passes over;
//! * a walk hands its handle *to* the view (`AstNode::cast_owned`) instead of
//!   cloning one and dropping the original, so a cast costs one refcount bump,
//!   not two;
//! * token views name a token slot and read the record where the arena keeps
//!   it (`declarations::TokenRef`), instead of carrying a copy of the token.
//!
//! The identity contract is therefore checkable: every view resolves to the
//! arena slot it was cast from (`syntax::green`'s tests walk the tree and
//! compare id-level reads with the handles they resolve to, and
//! `tests/syntax/typed_ast.rs` pins that a splice reuses a subtree's slot
//! rather than copying it).
//!
//! Because a module nobody calls can drift from the tree it views without any
//! test noticing, its contract lives in `tests/syntax/typed_ast.rs`: over the
//! committed positive corpus that test walks the green tree node by node and
//! asserts, for every view, that it points at the node it was cast from, that it
//! sees exactly the source slice of that node's CST range, and that every
//! ordered accessor yields the node's own child nodes of the contracted kinds in
//! source order. Reordering, dropping or retargeting a child fails it (proved by
//! mutation when the contract was added).

pub mod declarations;
pub mod import_export;
pub mod module_decls;
pub mod statements;

use super::green::{GreenChild, GreenNode};
use super::kind::SyntaxKind;
use crate::text::{TextPosition, TextRange};
use declarations::{NodeRef, TokenRef};

pub trait AstNode: Sized {
    fn can_cast(kind: SyntaxKind) -> bool;
    fn cast(syntax: &GreenNode) -> Option<Self>;

    /// The same cast for a handle the caller already owns.
    ///
    /// A typed view stores one handle and nothing else, so a walk that has
    /// just minted the handle for a slot hands it *to* the view instead of
    /// cloning it and dropping the original — one refcount bump per view
    /// rather than two. The default keeps the trait's contract for
    /// implementors outside this module: it casts through the borrow, which
    /// costs one extra clone but is never wrong.
    fn cast_owned(syntax: GreenNode) -> Option<Self> {
        Self::cast(&syntax)
    }

    fn syntax(&self) -> &GreenNode;
}

/// The direct child **node** slots of `node`, in document order.
///
/// This is the id-level walk the typed views read: no handle is minted, so a
/// caller can look at a child's kind — or skip it — without paying a refcount
/// bump.
fn child_node_slots(node: &GreenNode) -> impl Iterator<Item = GreenChild> + '_ {
    node.child_refs()
        .iter()
        .copied()
        .filter(|slot| slot.is_node())
}

/// The direct child nodes of `node` that `accept` takes, one handle each.
fn child_nodes_where<'a>(
    node: &'a GreenNode,
    accept: impl Fn(SyntaxKind) -> bool + 'a,
) -> impl Iterator<Item = GreenNode> + 'a {
    child_node_slots(node)
        .filter(move |slot| accept(node.kind_at(*slot)))
        .map(move |slot| node.node_at(slot))
}

/// The first direct child node of `node` with `kind`, minted only if it is
/// there.
fn child_node_of_kind(node: &GreenNode, kind: SyntaxKind) -> Option<GreenNode> {
    child_node_slots(node)
        .find(|slot| node.kind_at(*slot) == kind)
        .map(|slot| node.node_at(slot))
}

/// The first direct child node of `node`, in document order.
fn first_child_node(node: &GreenNode) -> Option<GreenNode> {
    child_node_slots(node).next().map(|slot| node.node_at(slot))
}

/// The first non-trivia token under `node`, in document order, borrowed from
/// the arena.
///
/// Walks slots leftmost-first with an explicit continuation stack, so it stops
/// at the first token it finds instead of collecting the subtree's token list
/// the way [`GreenNode::tokens`] does.
fn first_significant_token_text(node: &GreenNode) -> Option<&str> {
    let mut stack: Vec<(GreenChild, usize)> = Vec::new();
    stack.extend(node.child_refs().iter().rev().map(|slot| (*slot, 0)));
    while let Some((slot, next)) = stack.pop() {
        if slot.is_token() {
            let token = node.token_at(slot);
            if !token.kind().is_trivia() {
                return Some(token.text());
            }
            continue;
        }
        let children = node.child_refs_of(slot);
        if next < children.len() {
            stack.push((slot, next + 1));
            stack.push((children[next], 0));
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct SourceFile {
    syntax: GreenNode,
}

impl SourceFile {
    pub fn declarations(&self) -> impl Iterator<Item = Declaration> + '_ {
        child_nodes_where(&self.syntax, Declaration::can_cast).filter_map(Declaration::cast_owned)
    }

    /// Every `export default <expression>;` statement of the file, in source
    /// order.
    ///
    /// The parser drops the item wrapper around the expression statement, so
    /// the `export`/`default` tokens stay direct children of the file and the
    /// statement node holds only the expression. The walk pairs them
    /// structurally and answers a
    /// [`AnonymousDefaultExport`](declarations::AnonymousDefaultExport) per
    /// matching statement; the `export default class { … }` /
    /// `export default function () { … }` forms keep a declaration node and are
    /// read by the container/function views instead.
    pub fn anonymous_default_exports(&self) -> Vec<declarations::AnonymousDefaultExport> {
        declarations::anonymous_default_exports(&NodeRef::new(
            &self.syntax,
            TextPosition::default(),
        ))
    }
}

impl AstNode for SourceFile {
    fn can_cast(kind: SyntaxKind) -> bool {
        kind == SyntaxKind::SourceFile
    }

    fn cast(syntax: &GreenNode) -> Option<SourceFile> {
        Self::can_cast(syntax.kind()).then_some(SourceFile {
            syntax: syntax.clone(),
        })
    }

    fn cast_owned(syntax: GreenNode) -> Option<SourceFile> {
        Self::can_cast(syntax.kind()).then_some(SourceFile { syntax })
    }

    fn syntax(&self) -> &GreenNode {
        &self.syntax
    }
}

#[derive(Debug, Clone)]
pub struct Declaration {
    syntax: GreenNode,
}

impl Declaration {
    pub fn kind(&self) -> SyntaxKind {
        self.syntax.kind()
    }

    /// Directly nested declaration/member nodes.
    pub fn members(&self) -> impl Iterator<Item = Declaration> + '_ {
        child_nodes_where(&self.syntax, Declaration::can_cast).filter_map(Declaration::cast_owned)
    }
}

impl AstNode for Declaration {
    fn can_cast(kind: SyntaxKind) -> bool {
        kind.is_declaration()
    }

    fn cast(syntax: &GreenNode) -> Option<Declaration> {
        Self::can_cast(syntax.kind()).then_some(Declaration {
            syntax: syntax.clone(),
        })
    }

    fn cast_owned(syntax: GreenNode) -> Option<Declaration> {
        Self::can_cast(syntax.kind()).then_some(Declaration { syntax })
    }

    fn syntax(&self) -> &GreenNode {
        &self.syntax
    }
}

macro_rules! impl_ast_node {
    ($node:ident, $kind:path) => {
        impl AstNode for $node {
            fn can_cast(kind: SyntaxKind) -> bool {
                kind == $kind
            }

            fn cast(syntax: &GreenNode) -> Option<Self> {
                Self::can_cast(syntax.kind()).then_some(Self {
                    syntax: syntax.clone(),
                })
            }

            fn cast_owned(syntax: GreenNode) -> Option<Self> {
                Self::can_cast(syntax.kind()).then_some(Self { syntax })
            }

            fn syntax(&self) -> &GreenNode {
                &self.syntax
            }
        }
    };
}

/// The [`AstNode`] implementation for a view that keeps a [`NodeRef`].
///
/// `cast` starts the view at the source origin, which is what a structural
/// walk needs. A consumer that records or compares absolute ranges uses the
/// type's `at`, exactly as `BindingPattern::at` does.
macro_rules! impl_positioned_ast_node {
    ($node:ident, $kind:path) => {
        impl AstNode for $node {
            fn can_cast(kind: SyntaxKind) -> bool {
                kind == $kind
            }

            fn cast(syntax: &GreenNode) -> Option<Self> {
                Self::at(NodeRef::new(syntax, TextPosition::default()))
            }

            fn cast_owned(syntax: GreenNode) -> Option<Self> {
                Self::at(NodeRef::new(&syntax, TextPosition::default()))
            }

            fn syntax(&self) -> &GreenNode {
                self.node.syntax()
            }
        }
    };
}

/// A `: Type` annotation attached to a declaration, parameter or return type.
///
/// The annotation keeps its start, so [`TypeAnnotation::ty`] answers a type
/// view with absolute ranges.
#[derive(Debug, Clone)]
pub struct TypeAnnotation {
    node: NodeRef,
}

impl TypeAnnotation {
    /// The positioned cast: `node`'s start is the annotation's start in its
    /// file.
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::TypeAnnotation).then_some(Self { node })
    }

    pub fn node(&self) -> &NodeRef {
        &self.node
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    /// Returns the annotated type without allocating or reconstructing source text.
    pub fn ty(&self) -> Option<TypeExpr> {
        self.node.children().find_map(TypeExpr::at)
    }
}

impl_positioned_ast_node!(TypeAnnotation, SyntaxKind::TypeAnnotation);

/// A named type such as `Model` or `string`.
#[derive(Debug, Clone)]
pub struct TypeRef {
    node: NodeRef,
}

impl TypeRef {
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::TypeReference).then_some(Self { node })
    }

    pub fn node(&self) -> &NodeRef {
        &self.node
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    /// The source spelling of the name. A type-reference node contains exactly
    /// one non-trivia token, so this can borrow the token directly.
    pub fn name(&self) -> Option<&str> {
        first_significant_token_text(self.node.syntax())
    }
}

impl_positioned_ast_node!(TypeRef, SyntaxKind::TypeReference);

/// A generic application such as `Result<Value, Error>`.
#[derive(Debug, Clone)]
pub struct GenericType {
    node: NodeRef,
}

impl GenericType {
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::GenericType).then_some(Self { node })
    }

    pub fn node(&self) -> &NodeRef {
        &self.node
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    pub fn base(&self) -> Option<TypeExpr> {
        positioned_type_children(&self.node).next()
    }

    pub fn arguments(&self) -> impl Iterator<Item = TypeExpr> + '_ {
        positioned_type_children(&self.node).skip(1)
    }
}

impl_positioned_ast_node!(GenericType, SyntaxKind::GenericType);

/// A union such as `Ready | Waiting | Failed`.
#[derive(Debug, Clone)]
pub struct UnionType {
    node: NodeRef,
}

impl UnionType {
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::UnionType).then_some(Self { node })
    }

    pub fn node(&self) -> &NodeRef {
        &self.node
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    /// Direct operands in the lossless CST. A left-associated union can contain
    /// another `UnionType` as its first operand; callers can recurse through
    /// [`TypeExpr::children`] when they need flattened semantic constituents.
    pub fn operands(&self) -> impl Iterator<Item = TypeExpr> + '_ {
        positioned_type_children(&self.node)
    }
}

impl_positioned_ast_node!(UnionType, SyntaxKind::UnionType);

/// An intersection such as `Named & Logged`.
#[derive(Debug, Clone)]
pub struct IntersectionType {
    node: NodeRef,
}

impl IntersectionType {
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::IntersectionType).then_some(Self { node })
    }

    pub fn node(&self) -> &NodeRef {
        &self.node
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    /// Direct operands in the lossless CST, in source order.
    pub fn operands(&self) -> impl Iterator<Item = TypeExpr> + '_ {
        positioned_type_children(&self.node)
    }
}

impl_positioned_ast_node!(IntersectionType, SyntaxKind::IntersectionType);

/// An array type such as `Model[]`.
#[derive(Debug, Clone)]
pub struct ArrayType {
    node: NodeRef,
}

impl ArrayType {
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::ArrayType).then_some(Self { node })
    }

    pub fn node(&self) -> &NodeRef {
        &self.node
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    pub fn element(&self) -> Option<TypeExpr> {
        positioned_type_children(&self.node).next()
    }
}

impl_positioned_ast_node!(ArrayType, SyntaxKind::ArrayType);

/// A tuple type such as `[Name, Value]`.
#[derive(Debug, Clone)]
pub struct TupleType {
    node: NodeRef,
}

impl TupleType {
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::TupleType).then_some(Self { node })
    }

    pub fn node(&self) -> &NodeRef {
        &self.node
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    /// The element types in source order; labels, `?` and `...` are the
    /// element's own tokens, not separate elements.
    pub fn elements(&self) -> impl Iterator<Item = TypeExpr> + '_ {
        positioned_type_children(&self.node)
    }
}

impl_positioned_ast_node!(TupleType, SyntaxKind::TupleType);

/// A parenthesized type such as `(A | B)`.
#[derive(Debug, Clone)]
pub struct ParenthesizedType {
    node: NodeRef,
}

impl ParenthesizedType {
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::ParenthesizedType).then_some(Self { node })
    }

    pub fn node(&self) -> &NodeRef {
        &self.node
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    pub fn inner(&self) -> Option<TypeExpr> {
        positioned_type_children(&self.node).next()
    }
}

impl_positioned_ast_node!(ParenthesizedType, SyntaxKind::ParenthesizedType);

/// A function type such as `(value: Input) => Output`.
#[derive(Debug, Clone)]
pub struct FunctionType {
    node: NodeRef,
}

impl FunctionType {
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::FunctionType).then_some(Self { node })
    }

    pub fn node(&self) -> &NodeRef {
        &self.node
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    pub fn parameter_types(&self) -> impl Iterator<Item = TypeAnnotation> + '_ {
        self.node.children().filter_map(TypeAnnotation::at)
    }

    pub fn return_type(&self) -> Option<TypeExpr> {
        positioned_type_children(&self.node).last()
    }
}

impl_positioned_ast_node!(FunctionType, SyntaxKind::FunctionType);

/// A construct signature type such as `abstract new (value: T) => Model<T>`.
#[derive(Debug, Clone)]
pub struct ConstructorType {
    node: NodeRef,
}

impl ConstructorType {
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::ConstructorType).then_some(Self { node })
    }

    pub fn node(&self) -> &NodeRef {
        &self.node
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    pub fn parameter_types(&self) -> impl Iterator<Item = TypeAnnotation> + '_ {
        self.node.children().filter_map(TypeAnnotation::at)
    }

    pub fn constructed_type(&self) -> Option<TypeExpr> {
        positioned_type_children(&self.node).last()
    }
}

impl_positioned_ast_node!(ConstructorType, SyntaxKind::ConstructorType);

/// A type operator such as `keyof T`, `readonly T[]` or `typeof value`.
#[derive(Debug, Clone)]
pub struct OperatorType {
    node: NodeRef,
}

impl OperatorType {
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::TypeOperator).then_some(Self { node })
    }

    pub fn node(&self) -> &NodeRef {
        &self.node
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    /// The operator keyword (`keyof`, `readonly`, `unique`, `typeof`), read
    /// from the node's first significant slot.
    pub fn keyword(&self) -> Option<TokenRef> {
        self.node.elements().tokens().next().map(|(_, token)| token)
    }

    /// The operand when it is type syntax (`keyof T`). A `typeof` operand is a
    /// value expression and is not a [`TypeExpr`]; its range is
    /// [`OperatorType::typeof_operand_range`].
    pub fn operand(&self) -> Option<TypeExpr> {
        positioned_type_children(&self.node).last()
    }

    /// The `typeof` operand's absolute range: the value expression after the
    /// keyword, to the end of the operator node. `None` for every other
    /// operator.
    pub fn typeof_operand_range(&self) -> Option<TextRange> {
        let keyword = self.keyword()?;
        if keyword.text() != "typeof" {
            return None;
        }
        Some(TextRange::new(
            keyword.range().end(),
            self.node.range().end(),
        ))
    }
}

impl_positioned_ast_node!(OperatorType, SyntaxKind::TypeOperator);

/// A function return predicate such as `value is string` or
/// `asserts value is Model`.
#[derive(Debug, Clone)]
pub struct TypePredicate {
    node: NodeRef,
}

impl TypePredicate {
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::TypePredicate).then_some(Self { node })
    }

    pub fn node(&self) -> &NodeRef {
        &self.node
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    pub fn asserted_type(&self) -> Option<TypeExpr> {
        positioned_type_children(&self.node).last()
    }

    pub fn is_assertion(&self) -> bool {
        self.node
            .syntax()
            .child_refs()
            .iter()
            .filter(|slot| slot.is_token())
            .any(|slot| self.node.syntax().token_at(*slot).text() == "asserts")
    }

    /// The predicate's subject (`value` in `value is T`, `this` in `this is
    /// T`) as its absolute range.
    pub fn subject(&self) -> Option<TextRange> {
        self.subject_range(self.node.range().start())
    }

    /// [`TypePredicate::subject`] with an explicit node start, kept for the
    /// frozen pre-view reader that resolves the start from its own cursor.
    pub fn subject_range(&self, start: TextPosition) -> Option<TextRange> {
        let syntax = self.node.syntax();
        let mut offset = 0u32;
        for slot in syntax.child_refs() {
            let length = u32::from(syntax.text_len_at(*slot));
            if slot.is_token() {
                let token = syntax.token_at(*slot);
                if token.kind() == SyntaxKind::Token(crate::TokenKind::Ident)
                    && !matches!(token.text(), "asserts" | "is")
                {
                    let from = u32::from(start) + offset;
                    return Some(TextRange::new(from.into(), (from + length).into()));
                }
            }
            offset += length;
        }
        None
    }
}

impl_positioned_ast_node!(TypePredicate, SyntaxKind::TypePredicate);

/// An identifier, object, or array binding pattern.
///
/// A pattern read only for its shape (the [`AstNode`] cast) has no source
/// position, so its elements answer ranges from the source origin. Lowering
/// that records a source map uses [`BindingPattern::at`], which keeps the
/// node's start and therefore the exact range of every element and of the
/// binding each element targets.
#[derive(Debug, Clone)]
pub struct BindingPattern {
    node: NodeRef,
}

impl BindingPattern {
    /// The positioned cast: `node`'s start is the pattern's start in its file.
    pub fn at(node: NodeRef) -> Option<Self> {
        Self::can_cast(node.syntax().kind()).then_some(Self { node })
    }

    pub fn kind(&self) -> SyntaxKind {
        self.node.syntax().kind()
    }

    /// The name an identifier pattern declares.
    ///
    /// An object/array pattern declares no single name (its leaves are
    /// elements), and a recovered identifier node whose first significant slot
    /// is not an identifier answers `None` rather than inventing one.
    pub fn name(&self) -> Option<TokenRef> {
        let (_, token) = self.node.elements().tokens().next()?;
        (token.kind() == SyntaxKind::Token(crate::TokenKind::Ident)).then_some(token)
    }

    /// The pattern's direct slots in source order: `Some` for a binding
    /// element, `None` for an array elision (`ArrayBindingHole`).
    ///
    /// Any other child node is skipped, exactly as the array lowering's child
    /// walk skipped it; the parser writes only elements and holes here.
    pub fn slots(&self) -> impl Iterator<Item = Option<BindingElement>> + '_ {
        self.node
            .children()
            .filter_map(|child| match child.syntax().kind() {
                SyntaxKind::BindingElement => BindingElement::at(child).map(Some),
                SyntaxKind::ArrayBindingHole => Some(None),
                _ => None,
            })
    }

    /// The pattern's own binding elements (an elision is not an element).
    pub fn elements(&self) -> impl Iterator<Item = BindingElement> + '_ {
        self.slots().flatten()
    }

    pub fn hole_count(&self) -> usize {
        self.slots().filter(Option::is_none).count()
    }

    /// Every name this pattern **declares**, in source order, with its token.
    ///
    /// An identifier pattern declares its own name; an object/array pattern
    /// declares the leaves of its elements, recursively (`{ x, y: z, [k]: w }` →
    /// `x`, `z`, `w`; `[a, , ...rest]` → `a`, `rest`). An element whose target
    /// is the parser's recovered key-without-`:` shape declares nothing
    /// ([`BindingElement::is_recovered_object_property`]), and an element with
    /// no binding target at all is skipped — the same names the parser recorded
    /// for the declaration, in the same order.
    pub fn leaves(&self) -> Vec<BindingLeaf> {
        let mut leaves = Vec::new();
        self.collect_leaves(&mut leaves);
        leaves
    }

    fn collect_leaves(&self, leaves: &mut Vec<BindingLeaf>) {
        if self.kind() == SyntaxKind::BindingIdentifier {
            if let Some(name) = self.name() {
                leaves.push(BindingLeaf { name });
            }
            return;
        }
        for element in self.elements() {
            if element.is_recovered_object_property() {
                continue;
            }
            let Some(target) = element.target() else {
                continue;
            };
            if let Some(pattern) = BindingPattern::at(target) {
                pattern.collect_leaves(leaves);
            }
        }
    }
}

impl AstNode for BindingPattern {
    fn can_cast(kind: SyntaxKind) -> bool {
        matches!(
            kind,
            SyntaxKind::BindingIdentifier
                | SyntaxKind::ObjectBindingPattern
                | SyntaxKind::ArrayBindingPattern
        )
    }

    fn cast(syntax: &GreenNode) -> Option<Self> {
        Self::at(NodeRef::new(syntax, TextPosition::default()))
    }

    fn cast_owned(syntax: GreenNode) -> Option<Self> {
        Self::at(NodeRef::new(&syntax, TextPosition::default()))
    }

    fn syntax(&self) -> &GreenNode {
        self.node.syntax()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingElementRole {
    Positional,
    Property,
    ComputedProperty,
    Rest,
}

/// One element of an object or array binding pattern.
#[derive(Debug, Clone)]
pub struct BindingElement {
    node: NodeRef,
}

impl BindingElement {
    /// The positioned cast; see [`BindingPattern::at`] for the position
    /// contract.
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::BindingElement).then_some(Self { node })
    }

    /// The whole element's source range.
    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    pub fn role(&self) -> BindingElementRole {
        if self
            .node
            .syntax()
            .contains_node(SyntaxKind::BindingRestElement)
        {
            BindingElementRole::Rest
        } else if self
            .node
            .syntax()
            .contains_node(SyntaxKind::ComputedBindingProperty)
        {
            BindingElementRole::ComputedProperty
        } else if self
            .node
            .syntax()
            .contains_node(SyntaxKind::ObjectBindingProperty)
        {
            BindingElementRole::Property
        } else {
            BindingElementRole::Positional
        }
    }

    pub fn has_default(&self) -> bool {
        self.node
            .syntax()
            .contains_node(SyntaxKind::BindingDefaultValue)
    }

    /// The first binding pattern below the element, in document order.
    ///
    /// This is the element's leaf target: for `{ value: alias }` the `alias`
    /// binding, for `[...rest]` the `rest` binding, and for a nested pattern the
    /// pattern node itself. The walk is iterative on purpose: a computed key
    /// holds an arbitrary expression (`const { [a.b.c…]: x } = v;`), which the
    /// Pratt parser builds thousands of nodes deep without spending a recursion
    /// budget, so a recursive search overflows a 2 MiB worker stack.
    pub fn target(&self) -> Option<NodeRef> {
        let mut stack: Vec<NodeRef> = self.node.children().collect();
        stack.reverse();
        while let Some(child) = stack.pop() {
            if BindingPattern::can_cast(child.syntax().kind()) {
                return Some(child);
            }
            let mut children: Vec<NodeRef> = child.children().collect();
            children.reverse();
            stack.extend(children);
        }
        None
    }

    /// The static property name an object element spells, when it spells one.
    ///
    /// A computed property has no static name. The key is the element's first
    /// direct significant token; the parser wraps it in `ObjectBindingProperty`
    /// / `ComputedBindingProperty` together with the target, so on parser shapes
    /// this answers `None` — the frozen pre-view answer, which
    /// `analysis/body`'s pattern table preserves rather than "fixing" here.
    pub fn property_name(&self) -> Option<Box<str>> {
        if self
            .node
            .syntax()
            .contains_node(SyntaxKind::ComputedBindingProperty)
        {
            return None;
        }
        let (_, token) = self.node.elements().tokens().next()?;
        match token.kind() {
            SyntaxKind::Token(crate::TokenKind::Ident) => Some(token.text().into()),
            SyntaxKind::Token(crate::TokenKind::String) => {
                Some(crate::tree::unquote_string(token.text()))
            }
            SyntaxKind::Token(crate::TokenKind::Number | crate::TokenKind::BigInt) => {
                Some(token.text().into())
            }
            _ => None,
        }
    }
}

impl AstNode for BindingElement {
    fn can_cast(kind: SyntaxKind) -> bool {
        kind == SyntaxKind::BindingElement
    }

    fn cast(syntax: &GreenNode) -> Option<Self> {
        Self::at(NodeRef::new(syntax, TextPosition::default()))
    }

    fn cast_owned(syntax: GreenNode) -> Option<Self> {
        Self::at(NodeRef::new(&syntax, TextPosition::default()))
    }

    fn syntax(&self) -> &GreenNode {
        self.node.syntax()
    }
}

impl BindingElement {
    /// Whether an object element's property is the parser's **failed-`:`**
    /// recovery, whose target is not a binding of this pattern.
    ///
    /// The parser accepts three object-element shapes: a shorthand (`{ x }`,
    /// whose property node holds only the binding), a renamer (`{ key: x }`,
    /// whose property holds the key token, the `:` and the target node), and
    /// the recovered key-without-`:` shape (`{ 1 value }`, `{ 'key' value }`,
    /// `{ return value }`) — a key that cannot bind by itself (a literal or a
    /// reserved word). In the last one it parses the target into the tree for
    /// recovery but deliberately keeps it **out of the declaration's binding
    /// list**, so the element declares no name. A plain identifier without a
    /// `:` is the shorthand branch instead and does declare its name
    /// (`{ a { b } }` declares `a`, and the nested pattern declares `b`). Distinguishing it from the
    /// shorthand is exact: a shorthand property has no direct significant
    /// token, while the recovered shape has a key token and no `:`.
    fn is_recovered_object_property(&self) -> bool {
        let Some(property) = self
            .node
            .children()
            .find(|child| child.syntax().kind() == SyntaxKind::ObjectBindingProperty)
        else {
            return false;
        };
        let elements = property.elements();
        let has_key = elements.tokens().next().is_some();
        has_key
            && !elements
                .tokens()
                .any(|(_, token)| token.kind() == SyntaxKind::Token(crate::TokenKind::Colon))
    }
}

/// One name a binding pattern declares, with the token that declares it.
///
/// [`BindingPattern::leaves`] enumerates these: a pattern's *declaration*
/// leaves rather than all the syntax beneath it. The name range is the token's
/// own range, the span a binder anchors the binding on.
#[derive(Debug, Clone)]
pub struct BindingLeaf {
    name: TokenRef,
}

impl BindingLeaf {
    pub fn name(&self) -> TokenRef {
        self.name.clone()
    }

    pub fn range(&self) -> TextRange {
        self.name.range()
    }

    pub fn text(&self) -> &str {
        self.name.text()
    }
}

/// A `...expr` element in a call argument list, an array literal, or an
/// object literal (plan §7.9 item 3). Rest entries in binding patterns keep
/// their dedicated `BindingRestElement` node and rest parameters stay
/// parameter metadata; `SpreadElement` models the expression-position form.
#[derive(Debug, Clone)]
pub struct SpreadElement {
    syntax: GreenNode,
}

impl SpreadElement {
    /// The spread operand. `None` only for recovered input where DevEco's
    /// owned positions stay silent and no operand was parsed.
    pub fn operand(&self) -> Option<GreenNode> {
        first_child_node(&self.syntax)
    }
}

impl_ast_node!(SpreadElement, SyntaxKind::SpreadElement);

/// A tagged template such as ``tag`x${1}y` ``: the tag expression plus the
/// first-class template literal it applies to (plan §7.9 item 3).
#[derive(Debug, Clone)]
pub struct TaggedTemplate {
    syntax: GreenNode,
}

impl TaggedTemplate {
    /// The tag the template is applied to (identifier, member chain, ...).
    pub fn tag(&self) -> Option<GreenNode> {
        first_child_node(&self.syntax)
    }

    /// The template literal node holding the head/middle/tail chunks and the
    /// interpolation expressions.
    pub fn template(&self) -> Option<GreenNode> {
        child_node_of_kind(&self.syntax, SyntaxKind::TemplateExpression)
    }
}

impl_ast_node!(TaggedTemplate, SyntaxKind::TaggedTemplateExpression);

/// An ArkUI component expression (plan §7.9 item 3): a component call with
/// its trailing child block and any attribute chain written around the
/// block, e.g. `Column({ space: 8 }) { Text('hi') }.width('100%')`. The
/// view borrows the immutable green tree; nothing is allocated or
/// reconstructed, and no ArkUI type system is modeled here.
#[derive(Debug, Clone)]
pub struct EtsComponentExpression {
    syntax: GreenNode,
}

impl EtsComponentExpression {
    /// The component callee spelled in source, e.g. `Column` for
    /// `Column({ space: 8 }) { ... }`.
    ///
    /// Borrowed from the generation, not copied: the component's first
    /// non-trivia token is its callee — the call is the expression's first child
    /// and the trailing block follows it — so the returned `&str` points into
    /// the text the view's handle keeps alive.
    ///
    /// The read is **bounded**: it walks child slots leftmost-first with one
    /// continuation stack and stops at the first non-trivia token, so it
    /// allocates neither the callee `String` the previous signature returned
    /// nor the full token list [`GreenNode::tokens`] would collect for the
    /// subtree. Nothing past the callee is visited.
    pub fn component(&self) -> Option<&str> {
        first_significant_token_text(&self.syntax)
    }

    /// The component call, including any attribute chain written before the
    /// trailing block (`Column().width(12)`).
    pub fn call(&self) -> Option<GreenNode> {
        child_node_of_kind(&self.syntax, SyntaxKind::CallExpression)
    }

    /// The trailing child block holding nested components
    /// (`{ Text('hi') }`).
    pub fn body(&self) -> Option<GreenNode> {
        child_node_of_kind(&self.syntax, SyntaxKind::BlockStatement)
    }
}

impl_ast_node!(EtsComponentExpression, SyntaxKind::EtsComponentExpression);

/// An object type literal whose members remain ordered and lossless.
#[derive(Debug, Clone)]
pub struct TypeLiteral {
    node: NodeRef,
}

impl TypeLiteral {
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::TypeLiteral).then_some(Self { node })
    }

    pub fn node(&self) -> &NodeRef {
        &self.node
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    pub fn members(&self) -> impl Iterator<Item = TypeMember> + '_ {
        child_node_slots(self.node.syntax())
            .filter_map(|slot| TypeMember::cast_owned(self.node.syntax().node_at(slot)))
    }
}

impl_positioned_ast_node!(TypeLiteral, SyntaxKind::TypeLiteral);

/// Typed views for the member productions accepted inside a type literal.
#[derive(Debug, Clone)]
pub enum TypeMember {
    Property(GreenNode),
    Method(GreenNode),
    Accessor(GreenNode),
    Call(GreenNode),
    Construct(GreenNode),
    Index(GreenNode),
}

impl TypeMember {
    pub fn cast(syntax: &GreenNode) -> Option<Self> {
        Self::cast_owned(syntax.clone())
    }

    /// The same cast for a handle the caller already owns: the variant takes
    /// the handle instead of a second reference to the same slot.
    pub fn cast_owned(syntax: GreenNode) -> Option<Self> {
        Some(match syntax.kind() {
            SyntaxKind::TypePropertySignature => Self::Property(syntax),
            SyntaxKind::TypeMethodSignature => Self::Method(syntax),
            SyntaxKind::TypeAccessorSignature => Self::Accessor(syntax),
            SyntaxKind::TypeCallSignature => Self::Call(syntax),
            SyntaxKind::TypeConstructSignature => Self::Construct(syntax),
            SyntaxKind::TypeIndexSignature => Self::Index(syntax),
            _ => return None,
        })
    }

    pub fn syntax(&self) -> &GreenNode {
        match self {
            Self::Property(node)
            | Self::Method(node)
            | Self::Accessor(node)
            | Self::Call(node)
            | Self::Construct(node)
            | Self::Index(node) => node,
        }
    }

    pub fn kind(&self) -> SyntaxKind {
        self.syntax().kind()
    }
}

/// A zero-copy sum type for every type production currently emitted by the
/// parser. Keeping this exhaustive in one place lets lowering code traverse
/// type syntax without matching raw `SyntaxKind` values throughout the codebase.
///
/// Every variant keeps a [`NodeRef`], so `range` and `children` answer the
/// type production's absolute source facts: the shape is still the CST's, not
/// a second type model. [`TypeExpr::cast`] starts at the source origin and is
/// for structural walks; [`TypeExpr::at`] carries the file position.
#[derive(Debug, Clone)]
pub enum TypeExpr {
    Ref(TypeRef),
    Qualified(NodeRef),
    Generic(GenericType),
    Array(ArrayType),
    IndexedAccess(NodeRef),
    Tuple(TupleType),
    Union(UnionType),
    Intersection(IntersectionType),
    Function(FunctionType),
    Constructor(ConstructorType),
    Predicate(TypePredicate),
    This(NodeRef),
    Parenthesized(ParenthesizedType),
    Literal(NodeRef),
    TemplateLiteral(NodeRef),
    LiteralObject(TypeLiteral),
    Conditional(NodeRef),
    Mapped(NodeRef),
    Import(NodeRef),
    Infer(NodeRef),
    Operator(OperatorType),
}

impl TypeExpr {
    pub fn cast(syntax: &GreenNode) -> Option<Self> {
        Self::cast_owned(syntax.clone())
    }

    /// The positioned cast: `node`'s start is the production's start in its
    /// file.
    pub fn at(node: NodeRef) -> Option<Self> {
        Some(match node.syntax().kind() {
            SyntaxKind::TypeReference => Self::Ref(TypeRef::at(node)?),
            SyntaxKind::QualifiedType => Self::Qualified(node),
            SyntaxKind::GenericType => Self::Generic(GenericType::at(node)?),
            SyntaxKind::ArrayType => Self::Array(ArrayType::at(node)?),
            SyntaxKind::IndexedAccessType => Self::IndexedAccess(node),
            SyntaxKind::TupleType => Self::Tuple(TupleType::at(node)?),
            SyntaxKind::UnionType => Self::Union(UnionType::at(node)?),
            SyntaxKind::IntersectionType => Self::Intersection(IntersectionType::at(node)?),
            SyntaxKind::FunctionType => Self::Function(FunctionType::at(node)?),
            SyntaxKind::ConstructorType => Self::Constructor(ConstructorType::at(node)?),
            SyntaxKind::TypePredicate => Self::Predicate(TypePredicate::at(node)?),
            SyntaxKind::ThisType => Self::This(node),
            SyntaxKind::ParenthesizedType => Self::Parenthesized(ParenthesizedType::at(node)?),
            SyntaxKind::LiteralType => Self::Literal(node),
            SyntaxKind::TemplateLiteralType => Self::TemplateLiteral(node),
            SyntaxKind::TypeLiteral => Self::LiteralObject(TypeLiteral::at(node)?),
            SyntaxKind::ConditionalType => Self::Conditional(node),
            SyntaxKind::MappedType => Self::Mapped(node),
            SyntaxKind::ImportType => Self::Import(node),
            SyntaxKind::InferType => Self::Infer(node),
            SyntaxKind::TypeOperator => Self::Operator(OperatorType::at(node)?),
            _ => return None,
        })
    }

    /// The same cast for a handle the caller already owns: the variant takes
    /// the handle instead of a second reference to the same slot.
    pub fn cast_owned(syntax: GreenNode) -> Option<Self> {
        Self::at(NodeRef::new(&syntax, TextPosition::default()))
    }

    pub fn node(&self) -> &NodeRef {
        match self {
            Self::Ref(node) => node.node(),
            Self::Generic(node) => node.node(),
            Self::Array(node) => node.node(),
            Self::Union(node) => node.node(),
            Self::Intersection(node) => node.node(),
            Self::Function(node) => node.node(),
            Self::Constructor(node) => node.node(),
            Self::Predicate(node) => node.node(),
            Self::Tuple(node) => node.node(),
            Self::Parenthesized(node) => node.node(),
            Self::LiteralObject(node) => node.node(),
            Self::Operator(node) => node.node(),
            Self::Qualified(node)
            | Self::IndexedAccess(node)
            | Self::This(node)
            | Self::Literal(node)
            | Self::TemplateLiteral(node)
            | Self::Conditional(node)
            | Self::Mapped(node)
            | Self::Import(node)
            | Self::Infer(node) => node,
        }
    }

    pub fn syntax(&self) -> &GreenNode {
        self.node().syntax()
    }

    pub fn kind(&self) -> SyntaxKind {
        self.syntax().kind()
    }

    /// The production's absolute source range.
    pub fn range(&self) -> TextRange {
        self.node().range()
    }

    /// Whether this type production opens a type-syntax span.
    ///
    /// A `typeof` operator's operand is a value expression and a type
    /// predicate's subject is a value, so neither operator contributes a type
    /// span; their nested facts are value overrides instead.
    pub fn contributes_type_span(&self) -> bool {
        !matches!(self, Self::Operator(_) | Self::Predicate(_))
    }

    /// Whether this is a `typeof` operator (`type A = typeof value`), whose
    /// operand is a value expression rather than type syntax.
    pub fn is_typeof_operator(&self) -> bool {
        matches!(self, Self::Operator(operator) if operator.keyword().is_some_and(|keyword| keyword.text() == "typeof"))
    }

    /// The `typeof` operand's absolute range, when this is a `typeof`
    /// operator.
    pub fn typeof_operand_range(&self) -> Option<TextRange> {
        match self {
            Self::Operator(operator) => operator.typeof_operand_range(),
            _ => None,
        }
    }

    /// The direct child type productions, in source order, each with its
    /// absolute range.
    pub fn children(&self) -> impl Iterator<Item = TypeExpr> + '_ {
        positioned_type_children(self.node())
    }
}

fn positioned_type_children(node: &NodeRef) -> impl Iterator<Item = TypeExpr> + '_ {
    node.children().filter_map(TypeExpr::at)
}

/// The component callee: the call node's first non-trivia token, borrowed
/// from the green tree (`Column` for `Column({ space: 8 })`). The callee is
/// itself a node (`IdentifierExpression` or a member chain), so the scan
/// descends into child nodes before falling back to the call's own tokens.
///
/// Iterative with an explicit work stack (pushed in reverse so it pops in
/// document order), so it cannot overflow the thread stack on a deep tree; it
/// is the same leftmost-first search the recursive form performed. It is a
/// `pub` typed-view accessor with no production consumer today — the module
/// is registered under `R2-LEGACY-OUTLINE-RETIRE` — so the bound is the point
/// (audit P3-14/W19), not a measured hot path.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::green::{GreenElement, mint_probe};
    use crate::tree::direct_child_nodes;
    use crate::{ParseConfig, SyntaxFeature, parse, parse_with_config};

    fn find_node(root: &GreenNode, kind: SyntaxKind) -> Option<GreenNode> {
        if root.kind() == kind {
            return Some(root.clone());
        }
        direct_child_nodes(root).find_map(|child| find_node(&child, kind))
    }

    fn collect_nodes(root: &GreenNode, kind: SyntaxKind, out: &mut Vec<GreenNode>) {
        if root.kind() == kind {
            out.push(root.clone());
        }
        for child in direct_child_nodes(root) {
            collect_nodes(&child, kind, out);
        }
    }

    #[test]
    fn spread_elements_and_tagged_templates_expose_typed_views() {
        let parsed = parse("log(first, ...merged, last);\nconst tagged = tag`x${1}y`;");
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);

        let mut spreads = Vec::new();
        collect_nodes(&parsed.green, SyntaxKind::SpreadElement, &mut spreads);
        assert_eq!(spreads.len(), 1, "{:?}", parsed.green.text());
        let spread = SpreadElement::cast(&spreads[0]).expect("typed spread element");
        assert_eq!(
            spread.operand().map(|node| node.text()).as_deref(),
            Some("merged")
        );

        let tagged = TaggedTemplate::cast(
            &find_node(&parsed.green, SyntaxKind::TaggedTemplateExpression)
                .expect("tagged template node"),
        )
        .expect("typed tagged template");
        assert_eq!(
            tagged.tag().map(|node| node.text().to_string()).as_deref(),
            Some("tag")
        );
        assert_eq!(
            tagged
                .template()
                .map(|node| node.text().to_string())
                .as_deref(),
            Some("`x${1}y`"),
            "the template literal is a first-class child of the tagged template"
        );
    }

    #[test]
    fn source_file_exposes_typed_declaration_hierarchy() {
        let parsed = parse(
            "import { State } from '@kit.ArkUI';\n\
             @Component struct Page {\n\
               count: number = 0;\n\
               build() { Column() {} }\n\
             }\n",
        );
        let file = SourceFile::cast(&parsed.green).expect("source file root");
        let declarations: Vec<_> = file.declarations().collect();
        assert_eq!(declarations.len(), 2);
        assert_eq!(declarations[0].kind(), SyntaxKind::ImportDeclaration);
        assert_eq!(declarations[1].kind(), SyntaxKind::StructDeclaration);
        assert!(declarations[1].syntax().text().starts_with("@Component"));
        assert_eq!(
            declarations[1]
                .members()
                .map(|member| member.kind())
                .collect::<Vec<_>>(),
            [
                SyntaxKind::FieldDeclaration,
                SyntaxKind::FunctionDeclaration
            ]
        );
    }

    #[test]
    fn type_views_traverse_annotations_and_composite_types_without_allocation() {
        let parsed = parse("class Store { value: Result<Input | Error> = source; }");
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let file = SourceFile::cast(&parsed.green).expect("source file root");
        let class = file.declarations().next().expect("class");
        let field = class.members().next().expect("field");
        let annotation = direct_child_nodes(field.syntax())
            .find_map(|child| TypeAnnotation::cast(&child))
            .expect("type annotation");
        let TypeExpr::Generic(generic) = annotation.ty().expect("annotated type") else {
            panic!("expected generic type");
        };
        assert_eq!(generic.syntax().text(), "Result<Input | Error>");
        assert_eq!(
            generic.base().expect("generic base").kind(),
            SyntaxKind::TypeReference
        );
        assert_eq!(
            generic
                .arguments()
                .map(|expr| expr.kind())
                .collect::<Vec<_>>(),
            [SyntaxKind::UnionType]
        );
    }

    #[test]
    fn advanced_type_nodes_are_available_through_the_typed_sum() {
        let parsed = parse(
            "type Result<T> = T extends Promise<infer Value> ? Value : import('./fallback').Value;",
        );
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let file = SourceFile::cast(&parsed.green).expect("source file root");
        let alias = file.declarations().next().expect("type alias");
        let conditional = direct_child_nodes(alias.syntax())
            .find_map(|child| TypeExpr::cast(&child))
            .expect("conditional type");
        assert_eq!(conditional.kind(), SyntaxKind::ConditionalType);
        assert!(
            conditional
                .children()
                .any(|child| child.kind() == SyntaxKind::ImportType)
        );
        let generic = conditional
            .children()
            .find_map(|child| match child {
                TypeExpr::Generic(generic) => Some(generic),
                _ => None,
            })
            .expect("conditional constraint generic type");
        assert!(matches!(
            generic.arguments().next(),
            Some(TypeExpr::Infer(_))
        ));
    }

    #[test]
    fn type_literal_members_have_typed_ordered_views() {
        let parsed = parse(
            "type Shape = { value: string; run(): void; get size(): number; (): Shape; new (): Shape; [key: string]: Shape };",
        );
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let file = SourceFile::cast(&parsed.green).expect("source file root");
        let alias = file.declarations().next().expect("type alias");
        let TypeExpr::LiteralObject(literal) = direct_child_nodes(alias.syntax())
            .find_map(|child| TypeExpr::cast(&child))
            .expect("type literal")
        else {
            panic!("expected type literal");
        };
        assert_eq!(
            literal
                .members()
                .map(|member| member.kind())
                .collect::<Vec<_>>(),
            [
                SyntaxKind::TypePropertySignature,
                SyntaxKind::TypeMethodSignature,
                SyntaxKind::TypeAccessorSignature,
                SyntaxKind::TypeCallSignature,
                SyntaxKind::TypeConstructSignature,
                SyntaxKind::TypeIndexSignature,
            ]
        );
    }

    #[test]
    fn predicates_and_constructor_types_expose_typed_children() {
        let parsed = parse(
            "function assertModel(value: unknown): asserts value is Model {}\ntype Factory = new (value: Input) => Model;",
        );
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let file = SourceFile::cast(&parsed.green).expect("source file root");
        let mut declarations = file.declarations();
        let function = declarations.next().expect("function");
        let return_annotation = direct_child_nodes(function.syntax())
            .filter_map(|child| TypeAnnotation::cast(&child))
            .last()
            .expect("return annotation");
        let TypeExpr::Predicate(predicate) = return_annotation.ty().expect("predicate") else {
            panic!("expected predicate");
        };
        assert!(predicate.is_assertion());
        assert_eq!(
            predicate.asserted_type().map(|expr| expr.kind()),
            Some(SyntaxKind::TypeReference)
        );

        let alias = declarations.next().expect("type alias");
        let TypeExpr::Constructor(constructor) = direct_child_nodes(alias.syntax())
            .find_map(|child| TypeExpr::cast(&child))
            .expect("constructor type")
        else {
            panic!("expected constructor type");
        };
        assert_eq!(constructor.parameter_types().count(), 1);
        assert_eq!(
            constructor.constructed_type().map(|expr| expr.kind()),
            Some(SyntaxKind::TypeReference)
        );
    }

    #[test]
    fn binding_patterns_expose_roles_defaults_and_holes() {
        let parsed = parse(
            "const { value: alias = fallback, [key]: selected, ...rest } = model;\nconst [head = first, , ...tail] = values;",
        );
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let object = BindingPattern::cast(
            &find_node(&parsed.green, SyntaxKind::ObjectBindingPattern).expect("object pattern"),
        )
        .expect("typed object pattern");
        assert_eq!(
            object
                .elements()
                .map(|element| (element.role(), element.has_default()))
                .collect::<Vec<_>>(),
            [
                (BindingElementRole::Property, true),
                (BindingElementRole::ComputedProperty, false),
                (BindingElementRole::Rest, false),
            ]
        );

        let array = BindingPattern::cast(
            &find_node(&parsed.green, SyntaxKind::ArrayBindingPattern).expect("array pattern"),
        )
        .expect("typed array pattern");
        assert_eq!(array.hole_count(), 1);
        assert_eq!(
            array
                .elements()
                .map(|element| (element.role(), element.has_default()))
                .collect::<Vec<_>>(),
            [
                (BindingElementRole::Positional, true),
                (BindingElementRole::Rest, false),
            ]
        );
    }

    #[test]
    fn binding_pattern_views_expose_positioned_slots_targets_and_names() {
        let source = "const { value: alias = fallback, [key]: selected, ...rest } = model;\nconst [head = first, , ...tail] = values;";
        let parsed = parse(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let (object_node, object_start) = find_node_at(
            &parsed.green,
            TextPosition::default(),
            SyntaxKind::ObjectBindingPattern,
        )
        .expect("object pattern");
        let object = BindingPattern::at(NodeRef::new(&object_node, object_start))
            .expect("typed object pattern");
        assert_eq!(
            object
                .slots()
                .map(|slot| slot.map(|element| (element.role(), element.has_default())))
                .collect::<Vec<_>>(),
            [
                Some((BindingElementRole::Property, true)),
                Some((BindingElementRole::ComputedProperty, false)),
                Some((BindingElementRole::Rest, false)),
            ]
        );
        let elements: Vec<_> = object.elements().collect();
        let property_range = TextRange::at(
            TextPosition::try_from(source.find("value: alias").expect("the property")).unwrap(),
            TextPosition::try_from("value: alias = fallback".len()).unwrap(),
        );
        assert_eq!(
            elements[0].range(),
            property_range,
            "an element keeps the exact range it covers"
        );
        let alias_range = TextRange::at(
            TextPosition::try_from(source.find("alias").expect("the alias target")).unwrap(),
            TextPosition::try_from("alias".len()).unwrap(),
        );
        assert_eq!(
            elements[0]
                .target()
                .map(|target| (target.syntax().text().to_string(), target.range())),
            Some(("alias".to_string(), alias_range)),
            "the leaf target is the binding the element declares"
        );
        assert_eq!(
            elements[0].property_name(),
            None,
            "the parser wraps the key in ObjectBindingProperty, so the frozen direct-token read names no property"
        );
        assert_eq!(
            elements[1].property_name(),
            None,
            "a computed property has no static name"
        );
        assert_eq!(
            elements[2]
                .target()
                .map(|target| target.syntax().text().to_string()),
            Some("rest".to_string())
        );

        let (array_node, array_start) = find_node_at(
            &parsed.green,
            TextPosition::default(),
            SyntaxKind::ArrayBindingPattern,
        )
        .expect("array pattern");
        let array = BindingPattern::at(NodeRef::new(&array_node, array_start))
            .expect("typed array pattern");
        assert_eq!(array.hole_count(), 1);
        assert_eq!(
            array.slots().map(|slot| slot.is_none()).collect::<Vec<_>>(),
            [false, true, false],
            "an elision is a slot in source order, not a missing element"
        );
        let head = array.elements().next().expect("the first element");
        assert_eq!(head.property_name(), None);
        assert_eq!(
            head.target()
                .map(|target| target.syntax().text().to_string()),
            Some("head".to_string())
        );

        let identifier =
            find_node(&parsed.green, SyntaxKind::BindingIdentifier).expect("a binding identifier");
        let identifier = BindingPattern::at(NodeRef::new(&identifier, TextPosition::default()))
            .expect("identifier pattern");
        assert_eq!(
            identifier.name().map(|name| name.text().to_string()),
            Some("alias".to_string())
        );
    }

    /// Every positioned type view answers the production's absolute range and
    /// its own variant facts; a range is the source slice, not the origin-based
    /// answer a structural `cast` gives.
    #[test]
    fn positioned_type_views_expose_ranges_and_variant_operands() {
        let source = "type U = (A | B) & C;\n\
                      type Ar = (A | B)[];\n\
                      type Tu = [A, B];\n\
                      type Fn = (a: A) => B;\n\
                      type Ct = new (a: A) => B;\n\
                      type Li = { a: A };\n\
                      type Ko = keyof T;\n\
                      type Pr = (x: unknown) => x is Foo;\n\
                      type Pa = (A);\n\
                      type Ge = Result<A, B>;\n\
                      type Qt = A.B;\n\
                      function f(x: A): B {}";
        let parsed = parse(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);

        fn range_of(haystack: &str, needle: &str) -> TextRange {
            range_of_len(haystack, needle, needle.len())
        }

        fn range_of_len(haystack: &str, needle: &str, length: usize) -> TextRange {
            let start = haystack.find(needle).expect("the produced slice");
            TextRange::at(
                TextPosition::try_from(start).unwrap(),
                TextPosition::try_from(length).unwrap(),
            )
        }

        fn range_at(start: TextPosition, offset: usize, length: usize) -> TextRange {
            TextRange::at(
                start + TextPosition::try_from(offset).unwrap(),
                TextPosition::try_from(length).unwrap(),
            )
        }

        let (node, start) = find_node_at(
            &parsed.green,
            TextPosition::default(),
            SyntaxKind::IntersectionType,
        )
        .expect("intersection");
        let intersection = TypeExpr::at(NodeRef::new(&node, start)).expect("positioned");
        assert_eq!(intersection.range(), range_of(source, "(A | B) & C"));
        let TypeExpr::Intersection(view) = &intersection else {
            panic!("intersection variant");
        };
        assert_eq!(
            view.operands()
                .map(|operand| (operand.range(), operand.kind()))
                .collect::<Vec<_>>(),
            [
                (range_of(source, "(A | B)"), SyntaxKind::ParenthesizedType),
                (range_of_len(source, "C;", 1), SyntaxKind::TypeReference),
            ]
        );

        let (node, start) = find_node_at(
            &parsed.green,
            TextPosition::default(),
            SyntaxKind::ArrayType,
        )
        .expect("array");
        let array = TypeExpr::at(NodeRef::new(&node, start)).expect("positioned");
        let TypeExpr::Array(view) = &array else {
            panic!("array variant");
        };
        assert_eq!(view.range(), range_of(source, "(A | B)[]"));
        assert_eq!(
            view.element()
                .map(|element| (element.range(), element.kind())),
            Some((range_at(start, 0, 7), SyntaxKind::ParenthesizedType))
        );

        let (node, start) = find_node_at(
            &parsed.green,
            TextPosition::default(),
            SyntaxKind::TupleType,
        )
        .expect("tuple");
        let tuple = TypeExpr::at(NodeRef::new(&node, start)).expect("positioned");
        let TypeExpr::Tuple(view) = &tuple else {
            panic!("tuple variant");
        };
        assert_eq!(view.range(), range_of(source, "[A, B]"));
        assert_eq!(
            view.elements()
                .map(|element| element.range())
                .collect::<Vec<_>>(),
            [range_at(start, 1, 1), range_at(start, 4, 1)]
        );

        let (node, start) = find_node_at(
            &parsed.green,
            TextPosition::default(),
            SyntaxKind::FunctionType,
        )
        .expect("function type");
        let function = TypeExpr::at(NodeRef::new(&node, start)).expect("positioned");
        let TypeExpr::Function(view) = &function else {
            panic!("function variant");
        };
        let text = node.text().to_string();
        assert_eq!(
            view.return_type().map(|ret| (ret.range(), ret.kind())),
            Some((
                range_at(start, text.rfind('B').expect("the return type"), 1),
                SyntaxKind::TypeReference,
            ))
        );
        assert_eq!(
            view.parameter_types()
                .map(|annotation| annotation.range())
                .collect::<Vec<_>>(),
            [range_at(
                start,
                text.find(": A").expect("the annotation"),
                3
            )]
        );

        let (node, start) = find_node_at(
            &parsed.green,
            TextPosition::default(),
            SyntaxKind::ConstructorType,
        )
        .expect("constructor type");
        let constructor = TypeExpr::at(NodeRef::new(&node, start)).expect("positioned");
        let TypeExpr::Constructor(view) = &constructor else {
            panic!("constructor variant");
        };
        let text = node.text().to_string();
        assert_eq!(
            view.constructed_type().map(|ty| (ty.range(), ty.kind())),
            Some((
                range_at(start, text.rfind('B').expect("the constructed type"), 1),
                SyntaxKind::TypeReference,
            ))
        );

        let paren_parsed = parse("type Pa = (A);");
        let (node, start) = find_node_at(
            &paren_parsed.green,
            TextPosition::default(),
            SyntaxKind::ParenthesizedType,
        )
        .expect("parenthesized type");
        let parenthesized = TypeExpr::at(NodeRef::new(&node, start)).expect("positioned");
        let TypeExpr::Parenthesized(view) = &parenthesized else {
            panic!("parenthesized variant");
        };
        assert_eq!(view.range(), range_of("type Pa = (A);", "(A)"));
        assert_eq!(
            view.inner().map(|inner| (inner.range(), inner.kind())),
            Some((range_at(start, 1, 1), SyntaxKind::TypeReference))
        );

        let (node, start) = find_node_at(
            &parsed.green,
            TextPosition::default(),
            SyntaxKind::TypeOperator,
        )
        .expect("type operator");
        let operator = TypeExpr::at(NodeRef::new(&node, start)).expect("positioned");
        assert_eq!(operator.range(), range_of(source, "keyof T"));
        let TypeExpr::Operator(view) = &operator else {
            panic!("operator variant");
        };
        assert_eq!(
            view.keyword().map(|keyword| keyword.text().to_string()),
            Some("keyof".to_string())
        );
        assert_eq!(
            view.operand()
                .map(|operand| (operand.range(), operand.kind())),
            Some((range_of_len(source, "T;", 1), SyntaxKind::TypeReference))
        );
        assert_eq!(view.typeof_operand_range(), None);

        let typeof_source = "type To = typeof value;";
        let typeof_parsed = parse(typeof_source);
        let (node, start) = find_node_at(
            &typeof_parsed.green,
            TextPosition::default(),
            SyntaxKind::TypeOperator,
        )
        .expect("the typeof operator");
        let typeof_view = TypeExpr::at(NodeRef::new(&node, start)).expect("positioned");
        // The pre-view walk starts the operand immediately after the keyword,
        // so the whitespace token before `value` stays inside the override.
        let operand_start = typeof_source.find("typeof").expect("keyword") + "typeof".len();
        let operand_end = typeof_source.find("value").expect("operand") + "value".len();
        assert_eq!(
            typeof_view.typeof_operand_range(),
            Some(TextRange::at(
                TextPosition::try_from(operand_start).unwrap(),
                TextPosition::try_from(operand_end - operand_start).unwrap(),
            ))
        );

        let (node, start) = find_node_at(
            &parsed.green,
            TextPosition::default(),
            SyntaxKind::TypePredicate,
        )
        .expect("predicate");
        let predicate = TypeExpr::at(NodeRef::new(&node, start)).expect("positioned");
        let TypeExpr::Predicate(view) = &predicate else {
            panic!("predicate variant");
        };
        assert_eq!(view.subject(), Some(range_of_len(source, "x is Foo", 1)));
        assert_eq!(
            view.asserted_type().map(|ty| (ty.range(), ty.kind())),
            Some((range_of(source, "Foo"), SyntaxKind::TypeReference))
        );

        let (node, start) = find_node_at(
            &parsed.green,
            TextPosition::default(),
            SyntaxKind::GenericType,
        )
        .expect("generic");
        let generic = TypeExpr::at(NodeRef::new(&node, start)).expect("positioned");
        let TypeExpr::Generic(view) = &generic else {
            panic!("generic variant");
        };
        assert_eq!(view.range(), range_of(source, "Result<A, B>"));
        assert_eq!(
            view.base().map(|base| (base.range(), base.kind())),
            Some((range_of(source, "Result"), SyntaxKind::TypeReference))
        );
        assert_eq!(
            view.arguments().map(|arg| arg.range()).collect::<Vec<_>>(),
            [range_at(start, 7, 1), range_at(start, 10, 1)]
        );

        let (node, start) = find_node_at(
            &parsed.green,
            TextPosition::default(),
            SyntaxKind::TypeLiteral,
        )
        .expect("literal");
        let literal = TypeExpr::at(NodeRef::new(&node, start)).expect("positioned");
        assert_eq!(literal.range(), range_of(source, "{ a: A }"));

        let (node, start) = find_node_at(
            &parsed.green,
            TextPosition::default(),
            SyntaxKind::TypeAnnotation,
        )
        .expect("annotation");
        let annotation = TypeAnnotation::at(NodeRef::new(&node, start)).expect("positioned");
        assert_eq!(annotation.range(), range_of(source, ": A"));
        assert_eq!(
            annotation.ty().map(|ty| (ty.range(), ty.kind())),
            Some((range_at(start, 2, 1), SyntaxKind::TypeReference))
        );
    }

    /// The first node of `kind` and the absolute position its source range
    /// starts at.
    fn find_node_at(
        node: &GreenNode,
        start: TextPosition,
        kind: SyntaxKind,
    ) -> Option<(GreenNode, TextPosition)> {
        let mut offset = start;
        for child in node.children() {
            let len = child.text_len();
            if let GreenElement::Node(child_node) = &child {
                if child_node.kind() == kind {
                    return Some((child_node.clone(), offset));
                }
                if let Some(found) = find_node_at(child_node, offset, kind) {
                    return Some(found);
                }
            }
            offset += len;
        }
        None
    }

    #[test]
    fn component_expressions_expose_call_body_and_callee() {
        let parsed =
            parse("@Component\nstruct Page { build() { Column({ space: 8 }) { Text('hi') } } }");
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let component = EtsComponentExpression::cast(
            &find_node(&parsed.green, SyntaxKind::EtsComponentExpression)
                .expect("component expression node"),
        )
        .expect("typed component expression");
        assert_eq!(component.component(), Some("Column"));
        assert_eq!(
            component
                .call()
                .map(|node| node.text().to_string())
                .as_deref(),
            Some("Column({ space: 8 })")
        );
        assert_eq!(
            component
                .body()
                .map(|node| node.text().to_string())
                .as_deref(),
            Some("{ Text('hi') }")
        );
        assert_eq!(
            component.syntax().text(),
            "Column({ space: 8 }) { Text('hi') }"
        );
    }

    #[test]
    fn nested_component_expressions_are_their_own_typed_nodes() {
        let parsed =
            parse("@Component\nstruct Page { build() { Column() { Row() { Text('a') } } } }");
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let mut nodes = Vec::new();
        collect_nodes(
            &parsed.green,
            SyntaxKind::EtsComponentExpression,
            &mut nodes,
        );
        let nested: Vec<_> = nodes
            .iter()
            .filter_map(EtsComponentExpression::cast)
            .collect();
        assert_eq!(
            nested
                .iter()
                .map(|component| component.syntax().text())
                .collect::<Vec<_>>(),
            ["Column() { Row() { Text('a') } }", "Row() { Text('a') }"]
        );
        assert_eq!(nested[1].component(), Some("Row"));
        assert_eq!(
            nested[1]
                .body()
                .map(|node| node.text().to_string())
                .as_deref(),
            Some("{ Text('a') }")
        );
    }

    #[test]
    fn attribute_chains_around_the_block_stay_inside_the_component_node() {
        // A chain after the block: the call child stays the component call.
        let parsed =
            parse("@Component\nstruct Page { build() { Column() { Text('a') }.width('100%') } }");
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let component = EtsComponentExpression::cast(
            &find_node(&parsed.green, SyntaxKind::EtsComponentExpression)
                .expect("component expression node"),
        )
        .expect("typed component expression");
        assert_eq!(
            component
                .call()
                .map(|node| node.text().to_string())
                .as_deref(),
            Some("Column()")
        );
        assert_eq!(
            component
                .body()
                .map(|node| node.text().to_string())
                .as_deref(),
            Some("{ Text('a') }")
        );
        assert_eq!(
            component.syntax().text(),
            "Column() { Text('a') }.width('100%')"
        );

        // A chain before the block: the chain stays part of the call child.
        let parsed =
            parse("@Component\nstruct Page { build() { Column().width(12) { Text('a') } } }");
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let component = EtsComponentExpression::cast(
            &find_node(&parsed.green, SyntaxKind::EtsComponentExpression)
                .expect("component expression node"),
        )
        .expect("typed component expression");
        assert_eq!(
            component
                .call()
                .map(|node| node.text().to_string())
                .as_deref(),
            Some("Column().width(12)")
        );
        assert_eq!(component.component(), Some("Column"));
    }

    #[test]
    fn component_expressions_require_the_arkui_dsl_feature() {
        let source = "@Builder\nfunction build() { Column() { Text('value') } }";
        let arkts = parse(source);
        assert!(arkts.errors.is_empty(), "{:?}", arkts.errors);
        let mut nodes = Vec::new();
        collect_nodes(&arkts.green, SyntaxKind::EtsComponentExpression, &mut nodes);
        assert_eq!(nodes.len(), 1);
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

    /// Every view a walk yields names the child slot its **parent's edge
    /// list** holds — an independent source of truth, not the view's own
    /// handle.
    ///
    /// The review of this slice caught the earlier version of this test being
    /// a tautology: it resolved the view's slot with `node_at` and compared the
    /// result with the view, which is `x == x` (same arena field, same slot
    /// index, same record). This version takes the expected ids off the
    /// parent's stored edges and compares *those* to what the walk yields, so
    /// a cast that retargets a child, or a resolution that ignores the child's
    /// arena, moves the expectation and the answer apart. The two-arena part is
    /// what makes the arena half discriminating: in a plain parse the child's
    /// arena equals the parent's, so only a tree built across arenas can tell
    /// "read the child's arena" from "read mine".
    #[test]
    fn every_yielded_view_names_the_child_slot_its_parent_lists() {
        fn assert_walk_names_parent_slots(root: &GreenNode) {
            let expected: Vec<_> = root
                .child_refs()
                .iter()
                .filter(|slot| slot.is_node())
                .filter(|slot| Declaration::can_cast(root.kind_at(**slot)))
                .copied()
                .collect();
            let file = SourceFile::cast(root).expect("a source file");
            let views: Vec<Declaration> = file.declarations().collect();
            assert_eq!(
                views.len(),
                expected.len(),
                "the walk and the parent's edge list disagree on how many declarations there are"
            );
            assert!(expected.len() >= 2, "the fixture needs two declarations");
            for (index, (view, parent_slot)) in views.iter().zip(&expected).enumerate() {
                let slot = view.syntax().slot();
                assert_eq!(
                    (slot.arena(), slot.index()),
                    (parent_slot.arena(), parent_slot.index()),
                    "view {index} must name the parent's {index}-th declaration slot"
                );
                // The record the *parent's* edge names is the node the view
                // reads — resolved here through the edge, not through the view.
                let record = root.node_at(*parent_slot);
                assert!(record.is_same_node(view.syntax()));
                assert_eq!(record.kind(), view.kind());
                assert_eq!(record.text_len(), view.syntax().text_len());
            }
            // Negative control: distinct children must not compare equal, so a
            // resolution that answered "some declaration" would still fail.
            for (left, right) in views.iter().zip(views.iter().skip(1)) {
                assert!(!left.syntax().is_same_node(right.syntax()));
            }
        }

        let source = "struct S { value: Model<string>; run(): void {} }\n\
                      interface I { name: string }\nconst value: Array<number> = [];";
        let parsed = parse(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        assert_walk_names_parent_slots(&parsed.green);

        // Multi-arena: the imported child lives in the assembly's arena, which
        // is a different id from the root's, so "ignore child.arena" is visible.
        let f = parse("function f() { return 1; }");
        let g = parse("function g() { return 2; }");
        let mut items = direct_child_nodes(&f.green).chain(direct_child_nodes(&g.green));
        let two = GreenNode::with_children(SyntaxKind::SourceFile, items.by_ref().collect());
        assert_eq!(two.arena_count(), 2, "the assembly holds two arenas");
        assert_walk_names_parent_slots(&two);
    }

    /// A typed walk reads slots and mints one handle per view it yields: it
    /// pays nothing for the tokens and non-declarations it walks past.
    ///
    /// Mutating this back to the element-based walk (`direct_child_nodes` plus
    /// `cast(&child)`) mints a handle for every child node and turns the count
    /// red — that is the behavioural difference the id-level walk buys.
    #[test]
    fn a_declaration_walk_mints_one_handle_per_view_and_none_for_skipped_children() {
        let parsed = parse("f();\nclass C {}\nconst value = 1;");
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let file = SourceFile::cast(&parsed.green).expect("a source file");
        let node_children = direct_child_nodes(file.syntax()).count();
        assert!(
            node_children > 2,
            "the source needs skipped node children: {node_children}"
        );

        mint_probe::reset();
        let declarations: Vec<Declaration> = file.declarations().collect();
        let mints = mint_probe::count();

        assert_eq!(
            declarations.len(),
            2,
            "the statement is not a declaration: {:?}",
            declarations
                .iter()
                .map(|declaration| declaration.kind())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            mints,
            declarations.len(),
            "one handle per yielded view, none for the {node_children} children walked past"
        );
    }
}
