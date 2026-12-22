//! The crate's one answer to "what role does this identifier token play?"
//!
//! Two consumers used to answer it with two readers over the same CST:
//! `analysis::unused_imports`'s `is_reference` and
//! `features::highlight`'s `classify`. They had drifted — an ArkUI leading-dot
//! argument, a component attribute argument, an enum member's initializer and a
//! handful of flat member names were reads to the diagnostic and `Text` to the
//! highlight — and neither could take the other's answer: `highlight` is a
//! higher layer (`tests/architecture/layer_guard.rs`), and its *text* answer is
//! a policy the diagnostic must read as *not a use*.
//!
//! This module is the convergence: a protocol-independent, pure classifier
//! owned by `analysis`, with no `lsp_types` and no `features` dependency. Its
//! input is the lossless CST and the file's own [`NamespaceIndex`]; its output
//! is one [`SyntaxRole`].
//!
//! # The five roles
//!
//! * [`Declaration`](SyntaxRole::Declaration) — the token introduces a name: a
//!   binding, a declared class/struct/interface/enum/type/namespace/function
//!   name, a type parameter, a field, a type member, an import clause's own
//!   spelling, a property key, a destructuring key, a label;
//! * [`Reference`](SyntaxRole::Reference) — the token reads the binding it
//!   spells: an expression name, a type name, a shorthand property, a heritage
//!   callee, a local re-export specifier, a decorator;
//! * [`Write`](SyntaxRole::Write) — the token writes a binding without reading
//!   it: an assignment target, a compound assignment, an update operand, a
//!   `for`-of/`for`-in target. A write is a **syntactic** fact (an enclosing
//!   assignment/update node says so), so it lives here rather than in the
//!   highlight;
//! * [`Member`](SyntaxRole::Member) — the token names a property or member of
//!   another value (`obj.name`, `other.T`), which reads that value's surface
//!   and never a lexical binding;
//! * [`Undecidable`](SyntaxRole::Undecidable) — the syntax does not decide: a
//!   label reference (`break label`), the alias side of an export clause, a
//!   keyword, damaged input, or a token no node carries.
//!
//! `Undecidable` is a **first-class result**, not a synonym for "not a read".
//! Each consumer keeps its own conservative choice, pinned by its own test:
//!
//! | role | `unused_imports` | `features::highlight` |
//! | --- | --- | --- |
//! | `Declaration` | not a use | `Write` |
//! | `Reference` | **a use** | `Read` |
//! | `Write` (local) | not a use | `Write` |
//! | `Member` | not a use | `Read` |
//! | `Undecidable` | not a use (the warning stays) | `Text` |
//!
//! The diagnostic never clears a warning on `Undecidable`; the highlight never
//! guesses a `Read` there. The only answers that moved are the highlight's
//! `Text` fallbacks for flat runs the shared reader decides — never a `Read`
//! where a binding is not read.
//!
//! One row needs its two readers kept apart. The diagnostic walks tokens with
//! no ancestors in hand, so it reads the **node-local** answer, where an
//! assignment target is the parser's `IdentifierExpression` — a
//! [`Reference`](SyntaxRole::Reference), the "a write is still an occurrence"
//! reading pinned. The highlight locates one token and reads
//! [`role_at`], where the enclosing assignment refines it to
//! [`Write`](SyntaxRole::Write). `Write` in the *walk's* answer is only a flat
//! `for` head's target tokens. Both readers share the same arm table; only the
//! ancestor refinement differs.
//!
//! The `for_each_reference` walk answers `Reference` alone — it is the
//! occurrence reader the unused-import rule and the unresolved-identifier rule
//!  share, and both ask exactly "is this token a read?".
//!
//! # Two entries, one arm table
//!
//! The role is decided from the **innermost node that carries the token**
//! ([`role_of_child`]), which is what the one-pass walk can afford: a flat
//! run's own tokens decide it, a node with a structured child never looks
//! outward, and a large object literal is answered in one linear pass with no
//! per-literal state.
//!
//! A *located* token is answered by [`role_at`], which locates it with
//! [`locate`]'s frame-stack walk and refines the node-local answer with the
//! enclosing write context: the same `IdentifierExpression` is a `Reference`
//! on the right of `=` and a `Write` on its left. That is the only place an
//! ancestor is read, and it is the highlight's write rule moved here so the
//! semantic-token classifier cannot disagree with it.
//!
//! [`role_of_child`] and [`role_at`] share one arm table; neither keeps a
//! second copy of a flat-run reader, and no arm consults a consumer.

use crate::analysis::namespace::NamespaceIndex;
use crate::analysis::symbol::Namespace;
use crate::syntax::green::{GreenElement, GreenNode, GreenToken};
use crate::syntax::typed_ast::declarations::NodeRef;
use crate::syntax::typed_ast::import_export::{ExportClause, ExportSpelling};
use crate::syntax::{SyntaxKind, TokenKind, reserved_word};
use crate::text::{TextPosition, TextRange};

/// The syntactic role of one identifier token.
///
/// The five variants are the crate's whole vocabulary for "what does this
/// token do at its own position"; the module doc carries the projection each
/// consumer applies. Consumers match on this and nothing else — there is no
/// second classifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyntaxRole {
    /// The token introduces a name (a binding, a declared name, a property or
    /// destructuring key, a label, an import clause's spelling).
    Declaration,
    /// The token reads the binding it spells.
    Reference,
    /// The token writes a binding without reading it (an assignment target, an
    /// update operand, a `for`-of/`for`-in target).
    Write,
    /// The token names a property or member of another value.
    Member,
    /// The syntax does not decide the token's role.
    Undecidable,
}

/// Visit every identifier occurrence of `green` whose syntax proves it is a
/// **read** of a binding, in document order.
///
/// This is the crate's one structural occurrence reader: the unused-import rule
/// ([`crate::analysis::unused_imports`]) enumerates the occurrences it may
/// claim here, and the unresolved-identifier rule
///  enumerates its candidates
/// here and adds its own namespace filter on top. "Proves it is a read" is
/// exactly [`SyntaxRole::Reference`]: a declaration name, a property key, a
/// member name, a label and an undecided position are all refused, so no
/// consumer can mistake one for a use by accident.
///
/// Iterative on purpose: the CST is lossless and arbitrarily deep (the parser
/// builds `a.b.c…` and `1+1+…` chains with loops), and this walk runs over
/// every freshly parsed file the check pipeline loads — the same reason
/// [`NamespaceIndex::build`] and its type siblings are iterative. Each token is
/// classified from its **parent node** alone ([`role_of_child`]), so the walk
/// is one pass, linear in the file size, with no per-literal state.
pub(crate) fn for_each_reference(
    green: &GreenNode,
    namespaces: &NamespaceIndex,
    visit: impl FnMut(&str, TextRange),
) {
    for_each_identified_role(
        green,
        namespaces,
        None,
        |role| role == SyntaxRole::Reference,
        visit,
    );
}

/// Visit every identifier occurrence whose syntax proves it is a **member
/// read or write**.
pub(crate) fn for_each_member_reference(
    green: &GreenNode,
    namespaces: &NamespaceIndex,
    visit: impl FnMut(&str, TextRange),
) {
    for_each_identified_role(
        green,
        namespaces,
        None,
        |role| role == SyntaxRole::Member,
        visit,
    );
}

/// Visit every reference-role occurrence that spells `name`.
///
/// The name filter runs before [`role_of_child`], so callers that need one
/// keyword do not classify every other identifier in the file.
pub(crate) fn for_each_named_reference(
    green: &GreenNode,
    namespaces: &NamespaceIndex,
    name: &str,
    mut visit: impl FnMut(TextRange),
) {
    for_each_identified_role(
        green,
        namespaces,
        Some(name),
        |role| role == SyntaxRole::Reference,
        |spelling, range| {
            if spelling == name {
                visit(range);
            }
        },
    );
}

fn for_each_identified_role(
    green: &GreenNode,
    namespaces: &NamespaceIndex,
    name: Option<&str>,
    wanted: impl Fn(SyntaxRole) -> bool,
    mut visit: impl FnMut(&str, TextRange),
) {
    let mut stack: Vec<(GreenNode, u32)> = vec![(green.clone(), 0u32)];
    while let Some((node, start)) = stack.pop() {
        let children = node.children();
        let mut offsets = Vec::with_capacity(children.len());
        let mut cursor = start;
        for child in children.clone() {
            offsets.push(cursor);
            cursor += u32::from(child.text_len());
        }
        for (index, child) in children.iter().enumerate().rev() {
            match child {
                GreenElement::Node(inner) => stack.push((inner, offsets[index])),
                GreenElement::Token(token)
                    if token.kind() == SyntaxKind::Token(TokenKind::Ident) =>
                {
                    if name.is_some_and(|name| token.text() != name) {
                        continue;
                    }
                    let range = TextRange::new(
                        offsets[index].into(),
                        (offsets[index] + u32::from(token.text_len())).into(),
                    );
                    if wanted(role_of_child(&node, index, start, range, namespaces)) {
                        visit(token.text(), range);
                    }
                }
                GreenElement::Token(_) => {}
            }
        }
    }
}

