//! Positioned declaration views. Flat header groups are represented by element
//! spans because the current parser has no parameter/decorator/body wrapper
//! nodes: a span is the node it reads plus a range of its child slots, so it
//! materialises an element only when a reader asks for one.
//!
//! # How a view reads the arena
//!
//! A view stores a [`GreenNode`] handle — 16 bytes, one refcount bump into the
//! parse's arena — plus the only value it derives itself, a position. Its
//! *element* accessors do not go through that handle per child: a span keeps
//! the node's child **slots** ([`crate::green::GreenChild`], 8 bytes
//! each) and reads a child's kind and text length by id, so walking a
//! parameter list or a member header costs no handle and no `Arc` clone per
//! element. A node is minted only where a reader keeps one (a [`NodeRef`]), and
//! a [`TokenRef`] stores the token's slot and reads the record where the arena
//! already keeps it, instead of copying kind and range into the view.
//!
//! No view reparses text or copies a subtree; the text and the child lists live
//! in the arena the handle keeps alive, and element accessors borrow. A flat
//! header/member list that the CST has no wrapper node for (`members`,
//! `params`, `heritage`) collects its small result instead of inventing a
//! parallel node tree. Positions are UTF-8 bytes supplied by the caller's tree
//! traversal. A view's identity is scoped
//! to that traversal/snapshot, never a global semantic ID —
//! [`GreenNode::is_same_node`] is the identity question, and the arena slot
//! answers it.

use super::{AstNode, TypeAnnotation, TypeExpr};
use crate::green::{GreenChild, GreenElement, GreenNode, GreenToken};
use crate::member_head::{is_member_modifier, starts_member_head};
use crate::text::{TextPosition, TextRange};
use crate::{SyntaxKind, TokenKind};

#[derive(Debug, Clone)]
pub struct NodeRef {
    syntax: GreenNode,
    start: TextPosition,
}

impl NodeRef {
    pub fn new(syntax: &GreenNode, start: TextPosition) -> Self {
        Self {
            syntax: syntax.clone(),
            start,
        }
    }

    pub fn syntax(&self) -> &GreenNode {
        &self.syntax
    }
    pub fn range(&self) -> TextRange {
        TextRange::at(self.start, self.syntax.text_len())
    }
    /// Reuse the existing typed-node contract while retaining this position.
    pub fn ast<T: AstNode>(self) -> Option<T> {
        T::cast(&self.syntax)
    }
    pub fn children(&self) -> impl Iterator<Item = NodeRef> + '_ {
        let mut offset = self.start;
        self.syntax.child_refs().iter().filter_map(move |slot| {
            let range = TextRange::at(offset, self.syntax.text_len_at(*slot));
            offset = range.end();
            slot.is_node().then(|| Self {
                syntax: self.syntax.node_at(*slot),
                start: range.start(),
            })
        })
    }
    pub(crate) fn elements(&self) -> ElementSpan {
        ElementSpan::new(self.syntax.clone(), self.start)
    }

    /// The descendant node whose own range is exactly `target`, if there is
    /// one.
    ///
    /// The crate's source map is `(node, range)`: the green tree carries no
    /// node pointers, so a consumer holding a range another projection recorded
    /// (an outline binding's span, say) finds the node again by descending the
    /// **one** child that can contain the target. Each level narrows to a
    /// single child, so the walk costs the tree's depth rather than a subtree
    /// scan, and it never re-derives the node's structure from tokens.
    pub fn descendant_at(&self, target: TextRange) -> Option<NodeRef> {
        let mut current = self.clone();
        loop {
            if current.range() == target {
                return Some(current);
            }
            let next = current.children().find(|child| {
                child.range().start() <= target.start() && target.end() <= child.range().end()
            })?;
            current = next;
        }
    }
}

/// A token named by its **slot**, not by a copy of its record.
///
/// The old shape stored a cloned [`GreenToken`] (24 bytes plus its own
/// refcount on the text generation); this one stores the handle of the node
/// the token is a child of plus the token's 8-byte slot id, and reads the
/// token where the arena already keeps it. Same observable `text`/`kind`/
/// `range`, one owner of the generation fewer, and — the point — a `TokenRef`
/// can be proven to point at the *same* record the tree stores, which a copy
/// cannot.
#[derive(Debug, Clone)]
pub struct TokenRef {
    node: GreenNode,
    slot: GreenChild,
    range: TextRange,
}

impl TokenRef {
    /// The token record this view reads, borrowed from the arena.
    pub(crate) fn token(&self) -> &GreenToken {
        self.node.token_at(self.slot)
    }

    pub fn text(&self) -> &str {
        self.token().text()
    }

    pub const fn range(&self) -> TextRange {
        self.range
    }

    pub fn kind(&self) -> SyntaxKind {
        self.token().kind()
    }
}

/// A cursor over a node's direct CST elements, including punctuation and
/// trivia.
///
/// A green node stores its child references compactly (8 bytes each, no arena
/// context), so a span keeps the owning node handle plus a range of child slots
/// rather than a slice of self-describing elements, and materialises one
/// element only when a reader asks for one. Useful for groups which are not yet
/// separate nodes in the production CST.
#[derive(Debug, Clone)]
pub struct ElementSpan {
    node: GreenNode,
    first: usize,
    end: usize,
    start: TextPosition,
}

impl ElementSpan {
    fn new(node: GreenNode, start: TextPosition) -> Self {
        let end = node.child_refs().len();
        Self {
            node,
            first: 0,
            end,
            start,
        }
    }

    fn len(&self) -> usize {
        self.end - self.first
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The span's child slots, the 8-byte ids the arena stores.
    ///
    /// Every walk below reads a slot's kind and text length through the node's
    /// handle, so a span costs no handle per element and no `Arc` clone per
    /// step; only a node a caller keeps is minted ([`ElementSpan::nodes`],
    /// [`ElementSpan::tokens`]).
    fn slots(&self) -> &[GreenChild] {
        &self.node.child_refs()[self.first..self.end]
    }

    pub fn range(&self) -> TextRange {
        let len = self.slots().iter().fold(TextPosition::new(0), |len, slot| {
            len + self.node.text_len_at(*slot)
        });
        TextRange::at(self.start, len)
    }

    /// The span's elements in order, each with its slot id and the absolute
    /// range it covers.
    ///
    /// The walk the accessors use: it answers a token or a node from the id,
    /// without materialising a [`GreenElement`] for every element.
    fn slotted(&self) -> impl Iterator<Item = (usize, GreenChild, TextRange)> + '_ {
        let mut offset = self.start;
        self.slots()
            .iter()
            .copied()
            .enumerate()
            .map(move |(index, slot)| {
                let range = TextRange::at(offset, self.node.text_len_at(slot));
                offset = range.end();
                (index, slot, range)
            })
    }

    pub fn nodes(&self) -> impl Iterator<Item = NodeRef> + '_ {
        self.slotted()
            .filter(|(_, slot, _)| slot.is_node())
            .map(|(_, slot, range)| NodeRef {
                syntax: self.node.node_at(slot),
                start: range.start(),
            })
    }

    /// The span's elements in order, each with the absolute range it covers.
    ///
    /// The caller's `self` is borrowed for the life of the iterator, and each
    /// element is a view into the node's arena: nothing is copied or collected.
    pub fn indexed(&self) -> impl Iterator<Item = (usize, GreenElement<'_>, TextRange)> + '_ {
        self.slotted().map(|(index, slot, range)| {
            let element = if slot.is_token() {
                GreenElement::Token(self.node.token_at(slot))
            } else {
                GreenElement::Node(self.node.node_at(slot))
            };
            (index, element, range)
        })
    }

    /// The span's exact source spelling, trivia included.
    ///
    /// The flat header groups have no wrapper node, so a caller that needs the
    /// written form (a heritage row's target) reads it from the slots the span
    /// already names. A node child contributes its subtree text; nothing is
    /// re-lexed.
    pub fn text(&self) -> String {
        let mut text = String::new();
        for (_, element, _) in self.indexed() {
            match element {
                GreenElement::Token(token) => text.push_str(token.text()),
                GreenElement::Node(node) => text.push_str(&node.text()),
            }
        }
        text
    }

    pub(crate) fn tokens(&self) -> impl Iterator<Item = (usize, TokenRef)> + '_ {
        self.slotted()
            .filter(|(_, slot, _)| slot.is_token() && !self.node.kind_at(*slot).is_trivia())
            .map(|(i, slot, range)| {
                (
                    i,
                    TokenRef {
                        node: self.node.clone(),
                        slot,
                        range,
                    },
                )
            })
    }

    fn slice(&self, from: usize, to: usize) -> Self {
        let offset = self.slots()[..from]
            .iter()
            .fold(self.start, |o, slot| o + self.node.text_len_at(*slot));
        Self {
            node: self.node.clone(),
            first: self.first + from,
            end: self.first + to,
            start: offset,
        }
    }

    fn trim(&self) -> Self {
        let is_trivia = |slot: &GreenChild| slot.is_token() && self.node.kind_at(*slot).is_trivia();
        let from = self
            .slots()
            .iter()
            .position(|slot| !is_trivia(slot))
            .unwrap_or(self.len());
        let to = self
            .slots()
            .iter()
            .rposition(|slot| !is_trivia(slot))
            .map_or(from, |i| i + 1);
        self.slice(from, to)
    }

    fn group(&self, open: TokenKind, close: TokenKind) -> Option<(usize, usize, Self)> {
        let (from, _) = self
            .tokens()
            .find(|(_, t)| t.kind() == SyntaxKind::Token(open))?;
        let mut depth = 0;
        for (i, t) in self.tokens().filter(|(i, _)| *i >= from) {
            if t.kind() == SyntaxKind::Token(open) {
                depth += 1;
            }
            if t.kind() == SyntaxKind::Token(close) {
                depth -= 1;
                if depth == 0 {
                    return Some((from, i + 1, self.slice(from, i + 1)));
                }
            }
        }
        // Missing closer: expose the partial group, never manufacture a token.
        Some((from, self.len(), self.slice(from, self.len())))
    }

    fn after_decorators(&self) -> Self {
        let mut rest = self.clone();
        loop {
            let Some((_, token)) = rest.tokens().next() else {
                break;
            };
            if token.kind() != SyntaxKind::Token(TokenKind::At) {
                break;
            }
            let (_, end) = decorator_prefix(rest.clone());
            if end == 0 {
                break;
            }
            rest = rest.slice(end, rest.len());
        }
        rest
    }

    fn decorators(self) -> impl Iterator<Item = Decorator> {
        let mut rest = self;
        std::iter::from_fn(move || {
            let (_, first) = rest.tokens().next()?;
            if first.kind() != SyntaxKind::Token(TokenKind::At) {
                return None;
            }
            let (decorator, end) = decorator_prefix(rest.clone());
            rest = rest.slice(end, rest.len());
            Some(decorator)
        })
    }
}

#[derive(Debug, Clone)]
pub struct Decorator {
    span: ElementSpan,
}
impl Decorator {
    pub fn range(&self) -> TextRange {
        self.span.range()
    }
    pub fn name(&self) -> Option<TokenRef> {
        self.span
            .tokens()
            .nth(1)
            .map(|(_, t)| t)
            .filter(|t| t.kind() == SyntaxKind::Token(TokenKind::Ident))
    }
    pub fn arguments(&self) -> Option<ElementSpan> {
        self.span
            .group(TokenKind::LParen, TokenKind::RParen)
            .map(|(_, _, span)| span)
    }
}
fn decorator_prefix(span: ElementSpan) -> (Decorator, usize) {
    let mut tokens = span.tokens();
    let (first, _) = tokens.next().expect("caller checked decorator prefix");
    let mut end = first + 1;
    if let Some((i, token)) = tokens.next()
        && token.kind() == SyntaxKind::Token(TokenKind::Ident)
    {
        end = i + 1;
    }
    // The production parser consumes arguments even if the name is missing.
    let tail = span.slice(end, span.len());
    if tail
        .tokens()
        .next()
        .is_some_and(|(_, t)| t.kind() == SyntaxKind::Token(TokenKind::LParen))
        && let Some((_, to, _)) = tail.group(TokenKind::LParen, TokenKind::RParen)
    {
        end += to;
    }
    (
        Decorator {
            span: span.slice(first, end),
        },
        end,
    )
}

macro_rules! declaration_view {
    ($name:ident, $kind:path) => {
        #[derive(Debug, Clone)]
        pub struct $name {
            node: NodeRef,
        }
        impl $name {
            pub fn cast(node: NodeRef) -> Option<Self> {
                (node.syntax.kind() == $kind).then_some(Self { node })
            }
            pub fn node(&self) -> NodeRef {
                self.node.clone()
            }
            pub fn range(&self) -> TextRange {
                self.node.range()
            }
            pub fn decorators(&self) -> impl Iterator<Item = Decorator> + '_ {
                self.node.elements().decorators()
            }
        }
    };
}
declaration_view!(StructDecl, SyntaxKind::StructDeclaration);
declaration_view!(ClassDecl, SyntaxKind::ClassDeclaration);
declaration_view!(InterfaceDecl, SyntaxKind::InterfaceDeclaration);

macro_rules! container_view {
    ($name:ident, $keyword:literal, $kind:path) => {
        impl $name {
            pub fn name(&self) -> Option<TokenRef> {
                container_name(&self.node, $keyword)
            }
            /// The declaration head: everything before the body brace, with
            /// decorators and modifiers. The signature text is its normalised
            /// spelling.
            pub fn header_range(&self) -> TextRange {
                container_header_range(&self.node)
            }
            /// The normalised declaration head, whitespace-insensitive. Body
            /// edits never reach it; this is the ItemTree signature contract.
            pub fn signature_text(&self) -> String {
                container_signature_text(&self.node)
            }
            pub fn body(&self) -> Option<ElementSpan> {
                container_body_span(&self.node)
            }
            pub fn body_range(&self) -> Option<TextRange> {
                self.body().map(|body| body.range())
            }
            pub fn is_exported(&self) -> bool {
                container_is_exported(&self.node, $kind)
            }
            pub fn is_default(&self) -> bool {
                container_is_default(&self.node, $kind)
            }
            pub fn type_parameters(&self) -> TypeParamList {
                container_type_parameters(&self.node)
            }
            pub fn heritage(&self) -> Vec<HeritageEntry> {
                container_heritage(&self.node)
            }
            pub fn members(&self) -> impl Iterator<Item = Member> + '_ {
                let nodes: Vec<NodeRef> = self
                    .body()
                    .map(|body| body.nodes().collect())
                    .unwrap_or_default();
                nodes.into_iter().map(Member::cast)
            }
            pub fn fields(&self) -> impl Iterator<Item = FieldDecl> + '_ {
                self.members().filter_map(|member| match member {
                    Member::Field(field) => Some(field),
                    // A member-position index signature is a `FieldDeclaration`
                    // in this CST; `fields` keeps it (its computed name is the
                    // historical `None`) while `index_signatures` classifies it.
                    Member::IndexSignature(signature) => signature.field(),
                    _ => None,
                })
            }
            /// Ordinary methods (including constructors), excluding accessors.
            pub fn methods(&self) -> impl Iterator<Item = MethodDecl> + '_ {
                self.members().filter_map(|member| match member {
                    Member::Method(method) | Member::Constructor(method) => Some(method),
                    _ => None,
                })
            }
            pub fn constructors(&self) -> impl Iterator<Item = MethodDecl> + '_ {
                self.members().filter_map(|member| match member {
                    Member::Constructor(method) => Some(method),
                    _ => None,
                })
            }
            pub fn accessors(&self) -> impl Iterator<Item = AccessorDecl> + '_ {
                self.members().filter_map(|member| match member {
                    Member::Accessor(accessor) => Some(accessor),
                    _ => None,
                })
            }
            pub fn index_signatures(&self) -> impl Iterator<Item = IndexSignatureDecl> + '_ {
                self.members().filter_map(|member| match member {
                    Member::IndexSignature(signature) => Some(signature),
                    _ => None,
                })
            }
        }
    };
}
container_view!(StructDecl, "struct", SyntaxKind::StructDeclaration);
container_view!(ClassDecl, "class", SyntaxKind::ClassDeclaration);
container_view!(InterfaceDecl, "interface", SyntaxKind::InterfaceDeclaration);

