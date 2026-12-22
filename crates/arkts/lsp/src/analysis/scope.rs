//! Binder: turns a parsed module into scopes with symbols, reporting
//! declaration/binder diagnostics (duplicate names, missing names).
//!
//! Scope model (gap plan §7.5, P3 binder): the returned [`Scope`] is the
//! module scope; function bodies, blocks, control-flow statements (with
//! their for-heads), and catch clauses are bound as nested [`Scope`]s in
//! [`Scope::child_scopes`] (recursively). The [`Symbol`]
//! children attached to body-bearing declarations (struct/class/interface/
//! enum/annotation/namespace members) stay the document-symbol projection and
//! are unchanged; function bodies never attach symbols to the function's
//! [`Symbol::children`] so the outline is stable. An **object literal**'s
//! methods are the one *value* member projection: the parser hands the literal
//! to the declarator that holds it as an `ObjectLiteral` container, and this
//! binder attaches each of its named methods to that declarator as a
//! [`SymbolKind::Function`] child — the class method's own kind and path, so
//! hover's in-file token channel, completion's ambient list, rename's
//! renameable set and the navigation identity axis all see one declaration
//! Those method bodies open `FunctionBody` scopes like any other
//! method's, with the body's own declarations bound inside them; the method
//! *name* is a member, never a lexical binding.
//!
//! The tree's **structure** — which scopes open, their spans, their child
//! order — is read from the green tree's statement and callable nodes; the
//! declaration facts inside them come through [`OutlineItems`], the parser
//! adapter that registers them item by item.

use std::collections::HashMap;

use crate::analysis::{
    Diagnostic,
    diagnostics::{DiagnosticCode, Severity},
    item_tree::ImportBinding,
    symbol::{Namespace, Symbol, SymbolKind},
    type_body::{MemberRole, has_member_body, member_role_of_item, opens_member_scopes},
};
use crate::syntax::ParseOutput;
use crate::syntax::SyntaxKind;
use crate::syntax::ast::{AccessorKind, Item, ItemKind, Module};
use crate::syntax::green::GreenElement;
use crate::syntax::tree::children_with_ranges;
use crate::syntax::typed_ast::BindingPattern;
use crate::syntax::typed_ast::declarations::{Callable, ClassExpression, ContainerDecl, NodeRef};
use crate::syntax::typed_ast::module_decls::ModuleDecl;
use crate::syntax::typed_ast::statements::{BlockStatement, Statement};
use crate::text::{TextPosition, TextRange};

/// What a [`Scope`] represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeKind {
    /// The module top level.
    Module,
    /// A function body (`function f() { ... }`): parameters and statements
    /// share one scope for redeclaration reporting, while lexical lookup
    /// keeps the two apart — inside the signature region only the signature's
    /// own bindings answer ([`SignatureScope`]).
    FunctionBody,
    /// A bare `{ ... }` block statement, or a control statement's own scope
    /// (if/while/do/switch/try/with) when the statement declares no
    /// bindings of its own.
    Block,
    /// A `for` head that declares bindings (`for (let i = 0; ...)`,
    /// `for (const item of items)`): the declared names live in this scope,
    /// and the loop body nests inside it, so two loops in one function can
    /// both declare `i` without conflicting while the body may legally
    /// shadow the head.
    For,
    /// A `catch (param) { ... }` clause: the binding parameter lives in
    /// this scope and the handler block nests inside it.
    Catch,
}

/// The signature region of a function-body [`Scope`].
///
/// The region spans the type parameter list, the parameter list, and the
/// return type annotation — everything between the first type parameter (or
/// the opening parenthesis) and the body's brace. Those positions already see
/// the function's own bindings (a default value reads an earlier parameter, a
/// return type reads a type parameter), but they must **not** see the
/// declarations of the body they precede: TypeScript keeps the parameter
/// environment and the body's lexical environment apart, so
/// `const x = 1; function f(y = x) { let x = 2; }` resolves the default's `x`
/// to the module `const`, not to the later `let`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignatureScope {
    /// The signature's own span (from the first type parameter or the
    /// parameter list through the start of the body).
    pub range: TextRange,
    /// How many leading [`Scope::symbols`] entries the signature declares —
    /// the type parameters and parameters, in source order. A lookup inside
    /// [`SignatureScope::range`] is bounded to `symbols[..symbols_count]`.
    pub symbols_count: usize,
}

/// A module-level scope with its nested symbols.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// What this scope is (module, function body, or block).
    pub kind: ScopeKind,
    /// Source span covered by this scope for lexical lookup. Nested statement
    /// scopes cover their braces; a function-body scope additionally covers
    /// its signature — the type parameter list and the parameter list, where
    /// a default value or a type annotation may already use the function's own
    /// bindings — so the parameters' declaration tokens resolve too.
    pub range: TextRange,
    /// The brace body this scope was opened for (function bodies only): the
    /// span [`crate::analysis::def_map::link_scopes`] matches against the
    /// ItemTree's declaration bodies. Plain blocks and the module scope keep
    /// `None` (`range` is their body).
    pub body_range: Option<TextRange>,
    /// The signature region of a function body, where only the signature's
    /// own bindings are visible ([`SignatureScope`]); `None` for every other
    /// scope kind.
    pub signature: Option<SignatureScope>,
    pub symbols: Vec<Symbol>,
    pub errors: Vec<Diagnostic>,
    /// Nested statement scopes (function bodies and blocks) that hang
    /// directly off this scope, in source order.
    pub child_scopes: Vec<Scope>,
    /// The ItemTree declaration owning this scope (task N3 binder bridge):
    /// a function body's owner is its function's [`LocalId`], set by
    /// [`crate::analysis::def_map::link_scopes`] after lowering; the module
    /// scope and plain blocks stay unowned.
    pub owner: Option<crate::analysis::item_tree::LocalId>,
}

impl Scope {
    /// The symbols this scope offers to a lookup at `position`: the whole
    /// symbol list, except inside a function body's signature region.
    ///
    /// There the signature's own declarations (type parameters and
    /// parameters) are in lexical scope, plus the body's *function
    /// declarations*: TypeScript hoists a function declaration into the
    /// function scope proper, which is the enclosing scope of the parameter
    /// environment, so `function f(cb = helper) { function helper() {…} }`
    /// resolves the default to the body function (probed: DevEco
    /// `standardIndex.js` answers `refs=[0:16, 1:11]`). Everything else the
    /// body declares — `let`/`const`/`var`, classes, type declarations — is
    /// block-scoped to the body and stays invisible to the signature, which
    /// is what keeps `const x = 1; function f(y = x) { let x = 2; }` on the
    /// module `const`.
    pub fn symbols_at(&self, position: TextPosition) -> impl Iterator<Item = &Symbol> + '_ {
        let signature = self
            .signature
            .filter(|signature| signature.range.contains(position));
        let bound = match signature {
            Some(signature) => signature.symbols_count.min(self.symbols.len()),
            None => self.symbols.len(),
        };
        self.symbols
            .iter()
            .enumerate()
            .filter_map(move |(index, symbol)| {
                (index < bound || signature.is_some() && symbol.kind == SymbolKind::Function)
                    .then_some(symbol)
            })
    }
}

/// The file's callables in source order: the typed signature source the frozen
/// signature oracle resolves by source position (`mod tests`). Production reads
/// a callable from the node it already has ([`Callable::at`]), so the index is
/// test-only.
///
/// The outline item and the typed callable are the same node seen twice — the
/// parser emits both from one marker — so their **start** is the join key, and
/// it is exact even on recovered input where a green node's end can absorb the
/// trivia an outline item's range does not. The list is in source order, so a
/// lookup is a binary search on the start rather than a tree walk per item:
/// the binder visits every callable once and asks for the view it already has.
#[cfg(test)]
struct CallableViews {
    callables: Vec<Callable>,
}

#[cfg(test)]
impl CallableViews {
    /// The file's callables, read from the green root itself.
    ///
    /// The walk ([`statements::callables`]) asks only for callable node kinds,
    /// so a green root that is not a `SourceFile` — [`ParseOutput::new`]
    /// accepts any node — still answers its callables instead of tripping an
    /// invariant the binder cannot enforce.
    fn of(parsed: &ParseOutput) -> Self {
        Self {
            callables: crate::syntax::typed_ast::statements::callables(&parsed.green),
        }
    }

    /// The callable that starts at `start`, when the item at that offset is
    /// one.
    fn at(&self, start: TextPosition) -> Option<&Callable> {
        let index = self
            .callables
            .partition_point(|callable| callable.range().start() < start);
        self.callables
            .get(index)
            .filter(|callable| callable.range().start() == start)
    }
}

/// The parser's compatibility outline, indexed by the start position of the
/// syntax node each item projects.
///
/// The binder's **structure** now comes from the green tree's typed statement
/// and callable streams; this index supplies the **declaration facts** those
/// streams deliberately do not model. The parser emits one item per syntax node
/// start, so the join key is the node's start — the same key
/// [`callable_views`](CallableViews) uses for signatures, and it is exact even
/// where a recovered node's end absorbs trivia an item's range does not
/// (a recovered item may have no node, and a declarator range can start inside
/// its node).
///
/// What the adapter answers, and why the typed views cannot:
///
/// * **symbol facts** — a declaration's name, name span, kind and decorator
///   names (`bind_member_symbol`). The views expose the same spellings, but
///   the binder must keep answering the *parser's* name for recovery shapes
///   (a destructurd catch target, a declarator whose name the parser
///   recovered), which is a parser fact;
/// * **the attachment list** — the arrows, function expressions and class
///   expressions the parser recorded on an item. The parser attaches an
///   expression-position body to the innermost *item being built*
///   (`Parser`'s nested-body frame), so the owner is not derivable from the
///   CST nesting: `while (a) foo(() => {})` records the arrow on the `while`
///   item, `function f() { foo(() => {}) }` records it on the `foo` item.
///   Reproducing that frame in the binder would be a second parser fact;
///   the outline is the parser's own record, so it stays the adapter's
///   subject;
/// * **member lists** — type-body members (`bind_type_body_scopes`) and
///   declarator lists (`bind_declarators`), whose recovery
///   entries (a nameless declarator per destructured leaf, an
///   `ObjectLiteral` container per literal initializer) are parser
///   projections.
struct OutlineItems<'a> {
    root: NodeRef,
    by_start: HashMap<u32, &'a Item>,
}

impl<'a> OutlineItems<'a> {
    fn of(root: NodeRef, module: &'a Module) -> Self {
        fn walk<'a>(items: &'a [Item], out: &mut HashMap<u32, &'a Item>) {
            for item in items {
                out.entry(u32::from(item.range.start())).or_insert(item);
                walk(&item.members, out);
            }
        }
        let mut by_start = HashMap::new();
        walk(&module.items, &mut by_start);
        Self { root, by_start }
    }

    fn item_at(&self, range: TextRange) -> Option<&'a Item> {
        self.by_start.get(&u32::from(range.start())).copied()
    }

    /// The node whose own range is exactly `range`, when the green tree has
    /// one. [`NodeRef::descendant_at`] descends one child per level, so the
    /// cost is the tree depth.
    fn node_at(&self, range: TextRange) -> Option<NodeRef> {
        self.root.descendant_at(range)
    }
}

/// The direct child nodes of `node`, in source order.
fn child_nodes(node: &NodeRef) -> Vec<NodeRef> {
    children_with_ranges(node.syntax(), node.range().start())
        .into_iter()
        .filter_map(|(child, range)| match child {
            GreenElement::Node(child) => Some(NodeRef::new(&child, range.start())),
            GreenElement::Token(_) => None,
        })
        .collect()
}

/// Whether a node kind is an element of a statement list in the parser's item
/// projection.
///
/// This is [`SyntaxKind::is_statement`] plus declarations, `export =`, and the
/// **bare call-shaped expression statement**: the parser writes that one shape
/// as a `CallExpression` node without the `ExpressionStatement` wrapper
/// (lexically: an identifier immediately followed by `(`), and records it as
/// an item. Every other expression statement is wrapped and therefore already
/// a statement. The typed [`Statement`](statements::Statement) view keeps the
/// bare shape out on purpose (§29 documents the boundary); the binder needs
/// it because the parser gives it an item — a call item with an attached body
/// opens a block scope.
fn is_list_element(node: &NodeRef) -> bool {
    Statement::at(node.clone()).is_some() || node.syntax().kind() == SyntaxKind::CallExpression
}

/// A statement list's elements: a module's, a block's, a callable's flat body,
/// a `case` body's.
///
/// The zero-width `BlockStatement` the parser writes as a **missing body**
/// marker is not a statement of its own (the outline leaves it out of the
/// item's members too), so it is filtered here.
fn list_entries(node: &NodeRef) -> Vec<NodeRef> {
    child_nodes(node)
        .into_iter()
        .filter(is_list_element)
        .filter(|child| {
            !BlockStatement::at(child.clone()).is_some_and(|block| block.range().is_empty())
        })
        .collect()
}

/// The statement entries a control statement owns as its structural members:
/// its branch/handler/body statements in source order.
///
/// Two parser flattenings are reproduced here because they are *scoping* facts,
/// not attachment facts:
///
/// * a `SwitchCase` opens no scope — its statements are members of the
///   `switch`'s own scope (sibling cases share it, so a `let` in two cases is
///   one redeclaration);
/// * a `FinallyClause` opens no scope either — the parser records its block as
///   a member of the `try` statement, so the block scope hangs directly off
///   the `try`'s block scope.
///
/// An inline (non-block) body is an expression node and is not a statement; its
/// attached bodies are recorded on the control item and reached through the
/// adapter.
fn statement_children(node: &NodeRef) -> Vec<NodeRef> {
    let mut out = Vec::new();
    for child in child_nodes(node) {
        match child.syntax().kind() {
            SyntaxKind::SwitchCase | SyntaxKind::FinallyClause => {
                out.extend(statement_children(&child));
            }
            _ if Statement::at(child.clone()).is_some() => out.push(child),
            _ => {}
        }
    }
    out
}

/// Whether a CST node kind is a **type body** whose members open scopes.
///
/// The outline-side predicate is [`opens_member_scopes`]; the node kinds here
/// are that predicate's members (`class`/`struct`/`interface`/`@interface`/
/// `enum`; a namespace body is excluded by the documented deferral).
fn opens_member_scope_nodes(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::ClassDeclaration
            | SyntaxKind::StructDeclaration
            | SyntaxKind::InterfaceDeclaration
            | SyntaxKind::AnnotationDeclaration
            | SyntaxKind::EnumDeclaration
    )
}

/// A type body's brace span, read through the typed container views.
fn type_body_range(node: &NodeRef) -> Option<TextRange> {
    if let Some(decl) = ContainerDecl::cast(node.clone()) {
        return decl.body_range();
    }
    if let Some(decl) = ModuleDecl::cast(node.clone()) {
        return decl.body_range();
    }
    if let Some(expression) = ClassExpression::cast(node.clone()) {
        return expression.body().map(|body| body.range());
    }
    None
}

/// A callable's signature and body scopes share their parameter bindings.
/// Bodyless declarations keep the bindings inside the written signature.
fn callable_body_scope(node: &NodeRef, item: &Item, items: &OutlineItems) -> Option<Scope> {
    let callable = Callable::at(node.clone());
    let body = item.body_range;
    let end = match body {
        Some(body) => body.end(),
        None => bodyless_signature_end(item, callable.as_ref())?,
    };
    // Presence and endpoints stay the parser's: a recovered empty body is a
    // zero-width span whose position the green node's trivia does not carry
    // (§29 registered the body endpoint as the outline's). What the typed
    // stream owns is everything *inside* the body.
    let signature_end = body.map_or(end, |body| body.start());
    let signature = signature_scope_range(item, callable.as_ref(), signature_end);
    let mut scope = Scope {
        kind: ScopeKind::FunctionBody,
        range: TextRange::new(signature.start().min(signature_end), end.max(signature_end)),
        body_range: body,
        signature: None,
        symbols: Vec::new(),
        errors: Vec::new(),
        child_scopes: Vec::new(),
        owner: None,
    };
    let mut seen = HashMap::new();
    bind_parameters(item, callable.as_ref(), &mut scope, &mut seen);
    scope.signature = Some(SignatureScope {
        range: signature,
        symbols_count: scope.symbols.len(),
    });
    if body.is_some() {
        bind_scope_members(node, Some(item), items, &mut scope, &mut seen);
        hoist_vars(&mut scope);
    }
    Some(scope)
}

/// The written end of a bodyless signature. When recovery consumed the rest of
/// the file without finding `)`, the outline's item end covers statements that
/// are not part of the signature. Stop after the last declared parameter
/// instead so those recovered statements keep their enclosing lookup.
fn bodyless_signature_end(item: &Item, callable: Option<&Callable>) -> Option<TextPosition> {
    let signature = item.signature.as_ref()?;
    let item_end = item.range.end();
    let parameters = callable.and_then(Callable::parameters);
    if let Some(body_start) = parameters
        .as_ref()
        .and_then(|parameters| parameters.unclosed_body_start())
    {
        return Some(body_start);
    }
    if parameters
        .as_ref()
        .is_some_and(|parameters| parameters.is_closed())
        && signature.parameters_range.end() < item_end
    {
        return Some(item_end);
    }
    let parameter_start = signature.parameters_range.start();
    let end = signature
        .parameters
        .iter()
        .map(|parameter| parameter.range.end())
        .chain(
            signature
                .type_parameters
                .iter()
                .map(|parameter| parameter.name_range.end()),
        )
        .max()
        .unwrap_or(parameter_start);
    Some(
        TextPosition::from(u32::from(parameter_start) + 1)
            .max(end)
            .min(item_end),
    )
}

/// Bind a statement-level scope from its **syntax node**, with the outline item
/// the adapter finds at that node supplying declaration facts.
fn bind_statement_scope(
    node: &NodeRef,
    item: Option<&Item>,
    items: &OutlineItems,
) -> Option<Scope> {
    // The parser's *item presence* gates every scope opening: a control
    // statement whose body/handler recovery produced no member item (a bare
    // `try`, an `if (a)` with no body) opens no scope in the outline, and the
    // outline's body/handler attachment is the registered adapter. What the
    // scope then contains is the typed stream's.
    let item = item?;
    match node.syntax().kind() {
        // A class expression's body binds nothing but the expression's own
        // name, exactly like a class declaration's: the members stay off every
        // lookup path while their bodies open function scopes here.
        SyntaxKind::ClassExpression => {
            let body = item.body_range?;
            let mut scope = Scope {
                kind: ScopeKind::Block,
                range: node.range(),
                body_range: Some(body),
                signature: None,
                symbols: Vec::new(),
                errors: Vec::new(),
                child_scopes: bind_type_body_scopes(item, node, items),
                owner: None,
            };
            if let Some(name) = item.name.as_deref() {
                let name_range = item.name_range.unwrap_or(item.range);
                scope.symbols.push(Symbol {
                    name: name.to_string(),
                    kind: SymbolKind::Class,
                    range: item.range,
                    name_range,
                    identity: name_range,
                    children: Vec::new(),
                    decorators: Vec::new(),
                });
            }
            Some(scope)
        }
        SyntaxKind::FunctionDeclaration
        | SyntaxKind::FunctionExpression
        | SyntaxKind::ArrowFunctionExpression => callable_body_scope(node, item, items),
        SyntaxKind::BlockStatement => {
            let mut scope = Scope {
                kind: ScopeKind::Block,
                // The brace body, not the node: a class-body `static { … }`
                // block's node starts at the keyword, while the scope has
                // always started at `{` (the outline's `body_range`).
                range: BlockStatement::at(node.clone())
                    .map(|block| block.body_range())
                    .unwrap_or_else(|| node.range()),
                body_range: None,
                signature: None,
                symbols: Vec::new(),
                errors: Vec::new(),
                child_scopes: Vec::new(),
                owner: None,
            };
            let mut seen = HashMap::new();
            bind_scope_members(node, Some(item), items, &mut scope, &mut seen);
            Some(scope)
        }
        SyntaxKind::ForStatement | SyntaxKind::ForInStatement | SyntaxKind::ForOfStatement => {
            if item.members.is_empty() {
                return None;
            }
            let mut scope = Scope {
                kind: ScopeKind::For,
                range: node.range(),
                body_range: None,
                signature: None,
                symbols: Vec::new(),
                errors: Vec::new(),
                child_scopes: Vec::new(),
                owner: None,
            };
            let mut seen = HashMap::new();
            bind_scope_members(node, Some(item), items, &mut scope, &mut seen);
            Some(scope)
        }
        SyntaxKind::CatchClause => {
            if item.members.is_empty() {
                return None;
            }
            // A destructured clause has no single name, and the historical
            // binder keyed the scope kind on the name: `catch ({ message })`
            // opens a plain block, not a catch scope. The targets still bind
            // as parameters (below), so the tree keeps that shape exactly.
            let named = item.name.is_some();
            let mut scope = Scope {
                kind: if named {
                    ScopeKind::Catch
                } else {
                    ScopeKind::Block
                },
                range: node.range(),
                body_range: None,
                signature: None,
                symbols: Vec::new(),
                errors: Vec::new(),
                child_scopes: Vec::new(),
                owner: None,
            };
            let mut seen = HashMap::new();
            // The catch binding is the outline's: the parser records a
            // destructured parameter's targets as nameless expression members,
            // and only it knows which of them its recovery produced.
            bind_catch_parameter(item, &mut scope, &mut seen);
            bind_catch_targets(Some(item), &mut scope, &mut seen);
            bind_scope_members(node, Some(item), items, &mut scope, &mut seen);
            Some(scope)
        }
        SyntaxKind::IfStatement
        | SyntaxKind::WhileStatement
        | SyntaxKind::DoWhileStatement
        | SyntaxKind::SwitchStatement
        | SyntaxKind::TryStatement
        | SyntaxKind::WithStatement => {
            if item.members.is_empty() {
                return None;
            }
            let mut scope = Scope {
                kind: ScopeKind::Block,
                range: node.range(),
                body_range: None,
                signature: None,
                symbols: Vec::new(),
                errors: Vec::new(),
                child_scopes: Vec::new(),
                owner: None,
            };
            let mut seen = HashMap::new();
            bind_scope_members(node, Some(item), items, &mut scope, &mut seen);
            Some(scope)
        }
        _ => {
            // Every other statement the parser attached an expression body to
            // is a *block scope without a brace*: the outline records it as a
            // statement item whose members are the attached arrows, and the
            // binder opens the block so those bodies hang off the scope that
            // owns the statement. A labeled statement is one of these — its
            // own nested statements stay out of the outline (the parser
            // records no members for them), so this arm must not descend.
            let item = Some(item).filter(|item| {
                !item.members.is_empty()
                    && matches!(
                        item.kind,
                        ItemKind::Statement | ItemKind::Call | ItemKind::Expression
                    )
            })?;
            let mut scope = Scope {
                kind: ScopeKind::Block,
                range: node.range(),
                body_range: None,
                signature: None,
                symbols: Vec::new(),
                errors: Vec::new(),
                child_scopes: Vec::new(),
                owner: None,
            };
            let mut seen = HashMap::new();
            bind_scope_members(node, Some(item), items, &mut scope, &mut seen);
            Some(scope)
        }
    }
}