/// The role of the identifier token whose span is exactly `target`, refined by
/// the enclosing write context; [`SyntaxRole::Undecidable`] when the tree
/// carries no token with that span.
///
/// `namespaces` must be the [`NamespaceIndex`] of `root`'s own tree: the
/// type/value space of an occurrence is the index's answer, not a second
/// structural guess here (a `typeof` operand and a type predicate's subject are
/// value occurrences inside type syntax, and only the index records those
/// overrides).
pub(crate) fn role_at(
    root: &GreenNode,
    namespaces: &NamespaceIndex,
    target: TextRange,
) -> SyntaxRole {
    let mut path = Vec::new();
    if !locate(root, 0, target, &mut path) {
        return SyntaxRole::Undecidable;
    }
    let Some(parent) = path.last() else {
        return SyntaxRole::Undecidable;
    };
    let local = role_of_child(&parent.node, parent.child, parent.start, target, namespaces);
    // Only a name that is *read* can be a write: a declaration name, a
    // property key, a label and an undecided token are not assignment targets,
    // and the write context must not relabel them.
    if !matches!(local, SyntaxRole::Reference | SyntaxRole::Member) {
        return local;
    }
    if namespaces.namespace_at(target.start()) == Namespace::Type {
        return local;
    }
    write_context(&path).unwrap_or(local)
}

/// The role of the token at child `index` of `node`, from that node alone.
///
/// The value space is decided structurally, and the first question is what the
/// parser built. It wraps **some** expression-position names in an
/// [`SyntaxKind::IdentifierExpression`] — a plain expression, a member's
/// qualifier, a C-style `for`-head section, most statement positions — and
/// gives every object-literal element a member node of its own: a
/// [`SyntaxKind::PropertyAssignment`] (the key declares, the value is a child
/// node), a [`SyntaxKind::ShorthandPropertyAssignment`] (the key reads), a
/// `FunctionDeclaration` method (the name declares, the body is a real
/// statement block) or a `SpreadElement`. Those nodes have their own arms
/// below, so an ordinary object-literal element is not a flat token run.
///
/// The remaining flat token runs this reader decides from the tokens alone are:
///
/// * a heritage clause (`class D extends Base`),
/// * an enum member's initializer,
/// * an `export { … }` specifier list — read through the typed clause view
///   ([`export_role`]), not from the tokens here,
/// * a declaration's decorator prefix — the decorator's own name and every
///   token of its argument list ([`in_decorator_prefix`], so `@StorageLink(T)`
///   reads `T` on any declaration kind),
/// * a member name (`obj.name`),
/// * a label, and
/// * an **assignment**-target `for (x of xs)` head.
///
/// An [`SyntaxKind::ObjectExpression`] is *almost* not one of them: an ordinary
/// element is a member node with its own arm above. The one residual flat run
/// the parser leaves on the literal is the ArkUI leading-dot tolerance element
/// (`{ .width(T) }`), whose shared attribute chain carries the attribute member
/// name and its arguments as bare tokens with no node of their own. That run
/// gets the same reader as the component attribute tail ([`flat_run_role`]):
/// the member name after `.`/`?.` is a [`SyntaxRole::Member`], its arguments
/// are [`SyntaxRole::Reference`]s, and a nested literal or call in an argument
/// is a structured node classified on its own.
///
/// Anything else in a flat token run is punctuation, a keyword or a shape no
/// arm covers, and is [`SyntaxRole::Undecidable`] — the conservative
/// direction: an undecided token is not a read, so `unused_imports` leaves the
/// warning in place rather than inventing a use, and `highlight` renders
/// `Text` rather than guessing a `Read`.
///
/// The type space is decided by the [`NamespaceIndex`]: inside pure type syntax
/// every identifier names a type, except the one that declares it and except
/// the **right-hand** segment of a qualified name. Both guards are the same two
/// the value space applies, and the member guard is not optional: a
/// [`SyntaxKind::QualifiedType`] node carries `qualifier . member`, and without
/// it every one of these shapes counted a same-named import as read —
///
/// * `type X = other.T` and `type X = other.T.C`
/// * `let x: other.T`
/// * `interface I extends other.T {}`, `class C implements other.T {}`
/// * `interface I { p: other.T }`, `type X = { p: other.T }`
/// * `function f(): other.T`
/// * `type X = other.T<number>`
///
/// The **first** segment is the qualifier and stays a read (`ns.Base` uses
/// `ns`); every segment after a `.`/`?.` names a property of the qualifier and
/// never reads a top-level binding. A `typeof` operand is unaffected: it is a
/// **value** override in [`NamespaceIndex`], so it never reaches this branch.
fn role_of_child(
    node: &GreenNode,
    index: usize,
    node_start: u32,
    target: TextRange,
    namespaces: &NamespaceIndex,
) -> SyntaxRole {
    if matches!(
        node.children().get(index),
        Some(GreenElement::Token(token))
            if token.kind() == SyntaxKind::Token(TokenKind::LazyKeyword)
    ) {
        // The parser-marked ArkTS `lazy` modifier is the one identifier-shaped
        // token in an import clause that binds nothing. It is not a declaration
        // name and not a read; an ordinary `lazy` in the default-binding slot
        // remains a plain Ident and reaches the import arm below.
        return SyntaxRole::Undecidable;
    }
    if namespaces.namespace_at(TextPosition::from(u32::from(target.start()))) == Namespace::Type {
        // A field's own name is a value-space declaration, but the parser's
        // flat FieldDeclaration node also owns its type annotation. The
        // namespace index is what separates them: a token here is type syntax,
        // so the field wrapper cannot make its annotation a declaration.
        if declares_name(node, index)
            && (node.kind() != SyntaxKind::FieldDeclaration || field_declares_name(node, index))
        {
            return SyntaxRole::Declaration;
        }
        return if preceded_by_dot(node, index) {
            SyntaxRole::Member
        } else {
            SyntaxRole::Reference
        };
    }
    // A decorator name is a value reference to the decorator, never the
    // decorated declaration's own name (both are direct children). This
    // precedes every declaration arm below for the same reason the highlight's
    // reader checked it first: `@State count` names `State`, not a declaration
    // and not `count`.
    if preceded_by(node, index, "@") {
        return SyntaxRole::Reference;
    }
    // A declaration carries its decorators — and every argument inside them —
    // as flat tokens on the declaration node (`parse_decorators`), so that
    // prefix is the one expression position a declaration has outside its
    // structured children. `@StorageLink(SONG_KEY) playState = 1` reads
    // `SONG_KEY`; the decorated declaration's own tokens follow the prefix and
    // keep their own arm below. The boundary is the shared
    // [`decorator_prefix_end`] view, so the reader never re-derives it per
    // kind, and a decorator whose argument list is unterminated ends the prefix
    // instead of turning a damaged run into reads.
    if in_decorator_prefix(node, index) {
        return flat_run_role(node, index);
    }
    match node.kind() {
        SyntaxKind::IdentifierExpression => SyntaxRole::Reference,
        // A pure type node whose occurrence sits in the **value** namespace is
        // one of the two shapes [`NamespaceIndex`] records a value override
        // for — a `typeof` operand (`type X = typeof value`, `typeof value.a`)
        // or a type predicate's subject. Both name a real value and neither can
        // be a declaration, so the token reads. Without this arm the `typeof`
        // operand fell through to the flat-run default below and was refused:
        // the index had already classified it as a *value*, and the structural
        // match had no value arm for a type node. A qualified operand's own
        // member (`typeof ns.Base`) is still a member, not a read.
        SyntaxKind::TypeReference | SyntaxKind::QualifiedType | SyntaxKind::GenericType => {
            qualified_role(node, index)
        }
        SyntaxKind::MemberExpression | SyntaxKind::OptionalChainExpression => {
            qualified_role(node, index)
        }
        // ArkUI leaves the attribute chain after a component body as a flat
        // token run on the component node.  The attribute's member name does
        // not read a top-level binding, but its arguments do -- including an
        // arrow callback body (`.onClick(() => { T() })`).
        SyntaxKind::EtsComponentExpression => flat_run_role(node, index),
        SyntaxKind::ExpressionStatement
            if first_token(node)
                .is_some_and(|token| token.kind() == SyntaxKind::Token(TokenKind::Dot)) =>
        {
            flat_run_role(node, index)
        }
        // Every ordinary object-literal element is a member node with its own
        // arm below. The one shape the parser still leaves as bare tokens on
        // the literal is the ArkUI leading-dot tolerance element
        // (`{ .width(T) }`), whose shared attribute chain carries the attribute
        // member name and its arguments; the same flat-run reader as the
        // component tail above keeps the name a member and the arguments reads.
        SyntaxKind::ObjectExpression => flat_run_role(node, index),
        // A `key: value` element's key declares the property; its value is a
        // child expression node, so this arm only ever sees the key.
        SyntaxKind::PropertyAssignment => SyntaxRole::Declaration,
        // A shorthand element's key token is both the property name and a read
        // of the binding it names.
        SyntaxKind::ShorthandPropertyAssignment => SyntaxRole::Reference,
        SyntaxKind::ExportDeclaration => export_role(node, node_start, index, target),
        // A `for (… of …)` / `for (… in …)` head whose left-hand side is an
        // **assignment** target arrives as one flat run; only its right-hand
        // side reads.
        SyntaxKind::ForStatement | SyntaxKind::ForOfStatement | SyntaxKind::ForInStatement => {
            for_header_role(node, index)
        }
        // An enum member's name declares; the rest of its run is the
        // initializer, which is an ordinary value expression — and a member
        // position inside it (`A = ns.Base`) names a property.
        SyntaxKind::EnumMember => {
            if declares_first(node, index) {
                SyntaxRole::Declaration
            } else {
                qualified_role(node, index)
            }
        }
        // A class/struct header is a flat token run: the declared name binds,
        // a heritage callee (`class D extends Base`) reads, and a qualified
        // heritage name (`extends ns.Base`) is a member. A **damaged** body —
        // one the parser could not close into member nodes, as after a
        // decorator whose argument list never closes — leaves its tokens on
        // this node as well; they are not a header position, so they stay
        // undecided instead of being called reads wholesale (
        // failure path: a run the reader cannot prove is never a use).
        SyntaxKind::ClassDeclaration
        | SyntaxKind::ClassExpression
        | SyntaxKind::StructDeclaration => {
            if declares_name(node, index) {
                SyntaxRole::Declaration
            } else if follows_flat_body_open(node, index) {
                SyntaxRole::Undecidable
            } else {
                flat_run_role(node, index)
            }
        }
        // Unlike classes and structs, a function header has no expression
        // position outside its decorators, which the shared decorator-prefix
        // arm above already read. What remains directly on the node after that
        // prefix is the `function` keyword (a top-level function), the
        // declaration's own name, and separators; the parameter list and the
        // return type are child nodes.
        SyntaxKind::FunctionDeclaration => {
            if declares_name(node, index) {
                SyntaxRole::Declaration
            } else {
                SyntaxRole::Undecidable
            }
        }
        // These are flat runs whose only identifiers are a declared name, a
        // modifier or a keyword — never an expression.
        SyntaxKind::ImportDeclaration
        | SyntaxKind::BindingIdentifier
        | SyntaxKind::FieldDeclaration
        | SyntaxKind::TypeParameter
        | SyntaxKind::TypePropertySignature
        | SyntaxKind::TypeMethodSignature
        | SyntaxKind::TypeAccessorSignature
        | SyntaxKind::TypeIndexSignature
        | SyntaxKind::ObjectBindingProperty
        | SyntaxKind::LabeledStatement => SyntaxRole::Declaration,
        // A type predicate's subject (`x is Foo`) is a **value** occurrence —
        // the index records it as a value override inside type syntax — so it
        // reaches this arm and reads the parameter it names. The `is` keyword
        // (and `asserts`, which precedes the subject) is not a read.
        SyntaxKind::TypePredicate => {
            if precedes(node, index, "is") {
                SyntaxRole::Reference
            } else {
                SyntaxRole::Undecidable
            }
        }
        // A label reference (`break name`, `continue name`) names the label,
        // not a binding, and no arm here can prove which one it is.
        SyntaxKind::BreakStatement | SyntaxKind::ContinueStatement => SyntaxRole::Undecidable,
        _ => SyntaxRole::Undecidable,
    }
}