/// A class **expression** (`const C = class<T> extends Base<T> { … }`).
///
/// It shares the declaration header's flat token run, but it declares no
/// module-level name and may omit the name entirely; the container views above
/// require a declaration name, so the anonymous generic header
/// (`class<T>`) is read by [`class_expression_type_parameters`] instead.
#[derive(Debug, Clone)]
pub struct ClassExpression {
    node: NodeRef,
}

impl ClassExpression {
    pub fn cast(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::ClassExpression).then_some(Self { node })
    }

    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    pub fn type_parameters(&self) -> TypeParamList {
        class_expression_type_parameters(&self.node)
    }

    pub fn heritage(&self) -> Vec<HeritageEntry> {
        container_heritage(&self.node)
    }

    pub fn body(&self) -> Option<ElementSpan> {
        container_body_span(&self.node)
    }
}

/// The three declaration families whose headers are one flat token run in the
/// production CST (class, struct, interface).
///
/// The parser keeps no type-parameter or heritage node for them: `class
/// Box<T> extends Base implements Iface` is a keyword, a name, a `<…>` run, the
/// heritage words and a body brace. The accessors below read those runs from
/// the arena's own tokens, so a consumer asks structured questions instead of
/// re-scanning the declaration node itself.
#[derive(Debug, Clone)]
pub enum ContainerDecl {
    Struct(StructDecl),
    Class(ClassDecl),
    Interface(InterfaceDecl),
}

impl ContainerDecl {
    pub fn cast(node: NodeRef) -> Option<Self> {
        if let Some(decl) = StructDecl::cast(node.clone()) {
            return Some(Self::Struct(decl));
        }
        if let Some(decl) = ClassDecl::cast(node.clone()) {
            return Some(Self::Class(decl));
        }
        InterfaceDecl::cast(node).map(Self::Interface)
    }

    pub fn kind(&self) -> SyntaxKind {
        match self {
            Self::Struct(_) => SyntaxKind::StructDeclaration,
            Self::Class(_) => SyntaxKind::ClassDeclaration,
            Self::Interface(_) => SyntaxKind::InterfaceDeclaration,
        }
    }

    /// The spaces this declaration occupies: a class/struct is a value and a
    /// type, an interface a type only.
    pub fn spaces(&self) -> DeclarationSpaces {
        DeclarationSpaces::for_kind(self.kind())
    }

    pub fn node(&self) -> NodeRef {
        match self {
            Self::Struct(decl) => decl.node(),
            Self::Class(decl) => decl.node(),
            Self::Interface(decl) => decl.node(),
        }
    }

    pub fn name(&self) -> Option<TokenRef> {
        match self {
            Self::Struct(decl) => decl.name(),
            Self::Class(decl) => decl.name(),
            Self::Interface(decl) => decl.name(),
        }
    }

    pub fn range(&self) -> TextRange {
        self.node().range()
    }

    pub fn header_range(&self) -> TextRange {
        match self {
            Self::Struct(decl) => decl.header_range(),
            Self::Class(decl) => decl.header_range(),
            Self::Interface(decl) => decl.header_range(),
        }
    }

    pub fn signature_text(&self) -> String {
        match self {
            Self::Struct(decl) => decl.signature_text(),
            Self::Class(decl) => decl.signature_text(),
            Self::Interface(decl) => decl.signature_text(),
        }
    }

    pub fn body(&self) -> Option<ElementSpan> {
        match self {
            Self::Struct(decl) => decl.body(),
            Self::Class(decl) => decl.body(),
            Self::Interface(decl) => decl.body(),
        }
    }

    pub fn body_range(&self) -> Option<TextRange> {
        self.body().map(|body| body.range())
    }

    pub fn is_exported(&self) -> bool {
        match self {
            Self::Struct(decl) => decl.is_exported(),
            Self::Class(decl) => decl.is_exported(),
            Self::Interface(decl) => decl.is_exported(),
        }
    }

    pub fn is_default(&self) -> bool {
        match self {
            Self::Struct(decl) => decl.is_default(),
            Self::Class(decl) => decl.is_default(),
            Self::Interface(decl) => decl.is_default(),
        }
    }

    pub fn type_parameters(&self) -> TypeParamList {
        match self {
            Self::Struct(decl) => decl.type_parameters(),
            Self::Class(decl) => decl.type_parameters(),
            Self::Interface(decl) => decl.type_parameters(),
        }
    }

    /// The flat header's list under the historical adjacency rule; see
    /// [`header_type_parameters`]. The occurrence index projects this form so
    /// its spans stay identical to the old token reader.
    pub fn header_type_parameters(&self) -> TypeParamList {
        header_type_parameters(&self.node())
    }

    pub fn heritage(&self) -> Vec<HeritageEntry> {
        match self {
            Self::Struct(decl) => decl.heritage(),
            Self::Class(decl) => decl.heritage(),
            Self::Interface(decl) => decl.heritage(),
        }
    }

    pub fn members(&self) -> Vec<Member> {
        match self {
            Self::Struct(decl) => decl.members().collect(),
            Self::Class(decl) => decl.members().collect(),
            Self::Interface(decl) => decl.members().collect(),
        }
    }

    pub fn fields(&self) -> Vec<FieldDecl> {
        match self {
            Self::Struct(decl) => decl.fields().collect(),
            Self::Class(decl) => decl.fields().collect(),
            Self::Interface(decl) => decl.fields().collect(),
        }
    }

    pub fn methods(&self) -> Vec<MethodDecl> {
        match self {
            Self::Struct(decl) => decl.methods().collect(),
            Self::Class(decl) => decl.methods().collect(),
            Self::Interface(decl) => decl.methods().collect(),
        }
    }

    pub fn constructors(&self) -> Vec<MethodDecl> {
        match self {
            Self::Struct(decl) => decl.constructors().collect(),
            Self::Class(decl) => decl.constructors().collect(),
            Self::Interface(decl) => decl.constructors().collect(),
        }
    }

    pub fn accessors(&self) -> Vec<AccessorDecl> {
        match self {
            Self::Struct(decl) => decl.accessors().collect(),
            Self::Class(decl) => decl.accessors().collect(),
            Self::Interface(decl) => decl.accessors().collect(),
        }
    }

    pub fn index_signatures(&self) -> Vec<IndexSignatureDecl> {
        match self {
            Self::Struct(decl) => decl.index_signatures().collect(),
            Self::Class(decl) => decl.index_signatures().collect(),
            Self::Interface(decl) => decl.index_signatures().collect(),
        }
    }
}

// ------------------------------------------------------- flat header reading

fn container_name(node: &NodeRef, keyword: &str) -> Option<TokenRef> {
    let span = node.elements().after_decorators();
    let mut tokens = span.tokens();
    tokens.find(|(_, token)| token.text() == keyword)?;
    tokens
        .next()
        .map(|(_, token)| token)
        .filter(|token| token.kind() == SyntaxKind::Token(TokenKind::Ident))
}

fn header_words(kind: SyntaxKind) -> &'static [&'static str] {
    match kind {
        SyntaxKind::ClassDeclaration => &["class"],
        SyntaxKind::StructDeclaration => &["struct"],
        SyntaxKind::InterfaceDeclaration => &["interface"],
        _ => &[],
    }
}

/// The declaration's own keyword slot in the node's direct tokens.
fn keyword_slot_before(node: &NodeRef, words: &[&str]) -> Option<usize> {
    let span = node.elements();
    span.slotted().find_map(|(index, slot, _)| {
        let text = slot.is_token().then(|| span.node.token_at(slot).text())?;
        (span.node.kind_at(slot) == SyntaxKind::Token(TokenKind::Ident) && words.contains(&text))
            .then_some(index)
    })
}

/// Whether `modifier` is written before the declaration's own keyword.
fn has_modifier_before_keyword(node: &NodeRef, words: &[&str], modifier: &str) -> bool {
    let keyword = keyword_slot_before(node, words);
    let span = node.elements();
    keyword.is_some_and(|keyword| {
        span.slotted()
            .take_while(|(index, _, _)| *index < keyword)
            .any(|(_, slot, _)| {
                slot.is_token()
                    && span.node.kind_at(slot) == SyntaxKind::Token(TokenKind::Ident)
                    && span.node.token_at(slot).text() == modifier
            })
    })
}

/// Whether the tokens before the keyword spell `export default`.
fn default_modifier_before_keyword(node: &NodeRef, words: &[&str]) -> bool {
    let Some(keyword) = keyword_slot_before(node, words) else {
        return false;
    };
    let span = node.elements();
    let tokens: Vec<&str> = span
        .slotted()
        .take_while(|(index, _, _)| *index < keyword)
        .filter(|(_, slot, _)| slot.is_token() && !span.node.kind_at(*slot).is_trivia())
        .map(|(_, slot, _)| span.node.token_at(slot).text())
        .collect();
    tokens
        .iter()
        .position(|text| *text == "export")
        .and_then(|index| tokens.get(index + 1))
        .is_some_and(|text| *text == "default")
}

fn container_is_exported(node: &NodeRef, kind: SyntaxKind) -> bool {
    has_modifier_before_keyword(node, header_words(kind), "export")
}

fn container_is_default(node: &NodeRef, kind: SyntaxKind) -> bool {
    default_modifier_before_keyword(node, header_words(kind))
}

/// The element indices of the body brace and the element just past its
/// matching closer, when the declaration has a body.
///
/// The brace search is the ItemTree contract: the first `{` outside a
/// parenthesised header group, matched by brace depth, and the node end when
/// the closer never arrives. A header's type-literal brace (a generic
/// constraint or a heritage object type) is therefore not the body here.
fn body_bounds(span: &ElementSpan) -> Option<(usize, usize)> {
    // A completed declaration ends at its body's `}`, and the body's own
    // braces are the only direct brace tokens after the header's type
    // literals (member bodies are child nodes, not direct tokens). Matching
    // that last closer backwards therefore finds the body brace even when a
    // generic constraint or heritage entry carries a `{ … }` of its own —
    // the split `tests/syntax/header_shapes.rs` pins for the parser.
    let mut last = None;
    for (index, slot, _) in span.slotted() {
        if slot.is_token() && !span.node.kind_at(slot).is_trivia() {
            last = Some(index);
        }
    }
    let last = last?;
    if span.node.kind_at(span.slots()[last]) == SyntaxKind::Token(TokenKind::RBrace) {
        let tokens: Vec<(usize, SyntaxKind)> = span
            .slotted()
            .filter(|(index, slot, _)| *index <= last && slot.is_token())
            .map(|(index, slot, _)| (index, span.node.kind_at(slot)))
            .collect();
        let mut depth = 0usize;
        for (index, kind) in tokens.into_iter().rev() {
            match kind {
                SyntaxKind::Token(TokenKind::RBrace) => depth += 1,
                SyntaxKind::Token(TokenKind::LBrace) => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some((index, last + 1));
                    }
                }
                _ => {}
            }
        }
    }
    // Unclosed body (or a recovery node that ended before its closer): the
    // first `{` outside a parenthesised header group is the body, and the
    // rest of the node is exposed as its partial span.
    let mut parens = 0usize;
    let mut open = None;
    for (index, slot, _) in span.slotted() {
        if !slot.is_token() {
            continue;
        }
        match span.node.kind_at(slot) {
            SyntaxKind::Token(TokenKind::LParen) => parens += 1,
            SyntaxKind::Token(TokenKind::RParen) => parens = parens.saturating_sub(1),
            SyntaxKind::Token(TokenKind::LBrace) if parens == 0 => {
                open = Some(index);
                break;
            }
            _ => {}
        }
    }
    Some((open?, span.len()))
}

fn container_body_span(node: &NodeRef) -> Option<ElementSpan> {
    let span = node.elements();
    let (open, end) = body_bounds(&span)?;
    Some(span.slice(open, end))
}

fn container_header_range(node: &NodeRef) -> TextRange {
    let range = node.range();
    match container_body_span(node) {
        Some(body) => TextRange::new(range.start(), body.range().start()),
        None => range,
    }
}

fn container_signature_text(node: &NodeRef) -> String {
    let span = node.elements();
    let body_start = container_body_span(node).map(|body| body.range().start());
    let mut parts = Vec::new();
    for (_, slot, range) in span.slotted() {
        if !slot.is_token() || span.node.kind_at(slot).is_trivia() {
            continue;
        }
        if body_start.is_some_and(|start| range.start() >= start) {
            break;
        }
        parts.push(span.node.token_at(slot).text());
    }
    parts.join(" ")
}

/// The type-parameter list of a class, struct or interface, read from the flat
/// `<…>` run the parser keeps in its header.
#[derive(Debug, Clone)]
pub struct TypeParamList {
    span: Option<ElementSpan>,
    closed: bool,
}

impl TypeParamList {
    pub fn range(&self) -> Option<TextRange> {
        self.span.as_ref().map(ElementSpan::range)
    }

    /// Whether the source wrote the closing `>`. A recovered header can expose
    /// a partial list (`<T extends Base` with no closer); callers that need a
    /// complete type-parameter group ask this before trusting [`range`](Self::range).
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn is_empty(&self) -> bool {
        self.span.is_none()
    }

    pub fn params(&self) -> Vec<TypeParam> {
        let Some(span) = self.span.as_ref() else {
            return Vec::new();
        };
        let mut open = None;
        let mut tokens = Vec::new();
        for (index, slot, range) in span.slotted() {
            if !slot.is_token() {
                continue;
            }
            let kind = span.node.kind_at(slot);
            if open.is_none() {
                if kind == SyntaxKind::Token(TokenKind::Lt) {
                    open = Some(index);
                }
                continue;
            }
            if kind.is_trivia() {
                continue;
            }
            tokens.push((index, kind, range, span.node.token_at(slot).text()));
        }
        if open.is_none() {
            return Vec::new();
        }
        // The outermost `>` is not part of the last parameter, whether the
        // lexer produced it alone or as part of `>>`/`>>>`.
        let end = match tokens.last() {
            Some((_, kind, range, _))
                if matches!(
                    *kind,
                    SyntaxKind::Token(TokenKind::Gt | TokenKind::GtGt | TokenKind::GtGtGt)
                ) =>
            {
                range.end() - TextPosition::new(1)
            }
            Some((_, _, range, _)) => range.end(),
            None => span.range().end(),
        };
        let mut params = Vec::new();
        let mut from = 0usize;
        let mut angles = 0usize;
        let mut parens = 0usize;
        let mut brackets = 0usize;
        let mut braces = 0usize;
        let mut index = 0usize;
        while index < tokens.len() {
            let (_, kind, _, _) = tokens[index];
            let at_top = angles == 0 && parens == 0 && brackets == 0 && braces == 0;
            if at_top && kind == SyntaxKind::Token(TokenKind::Comma) {
                push_type_param(&mut params, span, &tokens, from, index);
                from = index + 1;
                index += 1;
                continue;
            }
            match kind {
                SyntaxKind::Token(TokenKind::Lt) => angles += 1,
                SyntaxKind::Token(TokenKind::Gt) => angles = angles.saturating_sub(1),
                SyntaxKind::Token(TokenKind::GtGt) => angles = angles.saturating_sub(2),
                SyntaxKind::Token(TokenKind::GtGtGt) => angles = angles.saturating_sub(3),
                SyntaxKind::Token(TokenKind::LParen) => parens += 1,
                SyntaxKind::Token(TokenKind::RParen) => parens = parens.saturating_sub(1),
                SyntaxKind::Token(TokenKind::LBracket) => brackets += 1,
                SyntaxKind::Token(TokenKind::RBracket) => brackets = brackets.saturating_sub(1),
                SyntaxKind::Token(TokenKind::LBrace) => braces += 1,
                SyntaxKind::Token(TokenKind::RBrace) => braces = braces.saturating_sub(1),
                _ => {}
            }
            index += 1;
        }
        push_type_param(&mut params, span, &tokens, from, tokens.len());
        if let Some(last) = params.last_mut() {
            last.range = TextRange::new(last.range.start(), end);
        }
        params
    }
}

