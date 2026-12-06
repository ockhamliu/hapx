//! Typed statement/item stream.
//!
//! A statement list — a module, a block, a function body — is the binder's
//! outer iteration: scopes are opened per statement, declarations are read off
//! them, and the callables among them are where parameters bind. The
//! compatibility outline ([`crate::ast::Module`]) is that iteration today; this
//! module is the typed destination for it.
//!
//! The views here are **node projections only**: they name the statement kinds
//! ([`crate::SyntaxKind::is_statement`]) and the callable kinds
//! ([`crate::typed_ast::declarations::Callable`]) and hand out positioned
//! handles into the one green tree. They do not compute names, signatures or
//! scopes — those stay in the consumers — and they do not keep a second item
//! list beside the CST. An element is cast from the node it already is, so a
//! consumer can enumerate statements of a file without materialising the
//! outline's per-item facts.
//!
//! [`SourceFile::callables`] is the callable projection of the same stream: the
//! binder's parameter scope needs every callable in the file, including the
//! ones written in expression position (an arrow in a declarator initializer, a
//! method inside a class expression), so the walk descends through the whole
//! tree rather than stopping at statement boundaries.
//!
//! # What the parser makes a statement, and what it does not
//!
//! The stream is **the statement nodes the parser produced**, and the parser
//! does not spell every expression statement the same way:
//!
//! * a **top-level** expression statement is an
//!   [`SyntaxKind::ExpressionStatement`] node and is a [`Statement`];
//! * a **nested call-shaped** expression statement (`function f() { g(); }`) is
//!   the bare [`SyntaxKind::CallExpression`] node — the parser abandons the
//!   `ExpressionStatement` wrapper for that shape and records the outline item
//!   as `ItemKind::Call` — so it is **not** a [`Statement`] here;
//! * every other nested expression statement (`function f() { x = 1; }`) is an
//!   `ExpressionStatement` and is a [`Statement`].
//!
//! A control statement's head expression is a direct child node too
//! ([`SyntaxKind::IfStatement`]'s condition); it is not a statement and does
//! not appear in [`Statement::statements`]. The compatibility outline keeps its
//! `Call` / `Statement` / `Expression` items for the expression layer.

use super::declarations::{Callable, NodeRef};
use super::{AstNode, Declaration, SourceFile};
use crate::TokenKind;
use crate::green::{GreenElement, GreenNode};
use crate::kind::SyntaxKind;
use crate::text::{TextPosition, TextRange};
use crate::tree::children_with_ranges;

/// One element of a statement list: a statement, a declaration, or the
/// module-level `export = …` assignment (which is neither, but is an item).
#[derive(Debug, Clone)]
pub struct Statement {
    node: NodeRef,
}

impl Statement {
    /// The positioned cast; `None` for any node a statement list cannot hold.
    pub fn at(node: NodeRef) -> Option<Self> {
        is_item_kind(node.syntax().kind()).then_some(Self { node })
    }

    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }

    pub fn kind(&self) -> SyntaxKind {
        self.node.syntax().kind()
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    /// The declaration view of this item, for the kinds that declare one.
    pub fn declaration(&self) -> Option<Declaration> {
        Declaration::cast(self.node.syntax())
    }

    /// The callable view of this item, when the statement is a function
    /// declaration, function expression, or arrow function.
    pub fn callable(&self) -> Option<Callable> {
        Callable::at(self.node.clone())
    }

    /// The block view of this item, when the statement is a `{ … }` block.
    pub fn block(&self) -> Option<BlockStatement> {
        BlockStatement::at(self.node.clone())
    }

    /// The statements this item **directly** contains in its own right: a
    /// block's body, a control statement's bodies and handlers, a `switch`'s
    /// cases, a class body's members.
    ///
    /// These are the CST's direct statement children, in source order. A
    /// callable body has two shapes, and this projection keeps them distinct:
    /// a `function` declaration's or class/struct method's body is **flat** —
    /// its statements are direct children of the callable node — while an
    /// **object-literal method**'s body is one [`SyntaxKind::BlockStatement`]
    /// child whose own [`statements`](Self::statements) are the body's entries
    /// (`parse_braced_body` builds that block; `parse_function` does not). A
    /// nested body that hangs off an *expression* inside the item (an arrow
    /// used as an initializer) is not a statement of this item and does not
    /// appear; [`callables`] is the projection that reaches those.
    pub fn statements(&self) -> Vec<Statement> {
        statement_children(&self.node)
    }
}

