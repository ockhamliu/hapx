//! The **container and member lookup** of a file: its type bodies, namespaces
//! and enums, their children, and the container an identity belongs to.
//!
//! [`container_child_at_token`] reads the declaration a container's own name
//! token spells, [`container_member_at`] / [`container_member`] find a
//! container's child by token or identity, [`scope_container`] and
//! [`container_child`] place a declaration inside its scope, and
//! [`declaring_container`] walks an identity back to the container that owns
//! it. [`type_body_at`], [`type_body_at_body_brace`],
//! [`class_expression_body`] and [`type_body_heritage`] are the type-body side
//! of the same lookup (`R0-QUALIFIED-MEMBER-RESOLUTION`,
//! `R0-MEMBER-NESTED-TYPEBODY`).
//!
//! The file-level declaration lookup and the import-binding visibility rules
//! stay in [`declaration_lookup`](super::declaration_lookup); this module owns
//! the container graph those readers walk.
//!
//! Depends on: [`model`](super::model), [`type_syntax`](super::type_syntax),
//! [`tokens`](super::tokens).
use super::{MemberProof, syntax_regions::type_body_body_brace, type_syntax::type_body_header};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::symbol::{Namespace, Symbol, SymbolKind};
use crate::syntax::{Token, TokenKind};
use crate::text::{TextPosition, TextRange};

/// Every **container** of a file: the symbols that own children — type bodies,
/// namespaces, enums, and the class expressions beside the scope tree — in
/// source order (parents before children). The walk descends into the
/// **statement scopes** exactly as [`type_bodies`] does, so a body declared
/// inside a function or a block is a container too
/// (`R0-MEMBER-NESTED-CLASS-MERGE`).
pub(super) fn containers(file: &LoadedModule) -> Vec<&Symbol> {
    fn collect<'a>(symbol: &'a Symbol, out: &mut Vec<&'a Symbol>) {
        if !symbol.children.is_empty() {
            out.push(symbol);
        }
        for child in &symbol.children {
            collect(child, out);
        }
    }
    fn collect_scope<'a>(scope: &'a crate::analysis::scope::Scope, out: &mut Vec<&'a Symbol>) {
        for symbol in &scope.symbols {
            collect(symbol, out);
        }
        for child in &scope.child_scopes {
            collect_scope(child, out);
        }
    }
    let mut out = Vec::new();
    collect_scope(&file.scope, &mut out);
    for body in file.expression_bodies.iter() {
        collect(body, &mut out);
    }
    out
}

/// The child symbol a **declaration's own name token** spells, whatever
/// container declares it: a type body's member ([`member_at_token`]), a
/// namespace's own `const`/`function`/`class` child, or an enum member. The
/// token belongs to exactly one declaration, so two namespaces' same-named
/// members never merge through it (`R0-QUALIFIED-MEMBER-RESOLUTION`).
pub(super) fn container_child_at_token<'a>(
    file: &'a LoadedModule,
    offset: TextPosition,
    name: &str,
) -> Option<&'a Symbol> {
    containers(file).into_iter().find_map(|container| {
        container
            .children
            .iter()
            .find(|child| child.name == name && child.name_range.contains(offset))
    })
}

/// The member the innermost **namespace/enum body** enclosing `offset`
/// declares: such a body puts its members in scope for the occurrences inside
/// it, which is what makes the bare `unit` of
/// `namespace route { const unit = 1; const other = unit; }` route's own
/// member rather than a same-named module-scope binding
/// (`R0-QUALIFIED-MEMBER-RESOLUTION`).
///
/// The occurrence's own space decides (`export type T` never answers a value
/// read), and the walk takes the innermost enclosing container first, so a
/// nested namespace's member wins over the outer one's.
pub(super) fn container_member_at<'a>(
    file: &'a LoadedModule,
    offset: TextPosition,
    name: &str,
    namespace: Namespace,
) -> Option<&'a Symbol> {
    containers(file)
        .into_iter()
        .filter(|container| is_scope_container(container) && container.range.contains(offset))
        .filter_map(|container| {
            container
                .children
                .iter()
                .find(|child| child.name == name && child.kind.accepts(namespace))
                .map(|member| (container, member))
        })
        // The innermost container: nested containers start after the ones that
        // contain them, so the latest start wins.
        .max_by_key(|(container, _)| container.range.start())
        .map(|(_, member)| member)
}