fn push_type_param(
    params: &mut Vec<TypeParam>,
    span: &ElementSpan,
    tokens: &[(usize, SyntaxKind, TextRange, &str)],
    from: usize,
    to: usize,
) {
    if from >= to {
        return;
    }
    let mut name = None;
    let mut has_default = false;
    let mut angles = 0usize;
    let mut parens = 0usize;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    for (index, kind, range, text) in &tokens[from..to] {
        if *kind == SyntaxKind::Token(TokenKind::Ident)
            && name.is_none()
            && !matches!(*text, "const" | "in" | "out")
        {
            name = Some(TokenRef {
                node: span.node.clone(),
                slot: span.slots()[*index],
                range: *range,
            });
        }
        let at_top = angles == 0 && parens == 0 && brackets == 0 && braces == 0;
        match kind {
            SyntaxKind::Token(TokenKind::Eq) if at_top => has_default = true,
            SyntaxKind::Token(TokenKind::Lt) => angles += 1,
            SyntaxKind::Token(TokenKind::Gt) => angles = angles.saturating_sub(1),
            SyntaxKind::Token(TokenKind::GtGt) => angles = angles.saturating_sub(2),
            SyntaxKind::Token(TokenKind::GtGtGt) => angles = angles.saturating_sub(3),
            SyntaxKind::Token(TokenKind::LParen) => parens += 1,
            SyntaxKind::Token(TokenKind::RParen) => parens = parens.saturating_sub(1),
            SyntaxKind::Token(TokenKind::LBracket) => brackets += 1,
            SyntaxKind::Token(TokenKind::RBracket) => brackets = brackets.saturating_sub(1),
            SyntaxKind::Token(TokenKind::LBrace) => braces += 1,
            SyntaxKind::Token(TokenKind::RBrace) => braces = braces.saturating_sub(1),
            _ => {}
        }
    }
    let Some(name) = name else {
        return;
    };
    let first = tokens[from].2.start();
    let last = tokens[to - 1].2.end();
    params.push(TypeParam {
        name,
        range: TextRange::new(first, last),
        has_default,
    });
}

#[derive(Debug, Clone)]
pub struct TypeParam {
    name: TokenRef,
    range: TextRange,
    has_default: bool,
}

impl TypeParam {
    pub fn name(&self) -> TokenRef {
        self.name.clone()
    }
    pub fn range(&self) -> TextRange {
        self.range
    }
    /// Whether the parameter spells a top-level `= Default`.
    pub fn has_default(&self) -> bool {
        self.has_default
    }
}

fn container_type_parameters(node: &NodeRef) -> TypeParamList {
    let Some(name) = container_name(node, container_keyword(node.syntax.kind())) else {
        return TypeParamList {
            span: None,
            closed: false,
        };
    };
    type_parameter_list_from(node.elements().after_decorators(), name.range().end(), true)
}

/// The flat header's type-parameter list with the **historical adjacency
/// rule** the occurrence index was built on: the `<` must be the next direct
/// token after the name — or after the keyword when the header has no name
/// (`class<T>`, a class expression) — with trivia still counted as a token.
///
/// [`type_parameters`](ContainerDecl::type_parameters) is the normal view and
/// skips trivia; this compatibility projection exists only for consumers that
/// must reproduce the old flat-token reader exactly. A named header whose
/// name is followed by a comment therefore answers no list here, as the old
/// reader did.
fn header_type_parameters(node: &NodeRef) -> TypeParamList {
    let keyword = container_keyword(node.syntax.kind());
    let span = node.elements().after_decorators();
    let from = match header_name(node, keyword) {
        Some(name) => name.range().end(),
        None => {
            let Some((_, keyword)) = span.tokens().find(|(_, token)| token.text() == keyword)
            else {
                return TypeParamList {
                    span: None,
                    closed: false,
                };
            };
            keyword.range().end()
        }
    };
    type_parameter_list_from(span, from, false)
}

/// The flat header's name: the first identifier after the keyword, excluding
/// the heritage keywords that an unnamed header starts with.
fn header_name(node: &NodeRef, keyword: &str) -> Option<TokenRef> {
    let span = node.elements().after_decorators();
    let mut tokens = span.tokens();
    tokens.find(|(_, token)| token.text() == keyword)?;
    tokens.next().map(|(_, token)| token).filter(|token| {
        token.kind() == SyntaxKind::Token(TokenKind::Ident)
            && !matches!(token.text(), "extends" | "implements")
    })
}

/// A class expression's type-parameter list. Unlike a declaration, a class
/// expression may open the list straight after its keyword
/// (`class<T> extends Base<T> { … }`), so the header reader accepts the
/// anonymous shape as well as the named one.
fn class_expression_type_parameters(node: &NodeRef) -> TypeParamList {
    header_type_parameters(node)
}

/// Read the `<…>` run that starts at the first significant token after
/// `from`. Missing closers expose the partial run, and `closed` records that a
/// consumer must not treat it as a type-parameter group.
fn type_parameter_list_from(
    span: ElementSpan,
    from: TextPosition,
    skip_trivia: bool,
) -> TypeParamList {
    let mut open = None;
    for (index, slot, range) in span.slotted() {
        if range.start() < from {
            continue;
        }
        if !slot.is_token() {
            // The normal view stops at a header node between the name and the
            // next token; the compatibility projection reads the token run
            // the old vector held, which skipped nodes.
            if skip_trivia {
                break;
            }
            continue;
        }
        let kind = span.node.kind_at(slot);
        if kind.is_trivia() {
            if skip_trivia {
                // Whitespace and comments are trivia tokens: skip them instead
                // of letting `class A <T>` (or `class A/*c*/<T>`) lose its list.
                continue;
            }
            break;
        }
        if kind == SyntaxKind::Token(TokenKind::Lt) {
            open = Some(index);
        }
        break;
    }
    let Some(open) = open else {
        return TypeParamList {
            span: None,
            closed: false,
        };
    };
    let mut depth = 0usize;
    for (index, slot, _) in span.slotted().filter(|(index, _, _)| *index >= open) {
        if !slot.is_token() {
            continue;
        }
        match span.node.kind_at(slot) {
            SyntaxKind::Token(TokenKind::Lt) => depth += 1,
            SyntaxKind::Token(TokenKind::Gt) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return TypeParamList {
                        span: Some(span.slice(open, index + 1)),
                        closed: true,
                    };
                }
            }
            SyntaxKind::Token(TokenKind::GtGt) => {
                depth = depth.saturating_sub(2);
                if depth == 0 {
                    return TypeParamList {
                        span: Some(span.slice(open, index + 1)),
                        closed: true,
                    };
                }
            }
            SyntaxKind::Token(TokenKind::GtGtGt) => {
                depth = depth.saturating_sub(3);
                if depth == 0 {
                    return TypeParamList {
                        span: Some(span.slice(open, index + 1)),
                        closed: true,
                    };
                }
            }
            _ => {}
        }
    }
    // Missing closer: expose the visible partial list, never a forged `>`.
    TypeParamList {
        span: Some(span.slice(open, span.len())),
        closed: false,
    }
}

fn container_keyword(kind: SyntaxKind) -> &'static str {
    match kind {
        SyntaxKind::StructDeclaration => "struct",
        SyntaxKind::ClassDeclaration => "class",
        SyntaxKind::ClassExpression => "class",
        SyntaxKind::InterfaceDeclaration => "interface",
        _ => "",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HeritageRelation {
    Extends,
    Implements,
}

impl HeritageRelation {
    /// A stable one-byte tag for an on-disk format. The writer and the reader
    /// share this one enum, so a new relation cannot be encoded by only one
    /// side.
    pub const fn tag(self) -> u8 {
        match self {
            HeritageRelation::Extends => 1,
            HeritageRelation::Implements => 2,
        }
    }

    /// The relation a [`tag`](Self::tag) names, or `None` for a byte this
    /// schema does not define.
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(HeritageRelation::Extends),
            2 => Some(HeritageRelation::Implements),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HeritageEntry {
    relation: HeritageRelation,
    span: ElementSpan,
    name: Option<TokenRef>,
    plain: bool,
}

impl HeritageEntry {
    pub fn relation(&self) -> HeritageRelation {
        self.relation
    }
    pub fn range(&self) -> TextRange {
        self.span.range()
    }
    /// The leading identifier of the clause entry (`Base` in
    /// `Base<string>`), even when the entry is not a plain base.
    pub fn name(&self) -> Option<TokenRef> {
        self.name.clone()
    }
    /// Whether the entry names a plain base: an unqualified identifier, with
    /// or without type arguments. `A.B`, `(Base)` and `mixin(Base)` are not
    /// plain, so a resolver that only follows plain bases fails closed rather
    /// than following the wrong head identifier.
    pub fn is_plain(&self) -> bool {
        self.plain
    }
    /// The entry's spelling, whitespace-normalised the way the project
    /// surface's heritage rows have always stored it.
    ///
    /// A whitespace run becomes one space and the source spelling of the
    /// tokens is otherwise kept, so `Base <string>` stays `Base <string>` and
    /// `Base<A, B>` becomes `Base<A , B>` — the row format's existing spelling,
    /// frozen so the persistent index does not answer a new `target` for an
    /// unchanged file. Whitespace runs collapse; comment text inside the entry
    /// span stays in the spelling.
    pub fn target_text(&self) -> String {
        heritage_target_text(&self.span.text())
    }
    /// The leading name of [`target_text`](Self::target_text): the part before
    /// the first `<` or `.` (`Base` in `Base<string>`, `ns` in `ns.Base`), and
    /// the whole spelling for a recovered entry (`(Base)`, `mixin(Base)`).
    ///
    /// This is the project surface's row key. It differs from
    /// [`name`](Self::name) only where the entry is not a plain base: `name`
    /// answers the first identifier token, while the row keeps the spelling it
    /// has always published.
    pub fn target_name(&self) -> String {
        heritage_target_name(&self.target_text())
    }

    /// The `<…>` type-argument groups written in this entry's target, at
    /// parenthesis depth 0. A recovered or unclosed group answers nothing, so
    /// a caller never treats a partial `<T` as a type-argument span.
    pub fn type_argument_ranges(&self) -> Vec<TextRange> {
        let tokens: Vec<(SyntaxKind, TextRange)> = self
            .span
            .slotted()
            .filter(|(_, slot, _)| slot.is_token())
            .map(|(_, slot, range)| (self.span.node.kind_at(slot), range))
            .collect();
        let mut ranges = Vec::new();
        let mut parens = 0i32;
        let mut index = 0usize;
        while index < tokens.len() {
            match tokens[index].0 {
                SyntaxKind::Token(TokenKind::LParen) => parens += 1,
                SyntaxKind::Token(TokenKind::RParen) => parens -= 1,
                SyntaxKind::Token(TokenKind::Lt) if parens == 0 => {
                    if let Some(close) = angle_close(&tokens, index) {
                        ranges.push(TextRange::new(
                            tokens[index].1.start(),
                            tokens[close].1.end(),
                        ));
                        index = close;
                    }
                }
                _ => {}
            }
            index += 1;
        }
        ranges
    }
}

/// The index of the token closing the `<` at `open`, tracking nested angle
/// brackets (the lexer emits `>>`/`>>>` as single tokens).
fn angle_close(tokens: &[(SyntaxKind, TextRange)], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (index, (kind, _)) in tokens.iter().enumerate().skip(open) {
        match kind {
            SyntaxKind::Token(TokenKind::Lt) => depth += 1,
            SyntaxKind::Token(TokenKind::Gt) => depth -= 1,
            SyntaxKind::Token(TokenKind::GtGt) => depth -= 2,
            SyntaxKind::Token(TokenKind::GtGtGt) => depth -= 3,
            _ => {}
        }
        if depth <= 0 {
            return (index > open).then_some(index);
        }
    }
    None
}

/// The name a published heritage row keys on: the leading `<`/`.` segment.
fn heritage_target_name(target: &str) -> String {
    target
        .split(['<', '.'])
        .next()
        .unwrap_or(target)
        .trim()
        .to_owned()
}

/// The published row spelling of one heritage entry.
///
/// This is a normaliser over the entry's own span, not a clause reader: which
/// tokens are an entry, and its relation, are decided by
/// [`container_heritage`]. The comma rule is the row format's existing one: a
/// comma inside a generic argument list is written with a space before it.
fn heritage_target_text(raw: &str) -> String {
    let mut entry = String::new();
    let mut word = String::new();
    for character in raw.chars() {
        if character == ',' {
            flush_target_word(&mut word, &mut entry);
            if !entry.is_empty() {
                entry.push(' ');
            }
            entry.push(',');
        } else if character.is_whitespace() {
            flush_target_word(&mut word, &mut entry);
        } else {
            word.push(character);
        }
    }
    flush_target_word(&mut word, &mut entry);
    entry
}

fn flush_target_word(word: &mut String, entry: &mut String) {
    if word.is_empty() {
        return;
    }
    if !entry.is_empty() {
        entry.push(' ');
    }
    entry.push_str(word);
    word.clear();
}

fn container_heritage(node: &NodeRef) -> Vec<HeritageEntry> {
    let span = node.elements().after_decorators();
    // A bodyless declaration (`class A extends B`, the ordinary shape while
    // typing) still spells its heritage: the header runs to the node end.
    let body_open = match body_bounds(&span) {
        Some((open, _)) => open,
        None => span.len(),
    };
    let mut header = Vec::new();
    for (index, slot, range) in span.slotted() {
        if index >= body_open {
            break;
        }
        if !slot.is_token() || span.node.kind_at(slot).is_trivia() {
            continue;
        }
        header.push((
            index,
            span.node.kind_at(slot),
            range,
            span.node.token_at(slot).text(),
        ));
    }
    let mut entries = Vec::new();
    let mut relation = None;
    let mut from = 0usize;
    let mut angles = 0usize;
    let mut parens = 0usize;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    let mut index = 0usize;
    while index < header.len() {
        let (_, kind, _, text) = header[index];
        let at_top = angles == 0 && parens == 0 && brackets == 0 && braces == 0;
        let clause = at_top
            && kind == SyntaxKind::Token(TokenKind::Ident)
            && matches!(text, "extends" | "implements");
        if clause {
            if let Some(previous) = relation {
                push_heritage(&mut entries, &span, &header, previous, from, index);
            }
            relation = Some(if text == "extends" {
                HeritageRelation::Extends
            } else {
                HeritageRelation::Implements
            });
            index += 1;
            from = index;
            continue;
        }
        if at_top
            && kind == SyntaxKind::Token(TokenKind::Comma)
            && let Some(relation) = relation
        {
            push_heritage(&mut entries, &span, &header, relation, from, index);
            index += 1;
            from = index;
            continue;
        }
        match kind {
            SyntaxKind::Token(TokenKind::Lt) => angles += 1,
            SyntaxKind::Token(TokenKind::Gt) => angles = angles.saturating_sub(1),
            SyntaxKind::Token(TokenKind::GtGt) => angles = angles.saturating_sub(2),
            SyntaxKind::Token(TokenKind::GtGtGt) => angles = angles.saturating_sub(3),
            SyntaxKind::Token(TokenKind::LParen) => parens += 1,
            SyntaxKind::Token(TokenKind::RParen) => parens = parens.saturating_sub(1),
            SyntaxKind::Token(TokenKind::LBracket) => brackets += 1,
            SyntaxKind::Token(TokenKind::RBracket) => brackets = brackets.saturating_sub(1),
            SyntaxKind::Token(TokenKind::LBrace) => braces += 1,
            SyntaxKind::Token(TokenKind::RBrace) => braces = braces.saturating_sub(1),
            _ => {}
        }
        index += 1;
    }
    if let Some(relation) = relation {
        push_heritage(&mut entries, &span, &header, relation, from, header.len());
    }
    entries
}

fn push_heritage(
    entries: &mut Vec<HeritageEntry>,
    span: &ElementSpan,
    header: &[(usize, SyntaxKind, TextRange, &str)],
    relation: HeritageRelation,
    from: usize,
    to: usize,
) {
    if from >= to {
        // A clause keyword with no target (`class A extends {}`): expose an
        // empty entry so a resolver fails closed instead of reading the shape
        // as "no heritage at all".
        entries.push(HeritageEntry {
            relation,
            span: span.slice(span.len(), span.len()),
            name: None,
            plain: false,
        });
        return;
    }
    let first = header[from];
    let name = header[from..to]
        .iter()
        .find(|(_, kind, _, _)| *kind == SyntaxKind::Token(TokenKind::Ident))
        .map(|(index, _, range, _)| TokenRef {
            node: span.node.clone(),
            slot: span.slots()[*index],
            range: *range,
        });
    let plain = first.1 == SyntaxKind::Token(TokenKind::Ident)
        && (from + 1 >= to
            || matches!(
                header[from + 1].1,
                SyntaxKind::Token(TokenKind::LBrace) | SyntaxKind::Token(TokenKind::Lt)
            ));
    entries.push(HeritageEntry {
        relation,
        span: span.slice(first.0, header[to - 1].0 + 1),
        name,
        plain,
    });
}

#[derive(Debug, Clone)]
pub struct FieldDecl {
    node: NodeRef,
}

impl FieldDecl {
    /// A class/struct field and an interface property signature are one
    /// family: both declare a named value slot and carry a `TypeAnnotation`
    /// child when annotated.
    pub fn cast(node: NodeRef) -> Option<Self> {
        matches!(
            node.syntax.kind(),
            SyntaxKind::FieldDeclaration | SyntaxKind::TypePropertySignature
        )
        .then_some(Self { node })
    }
    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }
    pub fn range(&self) -> TextRange {
        self.node.range()
    }
    pub fn decorators(&self) -> impl Iterator<Item = Decorator> + '_ {
        self.node.elements().decorators()
    }
}