/// The binding targets of a destructured `catch (…)` parameter, as the parser
/// recorded them: nameless expression members of the catch item, bound as
/// parameters.
fn bind_catch_targets(
    item: Option<&Item>,
    scope: &mut Scope,
    seen: &mut HashMap<String, BindingClass>,
) {
    let Some(item) = item else { return };
    for member in &item.members {
        let Some(name) = member
            .name
            .as_deref()
            .filter(|_| member.kind == ItemKind::Expression)
        else {
            continue;
        };
        let name_range = member.name_range.unwrap_or(member.range);
        let symbol = Symbol {
            name: name.to_string(),
            kind: SymbolKind::Parameter,
            range: member.range,
            name_range,
            identity: name_range,
            children: Vec::new(),
            decorators: Vec::new(),
        };
        record_binding(&symbol, scope.kind, seen, &mut scope.errors);
        scope.symbols.push(symbol);
    }
}

/// Hoist the `var` declarations of `scope`'s nested statement scopes into
/// `scope` — the nearest enclosing function body, which is the home of a
/// `var` in JavaScript — and merge every `var` of one name in that home into
/// a single binding.
///
/// `{ var v = 1; } return v;` therefore resolves the outer read to the
/// block's declaration (probed: the reference answers the declaration and the
/// outer read as one occurrence set). The block keeps its own copy: it is the
/// declaration token the caret binds to, and the two copies share one name
/// range, so they are one symbol identity to the navigation features.
///
/// Merging follows the reference's `var`/parameter rule: a `var` binds the
/// *first* same-named `var` or parameter of its home function, whether that
/// declaration sits in the home body itself or in an earlier block. Probed
/// against DevEco `26.0.0.821` `standardIndex.js` (2026-09-19,
/// `/tmp/hapx-probe-a`):
///
/// ```text
/// function f(x: number) { { var x = 1; } return x; }
///   every caret -> refs=[0:11, 1:8, 2:9]   (parameter + block var + read)
/// function f() { { var y = 1; } { var y = 2; } return y; }
///   every caret -> refs=[1:8, 2:8, 3:9]    (both block vars + read)
/// function f(x: number) { var x = 1; return x; }
///   every caret -> refs=[0:11, 1:6, 2:9]
/// ```
///
/// A merged declaration keeps its symbol — the tree stays lossless — but
/// adopts the *identity* (the name range the navigation features key on) of
/// the declaration it merged into, so the caret on either token answers the
/// merged binding and the later token's own entry no longer shadows it.
///
/// Only `var`/`var` and `var`/parameter groups merge. A `var` whose name is
/// already held by a `let`/`const`/`class`/function declaration of the same
/// scope keeps its own identity (that combination is a redeclaration error or
/// a separate binding, never a merge), and a nested clause's `catch`
/// parameter takes no part in the `var` rules at all.
///
/// A nested *function* body is its own `var` home and is not descended into;
/// `let`/`const`/`class`/function declarations stay block-scoped and are never
/// hoisted.
fn hoist_vars(scope: &mut Scope) {
    // The identity of each name this home owes to an earlier `var` or
    // parameter: the home body's own declarations come first (parameters
    // before statements), then the blocks in source order.
    let mut claimed = HashMap::new();
    merge_var_identities(&mut scope.symbols, &mut claimed, true);
    let mut hoisted = Vec::new();
    for child in &mut scope.child_scopes {
        // A nested function body is its own `var` home: its declarations are
        // hoisted into itself, never into the enclosing scope.
        if child.kind != ScopeKind::FunctionBody {
            collect_block_vars(child, &mut claimed, &mut hoisted);
        }
    }
    scope.symbols.extend(hoisted);
}

/// Merge the `var` symbols of one symbol list into the identity of the first
/// same-named `var`/parameter already in `claimed`, claiming the name for the
/// first `var` that has no owner yet.
///
/// `parameters_claim` is set for the *home* scope's own symbol list — a
/// function body's parameters own the variable of their name, and a `var` in
/// that body merges into them. A parameter never merges into anything (two
/// same-named parameters are the parser's duplicate check, and both symbols
/// stay), and a nested clause's `catch` parameter neither claims nor merges.
fn merge_var_identities(
    symbols: &mut [Symbol],
    claimed: &mut HashMap<String, TextRange>,
    parameters_claim: bool,
) {
    for symbol in symbols {
        match symbol.kind {
            SymbolKind::Var => match claimed.get(&symbol.name) {
                Some(identity) => {
                    symbol.name_range = *identity;
                    symbol.identity = *identity;
                }
                None => {
                    claimed.insert(symbol.name.clone(), symbol.name_range);
                }
            },
            SymbolKind::Parameter if parameters_claim => {
                claimed
                    .entry(symbol.name.clone())
                    .or_insert(symbol.name_range);
            }
            _ => {}
        }
    }
}

/// The `var` declarations of one nested statement scope: claim their names
/// for the home (the first declaration of a name is the one the home hoists)
/// and collect the hoisted copies. A `var` that merged into an earlier
/// declaration of the home is not hoisted again.
fn collect_block_vars(
    scope: &mut Scope,
    claimed: &mut HashMap<String, TextRange>,
    out: &mut Vec<Symbol>,
) {
    let mut hoisted = Vec::new();
    for symbol in &mut scope.symbols {
        if symbol.kind != SymbolKind::Var {
            continue;
        }
        match claimed.get(&symbol.name) {
            Some(identity) => {
                symbol.name_range = *identity;
                symbol.identity = *identity;
            }
            None => {
                claimed.insert(symbol.name.clone(), symbol.name_range);
                hoisted.push(symbol.clone());
            }
        }
    }
    out.extend(hoisted);
    for child in &mut scope.child_scopes {
        if child.kind != ScopeKind::FunctionBody {
            collect_block_vars(child, claimed, out);
        }
    }
}

/// The span a function-body scope's *signature* covers for lexical lookup:
/// from the first type parameter (or the opening parenthesis) through the
/// return type — up to, but not including, the body's brace. A default value
/// or a type annotation in this region already resolves the function's own
/// bindings (the same lexical region TypeScript gives the parameter
/// environment), but the body's declarations are not in scope there. A
/// recovered item without structured parameters, and a body that starts
/// before the parameter list, yield an empty region (no restriction).
///
/// The typed callable answers the same two facts the outline signature did —
/// the parameter list's opening paren and each declared type parameter's name
/// token — and follows the same presence rule: no parameter list, no signature
/// region, so a callable the parser recovered without `(` keeps the empty
/// region (`function f<T> {` loses its type-parameter declaration with the
/// parser's signature, exactly as before).
fn signature_scope_range(item: &Item, callable: Option<&Callable>, end: TextPosition) -> TextRange {
    let start = match &item.signature {
        Some(signature) => {
            // The list's opening paren is the parser's `parameters_range`
            // start; the typed group is the same token, so the outline value is
            // only the fallback for a callable the CST cannot answer.
            let base = callable
                .and_then(|callable| callable.parameters())
                .map_or(signature.parameters_range.start(), |parameters| {
                    parameters.range().start()
                });
            callable.map_or(base, |callable| {
                callable
                    .type_parameters()
                    .iter()
                    .fold(base, |start, parameter| {
                        parameter
                            .name()
                            .map_or(start, |name| start.min(name.range().start()))
                    })
            })
        }
        None => end,
    };
    TextRange::new(start, end.max(start))
}

/// Bind the function/method type parameters, then the parameters, into the
/// function-body scope, before the body declarations (source order).
///
/// The **slot** enumeration is the typed parameter list's
/// [`declared_slots`](crate::syntax::typed_ast::declarations::ParamList::declared_slots):
/// the parser's own slot boundaries, so a missing comma starts the next
/// parameter where the parser re-entered it and an unclosed list keeps its
/// recovered tail out of the last declared slot. The facts *inside* each slot
/// are typed too:
///
/// * the declared type parameters are the callable's
///   [`TypeParameterDecl`](crate::syntax::typed_ast::declarations::TypeParameterDecl)
///   nodes, so a name token is read from the node that declares it;
/// * a destructured slot's declared names are its [`BindingPattern`]'s
///   [`leaves`](BindingPattern::leaves) (gap plan §5.9 leftovers).
///
/// A destructured parameter (`{ x, y: z, [k]: w }`, `[a, b]`, `{a = 1}`) binds
/// every leaf in source order, exactly the names the parser recorded for the
/// declaration; duplicates *within* the parameter list are the parser's check
/// (gap plan §7 item 2). A slot whose recovery wrote no binding node
/// (`function f(true)`, `function f(export {})`) declares no name and
/// contributes no symbol.
fn bind_parameters(
    item: &Item,
    callable: Option<&Callable>,
    scope: &mut Scope,
    seen: &mut HashMap<String, BindingClass>,
) {
    // Whether the callable has a signature at all stays the parser's answer
    // (§29): a recovered `function f<T> {` has no parameter list, so it binds
    // neither type parameters nor slots.
    let Some(signature) = &item.signature else {
        return;
    };
    let Some(callable) = callable else {
        return;
    };
    for parameter in callable.type_parameters() {
        let Some(name) = parameter.name() else {
            continue;
        };
        let name_range = name.range();
        // A type parameter shares the function scope in the type space: it
        // takes no part in the variable redeclaration rules (`let T` next to
        // `<T>` is legal), so it claims no binding class.
        scope.symbols.push(Symbol {
            name: name.text().to_string(),
            kind: SymbolKind::TypeParameter,
            range: name_range,
            name_range,
            identity: name_range,
            children: Vec::new(),
            decorators: Vec::new(),
        });
        seen.entry(name.text().to_string())
            .or_insert(BindingClass::Type);
    }
    // The slot enumeration is the typed parameter list's: `ParamList` answers
    // the parser's declared slots (a decorator run/`...`/modifier/binding
    // through `?`/annotation/initializer), including the missing-comma and
    // unclosed-list boundaries the outline used to supply.
    let Some(list) = callable.parameters() else {
        // Some callables have no parenthesised list to read: the
        // single-parameter arrow without parentheses (`a => a`, whose slot the
        // parser synthesises) and the arrow whose flat `<…>` type-parameter
        // prefix never closes (§29's registered shape). The outline's
        // parameters stay authoritative there, with the same binding split the
        // typed slots use: a named slot binds its name, a destructured slot
        // binds the leaves of the pattern at the span the parser recorded.
        for symbol in parsed_parameter_symbols(signature, callable) {
            seen.entry(symbol.name.clone())
                .or_insert(BindingClass::Parameter);
            scope.symbols.push(symbol);
        }
        return;
    };
    // The typed slot projection drives the enumeration. Its boundaries are the
    // parser's for well-formed lists; the parser's binding recovery (a junk
    // token, a zero-width missing-name parameter, a second tail marker) is not
    // derivable from the green tree without re-deriving `parse_binding_inner`,
    // so a list whose typed slots disagree with the parser's recorded slots is
    // adjudicated by the outline's — the registered compatibility boundary
    // (`docs/arkts-lsp-design.md`). For every shape where the two
    // agree — every well-formed list — the typed slots are the source.
    let typed = typed_parameter_symbols(&list);
    let parsed = parsed_parameter_symbols(signature, callable);
    let symbols = if typed == parsed { typed } else { parsed };
    for symbol in symbols {
        seen.entry(symbol.name.clone())
            .or_insert(BindingClass::Parameter);
        scope.symbols.push(symbol);
    }
}

/// The parameter symbols of a callable's typed slot projection.
fn typed_parameter_symbols(
    list: &crate::syntax::typed_ast::declarations::ParamList,
) -> Vec<Symbol> {
    let mut symbols = Vec::new();
    for parameter in list.declared_slots() {
        let name_range;
        let name;
        if let Some(token) = parameter.name() {
            name = token.text().to_string();
            name_range = token.range();
        } else {
            let leaves = parameter
                .binding()
                .and_then(BindingPattern::at)
                .map(|pattern| pattern.leaves())
                .unwrap_or_default();
            for leaf in leaves {
                symbols.push(Symbol {
                    name: leaf.text().to_string(),
                    kind: SymbolKind::Parameter,
                    range: parameter.range(),
                    name_range: leaf.range(),
                    identity: leaf.range(),
                    children: Vec::new(),
                    decorators: Vec::new(),
                });
            }
            continue;
        }
        symbols.push(Symbol {
            name,
            kind: SymbolKind::Parameter,
            range: parameter.range(),
            name_range,
            identity: name_range,
            children: Vec::new(),
            decorators: Vec::new(),
        });
    }
    symbols
}

/// The parameter symbols of the parser's recorded slots (the compatibility
/// projection the binder has always read): a named slot binds its name, a
/// destructured slot binds the leaves of the pattern at the span the parser
/// recorded.
fn parsed_parameter_symbols(
    signature: &crate::syntax::ast::FunctionSignature,
    callable: &Callable,
) -> Vec<Symbol> {
    let mut symbols = Vec::new();
    for parameter in &signature.parameters {
        if let Some(name) = parameter.binding.name.as_deref() {
            let name_range = parameter
                .binding
                .name_range
                .unwrap_or(parameter.binding.range);
            symbols.push(Symbol {
                name: name.to_string(),
                kind: SymbolKind::Parameter,
                range: parameter.range,
                name_range,
                identity: name_range,
                children: Vec::new(),
                decorators: Vec::new(),
            });
            continue;
        }
        let leaves = callable
            .node()
            .descendant_at(parameter.binding.range)
            .and_then(BindingPattern::at)
            .map(|pattern| pattern.leaves())
            .unwrap_or_default();
        for leaf in leaves {
            let name_range = leaf.range();
            symbols.push(Symbol {
                name: leaf.text().to_string(),
                kind: SymbolKind::Parameter,
                range: parameter.range,
                name_range,
                identity: name_range,
                children: Vec::new(),
                decorators: Vec::new(),
            });
        }
    }
    symbols
}

/// Bind the `catch (param)` binding as the catch scope's parameter symbol.
/// Destructured bindings have no single name; the parser records their
/// binding targets as nameless declarator members, which
/// [`bind_scope_members`] picks up as parameters.
fn bind_catch_parameter(item: &Item, scope: &mut Scope, seen: &mut HashMap<String, BindingClass>) {
    let Some(name) = item.name.as_deref() else {
        return;
    };
    let name_range = item.name_range.unwrap_or(item.range);
    scope.symbols.push(Symbol {
        name: name.to_string(),
        kind: SymbolKind::Parameter,
        range: item.range,
        name_range,
        identity: name_range,
        children: Vec::new(),
        decorators: Vec::new(),
    });
    seen.insert(name.to_string(), BindingClass::Parameter);
}
/// Bind the entries of one scope: the syntax nodes that are that scope's
/// statement list (or control-body list), then the expression bodies the
/// parser attached to the scope's own item.
fn bind_scope_members(
    node: &NodeRef,
    item: Option<&Item>,
    items: &OutlineItems,
    scope: &mut Scope,
    seen: &mut HashMap<String, BindingClass>,
) {
    let entries: Vec<NodeRef> = match node.syntax().kind() {
        // A function declaration's body is flat: its statements are direct
        // children. Object-literal methods are the one declaration shape the
        // parser wraps in a `BlockStatement` while the outline keeps the
        // statements flat, so a block node that *is* the declared body is
        // stepped through rather than opened as a nested block scope.
        SyntaxKind::FunctionDeclaration => {
            let body = item.and_then(|item| item.body_range);
            let mut entries = Vec::new();
            for child in list_entries(node) {
                if child.syntax().kind() == SyntaxKind::BlockStatement
                    && Some(child.range()) == body
                {
                    entries.extend(list_entries(&child));
                } else {
                    entries.push(child);
                }
            }
            entries
        }
        SyntaxKind::BlockStatement => list_entries(node),
        // A function expression and an arrow write their body as one
        // `BlockStatement` child; a concise arrow writes an expression and
        // opens no nested block.
        SyntaxKind::FunctionExpression | SyntaxKind::ArrowFunctionExpression => child_nodes(node)
            .into_iter()
            .filter(|child| child.syntax().kind() == SyntaxKind::BlockStatement)
            .collect(),
        _ => statement_children(node),
    };
    for child in entries {
        let child_item = items.item_at(child.range());
        bind_member_entry(&child, child_item, items, scope, seen);
    }
    let Some(item) = item else { return };
    for member in &item.members {
        if (is_attached_body(member)
            || (item.kind == ItemKind::Call && member.kind == ItemKind::Block))
            && let Some(child) = bind_attached_scope(member, items)
        {
            scope.child_scopes.push(child);
        }
    }
}

/// Bind one scope member: its symbols and the scopes its own bodies open.
fn bind_member_entry(
    node: &NodeRef,
    item: Option<&Item>,
    items: &OutlineItems,
    scope: &mut Scope,
    seen: &mut HashMap<String, BindingClass>,
) {
    let Some(item) = item else { return };
    let mut batch = Vec::new();
    let mut child_scopes = Vec::new();
    if matches!(item.kind, ItemKind::Function | ItemKind::ArrowFunction) {
        // A nested function declaration keeps a symbol (for the outline) and
        // opens its own body scope; an anonymous arrow the parser attached has
        // no symbol but opens its body just the same.
        if let Some(symbol) = bind_member_symbol(item) {
            batch.push(symbol);
        }
        if let Some(child) = bind_statement_scope(node, Some(item), items) {
            child_scopes.push(child);
        }
    } else if let Some(child) = bind_statement_scope(node, Some(item), items) {
        child_scopes.push(child);
    } else if is_declarator_list(item) {
        bind_declarators(item, items, &mut batch, &mut child_scopes);
    } else if let Some(symbol) = bind_member_symbol(item) {
        if opens_member_scopes(&item.kind) {
            // A type declaration inside a body: its members stay the
            // document-symbol projection, its method bodies open scopes that
            // hang off this (the containing) scope.
            child_scopes.extend(bind_type_body_scopes(item, node, items));
        }
        if is_declarator_kind(&item.kind) {
            child_scopes.extend(collect_attached_scopes(item, items));
        }
        batch.push(symbol);
    }
    if matches!(item.kind, ItemKind::Class | ItemKind::Struct) {
        diagnose_type_body_member_conflicts(&item.members, &mut scope.errors);
    }
    for symbol in &batch {
        record_binding(symbol, scope.kind, seen, &mut scope.errors);
    }
    scope.symbols.extend(batch);
    scope.child_scopes.extend(child_scopes);
}