/// A `.`/`?.`-qualified position: the property is a member, the qualifier a
/// read.
fn qualified_role(node: &GreenNode, index: usize) -> SyntaxRole {
    if preceded_by_dot(node, index) {
        SyntaxRole::Member
    } else {
        SyntaxRole::Reference
    }
}

/// The role of an identifier in a flat expression run.
///
/// ArkUI attribute tails — a component's (`.onClick(…)`) and an object literal's
/// leading-dot tolerance element (`{ .width(T) }`) — and a heritage clause are
/// parsed as tokens on their owning node instead of ordinary expression nodes.
/// Most identifiers there are reads, with two locally decidable exceptions: a
/// member after `.` / `?.` and a `name:` object key (or statement label).
fn flat_run_role(node: &GreenNode, index: usize) -> SyntaxRole {
    let run = significant(node);
    let Some(position) = run.iter().position(|(child, _)| *child == index) else {
        return SyntaxRole::Undecidable;
    };
    if flat_member_name(&run, position) {
        return SyntaxRole::Member;
    }
    if flat_colon_name(&run, position) {
        return SyntaxRole::Declaration;
    }
    SyntaxRole::Reference
}

/// The role of an identifier in an `export { … }` clause.
///
/// `export { name }` is a read of the local binding; `export { name } from
/// '…'` *declares* the re-exported name and reads nothing of this file's, and
/// the alias side of `export { name as alias }` is a new name in the export
/// table, not a reference — and not a declaration of anything this file binds.
///
/// The clause's own spelling is the typed view's answer
/// ([`ExportClause::spelling_of`](crate::syntax::typed_ast::import_export::ExportClause::spelling_of)),
/// not a token walk here: `as` adjacency, the written `from` and the local-list
/// shape are the export clause's vocabulary, and the view is where its token
/// run is read. The predicate stays deliberately **coarse** — a clause that
/// spells `from` declares every name it lists, even when the specifier token is
/// missing (`export { X } from`) — because the occurrence reader feeds the
/// fail-closed rename refusal, which must not treat a published name as a
/// private read. A star clause the reader refuses (no specifier token at all:
/// `export * as ns`, `export * as ns from`, `export type * as ns`) still carries
/// the alias-side `ns`, so its fallback keeps the historical order `as`
/// adjacency → `from` → read rather than collapsing to the `from` test.
fn export_role(node: &GreenNode, node_start: u32, index: usize, target: TextRange) -> SyntaxRole {
    let node_ref = NodeRef::new(node, TextPosition::from(node_start));
    let spelling = ExportClause::cast(node_ref).and_then(|clause| clause.spelling_of(target));
    match spelling {
        Some(ExportSpelling::AliasSide) => SyntaxRole::Undecidable,
        Some(ExportSpelling::Published) => SyntaxRole::Declaration,
        Some(ExportSpelling::Local) => SyntaxRole::Reference,
        // The reader refuses no `export` node the parser builds for a clause
        // shape it can read — a star clause is refused only when it spells no
        // specifier token (`export * as ns`, `export * as ns from`,
        // `export type * as ns`). Those nodes still carry the alias-side `ns`
        // token, so the fallback keeps the **whole** historical order —
        // position, then `as` adjacency, then `from` — instead of collapsing to
        // the `from` test: `ns` must stay `Undecidable`, or a truncated star
        // alias would become a read and clear an unused warning (fail-open).
        // A token that is not the node's own child answers `Undecidable`.
        None => {
            let run = significant(node);
            let Some(position) = run.iter().position(|(child, _)| *child == index) else {
                return SyntaxRole::Undecidable;
            };
            if position > 0 && run[position - 1].1.text() == "as" {
                SyntaxRole::Undecidable
            } else if run.iter().any(|(_, token)| token.text() == "from") {
                SyntaxRole::Declaration
            } else {
                SyntaxRole::Reference
            }
        }
    }
}