#[derive(Debug, Clone)]
pub struct MethodDecl {
    node: NodeRef,
}

impl MethodDecl {
    /// A class/struct method, an interface method signature and an interface
    /// accessor signature share the callable head shape.
    pub fn cast(node: NodeRef) -> Option<Self> {
        matches!(
            node.syntax.kind(),
            SyntaxKind::FunctionDeclaration
                | SyntaxKind::TypeMethodSignature
                | SyntaxKind::TypeAccessorSignature
        )
        .then_some(Self { node })
    }
    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }
    pub fn range(&self) -> TextRange {
        self.node.range()
    }
    pub fn decorators(&self) -> impl Iterator<Item = Decorator> + '_ {
        self.node.elements().decorators()
    }
    /// Whether this callable declares a constructor (`constructor(…)`) rather
    /// than a method of that name in a type body.
    pub fn is_constructor(&self) -> bool {
        self.node.syntax.kind() == SyntaxKind::FunctionDeclaration
            && self.name().is_some_and(|name| name.text() == "constructor")
    }

    /// A member-position call (`(…)`) or construct (`new (…)`) signature: the
    /// parser gives both the unnamed `FunctionDeclaration` wrapper every
    /// member uses, so the shape is read from the head tokens.
    pub fn signature_kind(&self) -> Option<MemberKind> {
        // A computed member name (`[key]() {}`) is a node child: the first
        // token after it is the parameter list, which must not read as an
        // anonymous call signature.
        if self
            .node
            .children()
            .any(|child| child.syntax().kind() == SyntaxKind::ComputedPropertyName)
        {
            return None;
        }
        let span = self.node.elements().after_decorators();
        let mut tokens = span.tokens();
        let (_, first) = tokens.next()?;
        let callable_head = tokens.next().is_some_and(|(_, token)| {
            matches!(
                token.kind(),
                SyntaxKind::Token(TokenKind::LParen | TokenKind::Lt)
            )
        });
        // A call signature has no name; a construct signature is the reserved
        // `new` form the parser routes away from `starts_method` and gives no
        // body. A method actually named `new` has a body and stays a method.
        let construct = first.kind() == SyntaxKind::Token(TokenKind::Ident)
            && first.text() == "new"
            && callable_head
            && self.body().is_none();
        if construct {
            return Some(MemberKind::ConstructSignature);
        }
        if self.name().is_some() {
            return None;
        }
        matches!(
            first.kind(),
            SyntaxKind::Token(TokenKind::LParen | TokenKind::Lt)
        )
        .then_some(MemberKind::CallSignature)
    }
}

/// An interface index signature (`[key: string]: number`).
#[derive(Debug, Clone)]
pub struct IndexSignatureDecl {
    node: NodeRef,
}

impl IndexSignatureDecl {
    pub fn cast(node: NodeRef) -> Option<Self> {
        let index = node.syntax.kind() == SyntaxKind::TypeIndexSignature
            || (node.syntax.kind() == SyntaxKind::FieldDeclaration
                && node
                    .elements()
                    .tokens()
                    .any(|(_, token)| token.kind() == SyntaxKind::Token(TokenKind::LBracket)));
        index.then_some(Self { node })
    }
    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }
    pub fn range(&self) -> TextRange {
        self.node.range()
    }
    pub fn name(&self) -> Option<TokenRef> {
        self.node
            .elements()
            .tokens()
            .map(|(_, token)| token)
            .skip_while(|token| token.kind() != SyntaxKind::Token(TokenKind::LBracket))
            .nth(1)
            .filter(|token| token.kind() == SyntaxKind::Token(TokenKind::Ident))
    }
    /// Whether the member spells `readonly` as a **modifier** before its `[`
    /// key.
    ///
    /// Only the first two significant tokens decide: `readonly [k: string]` is
    /// a modifier, while `[readonly: string]` declares a key *named*
    /// `readonly`. A modifier written before `readonly` (`public readonly [k]`)
    /// keeps the historical conservative answer: the first token is not
    /// `readonly`, so the modifier is not recognised. The analysis reader this
    /// view replaced used exactly this two-token rule, and the lowering keeps
    /// its answers on valid and recovered shapes.
    pub fn is_readonly(&self) -> bool {
        let span = self.node.elements();
        let mut tokens = span.tokens().map(|(_, token)| token);
        let Some(first) = tokens.next() else {
            return false;
        };
        if first.kind() != SyntaxKind::Token(TokenKind::Ident) || first.text() != "readonly" {
            return false;
        }
        tokens.next().is_some_and(|token| {
            matches!(
                token.kind(),
                SyntaxKind::Token(
                    TokenKind::Ident | TokenKind::String | TokenKind::Number | TokenKind::LBracket
                )
            )
        })
    }
    /// The member-position field wrapper, when this signature is a class or
    /// interface member rather than a type-literal signature.
    pub fn field(&self) -> Option<FieldDecl> {
        FieldDecl::cast(self.node.clone())
    }
    /// The key type and the value type annotations, in source order.
    pub fn type_annotations(&self) -> impl Iterator<Item = NodeRef> + '_ {
        self.node
            .children()
            .filter(|node| TypeAnnotation::can_cast(node.syntax.kind()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberKind {
    Field,
    Method,
    Constructor,
    GetAccessor,
    SetAccessor,
    IndexSignature,
    CallSignature,
    ConstructSignature,
    Other,
}

#[derive(Debug, Clone)]
pub enum Member {
    Field(FieldDecl),
    Method(MethodDecl),
    Constructor(MethodDecl),
    Accessor(AccessorDecl),
    IndexSignature(IndexSignatureDecl),
    CallSignature(NodeRef),
    ConstructSignature(NodeRef),
    Other(NodeRef),
}
impl Member {
    fn cast(node: NodeRef) -> Self {
        if let Some(signature) = IndexSignatureDecl::cast(node.clone()) {
            return Self::IndexSignature(signature);
        }
        if let Some(field) = FieldDecl::cast(node.clone()) {
            return Self::Field(field);
        }
        if let Some(method) = MethodDecl::cast(node.clone()) {
            if method.is_constructor() {
                return Self::Constructor(method);
            }
            if let Some(kind) = method.signature_kind() {
                return match kind {
                    MemberKind::CallSignature => Self::CallSignature(method.node()),
                    MemberKind::ConstructSignature => Self::ConstructSignature(method.node()),
                    _ => unreachable!("signature_kind only names signature members"),
                };
            }
            return match AccessorDecl::cast(node) {
                Some(accessor) => Self::Accessor(accessor),
                None => Self::Method(method),
            };
        }
        match node.syntax.kind() {
            SyntaxKind::TypeCallSignature => Self::CallSignature(node),
            SyntaxKind::TypeConstructSignature => Self::ConstructSignature(node),
            // Preserve errors and unsupported declaration members for
            // recovery consumers.
            _ => Self::Other(node),
        }
    }
    pub fn node(&self) -> NodeRef {
        match self {
            Self::Field(v) => v.node(),
            Self::Method(v) | Self::Constructor(v) => v.node(),
            Self::Accessor(v) => v.method.node(),
            Self::IndexSignature(v) => v.node(),
            Self::CallSignature(v) | Self::ConstructSignature(v) | Self::Other(v) => v.clone(),
        }
    }
    pub fn kind(&self) -> MemberKind {
        match self {
            Self::Field(_) => MemberKind::Field,
            Self::Method(_) => MemberKind::Method,
            Self::Constructor(_) => MemberKind::Constructor,
            Self::Accessor(accessor) => match accessor.kind() {
                AccessorKind::Get => MemberKind::GetAccessor,
                AccessorKind::Set => MemberKind::SetAccessor,
            },
            Self::IndexSignature(_) => MemberKind::IndexSignature,
            Self::CallSignature(_) => MemberKind::CallSignature,
            Self::ConstructSignature(_) => MemberKind::ConstructSignature,
            Self::Other(_) => MemberKind::Other,
        }
    }
}

impl FieldDecl {
    /// Literal spellings retain their quotes; computed/index names return None.
    pub fn name(&self) -> Option<TokenRef> {
        member_name(&self.node.elements(), false)
    }
    pub fn type_annotation(&self) -> Option<NodeRef> {
        self.node
            .children()
            .find(|n| TypeAnnotation::can_cast(n.syntax.kind()))
    }
    pub fn initializer(&self) -> Option<NodeRef> {
        let span = self.node.elements();
        let (eq, _) = span
            .tokens()
            .find(|(_, t)| t.kind() == SyntaxKind::Token(TokenKind::Eq))?;
        span.slice(eq + 1, span.len()).nodes().next()
    }
}

impl MethodDecl {
    pub fn name(&self) -> Option<TokenRef> {
        member_name(&self.node.elements(), true)
    }
    pub fn parameters(&self) -> Option<ParamList> {
        self.node
            .elements()
            .after_decorators()
            .group(TokenKind::LParen, TokenKind::RParen)
            .map(|(_, _, span)| ParamList { span })
    }
    pub fn return_type(&self) -> Option<NodeRef> {
        let span = self.node.elements().after_decorators();
        let (_, end, _) = span.group(TokenKind::LParen, TokenKind::RParen)?;
        span.slice(end, span.len())
            .nodes()
            .find(|n| TypeAnnotation::can_cast(n.syntax.kind()))
    }
    /// The **payload** of the signature's return annotation (`(): void` →
    /// `void`), the node a type lowering reads.
    ///
    /// One annotation, one reader: this projects [`return_type`](Self::return_type)
    /// through the same payload function [`MemberHead::type_annotation`] uses,
    /// so the return type and a member annotation cannot disagree about which
    /// node a lowered type came from.
    pub fn signature_return_type(&self) -> Option<NodeRef> {
        self.return_type()
            .and_then(|annotation| annotation_payload_of(&annotation))
    }
    pub fn body(&self) -> Option<ElementSpan> {
        let span = self.node.elements().after_decorators();
        let (_, end, _) = span.group(TokenKind::LParen, TokenKind::RParen)?;
        span.slice(end, span.len())
            .group(TokenKind::LBrace, TokenKind::RBrace)
            .map(|(_, _, body)| body)
    }
    /// Whether the callable declares a brace body **after its parameter list**.
    ///
    /// This is the overload split's implementation marker: a bodyless
    /// declaration is a signature and a bodied one is the implementation. The
    /// parser flattens a body's statements beside the braces (there is no body
    /// node), so the direct `{` token is also the only evidence an **empty**
    /// body leaves.
    ///
    /// Only the slots after the parameter list's `)` are read. Parameter
    /// **decorators** stay flat tokens of the callable node, so a `{` inside a
    /// decorator argument (`m(@Dec({ x: 1 }) value: number): void;`) is not a
    /// body brace; before this rule it was counted and a bodyless signature
    /// read as an implementation. A return-type annotation is a node child, so
    /// its type-literal braces are never direct tokens of the callable either.
    /// A declaration with no closed parameter list answers `false`: with no
    /// body slot to read, the fail-closed direction keeps it a signature.
    /// [`body`](Self::body) answers the matched span instead and needs a closed
    /// brace group, so a truncated body keeps its marker here.
    pub fn has_brace_body(&self) -> bool {
        let span = self.node.elements().after_decorators();
        let Some((_, end, _)) = span.group(TokenKind::LParen, TokenKind::RParen) else {
            return false;
        };
        span.slice(end, span.len())
            .tokens()
            .any(|(_, token)| token.kind() == SyntaxKind::Token(TokenKind::LBrace))
    }
}

fn member_name(span: &ElementSpan, callable: bool) -> Option<TokenRef> {
    let span = span.after_decorators();
    let mut candidate = None;
    for (_, slot, range) in span.slotted() {
        let kind = span.node.kind_at(slot);
        if slot.is_node() {
            match kind {
                SyntaxKind::ComputedPropertyName => return None,
                SyntaxKind::TypeParameterList => continue,
                _ => break,
            }
        }
        if kind.is_trivia() {
            continue;
        }
        match kind {
            SyntaxKind::Token(
                TokenKind::Ident | TokenKind::PrivateIdent | TokenKind::String | TokenKind::Number,
            ) => {
                candidate = Some(TokenRef {
                    node: span.node.clone(),
                    slot,
                    range,
                })
            }
            SyntaxKind::Token(TokenKind::LParen) if callable => break,
            _ => break,
        }
    }
    candidate
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessorKind {
    Get,
    Set,
}
#[derive(Debug, Clone)]
pub struct AccessorDecl {
    method: MethodDecl,
    kind: AccessorKind,
}
impl AccessorDecl {
    pub fn cast(node: NodeRef) -> Option<Self> {
        let method = MethodDecl::cast(node.clone())?;
        let span = node.elements().after_decorators();
        let name = method.name()?;
        let keyword = span
            .tokens()
            .map(|(_, t)| t)
            .filter(|t| t.range().end() <= name.range().start())
            .last()?;
        let kind = match keyword.text() {
            "get" => AccessorKind::Get,
            "set" => AccessorKind::Set,
            _ => return None,
        };
        Some(Self { method, kind })
    }
    pub const fn kind(&self) -> AccessorKind {
        self.kind
    }
    pub fn method(&self) -> MethodDecl {
        self.method.clone()
    }
    pub fn name(&self) -> Option<TokenRef> {
        self.method.name()
    }
}

/// What a member declaration is, for every analysis-side rule that must tell
/// members apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemberRole {
    /// A property/field signature: one value slot per name.
    Property,
    /// A callable member: a method, or a `get`/`set` accessor.
    Callable,
}

/// The role of a CST member node, or `None` when the node is not a named
/// member the duplicate/merge rules reason about (index/call/construct
/// signatures, a member the parser could not attribute).
pub fn member_role_of_kind(kind: SyntaxKind) -> Option<MemberRole> {
    match kind {
        SyntaxKind::FieldDeclaration | SyntaxKind::TypePropertySignature => {
            Some(MemberRole::Property)
        }
        SyntaxKind::FunctionDeclaration
        | SyntaxKind::TypeMethodSignature
        | SyntaxKind::TypeAccessorSignature => Some(MemberRole::Callable),
        _ => None,
    }
}

/// The **type node** of a node's `TypeAnnotation` child: the annotation's
/// first node child (`v: T` → `T`), which is the payload every consumer
/// measures and lowers.
///
/// The first annotation child wins, and a node with no annotation child
/// answers `None`; the annotation node itself is never returned. This is the
/// one reading behind [`MemberHead::type_annotation`], so a member head and the
/// body lowering's annotation read cannot disagree about which node a member's
/// annotation range came from.
pub fn annotation_payload(node: &NodeRef) -> Option<NodeRef> {
    let annotation = node
        .elements()
        .nodes()
        .find(|child| child.syntax().kind() == SyntaxKind::TypeAnnotation)?;
    annotation_payload_of(&annotation)
}

/// The first node child of an annotation node — its payload.
///
/// The two-step form of [`annotation_payload`]: the caller already holds the
/// `TypeAnnotation` slot ([`MemberHead::cast`], [`MethodDecl::return_type`]), so
/// the payload is read from it directly instead of searching the owning node
/// again. One function answers both entry points, so a member head, a
/// signature's return type and the body lowering cannot disagree about which
/// node a lowered type came from.
pub fn annotation_payload_of(annotation: &NodeRef) -> Option<NodeRef> {
    annotation.elements().nodes().next()
}

/// One parsed member head: its name value and written spelling, its name span,
/// its role, its optional marker and the payload of its annotation.
///
/// This is the typed view behind the analysis member summaries
/// (`analysis::type_body::read_member` and the duplicate-member rules). The
/// head peels the parser's own member-modifier words
/// ([`crate::member_head::is_member_modifier`]) only while a member head can
/// still follow ([`crate::member_head::starts_member_head`]), exactly the
/// lookahead the parser used to build the CST, so `readonly: number` and
/// `readonly id: number` keep their documented answers without a second
/// token table.
#[derive(Debug, Clone)]
pub struct MemberHead {
    node: NodeRef,
    role: MemberRole,
    name: TokenRef,
    name_value: String,
    name_text: String,
    optional: bool,
    type_range: Option<TextRange>,
    type_annotation: Option<NodeRef>,
}

impl MemberHead {
    pub fn cast(node: NodeRef) -> Option<Self> {
        let role = member_role_of_kind(node.syntax.kind())?;
        let span = node.elements();
        let mut pieces: Vec<HeadPiece<'_>> = Vec::new();
        let mut annotation: Option<NodeRef> = None;
        let mut annotation_range = None;
        let mut has_annotation = false;
        for (_, slot, range) in span.slotted() {
            if slot.is_token() {
                let kind = span.node.kind_at(slot);
                if !kind.is_trivia() {
                    pieces.push(HeadPiece::Token(
                        kind,
                        span.node.token_at(slot).text(),
                        range,
                        slot,
                    ));
                }
                continue;
            }
            let kind = span.node.kind_at(slot);
            if !has_annotation && kind == SyntaxKind::TypeAnnotation {
                has_annotation = true;
                let annotation_node = NodeRef {
                    syntax: span.node.node_at(slot),
                    start: range.start(),
                };
                if let Some(payload) = annotation_payload_of(&annotation_node) {
                    annotation_range = Some(payload.range());
                    annotation = Some(payload);
                }
            }
            pieces.push(HeadPiece::Node(kind));
        }

        // A leading modifier keyword is only a modifier while a member head can
        // still follow it: the parser's own lookahead over the same word list.
        let mut index = 0;
        while let Some(HeadPiece::Token(_, text, _, _)) = pieces.get(index) {
            if is_member_modifier(text)
                && pieces
                    .get(index + 1)
                    .and_then(HeadPiece::token_kind)
                    .is_some_and(starts_member_head)
            {
                index += 1;
            } else {
                break;
            }
        }
        // Accessor head: `get name(` / `set name(`. A property named `get`
        // (`get: number`) is not an accessor.
        if let Some(HeadPiece::Token(SyntaxKind::Token(TokenKind::Ident), text, _, _)) =
            pieces.get(index)
            && matches!(*text, "get" | "set")
            && pieces.get(index + 1).is_some_and(HeadPiece::is_name)
            && pieces
                .get(index + 2)
                .is_some_and(|piece| piece.is_token(TokenKind::LParen))
        {
            index += 1;
        }
        let Some(HeadPiece::Token(kind, text, name_range, name_slot)) = pieces.get(index) else {
            return None;
        };
        let (name_value, name_text) = member_name_value(*kind, text)?;
        let name = TokenRef {
            node: span.node.clone(),
            slot: *name_slot,
            range: *name_range,
        };
        let mut cursor = index + 1;
        let mut optional = false;
        if pieces
            .get(cursor)
            .is_some_and(HeadPiece::is_optional_marker)
        {
            optional = pieces[cursor].is_token(TokenKind::Question);
            cursor += 1;
        }
        match (role, pieces.get(cursor)) {
            // A property's head is its `TypeAnnotation` child. A member whose
            // annotation is missing or unrecoverable is not modelled: its type
            // is unknown, so neither grouping nor a type comparison could be
            // decided safely.
            (MemberRole::Property, Some(HeadPiece::Node(SyntaxKind::TypeAnnotation)))
                if has_annotation =>
            {
                Some(MemberHead {
                    node,
                    role,
                    name,
                    name_value,
                    name_text,
                    optional,
                    type_range: Some(annotation_range?),
                    type_annotation: annotation,
                })
            }
            // A callable head is a parameter list or a type-parameter list;
            // `new (): T` is a construct signature, not a member.
            (MemberRole::Callable, Some(piece)) if piece.is_callable_head() => (*text != "new")
                .then_some(MemberHead {
                    node,
                    role,
                    name,
                    name_value,
                    name_text,
                    optional,
                    type_range: None,
                    type_annotation: None,
                }),
            _ => None,
        }
    }

    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }
    pub const fn role(&self) -> MemberRole {
        self.role
    }
    /// The property name **value**: `'q'`, `"q"` and `q` name one property.
    pub fn name_value(&self) -> &str {
        &self.name_value
    }
    /// The name **as written**: a string-literal name keeps its quotes.
    pub fn name_text(&self) -> &str {
        &self.name_text
    }
    pub fn name_range(&self) -> TextRange {
        self.name.range()
    }
    pub fn name_token(&self) -> TokenRef {
        self.name.clone()
    }
    pub fn optional(&self) -> bool {
        self.optional
    }
    /// Byte range of the annotation's type payload (without the `:`).
    pub fn type_range(&self) -> Option<TextRange> {
        self.type_range
    }
    /// The **type node** of the member's annotation (`v: T` → `T`).
    pub fn type_annotation(&self) -> Option<NodeRef> {
        self.type_annotation.clone()
    }
}

/// A declaration body whose members are member heads: a class, struct or
/// interface declaration, a class expression, or a type literal.
///
/// The parser keeps such a body's members as **direct child nodes** of the
/// declaration (the braces are tokens, not a wrapper node), so
/// [`members`](Self::members) is the node's own child nodes that the
/// member-head table accepts, in source order. Heritage type references,
/// type-parameter lists and recovered nodes are not member heads and are
/// skipped by the same table the analysis reader projects.
#[derive(Debug, Clone)]
pub struct MemberBody {
    node: NodeRef,
}

impl MemberBody {
    pub fn cast(node: NodeRef) -> Option<Self> {
        matches!(
            node.syntax().kind(),
            SyntaxKind::ClassDeclaration
                | SyntaxKind::ClassExpression
                | SyntaxKind::StructDeclaration
                | SyntaxKind::InterfaceDeclaration
                | SyntaxKind::TypeLiteral
        )
        .then_some(Self { node })
    }

    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    /// Every direct child node of this body, classified by the one member table
    /// ([`Member`]) — index, call and construct signatures included, which
    /// [`members`](Self::members) cannot name as heads.
    ///
    /// This is the body's member **truth** for a type literal, whose direct
    /// children are exactly its members. A class/struct/interface declaration's
    /// direct children also include non-member nodes (a type-parameter list, a
    /// heritage reference, a recovered node); the same table classifies those
    /// as [`MemberKind::Other`], so a caller that needs named members projects
    /// the kinds or heads it accepts instead of assuming every item is a member.
    ///
    /// [`members`](Self::members) projects this same sequence and drops
    /// everything that is not a named head, so the two cannot disagree about
    /// which nodes are member heads or about their order.
    pub fn member_declarations(&self) -> impl Iterator<Item = Member> + '_ {
        let nodes: Vec<NodeRef> = self.node.elements().nodes().collect();
        nodes.into_iter().map(Member::cast)
    }

    /// The member heads this body carries, in source order.
    ///
    /// Each member from [`member_declarations`](Self::member_declarations) is
    /// cast by the member-head table; a member that is not a named head — an
    /// index/call/construct signature, a recovered node — is skipped.
    pub fn members(&self) -> impl Iterator<Item = MemberHead> + '_ {
        self.member_declarations()
            .filter_map(|member| MemberHead::cast(member.node()))
    }
}