/// Whether the **member** `symbol` is visible at `offset` for the
/// document-symbol fallback: a namespace/enum member is in scope inside its own
/// container's body (and through a proven qualifier, which
/// [`Navigation::qualified_namespace`] answers first), never by bare name
/// outside it. Every other symbol — a module-scope declaration, a type body's
/// member — is unaffected.
pub(super) fn namespace_member_visible(
    file: &LoadedModule,
    symbol: &Symbol,
    offset: TextPosition,
) -> bool {
    match declaring_container(file, symbol.identity) {
        Some(container) if is_scope_container(container) => container.range.contains(offset),
        _ => true,
    }
}

/// The container symbol that declares `identity` as one of its children.
/// `None` for a declaration no container owns as a child (a lexical binding, a
/// module-scope declaration).
fn declaring_container(file: &LoadedModule, identity: TextRange) -> Option<&Symbol> {
    containers(file).into_iter().find(|container| {
        container
            .children
            .iter()
            .any(|child| child.identity == identity)
    })
}

/// The **namespace/enum container** that declares `name_range` as one of its
/// children, with that child: the pair a qualified path resolves through
/// (`NS.v`, `E.A`). `None` for every declaration no *scope container* owns —
/// a module-scope binding, a type body's member, a lexical local — which keeps
/// the container-member readers apart from the type-body member axis.
pub(super) fn container_member(
    file: &LoadedModule,
    name_range: TextRange,
) -> Option<(&Symbol, &Symbol)> {
    containers(file).into_iter().find_map(|container| {
        if !is_scope_container(container) {
            return None;
        }
        container
            .children
            .iter()
            .find(|child| child.identity == name_range || child.name_range == name_range)
            .map(|child| (container, child))
    })
}

/// The **scope container** a name identity leads in `file`: the
/// namespace/enum declaration whose own name token is `identity`, at whatever
/// depth — a module-scope namespace, a namespace nested in another namespace,
/// ArkTS's `module` alias, and an enum alike ([`containers`], so every depth is
/// reached).
///
/// This is the **container-hop** head of a qualified chain: a named import of a
/// namespace (`import { NS } from './lib'; NS.nested.v`) resolves to this
/// declaration, and a module-target step whose export row names a namespace
/// (`import * as M …; M.NS.v`) resolves to it too, so both open the same walk
/// over [`Symbol::children`]. `None` for every other declaration: a type body
/// (`M.C.static` is the receiver axis's question, not this one), a value, and a
/// container this file does not declare.
pub(super) fn scope_container(file: &LoadedModule, identity: TextRange) -> Option<&Symbol> {
    containers(file)
        .into_iter()
        .find(|container| is_scope_container(container) && container.identity == identity)
}

/// The member `name` a **scope container** declares, by the container's own
/// identity: the step a qualified chain takes once it has entered the container
/// (`NS.nested`, `M.NS.v`), and the reason a container hop reaches exactly the
/// children the declaration side spells.
///
/// [`container_member`]'s counterpart, keyed by the *container* instead of the
/// member: the two answer the same ownership question from opposite ends, so a
/// chain that enters a container cannot disagree with the container-member
/// enumeration about which children it has. The member's own declaration space
/// is deliberately not filtered here — the two-name shape's `child_of` does not
/// filter it either, and the caller compares the answered identity against the
/// declaration it is deciding for.
pub(super) fn container_child<'a>(
    file: &'a LoadedModule,
    container_identity: TextRange,
    name: &str,
) -> Option<&'a Symbol> {
    scope_container(file, container_identity)?
        .children
        .iter()
        .find(|child| child.name == name)
}