/// The role of an identifier directly inside a flat `for (…)` head.
///
/// The parser builds a C-style head (`for (init; cond; update)`) and a
/// *declaration* for-of/for-in head (`for (const x of xs)`) out of child
/// nodes, so their expressions reach the reader already wrapped in an
/// [`SyntaxKind::IdentifierExpression`] and never come here. An **assignment**
/// target head does not: `parse_for_of_in_head` only takes the structural path
/// when the head declares (`const` / `let` / `var`), so `for (x of xs)` and
/// `for (x in xs)` keep the generic balanced skip and arrive as one flat run.
///
/// In that run only the right-hand side reads: the left-hand side is the loop's
/// **write** target, which assigns the binding on every iteration and never
/// reads it. The cost of that flat run is the record in
/// [`crate::analysis::unused_imports`]'s "What this rule cannot decide":
/// `for (x.y of xs)` writes through a member expression, so `x` is a real read
/// that this reader refuses as well.
fn for_header_role(node: &GreenNode, index: usize) -> SyntaxRole {
    let run = significant(node);
    let Some(position) = run.iter().position(|(child, _)| *child == index) else {
        return SyntaxRole::Undecidable;
    };
    // The head's own `of` / `in` keyword. A C-style head has none, and a run
    // with none has no right-hand side, so every token in it is the target
    // side of a head the parser did not model — a write, which neither consumer
    // reads as a use.
    let separator = run.iter().position(|(_, token)| {
        token.kind() == SyntaxKind::Token(TokenKind::Ident) && matches!(token.text(), "of" | "in")
    });
    match separator {
        Some(separator) if position > separator => SyntaxRole::Reference,
        _ => SyntaxRole::Write,
    }
}

fn field_declares_name(node: &GreenNode, index: usize) -> bool {
    significant(node)
        .into_iter()
        .take_while(|(_, token)| token.text() != ":")
        .any(|(child, _)| child == index)
}

/// Whether the identifier token at child `index` of `node` is a *declared*
/// name: a binding identifier, an import clause, a member or type-member name,
/// a function or class name, a type/interface/enum/namespace name, or a label.
///
/// Declaration tokens bind a name; they never read one, so this is what keeps
/// `type ns = …`, `interface I { ns: number }` and `class C { ns() {} }` from
/// reading the import they are named like.
fn declares_name(node: &GreenNode, index: usize) -> bool {
    match node.kind() {
        SyntaxKind::ImportDeclaration
        | SyntaxKind::BindingIdentifier
        | SyntaxKind::FieldDeclaration
        | SyntaxKind::TypeParameter
        | SyntaxKind::TypePropertySignature
        | SyntaxKind::TypeMethodSignature
        | SyntaxKind::TypeAccessorSignature
        | SyntaxKind::TypeIndexSignature
        | SyntaxKind::ObjectBindingProperty
        | SyntaxKind::LabeledStatement => true,
        // An enum member declares exactly one name — the first token — and
        // everything after the `=` is its initializer. Treating the whole run
        // as declarations (as the list above does) refused `enum E { A = T }`,
        // which is a real read of `T`.
        SyntaxKind::EnumMember => declares_first(node, index),
        // A mapped type's parameter (`{ [K in keyof O]: V }`) and a conditional
        // type's `infer` clause (`T extends infer U ? … : …`) each declare
        // exactly one type name, and both are flat runs: the parameter's name
        // is the token right after the `[`, the `infer` name the one right
        // after the keyword. Without these two arms the declaration itself
        // counted as a read, so a same-named import was silently cleared by
        // `type X = { [K in keyof O]: number }` — the reference half cannot
        // fix that on its own, because the binder binds no symbol for either
        // name; see the rule's own "What this rule cannot decide".
        SyntaxKind::MappedTypeParameter => preceded_by(node, index, "["),
        SyntaxKind::InferType => follows(node, index, "infer"),
        // `function f(…)`, and a member `get f(…)`: the name is the identifier
        // right before the parameter list the `function` keyword introduces,
        // so a decorated function's own name is found after its decorators
        // rather than losing to the first `(` a decorator argument opens.
        SyntaxKind::FunctionDeclaration => declared_function_name(node) == Some(index),
        // `class C`, `struct S`, `const C = class …`: the name is the token
        // right after the keyword. An anonymous header starts at its heritage
        // clause instead, where the keyword is followed by `extends` /
        // `implements` / `<` — none of which names anything.
        SyntaxKind::ClassDeclaration
        | SyntaxKind::ClassExpression
        | SyntaxKind::StructDeclaration => {
            follows(node, index, "class") || follows(node, index, "struct")
        }
        // The type-declaration family's own name, right after its keyword. The
        // value space never reaches these arms through this function's callers
        // (they are type syntax), but the type-space branch of [`role_of_child`]
        // does, and a declaration name there must not be read as a type
        // reference.
        SyntaxKind::InterfaceDeclaration | SyntaxKind::AnnotationDeclaration => {
            follows(node, index, "interface")
        }
        SyntaxKind::EnumDeclaration => follows(node, index, "enum"),
        SyntaxKind::TypeAliasDeclaration => follows(node, index, "type"),
        SyntaxKind::NamespaceDeclaration => {
            follows(node, index, "namespace") || follows(node, index, "module")
        }
        _ => false,
    }
}

/// The child index of a function declaration's own name: the identifier right
/// before the parameter list that follows the `function` keyword, else right
/// before the first parameter list after the declaration's decorators.
///
/// The search starts after [`decorator_prefix_end`]: a decorated member's
/// decorators — and the argument list each of them may carry — precede the
/// declaration's own name, so `@StorageLink(SONG_KEY) playState` must not read
/// the decorator's `(` as the parameter list and answer `StorageLink` (issue
fn declared_function_name(node: &GreenNode) -> Option<usize> {
    let run = significant(node);
    let start = decorator_prefix_end(&run);
    let function = run
        .iter()
        .skip(start)
        .position(|(_, token)| token.text() == "function")
        .map_or(start, |position| position + start);
    let open = run
        .iter()
        .skip(function)
        .position(|(_, token)| token.text() == "(")?
        + function;
    let (index, token) = *run.get(open.checked_sub(1)?)?;
    (is_identifier(token) && !reserved_word(token.text())).then_some(index)
}

/// Whether the token at `index` is part of a declaration's decorator prefix.
///
/// A declaration's decorators are parsed by `parse_decorators`, which leaves
/// each `@name` and every token of its `( … )` argument list directly on the
/// declaration node — including on a **member** declaration, where the field or
/// method name follows them. The prefix is an expression position, so its
/// tokens are read by the same flat-run reader the ArkUI attribute tails use;
/// this predicate is the one place that boundary is computed.
///
/// The gate keeps the cost where the decorators are: an ordinary node's first
/// significant token is not `@`, so the run is never built for it.
fn in_decorator_prefix(node: &GreenNode, index: usize) -> bool {
    let first = node.children().iter().find_map(|child| match child {
        GreenElement::Token(token) if !token.kind().is_trivia() => Some(token),
        _ => None,
    });
    if first.is_none_or(|token| token.text() != "@") {
        return false;
    }
    let run = significant(node);
    let Some(position) = run.iter().position(|(child, _)| *child == index) else {
        return false;
    };
    decorator_prefix_end(&run) > position
}

/// Whether the token at `index` follows the `{` that opens the node's own body
/// in the same flat run.
///
/// A class or struct body the parser **could** close keeps its `{`, its `}` and
/// every member as child nodes, so this predicate only ever sees the header's
/// own tokens and answers `false`. A body it could not close stays on the
/// declaration node, and those tokens are not a header position: the caller
/// answers [`SyntaxRole::Undecidable`] for them rather than reading them.
fn follows_flat_body_open(node: &GreenNode, index: usize) -> bool {
    let run = significant(node);
    let Some(position) = run.iter().position(|(child, _)| *child == index) else {
        return false;
    };
    run.iter()
        .position(|(_, token)| token.text() == "{")
        .is_some_and(|open| position > open)
}

/// The number of leading significant tokens a declaration's decorator prefix
/// occupies: `@name` — or `@name( … )` with a **balanced** argument list —
/// repeated.
///
/// Mirrors `parse_decorators`, including its tolerance for a missing name, so
/// the boundary is the parser's own shape. A decorator whose `(` never closes
/// inside the run ends the prefix before that argument list: the damaged run
/// then keeps the declaration's conservative answer instead of being called a
/// read wholesale.
fn decorator_prefix_end(run: &[(usize, &GreenToken)]) -> usize {
    let mut end = 0;
    while run.get(end).is_some_and(|(_, token)| token.text() == "@") {
        let mut next = end + 1;
        if run.get(next).is_some_and(|(_, token)| is_identifier(token)) {
            next += 1;
        }
        if run.get(next).is_some_and(|(_, token)| token.text() == "(") {
            let Some(close) = matching_paren(run, next) else {
                break;
            };
            next = close + 1;
        }
        end = next;
    }
    end
}