enum HeadPiece<'a> {
    Token(SyntaxKind, &'a str, TextRange, GreenChild),
    Node(SyntaxKind),
}

impl HeadPiece<'_> {
    fn is_name(&self) -> bool {
        matches!(self, HeadPiece::Token(kind, _, _, _) if is_member_name_kind(*kind))
    }
    fn token_kind(&self) -> Option<TokenKind> {
        match self {
            HeadPiece::Token(SyntaxKind::Token(kind), _, _, _) => Some(*kind),
            _ => None,
        }
    }
    fn is_token(&self, expected: TokenKind) -> bool {
        matches!(self, HeadPiece::Token(kind, _, _, _) if *kind == SyntaxKind::Token(expected))
    }
    fn is_optional_marker(&self) -> bool {
        self.is_token(TokenKind::Question) || self.is_token(TokenKind::Exclamation)
    }
    fn is_callable_head(&self) -> bool {
        match self {
            HeadPiece::Token(kind, _, _, _) => {
                matches!(*kind, SyntaxKind::Token(TokenKind::LParen | TokenKind::Lt))
            }
            HeadPiece::Node(SyntaxKind::TypeParameterList) => true,
            HeadPiece::Node(_) => false,
        }
    }
}

fn is_member_name_kind(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::Token(TokenKind::Ident | TokenKind::Number | TokenKind::String)
    )
}

/// The statically known name of a member, as `(value, written form)`.
fn member_name_value(kind: SyntaxKind, text: &str) -> Option<(String, String)> {
    match kind {
        SyntaxKind::Token(TokenKind::Ident | TokenKind::Number) => {
            Some((text.to_string(), text.to_string()))
        }
        SyntaxKind::Token(TokenKind::String) => {
            let bytes = text.as_bytes();
            let quote = *bytes.first()?;
            if bytes.len() < 2 || *bytes.last()? != quote || !matches!(quote, b'\'' | b'"') {
                return None;
            }
            let inner = &text[1..text.len() - 1];
            (!inner.contains('\\')).then(|| (inner.to_string(), text.to_string()))
        }
        _ => None,
    }
}

/// A **callable** node: a function declaration or member-position method, a
/// function expression, or an arrow function.
///
/// One view for the three node kinds the parser gives a parameter list, so a
/// consumer that needs a callable's signature does not branch on which syntax
/// form wrote it. Member-position methods and constructors are
/// `FunctionDeclaration` nodes as well, so a class body's callables and a
/// module's functions come through the same projection.
///
/// The view exposes the *signature* only. A callable's name, body and
/// decorators keep their existing owners ([`FunctionDecl`], [`MethodDecl`],
/// [`ContainerDecl`]); this type exists because the binder's scope tree needs
/// the parameter list of every callable — declaration, method, or expression
/// — without reading the compatibility outline.
#[derive(Debug, Clone)]
pub struct Callable {
    node: NodeRef,
}

impl Callable {
    /// The positioned cast: `node`'s start is the callable's start in its file.
    pub fn at(node: NodeRef) -> Option<Self> {
        matches!(
            node.syntax().kind(),
            SyntaxKind::FunctionDeclaration
                | SyntaxKind::FunctionExpression
                | SyntaxKind::ArrowFunctionExpression
        )
        .then_some(Self { node })
    }

    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    pub fn kind(&self) -> SyntaxKind {
        self.node.syntax().kind()
    }

    /// Whether the callable is written in expression position (a function
    /// expression or an arrow), i.e. whether it declares no name of its own in
    /// the enclosing scope.
    pub fn is_expression(&self) -> bool {
        matches!(
            self.kind(),
            SyntaxKind::FunctionExpression | SyntaxKind::ArrowFunctionExpression
        )
    }

    /// The declared parameter list, read through the same [`ParamList`] a
    /// method declaration's signature uses.
    ///
    /// A list whose closer the source never wrote still answers the slots the
    /// parser projected: the group is exposed from the opening paren to the
    /// callable's end, exactly as [`ElementSpan::group`] does for every other
    /// recovered group, so a binder that binds `function f(a` keeps binding
    /// `a`.
    ///
    /// A generic **arrow** is the one callable whose type-parameter list is
    /// **flat tokens** rather than a `TypeParameterList` node (the parser's
    /// `parse_arrow_type_parameters` only aborts at a `(` in the outermost
    /// angle level), and that prefix may itself contain a parenthesised
    /// function type (`<T extends (x: number) => void>`). The parameter list is
    /// therefore read after the balanced `<…>` prefix, never from the first
    /// `(` of the callable. An unclosed prefix answers no list: the parser has
    /// no signature there either, and a group found inside the type would bind
    /// the wrong slots.
    pub fn parameters(&self) -> Option<ParamList> {
        let span = self.node.elements().after_decorators();
        let span = if self.kind() == SyntaxKind::ArrowFunctionExpression {
            after_arrow_type_parameters(span)
        } else {
            span
        };
        span.group(TokenKind::LParen, TokenKind::RParen)
            .map(|(_, _, span)| ParamList { span })
    }

    /// The callable's declared type parameters, in source order.
    ///
    /// The parser writes a callable's list as one `TypeParameterList` direct
    /// child whose `TypeParameter` children hold the names (a class/struct
    /// header keeps its list as flat tokens instead — that is
    /// [`TypeParamList`]'s subject). An arrow's `<T,>` prefix is flat too and
    /// the outline records it as no declaration, so this answers the same
    /// empty list.
    pub fn type_parameters(&self) -> Vec<TypeParameterDecl> {
        let Some(list) = self
            .node
            .children()
            .find(|child| child.syntax().kind() == SyntaxKind::TypeParameterList)
        else {
            return Vec::new();
        };
        list.children()
            .filter(|child| child.syntax().kind() == SyntaxKind::TypeParameter)
            .filter_map(TypeParameterDecl::at)
            .collect()
    }
}

/// The span after an arrow's flat `<…>` type-parameter prefix.
///
/// `span` is the callable's own element span. When its first significant token
/// is not `<`, the arrow wrote no type parameters and the span is returned
/// unchanged. Otherwise the walk tracks the lexer's angle closers (`>`, `>>`,
/// `>>>`) over the flat tokens — a well-formed arrow prefix has no node
/// children — and answers the rest of the span. An unclosed prefix answers an
/// empty span at its end, so the caller's group lookup fails and the parser's
/// own (absent) signature stays authoritative.
fn after_arrow_type_parameters(span: ElementSpan) -> ElementSpan {
    let mut depth = 0usize;
    let mut opened = false;
    let mut close = None;
    for (index, slot, _) in span.slotted() {
        if slot.is_node() {
            continue;
        }
        let kind = span.node.kind_at(slot);
        if kind.is_trivia() {
            continue;
        }
        if !opened {
            if kind != SyntaxKind::Token(TokenKind::Lt) {
                break;
            }
            opened = true;
            depth = 1;
            continue;
        }
        match kind {
            SyntaxKind::Token(TokenKind::Lt) => depth += 1,
            SyntaxKind::Token(TokenKind::Gt) => depth = depth.saturating_sub(1),
            SyntaxKind::Token(TokenKind::GtGt) => depth = depth.saturating_sub(2),
            SyntaxKind::Token(TokenKind::GtGtGt) => depth = depth.saturating_sub(3),
            _ => {}
        }
        if depth == 0 {
            close = Some(index + 1);
            break;
        }
    }
    if !opened {
        return span;
    }
    match close {
        Some(close) => span.slice(close, span.len()),
        None => span.slice(span.len(), span.len()),
    }
}

/// One declared type parameter of a callable (`<T>`, `<U extends T>`).
#[derive(Debug, Clone)]
pub struct TypeParameterDecl {
    node: NodeRef,
}

impl TypeParameterDecl {
    /// The positioned cast; `None` for a node that is not a `TypeParameter`.
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::TypeParameter).then_some(Self { node })
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    /// The declared name: the parameter node's first direct identifier token.
    ///
    /// The name is the first token the parser took as one, so a variance or
    /// `const` modifier keeps the historical spelling (the parser records
    /// `const` in `<const T>` as the name); a recovered parameter with no
    /// identifier answers `None` rather than inventing one.
    pub fn name(&self) -> Option<TokenRef> {
        self.node
            .elements()
            .tokens()
            .map(|(_, token)| token)
            .find(|token| token.kind() == SyntaxKind::Token(TokenKind::Ident))
    }
}

/// A callable's declared parameter list: the parenthesised span of a
/// function/method/constructor declaration, split into parameter slots.
///
/// The CST keeps parameters **flat** — a parameter is not a node, so its
/// binding, `?`, annotation and initializer are direct children of the callable
/// declaration. This view is that structure's one reader: a slot ends at the
/// first comma outside nested `()`/`{}`/`[]` groups, and a decorator run at the
/// slot's start belongs to the slot rather than to a slot of its own.
#[derive(Debug, Clone)]
pub struct ParamList {
    span: ElementSpan,
}
impl ParamList {
    pub fn range(&self) -> TextRange {
        self.span.range()
    }

    /// Whether the source wrote the closing `)`.
    pub fn is_closed(&self) -> bool {
        self.span
            .tokens()
            .last()
            .is_some_and(|(_, token)| token.kind() == SyntaxKind::Token(TokenKind::RParen))
    }