/// The scope a parser-attached expression body opens: its callable body, or a
/// class expression's body.
fn bind_attached_scope(item: &Item, items: &OutlineItems) -> Option<Scope> {
    let node = items.node_at(item.range)?;
    bind_statement_scope(&node, Some(item), items)
}

/// Child scopes opened by a type body: the bodies of its methods,
/// constructors and accessors, the bodies of a field initializer's arrows and
/// function expressions, and — recursively — the bodies of nested types'
/// members. The type body itself opens no scope.
fn bind_type_body_scopes(item: &Item, node: &NodeRef, items: &OutlineItems) -> Vec<Scope> {
    let mut scopes = Vec::new();
    let mut member_starts: Vec<u32> = Vec::new();
    let body = type_body_range(node);
    for member in body
        .map(|body| {
            child_nodes(node)
                .into_iter()
                .filter(|child| Statement::at(child.clone()).is_some())
                .filter(|child| {
                    body.start() <= child.range().start() && child.range().end() <= body.end()
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
    {
        member_starts.push(u32::from(member.range().start()));
        let member_item = items.item_at(member.range());
        if let Some(scope) = bind_statement_scope(&member, member_item, items) {
            // A method/accessor/constructor body, a `static { … }` block, a
            // class expression's body: the member opens a scope of its own.
            scopes.push(scope);
        } else if opens_member_scope_nodes(member.syntax().kind()) {
            if let Some(member_item) = member_item {
                scopes.extend(bind_type_body_scopes(member_item, &member, items));
            }
        } else if let Some(member_item) = member_item {
            scopes.extend(collect_attached_scopes(member_item, items));
        }
    }
    for member in &item.members {
        // A computed-name member (`class C { [k]() {} }`) has no `name` in the
        // outline and is therefore `is_attached_body`'s shape, but it *is* a
        // typed body member already handled above; the attachment list only
        // adds the expression-position bodies recorded on the type item.
        if member_starts.contains(&u32::from(member.range.start())) {
            continue;
        }
        if is_attached_body(member)
            && let Some(scope) = bind_attached_scope(member, items)
        {
            scopes.push(scope);
        }
    }
    scopes
}

/// The expression bodies recorded on one item: its attached arrows and class
/// expressions, and — through its declarators — an object literal's method
/// bodies. This is the outline adapter's recursive form of the old
/// `collect_attached_body_scopes` walk; every scope it returns is built from
/// the typed views of the node the item projects.
fn collect_attached_scopes(item: &Item, items: &OutlineItems) -> Vec<Scope> {
    let mut scopes = Vec::new();
    for member in &item.members {
        if is_attached_body(member) {
            if let Some(scope) = bind_attached_scope(member, items) {
                scopes.push(scope);
            }
        } else if is_declarator_kind(&member.kind) {
            scopes.extend(collect_attached_scopes(member, items));
        } else if member.kind == ItemKind::ObjectLiteral {
            scopes.extend(bind_object_literal_scopes(member, items));
        }
    }
    scopes
}

/// The method bodies of an object literal container.
fn bind_object_literal_scopes(item: &Item, items: &OutlineItems) -> Vec<Scope> {
    item.members
        .iter()
        .filter_map(|member| bind_attached_scope(member, items))
        .collect()
}

/// Bind one declaration item's declarator list: every declarator name becomes a
/// symbol, every leaf target of a destructuring declarator becomes a symbol of
/// the declaration's own kind, and the bodies the parser attached to the list
/// open child scopes of the enclosing scope.
fn bind_declarators(
    item: &Item,
    items: &OutlineItems,
    batch: &mut Vec<Symbol>,
    child_scopes: &mut Vec<Scope>,
) {
    for member in &item.members {
        if is_attached_body(member) {
            if let Some(symbol) = bind_member_symbol(member) {
                batch.push(symbol);
            }
            if let Some(scope) = bind_attached_scope(member, items) {
                child_scopes.push(scope);
            }
            continue;
        }
        if let Some(symbol) = bind_member_symbol(member) {
            batch.push(symbol);
        }
        for target in &member.members {
            if let Some(symbol) = bind_member_symbol(target) {
                batch.push(symbol);
            }
        }
        child_scopes.extend(collect_attached_scopes(member, items));
    }
}

/// Build the module scope deterministically (source order, stable children).
/// Run after parsing; duplicate top-level names in the same scope are
/// reported as [`DiagnosticCode::DeclarationDuplicateName`].
///
/// `imports` is the file's import-binding list
/// ([`crate::analysis::item_tree::ImportBinding`], read from the CST by
/// [`crate::analysis::item_tree::file_import_bindings`] or carried by the
/// lowered [`crate::analysis::item_tree::ItemTree`]). Each `import` item binds
/// one [`SymbolKind::Import`] symbol **per binding**, named and ranged by the
/// binding's local alias — the name a use site spells. The clause item's own
/// `name`/`name_range` are the legacy outline projection (the imported name,
/// and for a named clause the whole statement span) and are deliberately not
/// consulted: `import { a as b }` binds `b`, and an empty `imports` slice
/// therefore binds no import name at all (fail closed rather than binding the
/// wrong one). [`bind_parsed`] is the convenience entry point that reads that
/// clause table from the CST.
///
/// `parsed` supplies both inputs the binder reads: the green tree, whose typed
/// statement and callable streams drive every scope boundary, and the
/// compatibility outline, which stays the adapter for declaration facts —
/// names, member lists, decorator runs, declarator and catch bindings, and the
/// parser's attached-expression list.
///
/// Coverage:
/// * symbols come from [`symbol_for_item`] (named declarations: functions,
///   classes, structs, interfaces, enums, fields, const/let/var, type
///   aliases, namespaces/modules, imports);
/// * multi-declarator statements (`let a = 1, b = 2`) bind every declarator
///   name, not only the first (gap plan §7 item 3); duplicates *within* one
///   declaration list are the parser's check, so the binder only compares
///   declarators against earlier statements;
/// * struct/class/interface/enum/namespace bodies bind their members as
///   nested children (recursively); duplicate member names in class/struct
///   bodies are reported as TS 2300 (see
///   [`diagnose_type_body_member_conflicts`]);
/// * function bodies, block statements, control-flow statements (with their
///   for-heads) and catch clauses bind as nested [`Scope`]s in
///   [`Scope::child_scopes`] (recursively); their declarations are bound in
///   source order with the same [`symbol_for_item`] mapping, and function
///   parameters bind into the function-body scope;
/// * module-scope duplicate names use the historical message `duplicate
///   declaration of '{name}'`, except where the two same-named declarations
///   cannot collide: same-named `function` declarations standing in an
///   overload relationship (one of them a bodyless signature) are one
///   declaration group, and a `function` after a type-only declaration
///   (`interface`/`type`) shares no declaration space with it — see
///   [`duplicate_report`]; statement-scope errors follow the TS rules
///   encoded in [`record_binding`] and use `duplicate binding identifier
///   '{name}'` for the pre-existing `let`/`const` case. Both use
///   [`DiagnosticCode::DeclarationDuplicateName`] and are anchored on the
///   *later* declaration's name range; the later symbol stays in the tree
///   (document symbols stay lossless). All nested-scope errors are also
///   collected into the returned scope's `errors` (after the module-level
///   ones, in tree order) so the diagnostics pipeline sees them;
/// * cross-scope shadowing (`{ let x; }` then `let x;`, nested blocks
///   redeclaring, inner functions redeclaring outer names) is legal and never
///   reported.
pub fn bind_module(parsed: &ParseOutput, imports: &[ImportBinding]) -> Scope {
    let module = &parsed.module;
    let root = NodeRef::new(&parsed.green, TextPosition::default());
    let items = OutlineItems::of(root, module);
    let mut symbols = Vec::with_capacity(module.items.len());
    let mut errors = Vec::new();
    let mut declared: HashMap<String, Declared> = HashMap::new();
    let mut child_scopes = Vec::new();

    for node in list_entries(&items.root) {
        let item = items.item_at(node.range());
        if let Some(scope) = bind_statement_scope(&node, item, &items) {
            child_scopes.push(scope);
        } else if let Some(item) = item.filter(|item| opens_member_scopes(&item.kind)) {
            child_scopes.extend(bind_type_body_scopes(item, &node, &items));
        }
        let mut batch = Vec::new();
        match item {
            Some(item) if is_declarator_list(item) => {
                bind_declarators(item, &items, &mut batch, &mut child_scopes);
            }
            Some(item) if item.kind == ItemKind::Import => {
                bind_import_bindings(item, imports, &mut batch);
            }
            Some(item) => {
                if let Some(name) = item.name.as_deref() {
                    let name_range = item.name_range.unwrap_or(item.range);
                    if let Some(mut symbol) =
                        symbol_for_item(&item.kind, name, item.range, name_range)
                    {
                        symbol.decorators = decorator_names(item);
                        if has_member_body(&item.kind) {
                            symbol.children = bind_children(&item.members);
                        }
                        batch.push(symbol);
                    }
                }
            }
            None => {}
        }
        // A bodyless `function` declaration is an overload *signature*.
        let signature =
            item.is_some_and(|item| item.kind == ItemKind::Function && item.body_range.is_none());
        if let Some(item) =
            item.filter(|item| matches!(item.kind, ItemKind::Class | ItemKind::Struct))
        {
            diagnose_type_body_member_conflicts(&item.members, &mut errors);
        }
        for symbol in &batch {
            if duplicate_report(declared.get(&symbol.name), symbol.kind, signature) {
                errors.push(Diagnostic::new(
                    DiagnosticCode::DeclarationDuplicateName,
                    Severity::Error,
                    symbol.name_range,
                    format!("duplicate declaration of '{}'", symbol.name),
                ));
            }
        }
        for symbol in batch {
            let entry = declared.entry(symbol.name.clone()).or_default();
            if !entry.kinds.contains(&symbol.kind) {
                entry.kinds.push(symbol.kind);
            }
            entry.signature |= signature;
            symbols.push(symbol);
        }
    }

    collect_scope_errors(&child_scopes, &mut errors);

    let mut scope = Scope {
        kind: ScopeKind::Module,
        range: module_range(module),
        body_range: None,
        signature: None,
        symbols,
        errors,
        child_scopes,
        owner: None,
    };
    hoist_vars(&mut scope);
    merge_function_identities(&mut scope);
    merge_interface_identities(&mut scope);
    scope
}

/// Bind a whole parse: [`bind_module`] with the file's import bindings read
/// from the CST through the crate's only import-clause reader
/// ([`crate::analysis::item_tree::file_import_bindings`]).
///
/// This is the entry point the request pipeline and the tests share, so no
/// caller can bind a module scope while forgetting the clause table: the
/// binder's import symbols are the local aliases the file actually binds
/// (`import { a as b }` binds `b`), and [`lookup_symbol`] answers a use site
/// of such an alias.
pub fn bind_parsed(parsed: &ParseOutput) -> Scope {
    bind_module(
        parsed,
        &crate::analysis::item_tree::file_import_bindings(&parsed.green),
    )
}

/// Bind one `import` clause: a [`SymbolKind::Import`] symbol per
/// [`ImportBinding`] the clause produced, named and ranged by the binding's
/// **local alias** (`binding`/`binding_range`).
///
/// The imported name stays on the [`ImportBinding`] for cross-file resolution;
/// the clause item's own `name`/`name_range` are the legacy outline projection
/// and are not read here. A binding whose alias token does not fall inside the
/// clause item's span belongs to another clause and is skipped, so a malformed
/// or empty `imports` slice binds nothing rather than a wrong name.
fn bind_import_bindings(item: &Item, imports: &[ImportBinding], batch: &mut Vec<Symbol>) {
    for binding in imports
        .iter()
        .filter(|binding| item.range.contains(binding.binding_range.start()))
    {
        batch.push(Symbol {
            name: binding.binding.clone(),
            kind: SymbolKind::Import,
            range: item.range,
            name_range: binding.binding_range,
            identity: binding.binding_range,
            children: Vec::new(),
            decorators: Vec::new(),
        });
    }
}

/// Merge the same-scope `function` declarations of one name into a single
/// declaration group (`R0-OVERLOAD-RENAME`).
///
/// Before this pass an overloaded function has one identity *per declaration*:
/// a call site binds the scope's first same-named function (the reference's
/// precedence, see `features::navigation::visible_declaration`), so a rename
/// driven from a call rewrote the first signature and the call while the
/// remaining signatures and the implementation kept the old name — silently
/// broken output (gap plan §9.19 P1). Every `SymbolKind::Function` symbol now
/// adopts the [`Symbol::identity`] of the *first* same-named function symbol
/// of its own scope, in source order, so definition/references/highlight/
/// rename see one symbol with as many declaration tokens as the group has.
///
/// What merges, and why:
///
/// * an overload signature and the implementation — they are all
///   `function` declarations of one name in one scope, which is exactly the
///   shape the reference answers with every declaration token;
/// * two same-named implementations (`function f() {} function f() {}`, a
///   TS 2393 duplicate implementation) — the reference's binder still models
///   them as one symbol, so renaming all of them matches it and renaming
///   only some is the worse failure;
/// * nothing else. A same-named `var`/`let`/`const`/`class`/`interface`/
///   `namespace`/`type` keeps its own identity: DevEco reports TS 2300 for
///   `function` + `var` in either order and keeps the three declaration
///   spaces apart otherwise, so the pair is a *conflict*, not a group — the
///   rename stays silent about the other token rather than rewriting a
///   token the function group does not own. (`interface`/`namespace`/`type`
///   do not even share the value space with a `function`.)
///
/// Scope is the merge boundary, exactly as it is for the binder's `var`
/// rules: the pass runs per [`Scope`], so a same-named function in a nested
/// block or function body is a *different* binding (shadowing) and merges
/// only within its own scope, and two sibling scopes never merge. Class,
/// struct, and interface *method* overloads are member symbols of the
/// document-symbol projection rather than scope symbols and are left as they
/// are: their occurrence set is the documented member-name approximation,
/// untouched by this pass.
fn merge_function_identities(scope: &mut Scope) {
    let mut leaders: HashMap<String, TextRange> = HashMap::new();
    for symbol in &mut scope.symbols {
        if symbol.kind != SymbolKind::Function {
            continue;
        }
        match leaders.get(&symbol.name) {
            Some(identity) => symbol.identity = *identity,
            None => {
                leaders.insert(symbol.name.clone(), symbol.identity);
            }
        }
    }
    for child in &mut scope.child_scopes {
        merge_function_identities(child);
    }
}

/// Merge a same-scope `interface` into the identity of the declaration it
/// legally merges with (`class C {} interface C {}`,
/// `class C {} interface C {}`).
///
/// `merges_legally` already accepts the pair, but without this pass the
/// interface keeps its own identity: definition answers one declaration and
/// rename silently leaves the other token stale. The leader is the first
/// class declaration of the name, falling back to the first interface when the
/// name is interface-only, so a merged class/interface answers the class token
/// exactly as the binder's declaration order does. A `const`/`let`/`var`,
/// `function` or `namespace` of the same name occupies no type space and keeps
/// its own identity; interface-only names keep their identity unchanged.
fn merge_interface_identities(scope: &mut Scope) {
    let mut leaders: HashMap<String, TextRange> = HashMap::new();
    for symbol in &scope.symbols {
        if symbol.kind == SymbolKind::Class {
            leaders
                .entry(symbol.name.clone())
                .or_insert(symbol.identity);
        }
    }
    for symbol in &scope.symbols {
        if symbol.kind == SymbolKind::Interface {
            leaders
                .entry(symbol.name.clone())
                .or_insert(symbol.identity);
        }
    }
    for symbol in &mut scope.symbols {
        if symbol.kind != SymbolKind::Interface {
            continue;
        }
        match leaders.get(&symbol.name) {
            Some(identity) => symbol.identity = *identity,
            None => {
                leaders.insert(symbol.name.clone(), symbol.identity);
            }
        }
    }
    for child in &mut scope.child_scopes {
        merge_interface_identities(child);
    }
}

/// Every *own* name token of the declaration group `identity`: the
/// [`Symbol::name_range`] of each symbol in the scope tree whose
/// [`Symbol::identity`] is `identity`, ascending and deduplicated.
///
/// The declaration tokens rename must rewrite and definition must report.
/// Merged `var`s contribute one token — the binder replaced the merged
/// declaration's `name_range` with the group's identity, so its own token is
/// not recoverable there (the historical `var` merge) — while an overload
/// group keeps one token per declaration.
pub fn group_declaration_ranges(scope: &Scope, identity: TextRange) -> Vec<TextRange> {
    fn walk(scope: &Scope, identity: TextRange, out: &mut Vec<TextRange>) {
        for symbol in &scope.symbols {
            collect_group_tokens(symbol, identity, out);
        }
        for child in &scope.child_scopes {
            walk(child, identity, out);
        }
    }
    /// One symbol's own token and its **member** children's: a type body's
    /// overload group is the body's children
    /// ([`merge_member_function_identities`]), and every one of its signatures
    /// is a declaration token rename rewrites and definition reports.
    fn collect_group_tokens(symbol: &Symbol, identity: TextRange, out: &mut Vec<TextRange>) {
        if symbol.identity == identity {
            out.push(symbol.name_range);
        }
        for child in &symbol.children {
            collect_group_tokens(child, identity, out);
        }
    }
    let mut out = Vec::new();
    walk(scope, identity, &mut out);
    out.sort_by_key(|range| range.start());
    out.dedup();
    out
}

/// The identity of the declaration group whose own name token is
/// `name_range`: the inverse mapping cross-file resolution needs.
///
/// The export table may name *any* declaration of a merged group — the first
/// item for `export function f` overloads, the item the `by_name` map holds
/// for `export { f }` — while the navigation features key every occurrence on
/// the group's leader. A range that belongs to no scope symbol (a
/// whole-module target's empty span, a class member, a label) answers itself.
pub fn canonical_identity(scope: &Scope, name_range: TextRange) -> TextRange {
    fn walk(scope: &Scope, name_range: TextRange) -> Option<TextRange> {
        for symbol in &scope.symbols {
            if symbol.name_range == name_range || symbol.identity == name_range {
                return Some(symbol.identity);
            }
        }
        scope
            .child_scopes
            .iter()
            .find_map(|child| walk(child, name_range))
    }
    walk(scope, name_range).unwrap_or(name_range)
}

/// What the module scope has recorded for one name so far: the declaration
/// kinds seen (first-seen order, deduplicated — only membership matters) and
/// whether one of the *function* declarations was a bodyless overload
/// signature.
#[derive(Default)]
struct Declared {
    kinds: Vec<SymbolKind>,
    signature: bool,
}

/// Whether a new module-level declaration of `kind` must be reported as a
/// duplicate of the same-named declarations recorded in `earlier`.
///
/// The historical module-scope check is a blanket "this name was declared
/// before". The exemption for it has to be *narrow* and per earlier kind: an
/// earlier declaration only excuses the later one when the two cannot be a
/// redeclaration. Three shape families stay silent, all verified against the
/// reference with the committed read-only `type_oracle.js` driver:
///
/// * `function`/`function` in an overload relationship — one side is a
///   bodyless signature — is one declaration group (see
///   [`merge_function_identities`]): the reference reports nothing for an
///   overload signature plus its implementation (the committed
///   `fn-overload-decl` type-oracle case is `positive`, `function-overloads`
///   a positive syntax case), while two same-named *implementations* keep the
///   historical report (`binder-duplicate-function` pins that shape; TS 2393
///   needs its own message convention).
/// * A `function` whose earlier same-named declarations are all *type-only*
///   (`interface`, `type`) shares no declaration space with them, so the pair
///   is legal and the reference reports nothing — including the body-only
///   variant. This is the shape the reviewer's
///   `diagnostics_are_silent_on_the_legal_overload_shapes_the_reference_accepts`
///   pins.
/// * **Declaration merging** ([`merges_legally`]): an interface gathering
///   members, a namespace accumulating exports, a class or function carrying
///   an interface, an enum merging with another enum or a namespace — all of
///   them are *one* declaration in the reference, which reports nothing. The
///   historical check reported TS 2300 for every such pair because it looked
///   at names only.
///
/// Everything else still reports, because the *earlier* declaration's kind is
/// inspected: `const`/`let`/`var`/`class`/`namespace`/`enum` before an
/// overload list reports exactly like the pre-exemption binder did (the
/// reference reports `Duplicate identifier '<name>'.` there, a class TS2813 +
/// TS2814, a namespace TS2434). That is what makes the exemption
/// asymmetric-safe: a bodyless signature no longer licenses silence for a
/// collision with a value-space declaration, while the legal overload group
/// stays silent in both orders.
///
/// One asymmetry is left standing on purpose: a type-only declaration *after*
/// a function group (or after a `const`) still reports, because the exemption
/// above is keyed on the *incoming* declaration being a `function`. The
/// reference accepts both shapes, so those reports are pre-existing fabricated
/// diagnostics of the module-scope check and belong to the registered
/// next-batch diagnostics work, not to this repair.
fn duplicate_report(earlier: Option<&Declared>, kind: SymbolKind, signature: bool) -> bool {
    let Some(earlier) = earlier else {
        return false;
    };
    earlier
        .kinds
        .iter()
        .any(|existing| match (*existing, kind) {
            // One overload group while either side is a bodyless signature.
            (SymbolKind::Function, SymbolKind::Function) => !(signature || earlier.signature),
            // A `function` occupies the value space only, so a same-named
            // type-only declaration cannot collide with it.
            (existing, SymbolKind::Function) if is_type_only(existing) => false,
            // One merged declaration, not two declarations of one name.
            (existing, incoming) if merges_legally(existing, incoming) => false,
            // Everything else keeps the historical blanket report.
            _ => true,
        })
}

/// Whether two same-named module-level declarations **merge** into one
/// declaration (TypeScript declaration merging), so that a second one is not a
/// duplicate.
///
/// Every pair below was probed against DevEco 26.0.0.821 (customized
/// TypeScript 4.9.5, semantic phase through `tests/reference/types/type_oracle.js`) and
/// the reference reports **zero** semantic diagnostics for it:
///
/// | silent pair | probe |
/// | --- | --- |
/// | interface + interface | `interface I { x: number } interface I { y: string }` |
/// | interface + class (both orders) | `class C {} interface C { e: number }`, `interface L { x } class L {}` |
/// | interface + function (both orders) | `interface U { x } function U(): void {}`, `function I() {} interface I { x }` |
/// | interface + namespace (both orders) | `interface K { x } namespace K { … }`, `namespace I { … } interface I { x }` |
/// | interface + `const`/`let`/`var` (both orders) | `interface P { x } const P = 1`, `const I = 1 interface I { x }`, `interface I { x } var I = 1` |
/// | `type` alias + namespace (both orders) | `type T = number namespace T { … }`, `namespace T { … } type T = number` |
/// | `type` alias + `const`/`let`/`var` (both orders) | `type T = number const T = 1`, `type T = number let T = 1`, `type T = number var T = 1` |
/// | `type` alias + function (both orders) | `type T = number function T() {}`, `function T() {} type T = number` |
/// | namespace + namespace | `namespace N { … } namespace N { … }` |
/// | enum + enum | `enum E { A } enum E { B = 1 }` |
/// | namespace + enum (both orders) | `enum E { A } namespace E { … }`, `namespace E { … } enum E { A }` |
/// | class/function + **later** namespace | `class C {} namespace C { … }`, `function f() {} namespace f { … }` |
///
/// The order-sensitivity is the reference's, not a convenience: a namespace
/// declaration **before** a class or function of the same name is TS 2434
/// (`A namespace declaration cannot be located prior to a class with the same
/// name`), so `(Namespace, Class)` and `(Namespace, Function)` are deliberately
/// absent and keep reporting.
///
/// Pairs the table omits keep the historical report even where the reference
/// answers with a dedicated code of its own rather than TS 2300 — an enum
/// beside a class/interface/type/`const`/function is TS 2567, a namespace
/// before a class/function is TS 2434, a class beside a function is TS
/// 2813/2814. Those shapes are *not* silent merges; their wording/code gap is
/// pre-existing and registered, and silencing them here would lose a real
/// error.
fn merges_legally(existing: SymbolKind, incoming: SymbolKind) -> bool {
    use SymbolKind::{Class, Const, Enum, Function, Interface, Let, Namespace, TypeAlias, Var};
    match (existing, incoming) {
        // An interface merges with every other declaration whose name it can
        // share, in either order.
        (Interface, Interface | Class | Function | Namespace | Const | Let | Var)
        | (Class | Function | Namespace | Const | Let | Var, Interface) => true,
        // A type alias shares no space with a namespace or a value.
        (TypeAlias, Namespace | Const | Let | Var | Function)
        | (Namespace | Const | Let | Var | Function, TypeAlias) => true,
        // Two same-kind groups.
        (Namespace, Namespace) | (Enum, Enum) => true,
        // A namespace merges into a class, a function or an enum that came
        // first (the reverse order is TS 2434 for class/function and a legal
        // merge for an enum).
        (Class | Function | Enum, Namespace) | (Namespace, Enum) => true,
        _ => false,
    }
}

/// Whether a declaration kind occupies the *type* space only (an `interface`,
/// a `type` alias, a type parameter), i.e. whether a same-named value-space
/// declaration can coexist with it.
fn is_type_only(kind: SymbolKind) -> bool {
    kind.accepts(Namespace::Type) && !kind.accepts(Namespace::Value)
}

/// Whether an item is a nested body the parser attached to a declaration
/// statement or type member: an anonymous arrow or function expression with a
/// body, or a class expression (whose own name is local to its body, so it is
/// an attached body even when named). Named function/arrow items are
/// declarations of their own and bind through the ordinary member path.
fn is_attached_body(item: &Item) -> bool {
    item.body_range.is_some()
        && match item.kind {
            ItemKind::ClassExpression => true,
            _ => {
                item.name.is_none()
                    && matches!(item.kind, ItemKind::Function | ItemKind::ArrowFunction)
            }
        }
}

/// Whether an item kind is a `const`/`let`/`var`/field declaration whose
/// member list holds its declarators.
fn is_declarator_kind(kind: &ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Const | ItemKind::Let | ItemKind::Var | ItemKind::Field
    )
}

/// Build the symbol for a single member item: named declarations only, with
/// decorator names and (for body kinds) recursive member children.
///
/// A **value declarator** whose initializer is an object literal additionally
/// takes that literal's methods as its children ([`ItemKind::ObjectLiteral`]):
/// `const f = { make(): Box { … } }` binds `make` as a `SymbolKind::Function`
/// child of `f`, the same kind and the same path a class body's methods take,
/// so every consumer of the symbol tree — `document_symbols`, hover's in-file
/// token channel, completion's ambient list, rename's renameable set — sees
/// one declaration for the shape. The container itself is
/// nameless and binds nothing.
fn bind_member_symbol(item: &Item) -> Option<Symbol> {
    let name = item.name.as_deref()?;
    let name_range = item.name_range.unwrap_or(item.range);
    let mut symbol = symbol_for_item(&item.kind, name, item.range, name_range)?;
    symbol.decorators = decorator_names(item);
    if has_member_body(&item.kind) {
        symbol.children = bind_children(&item.members);
    }
    if is_declarator_kind(&item.kind) {
        for member in &item.members {
            if member.kind == ItemKind::ObjectLiteral {
                symbol.children.extend(bind_children(&member.members));
            }
        }
    }
    Some(symbol)
}

/// A `const`/`let`/`var`/field item whose members are the per-declarator
/// items recorded by the parser (gap plan §7 item 3).
fn is_declarator_list(item: &Item) -> bool {
    matches!(
        item.kind,
        ItemKind::Const | ItemKind::Let | ItemKind::Var | ItemKind::Field
    ) && !item.members.is_empty()
}

/// What kind of binding a name has in the current scope, for the
/// TS-aligned redeclaration rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindingClass {
    /// `let`/`const`: block-scoped, one declaration per scope.
    BlockScoped,
    /// `var`: re-declarable; merges with other `var`s and with parameters.
    Hoisted,
    /// Function/method parameter or catch binding: merges with `var`.
    Parameter,
    /// A named function declaration sharing the statement scope.
    Function,
    /// A function/method type parameter: a type-space name that merges with
    /// every value-space declaration of the same name (TS keeps the spaces
    /// apart), so it never triggers a redeclaration rule.
    Type,
}

/// Record one new symbol in the scope's seen-name map, reporting the
/// TS-aligned redeclaration conflicts against earlier bindings of the same
/// name in this scope (gap plan §7 item 4, function rules probed against
/// DevEco's TypeScript 4.9.5 — gap plan §5.9 leftovers):
///
/// * `let`/`const` vs earlier `let`/`const`: `duplicate binding identifier
///   '{name}'` — the historical binder wording (TS 2451, anchor on the
///   later declaration);
/// * `let`/`const` vs earlier `var`/parameter, or `var` vs earlier
///   `let`/`const`: `Cannot redeclare block-scoped variable '{name}'.`
///   (TS 2451; `var`/parameter merging is legal and stays silent);
/// * a function declaration colliding with `var`, a parameter, or a
///   `let`/`const` in a function body: `Duplicate identifier '{name}'.`
///   (TS 2300; the oracle reports both `let x; function x() {}` and
///   `function x() {} let x;`, both `var x; function x() {}` orders, and
///   parameter-vs-function the same way, so the earlier
///   "function/var merging is legal" assumption from the pre-probe batch
///   is corrected here);
/// * a function declaration vs a `let`/`const` in a plain block stays
///   silent — the oracle reports nothing for `{ let w; function w() {} }`,
///   matching how block-level function declarations avoid the block-scoped
///   binding in its model;
/// * function-vs-function stays silent for now (the oracle's TS 2393
///   "Duplicate function implementation." would need its own message
///   convention; deferred with the type namespace work).
///
/// Every error is anchored on the later occurrence's name range; the later
/// symbol stays in the tree (document symbols are lossless).
fn record_binding(
    symbol: &Symbol,
    scope_kind: ScopeKind,
    seen: &mut HashMap<String, BindingClass>,
    errors: &mut Vec<Diagnostic>,
) {
    let class = match symbol.kind {
        SymbolKind::Let | SymbolKind::Const => BindingClass::BlockScoped,
        SymbolKind::Var => BindingClass::Hoisted,
        SymbolKind::Parameter => BindingClass::Parameter,
        SymbolKind::Function => BindingClass::Function,
        // Other declaration kinds take no part in the variable redeclaration
        // rules (module-scope duplicates are checked in `bind_module`).
        _ => return,
    };
    let function_scope = scope_kind == ScopeKind::FunctionBody;
    match (seen.get(&symbol.name).copied(), class) {
        (Some(BindingClass::BlockScoped), BindingClass::BlockScoped) => {
            errors.push(Diagnostic::new(
                DiagnosticCode::DeclarationDuplicateName,
                Severity::Error,
                symbol.name_range,
                format!("duplicate binding identifier '{}'", symbol.name),
            ));
        }
        (Some(BindingClass::BlockScoped), BindingClass::Hoisted) => {
            errors.push(cannot_redeclare_block_scoped(
                &symbol.name,
                symbol.name_range,
            ));
        }
        (Some(BindingClass::Hoisted | BindingClass::Parameter), BindingClass::BlockScoped) => {
            errors.push(cannot_redeclare_block_scoped(
                &symbol.name,
                symbol.name_range,
            ));
        }
        // Function-vs-function stays silent (TS 2393 deferred; see above).
        (Some(BindingClass::Function), BindingClass::Function) => {}
        // Function vs `let`/`const`: a duplicate in a function body, legal
        // side-by-side in a plain block.
        (Some(BindingClass::Function), BindingClass::BlockScoped)
        | (Some(BindingClass::BlockScoped), BindingClass::Function)
            if function_scope =>
        {
            errors.push(duplicate_identifier(&symbol.name, symbol.name_range));
        }
        // Function vs `var`/parameter: a duplicate in every statement scope.
        (Some(BindingClass::Function), BindingClass::Hoisted | BindingClass::Parameter)
        | (Some(BindingClass::Hoisted | BindingClass::Parameter), BindingClass::Function) => {
            errors.push(duplicate_identifier(&symbol.name, symbol.name_range));
        }
        // var/var, var/parameter, and parameter entries are legal merges;
        // first binding wins for the recorded class.
        _ => {}
    }
    seen.entry(symbol.name.clone()).or_insert(class);
}

fn cannot_redeclare_block_scoped(name: &str, name_range: TextRange) -> Diagnostic {
    Diagnostic::new(
        DiagnosticCode::DeclarationDuplicateName,
        Severity::Error,
        name_range,
        format!("Cannot redeclare block-scoped variable '{name}'."),
    )
}

/// The class/struct member-conflict wording, reused for function-declaration
/// collisions in statement scopes (TS 2300, anchored on the later name).
fn duplicate_identifier(name: &str, name_range: TextRange) -> Diagnostic {
    Diagnostic::new(
        DiagnosticCode::DeclarationDuplicateName,
        Severity::Error,
        name_range,
        format!("Duplicate identifier '{name}'."),
    )
}

/// Duplicate member names in class/struct bodies, reported as TS 2300:
/// `Duplicate identifier '{name}'.` anchored on the later member's name.
///
/// Coverage decision (gap plan §5.9 leftovers, probed against DevEco's
/// TypeScript 4.9.5 with the committed read-only `type_oracle.js` driver):
///
/// * a field beside anything of the same name — a field, a method, or an
///   accessor — is a duplicate (`declare class A { x: number; x: string }`,
///   `declare class A { m: number; m(a: number): void }` and
///   `declare class A { get x(): number; x: number }` all report TS 2300);
/// * **two callable members are one overload group**, exactly as at module
///   scope ([`duplicate_report`]): the reference reports nothing for
///   `declare class A { m(a: number): void; m(a: string): void }`,
///   `interface I { m(a: number): void; m(a: string): void }` and the
///   three-signature form, whatever the parameter lists — an ambient
///   declaration has no implementation to be missing, so the only
///   remaining complaint is the checker's overload bookkeeping (TS 2391 /
///   TS 2393), which is not this rule's code. Two *implementations* keep
///   the historical report (`class Q { f(): void {} f(x: number): void {} }`
///   is TS 2300 today, matching `unequal_arity_method_pairs_are_ts_2300`);
/// * one `get`/`set` accessor pair is a single property (silent);
///   `get`/`get` and `set`/`set` are duplicates.
///
/// The parser records the accessor keyword and the declared body on the
/// member ([`crate::syntax::ast::FunctionSignature::accessor`],
/// [`Item::body_range`]). Interface and namespace members are excluded
/// (method overloads merge legally there); enum member conflicts belong to
/// the type checker.
///
/// The per-name state machine: an accessor starts as a lone getter or
/// setter, a second accessor of the opposite kind merges into the
/// one-property pair (silent), and any accessor after that repeats one of
/// the pair's accessors — as does a second accessor of the same kind
/// before the pair forms. Either way it is a duplicate anchored on the
/// later name. Field/method members never merge with accessors.
fn diagnose_type_body_member_conflicts(members: &[Item], errors: &mut Vec<Diagnostic>) {
    /// The conflict state of one member name in a class/struct body.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum MemberState {
        Field,
        /// A callable member, carrying whether **any** member of that name's
        /// overload group is a bodyless signature — the state the module-scope
        /// rule keys its overload exemption on.
        Function {
            bodyless_signature: bool,
        },
        /// A lone `get` accessor (no `set` of that name seen yet).
        AccessorGetter,
        /// A lone `set` accessor (no `get` of that name seen yet).
        AccessorSetter,
        /// One `get`/`set` pair sharing a single property slot.
        AccessorPair,
    }
    let mut seen: HashMap<String, MemberState> = HashMap::new();
    for member in members {
        let Some(name) = member.name.as_deref() else {
            continue;
        };
        // The shared member classification decides what participates at all;
        // the accessor keyword (recorded only on the outline side) splits a
        // callable member into the getter/setter states the reference needs.
        let Some(role) = member_role_of_item(&member.kind) else {
            continue;
        };
        let class = match role {
            MemberRole::Property => MemberState::Field,
            MemberRole::Callable => match member
                .signature
                .as_ref()
                .and_then(|signature| signature.accessor)
            {
                Some(AccessorKind::Set) => MemberState::AccessorSetter,
                Some(AccessorKind::Get) => MemberState::AccessorGetter,
                // A bodyless callable is a plain signature (`declare class`
                // bodies and every non-final overload declaration); only a
                // member that declares a body is an implementation.
                None => MemberState::Function {
                    bodyless_signature: member.body_range.is_none(),
                },
            },
        };
        let name_range = member.name_range.unwrap_or(member.range);
        match (seen.get(name).copied(), class) {
            (None, _) => {
                seen.insert(name.to_string(), class);
            }
            // The opposite accessor completes the one-property pair (silent);
            // the first pair wins — a later accessor of that name repeats one
            // of the pair's accessors and conflicts.
            (Some(MemberState::AccessorGetter), MemberState::AccessorSetter)
            | (Some(MemberState::AccessorSetter), MemberState::AccessorGetter) => {
                seen.insert(name.to_string(), MemberState::AccessorPair);
            }
            // Two callables: one overload group while either side is a
            // bodyless signature — the module-scope rule
            // ([`duplicate_report`]) applied to a type body. The group's state
            // records that it holds a signature, so a later implementation
            // still merges with it while two implementations stay a duplicate.
            (
                Some(MemberState::Function { bodyless_signature }),
                MemberState::Function {
                    bodyless_signature: incoming_bodyless,
                },
            ) => {
                let group_has_signature = bodyless_signature || incoming_bodyless;
                if group_has_signature {
                    seen.insert(
                        name.to_string(),
                        MemberState::Function {
                            bodyless_signature: true,
                        },
                    );
                } else {
                    errors.push(duplicate_identifier(name, name_range));
                }
            }
            _ => errors.push(duplicate_identifier(name, name_range)),
        }
    }
}

fn collect_scope_errors(scopes: &[Scope], errors: &mut Vec<Diagnostic>) {
    for scope in scopes {
        errors.extend(scope.errors.iter().cloned());
        collect_scope_errors(&scope.child_scopes, errors);
    }
}

/// The module scope spans its items (union of their ranges); empty modules
/// get the empty range at 0.
fn module_range(module: &Module) -> TextRange {
    module
        .items
        .iter()
        .map(|item| item.range)
        .reduce(TextRange::cover)
        .unwrap_or(TextRange::empty(0u32.into()))
}

/// Nested symbols for a body-bearing item's members, recursively. Duplicates
/// are not re-checked here (`bind_module` reports them at module scope and in
/// statement scopes; type-body member conflicts belong to the type checker).
fn bind_children(members: &[Item]) -> Vec<Symbol> {
    let mut children: Vec<Symbol> = members.iter().filter_map(bind_member_symbol).collect();
    merge_member_function_identities(&mut children);
    children
}

/// The **type bodies a class expression opens**, in source order: one symbol
/// per `class` in expression position (`const C = class { m() {} }`), with the
/// expression's members as its children.
///
/// A class expression is no declaration of the enclosing scope — its own name is
/// local to its body and its members stay off every lookup path — so its members
/// are not part of the scope tree at all. They *are* members, though: the
/// reference resolves `m` at the member token, at `c.m()` and at
/// `new C().m()` to one symbol, and renames exactly its declaration token and
/// its uses. Returning the bodies here is what lets the member occurrence scan
/// reach them (`features::navigation`'s `type_bodies`) without changing the
/// scope tree, the document outline, or completion: the symbol names an
/// expression, never a lexical binding.
///
/// The identity is the expression's own name token for a **named** expression
/// and the expression's whole span for an anonymous one — a span no declaration
/// token occupies, so it can never collide with a scope symbol's identity.
pub fn class_expression_bodies(module: &Module) -> Vec<Symbol> {
    fn walk(items: &[Item], out: &mut Vec<Symbol>) {
        for item in items {
            if item.kind == ItemKind::ClassExpression {
                out.push(body(item));
            }
            walk(&item.members, out);
        }
    }
    fn body(item: &Item) -> Symbol {
        let name_range = item.name_range.unwrap_or(item.range);
        Symbol {
            name: item.name.clone().unwrap_or_default(),
            kind: SymbolKind::Class,
            range: item.range,
            name_range,
            identity: name_range,
            children: bind_children(&item.members),
            decorators: Vec::new(),
        }
    }
    let mut out = Vec::new();
    walk(&module.items, &mut out);
    out
}

/// Merge the same-named `function` members of one **type body** (or namespace
/// body) into a single declaration group
/// (`R0-MEMBER-OCCURRENCE-SCOPE`, defect F3).
///
/// The module-scope rule is [`merge_function_identities`]'s; the members of a
/// body are the document-symbol projection rather than scope symbols, so they
/// need the same pass here. Before it, an interface's two `route` signatures
/// were two symbols: the member occurrence scan resolved every declaration
/// token to *the first same-named member* (the pre-fix approximation), so the
/// group happened to be one set by accident — but once the scan resolves a
/// member declaration token to the body that *declares* it
/// (`features::navigation`'s `member_at_token`), each signature would be its
/// own symbol and a rename from the first signature would leave the rest
/// behind. The reference answers both signatures and the call from every caret
/// (r551, probe `interface_overload_group`), exactly like a module-scope
/// overload group.
///
/// Only `function` members merge — the module-scope pass's rule. Two same-named
/// `function` members are an overload group (a signature plus its
/// implementation, or two signatures); a same-named field or a field beside a
/// method is a **duplicate declaration** the reference reports, not a group, so
/// those keep one identity per declaration and the conflict stays visible.
fn merge_member_function_identities(members: &mut [Symbol]) {
    let mut leaders: HashMap<String, TextRange> = HashMap::new();
    for member in members.iter_mut() {
        if member.kind != SymbolKind::Function {
            continue;
        }
        match leaders.get(&member.name) {
            Some(identity) => member.identity = *identity,
            None => {
                leaders.insert(member.name.clone(), member.identity);
            }
        }
    }
}

fn decorator_names(item: &Item) -> Vec<String> {
    item.decorators
        .iter()
        .map(|decorator| decorator.name.clone())
        .collect()
}

/// Find a symbol by name among the top-level scope's own symbols.
///
/// This is the **symbol-space** lookup: one linear scan of the scope's symbol
/// list, no descent into [`Scope::child_scopes`] and no fallback. The type-space
/// lookup is `infer::Context::lookup_origin`, which walks its own lexical frames
/// innermost-out and falls back to the DefMap's value space to *compute a type*;
/// the two are not duplicates and are not interchangeable — `lookup_origin`
/// answers "what type does this name have" (and needs the inference machinery to
/// answer it), this one answers "which binding of this scope carries this name".
/// [`lookup_symbol`] is the symbol-space lookup that does respect scope nesting
/// and position.
pub fn find_symbol<'a>(scope: &'a Scope, name: &str) -> Option<&'a Symbol> {
    scope.symbols.iter().find(|s| s.name == name)
}