/// The position of the `)` closing the `(` at `open`, when the run carries one.
fn matching_paren(run: &[(usize, &GreenToken)], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (position, (_, token)) in run.iter().enumerate().skip(open) {
        match token.text() {
            "(" => depth += 1,
            ")" => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(position);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether a token is an identifier (reserved words included: the caller
/// filters them where a name is required).
fn is_identifier(token: &GreenToken) -> bool {
    token.kind() == SyntaxKind::Token(TokenKind::Ident)
}

/// The node's non-trivia token children, as `(child index, token)` pairs.
fn significant(node: &GreenNode) -> Vec<(usize, &GreenToken)> {
    node.children()
        .iter()
        .enumerate()
        .filter_map(|(index, child)| match child {
            GreenElement::Token(token) if !token.kind().is_trivia() => Some((index, token)),
            _ => None,
        })
        .collect()
}

/// Whether the token after the one at `index` in `node`'s significant run
/// spells `marker` (a predicate subject before its `is`).
fn precedes(node: &GreenNode, index: usize, marker: &str) -> bool {
    let run = significant(node);
    let Some(position) = run.iter().position(|(child, _)| *child == index) else {
        return false;
    };
    matches!(run.get(position + 1), Some((_, token)) if token.text() == marker)
}

/// Whether the token at `index` in `node`'s significant run is the one right
/// after `keyword` (an anonymous header has none).
fn follows(node: &GreenNode, index: usize, keyword: &str) -> bool {
    let run = significant(node);
    run.iter()
        .position(|(_, token)| token.text() == keyword)
        .is_some_and(|keyword| {
            run.get(keyword + 1)
                .is_some_and(|(child, _)| *child == index)
        })
}

/// Whether child `index` is the **first** significant token of `node` — the
/// first token of the only name this kind of run declares before its
/// expression part (`enum E { Name = value }`).
fn declares_first(node: &GreenNode, index: usize) -> bool {
    !preceded_by_significant(node, index)
}

/// Whether any significant token precedes child `index` in `node`.
fn preceded_by_significant(node: &GreenNode, index: usize) -> bool {
    significant(node).iter().any(|(child, _)| *child < index)
}

/// Whether the significant token before child `index` spells `marker`.
fn preceded_by(node: &GreenNode, index: usize, marker: &str) -> bool {
    let run = significant(node);
    let Some(position) = run.iter().position(|(child, _)| *child == index) else {
        return false;
    };
    position > 0 && run[position - 1].1.text() == marker
}

/// Whether child `index` is a member name (`obj.name`, `obj?.name`): the
/// qualifier is a different symbol, so the property never reads a top-level
/// import of the same name.
fn preceded_by_dot(node: &GreenNode, index: usize) -> bool {
    preceded_by(node, index, ".") || preceded_by(node, index, "?.")
}

/// Whether the token at `position` in a flat run follows a `.` / `?.`.
fn flat_member_name(run: &[(usize, &GreenToken)], position: usize) -> bool {
    position > 0 && matches!(run[position - 1].1.text(), "." | "?.")
}

/// A `name:` token is a property key when it starts an element and a statement
/// label when it starts a statement.  Neither reads a binding.  Requiring the
/// preceding delimiter keeps `condition ? T : fallback` and `case T:` as
/// expression reads.
fn flat_colon_name(run: &[(usize, &GreenToken)], position: usize) -> bool {
    run.get(position + 1)
        .is_some_and(|(_, token)| token.text() == ":")
        && (position == 0 || matches!(run[position - 1].1.text(), "{" | "}" | "," | ";"))
}

/// Whether an ancestor makes the token a write: an assignment's target side,
/// an update operand. `None` when no ancestor decides it.
///
/// The RHS of an assignment is decided *as a read*: the walk stops there so a
/// member on the right of `=` (`x = obj.T`) stays a member read rather than
/// being re-labelled by a farther-out assignment.
fn write_context(path: &[Step]) -> Option<SyntaxRole> {
    for (index, step) in path.iter().enumerate().rev() {
        let on_target_side = match step.node.kind() {
            SyntaxKind::PostfixUpdateExpression => true,
            SyntaxKind::PrefixUnaryExpression
                if first_token(&step.node)
                    .is_some_and(|operator| matches!(operator.text(), "++" | "--")) =>
            {
                true
            }
            SyntaxKind::AssignmentExpression => step.child < assignment_operator(&step.node)?,
            _ => continue,
        };
        let target_path = &path[index + 1..];
        let destructuring = step.node.kind() == SyntaxKind::AssignmentExpression
            && target_path.iter().any(|target| {
                matches!(
                    target.node.kind(),
                    SyntaxKind::ArrayExpression | SyntaxKind::ObjectExpression
                )
            })
            && !target_path.iter().any(|target| {
                matches!(
                    target.node.kind(),
                    SyntaxKind::MemberExpression | SyntaxKind::ElementAccessExpression
                )
            });
        return Some(
            if on_target_side && (is_terminal_target(target_path) || destructuring) {
                SyntaxRole::Write
            } else {
                SyntaxRole::Reference
            },
        );
    }
    None
}

fn is_terminal_target(path: &[Step]) -> bool {
    // A receiver or computed key has another expression between its token
    // and the assignment target. Only the outermost property can be written.
    let terminal = path
        .split_at(
            path.iter()
                .take_while(|step| step.node.kind() == SyntaxKind::ParenthesizedExpression)
                .count(),
        )
        .1;
    matches!(
        terminal,
        [step] if matches!(step.node.kind(), SyntaxKind::IdentifierExpression | SyntaxKind::MemberExpression)
    )
}

/// Prove that the identifier is the entire target of an ordinary assignment.
pub(super) fn is_simple_assignment_target(root: &GreenNode, target: TextRange) -> bool {
    let mut path = Vec::new();
    if !locate(root, 0, target, &mut path) {
        return false;
    }
    for step in path.iter().rev() {
        match step.node.kind() {
            SyntaxKind::IdentifierExpression => {}
            SyntaxKind::AssignmentExpression => {
                let Some(operator) = assignment_operator(&step.node) else {
                    return false;
                };
                return step.child < operator
                    && matches!(step.node.children().iter().nth(operator), Some(GreenElement::Token(token)) if token.text() == "=");
            }
            _ => return false,
        }
    }
    false
}

/// Prove that an identifier is written by a plain `=` assignment or an update
/// expression. A compound assignment reads its target and therefore does not
/// qualify.
pub(crate) fn is_write_only_target(root: &GreenNode, target: TextRange) -> bool {
    let mut path = Vec::new();
    if !locate(root, 0, target, &mut path) {
        return false;
    }
    for (index, step) in path.iter().enumerate().rev() {
        match step.node.kind() {
            SyntaxKind::PostfixUpdateExpression => return is_terminal_target(&path[index + 1..]),
            SyntaxKind::PrefixUnaryExpression => {
                return first_token(&step.node)
                    .is_some_and(|operator| matches!(operator.text(), "++" | "--"))
                    && is_terminal_target(&path[index + 1..]);
            }
            SyntaxKind::AssignmentExpression => {
                let Some(operator) = assignment_operator(&step.node) else {
                    return false;
                };
                return step.child < operator
                    && is_terminal_target(&path[index + 1..])
                    && matches!(step.node.children().iter().nth(operator), Some(GreenElement::Token(token)) if token.text() == "=");
            }
            _ => {}
        }
    }
    false
}

/// Whether a token text is an assignment operator (including compounds).
fn is_assignment_operator(text: &str) -> bool {
    matches!(
        text,
        "=" | "+="
            | "-="
            | "*="
            | "/="
            | "%="
            | "**="
            | "<<="
            | ">>="
            | ">>>="
            | "&="
            | "|="
            | "^="
            | "&&="
            | "||="
            | "??="
    )
}

/// The child index of the node's assignment operator, when it has one.
fn assignment_operator(node: &GreenNode) -> Option<usize> {
    significant(node)
        .iter()
        .find(|(_, token)| is_assignment_operator(token.text()))
        .map(|(index, _)| *index)
}

/// The node's first non-trivia token.
fn first_token(node: &GreenNode) -> Option<&GreenToken> {
    significant(node).first().map(|(_, token)| *token)
}

/// One step of the CST descent: the node, the index of the child the token
/// lives in, and the node's own byte offset in the document.
#[derive(Clone)]
struct Step {
    node: GreenNode,
    child: usize,
    start: u32,
}

/// Descend the tree to the token whose span is exactly `target`, recording
/// every node on the way. Out-of-tree spans (a token the parser dropped into
/// no node, an empty span) answer `false`.
///
/// Iterative on purpose. The CST is lossless and arbitrarily deep — the Pratt
/// parser builds `a.b.c…`, `f()()()…` and `x[0][0]…` chains with loops, so no
/// parser recursion budget bounds their depth — while this walk descends one
/// level per enclosing node of the *token under the caret*, on every
/// `textDocument/documentHighlight` request. The recursive form overflowed a
/// 2 MiB worker stack between 5800 and 6000 chained members of the legal
/// `a.b.b.b…` chain (`examples/nesting_probe.rs query member`, which aborts
/// there and answers at 60 000 once this is iterative) and aborted the
/// process. [`Frame`] carries what the call stack held, so `path` and the
/// answer are unchanged.
fn locate(root: &GreenNode, start: u32, target: TextRange, path: &mut Vec<Step>) -> bool {
    /// A node whose child scan a descended subtree interrupted: resume at
    /// child `index`, whose start is `cursor`.
    struct Frame {
        node: GreenNode,
        node_start: u32,
        index: usize,
        cursor: u32,
    }
    let mut node = root.clone();
    let mut node_start = start;
    let mut index = 0usize;
    let mut cursor = start;
    let mut frames: Vec<Frame> = Vec::new();
    loop {
        let children = node.children();
        let mut descended = false;
        while index < children.len() {
            let child = children.at(index);
            let child_start = cursor;
            let child_end = child_start + u32::from(child.text_len());
            match child {
                GreenElement::Token(_) => {
                    if child_start == u32::from(target.start())
                        && child_end == u32::from(target.end())
                    {
                        path.push(Step {
                            node: node.clone(),
                            child: index,
                            start: node_start,
                        });
                        return true;
                    }
                }
                GreenElement::Node(child) => {
                    if u32::from(target.start()) >= child_start
                        && u32::from(target.end()) <= child_end
                    {
                        path.push(Step {
                            node: node.clone(),
                            child: index,
                            start: node_start,
                        });
                        frames.push(Frame {
                            node: node.clone(),
                            node_start,
                            index: index + 1,
                            cursor: child_end,
                        });
                        node = child;
                        node_start = child_start;
                        index = 0;
                        cursor = child_start;
                        descended = true;
                        break;
                    }
                }
            }
            index += 1;
            cursor = child_end;
        }
        if descended {
            continue;
        }
        // This node holds no match: the descent into it was a dead end, so
        // its `Step` goes and the parent resumes after that child.
        let Some(frame) = frames.pop() else {
            return false;
        };
        path.pop();
        node = frame.node;
        node_start = frame.node_start;
        index = frame.index;
        cursor = frame.cursor;
    }
}

pub(crate) fn is_module_shape(module: &crate::syntax::ast::Module) -> bool {
    module.items.iter().any(|item| {
        item.is_export
            || matches!(
                item.kind,
                crate::syntax::ast::ItemKind::Import
                    | crate::syntax::ast::ItemKind::Export
                    | crate::syntax::ast::ItemKind::ExportAssignment
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parse;
    use crate::syntax::tree::children_with_ranges;

    /// The inputs the two caret searches are compared on: real-shaped ArkTS,
    /// member and call chains (legal source whose CST nests once per token),
    /// type syntax, and damaged text.
    ///
    /// [`the_iterative_search_agrees_with_the_recursive_reference`] asks both
    /// searches about **every token** of every entry, so a search that
    /// recorded the wrong ancestor path — or answered the wrong token —
    /// disagrees on at least one of them.
    const CORPUS: &[&str] = &[
        "let a = 1;\nlet x = a.b.c;\n",
        "let a = 1;\nlet x = a.b.b.b.b.b.b.b.b;\n",
        "function f() { return 1; }\nf()()();\n",
        "let a: any = [];\na[0][0][0];\n",
        "class C<T extends B = B> extends Base<T> implements I<T> { m(): T { return 0 as T; } }\n",
        "type Q = typeof a.b;\nconst s = 1;\ntype K = keyof typeof s;\n",
        "interface I { a: number; b(): void; }\ntype T = { p: I };\n",
        "@Entry\n@Component\nstruct Index {\n  @State items: number[] = [];\n  build() {\n    Column({ space: 8 }) {\n      ForEach(this.items, (item: number) => { Text(item) })\n    }\n    .width('100%')\n  }\n}\n",
        "function f() { l: for (;;) { break l; } }\nlet g = () => { return 1; };\n",
        "const { a: { b = 1 } } = obj;\nlet [c, ...d] = arr;\nfor (const k in obj) { use(k); }\n",
        "obj.name = 1;\nobj['k']++;\n--count;\nexport { obj };\n",
        "import { x as y } from 'm';\nimport * as ns from 'm';\n",
        "export * from 'm';\nexport default function () {}\n",
        // Damaged and truncated shapes: the CST carries recovery nodes and
        // tokens no node owns, which is what `locate` answers `false` for.
        "let x = ;",
        "class {",
        "function f(",
        "let x = a.",
        "const = 1;",
        "}{",
        "",
        "a",
        "a.b",
        "if (a) {",
        "x ==== y",
        "let s = `a${b}c`;",
        "/* comment */ let x = 1; // trailing",
    ];

    /// The number of entries in [`CORPUS`], pinned so a shrinking corpus is a
    /// test failure rather than a quieter comparison.
    const CORPUS_SIZE: usize = 26;

    /// The pre-change recursive search, kept here as the reference the
    /// explicit frame stack is measured against. It deliberately overflows on
    /// a chain of thousands of members — the shape
    /// `tests/syntax/deep_nesting.rs::the_module_graph_query_route_survives_deep_input`
    /// pins against a 2 MiB stack — so the comparison below stays on short
    /// chains.
    fn locate_recursive(
        node: &GreenNode,
        start: u32,
        target: TextRange,
        path: &mut Vec<Step>,
    ) -> bool {
        let mut cursor = start;
        for (index, child) in node.children().iter().enumerate() {
            let child_start = cursor;
            cursor += u32::from(child.text_len());
            match child {
                GreenElement::Token(_) => {
                    if child_start == u32::from(target.start()) && cursor == u32::from(target.end())
                    {
                        path.push(Step {
                            node: node.clone(),
                            child: index,
                            start,
                        });
                        return true;
                    }
                }
                GreenElement::Node(child) => {
                    if u32::from(target.start()) >= child_start && u32::from(target.end()) <= cursor
                    {
                        path.push(Step {
                            node: node.clone(),
                            child: index,
                            start,
                        });
                        if locate_recursive(&child, child_start, target, path) {
                            return true;
                        }
                        path.pop();
                    }
                }
            }
        }
        false
    }

    /// Every token range of `root` in document order, computed iteratively.
    fn token_ranges(root: &GreenNode) -> Vec<TextRange> {
        let mut ranges = Vec::new();
        let mut pending: Vec<(GreenNode, u32)> = Vec::new();
        pending.push((root.clone(), 0u32));
        while let Some((node, start)) = pending.pop() {
            let mut cursor = start;
            let mut children = Vec::new();
            for child in node.children() {
                let child_start = cursor;
                cursor += u32::from(child.text_len());
                children.push((child, child_start, cursor));
            }
            for (child, child_start, child_end) in children.into_iter().rev() {
                match child {
                    GreenElement::Node(child) => pending.push((child, child_start)),
                    GreenElement::Token(_) => {
                        ranges.push(TextRange::new(child_start.into(), child_end.into()));
                    }
                }
            }
        }
        ranges.sort_by_key(|range| range.start());
        ranges
    }

    /// A path as comparable data: the node kind, child index and node start of
    /// every step.
    fn trace(path: &[Step]) -> Vec<(SyntaxKind, usize, u32)> {
        path.iter()
            .map(|step| (step.node.kind(), step.child, step.start))
            .collect()
    }

    /// The number of token spans the comparison below covers, pinned like the
    /// corpus size: a search that stopped seeing tokens would otherwise pass
    /// vacuously.
    const COMPARED_TOKENS: usize = 577;

    #[test]
    fn the_iterative_search_agrees_with_the_recursive_reference() {
        assert_eq!(
            CORPUS.len(),
            CORPUS_SIZE,
            "the differential corpus changed size"
        );
        let mut compared = 0usize;
        for source in CORPUS {
            let green = parse(source).green;
            for target in token_ranges(&green) {
                let mut reference = Vec::new();
                let found_recursive = locate_recursive(&green, 0, target, &mut reference);
                let mut iterative = Vec::new();
                let found_iterative = locate(&green, 0, target, &mut iterative);
                assert_eq!(
                    found_recursive, found_iterative,
                    "the two searches must agree on {source:?} at {target:?}"
                );
                // The trace is the whole contract the classifier reads: each
                // step's node kind, child index and start, in order.
                assert_eq!(
                    trace(&reference),
                    trace(&iterative),
                    "the two searches must record the same path for {source:?} at {target:?}"
                );
                compared += 1;
            }
            // A span no token occupies is a miss for both, and `role_at`
            // answers `Undecidable` rather than guessing a role.
            let end = green.text_len();
            for target in [
                TextRange::new(text_size::TextSize::new(0), text_size::TextSize::new(0)),
                TextRange::empty(end),
                TextRange::new(end, end + text_size::TextSize::new(1)),
            ] {
                let mut reference = Vec::new();
                let mut iterative = Vec::new();
                assert!(!locate_recursive(&green, 0, target, &mut reference));
                assert!(!locate(&green, 0, target, &mut iterative));
                assert_eq!(
                    role_at(&green, &NamespaceIndex::build(&green), target),
                    SyntaxRole::Undecidable
                );
            }
        }
        assert_eq!(
            compared, COMPARED_TOKENS,
            "the comparison must cover every token of every corpus entry"
        );
    }

    /// The role of the `occurrence`-th occurrence of `needle` in `source`.
    fn role_of(source: &str, needle: &str, occurrence: usize) -> SyntaxRole {
        let green = parse(source).green;
        let namespaces = NamespaceIndex::build(&green);
        let mut seen = 0usize;
        for range in token_ranges(&green) {
            let start = u32::from(range.start()) as usize;
            let end = u32::from(range.end()) as usize;
            if &source[start..end] != needle {
                continue;
            }
            if seen == occurrence {
                return role_at(&green, &namespaces, range);
            }
            seen += 1;
        }
        panic!("{source:?} has no occurrence {occurrence} of {needle:?}");
    }

    /// The classifier's own contract: one fixed answer per role, over the
    /// shapes the two converged readers used to answer differently.
    #[test]
    fn the_three_states_are_decided_per_shape() {
        for (source, needle, occurrence, expected) in [
            // A declaration, a read and an undecided position.
            ("let value = 1;", "value", 0, SyntaxRole::Declaration),
            ("let value = 1;\nvalue;", "value", 1, SyntaxRole::Reference),
            (
                "label: while (true) { break label; }",
                "label",
                1,
                SyntaxRole::Undecidable,
            ),
            (
                "export { local as alias };",
                "alias",
                0,
                SyntaxRole::Undecidable,
            ),
            (
                "switch (x) { case 1: break; }",
                "case",
                0,
                SyntaxRole::Undecidable,
            ),
            // A write is its own role, not a read and not a declaration.
            ("let value = 1;\nvalue = 2;", "value", 1, SyntaxRole::Write),
            ("let value = 1;\nvalue++;", "value", 1, SyntaxRole::Write),
            // A `for`-of target the parser wrapped in an expression node is
            // the read node it always was (the highlight has always coloured
            // it `Read`, and the diagnostic has always counted it); the flat
            // head's own tokens are the ones `for_header_role` refuses.
            (
                "let value = 1;\nfor (value of xs) {}",
                "value",
                1,
                SyntaxRole::Reference,
            ),
            // A member names another value's surface, not this file's binding.
            (
                "let a = config.UIAbility;",
                "UIAbility",
                0,
                SyntaxRole::Member,
            ),
            (
                "class C { location = {}; move() { this.location.latitude = 1; } }",
                "location",
                1,
                SyntaxRole::Reference,
            ),
            (
                "class C { location = {}; move() { this.location.latitude = 1; } }",
                "latitude",
                0,
                SyntaxRole::Write,
            ),
            ("type X = other.T;", "T", 0, SyntaxRole::Member),
            ("enum E { A = o.T }", "T", 0, SyntaxRole::Member),
            // The flat-run reads the highlight used to call undecidable.
            ("enum E { A = T }", "T", 0, SyntaxRole::Reference),
            (
                "@Builder\nfunction f() { const o = { .width(T) }; }",
                "T",
                0,
                SyntaxRole::Reference,
            ),
            (
                "@Builder\nfunction f() { const o = { .width(1) }; }",
                "width",
                0,
                SyntaxRole::Member,
            ),
            (
                "@Component struct X { build() { Column() { Text('a') }.width(T) } }",
                "T",
                0,
                SyntaxRole::Reference,
            ),
            // An object key is a declaration, a shorthand key a read.
            ("const o = { T: 1 };", "T", 0, SyntaxRole::Declaration),
            ("const o = { T };", "T", 0, SyntaxRole::Reference),
            ("const { T } = source;", "T", 0, SyntaxRole::Declaration),
            // A qualified name's qualifier reads, its member does not.
            ("type X = typeof ns.Base;", "ns", 0, SyntaxRole::Reference),
            ("type X = typeof ns.Base;", "Base", 0, SyntaxRole::Member),
            // A decorated declaration's own name is still its declaration.
            ("@Dec() function f() {}", "Dec", 0, SyntaxRole::Reference),
            ("@Dec() function f() {}", "f", 0, SyntaxRole::Declaration),
            (
                "class Holder { @State count: number = 0; }",
                "State",
                0,
                SyntaxRole::Reference,
            ),
            (
                "class Holder { @State count: number = 0; }",
                "count",
                0,
                SyntaxRole::Declaration,
            ),
            (
                "class Holder { @State count: number = 0; }",
                "number",
                0,
                SyntaxRole::Reference,
            ),
            // A **member** declaration's decorator prefix is an expression
            // position — the decorator name and every argument token read —
            // while the member's own name, its argument keys and qualified
            // members keep their roles.
            (
                "class C { @StorageLink(SONG) playState: number = 1; }",
                "StorageLink",
                0,
                SyntaxRole::Reference,
            ),
            (
                "class C { @StorageLink(SONG) playState: number = 1; }",
                "SONG",
                0,
                SyntaxRole::Reference,
            ),
            (
                "class C { @StorageLink(SONG) playState: number = 1; }",
                "playState",
                0,
                SyntaxRole::Declaration,
            ),
            (
                "class C { @Dec(arg) build() {} }",
                "arg",
                0,
                SyntaxRole::Reference,
            ),
            // The decorated method's own name is found after the decorator
            // prefix, not behind the `(` its argument list opens.
            (
                "class C { @Dec(arg) build() {} }",
                "build",
                0,
                SyntaxRole::Declaration,
            ),
            (
                "class C { @Dec({ key: SONG }) f = 1; }",
                "key",
                0,
                SyntaxRole::Declaration,
            ),
            (
                "class C { @Dec({ key: SONG }) f = 1; }",
                "SONG",
                0,
                SyntaxRole::Reference,
            ),
            (
                "class C { @Dec(other.SONG) f = 1; }",
                "SONG",
                0,
                SyntaxRole::Member,
            ),
            (
                "class C { @Dec(x) SONG = 1; }",
                "SONG",
                0,
                SyntaxRole::Declaration,
            ),
            // A decorator whose argument list never closes is not a proven
            // expression position: the body the parser could not close into
            // member nodes stays undecided rather than becoming a read.
            (
                "class C { @A(SONG f = 1; }",
                "SONG",
                0,
                SyntaxRole::Undecidable,
            ),
        ] {
            assert_eq!(
                role_of(source, needle, occurrence),
                expected,
                "{source:?} at {needle:?}#{occurrence}"
            );
        }
    }

    /// The one-pass occurrence reader answers exactly the `Reference` role, so
    /// neither consumer can see a declaration, a member or an undecided
    /// position as a use.
    #[test]
    fn the_occurrence_walk_yields_only_references() {
        let source = "import { T } from 'm';\n\
                      const o = { T: 1, other: T, ...T };\n\
                      config.T;\n\
                      enum E { A = T }\n\
                      let a: T = 1;\n\
                      T: while (true) { break T; }\n";
        let green = parse(source).green;
        let namespaces = NamespaceIndex::build(&green);
        let mut visits = Vec::new();
        for_each_reference(&green, &namespaces, |name, range| {
            visits.push((name.to_string(), u32::from(range.start())));
        });
        let offsets: Vec<u32> = visits.iter().map(|(_, start)| *start).collect();
        assert_eq!(
            visits.len(),
            offsets.len(),
            "one visit per reference occurrence"
        );
        // `T` is read by the shorthand element, the spread, the enum
        // initializer and the type annotation — and by nothing else: the
        // import clause's own spelling, the object key, the member name and
        // both label tokens are refused.
        let t_offsets: Vec<u32> = visits
            .iter()
            .filter(|(name, _)| name == "T")
            .map(|(_, start)| *start)
            .collect();
        // The literal's value and spread, the enum initializer and the type
        // annotation.
        assert_eq!(t_offsets.len(), 4, "{visits:?}");
        // The object's own key, the member name in `config.T` and both label
        // tokens are refused; `config` itself is the member's read qualifier.
        assert_eq!(visits.iter().filter(|(name, _)| name == "other").count(), 0);
        assert_eq!(
            visits.iter().filter(|(name, _)| name == "config").count(),
            1
        );
    }

    /// Every node of `kind` under `root`, with its absolute start.
    fn declarations_of(root: &GreenNode, kind: SyntaxKind) -> Vec<(GreenNode, TextPosition)> {
        let mut found = Vec::new();
        let mut pending = vec![(root.clone(), TextPosition::default())];
        while let Some((node, start)) = pending.pop() {
            if node.kind() == kind {
                found.push((node.clone(), start));
            }
            for (child, range) in children_with_ranges(&node, start) {
                if let GreenElement::Node(inner) = child {
                    pending.push((inner, range.start()));
                }
            }
        }
        found
    }

    /// The export-clause arm as it read the node's own token run, kept as the
    /// oracle the typed clause spelling is measured against. The clause view's
    /// spelling contract and this copy must answer every token identically:
    /// the coarse predicate is a rename-safety contract, not a prettier reader.
    fn legacy_export_role(node: &GreenNode, index: usize) -> SyntaxRole {
        let run = significant(node);
        let Some(position) = run.iter().position(|(child, _)| *child == index) else {
            return SyntaxRole::Undecidable;
        };
        if position > 0 && run[position - 1].1.text() == "as" {
            return SyntaxRole::Undecidable;
        }
        if run.iter().any(|(_, token)| token.text() == "from") {
            return SyntaxRole::Declaration;
        }
        SyntaxRole::Reference
    }

    /// Every `export` clause shape the arm can see. The damaged and truncated
    /// entries are the point of the comparison: they are the inputs where a
    /// structural reading and the historical lexical predicate could drift.
    /// The last three are the shapes the clause reader refuses (`cast` answers
    /// `None`: a star with no specifier token), which the fallback must answer
    /// with the same `as`-before-`from` order — `export * as ns` is the shape
    /// where dropping that order turns the alias token into a read.
    const EXPORT_CLAUSE_SHAPES: &[&str] = &[
        "export { local };",
        "export { local as alias };",
        "export { local } from './dep';",
        "export { local as alias } from './dep';",
        "export type { Typed } from './dep';",
        "export { type Inline, value };",
        "export * from './dep';",
        "export * as ns from './dep';",
        "export { Named } from",
        "export { from };",
        "export { local as };",
        "export * from",
        "export { as as b };",
        "export { a as , as b };",
        "export {\r\n  name as 别名\r\n};\r\n",
        "export { 名字 };",
        "export { a, b, c } from './m'",
        "export {",
        "export * as ns;",
        "export * as ns from",
        "export type * as ns;",
    ];

    /// The typed clause spelling answers exactly the historical token rule for
    /// every identifier token of every clause shape, including the damaged
    /// `as` runs where the two could otherwise disagree.
    #[test]
    fn the_typed_export_clause_spelling_keeps_the_historical_occurrence_rule() {
        let mut compared = 0usize;
        for source in EXPORT_CLAUSE_SHAPES {
            let green = parse(source).green;
            let declarations = declarations_of(&green, SyntaxKind::ExportDeclaration);
            assert!(
                !declarations.is_empty(),
                "{source:?} produced no export declaration"
            );
            for (node, start) in declarations {
                for (index, (child, range)) in children_with_ranges(&node, start).iter().enumerate()
                {
                    let GreenElement::Token(token) = child else {
                        continue;
                    };
                    if token.kind() != SyntaxKind::Token(TokenKind::Ident) {
                        continue;
                    }
                    assert_eq!(
                        export_role(&node, u32::from(start), index, *range),
                        legacy_export_role(&node, index),
                        "{source:?} at {:?}",
                        token.text()
                    );
                    compared += 1;
                }
            }
        }
        assert_eq!(
            compared, COMPARED_EXPORT_TOKENS,
            "the comparison must cover every identifier token of every shape"
        );
    }

    /// The number of identifier tokens the differential comparison above
    /// covers, pinned like the corpus size: a shape list trimmed to nothing
    /// would otherwise pass vacuously.
    const COMPARED_EXPORT_TOKENS: usize = 70;

    /// The public answer for the export-clause spellings: a local list reads,
    /// a clause that spells `from` declares (including the truncated re-export
    /// and a local list naming `from` itself), and the alias side is undecided.
    #[test]
    fn export_clause_shapes_keep_their_coarse_role() {
        for (source, needle, occurrence, expected) in [
            ("export { local };", "local", 0, SyntaxRole::Reference),
            (
                "export { local as alias };",
                "local",
                0,
                SyntaxRole::Reference,
            ),
            (
                "export { local as alias };",
                "alias",
                0,
                SyntaxRole::Undecidable,
            ),
            (
                "export { local } from './dep';",
                "local",
                0,
                SyntaxRole::Declaration,
            ),
            (
                "export { local as alias } from './dep';",
                "alias",
                0,
                SyntaxRole::Undecidable,
            ),
            (
                "export type { Typed } from './dep';",
                "Typed",
                0,
                SyntaxRole::Declaration,
            ),
            ("export * from './dep';", "from", 0, SyntaxRole::Declaration),
            (
                "export * as ns from './dep';",
                "ns",
                0,
                SyntaxRole::Undecidable,
            ),
            // The same alias token in the shapes the clause reader refuses
            // (no specifier token): the `as` adjacency still wins over `from`,
            // so a truncated star alias is never counted as a read.
            ("export * as ns;", "ns", 0, SyntaxRole::Undecidable),
            ("export * as ns from", "ns", 0, SyntaxRole::Undecidable),
            ("export type * as ns;", "ns", 0, SyntaxRole::Undecidable),
            // The truncated re-export keeps the historical "declares" answer:
            // the clause spells `from` even though no specifier token follows,
            // and a rename must not treat the published name as a private read.
            ("export { Named } from", "Named", 0, SyntaxRole::Declaration),
            // A local list may legitimately name a binding `from`; the coarse
            // predicate has always answered "declares" there.
            ("export { from };", "from", 0, SyntaxRole::Declaration),
            (
                "export {\r\n  名字 as 别名\r\n};\r\n",
                "名字",
                0,
                SyntaxRole::Reference,
            ),
            (
                "export {\r\n  名字 as 别名\r\n};\r\n",
                "别名",
                0,
                SyntaxRole::Undecidable,
            ),
        ] {
            assert_eq!(
                role_of(source, needle, occurrence),
                expected,
                "{source:?} at {needle:?}#{occurrence}"
            );
        }
    }

    /// The import arm is a kind-level constant: every identifier token of an
    /// import declaration is a declaration, including the imported-name, alias
    /// and `type` spellings that bind nothing in this file.
    ///
    /// The typed `ImportDeclaration` view draws the same line for the tokens
    /// it owns (bindings, imported names), but the clause's own vocabulary
    /// (`as`, `from`, a `type` modifier) is outside every binding, so a
    /// per-token projection would have to re-add this constant as its
    /// fallback. The arm therefore stays, and this test pins it.
    #[test]
    fn import_declaration_spellings_are_declarations() {
        for source in [
            "import value, { helper as h, type Only } from './m';",
            "import * as ns from './m';",
            "import type { Typed } from './m';",
            "import './side-effect';",
            "import { type } from './m';",
            "import from from './m';",
        ] {
            let green = parse(source).green;
            let namespaces = NamespaceIndex::build(&green);
            let declarations = declarations_of(&green, SyntaxKind::ImportDeclaration);
            assert_eq!(declarations.len(), 1, "{source:?}");
            let mut identifiers = 0usize;
            for (node, start) in declarations {
                for (index, (child, range)) in children_with_ranges(&node, start).iter().enumerate()
                {
                    let GreenElement::Token(token) = child else {
                        continue;
                    };
                    if token.kind() != SyntaxKind::Token(TokenKind::Ident) {
                        continue;
                    }
                    assert_eq!(
                        role_of_child(&node, index, u32::from(start), *range, &namespaces),
                        SyntaxRole::Declaration,
                        "{source:?} at {:?}",
                        token.text()
                    );
                    identifiers += 1;
                }
            }
            assert!(identifiers > 0, "{source:?} covered no identifier token");
        }
    }

    #[test]
    fn the_marked_lazy_modifier_is_not_a_declaration() {
        assert_eq!(
            role_of("import lazy { X } from './m';", "lazy", 0),
            SyntaxRole::Undecidable,
            "the modifier is neither a declaration name nor a read"
        );
        for source in ["import lazy from './m';", "import lazy, { x } from './m';"] {
            assert_eq!(
                role_of(source, "lazy", 0),
                SyntaxRole::Declaration,
                "{source:?}: `lazy` is the default binding here"
            );
        }
    }
}