    /// The first unmatched `{` in an unclosed parameter group. A recovered
    /// callable such as `function f( {` otherwise lets its partial group absorb
    /// the statements after it; the brace is where that body recovery starts.
    pub fn unclosed_body_start(&self) -> Option<TextPosition> {
        if self.is_closed() {
            return None;
        }
        if let Some(body_start) = self
            .span
            .nodes()
            .find(|node| {
                let text = node.syntax().text();
                let text = text.trim_end();
                match node.syntax().kind() {
                    SyntaxKind::BlockStatement => true,
                    SyntaxKind::ObjectBindingPattern => !text.ends_with('}'),
                    SyntaxKind::ArrayBindingPattern => !text.ends_with(']'),
                    _ => false,
                }
            })
            .map(|node| node.range().start())
        {
            return Some(body_start);
        }
        let mut groups = Vec::new();
        for (_, token) in self.span.tokens() {
            match token.kind() {
                SyntaxKind::Token(TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace) => {
                    groups.push((token.kind(), token.range().start()))
                }
                SyntaxKind::Token(TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace) => {
                    let _ = groups.pop();
                }
                _ => {}
            }
        }
        groups
            .into_iter()
            .rev()
            .find(|(kind, _)| *kind == SyntaxKind::Token(TokenKind::LBrace))
            .map(|(_, start)| start)
    }

    /// The parameter **slots the parser declared**, in source order: a slot
    /// starts at its decorator run, `...`, modifier or binding and ends at its
    /// `?`/annotation/initializer.
    ///
    /// This is the projection a scope binder needs, and it is not
    /// [`parameters`](Self::parameters): that one splits a well-formed list at
    /// its commas, while the parser also starts a parameter where a comma is
    /// missing (`function f(a b)` declares two slots, not one) and stops a
    /// slot at the parameter's own end even when the list never closes
    /// (`function f(a: number { return a; }` keeps the body out of the slot).
    /// Both boundaries are read here the way the parser reads them — a slot
    /// ends when the elements after it can no longer continue the parameter
    /// (anything but `?`, `:`, `=` or the annotation/initializer they
    /// introduce) — so `function f(a: number` still answers the `a` slot with
    /// its annotation.
    ///
    /// A junk element that binds nothing (a number, an operand-less `=`) is a
    /// slot with no binding, exactly the parser's `Parameter`; its span is the
    /// source the element wrote. A junk element also **ends** where the next
    /// binding starts (`function f(a 123 b)` declares `a`, `123`, `b`; the
    /// parser's missing-comma recovery starts the binding as its own
    /// parameter). What this view does *not* claim is a junk-*only* list's slot
    /// count: the parser can split one junk run into more empty slots, which
    /// declare nothing and which no consumer of this view reads.
    pub fn declared_slots(&self) -> Vec<Parameter> {
        let mut content = self.span.slice(1, self.span.len());
        if content
            .tokens()
            .last()
            .is_some_and(|(_, t)| t.kind() == SyntaxKind::Token(TokenKind::RParen))
        {
            content = content.slice(0, content.len() - 1);
        }
        let mut bounds: Vec<(usize, usize)> = Vec::new();
        let mut start: Option<usize> = None;
        let mut end = 0usize;
        let mut depth = 0usize;
        let mut binding_seen = false;
        let mut after_equals = false;
        // Whether the open slot's head is still made only of things that can
        // precede a binding (decorator run, modifier, `...`). A junk element
        // (`123`, `=`, …) clears it, and the next parameter start then ends
        // the junk element as its own nameless slot, exactly as the parser
        // declares `f(a 123 b)` a, `123`, b.
        let mut head_prefix = false;
        // The identifier right after `@` is the decorator's name, not a
        // modifier and not a new element.
        let mut after_at = false;
        // A `...` was consumed in the open head. The parser's rest marker is
        // the whole parameter prefix on its own: an `@` directly after it is
        // *junk* (the rest element ends at the decorator token, and the next
        // binding starts its own parameter) — matching the baseline even
        // though it looks odd.
        let mut rest_seen = false;
        // The parser's parameter tail is one `?`, one annotation and one
        // initializer: a second one is the missing-comma recovery and starts a
        // separate (junk) element.
        let mut question_seen = false;
        let mut annotation_seen = false;
        let mut initializer_seen = false;
        let is_start_token = |kind: SyntaxKind, text: &str| {
            kind == SyntaxKind::Token(TokenKind::At)
                || (kind == SyntaxKind::Token(TokenKind::Ident) && is_parameter_modifier(text))
        };
        for (index, slot, _) in content.slotted() {
            let kind = content.node.kind_at(slot);
            if kind.is_trivia() {
                continue;
            }
            let is_binding = matches!(
                kind,
                SyntaxKind::BindingIdentifier
                    | SyntaxKind::ObjectBindingPattern
                    | SyntaxKind::ArrayBindingPattern
            );
            let text = if slot.is_node() {
                ""
            } else {
                content.node.token_at(slot).text()
            };
            if depth > 0 {
                match kind {
                    SyntaxKind::Token(TokenKind::LParen)
                    | SyntaxKind::Token(TokenKind::LBrace)
                    | SyntaxKind::Token(TokenKind::LBracket) => depth += 1,
                    SyntaxKind::Token(TokenKind::RParen)
                    | SyntaxKind::Token(TokenKind::RBrace)
                    | SyntaxKind::Token(TokenKind::RBracket) => depth = depth.saturating_sub(1),
                    _ => {}
                }
                if start.is_some() {
                    end = index + 1;
                }
                continue;
            }
            if !slot.is_node() {
                match kind {
                    SyntaxKind::Token(TokenKind::Comma) => {
                        if let Some(from) = start.take() {
                            bounds.push((from, end));
                        }
                        binding_seen = false;
                        after_equals = false;
                        head_prefix = false;
                        after_at = false;
                        rest_seen = false;
                        question_seen = false;
                        annotation_seen = false;
                        initializer_seen = false;
                        continue;
                    }
                    SyntaxKind::Token(TokenKind::LParen)
                    | SyntaxKind::Token(TokenKind::LBrace)
                    | SyntaxKind::Token(TokenKind::LBracket) => {
                        // A group after a complete parameter is the next
                        // element (`f(a {…)`: the parser starts a parameter
                        // there); inside a parameter it is decorator arguments
                        // or an initializer.
                        if binding_seen {
                            bounds.push((start.take().expect("a binding started the slot"), end));
                            binding_seen = false;
                            after_equals = false;
                            after_at = false;
                            start = Some(index);
                            head_prefix = false;
                            rest_seen = false;
                            question_seen = false;
                            annotation_seen = false;
                            initializer_seen = false;
                        } else if start.is_none() {
                            start = Some(index);
                            head_prefix = false;
                        }
                        depth += 1;
                        end = index + 1;
                        continue;
                    }
                    // `...` immediately before `@`: the rest element ends at
                    // the `@`, which is junk for the baseline's parameter
                    // projection; the following binding starts its own slot.
                    SyntaxKind::Token(TokenKind::At) if !binding_seen && rest_seen => {
                        start.get_or_insert(index);
                        head_prefix = false;
                        after_at = false;
                        end = index + 1;
                        continue;
                    }
                    // The identifier directly after `@` is the decorator's
                    // name; it belongs to the decorator run.
                    SyntaxKind::Token(TokenKind::Ident) if after_at => {
                        start.get_or_insert(index);
                        after_at = false;
                        end = index + 1;
                        continue;
                    }
                    _ => {}
                }
                if binding_seen {
                    let continues = match kind {
                        SyntaxKind::Token(TokenKind::Question) => {
                            !question_seen && !annotation_seen && !initializer_seen
                        }
                        SyntaxKind::Token(TokenKind::Colon) => {
                            !annotation_seen && !initializer_seen
                        }
                        SyntaxKind::Token(TokenKind::Eq) => !initializer_seen,
                        _ => false,
                    };
                    if continues {
                        if kind == SyntaxKind::Token(TokenKind::Question) {
                            question_seen = true;
                        }
                        if kind == SyntaxKind::Token(TokenKind::Eq) {
                            after_equals = true;
                            initializer_seen = true;
                        }
                        end = index + 1;
                        continue;
                    }
                    bounds.push((start.take().expect("a binding started the slot"), end));
                    binding_seen = false;
                    after_equals = false;
                    question_seen = false;
                    annotation_seen = false;
                    initializer_seen = false;
                    start = Some(index);
                    head_prefix = is_start_token(kind, text);
                    after_at = kind == SyntaxKind::Token(TokenKind::At);
                    rest_seen = kind == SyntaxKind::Token(TokenKind::Ellipsis);
                    end = index + 1;
                    continue;
                }
                if kind == SyntaxKind::Token(TokenKind::Ellipsis) {
                    // The rest marker is the element's own prefix: it continues
                    // a decorator/modifier head, but a second `...` (or one
                    // after junk) is recovery, and the next binding starts its
                    // own parameter.
                    if start.is_none() {
                        start = Some(index);
                        head_prefix = true;
                    } else if !head_prefix || rest_seen {
                        head_prefix = false;
                    }
                    rest_seen = true;
                    after_at = false;
                    end = index + 1;
                    continue;
                }
                if is_start_token(kind, text) {
                    match start {
                        None => start = Some(index),
                        // A junk head ends here: the parser starts a new
                        // parameter at this decorated/modified/rest element.
                        Some(from) if !head_prefix => {
                            bounds.push((from, end));
                            start = Some(index);
                        }
                        Some(_) => {}
                    }
                    head_prefix = true;
                    after_at = kind == SyntaxKind::Token(TokenKind::At);
                    rest_seen = kind == SyntaxKind::Token(TokenKind::Ellipsis);
                    end = index + 1;
                    continue;
                }
                start.get_or_insert(index);
                head_prefix = false;
                after_at = false;
                end = index + 1;
                continue;
            }
            if is_binding && !binding_seen {
                match start {
                    None => start = Some(index),
                    // A junk head ends here: `f(a 123 b)` declares `123` on
                    // its own, and `b`'s slot starts at `b`.
                    Some(from) if !head_prefix => {
                        bounds.push((from, end));
                        start = Some(index);
                    }
                    Some(_) => {}
                }
                binding_seen = true;
                head_prefix = true;
                after_equals = false;
                after_at = false;
                rest_seen = false;
                question_seen = false;
                annotation_seen = false;
                initializer_seen = false;
                end = index + 1;
                continue;
            }
            if binding_seen && matches!(kind, SyntaxKind::TypeAnnotation) && !annotation_seen {
                annotation_seen = true;
                end = index + 1;
                continue;
            }
            if binding_seen && after_equals {
                end = index + 1;
                after_equals = false;
                continue;
            }
            if binding_seen {
                bounds.push((start.take().expect("a binding started the slot"), end));
                // The node that ended the slot may itself be the next
                // parameter's binding (`f(a b c)`: every later binding starts
                // a slot), so the state follows the node.
                start = Some(index);
                binding_seen = is_binding;
                head_prefix = is_binding;
                after_equals = false;
                after_at = false;
                rest_seen = false;
                question_seen = false;
                annotation_seen = false;
                initializer_seen = false;
                end = index + 1;
                continue;
            }
            start.get_or_insert(index);
            // A non-binding node in the head is junk; a later parameter start
            // ends it as its own slot.
            head_prefix = false;
            after_at = false;
            end = index + 1;
        }
        if let Some(from) = start {
            bounds.push((from, end));
        }
        bounds
            .into_iter()
            .map(|(from, to)| Parameter {
                span: content.slice(from, to).trim(),
            })
            .collect()
    }

    /// The slots between the list's parens, in source order.
    ///
    /// A non-empty slot is one parameter: the parser keeps a decorated slot's
    /// decorator run, its binding, `?`, annotation and initializer inside it. A
    /// junk token where a binding belongs is still the slot the source wrote;
    /// it simply has no binding to name.
    pub fn parameters(&self) -> impl Iterator<Item = Parameter> + '_ {
        let mut content = self.span.slice(1, self.span.len());
        if content
            .tokens()
            .last()
            .is_some_and(|(_, t)| t.kind() == SyntaxKind::Token(TokenKind::RParen))
        {
            content = content.slice(0, content.len() - 1);
        }
        let mut from = 0;
        let mut parens = 0usize;
        let mut braces = 0usize;
        let mut brackets = 0usize;
        let mut parameters = Vec::new();
        for (i, slot, _) in content.slotted() {
            if slot.is_node() {
                continue;
            }
            match content.node.kind_at(slot) {
                SyntaxKind::Token(TokenKind::LParen) => parens += 1,
                SyntaxKind::Token(TokenKind::RParen) => parens = parens.saturating_sub(1),
                SyntaxKind::Token(TokenKind::LBrace) => braces += 1,
                SyntaxKind::Token(TokenKind::RBrace) => braces = braces.saturating_sub(1),
                SyntaxKind::Token(TokenKind::LBracket) => brackets += 1,
                SyntaxKind::Token(TokenKind::RBracket) => brackets = brackets.saturating_sub(1),
                SyntaxKind::Token(TokenKind::Comma)
                    if parens == 0 && braces == 0 && brackets == 0 =>
                {
                    let span = content.slice(from, i).trim();
                    from = i + 1;
                    if !span.is_empty() {
                        parameters.push(Parameter { span });
                    }
                }
                _ => (),
            }
        }
        let span = content.slice(from, content.len()).trim();
        if !span.is_empty() {
            parameters.push(Parameter { span });
        }
        parameters.into_iter()
    }
}
#[derive(Debug, Clone)]
pub struct Parameter {
    span: ElementSpan,
}
impl Parameter {
    pub fn range(&self) -> TextRange {
        self.span.range()
    }
    /// The slot after its leading decorator run.
    ///
    /// A decorator is part of its slot ([`range`](Self::range) and
    /// [`decorators`](Self::decorators) include it), but the decorator's
    /// **arguments** are the decorator's: `@Dec(a = 1) value` declares a
    /// required `value`, not a defaulted one, and `@Dec(...xs) value` is not a
    /// rest parameter. The parser writes a decorator's argument list as flat
    /// tokens of the callable node (`parse_decorators` skips the balanced group
    /// without building a node), so the binding, `?`/`=`, `...` and annotation
    /// are read after the prefix and never from a decorator argument.
    fn own_span(&self) -> ElementSpan {
        self.span.clone().after_decorators()
    }
    pub fn binding(&self) -> Option<NodeRef> {
        self.own_span().nodes().find(|n| {
            matches!(
                n.syntax.kind(),
                SyntaxKind::BindingIdentifier
                    | SyntaxKind::ObjectBindingPattern
                    | SyntaxKind::ArrayBindingPattern
            )
        })
    }
    pub fn name(&self) -> Option<TokenRef> {
        let binding = self.binding()?;
        if binding.syntax.kind() != SyntaxKind::BindingIdentifier {
            return None;
        }
        binding.elements().tokens().next().map(|(_, t)| t)
    }
    /// The name this slot **declares**: the binding identifier's token, or — for
    /// a type-side signature, whose parameters the parser writes as bare `Ident`
    /// tokens — the first bare identifier before the annotation.
    ///
    /// The fallback does not invent a name for a value-side recovery slot: a
    /// **reserved word** cannot be a binding ([`crate::keyword::reserved_word`]),
    /// so `constructor(in: number)` declares no name here, exactly as
    /// `Parameter::name` answers for it. A parameter **modifier** is not a name
    /// either: `constructor(public x: number)` declares `x` (its binding), while
    /// a type-side `m(public: number)` declares none, exactly the word list a
    /// parameter property peels. A destructuring pattern declares no single name
    /// — its leaves are bindings — so the caller gets `None` and reports the
    /// slot without a name instead of inventing one.
    pub fn declared_name(&self) -> Option<TokenRef> {
        if let Some(name) = self.name() {
            return Some(name);
        }
        let span = self.own_span();
        // Only the run before the annotation can name the slot; what follows
        // (`= initializer`, a recovered tail) belongs to the value, not to the
        // declared parameter.
        let annotation_start = span
            .nodes()
            .find(|node| TypeAnnotation::can_cast(node.syntax.kind()))
            .map(|annotation| annotation.range().start());
        span.tokens()
            .map(|(_, token)| token)
            .take_while(|token| annotation_start.is_none_or(|start| token.range().start() < start))
            .find(|token| {
                token.kind() == SyntaxKind::Token(TokenKind::Ident)
                    && !is_parameter_modifier(token.text())
                    && !crate::keyword::reserved_word(token.text())
            })
    }
    pub fn decorators(&self) -> impl Iterator<Item = Decorator> + '_ {
        self.span.clone().decorators()
    }
    pub fn type_annotation(&self) -> Option<NodeRef> {
        self.own_span()
            .nodes()
            .find(|n| TypeAnnotation::can_cast(n.syntax.kind()))
    }
    /// The annotation's **type payload** (`x: T` → `T`), filtered to the type
    /// productions the parser emits.
    ///
    /// A recovered annotation can carry a non-type first node; lowering that
    /// node would retarget the parameter's `TypeRefId` away from the type the
    /// source wrote, so this asks the same table [`TypeExpr`] casts — the answer
    /// the analysis side's `child_type_exprs(..).first()` gave before the view
    /// existed.
    pub fn type_payload(&self) -> Option<NodeRef> {
        let annotation = self.type_annotation()?;
        annotation
            .elements()
            .nodes()
            .find(|node| TypeExpr::cast(node.syntax()).is_some())
    }
    /// The slot's `= <expression>` initializer, if any.
    ///
    /// The `=` is the slot's own token, never one inside a decorator argument.
    pub fn initializer(&self) -> Option<NodeRef> {
        let span = self.own_span();
        let (eq, _) = span
            .tokens()
            .find(|(_, t)| t.kind() == SyntaxKind::Token(TokenKind::Eq))?;
        span.slice(eq + 1, span.len()).nodes().next()
    }
    /// Whether the slot is marked rest (`...xs`).
    ///
    /// Only the slot's own `...` counts: a `...` inside a decorator argument, a
    /// binding pattern or an annotation node belongs to that construct, not to
    /// this parameter.
    pub fn is_rest(&self) -> bool {
        self.own_span()
            .tokens()
            .any(|(_, t)| t.kind() == SyntaxKind::Token(TokenKind::Ellipsis))
    }
    /// Whether the slot is optional: a `?` marker or an `=` initializer.
    ///
    /// A defaulted parameter is optional for the argument relation (a call may
    /// omit it), so both markers answer the same question. Both are the slot's
    /// own tokens: a `?`/`=` inside a decorator argument, an annotation node or
    /// a binding pattern is that construct's, not this parameter's.
    pub fn is_optional(&self) -> bool {
        self.initializer().is_some()
            || self
                .own_span()
                .tokens()
                .any(|(_, t)| t.kind() == SyntaxKind::Token(TokenKind::Question))
    }
}