/// Whether the **namespace path container** `symbol` is in scope at `offset`: a
/// module-scope declaration always is (its name is a module-scope binding), a
/// nested one only inside the body of the container that declares it. A nested
/// namespace read outside its parent is no name at all — the reference answers
/// `canRename: false` and `2552 Cannot find name 'route'` for it — so the path
/// is not proven and the read stays unresolved.
pub(super) fn container_is_visible(
    file: &LoadedModule,
    symbol: &Symbol,
    offset: TextPosition,
) -> bool {
    module_scope_identity(file, symbol.identity)
        || declaring_container(file, symbol.identity)
            .is_some_and(|parent| parent.range.contains(offset))
}

/// Whether a symbol opens a **namespace path** container: a namespace (or its
/// ArkTS `module` alias) or an enum, whose children a qualified name reaches
/// segment by segment (`route.unit`, `outer.route.unit`). A type body is not
/// one: `C.member` is a member access the receiver rules own.
pub(super) fn is_scope_container(symbol: &Symbol) -> bool {
    matches!(
        symbol.kind,
        SymbolKind::Namespace | SymbolKind::Module | SymbolKind::Enum
    )
}

/// Whether a symbol opens a **type body** — the class/struct/interface family
/// whose members are document symbols rather than lexical bindings.
pub(super) fn is_type_body(symbol: &Symbol) -> bool {
    matches!(
        symbol.kind,
        SymbolKind::Class | SymbolKind::Struct | SymbolKind::Interface | SymbolKind::Annotation
    )
}

/// The **type body** declared in `file` whose own name token (or, for the
/// class expressions beside the scope tree, whose own declaration span) is
/// `name_range`: the class/struct/interface family at any nesting depth.
/// `None` for every other declaration — a member, a lexical binding, an alias.
pub(super) fn type_body_at(file: &LoadedModule, name_range: TextRange) -> Option<&Symbol> {
    type_bodies(file)
        .into_iter()
        .find(|body| body.identity == name_range)
}

/// Whether the declaration at `name_range` of the proof's file proves the
/// receiver reads **another** type body's member rather than this one:
/// `Some(false)` is that proof ([`Receiver::Different`]), `Some(true)` and
/// `None` are not proofs of anything.
///
/// The proof is read off the declaration itself:
///
/// * a body whose header carries no `extends`/`implements` clause cannot carry
///   this member unless it declares it, and a body that declares its own
///   member of the name shadows any inherited one — so either way the token
///   reads a different symbol ([`Receiver::Different`]);
/// * a body that **may inherit** the member — a heritage clause and no
///   same-named member of its own — is not decided: heritage is not modelled,
///   so the access fails closed;
/// * a declaration that is no type body at all (a value, a name this model
///   cannot resolve) proves nothing.
///
/// Ownership is what makes the first case exact: a same-named member token
/// belongs to the body that declares it ([`member_at_token`]), so two
/// unrelated classes' same-named members never merge — the conflation the
/// F4 defect pinned (`R0-MEMBER-OCCURRENCE-SCOPE`).
pub(super) fn other_type_body_proof(
    proof: &MemberProof<'_>,
    tokens: &[Token],
    text: &str,
    name_range: TextRange,
) -> Option<bool> {
    let body = type_body_at(proof.file, name_range)?;
    match type_body_heritage(proof.file, tokens, text, body.name_range) {
        Some(false) => Some(false),
        Some(true) => Some(
            !body
                .children
                .iter()
                .any(|child| child.name == proof.member.name),
        ),
        None => None,
    }
}