/// The lexical binding whose name token spans `position`, searched over the
/// whole scope tree (module scope and every nested statement/body scope,
/// depth-first in source order). `None` when the position is not exactly on a
/// bound name.
///
/// This is the declaration-token lookup: [`lookup_symbol`] resolves a *use*
/// through the scopes covering its position, while a declaration token may sit
/// outside the span its own scope records — a parameter's name lies in the
/// signature, a destructured parameter target inside the pattern — or may be
/// shadowed by an import binding the enclosing scope offers. Import symbols
/// are skipped so the binding tokens keep their own resolution path.
pub fn binding_at(scope: &Scope, position: TextPosition) -> Option<&Symbol> {
    for symbol in &scope.symbols {
        if symbol.kind != SymbolKind::Import && symbol.name_range.contains(position) {
            return Some(symbol);
        }
    }
    scope
        .child_scopes
        .iter()
        .find_map(|child| binding_at(child, position))
}

/// Deepest scope (the receiver or one of its descendant scopes) whose range
/// contains `position`. Falls back to the receiver — the root — when no
/// nested scope covers the position (e.g. trailing text outside any item).
pub fn scope_at(scope: &Scope, position: TextPosition) -> &Scope {
    for child in &scope.child_scopes {
        if child.range.contains(position) {
            return scope_at(child, position);
        }
    }
    scope
}