/// Whether a bare identifier in a parameter slot is a **parameter property
/// modifier** rather than a declared name.
///
/// Deliberately not [`crate::member_head::is_member_modifier`]: that vocabulary
/// also peels `out`/`in`/`abstract`, and `out` is a legal parameter name
/// (`function f(out: number)`), so adopting it would drop parameters and change
/// arity. A type-side signature has no binding node, so this list is the only
/// thing separating `m(public: number)` from `m(name: number)`.
fn is_parameter_modifier(text: &str) -> bool {
    matches!(
        text,
        "public" | "private" | "protected" | "readonly" | "override"
    )
}

// ------------------------------------------- functions, overloads, anonymity

/// The meaning spaces a declaration occupies, classified from its CST node
/// kind. `analysis` projects this onto its own `SymbolSpaces` bit set, so the
/// kind → space table has one owner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DeclarationSpaces(u8);

impl DeclarationSpaces {
    /// The value meaning (`new C()`, `f()`, `x`).
    pub const VALUE: DeclarationSpaces = DeclarationSpaces(1 << 0);
    /// The type meaning (`let x: C`, `extends C`).
    pub const TYPE: DeclarationSpaces = DeclarationSpaces(1 << 1);
    /// The namespace meaning (qualified member access `N.inner`).
    pub const NAMESPACE: DeclarationSpaces = DeclarationSpaces(1 << 2);
    /// No meaning space (a statement, an error node).
    pub const EMPTY: DeclarationSpaces = DeclarationSpaces(0);

    /// `const`/`let`/`var` share one CST kind and all occupy the value space;
    /// annotations are type meanings; namespaces also compile to values; enums
    /// carry all three.
    pub fn for_kind(kind: SyntaxKind) -> DeclarationSpaces {
        match kind {
            SyntaxKind::FunctionDeclaration | SyntaxKind::VariableDeclaration => {
                DeclarationSpaces::VALUE
            }
            SyntaxKind::ClassDeclaration | SyntaxKind::StructDeclaration => {
                DeclarationSpaces(DeclarationSpaces::VALUE.0 | DeclarationSpaces::TYPE.0)
            }
            SyntaxKind::InterfaceDeclaration
            | SyntaxKind::TypeAliasDeclaration
            | SyntaxKind::AnnotationDeclaration => DeclarationSpaces::TYPE,
            SyntaxKind::EnumDeclaration => DeclarationSpaces(
                DeclarationSpaces::VALUE.0
                    | DeclarationSpaces::TYPE.0
                    | DeclarationSpaces::NAMESPACE.0,
            ),
            SyntaxKind::NamespaceDeclaration => {
                DeclarationSpaces(DeclarationSpaces::VALUE.0 | DeclarationSpaces::NAMESPACE.0)
            }
            _ => DeclarationSpaces::EMPTY,
        }
    }

    /// Whether every space in `other` is present.
    pub const fn contains(self, other: DeclarationSpaces) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The raw bits, for a consumer that projects this set onto its own.
    pub const fn bits(self) -> u8 {
        self.0
    }
}

impl std::ops::BitOr for DeclarationSpaces {
    type Output = DeclarationSpaces;

    fn bitor(self, other: DeclarationSpaces) -> DeclarationSpaces {
        DeclarationSpaces(self.0 | other.0)
    }
}

/// A top-level `function` declaration: name, parameters, return annotation and
/// brace body, read from the node's own slots.
///
/// Only the keyword form casts: a class member reuses the node kind without the
/// keyword and stays [`MethodDecl`]. A declaration with no brace body is a
/// signature — the split overload grouping and selection rely on — and a
/// return-type literal is a child node, never the body.
#[derive(Debug, Clone)]
pub struct FunctionDecl {
    node: NodeRef,
}

impl FunctionDecl {
    /// The kind plus the `function` keyword: a member-position callable
    /// (`run() {}`, `constructor() {}`) has the node kind but no keyword, and is
    /// not this view.
    pub fn cast(node: NodeRef) -> Option<Self> {
        if node.syntax.kind() != SyntaxKind::FunctionDeclaration {
            return None;
        }
        let span = node.elements().after_decorators();
        span.tokens()
            .any(|(_, token)| {
                token.kind() == SyntaxKind::Token(TokenKind::Ident) && token.text() == "function"
            })
            .then_some(Self { node })
    }

    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }
    pub fn range(&self) -> TextRange {
        self.node.range()
    }
    /// The spaces this declaration occupies (the value space).
    pub fn spaces(&self) -> DeclarationSpaces {
        DeclarationSpaces::for_kind(SyntaxKind::FunctionDeclaration)
    }
    pub fn decorators(&self) -> impl Iterator<Item = Decorator> + '_ {
        self.node.elements().decorators()
    }

    /// The declared name: the identifier after `function`, skipping the
    /// generator `*`. `None` for the anonymous `export default function() {}`
    /// form (and for a damaged head whose name the parser could not read).
    pub fn name(&self) -> Option<TokenRef> {
        let span = self.node.elements().after_decorators();
        let mut tokens = span.tokens();
        tokens.find(|(_, token)| {
            token.kind() == SyntaxKind::Token(TokenKind::Ident) && token.text() == "function"
        })?;
        let (_, next) = tokens.next()?;
        let token = if next.kind() == SyntaxKind::Token(TokenKind::Star) {
            tokens.next()?.1
        } else {
            next
        };
        (token.kind() == SyntaxKind::Token(TokenKind::Ident)).then_some(token)
    }

    /// The name token's span, or an empty range at the declaration start for an
    /// anonymous function (the ItemTree nameless contract).
    pub fn name_range(&self) -> TextRange {
        self.name()
            .map(|name| name.range())
            .unwrap_or_else(|| TextRange::empty(self.node.range().start()))
    }

    /// Whether the declaration is written with an `export` modifier.
    pub fn is_exported(&self) -> bool {
        has_modifier_before_keyword(&self.node, FUNCTION_HEADER_WORDS, "export")
    }

    /// Whether the declaration is written `export default …`.
    pub fn is_default(&self) -> bool {
        default_modifier_before_keyword(&self.node, FUNCTION_HEADER_WORDS)
    }

    /// Whether the declaration spells no name (`export default function() {}`).
    pub fn is_anonymous(&self) -> bool {
        self.name().is_none()
    }

    pub fn parameters(&self) -> Option<ParamList> {
        self.node
            .elements()
            .after_decorators()
            .group(TokenKind::LParen, TokenKind::RParen)
            .map(|(_, _, span)| ParamList { span })
    }

    pub fn return_type(&self) -> Option<NodeRef> {
        let span = self.node.elements().after_decorators();
        let (_, end, _) = span.group(TokenKind::LParen, TokenKind::RParen)?;
        span.slice(end, span.len())
            .nodes()
            .find(|node| TypeAnnotation::can_cast(node.syntax().kind()))
    }

    /// The brace body, when the source wrote one: the last direct `}` matched
    /// backwards (the same split the container views use), or the first direct
    /// `{` outside parentheses for an unclosed body. A return-type literal
    /// (`function f(): { a: number };`) is a child node, so it never reads as a
    /// body.
    pub fn body(&self) -> Option<ElementSpan> {
        let span = self.node.elements().after_decorators();
        let (open, end) = body_bounds(&span)?;
        Some(span.slice(open, end))
    }

    pub fn body_range(&self) -> Option<TextRange> {
        self.body().map(|body| body.range())
    }

    /// Whether the source wrote a brace body. `false` is the overload
    /// signature shape; a recovered declaration with a missing brace stays
    /// `false` (fail-closed).
    pub fn has_body(&self) -> bool {
        self.body().is_some()
    }

    /// The declaration head: everything before the body brace.
    pub fn header_range(&self) -> TextRange {
        let range = self.node.range();
        match self.body_range() {
            Some(body) => TextRange::new(range.start(), body.start()),
            None => range,
        }
    }

    /// The normalized signature text: every significant token of the
    /// declaration before the body brace, joined with single spaces. A body
    /// edit never reaches it. Tokens inside child nodes (the return
    /// annotation, type parameters, default initializers) are included, so this
    /// is the same token-joined spelling the declaration writes.
    pub fn signature_text(&self) -> String {
        signature_before_body(&self.node, self.body_range().map(|body| body.start()))
    }
}

const FUNCTION_HEADER_WORDS: &[&str] = &["function"];

/// The normalized token-joined spelling of `node` before `end`, if any.
pub(super) fn signature_before_body(node: &NodeRef, end: Option<TextPosition>) -> String {
    let mut parts = Vec::new();
    for (token, range) in crate::tree::significant_tokens(node.syntax(), node.range().start()) {
        if end.is_some_and(|end| range.start() >= end) {
            break;
        }
        parts.push(token.text());
    }
    parts.join(" ")
}

/// An `export default <expression>;` statement: the form with no wrapper node.
///
/// The `export`/`default` tokens stay direct source-file children and the
/// expression is its own statement node, so the view keeps both the statement
/// and the prefix's offset. `export default class {}` / `function () {}` keep
/// declaration nodes and are read by the container/function views.
#[derive(Debug, Clone)]
pub struct AnonymousDefaultExport {
    statement: NodeRef,
    start: TextPosition,
}

impl AnonymousDefaultExport {
    /// The whole `export default …` span, export prefix through statement end.
    pub fn range(&self) -> TextRange {
        TextRange::new(self.start, self.statement.range().end())
    }

    /// The expression statement (never includes the `export default` prefix).
    pub fn statement(&self) -> NodeRef {
        self.statement.clone()
    }

    /// The lone identifier this statement names (`export default Thing;`), with
    /// its own span. `None` for every other expression: `1 + 2`, a call, a
    /// member path or a parenthesized name names no single binding, so the
    /// caller keeps the historical nameless entry.
    pub fn identifier(&self) -> Option<TokenRef> {
        let span = self.statement.elements();
        let mut elements: Vec<(GreenChild, TextRange)> = span
            .slotted()
            .filter(|(_, slot, _)| !(slot.is_token() && span.node.kind_at(*slot).is_trivia()))
            .map(|(_, slot, range)| (slot, range))
            .collect();
        if elements.last().is_some_and(|(slot, _)| {
            slot.is_token() && span.node.kind_at(*slot) == SyntaxKind::Token(TokenKind::Semi)
        }) {
            elements.pop();
        }
        match elements.as_slice() {
            [(slot, range)] if slot.is_token() => (span.node.kind_at(*slot)
                == SyntaxKind::Token(TokenKind::Ident))
            .then(|| TokenRef {
                node: span.node.clone(),
                slot: *slot,
                range: *range,
            }),
            [(slot, range)] => {
                lone_identifier_in(&NodeRef::new(&span.node.node_at(*slot), range.start()))
            }
            _ => None,
        }
    }
}

/// The single identifier a node's whole subtree spells, if that is its only
/// significant element: the `<expression>` of a lone-identifier default export
/// is wrapped in an expression node, so the identifier lives one node down.
fn lone_identifier_in(node: &NodeRef) -> Option<TokenRef> {
    let span = node.elements();
    let elements: Vec<(GreenChild, TextRange)> = span
        .slotted()
        .filter(|(_, slot, _)| !(slot.is_token() && span.node.kind_at(*slot).is_trivia()))
        .map(|(_, slot, range)| (slot, range))
        .collect();
    match elements.as_slice() {
        [(slot, range)] if slot.is_token() => {
            (span.node.kind_at(*slot) == SyntaxKind::Token(TokenKind::Ident)).then(|| TokenRef {
                node: span.node.clone(),
                slot: *slot,
                range: *range,
            })
        }
        [(slot, range)] if slot.is_node() => {
            lone_identifier_in(&NodeRef::new(&span.node.node_at(*slot), range.start()))
        }
        _ => None,
    }
}

/// Every `export default <expression>;` statement directly under `file`, in
/// source order: a direct `export` token, the `default` token after it and the
/// following non-declaration node. Declaration forms, `export = …` and
/// `export { … }` are not anonymous expression exports.
pub fn anonymous_default_exports(file: &NodeRef) -> Vec<AnonymousDefaultExport> {
    let mut out = Vec::new();
    let mut pending: Option<(TextPosition, bool)> = None;
    let mut offset = file.range().start();
    for slot in file.syntax().child_refs() {
        let range = TextRange::at(offset, file.syntax().text_len_at(*slot));
        offset = range.end();
        if slot.is_token() {
            let token = file.syntax().token_at(*slot);
            if token.kind() == SyntaxKind::Token(TokenKind::Ident) && token.text() == "export" {
                pending = Some((range.start(), false));
            } else if let Some((start, false)) = pending
                && token.kind() == SyntaxKind::Token(TokenKind::Ident)
                && token.text() == "default"
            {
                pending = Some((start, true));
            }
            continue;
        }
        let Some((start, is_default)) = pending.take() else {
            continue;
        };
        if !is_default {
            continue;
        }
        let node = file.syntax().node_at(*slot);
        if node.kind().is_declaration() {
            continue;
        }
        out.push(AnonymousDefaultExport {
            statement: NodeRef::new(&node, range.start()),
            start,
        });
    }
    out
}

/// One same-name overload group in one scope, in source order: bodyless
/// declarations are signatures, a brace body is the implementation.
///
/// Pure syntax: no type resolution and no merging across scopes or files.
/// Anonymous declarations form no group.
#[derive(Debug, Clone)]
pub struct OverloadGroup {
    name: String,
    declarations: Vec<FunctionDecl>,
}