/// A `{ … }` block statement.
#[derive(Debug, Clone)]
pub struct BlockStatement {
    node: NodeRef,
}

impl BlockStatement {
    pub fn at(node: NodeRef) -> Option<Self> {
        (node.syntax().kind() == SyntaxKind::BlockStatement).then_some(Self { node })
    }

    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    /// The block's statements, in source order.
    pub fn statements(&self) -> Vec<Statement> {
        statement_children(&self.node)
    }

    /// The block's **brace span**: from its opening `{` through the node's
    /// end.
    ///
    /// A class-body `static { … }` block is a `BlockStatement` whose node
    /// starts at the `static` keyword, while the block the scope binder has
    /// always covered starts at the brace. Every other block starts at its
    /// own `{`, so this is the node's range for them.
    pub fn body_range(&self) -> TextRange {
        let open = self
            .node
            .elements()
            .tokens()
            .find(|(_, token)| token.kind() == SyntaxKind::Token(TokenKind::LBrace))
            .map(|(_, token)| token.range().start());
        match open {
            Some(start) => TextRange::new(start, self.node.range().end()),
            None => self.node.range(),
        }
    }
}

impl SourceFile {
    /// The file's top-level items, in source order: the module statement list.
    pub fn statements(&self) -> Vec<Statement> {
        statement_children(&NodeRef::new(&self.syntax, TextPosition::default()))
    }

    /// Every callable in the file, in source order.
    ///
    /// This is the binder's declaration stream for signatures: function
    /// declarations and member-position methods, function expressions, and
    /// arrow functions, wherever the grammar wrote them — including the ones
    /// nested in an expression (an initializer's arrow, a class expression's
    /// method). Each view carries its absolute range, so a consumer pairs it
    /// with the outline item it came from by source position rather than by a
    /// second item list.
    pub fn callables(&self) -> Vec<Callable> {
        callables(&self.syntax)
    }
}

/// Every callable under `root`, in source order.
///
/// The root need not be a [`SourceFile`]: a parse's green tree is the usual
/// input, but the walk only asks for callable node kinds, so a caller holding
/// another root (or a subtree) gets that subtree's callables rather than a
/// panic. Depth-first left-to-right gives document order; each level reads the
/// child ranges through the shared cursor ([`children_with_ranges`]), so no
/// position is re-derived from token text.
pub fn callables(root: &GreenNode) -> Vec<Callable> {
    let mut callables = Vec::new();
    let mut stack = vec![(root.clone(), TextPosition::default())];
    while let Some((node, start)) = stack.pop() {
        if let Some(callable) = Callable::at(NodeRef::new(&node, start)) {
            callables.push(callable);
        }
        let mut children: Vec<(GreenNode, TextPosition)> = Vec::new();
        for (child, range) in children_with_ranges(&node, start) {
            if let GreenElement::Node(child) = child {
                children.push((child, range.start()));
            }
        }
        // Depth-first, left-to-right: push in reverse so the pop order is
        // document order.
        stack.extend(children.into_iter().rev());
    }
    callables
}

/// Whether a node kind can be an element of a statement list.
fn is_item_kind(kind: SyntaxKind) -> bool {
    kind.is_statement()
        || kind.is_declaration()
        // `export = <expression>;`: an item that is neither a statement nor a
        // declaration, but the module list holds it.
        || kind == SyntaxKind::ExportAssignment
}

/// The direct statement children of `node`, in source order.
fn statement_children(node: &NodeRef) -> Vec<Statement> {
    let mut statements = Vec::new();
    for (child, range) in children_with_ranges(node.syntax(), node.range().start()) {
        if let GreenElement::Node(child) = child
            && let Some(statement) = Statement::at(NodeRef::new(&child, range.start()))
        {
            statements.push(statement);
        }
    }
    statements
}