/// The scopes on the lexical lookup path for `position`: the deepest scope
/// whose range contains `position` (or the receiver when no nested scope
/// covers it) and its enclosing scopes, innermost first. Class/struct/
/// interface/enum/namespace bodies open no [`Scope`] of their own — their
/// members live on [`Symbol::children`] as the document-symbol projection
/// and are not part of any lookup path.
pub fn scope_chain(scope: &Scope, position: TextPosition) -> Vec<&Scope> {
    let mut chain = Vec::new();
    collect_chain(scope, position, &mut chain);
    chain
}

fn collect_chain<'a>(scope: &'a Scope, position: TextPosition, chain: &mut Vec<&'a Scope>) {
    for child in &scope.child_scopes {
        if child.range.contains(position) {
            // Child scopes are disjoint, so at most one contains the
            // position; the rest of the chain hangs off it.
            collect_chain(child, position, chain);
            break;
        }
    }
    chain.push(scope);
}

/// Look a symbol up by name from the deepest scope containing `position`,
/// walking outward through enclosing scopes (inner declarations shadow outer
/// ones). Falls back to the root when no nested scope covers the position.
///
/// Two scope-model rules apply at every step:
///
/// * a position inside a function body's signature region sees only that
///   signature's own bindings ([`Scope::symbols_at`]), so a default value or
///   an annotation never binds a declaration of the body it precedes;
/// * only declarations of the occurrence's `namespace` are visible
///   ([`SymbolKind::accepts`]), so a type parameter and a same-named value
///   local never merge.
///
/// The caret sitting exactly on a declaration's own name token always wins:
/// that token *is* the declaration, whatever the namespace filters would say
/// about a same-named symbol declared elsewhere.
pub fn lookup_symbol<'a>(
    scope: &'a Scope,
    position: TextPosition,
    name: &str,
    namespace: Namespace,
) -> Option<&'a Symbol> {
    let chain = scope_chain(scope, position);
    for scope in &chain {
        if let Some(symbol) = scope
            .symbols_at(position)
            .find(|symbol| symbol.name == name && symbol.name_range.contains(position))
        {
            return Some(symbol);
        }
    }
    chain.into_iter().find_map(|scope| {
        scope
            .symbols_at(position)
            .find(|symbol| symbol.name == name && symbol.kind.accepts(namespace))
    })
}

/// The binder's answer to the one question a missing-name report has to ask:
/// does resolution find a binding for `name` at `position`, and when it does
/// not, can it *prove* that nothing binds it?
///
/// This is the crate's single source of truth for that verdict, and it is a
/// binder fact through and through: it is [`lookup_symbol`]'s position-aware,
/// namespace-aware walk over the scopes [`bind_parsed`] opened — no text
/// heuristic, no second classifier, no feature-layer role reader. A consumer
/// that wants to say "no binding exists here" reads this verdict instead of
/// re-deriving scope nesting from a token run, and the only report built from
/// [`NameVerdict::Missing`] is the gated, deliberately narrow one in
/// [`crate::analysis::unresolved_names`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameVerdict {
    /// A declaration of the requested namespace answers at `position`.
    Resolved,
    /// Nothing in the requested namespace answers, but the **other** namespace
    /// does: a type-only declaration used as a value, or a value used where
    /// only a type is wanted. Resolution cannot call the name missing — the
    /// binding is there, on the other side — so the cross-namespace condition
    /// belongs to the rule that already owns it
    /// ([`crate::analysis::diagnostics::DiagnosticCode::TypeOnlyValueUse]),
    /// and no consumer reports both for one occurrence.
    Indeterminate,
    /// Neither namespace answers on the whole lookup path: nothing the binder
    /// bound is visible to this occurrence.
    Missing,
}

/// Resolve `name`, occurring at `position` in `namespace`, to a [`NameVerdict`].
///
/// See [`NameVerdict`] for what the three answers mean and for why this is the
/// one place they are computed.
pub fn resolve_name(
    scope: &Scope,
    position: TextPosition,
    name: &str,
    namespace: Namespace,
) -> NameVerdict {
    if lookup_symbol(scope, position, name, namespace).is_some() {
        return NameVerdict::Resolved;
    }
    let other = match namespace {
        Namespace::Value => Namespace::Type,
        Namespace::Type => Namespace::Value,
    };
    if lookup_symbol(scope, position, name, other).is_some() {
        return NameVerdict::Indeterminate;
    }
    NameVerdict::Missing
}

/// Whether `name` is bound **somewhere** in `scope`'s whole binder forest —
/// every scope in the tree, at any position, and every member the binder hung
/// on a symbol's [`Symbol::children`] — of the requested `namespace`.
///
/// This is the deliberately *wider* question [`resolve_name`] does not answer,
/// and it is what lets a consumer fail closed instead of being confident too
/// early: the position-aware lookup only ever sees the scopes whose ranges
/// cover the occurrence, so a shape whose bindings the binder records outside
/// any lookup path covering that occurrence (a member body, a loop head, a
/// destructured target, a later block binding) reads as no binding there. A
/// name the binder bound at all is therefore a name resolution cannot accuse
/// of being absent, at the cost of never reporting such a name. Members count
/// as bindings for the same reason: the binder put them somewhere, and the
/// lookup path for the position does not offer them.
pub fn binds_name_anywhere(scope: &Scope, name: &str, namespace: Namespace) -> bool {
    fn symbol_binds(symbol: &Symbol, name: &str, namespace: Namespace) -> bool {
        symbol.name == name && symbol.kind.accepts(namespace)
            || symbol
                .children
                .iter()
                .any(|child| symbol_binds(child, name, namespace))
    }
    scope
        .symbols
        .iter()
        .any(|symbol| symbol_binds(symbol, name, namespace))
        || scope
            .child_scopes
            .iter()
            .any(|child| binds_name_anywhere(child, name, namespace))
}

/// The [`SymbolKind`] a declaration item binds, or `None` when the item
/// declares no name the binder binds (an expression, a re-export list, a
/// call).
///
/// This is the **one** item-kind → symbol-kind mapping. [`symbol_for_item`]
/// binds by it, and the feature layer's doc-link projection
///  reads it, so a
/// documentation link's target is coloured by the same kind the binder gives
/// the declaration it names — one fact, not two tables.
pub fn symbol_kind_for_item(item_kind: &crate::syntax::ast::ItemKind) -> Option<SymbolKind> {
    Some(match item_kind {
        crate::syntax::ast::ItemKind::Function | crate::syntax::ast::ItemKind::ArrowFunction => {
            SymbolKind::Function
        }
        crate::syntax::ast::ItemKind::Class => SymbolKind::Class,
        crate::syntax::ast::ItemKind::Struct => SymbolKind::Struct,
        crate::syntax::ast::ItemKind::Interface => SymbolKind::Interface,
        crate::syntax::ast::ItemKind::Annotation => SymbolKind::Annotation,
        crate::syntax::ast::ItemKind::Enum => SymbolKind::Enum,
        crate::syntax::ast::ItemKind::EnumMember => SymbolKind::EnumMember,
        crate::syntax::ast::ItemKind::Field => SymbolKind::Field,
        crate::syntax::ast::ItemKind::Const => SymbolKind::Const,
        crate::syntax::ast::ItemKind::Let => SymbolKind::Let,
        crate::syntax::ast::ItemKind::Var => SymbolKind::Var,
        crate::syntax::ast::ItemKind::TypeAlias => SymbolKind::TypeAlias,
        crate::syntax::ast::ItemKind::Namespace => SymbolKind::Namespace,
        crate::syntax::ast::ItemKind::Import => SymbolKind::Import,
        _ => return None,
    })
}