impl OverloadGroup {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Every declaration of the group, in source order (signatures and the
    /// implementation alike).
    pub fn declarations(&self) -> &[FunctionDecl] {
        &self.declarations
    }

    /// The bodyless declarations, in source order: the call-visible overload
    /// candidates.
    pub fn signatures(&self) -> impl Iterator<Item = &FunctionDecl> {
        self.declarations
            .iter()
            .filter(|declaration| !declaration.has_body())
    }

    /// The first declaration with a brace body, when one is written.
    pub fn implementation(&self) -> Option<&FunctionDecl> {
        self.declarations
            .iter()
            .find(|declaration| declaration.has_body())
    }

    pub fn len(&self) -> usize {
        self.declarations.len()
    }

    pub fn is_empty(&self) -> bool {
        self.declarations.is_empty()
    }

    /// Whether the group really has more than one declaration (an overload list
    /// rather than a single function).
    pub fn is_overloaded(&self) -> bool {
        self.declarations.len() > 1
    }
}

/// Group the single-scope function declarations by name, in first-appearance
/// order. Anonymous functions and nameless recovered heads are skipped; the
/// grouping key is the exact written name, so different scopes are never merged
/// (the caller passes one scope's declarations).
pub fn overload_groups(declarations: &[FunctionDecl]) -> Vec<OverloadGroup> {
    let mut groups: Vec<OverloadGroup> = Vec::new();
    let mut by_name: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for declaration in declarations {
        let Some(name) = declaration.name() else {
            continue;
        };
        let key = name.text().to_string();
        match by_name.get(&key) {
            Some(index) => groups[*index].declarations.push(declaration.clone()),
            None => {
                by_name.insert(key.clone(), groups.len());
                groups.push(OverloadGroup {
                    name: key,
                    declarations: vec![declaration.clone()],
                });
            }
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::green::mint_probe;
    use crate::parse;
    use text_size::TextSize;

    fn class_node(source: &str) -> NodeRef {
        let parsed = parse(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let GreenElement::Node(class) = parsed.green.children().at(0) else {
            panic!("the source file holds a declaration");
        };
        NodeRef::new(&class, TextPosition::new(0))
    }

    /// The token view names a slot and reads the arena's record: it is not a
    /// copy of the token.
    ///
    /// Mutating this back to a stored `GreenToken` clone (the pre- shape)
    /// makes the view's `token()` answer with its own copy, and the pointer
    /// identity below turns red — a copy cannot be the arena's record.
    #[test]
    fn a_token_view_resolves_to_the_arena_record_it_names() {
        let node = class_node("class C { value: number = 1; }");
        let span = node.elements();
        let (_, slot, _) = span.slotted().next().expect("the `class` keyword");
        let record = span.node.token_at(slot);
        let (_, view) = span.tokens().next().expect("a non-trivia token");

        assert!(
            std::ptr::eq(view.token(), record),
            "a TokenRef must read the arena's record, not a copy of it"
        );
        // The text is the arena's slice, not a copy carried by the view: a
        // `String`/`&str` field would pass every value assertion below while
        // reintroducing exactly the per-token cost this slice removes, so the
        // probe compares pointers, not spellings.
        assert!(
            std::ptr::eq(view.text().as_ptr(), record.text().as_ptr()),
            "the token text must point into the arena's generation, not a copy"
        );
        assert_eq!(view.text(), "class");
        assert_eq!(view.kind(), record.kind());
        assert_eq!(
            view.range(),
            TextRange::at(TextPosition::new(0), TextSize::of("class"))
        );
    }

    /// A span walk mints a handle only for the node it keeps: tokens and the
    /// nodes a walk passes over cost no refcount bump.
    #[test]
    fn a_span_walk_mints_only_the_nodes_it_keeps() {
        let node = class_node("class C { value: number = 1; run(): void {} }");
        let body = node
            .elements()
            .group(TokenKind::LBrace, TokenKind::RBrace)
            .map(|(_, _, span)| span)
            .expect("the class body");

        mint_probe::reset();
        let tokens: Vec<TokenRef> = body.tokens().map(|(_, token)| token).collect();
        assert!(!tokens.is_empty());
        assert_eq!(
            mint_probe::count(),
            0,
            "a token walk mints no node handle, however many nodes it walks past"
        );

        mint_probe::reset();
        let nodes: Vec<NodeRef> = body.nodes().collect();
        assert!(nodes.len() >= 2, "the body holds the field and the method");
        assert_eq!(
            mint_probe::count(),
            nodes.len(),
            "one handle per node the walk keeps"
        );
        for kept in &nodes {
            let slot = kept.syntax().slot();
            assert!(
                kept.syntax().node_at(slot).is_same_node(kept.syntax()),
                "a kept view resolves back to its own arena slot"
            );
        }
    }

    fn file_node(source: &str) -> NodeRef {
        NodeRef::new(&parse(source).green, TextPosition::new(0))
    }

    fn functions(source: &str) -> Vec<FunctionDecl> {
        file_node(source)
            .children()
            .filter_map(FunctionDecl::cast)
            .collect()
    }

    fn slice(source: &str, range: TextRange) -> &str {
        &source[usize::from(range.start())..usize::from(range.end())]
    }

    #[test]
    fn a_function_declaration_reads_name_body_and_signature() {
        for (source, name, exported, default, body, signature) in [
            (
                "function f(a: number): string { return '' }",
                Some("f"),
                false,
                false,
                Some("{ return '' }"),
                "function f ( a : number ) : string",
            ),
            (
                "export function g<T>(x: T): T { return x }",
                Some("g"),
                true,
                false,
                Some("{ return x }"),
                "export function g < T > ( x : T ) : T",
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
                "export default function() {}",
                None,
                true,
                true,
                Some("{}"),
                "export default function ( )",
            ),
            (
                "function* gen() {}",
                Some("gen"),
                false,
                false,
                Some("{}"),
                "function * gen ( )",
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
                "function signature(x: number): void;",
                Some("signature"),
                false,
                false,
                None,
                "function signature ( x : number ) : void ;",
            ),
        ] {
            let declarations = functions(source);
            assert_eq!(declarations.len(), 1, "{source}");
            let declaration = &declarations[0];
            assert_eq!(
                declaration
                    .name()
                    .map(|name| name.text().to_string())
                    .as_deref(),
                name,
                "{source}: name"
            );
            assert_eq!(declaration.is_exported(), exported, "{source}: export");
            assert_eq!(declaration.is_default(), default, "{source}: default");
            assert_eq!(
                declaration.is_anonymous(),
                name.is_none(),
                "{source}: anonymous"
            );
            assert_eq!(
                declaration.body().map(|body| slice(source, body.range())),
                body,
                "{source}: body"
            );
            assert_eq!(
                declaration.signature_text(),
                signature,
                "{source}: signature"
            );
            assert_eq!(
                declaration.header_range().end(),
                declaration
                    .body_range()
                    .map(|body| body.start())
                    .unwrap_or(declaration.range().end()),
                "{source}: header ends at the body"
            );
        }
    }

    #[test]
    fn a_signature_with_a_type_literal_return_has_no_body() {
        // The return type is a child node: its braces are not the body. Splitting
        // on the first `{` outside parentheses would read the literal as one and
        // turn the signature into an implementation.
        let source = "function f(): { a: number };";
        let declaration = functions(source).pop().unwrap();
        assert!(declaration.body().is_none(), "no brace body was written");
        assert!(!declaration.has_body());
        assert_eq!(
            declaration.signature_text(),
            "function f ( ) : { a : number } ;"
        );
        let with_body = functions("function g(): { a: number } { return { a: 1 } }")
            .pop()
            .unwrap();
        assert_eq!(
            with_body.body().map(|body| slice(
                "function g(): { a: number } { return { a: 1 } }",
                body.range()
            )),
            Some("{ return { a: 1 } }")
        );
        assert_eq!(
            with_body.signature_text(),
            "function g ( ) : { a : number }"
        );
    }

    #[test]
    fn a_recovered_parameter_group_stops_before_an_unclosed_body_brace() {
        let source = "function broken( {\n  count = count + 1;\n";
        let declaration = functions(source).pop().unwrap();
        let parameters = declaration.parameters().unwrap();
        assert!(!parameters.is_closed());
        assert_eq!(
            parameters.unclosed_body_start(),
            Some(TextPosition::from(
                u32::try_from(source.find('{').unwrap()).unwrap()
            ))
        );

        let closed = functions("function okay(value: { a: number }): void;")
            .pop()
            .unwrap();
        let parameters = closed.parameters().unwrap();
        assert!(parameters.is_closed());
        assert_eq!(parameters.unclosed_body_start(), None);
    }

    #[test]
    fn anonymous_default_export_statements_have_no_wrapper_node() {
        let source = "declare namespace Thing { const a: number }\nexport default Thing;\nexport default 1 + 2;\nexport default class { m() {} }\nexport default function() {}\nexport = Thing;\n";
        let views = anonymous_default_exports(&file_node(source));
        assert_eq!(views.len(), 2, "only the expression forms are wrapper-less");
        assert_eq!(
            slice(source, views[0].range()),
            "export default Thing;",
            "the recorded span starts at `export`"
        );
        assert_eq!(
            views[0].identifier().map(|token| token.text().to_string()),
            Some("Thing".to_string())
        );
        assert_eq!(
            slice(source, views[0].statement().range()),
            "Thing;",
            "the statement node holds only the expression"
        );
        assert_eq!(slice(source, views[1].range()), "export default 1 + 2;");
        assert!(views[1].identifier().is_none(), "`1 + 2` names no binding");
    }

    #[test]
    fn overload_groups_keep_source_order_and_the_signature_split() {
        let declarations = functions(
            "function f(x: number): void;\nfunction f(x: string): void;\nfunction f(x: number | string) {}",
        );
        let groups = overload_groups(&declarations);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name(), "f");
        assert_eq!(groups[0].len(), 3);
        assert!(groups[0].is_overloaded());
        assert_eq!(groups[0].signatures().count(), 2);
        let signature_ranges: Vec<TextRange> =
            groups[0].signatures().map(FunctionDecl::range).collect();
        assert_eq!(
            signature_ranges,
            vec![declarations[0].range(), declarations[1].range()]
        );
        assert_eq!(
            groups[0].implementation().map(FunctionDecl::range),
            Some(declarations[2].range())
        );

        // A group with no bodyless declaration still exists at the syntax layer;
        // callers decide whether it is callable.
        let implementations = functions("function g() {}\nfunction g() {}");
        let groups = overload_groups(&implementations);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].signatures().count(), 0);
        assert_eq!(
            groups[0].implementation().map(FunctionDecl::range),
            Some(implementations[0].range())
        );

        // Anonymous functions form no group; a distinct name starts a new one.
        let mixed = functions("function h() {}\nexport default function() {}\nfunction i() {}");
        let groups = overload_groups(&mixed);
        assert_eq!(
            groups
                .iter()
                .map(|group| group.name().to_string())
                .collect::<Vec<_>>(),
            ["h", "i"].map(str::to_string)
        );
    }

    #[test]
    fn declaration_spaces_classify_the_cst_kinds() {
        assert_eq!(
            DeclarationSpaces::for_kind(SyntaxKind::FunctionDeclaration),
            DeclarationSpaces::VALUE
        );
        assert_eq!(
            DeclarationSpaces::for_kind(SyntaxKind::VariableDeclaration),
            DeclarationSpaces::VALUE
        );
        assert_eq!(
            DeclarationSpaces::for_kind(SyntaxKind::InterfaceDeclaration),
            DeclarationSpaces::TYPE
        );
        for kind in [SyntaxKind::ClassDeclaration, SyntaxKind::StructDeclaration] {
            let spaces = DeclarationSpaces::for_kind(kind);
            assert!(spaces.contains(DeclarationSpaces::VALUE | DeclarationSpaces::TYPE));
            assert!(!spaces.contains(DeclarationSpaces::NAMESPACE));
        }
        let enum_spaces = DeclarationSpaces::for_kind(SyntaxKind::EnumDeclaration);
        assert!(enum_spaces.contains(
            DeclarationSpaces::VALUE | DeclarationSpaces::TYPE | DeclarationSpaces::NAMESPACE
        ));
        let namespace = DeclarationSpaces::for_kind(SyntaxKind::NamespaceDeclaration);
        assert!(namespace.contains(DeclarationSpaces::VALUE | DeclarationSpaces::NAMESPACE));
        assert!(!namespace.contains(DeclarationSpaces::TYPE));
        assert!(
            DeclarationSpaces::for_kind(SyntaxKind::TypeAliasDeclaration)
                == DeclarationSpaces::TYPE
        );
        assert!(DeclarationSpaces::for_kind(SyntaxKind::SourceFile).is_empty());
    }

    /// A node of `kind` anywhere in the parsed file, with the cursor position
    /// `parse` gives it (these tests read structure, not absolute positions).
    fn node_of(source: &str, kind: SyntaxKind) -> NodeRef {
        let parsed = parse(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        node_of_green(&parsed.green, kind)
    }

    /// The recovered-shape helper: a truncated source still has to expose the
    /// partial view, so the parser's diagnostic is expected here.
    fn node_of_recovered(source: &str, kind: SyntaxKind) -> NodeRef {
        let parsed = parse(source);
        node_of_green(&parsed.green, kind)
    }

    fn node_of_green(root: &GreenNode, kind: SyntaxKind) -> NodeRef {
        fn find(root: &GreenNode, kind: SyntaxKind, start: u32) -> Option<(GreenNode, u32)> {
            if root.kind() == kind {
                return Some((root.clone(), start));
            }
            let mut cursor = start;
            for child in root.children() {
                let length = u32::from(child.text_len());
                if let GreenElement::Node(node) = child
                    && let Some(found) = find(&node, kind, cursor)
                {
                    return Some(found);
                }
                cursor += length;
            }
            None
        }
        let (node, start) = find(root, kind, 0).expect("the requested node kind");
        NodeRef::new(&node, TextPosition::new(start))
    }

    fn source_of(source: &str, range: TextRange) -> &str {
        &source[u32::from(range.start()) as usize..u32::from(range.end()) as usize]
    }

    /// The class-expression and flat-header accessors added for the occurrence
    /// index: a closed list, the partial recovered list, and the
    /// heritage entry's type-argument groups.
    #[test]
    fn class_expression_headers_expose_lists_and_heritage_type_arguments() {
        let source = concat!(
            "const C = class<T extends Base = Other> extends Box<T> ",
            "implements Iface<T>, Other {};",
        );
        let expression = ClassExpression::cast(node_of(source, SyntaxKind::ClassExpression))
            .expect("a class expression");
        let params = expression.type_parameters();
        assert!(params.is_closed());
        assert_eq!(
            source_of(source, params.range().expect("a list")),
            "<T extends Base = Other>"
        );
        let heritage = expression.heritage();
        assert_eq!(
            heritage
                .iter()
                .map(HeritageEntry::relation)
                .collect::<Vec<_>>(),
            [
                HeritageRelation::Extends,
                HeritageRelation::Implements,
                HeritageRelation::Implements,
            ]
        );
        assert_eq!(
            heritage[0]
                .type_argument_ranges()
                .iter()
                .map(|range| source_of(source, *range))
                .collect::<Vec<_>>(),
            ["<T>"]
        );
        assert_eq!(
            heritage[1]
                .type_argument_ranges()
                .iter()
                .map(|range| source_of(source, *range))
                .collect::<Vec<_>>(),
            ["<T>"]
        );
        assert!(heritage[2].type_argument_ranges().is_empty());

        // An unnamed generic expression is the shape the declaration view
        // cannot answer; the expression view must.
        let source = "const C = class<T> extends Box<T> { v!: T };";
        let expression = ClassExpression::cast(node_of(source, SyntaxKind::ClassExpression))
            .expect("a class expression");
        assert!(expression.type_parameters().is_closed());
        assert_eq!(
            source_of(
                source,
                expression.type_parameters().range().expect("a list")
            ),
            "<T>"
        );

        // A recovered list exposes its partial run and says it is not closed,
        // so a consumer never treats `<T` as a type-parameter group.
        let source = "class C<T extends Base";
        let declaration =
            ContainerDecl::cast(node_of_recovered(source, SyntaxKind::ClassDeclaration))
                .expect("a class declaration");
        let params = declaration.header_type_parameters();
        assert!(!params.is_closed());
        assert_eq!(
            source_of(source, params.range().expect("a partial list")),
            "<T extends Base"
        );
    }

    /// The historical projection is deliberately trivia-sensitive: the old
    /// occurrence reader required `<` to be the next direct token after the
    /// name, while the normal view skips a comment.
    #[test]
    fn the_flat_header_projection_keeps_the_historical_adjacency_rule() {
        let source = "class C /*c*/ <T> {}";
        let declaration = ContainerDecl::cast(node_of(source, SyntaxKind::ClassDeclaration))
            .expect("a class declaration");
        assert!(declaration.type_parameters().is_closed());
        assert!(declaration.header_type_parameters().is_empty());
    }
}