/// Whether the declaration at `name_range` of `file` is a type body whose
/// header spells an `extends`/`implements` clause. `Some(false)` is the proof
/// the receiver analysis reads as "provably another body"
/// ([`Receiver::Different`]); `Some(true)` — and `None` for a declaration that
/// is no type body at all — is not a proof of anything.
///
/// The header is read from the body symbol's own name token to the `{` that
/// opens its body ([`type_body_header`]), so a member of a heritage clause's
/// type arguments cannot be mistaken for the clause itself.
pub(super) fn type_body_heritage(
    file: &LoadedModule,
    tokens: &[Token],
    text: &str,
    name_range: TextRange,
) -> Option<bool> {
    let body = type_body_at(file, name_range)?;
    let name = tokens
        .iter()
        .position(|token| token.range == body.name_range)?;
    let open = tokens
        .iter()
        .enumerate()
        .skip(name + 1)
        .find_map(|(index, token)| (token.kind == TokenKind::LBrace).then_some(index))?;
    Some(type_body_header(tokens, text, open).unwrap_or(true))
}

/// The **class expression** body whose own span ends at `end`:
/// `const C = class { … }`, where the initializer's last token is the
/// expression body's closing brace.
pub(super) fn class_expression_body(
    file: &LoadedModule,
    end: crate::text::TextPosition,
) -> Option<&Symbol> {
    file.expression_bodies
        .iter()
        .find(|body| body.range.end() == end)
}

/// The **type body** whose own body brace is the group opened at `open`.
pub(super) fn type_body_at_body_brace<'a>(
    file: &'a LoadedModule,
    tokens: &[Token],
    open: usize,
) -> Option<&'a Symbol> {
    type_bodies(file)
        .into_iter()
        .find(|body| type_body_body_brace(tokens, body) == Some(open))
}

/// Every **type body** of a file, in source order: the class/struct/interface/
/// annotation declarations of its scope tree at any nesting depth — a class
/// nested in a namespace included (`R0-MEMBER-NESTED-TYPEBODY`) — plus the
/// bodies the file's **class expressions** open
/// ([`LoadedModule::expression_bodies`]), which are no declarations of any
/// scope and therefore live beside the tree.
///
/// The walk descends through every container, not only through type bodies, so
/// a type body nested in a namespace, an enum or another container is still
/// reached; what makes a container a type body is its own kind.
pub(super) fn type_bodies(file: &LoadedModule) -> Vec<&Symbol> {
    fn collect<'a>(symbol: &'a Symbol, out: &mut Vec<&'a Symbol>) {
        if is_type_body(symbol) {
            out.push(symbol);
        }
        for child in &symbol.children {
            collect(child, out);
        }
    }
    fn collect_scope<'a>(scope: &'a crate::analysis::scope::Scope, out: &mut Vec<&'a Symbol>) {
        for symbol in &scope.symbols {
            collect(symbol, out);
        }
        for child in &scope.child_scopes {
            collect_scope(child, out);
        }
    }
    let mut out = Vec::new();
    // A **statement scope** (`Scope::child_scopes`) holds the declarations a
    // function body, a block or a control-flow clause binds — a class nested in
    // a function lives there and nowhere else, because a function symbol
    // carries no `children`
    // (`R0-MEMBER-NESTED-CLASS-MERGE`). Walking only the symbol tree left such
    // a body invisible to the member model, so `new Box()` inside `f` resolved
    // to the *outer* same-named class and its access merged into the outer
    // member's set.
    collect_scope(&file.scope, &mut out);
    for body in file.expression_bodies.iter() {
        collect(body, &mut out);
    }
    out
}

/// Whether the declaration an anchor's identity leads belongs to the file's
/// **module scope** — the one scope an export clause can name a binding of.
///
/// The check is the identity's presence among the root scope's own symbols: a
/// body-local binding, a parameter and a member live in a child scope (or in no
/// scope at all), so they never answer `true`, while a merged group (the `var`
/// merge) is found through the identity both declarators share.
pub(super) fn module_scope_identity(declaring: &LoadedModule, name_range: TextRange) -> bool {
    declaring
        .scope
        .symbols
        .iter()
        .any(|symbol| symbol.identity == name_range)
}