/// Convert a [`crate::syntax::ast::Item`] span into a symbol when the item
/// is a declaration; used by the binder.
pub fn symbol_for_item(
    item_kind: &crate::syntax::ast::ItemKind,
    name: &str,
    range: TextRange,
    name_range: TextRange,
) -> Option<Symbol> {
    let kind = symbol_kind_for_item(item_kind)?;
    Some(Symbol {
        name: name.to_string(),
        kind,
        range,
        name_range,
        identity: name_range,
        children: Vec::new(),
        decorators: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::item_tree::{ImportedName, SymbolSpaces};

    fn parse_bind(source: &str) -> Scope {
        bind_parsed(&crate::syntax::parse(source))
    }

    /// The byte offset of `needle`'s `occurrence`-th appearance (0-based) in
    /// `source`; the tests anchor diagnostics through it instead of hard-coding
    /// offsets that a fixture edit would silently move.
    fn offset_of(source: &str, needle: &str, occurrence: usize) -> u32 {
        let mut from = 0;
        let mut position = 0;
        for _ in 0..=occurrence {
            position = from
                + source[from..]
                    .find(needle)
                    .unwrap_or_else(|| panic!("{needle:?} missing from fixture"));
            from = position + needle.len();
        }
        u32::try_from(position).expect("offset fits u32")
    }

    fn text_of(source: &str, range: TextRange) -> &str {
        &source[u32::from(range.start()) as usize..u32::from(range.end()) as usize]
    }

    #[test]
    fn binds_declarations_in_source_order() {
        let source = "const a = 1;\nfunction f() {}\ntype T = number;\n";
        let scope = parse_bind(source);
        assert_eq!(scope.symbols.len(), 3);
        assert_eq!(scope.symbols[0].name, "a");
        assert_eq!(scope.symbols[0].kind, SymbolKind::Const);
        assert_eq!(scope.symbols[1].name, "f");
        assert_eq!(scope.symbols[1].kind, SymbolKind::Function);
        assert_eq!(scope.symbols[2].name, "T");
        assert_eq!(scope.symbols[2].kind, SymbolKind::TypeAlias);
        assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    }

    #[test]
    fn binds_declaration_once_after_empty_statement() {
        let scope = parse_bind("interface Data { value: number; };\nconst data: Data[] = [];");
        assert!(scope.errors.is_empty(), "{:?}", scope.errors);
        assert_eq!(scope.symbols.iter().filter(|s| s.name == "data").count(), 1);
    }

    #[test]
    fn reports_duplicate_on_later_name_range_and_keeps_both_symbols() {
        let source = "const x = 1;\nconst x = 2;\n";
        let scope = parse_bind(source);
        assert_eq!(scope.errors.len(), 1);
        let err = &scope.errors[0];
        assert_eq!(err.code, DiagnosticCode::DeclarationDuplicateName);
        assert_eq!(err.severity, Severity::Error);
        let later = offset_of(source, "x = 2", 0);
        assert_eq!(err.range, TextRange::new(later.into(), (later + 1).into()));
        assert_eq!(text_of(source, err.range), "x");
        // Both declarations stay in the symbol tree (document symbols are
        // lossless; the diagnostic flags the conflict).
        assert_eq!(scope.symbols.len(), 2);
    }

    #[test]
    fn duplicate_across_kinds_is_reported() {
        let source = "function f() {}\nconst f = 1;\n";
        let scope = parse_bind(source);
        assert_eq!(scope.errors.len(), 1);
        let later = offset_of(source, "f = 1", 0);
        assert_eq!(
            scope.errors[0].range,
            TextRange::new(later.into(), (later + 1).into())
        );
    }

    #[test]
    fn nested_children_for_struct_and_namespace_bodies() {
        let source = concat!(
            "struct S {\n",
            "  count: number;\n",
            "  bump() {}\n",
            "}\n",
            "namespace N {\n",
            "  function inner() {}\n",
            "}\n",
        );
        let scope = parse_bind(source);
        assert_eq!(scope.symbols.len(), 2);
        assert!(scope.errors.is_empty(), "{:?}", scope.errors);

        let struct_symbol = &scope.symbols[0];
        assert_eq!(struct_symbol.kind, SymbolKind::Struct);
        assert_eq!(
            struct_symbol
                .children
                .iter()
                .map(|child| (child.name.as_str(), child.kind))
                .collect::<Vec<_>>(),
            [("count", SymbolKind::Field), ("bump", SymbolKind::Function)]
        );

        let ns_symbol = &scope.symbols[1];
        assert_eq!(ns_symbol.kind, SymbolKind::Namespace);
        assert_eq!(ns_symbol.children.len(), 1);
        assert_eq!(ns_symbol.children[0].name, "inner");
        assert_eq!(ns_symbol.children[0].kind, SymbolKind::Function);
    }

    #[test]
    fn enum_members_become_children() {
        let source = "enum Color { A, B = 1 }\n";
        let scope = parse_bind(source);
        assert_eq!(scope.symbols[0].children.len(), 2);
        assert_eq!(scope.symbols[0].children[0].kind, SymbolKind::EnumMember);
        assert_eq!(scope.symbols[0].children[0].name, "A");
        assert_eq!(scope.symbols[0].children[1].name, "B");
    }

    #[test]
    fn expression_items_produce_no_symbols_and_no_errors() {
        let scope = parse_bind("work();\n");
        assert!(scope.symbols.is_empty());
        assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    }

    #[test]
    fn import_items_become_import_symbols() {
        // One clause, two bindings: `import { anchor as renamed, plain }`.
        // The binder names and ranges each symbol by its **local alias**
        // (`renamed`, `plain`) from the clause table, never by the imported
        // name or the whole-statement span the outline item carries.
        let source = "import { anchor as renamed, plain } from './helpers';\n";
        let parsed = crate::syntax::parse(source);
        let imported_range = TextRange::new(
            offset_of(source, "anchor", 0).into(),
            (offset_of(source, "anchor", 0) + 6).into(),
        );
        let alias_start = offset_of(source, "renamed", 0);
        let alias_range = TextRange::new(alias_start.into(), (alias_start + 7).into());
        let plain_start = offset_of(source, "plain", 0);
        let plain_range = TextRange::new(plain_start.into(), (plain_start + 5).into());
        let imports = [
            ImportBinding {
                binding: "renamed".to_string(),
                binding_range: alias_range,
                imported: ImportedName::Named {
                    name: "anchor".to_string(),
                    name_range: imported_range,
                },
                specifier: "./helpers".to_string(),
                space: SymbolSpaces::VALUE | SymbolSpaces::TYPE,
            },
            ImportBinding {
                binding: "plain".to_string(),
                binding_range: plain_range,
                imported: ImportedName::Named {
                    name: "plain".to_string(),
                    name_range: plain_range,
                },
                specifier: "./helpers".to_string(),
                space: SymbolSpaces::VALUE | SymbolSpaces::TYPE,
            },
        ];
        let scope = bind_module(&parsed, &imports);
        assert_eq!(scope.symbols.len(), 2);
        assert_eq!(scope.symbols[0].kind, SymbolKind::Import);
        assert_eq!(scope.symbols[0].name, "renamed");
        assert_eq!(scope.symbols[0].name_range, alias_range);
        assert_eq!(scope.symbols[0].identity, alias_range);
        assert_eq!(scope.symbols[1].name, "plain");
        assert_eq!(scope.symbols[1].name_range, plain_range);
        // The imported-name token is not a binding of this scope.
        assert!(find_symbol(&scope, "anchor").is_none());
    }

    #[test]
    fn an_import_item_without_bindings_binds_no_name() {
        // Fail closed: with no clause table there is nothing to name the
        // symbol after, so the item's imported-name projection is not a
        // fallback. The fixture also holds an ordinary module declaration, so
        // "nothing bound" cannot be satisfied by a binder that gives up on the
        // whole module.
        let source = "import { anchor as renamed } from './helpers';\nconst kept = 1;\n";
        let scope = bind_module(&crate::syntax::parse(source), &[]);
        assert_eq!(
            scope.symbols.len(),
            1,
            "the module declaration stays bound; the clause table only decides the import",
        );
        let kept = &scope.symbols[0];
        assert_eq!(kept.kind, SymbolKind::Const);
        assert_eq!(text_of(source, kept.name_range), "kept");
        for wrong in ["anchor", "renamed"] {
            assert!(
                find_symbol(&scope, wrong).is_none(),
                "{wrong:?} must not be bound; scope symbols: {:?}",
                scope.symbols.iter().map(|s| &s.name).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn decorators_are_copied_onto_symbols() {
        let source = "@Component\n@Entry\nstruct S {}\n";
        let scope = parse_bind(source);
        assert_eq!(scope.symbols.len(), 1);
        assert_eq!(scope.symbols[0].kind, SymbolKind::Struct);
        assert_eq!(scope.symbols[0].decorators, ["Component", "Entry"]);
    }

    #[test]
    fn find_symbol_looks_up_top_level() {
        let scope = parse_bind("const a = 1;\nconst b = 2;\n");
        assert_eq!(
            find_symbol(&scope, "b").map(|symbol| symbol.name.as_str()),
            Some("b")
        );
        assert!(find_symbol(&scope, "missing").is_none());
    }

    // ---------------------------------------------------------------- oracle

    /// The **pre-migration binder facts**, re-expressed as an oracle (issue
    ///  slice G): the outline `FunctionSignature` facts `bind_parameters`
    /// used to bind — the type parameters, then each parameter's single binding
    /// name or its recorded `binding_targets`, with the exact spans the symbols
    /// used — and the old `signature_scope_range` rule.
    ///
    /// This is the old **output** recomputed from the outline, not a copy of
    /// the old code: the tests below compare the production binder's symbols
    /// and signature region against it, so a view that renames, reorders, drops
    /// or re-anchors a binding fails instead of silently changing the scope
    /// tree.
    mod frozen_main {
        use super::*;

        /// One symbol the old parameter binder produced, as
        /// `(name, kind, symbol range, name range, identity)`.
        #[derive(Debug)]
        pub(super) struct Frozen {
            pub(super) name: String,
            pub(super) kind: SymbolKind,
            pub(super) range: TextRange,
            pub(super) name_range: TextRange,
            pub(super) identity: TextRange,
        }

        impl Frozen {
            pub(super) fn matches(&self, symbol: &Symbol) -> bool {
                self.name == symbol.name
                    && self.kind == symbol.kind
                    && self.range == symbol.range
                    && self.name_range == symbol.name_range
                    && self.identity == symbol.identity
            }
        }

        /// The old parameter output order: type parameters first, then every
        /// parameter's binding name or its destructured targets.
        pub(super) fn parameter_symbols(item: &Item) -> Vec<Frozen> {
            let mut symbols = Vec::new();
            let Some(signature) = &item.signature else {
                return symbols;
            };
            for parameter in &signature.type_parameters {
                symbols.push(Frozen {
                    name: parameter.name.clone(),
                    kind: SymbolKind::TypeParameter,
                    range: parameter.name_range,
                    name_range: parameter.name_range,
                    identity: parameter.name_range,
                });
            }
            for parameter in &signature.parameters {
                if let Some(name) = parameter.binding.name.as_deref() {
                    let name_range = parameter
                        .binding
                        .name_range
                        .unwrap_or(parameter.binding.range);
                    symbols.push(Frozen {
                        name: name.to_string(),
                        kind: SymbolKind::Parameter,
                        range: parameter.range,
                        name_range,
                        identity: name_range,
                    });
                } else {
                    for (name, name_range) in &parameter.binding_targets {
                        symbols.push(Frozen {
                            name: name.clone(),
                            kind: SymbolKind::Parameter,
                            range: parameter.range,
                            name_range: *name_range,
                            identity: *name_range,
                        });
                    }
                }
            }
            symbols
        }

        /// The old `signature_scope_range` rule, recomputed from the outline.
        pub(super) fn signature_scope_range(item: &Item, body: TextRange) -> TextRange {
            let start = match &item.signature {
                Some(signature) => signature
                    .type_parameters
                    .iter()
                    .fold(signature.parameters_range.start(), |start, parameter| {
                        start.min(parameter.name_range.start())
                    }),
                None => body.start(),
            };
            TextRange::new(start, body.start().max(start))
        }
    }

    /// Every item of the outline, recursively, in source order.
    fn outline_items(items: &[Item], out: &mut Vec<Item>) {
        for item in items {
            out.push(item.clone());
            outline_items(&item.members, out);
        }
    }

    fn callable_items(module: &Module) -> Vec<Item> {
        let mut items = Vec::new();
        outline_items(&module.items, &mut items);
        items
            .into_iter()
            .filter(|item| matches!(item.kind, ItemKind::Function | ItemKind::ArrowFunction))
            .collect()
    }

    /// The production parameter facts for one callable, read through the same
    /// `bind_parameters` the scope tree uses.
    fn typed_parameter_symbols(item: &Item, callable: Option<&Callable>) -> Vec<Symbol> {
        let mut scope = Scope {
            kind: ScopeKind::FunctionBody,
            range: TextRange::empty(0u32.into()),
            body_range: None,
            signature: None,
            symbols: Vec::new(),
            errors: Vec::new(),
            child_scopes: Vec::new(),
            owner: None,
        };
        bind_parameters(item, callable, &mut scope, &mut HashMap::new());
        scope.symbols
    }

    /// Every function-body scope in the tree, with its range.
    fn function_body_scopes<'a>(scope: &'a Scope, out: &mut Vec<&'a Scope>) {
        if scope.kind == ScopeKind::FunctionBody && scope.body_range.is_some() {
            out.push(scope);
        }
        for child in &scope.child_scopes {
            function_body_scopes(child, out);
        }
    }

    /// The shape matrix the differential sweeps: valid declarations, boundary
    /// shapes (empty/decorated/generic/optional/rest/destructured), the
    /// expression-position callables, and the recovery shapes the parser
    /// projects a signature through (junk slots, missing separators, recovered
    /// patterns, unclosed lists).
    const SHAPES: &[&str] = &[
        "function plain(a, b: number) { return a; }\n",
        "function no_parameters() {}\n",
        "function empty_list( ) {}\n",
        "function trailing_comma(a,) {}\n",
        "function defaults(a = 1, b = (1, 2)) {}\n",
        "function optional(a?: number, b?: string) {}\n",
        "function rest(...values: number[]) {}\n",
        "function optional_rest(first: number, ...rest: string[]) {}\n",
        "function destructured_object({ x, y: z, [k]: w }) {}\n",
        "function destructured_array([a, , b = 1, ...tail]) {}\n",
        "function nested_patterns({ a: { b: [c, { d }] } }) {}\n",
        "function shorthand_only({ a, b }) {}\n",
        "function empty_patterns({}, []) {}\n",
        "function generic<T>(value: T) {}\n",
        "function generic_pair<T, U extends T = T>(a: T, b: U) {}\n",
        "function unicode_parameter(数值: number) {}\n",
        "function comment_parameter(/* first */ a: number) {}\n",
        "function multiline_parameters(\n  a: number,\n  b: string,\n) {}\n",
        "function type_literal_parameter(value: { m(): void }) {}\n",
        "function function_type_parameter(cb: (a: number, b: string) => void) {}\n",
        "function map_parameter(m: Map<string, number>) {}\n",
        "function decorated_parameter(@Dec(1, 2) value: number) {}\n",
        "function decorator_with_object(@Dec({ x: 1 }) value: number) {}\n",
        "function outer() { function inner(a: number) {} }\n",
        "function deeply_nested() { function a() { function b(x: number) {} } }\n",
        "const arrow = (a: number, { b }) => a + b;\n",
        "const arrow_single = a => a;\n",
        "const arrow_async = async (a: number) => a;\n",
        "const arrow_generic = <T>(value: T) => value;\n",
        "const generic_arrow = <T extends Promise<(x: number) => void>>(value: T) => { return value; };\n",
        "const expression = function named(a: number) { return a; };\n",
        "const expression_anonymous = function (a: number) { return a; };\n",
        "class C { constructor(a: number) {} }\n",
        "class C { constructor(public a: number, private b = 1) {} }\n",
        "class C { method(a: number, b?: string) {} }\n",
        "class C { generic<T>(value: T) {} }\n",
        "class C { get value() { return 1; } set value(next: number) {} }\n",
        "class C { method(@Dec(1) value: number) {} }\n",
        "struct S { method(a: number) {} }\n",
        "interface I { method(a: number): void; }\n",
        "interface I { (a: number): void; new (a: string): I; }\n",
        "namespace N { export function f(a: number) {} }\n",
        "class Holder { method() { const inner = (a: number) => a; } }\n",
        "const literal = { method(a: number) { return a; }, get accessor() { return 1; } };\n",
        "const cls = class Named { method(a: number) {} };\n",
        "function overload(a: number): void;\nfunction overload(a: string): void;\nfunction overload(a: number | string) {}\n",
        "declare function ambient(a: number): void;\n",
        "function crlf(a: number,\r\n  b: string) {}\r\n",
        "function recovered_junk(123) {}\n",
        "function recovered_equals(= 1) {}\n",
        "function recovered_missing_comma(a b) {}\n",
        "function recovered_missing_colon({ 1 value }) {}\n",
        "function recovered_nested_missing_colon({ a { b } }) {}\n",
        "function recovered_reserved_word(export) {}\n",
        "function recovered_unclosed(a class) {}\n",
        "function recovered_no_paren<T> {}\n",
        "async function async_function(a: number) {}\n",
        "export default function default_export(a: number) {}\n",
        "const decorated = { @Dec method(a: number) {} };\n",
    ];

    /// The positive and recovery corpora the other / slices share.
    fn corpus_sources() -> Vec<(String, String)> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference/syntax");
        let mut sources = Vec::new();
        for (label, manifest) in [
            (
                "positive",
                arkts_lsp_test_support::legacy_corpus::POSITIVE_MANIFEST,
            ),
            (
                "recovery",
                arkts_lsp_test_support::legacy_corpus::RECOVERY_MANIFEST,
            ),
        ] {
            let cases = arkts_lsp_test_support::legacy_corpus::load(&root, manifest)
                .expect("migrated corpus");
            for case in cases {
                sources.push((format!("{label}:{}", case.id), case.source));
            }
        }
        sources
    }

    /// The differential: for every callable the outline names, the typed
    /// callable stream answers exactly the frozen pre-migration facts — the
    /// same symbols in the same order with the same spans, and the same
    /// signature region.
    fn assert_signature_differential(label: &str, source: &str, callables: &mut usize) {
        let parsed = crate::syntax::parse(source);
        let views = CallableViews::of(&parsed);
        for item in callable_items(&parsed.module) {
            *callables += 1;
            let callable = views.at(item.range.start());
            if callable.is_none() {
                assert!(
                    item.signature.is_none(),
                    "{label}: the outline declares a signature for {:?} at {:?} but the \
                     typed stream has no callable there",
                    item.name,
                    item.range
                );
            }
            let typed = typed_parameter_symbols(&item, callable);
            let frozen = frozen_main::parameter_symbols(&item);
            assert_eq!(
                typed.len(),
                frozen.len(),
                "{label}: {} parameter symbols for {:?} ({source:?})",
                typed.len(),
                item.name
            );
            for (symbol, frozen) in typed.iter().zip(frozen.iter()) {
                assert!(
                    frozen.matches(symbol),
                    "{label}: parameter symbol mismatch for {:?}: typed {symbol:?}, frozen \
                     {frozen:?} ({source:?})",
                    item.name,
                );
            }
            if let Some(body) = item.body_range {
                let typed_range = signature_scope_range(&item, callable, body.start());
                let frozen_range = frozen_main::signature_scope_range(&item, body);
                assert_eq!(
                    typed_range, frozen_range,
                    "{label}: signature region for {:?} ({source:?})",
                    item.name
                );
            }
        }
    }

    /// The shape matrix, plus the scope-level half: every function-body scope
    /// the binder opened carries exactly the frozen parameter facts of the
    /// outline callable whose body it covers.
    #[test]
    fn the_signature_matrix_matches_the_frozen_outline_projection() {
        let mut callables = 0usize;
        for source in SHAPES {
            assert_signature_differential("shape", source, &mut callables);
        }
        assert_eq!(
            SHAPES.len(),
            59,
            "the shape matrix is pinned: a new shape must raise this count explicitly",
        );
        assert_eq!(
            callables, 68,
            "the matrix's callable count is measured; a view or shape change must update it",
        );
    }

    #[test]
    fn the_scope_tree_carries_the_frozen_parameter_facts() {
        let mut checked = 0usize;
        for source in SHAPES {
            let parsed = crate::syntax::parse(source);
            let scope = bind_parsed(&parsed);
            let mut bodies = Vec::new();
            function_body_scopes(&scope, &mut bodies);
            let items = callable_items(&parsed.module);
            for body in &bodies {
                // The binder opens a body scope from the outline item that
                // carries its body span, so that span identifies the callable
                // whose signature the scope holds.
                let body_range = body.body_range.expect("a function-body scope owns a body");
                let item = items
                    .iter()
                    .find(|item| item.body_range == Some(body_range))
                    .unwrap_or_else(|| {
                        panic!("no callable outline item covers {body_range:?} ({source:?})")
                    });
                let frozen = frozen_main::parameter_symbols(item);
                // A function-body scope always carries a signature region; its
                // symbol count is the number of signature declarations bound
                // into it, i.e. exactly the frozen facts.
                let signature = body
                    .signature
                    .expect("a function-body scope owns a signature region");
                assert_eq!(
                    signature.range,
                    frozen_main::signature_scope_range(item, body_range),
                    "signature region for {:?} ({source:?})",
                    item.name,
                );
                assert_eq!(
                    signature.symbols_count,
                    frozen.len(),
                    "signature symbol count for {:?} ({source:?})",
                    item.name,
                );
                let prefix = &body.symbols[..signature.symbols_count.min(body.symbols.len())];
                assert_eq!(prefix.len(), frozen.len(), "{source:?}");
                for (symbol, frozen) in prefix.iter().zip(frozen.iter()) {
                    assert!(
                        frozen.matches(symbol),
                        "scope parameter fact mismatch for {:?}: {symbol:?} vs {frozen:?} \
                         ({source:?})",
                        item.name,
                    );
                }
                checked += 1;
            }
        }
        assert_eq!(
            checked, 61,
            "the matrix's function-body scope count is measured; a view or shape change must \
             update it",
        );
    }

    /// The shape matrix the frozen trees were rendered from: control-flow
    /// boundaries, declaration bodies, expression-position callables, class
    /// and object-literal bodies, and the parser's recovery shapes the scope
    /// tree has always covered.
    const SCOPE_SHAPES: &[&str] = &[
        "function f(a, b = 1) { let x = 1; { var y; } return a; }",
        "for (let i = 0; i < 3; i++) { break; }",
        "for (const item of items) { use(item); }",
        "for (const key in map) { use(key); }",
        "for (entry of entries) { use(entry); }",
        "try { a(); } catch (e) { b(e); } finally { c(); }",
        "try { a(); } catch ({ message }) { b(); }",
        "try { a(); } catch ([first, ...rest]) { b(); }",
        "try {} catch {}",
        "try {} finally {}",
        "switch (x) { case 1: a(); break; default: b(); }",
        "switch (x) { case 1: let y = 1; { let z = 2; } }",
        "switch (foo(() => {})) { case 1: a(); }",
        "switch (x) { case 1: foo(() => {}); }",
        "if (a) { b(); } else if (c) { d(); } else { e(); }",
        "if (a) { } else foo(() => {});",
        "if (a) var x = 1;",
        "while (a) b(); do { c(); } while (d);",
        "with (a) { b(); }",
        "label: for (;;) { break label; }",
        "label: foo(() => {});",
        "function f() { label: while (a) { break; } }",
        "class C { count: number = 0; bump(): void { this.count += 1; } }",
        "class C { f = () => {}; g() {} }",
        "class K { constructor(public x: number) {} m() {} }",
        "interface I { m(): void; (a: number): void; new (b: string): I; }",
        "namespace N { export function helper(): void {} const limit = 3; }",
        "enum E { A = foo(() => {}), B }",
        "@interface Ann { value: number = 1 }",
        "const f = () => { let x = 1; };",
        "let g = function named() { var y; };",
        "const h = cond ? () => { a(); } : () => { b(); };",
        "call(() => { z(); });",
        "function f() { foo(() => { let q; }); }",
        "function f() { while (a) bar(() => { let w; }); }",
        "function f() { if (a) if (b) foo(() => {}); }",
        "function f() { (() => {})(); }",
        "function f() { return () => {}; }",
        "const C = class Named { m() { return Named; } };",
        "const C = class { f = () => {}; };",
        "const f = { make(): Box { return 1; } };",
        "const o = { m() {}, x: 1, get g() { return 1; } };",
        "const o = { p: () => {} };",
        "@Component struct P { build() { Column() { Text('x') } } }",
        "class K { @Dec m() {} }",
        "class C { @Dec(() => {}) m() {} }",
        "function f(@Dec x: number) {}",
        "function f(a = () => {}) {}",
        "function outer() { function inner(a: number) {} }",
        "function f() { { let a; } { let a; } }",
        "function f() { var x; let y; }",
        "function f() { for (let i = 0; i < 1; i++) {} for (let i = 0; i < 1; i++) {} }",
        "function f() { try { return () => {}; } catch (e) { throw () => {}; } }",
        "const a = () => 1, b = () => 2;",
        "const [a, b] = values;",
        "const { x, y: z } = value;",
        "type Copy<T> = { [K keyof T]: T[K] };",
        "function f() { return\n{ value: 1 }; }",
        "declare function d(a: number): void;",
        "function overload(a: number): void;\nfunction overload(a: string): void;\nfunction overload(a: number | string) {}",
        "class A { m() {} } class B { m() {} }",
        "function f() { class Inner { m() {} } }",
        "function f() { const C = class { m() {} }; }",
        "class C { static { let a = 1, box = 2; box; } }",
        "const C = class { static { let a = 1, box = 2; box; } };",
        "const h = <T({ a }) => a;",
        "const h = <T extends Promise<(x: number) => void>>({ a }) => a;",
        "class C { [k]() {} }",
        "struct S { [k]() {} }",
        "class C { @Dec [k]() {} }",
        "class C { [k]() { let a; } [j]() {} }",
        "function f(a b c) {}",
        "function f(a b c d) {}",
        "function f(a, b c) {}",
        "function f(a b, c) {}",
        "function f(a = 1 b c) {}",
        "function f({a} {b} {c}) {}",
        "function f(a: number b: string c: boolean) {}",
        "class C { static { } m() {} }",
        "class C { static { class D { static { let x; } } } }",
        "const C = class { [k]() {} };",
        "function f() { class C { [k]() {} } }",
        "class C { static { let f = () => {}; } }",
        "function f(a 123 b) {}",
        "function f(a = 1 123 b) {}",
        "function f(123 a b) {}",
        "function f(a: number 123 b) {}",
        "function f(a 123 b c 456 d) {}",
        "function f(@D a 123 b) {}",
        "function f(a, 123, b) {}",
        "function f(a @D b) {}",
        "function f(a @D b c) {}",
        "function f(a @D(1) b) {}",
        "function f(a @D @E b) {}",
        "function f(a @D b = 1) {}",
        "function f(a @dec b) {}",
        "function f(123 @D a) {}",
        "function f(@D a @E b) {}",
        "function f(@D a, @E b) {}",
        "function f(@D(1) ...rest) {}",
        "function f(@D({ x: 1 }) value) {}",
        "function f(a @D({ x: 1 }) b) {}",
        "class C { m(a @D b) {} }",
        "struct S { m(a @D b) {} }",
        "function f(a @D @E(1, 2) b) {}",
        "function f(123 @D a b) {}",
        "function f(...@D a) {}",
        "function f(...@D(1) a) {}",
        "function f(...@D ...a) {}",
        "function f(...@D {a}) {}",
        "function f(...@D [a]) {}",
        "function f(...@D a @E b) {}",
        "function f(...@D<T>() a) {}",
        "function f(...@ns.D a) {}",
        "function f(...@D a = 1) {}",
        "function f(... ...@D a) {}",
        "function f(a ... a) {}",
        "function f(... ... a) {}",
        "function f(123 ... a) {}",
        "function f(a =1 : number) {}",
        "function f(a : number : number) {}",
        "function f(: number : number) {}",
        "function f(... ... ... a) {}",
        "function f(a, ...@D b) {}",
    ];

    /// A canonical rendering of one scope tree: kind, span, body span,
    /// signature region, symbols (name, kind, spans, identity, child count,
    /// decorator names), errors, then the children recursively.
    fn render_scope(scope: &Scope, out: &mut String) {
        out.push_str(&format!(
            "{:?} r={}..{} b={:?} s={:?}[",
            scope.kind,
            u32::from(scope.range.start()),
            u32::from(scope.range.end()),
            scope
                .body_range
                .map(|r| (u32::from(r.start()), u32::from(r.end()))),
            scope.signature.map(|s| (
                u32::from(s.range.start()),
                u32::from(s.range.end()),
                s.symbols_count
            )),
        ));
        for symbol in &scope.symbols {
            out.push_str(&format!(
                "{}:{:?}@{}..{}:{}#{}ch{}d{}|",
                symbol.name,
                symbol.kind,
                u32::from(symbol.range.start()),
                u32::from(symbol.range.end()),
                u32::from(symbol.identity.start()),
                scope
                    .symbols
                    .iter()
                    .filter(|other| other.identity == symbol.identity)
                    .count(),
                symbol.children.len(),
                symbol.decorators.join(",")
            ));
        }
        out.push_str("]e[");
        for error in &scope.errors {
            out.push_str(&format!(
                "{}@{:?};",
                error.message,
                (u32::from(error.range.start()), u32::from(error.range.end()))
            ));
        }
        out.push(']');
        for child in &scope.child_scopes {
            out.push('{');
            render_scope(child, out);
            out.push('}');
        }
    }

    /// The matrix below is the frozen binder output. The bodyless signatures
    /// record the written-signature `FunctionBody` scopes introduced by;
    /// every other rendering was produced by the outline-driven implementation
    /// at the review base, over the same source list, before that
    /// implementation was removed. The typed structure must answer each item
    /// for item. The strings are the whole tree — kinds, spans, signature
    /// regions, symbols with their declaration spans and identities, errors,
    /// and child order — so a nesting, order or span change fails here rather
    /// than hiding behind a count.
    ///
    /// The list covers the control-flow and declaration shapes plus the
    /// recovery/prefix shapes that differ between the two implementations:
    /// class and class-expression `static { … }` blocks (whose scope starts at
    /// the brace, not at the keyword), computed-name methods, multi-binding
    /// missing-comma lists, junk elements between bindings, and the
    /// parenthesised-less / unclosed-prefix arrow fallbacks.
    const FROZEN_SCOPE_RENDERINGS: &[&str] = &[
        "Module r=0..56 b=None s=None[f:Function@0..56:9#1ch0d|]e[]{FunctionBody r=10..56 b=Some((21, 56)) s=Some((10, 21, 2))[a:Parameter@11..12:11#1ch0d|b:Parameter@14..19:14#1ch0d|x:Let@27..32:27#1ch0d|y:Var@40..41:40#1ch0d|]e[]{Block r=34..44 b=None s=None[y:Var@40..41:40#1ch0d|]e[]}}",
        "Module r=0..38 b=None s=None[]e[]{For r=0..38 b=None s=None[i:Let@9..14:9#1ch0d|]e[]{Block r=28..38 b=None s=None[]e[]}}",
        "Module r=0..40 b=None s=None[]e[]{For r=0..40 b=None s=None[item:Const@11..15:11#1ch0d|]e[]{Block r=26..40 b=None s=None[]e[]}}",
        "Module r=0..36 b=None s=None[]e[]{For r=0..36 b=None s=None[key:Const@11..14:11#1ch0d|]e[]{Block r=23..36 b=None s=None[]e[]}}",
        "Module r=0..38 b=None s=None[]e[]{For r=0..38 b=None s=None[]e[]{Block r=23..38 b=None s=None[]e[]}}",
        "Module r=0..49 b=None s=None[]e[]{Block r=0..49 b=None s=None[]e[]{Block r=4..12 b=None s=None[]e[]}{Catch r=13..32 b=None s=None[e:Parameter@13..32:20#1ch0d|]e[]{Block r=23..32 b=None s=None[]e[]}}{Block r=41..49 b=None s=None[]e[]}}",
        "Module r=0..41 b=None s=None[]e[]{Block r=0..41 b=None s=None[]e[]{Block r=4..12 b=None s=None[]e[]}{Block r=13..41 b=None s=None[message:Parameter@22..29:22#1ch0d|]e[]{Block r=33..41 b=None s=None[]e[]}}}",
        "Module r=0..46 b=None s=None[]e[]{Block r=0..46 b=None s=None[]e[]{Block r=4..12 b=None s=None[]e[]}{Block r=13..46 b=None s=None[first:Parameter@21..26:21#1ch0d|rest:Parameter@31..35:31#1ch0d|]e[]{Block r=38..46 b=None s=None[]e[]}}}",
        "Module r=0..15 b=None s=None[]e[]{Block r=0..15 b=None s=None[]e[]{Block r=4..6 b=None s=None[]e[]}{Block r=7..15 b=None s=None[]e[]{Block r=13..15 b=None s=None[]e[]}}}",
        "Module r=0..17 b=None s=None[]e[]{Block r=0..17 b=None s=None[]e[]{Block r=4..6 b=None s=None[]e[]}{Block r=15..17 b=None s=None[]e[]}}",
        "Module r=0..48 b=None s=None[]e[]{Block r=0..48 b=None s=None[]e[]}",
        "Module r=0..48 b=None s=None[]e[]{Block r=0..48 b=None s=None[y:Let@25..30:25#1ch0d|]e[]{Block r=32..46 b=None s=None[z:Let@38..43:38#1ch0d|]e[]}}",
        "Module r=0..39 b=None s=None[]e[]{Block r=0..39 b=None s=None[]e[]{FunctionBody r=12..20 b=Some((18, 20)) s=Some((12, 18, 0))[]e[]{Block r=18..20 b=None s=None[]e[]}}}",
        "Module r=0..37 b=None s=None[]e[]{Block r=0..37 b=None s=None[]e[]{FunctionBody r=25..33 b=Some((31, 33)) s=Some((25, 31, 0))[]e[]{Block r=31..33 b=None s=None[]e[]}}}",
        "Module r=0..50 b=None s=None[]e[]{Block r=0..50 b=None s=None[]e[]{Block r=7..15 b=None s=None[]e[]}{Block r=21..50 b=None s=None[]e[]{Block r=28..36 b=None s=None[]e[]}{Block r=42..50 b=None s=None[]e[]}}}",
        "Module r=0..30 b=None s=None[]e[]{Block r=0..30 b=None s=None[]e[]{Block r=7..10 b=None s=None[]e[]}{FunctionBody r=20..28 b=Some((26, 28)) s=Some((20, 26, 0))[]e[]{Block r=26..28 b=None s=None[]e[]}}}",
        "Module r=0..17 b=None s=None[x:Var@11..16:11#1ch0d|]e[]{Block r=0..17 b=None s=None[x:Var@11..16:11#1ch0d|]e[]}",
        "Module r=0..37 b=None s=None[]e[]{Block r=0..14 b=None s=None[]e[]}{Block r=15..37 b=None s=None[]e[]{Block r=18..26 b=None s=None[]e[]}}",
        "Module r=0..17 b=None s=None[]e[]{Block r=0..17 b=None s=None[]e[]{Block r=9..17 b=None s=None[]e[]}}",
        "Module r=0..32 b=None s=None[]e[]",
        "Module r=0..21 b=None s=None[]e[]{Block r=0..21 b=None s=None[]e[]{FunctionBody r=11..19 b=Some((17, 19)) s=Some((11, 17, 0))[]e[]{Block r=17..19 b=None s=None[]e[]}}}",
        "Module r=0..44 b=None s=None[f:Function@0..44:9#1ch0d|]e[]{FunctionBody r=10..44 b=Some((13, 44)) s=Some((10, 13, 0))[]e[]}",
        "Module r=0..64 b=None s=None[C:Class@0..64:6#1ch2d|]e[]{FunctionBody r=33..62 b=Some((42, 62)) s=Some((33, 42, 0))[]e[]}",
        "Module r=0..32 b=None s=None[C:Class@0..32:6#1ch2d|]e[]{FunctionBody r=14..22 b=Some((20, 22)) s=Some((14, 20, 0))[]e[]{Block r=20..22 b=None s=None[]e[]}}{FunctionBody r=25..30 b=Some((28, 30)) s=Some((25, 28, 0))[]e[]}",
        "Module r=0..51 b=None s=None[K:Class@0..51:6#1ch2d|]e[]{FunctionBody r=21..42 b=Some((40, 42)) s=Some((21, 40, 1))[x:Parameter@22..38:29#1ch0d|]e[]}{FunctionBody r=44..49 b=Some((47, 49)) s=Some((44, 47, 0))[]e[]}",
        // Bodyless interface signatures own their parameter bindings without
        // inventing a body or making another overload see them.
        "Module r=0..65 b=None s=None[I:Interface@0..65:10#1ch2d|]e[]{FunctionBody r=15..24 b=None s=Some((15, 24, 0))[]e[]}{FunctionBody r=48..63 b=None s=Some((48, 63, 1))[b:Parameter@49..58:49#1ch0d|]e[]}",
        "Module r=0..66 b=None s=None[N:Namespace@0..66:10#1ch2d|]e[]",
        "Module r=0..29 b=None s=None[E:Enum@0..25:5#1ch1d|]e[]",
        "Module r=0..36 b=None s=None[Ann:Annotation@0..36:11#1ch1d|]e[]",
        "Module r=0..31 b=None s=None[f:Const@6..30:6#1ch0d|]e[]{FunctionBody r=10..30 b=Some((16, 30)) s=Some((10, 16, 0))[]e[]{Block r=16..30 b=None s=None[x:Let@22..27:22#1ch0d|]e[]}}",
        "Module r=0..36 b=None s=None[g:Let@4..35:4#1ch0d|]e[]{FunctionBody r=22..35 b=Some((25, 35)) s=Some((22, 25, 0))[y:Var@31..32:31#1ch0d|]e[]{Block r=25..35 b=None s=None[y:Var@31..32:31#1ch0d|]e[]}}",
        "Module r=0..49 b=None s=None[h:Const@6..48:6#1ch0d|]e[]{FunctionBody r=17..31 b=Some((23, 31)) s=Some((17, 23, 0))[]e[]{Block r=23..31 b=None s=None[]e[]}}{FunctionBody r=34..48 b=Some((40, 48)) s=Some((34, 40, 0))[]e[]{Block r=40..48 b=None s=None[]e[]}}",
        "Module r=0..21 b=None s=None[]e[]{Block r=0..21 b=None s=None[]e[]{FunctionBody r=5..19 b=Some((11, 19)) s=Some((5, 11, 0))[]e[]{Block r=11..19 b=None s=None[]e[]}}}",
        "Module r=0..39 b=None s=None[f:Function@0..39:9#1ch0d|]e[]{FunctionBody r=10..39 b=Some((13, 39)) s=Some((10, 13, 0))[]e[]{Block r=15..37 b=None s=None[]e[]{FunctionBody r=19..35 b=Some((25, 35)) s=Some((19, 25, 0))[]e[]{Block r=25..35 b=None s=None[q:Let@31..32:31#1ch0d|]e[]}}}}",
        "Module r=0..49 b=None s=None[f:Function@0..49:9#1ch0d|]e[]{FunctionBody r=10..49 b=Some((13, 49)) s=Some((10, 13, 0))[]e[]{Block r=15..47 b=None s=None[]e[]{FunctionBody r=29..45 b=Some((35, 45)) s=Some((29, 35, 0))[]e[]{Block r=35..45 b=None s=None[w:Let@41..42:41#1ch0d|]e[]}}}}",
        "Module r=0..45 b=None s=None[f:Function@0..45:9#1ch0d|]e[]{FunctionBody r=10..45 b=Some((13, 45)) s=Some((10, 13, 0))[]e[]{Block r=15..43 b=None s=None[]e[]{Block r=22..43 b=None s=None[]e[]}{FunctionBody r=33..41 b=Some((39, 41)) s=Some((33, 39, 0))[]e[]{Block r=39..41 b=None s=None[]e[]}}}}",
        "Module r=0..30 b=None s=None[f:Function@0..30:9#1ch0d|]e[]{FunctionBody r=10..30 b=Some((13, 30)) s=Some((10, 13, 0))[]e[]{Block r=15..28 b=None s=None[]e[]{FunctionBody r=16..24 b=Some((22, 24)) s=Some((16, 22, 0))[]e[]{Block r=22..24 b=None s=None[]e[]}}}}",
        "Module r=0..33 b=None s=None[f:Function@0..33:9#1ch0d|]e[]{FunctionBody r=10..33 b=Some((13, 33)) s=Some((10, 13, 0))[]e[]{Block r=15..31 b=None s=None[]e[]{FunctionBody r=22..30 b=Some((28, 30)) s=Some((22, 28, 0))[]e[]{Block r=28..30 b=None s=None[]e[]}}}}",
        "Module r=0..48 b=None s=None[C:Const@6..47:6#1ch0d|]e[]{Block r=10..47 b=Some((22, 47)) s=None[Named:Class@10..47:16#1ch0d|]e[]{FunctionBody r=25..45 b=Some((28, 45)) s=Some((25, 28, 0))[]e[]}}",
        "Module r=0..34 b=None s=None[C:Const@6..33:6#1ch0d|]e[]{Block r=10..33 b=Some((16, 33)) s=None[]e[]{FunctionBody r=22..30 b=Some((28, 30)) s=Some((22, 28, 0))[]e[]{Block r=28..30 b=None s=None[]e[]}}}",
        "Module r=0..40 b=None s=None[f:Const@6..39:6#1ch1d|]e[]{FunctionBody r=16..37 b=Some((24, 37)) s=Some((16, 24, 0))[]e[]}",
        "Module r=0..50 b=None s=None[o:Const@6..49:6#1ch2d|]e[]{FunctionBody r=13..18 b=Some((16, 18)) s=Some((13, 16, 0))[]e[]}{FunctionBody r=31..47 b=Some((34, 47)) s=Some((31, 34, 0))[]e[]}",
        "Module r=0..26 b=None s=None[o:Const@6..25:6#1ch0d|]e[]{FunctionBody r=15..23 b=Some((21, 23)) s=Some((15, 21, 0))[]e[]{Block r=21..23 b=None s=None[]e[]}}",
        "Module r=0..58 b=None s=None[P:Struct@0..58:18#1ch1dComponent|]e[]{FunctionBody r=27..56 b=Some((30, 56)) s=Some((27, 30, 0))[]e[]{Block r=32..54 b=None s=None[]e[]{Block r=41..54 b=None s=None[]e[]}}}",
        "Module r=0..23 b=None s=None[K:Class@0..23:6#1ch1d|]e[]{FunctionBody r=16..21 b=Some((19, 21)) s=Some((16, 19, 0))[]e[]}",
        "Module r=0..33 b=None s=None[C:Class@0..33:6#1ch1d|]e[]{FunctionBody r=26..31 b=Some((29, 31)) s=Some((26, 29, 0))[]e[]}",
        "Module r=0..29 b=None s=None[f:Function@0..29:9#1ch0d|]e[]{FunctionBody r=10..29 b=Some((27, 29)) s=Some((10, 27, 1))[x:Parameter@11..25:16#1ch0d|]e[]}",
        "Module r=0..27 b=None s=None[f:Function@0..27:9#1ch0d|]e[]{FunctionBody r=10..27 b=Some((25, 27)) s=Some((10, 25, 1))[a:Parameter@11..23:11#1ch0d|]e[]{FunctionBody r=15..23 b=Some((21, 23)) s=Some((15, 21, 0))[]e[]{Block r=21..23 b=None s=None[]e[]}}}",
        "Module r=0..49 b=None s=None[outer:Function@0..49:9#1ch0d|]e[]{FunctionBody r=14..49 b=Some((17, 49)) s=Some((14, 17, 0))[inner:Function@19..47:28#1ch0d|]e[]{FunctionBody r=33..47 b=Some((45, 47)) s=Some((33, 45, 1))[a:Parameter@34..43:34#1ch0d|]e[]}}",
        "Module r=0..38 b=None s=None[f:Function@0..38:9#1ch0d|]e[]{FunctionBody r=10..38 b=Some((13, 38)) s=Some((10, 13, 0))[]e[]{Block r=15..25 b=None s=None[a:Let@21..22:21#1ch0d|]e[]}{Block r=26..36 b=None s=None[a:Let@32..33:32#1ch0d|]e[]}}",
        "Module r=0..30 b=None s=None[f:Function@0..30:9#1ch0d|]e[]{FunctionBody r=10..30 b=Some((13, 30)) s=Some((10, 13, 0))[x:Var@19..20:19#1ch0d|y:Let@26..27:26#1ch0d|]e[]}",
        "Module r=0..78 b=None s=None[f:Function@0..78:9#1ch0d|]e[]{FunctionBody r=10..78 b=Some((13, 78)) s=Some((10, 13, 0))[]e[]{For r=15..45 b=None s=None[i:Let@24..29:24#1ch0d|]e[]{Block r=43..45 b=None s=None[]e[]}}{For r=46..76 b=None s=None[i:Let@55..60:55#1ch0d|]e[]{Block r=74..76 b=None s=None[]e[]}}}",
        "Module r=0..71 b=None s=None[f:Function@0..71:9#1ch0d|]e[]{FunctionBody r=10..71 b=Some((13, 71)) s=Some((10, 13, 0))[]e[]{Block r=15..69 b=None s=None[]e[]{Block r=19..39 b=None s=None[]e[]{Block r=21..37 b=None s=None[]e[]{FunctionBody r=28..36 b=Some((34, 36)) s=Some((28, 34, 0))[]e[]{Block r=34..36 b=None s=None[]e[]}}}}{Catch r=40..69 b=None s=None[e:Parameter@40..69:47#1ch0d|]e[]{Block r=50..69 b=None s=None[]e[]{Block r=52..67 b=None s=None[]e[]{FunctionBody r=58..66 b=Some((64, 66)) s=Some((58, 64, 0))[]e[]{Block r=64..66 b=None s=None[]e[]}}}}}}}",
        "Module r=0..31 b=None s=None[a:Const@6..17:6#1ch0d|b:Const@19..30:19#1ch0d|]e[]{FunctionBody r=10..17 b=Some((10, 17)) s=Some((10, 10, 0))[]e[]}{FunctionBody r=23..30 b=Some((23, 30)) s=Some((23, 23, 0))[]e[]}",
        "Module r=0..22 b=None s=None[a:Const@7..8:7#1ch0d|b:Const@10..11:10#1ch0d|]e[]",
        "Module r=0..26 b=None s=None[x:Const@8..9:8#1ch0d|z:Const@14..15:14#1ch0d|]e[]",
        "Module r=0..37 b=None s=None[Copy:TypeAlias@0..19:5#1ch0d|]e[]",
        "Module r=0..37 b=None s=None[f:Function@0..37:9#1ch0d|]e[]{FunctionBody r=10..37 b=Some((13, 37)) s=Some((10, 13, 0))[]e[]{Block r=22..34 b=None s=None[]e[]}}",
        "Module r=0..36 b=None s=None[d:Function@0..36:17#1ch0d|]e[]{FunctionBody r=18..36 b=None s=Some((18, 36, 1))[a:Parameter@19..28:19#1ch0d|]e[]}",
        "Module r=0..112 b=None s=None[overload:Function@0..35:9#3ch0d|overload:Function@36..71:9#3ch0d|overload:Function@72..112:9#3ch0d|]e[]{FunctionBody r=17..35 b=None s=Some((17, 35, 1))[a:Parameter@18..27:18#1ch0d|]e[]}{FunctionBody r=53..71 b=None s=Some((53, 71, 1))[a:Parameter@54..63:54#1ch0d|]e[]}{FunctionBody r=89..112 b=Some((110, 112)) s=Some((89, 110, 1))[a:Parameter@90..108:90#1ch0d|]e[]}",
        "Module r=0..37 b=None s=None[A:Class@0..18:6#1ch1d|B:Class@19..37:25#1ch1d|]e[]{FunctionBody r=11..16 b=Some((14, 16)) s=Some((11, 14, 0))[]e[]}{FunctionBody r=30..35 b=Some((33, 35)) s=Some((30, 33, 0))[]e[]}",
        "Module r=0..39 b=None s=None[f:Function@0..39:9#1ch0d|]e[]{FunctionBody r=10..39 b=Some((13, 39)) s=Some((10, 13, 0))[Inner:Class@15..37:21#1ch1d|]e[]{FunctionBody r=30..35 b=Some((33, 35)) s=Some((30, 33, 0))[]e[]}}",
        "Module r=0..44 b=None s=None[f:Function@0..44:9#1ch0d|]e[]{FunctionBody r=10..44 b=Some((13, 44)) s=Some((10, 13, 0))[C:Const@21..41:21#1ch0d|]e[]{Block r=25..41 b=Some((31, 41)) s=None[]e[]{FunctionBody r=34..39 b=Some((37, 39)) s=Some((34, 37, 0))[]e[]}}}",
        "Module r=0..47 b=None s=None[C:Class@0..47:6#1ch0d|]e[]{Block r=17..45 b=None s=None[a:Let@23..28:23#1ch0d|box:Let@30..37:30#1ch0d|]e[]}",
        "Module r=0..56 b=None s=None[C:Const@6..55:6#1ch0d|]e[]{Block r=10..55 b=Some((16, 55)) s=None[]e[]{Block r=25..53 b=None s=None[a:Let@31..36:31#1ch0d|box:Let@38..45:38#1ch0d|]e[]}}",
        "Module r=0..25 b=None s=None[h:Const@6..24:6#1ch0d|]e[]{FunctionBody r=10..24 b=Some((10, 24)) s=Some((12, 12, 1))[a:Parameter@13..18:15#1ch0d|]e[]}",
        "Module r=0..63 b=None s=None[h:Const@6..62:6#1ch0d|]e[]{FunctionBody r=10..62 b=Some((10, 62)) s=Some((50, 50, 1))[a:Parameter@51..56:53#1ch0d|]e[]}",
        "Module r=0..20 b=None s=None[C:Class@0..20:6#1ch0d|]e[]{FunctionBody r=13..18 b=Some((16, 18)) s=Some((13, 16, 0))[]e[]}",
        "Module r=0..21 b=None s=None[S:Struct@0..21:7#1ch0d|]e[]{FunctionBody r=14..19 b=Some((17, 19)) s=Some((14, 17, 0))[]e[]}",
        "Module r=0..25 b=None s=None[C:Class@0..25:6#1ch0d|]e[]{FunctionBody r=18..23 b=Some((21, 23)) s=Some((18, 21, 0))[]e[]}",
        "Module r=0..37 b=None s=None[C:Class@0..37:6#1ch0d|]e[]{FunctionBody r=13..26 b=Some((16, 26)) s=Some((13, 16, 0))[a:Let@22..23:22#1ch0d|]e[]}{FunctionBody r=30..35 b=Some((33, 35)) s=Some((30, 33, 0))[]e[]}",
        "Module r=0..20 b=None s=None[f:Function@0..20:9#1ch0d|]e[]{FunctionBody r=10..20 b=Some((18, 20)) s=Some((10, 18, 3))[a:Parameter@11..12:11#1ch0d|b:Parameter@13..14:13#1ch0d|c:Parameter@15..16:15#1ch0d|]e[]}",
        "Module r=0..22 b=None s=None[f:Function@0..22:9#1ch0d|]e[]{FunctionBody r=10..22 b=Some((20, 22)) s=Some((10, 20, 4))[a:Parameter@11..12:11#1ch0d|b:Parameter@13..14:13#1ch0d|c:Parameter@15..16:15#1ch0d|d:Parameter@17..18:17#1ch0d|]e[]}",
        "Module r=0..21 b=None s=None[f:Function@0..21:9#1ch0d|]e[]{FunctionBody r=10..21 b=Some((19, 21)) s=Some((10, 19, 3))[a:Parameter@11..12:11#1ch0d|b:Parameter@14..15:14#1ch0d|c:Parameter@16..17:16#1ch0d|]e[]}",
        "Module r=0..21 b=None s=None[f:Function@0..21:9#1ch0d|]e[]{FunctionBody r=10..21 b=Some((19, 21)) s=Some((10, 19, 3))[a:Parameter@11..12:11#1ch0d|b:Parameter@13..14:13#1ch0d|c:Parameter@16..17:16#1ch0d|]e[]}",
        "Module r=0..24 b=None s=None[f:Function@0..24:9#1ch0d|]e[]{FunctionBody r=10..24 b=Some((22, 24)) s=Some((10, 22, 3))[a:Parameter@11..16:11#1ch0d|b:Parameter@17..18:17#1ch0d|c:Parameter@19..20:19#1ch0d|]e[]}",
        "Module r=0..26 b=None s=None[f:Function@0..26:9#1ch0d|]e[]{FunctionBody r=10..26 b=Some((24, 26)) s=Some((10, 24, 3))[a:Parameter@11..14:12#1ch0d|b:Parameter@15..18:16#1ch0d|c:Parameter@19..22:20#1ch0d|]e[]}",
        "Module r=0..45 b=None s=None[f:Function@0..45:9#1ch0d|]e[]{FunctionBody r=10..45 b=Some((43, 45)) s=Some((10, 43, 3))[a:Parameter@11..20:11#1ch0d|b:Parameter@21..30:21#1ch0d|c:Parameter@31..41:31#1ch0d|]e[]}",
        "Module r=0..29 b=None s=None[C:Class@0..29:6#1ch1d|]e[]{Block r=17..20 b=None s=None[]e[]}{FunctionBody r=22..27 b=Some((25, 27)) s=Some((22, 25, 0))[]e[]}",
        "Module r=0..52 b=None s=None[C:Class@0..52:6#1ch0d|]e[]{Block r=17..50 b=None s=None[D:Class@19..48:25#1ch0d|]e[]{Block r=36..46 b=None s=None[x:Let@42..43:42#1ch0d|]e[]}}",
        "Module r=0..29 b=None s=None[C:Const@6..28:6#1ch0d|]e[]{Block r=10..28 b=Some((16, 28)) s=None[]e[]{FunctionBody r=21..26 b=Some((24, 26)) s=Some((21, 24, 0))[]e[]}}",
        "Module r=0..37 b=None s=None[f:Function@0..37:9#1ch0d|]e[]{FunctionBody r=10..37 b=Some((13, 37)) s=Some((10, 13, 0))[C:Class@15..35:21#1ch0d|]e[]{FunctionBody r=28..33 b=Some((31, 33)) s=Some((28, 31, 0))[]e[]}}",
        "Module r=0..40 b=None s=None[C:Class@0..40:6#1ch0d|]e[]{Block r=17..38 b=None s=None[f:Let@23..35:23#1ch0d|]e[]{FunctionBody r=27..35 b=Some((33, 35)) s=Some((27, 33, 0))[]e[]{Block r=33..35 b=None s=None[]e[]}}}",
        "Module r=0..22 b=None s=None[f:Function@0..22:9#1ch0d|]e[]{FunctionBody r=10..22 b=Some((20, 22)) s=Some((10, 20, 2))[a:Parameter@11..12:11#1ch0d|b:Parameter@17..18:17#1ch0d|]e[]}",
        "Module r=0..26 b=None s=None[f:Function@0..26:9#1ch0d|]e[]{FunctionBody r=10..26 b=Some((24, 26)) s=Some((10, 24, 2))[a:Parameter@11..16:11#1ch0d|b:Parameter@21..22:21#1ch0d|]e[]}",
        "Module r=0..22 b=None s=None[f:Function@0..22:9#1ch0d|]e[]{FunctionBody r=10..22 b=Some((20, 22)) s=Some((10, 20, 2))[a:Parameter@15..16:15#1ch0d|b:Parameter@17..18:17#1ch0d|]e[]}",
        "Module r=0..30 b=None s=None[f:Function@0..30:9#1ch0d|]e[]{FunctionBody r=10..30 b=Some((28, 30)) s=Some((10, 28, 2))[a:Parameter@11..20:11#1ch0d|b:Parameter@25..26:25#1ch0d|]e[]}",
        "Module r=0..30 b=None s=None[f:Function@0..30:9#1ch0d|]e[]{FunctionBody r=10..30 b=Some((28, 30)) s=Some((10, 28, 4))[a:Parameter@11..12:11#1ch0d|b:Parameter@17..18:17#1ch0d|c:Parameter@19..20:19#1ch0d|d:Parameter@25..26:25#1ch0d|]e[]}",
        "Module r=0..25 b=None s=None[f:Function@0..25:9#1ch0d|]e[]{FunctionBody r=10..25 b=Some((23, 25)) s=Some((10, 23, 2))[a:Parameter@11..15:14#1ch0d|b:Parameter@20..21:20#1ch0d|]e[]}",
        "Module r=0..24 b=None s=None[f:Function@0..24:9#1ch0d|]e[]{FunctionBody r=10..24 b=Some((22, 24)) s=Some((10, 22, 2))[a:Parameter@11..12:11#1ch0d|b:Parameter@19..20:19#1ch0d|]e[]}",
        "Module r=0..21 b=None s=None[f:Function@0..21:9#1ch0d|]e[]{FunctionBody r=10..21 b=Some((19, 21)) s=Some((10, 19, 2))[a:Parameter@11..12:11#1ch0d|b:Parameter@13..17:16#1ch0d|]e[]}",
        "Module r=0..23 b=None s=None[f:Function@0..23:9#1ch0d|]e[]{FunctionBody r=10..23 b=Some((21, 23)) s=Some((10, 21, 3))[a:Parameter@11..12:11#1ch0d|b:Parameter@13..17:16#1ch0d|c:Parameter@18..19:18#1ch0d|]e[]}",
        "Module r=0..24 b=None s=None[f:Function@0..24:9#1ch0d|]e[]{FunctionBody r=10..24 b=Some((22, 24)) s=Some((10, 22, 2))[a:Parameter@11..12:11#1ch0d|b:Parameter@13..20:19#1ch0d|]e[]}",
        "Module r=0..24 b=None s=None[f:Function@0..24:9#1ch0d|]e[]{FunctionBody r=10..24 b=Some((22, 24)) s=Some((10, 22, 2))[a:Parameter@11..12:11#1ch0d|b:Parameter@13..20:19#1ch0d|]e[]}",
        "Module r=0..25 b=None s=None[f:Function@0..25:9#1ch0d|]e[]{FunctionBody r=10..25 b=Some((23, 25)) s=Some((10, 23, 2))[a:Parameter@11..12:11#1ch0d|b:Parameter@13..21:16#1ch0d|]e[]}",
        "Module r=0..23 b=None s=None[f:Function@0..23:9#1ch0d|]e[]{FunctionBody r=10..23 b=Some((21, 23)) s=Some((10, 21, 2))[a:Parameter@11..12:11#1ch0d|b:Parameter@13..19:18#1ch0d|]e[]}",
        "Module r=0..23 b=None s=None[f:Function@0..23:9#1ch0d|]e[]{FunctionBody r=10..23 b=Some((21, 23)) s=Some((10, 21, 1))[a:Parameter@15..19:18#1ch0d|]e[]}",
        "Module r=0..24 b=None s=None[f:Function@0..24:9#1ch0d|]e[]{FunctionBody r=10..24 b=Some((22, 24)) s=Some((10, 22, 2))[a:Parameter@11..15:14#1ch0d|b:Parameter@16..20:19#1ch0d|]e[]}",
        "Module r=0..25 b=None s=None[f:Function@0..25:9#1ch0d|]e[]{FunctionBody r=10..25 b=Some((23, 25)) s=Some((10, 23, 2))[a:Parameter@11..15:14#1ch0d|b:Parameter@17..21:20#1ch0d|]e[]}",
        "Module r=0..28 b=None s=None[f:Function@0..28:9#1ch0d|]e[]{FunctionBody r=10..28 b=Some((26, 28)) s=Some((10, 26, 1))[rest:Parameter@11..24:20#1ch0d|]e[]}",
        "Module r=0..33 b=None s=None[f:Function@0..33:9#1ch0d|]e[]{FunctionBody r=10..33 b=Some((31, 33)) s=Some((10, 31, 1))[value:Parameter@11..29:24#1ch0d|]e[]}",
        "Module r=0..31 b=None s=None[f:Function@0..31:9#1ch0d|]e[]{FunctionBody r=10..31 b=Some((29, 31)) s=Some((10, 29, 2))[a:Parameter@11..12:11#1ch0d|b:Parameter@13..27:26#1ch0d|]e[]}",
        "Module r=0..24 b=None s=None[C:Class@0..24:6#1ch1d|]e[]{FunctionBody r=11..22 b=Some((20, 22)) s=Some((11, 20, 2))[a:Parameter@12..13:12#1ch0d|b:Parameter@14..18:17#1ch0d|]e[]}",
        "Module r=0..25 b=None s=None[S:Struct@0..25:7#1ch1d|]e[]{FunctionBody r=12..23 b=Some((21, 23)) s=Some((12, 21, 2))[a:Parameter@13..14:13#1ch0d|b:Parameter@15..19:18#1ch0d|]e[]}",
        "Module r=0..30 b=None s=None[f:Function@0..30:9#1ch0d|]e[]{FunctionBody r=10..30 b=Some((28, 30)) s=Some((10, 28, 2))[a:Parameter@11..12:11#1ch0d|b:Parameter@13..26:25#1ch0d|]e[]}",
        "Module r=0..25 b=None s=None[f:Function@0..25:9#1ch0d|]e[]{FunctionBody r=10..25 b=Some((23, 25)) s=Some((10, 23, 2))[a:Parameter@15..19:18#1ch0d|b:Parameter@20..21:20#1ch0d|]e[]}",
        "Module r=0..22 b=None s=None[f:Function@0..22:9#1ch0d|]e[]{FunctionBody r=10..22 b=Some((20, 22)) s=Some((10, 20, 2))[D:Parameter@15..16:15#1ch0d|a:Parameter@17..18:17#1ch0d|]e[]}",
        "Module r=0..25 b=None s=None[f:Function@0..19:9#1ch0d|]e[]{FunctionBody r=10..19 b=Some((19, 19)) s=Some((10, 19, 1))[D:Parameter@15..16:15#1ch0d|]e[]}{Block r=23..25 b=None s=None[]e[]}",
        "Module r=0..25 b=None s=None[f:Function@0..25:9#1ch0d|]e[]{FunctionBody r=10..25 b=Some((23, 25)) s=Some((10, 23, 2))[D:Parameter@15..16:15#1ch0d|a:Parameter@17..21:20#1ch0d|]e[]}",
        "Module r=0..24 b=None s=None[f:Function@0..24:9#1ch0d|]e[]{FunctionBody r=10..24 b=Some((22, 24)) s=Some((10, 22, 2))[D:Parameter@15..16:15#1ch0d|a:Parameter@17..20:18#1ch0d|]e[]}",
        "Module r=0..24 b=None s=None[f:Function@0..24:9#1ch0d|]e[]{FunctionBody r=10..24 b=Some((22, 24)) s=Some((10, 22, 2))[D:Parameter@15..16:15#1ch0d|a:Parameter@17..20:18#1ch0d|]e[]}",
        "Module r=0..27 b=None s=None[f:Function@0..27:9#1ch0d|]e[]{FunctionBody r=10..27 b=Some((25, 27)) s=Some((10, 25, 3))[D:Parameter@15..16:15#1ch0d|a:Parameter@17..18:17#1ch0d|b:Parameter@19..23:22#1ch0d|]e[]}",
        "Module r=0..27 b=None s=None[f:Function@0..21:9#1ch0d|]e[]{FunctionBody r=10..21 b=Some((21, 21)) s=Some((10, 21, 2))[D:Parameter@15..16:15#1ch0d|T:Parameter@17..18:17#1ch0d|]e[]}{Block r=25..27 b=None s=None[]e[]}",
        "Module r=0..25 b=None s=None[f:Function@0..25:9#1ch0d|]e[]{FunctionBody r=10..25 b=Some((23, 25)) s=Some((10, 23, 3))[ns:Parameter@15..17:15#1ch0d|D:Parameter@18..19:18#1ch0d|a:Parameter@20..21:20#1ch0d|]e[]}",
        "Module r=0..26 b=None s=None[f:Function@0..26:9#1ch0d|]e[]{FunctionBody r=10..26 b=Some((24, 26)) s=Some((10, 24, 2))[D:Parameter@15..16:15#1ch0d|a:Parameter@17..22:17#1ch0d|]e[]}",
        "Module r=0..26 b=None s=None[f:Function@0..26:9#1ch0d|]e[]{FunctionBody r=10..26 b=Some((24, 26)) s=Some((10, 24, 1))[a:Parameter@18..22:21#1ch0d|]e[]}",
        "Module r=0..22 b=None s=None[f:Function@0..22:9#1ch0d|]e[]{FunctionBody r=10..22 b=Some((20, 22)) s=Some((10, 20, 2))[a:Parameter@11..12:11#1ch0d|a:Parameter@13..18:17#1ch0d|]e[]}",
        "Module r=0..24 b=None s=None[f:Function@0..24:9#1ch0d|]e[]{FunctionBody r=10..24 b=Some((22, 24)) s=Some((10, 22, 1))[a:Parameter@19..20:19#1ch0d|]e[]}",
        "Module r=0..24 b=None s=None[f:Function@0..24:9#1ch0d|]e[]{FunctionBody r=10..24 b=Some((22, 24)) s=Some((10, 22, 1))[a:Parameter@15..20:19#1ch0d|]e[]}",
        "Module r=0..28 b=None s=None[f:Function@0..28:9#1ch0d|]e[]{FunctionBody r=10..28 b=Some((26, 28)) s=Some((10, 26, 2))[a:Parameter@11..15:11#1ch0d|number:Parameter@18..24:18#1ch0d|]e[]}",
        "Module r=0..34 b=None s=None[f:Function@0..34:9#1ch0d|]e[]{FunctionBody r=10..34 b=Some((32, 34)) s=Some((10, 32, 2))[a:Parameter@11..21:11#1ch0d|number:Parameter@24..30:24#1ch0d|]e[]}",
        "Module r=0..32 b=None s=None[f:Function@0..32:9#1ch0d|]e[]{FunctionBody r=10..32 b=Some((30, 32)) s=Some((10, 30, 1))[number:Parameter@13..28:13#1ch0d|]e[]}",
        "Module r=0..28 b=None s=None[f:Function@0..28:9#1ch0d|]e[]{FunctionBody r=10..28 b=Some((26, 28)) s=Some((10, 26, 1))[a:Parameter@19..24:23#1ch0d|]e[]}",
        "Module r=0..25 b=None s=None[f:Function@0..25:9#1ch0d|]e[]{FunctionBody r=10..25 b=Some((23, 25)) s=Some((10, 23, 3))[a:Parameter@11..12:11#1ch0d|D:Parameter@18..19:18#1ch0d|b:Parameter@20..21:20#1ch0d|]e[]}",
    ];

    /// Count scopes by kind and the total symbols: the aggregate half of the
    /// frozen oracle.
    fn count_scopes(scope: &Scope, counts: &mut [usize; 6]) {
        let slot = match scope.kind {
            ScopeKind::Module => 0,
            ScopeKind::Block => 1,
            ScopeKind::FunctionBody => 2,
            ScopeKind::For => 3,
            ScopeKind::Catch => 4,
        };
        counts[slot] += 1;
        counts[5] += scope.symbols.len();
        for child in &scope.child_scopes {
            count_scopes(child, counts);
        }
    }

    #[test]
    fn the_scope_trees_match_the_frozen_pre_migration_binder() {
        let mut counts = [0usize; 6];
        for (source, frozen) in SCOPE_SHAPES.iter().zip(FROZEN_SCOPE_RENDERINGS) {
            let parsed = crate::syntax::parse(source);
            let scope = bind_module(&parsed, &[]);
            let mut rendered = String::new();
            render_scope(&scope, &mut rendered);
            assert_eq!(&rendered, frozen, "scope tree changed for {source:?}");
            count_scopes(&scope, &mut counts);
        }
        assert_eq!(
            SCOPE_SHAPES.len(),
            124,
            "the shape matrix is pinned: a new shape must raise this count explicitly",
        );
        assert_eq!(
            FROZEN_SCOPE_RENDERINGS.len(),
            SCOPE_SHAPES.len(),
            "every shape carries its frozen tree",
        );
        assert_eq!(
            counts,
            [124, 96, 121, 6, 2, 262],
            "module/block/function-body/for/catch scopes and symbols are measured; a scope or \
             symbol change must update this literal",
        );
    }

    #[test]
    fn the_corpus_scope_shape_matches_the_frozen_pre_migration_counts() {
        let cases = corpus_sources();
        let mut counts = [0usize; 6];
        let mut errors = 0usize;
        for (_, source) in &cases {
            let parsed = crate::syntax::parse(source);
            let scope = bind_module(&parsed, &[]);
            errors += scope.errors.len();
            count_scopes(&scope, &mut counts);
        }
        assert_eq!(cases.len(), 220, "the migrated corpus is pinned");
        assert_eq!(
            counts,
            [220, 169, 168, 6, 1, 362],
            "module/block/function-body/for/catch scopes and symbols are measured over the \
             corpus; a scope or symbol change must update this literal",
        );
        assert_eq!(errors, 1, "the corpus's binder diagnostics are pinned");
    }

    #[test]
    fn the_signature_corpus_agrees_callable_for_callable() {
        let mut callables = 0usize;
        let cases = corpus_sources();
        for (label, source) in &cases {
            assert_signature_differential(label, source, &mut callables);
        }
        assert_eq!(
            cases.len(),
            220,
            "the migrated positive + recovery corpus is pinned",
        );
        assert_eq!(
            callables, 170,
            "the corpus's callable count is measured; a view, parser or corpus change must \
             update it",
        );
    }
}
