//! File-level declaration lookup: which declarations a loaded file has, and
//! which of them a token or a name range names.
//!
//! [`visible_declaration`], [`type_bodies`], [`containers`],
//! [`type_body_at`], [`type_body_at_body_brace`], [`member_at_token`],
//! [`member_declaration`], [`member_body`], [`container_member_at`],
//! [`scope_container`], [`container_child`],
//! [`declaring_container`], [`container_is_visible`], [`is_scope_container`],
//! [`is_type_body`], [`namespace_member_visible`], [`other_type_body_proof`],
//! [`type_body_heritage`], [`class_expression_body`], plus the four
//! **receiver → declared type body** readers the identity axis starts from
//! ([`receiver_type_body`], [`chain_type_body`], [`declaration_type_body`],
//! [`this_type_body`]), plus the predicate the caret's property classification
//! asks when a receiver's own declaration writes an unread value type
//! (`Navigation::declaration_writes_value_type`).
//!
//! It also owns the two helpers two clusters share:
//! [`declaring_name`] (a declaration's own spelling) and
//! [`module_scope_identity`] (whether a name range is a module-scope
//! declaration) — plus the one value/type-position gate for import bindings
//! ([`import_binding_answers`], and its occurrence- and symbol-level forms
//! [`import_binding_is_hidden`] / [`symbol_answers_at`]) that the family and
//! the two features outside it (hover, completion) consume.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`type_syntax`](super::type_syntax),
//! [`syntax_regions`](super::syntax_regions).

use super::containers::{
    class_expression_body, type_bodies, type_body_at, type_body_at_body_brace,
};
use super::{
    AnchorTarget, Navigation, Side,
    syntax_regions::declaration_initializer,
    tokens::{
        GROUP_DEPTH, class_element_head, element_head_side, enclosing_group, identifier_chain,
        is_property_access, new_callee_end, receiver_is_construction, receiver_is_value_flow,
        token_text,
    },
    type_annotation::{annotation_typeof_chain, declaration_annotation},
    type_syntax::{ThisGroup, this_group},
};
use crate::analysis::item_tree::{ImportBinding, ImportedName};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::namespace::NamespaceIndex;
use crate::analysis::scope::{binding_at, scope_chain};
use crate::analysis::symbol::{Namespace, Symbol, SymbolKind};
use crate::features::resolver::symbols;
use crate::syntax::{Token, TokenKind};
use crate::text::{TextPosition, TextRange};
use std::sync::Arc;

/// The declaration a *use* inside `scope` binds when several same-named
/// declarations of `name` are visible there.
///
/// The reference's precedence, probed against DevEco `26.0.0.821`
/// `standardIndex.js` (2026-09-19, `/tmp/hapx-probe-a`, scenarios
/// `P01`-`P22`/`Q01`-`Q12`):
///
/// * a parameter owns the name — `function f(x) { function x() {…} return x; }`
///   resolves the read to the parameter, not the function — and so does a
///   `var` merged into that parameter ([`crate::analysis::scope`]);
/// * then a *function* declaration, whatever its position and whatever else
///   shares the scope: `var g = 1; function g() {…} return g;`,
///   `let m = 1; function m() {…} return m;` and `const q = 1; function q()
///   {…} return q;` all resolve the read to the function, and the earlier
///   declaration answers only its own token;
/// * otherwise the first declaration in source order wins, which is what
///   keeps `var h = 1; let h = 2; return h;` (and its reverse) on the first
///   declaration, and what makes an inner block's binding shadow an outer
///   function of the same name.
///
/// The preference is applied *per scope*, so ordinary shadowing is
/// untouched: a `let` in an inner block still hides an outer function.
pub(crate) fn visible_declaration<'a>(
    scope: &'a crate::analysis::scope::Scope,
    offset: TextPosition,
    name: &str,
    namespace: Namespace,
) -> Option<&'a Symbol> {
    let mut first = None;
    let mut function = None;
    for symbol in scope.symbols_at(offset).filter(|symbol| {
        symbol.name == name && symbol.kind != SymbolKind::Import && symbol.kind.accepts(namespace)
    }) {
        if symbol.kind == SymbolKind::Parameter {
            return Some(symbol);
        }
        if symbol.kind == SymbolKind::Function && function.is_none() {
            function = Some(symbol);
        }
        first.get_or_insert(symbol);
    }
    function.or(first)
}

/// [`visible_declaration`] over the deepest scope containing `offset` and its
/// enclosing scopes, innermost first. The recursive descent allocates nothing;
/// sibling scopes are disjoint, so it follows at most one child at each level.
pub(crate) fn visible_declaration_at<'a>(
    scope: &'a crate::analysis::scope::Scope,
    offset: TextPosition,
    name: &str,
    namespace: Namespace,
) -> Option<&'a Symbol> {
    // A declaration's own name token is that declaration, independent of the
    // use-site precedence in an enclosing scope. The containing scopes are the
    // only places the symbol can be owned, so this remains a directed walk.
    if let Some(symbol) = scope.symbols.iter().find(|symbol| {
        symbol.kind != SymbolKind::Import
            && symbol.name == name
            && symbol.name_range.contains(offset)
    }) {
        return Some(symbol);
    }
    for child in &scope.child_scopes {
        if child.range.contains(offset)
            && let Some(symbol) = visible_declaration_at(child, offset, name, namespace)
        {
            return Some(symbol);
        }
    }
    visible_declaration(scope, offset, name, namespace)
}

/// Whether the import `binding` answers an identifier occurrence at `offset`
/// of the file whose type-syntax index is `namespaces` — the feature layer's
/// **one** value/type-position gate for import bindings.
///
///  narrowed a `type`-modified clause and an inline `type` element to
/// [`ImportBinding::space`] and gave the question *"may a value position see
/// this name?"* exactly one predicate
/// ([`ImportBinding::introduces_value`]), which the value half of inference
/// and the type diagnostics stage already read. The LSP features —
/// definition, references, documentHighlight, rename, hover and completion —
/// read **tokens** rather than the lowered body, so this is where they ask the
/// same question, against the same two items the model names as its shared
/// answer ([`crate::analysis::item_tree::ItemTree::import_binding`] for the
/// lookup, [`ImportBinding::introduces_value`] for the space) plus the
/// syntax's own space index ([`NamespaceIndex::namespace_at`], the crate's one
/// position-space reader, which the caret and the semantic-token classifier
/// already consume). No consumer re-derives either half.
///
/// Two exemptions keep the **clause itself** answering, so nothing a
/// type-only binding's own declaration could be asked loses its answer:
///
/// * the binding's own tokens — the alias token, and for an aliased clause the
///   imported-name token — are the clause's declaration, not a use of it:
///   `import type { X }`'s own tokens keep navigating, hovering and
///   completing;
/// * an ordinary clause (`introduces_value()` is `true`) answers every
///   position in both spaces, exactly as
///   [`SymbolKind::accepts`](crate::analysis::symbol::SymbolKind::accepts)
///   treats an import symbol.
///
/// A type-only binding read in a **value** position answers `false`: it
/// introduces no value, so no feature may return a declaration reached
/// *through* it as a value answer, and they fail closed (no answer) instead.
/// The reference rejects that very use (TS 2693 for a default or named
/// binding, TS 1361 for a namespace), and the type diagnostics stage publishes
/// that report on the same token — the readable reason this gate's silence is
/// paired with.
pub(super) fn import_binding_answers(
    binding: &ImportBinding,
    namespaces: &NamespaceIndex,
    offset: TextPosition,
) -> bool {
    binding.binding_range.contains(offset)
        || binding.imported_name_range().contains(offset)
        || binding.introduces_value()
        || namespaces.namespace_at(offset) == Namespace::Type
}

/// Whether the name occurrence at `offset` of `file` names an import binding
/// that the value/type gate refuses, so the feature asking must **fail closed**
///  — the occurrence-level form of the one gate, for a consumer that holds
/// a name and a position rather than an anchor.
///
/// It is two questions, and both are another module's:
///
/// 1. the clause's own space — [`import_binding_answers`], which consumes
///    [`ImportBinding::introduces_value`] and the syntax's
///    [`NamespaceIndex::namespace_at`];
/// 2. whether the occurrence **actually** names that clause:
///    [`crate::analysis::scope::lookup_symbol`] is the crate's one
///    position-aware resolver, and the type diagnostics stage's value-use rule
///    already reads it for exactly this reason. A same-named parameter, local
///    or function shadows the import, and the occurrence then names that value
///    — an ordinary local read that must keep its answer, never be refused as
///    the import. The rule is stated identically in
///    [`crate::analysis::ty::diagnostics`]'s `check_type_only_value_use`, so
///    the LSP answer and the reported diagnostic cannot disagree about which
///    symbol an occurrence names.
///
/// A resolution the scope cannot name (`None`) counts as the import: a
/// position the file itself cannot bind is no shadowing declaration, and the
/// gate fails closed there rather than guessing a value into existence.
pub(crate) fn import_binding_is_hidden(
    file: &LoadedModule,
    name: &str,
    offset: TextPosition,
) -> bool {
    let Some(binding) = file.tree.import_binding(name) else {
        return false;
    };
    if import_binding_answers(binding, &file.namespaces, offset) {
        return false;
    }
    crate::analysis::scope::lookup_symbol(&file.scope, offset, name, Namespace::Value)
        .is_none_or(|symbol| symbol.kind == SymbolKind::Import)
}

/// [`import_binding_is_hidden`] for a **candidate the binder already handed
/// over** (the in-file symbol list): only an [`SymbolKind::Import`] symbol can
/// be hidden, so every other symbol answers.
///
/// That kind check is load-bearing rather than a formality: without it a
/// same-named local, member or container child of a file that *also* imports the
/// name would be refused through the import's gate, which is the merge the
/// binder's own `SymbolKind` keeps apart.
pub(crate) fn symbol_answers_at(
    file: &LoadedModule,
    symbol: &Symbol,
    offset: TextPosition,
) -> bool {
    symbol.kind != SymbolKind::Import || !import_binding_is_hidden(file, &symbol.name, offset)
}

/// The name a declaring file's declaration spells, keyed by its name token:
/// the top-level item whose name token is the group identity, else the
/// same-named document symbol (a class/struct member reached through the
/// document-symbol fallback), else the binding declared inside a function or
/// method body (neither an item nor a document symbol — the scope tree holds
/// it), else a label (neither an item nor a binder symbol — the CST label
/// index holds it). `None` for a target with no name token at all, such as a
/// whole-module namespace/star target.
pub(super) fn declaring_name(declaring: &LoadedModule, name_range: TextRange) -> Option<String> {
    declaring
        .tree
        .items
        .iter()
        .find(|item| item.name_range == name_range)
        .and_then(|item| item.name.clone())
        .or_else(|| {
            symbols(&declaring.scope)
                .into_iter()
                .find(|symbol| symbol.identity == name_range)
                .map(|symbol| symbol.name.clone())
        })
        // A **class expression**'s member, and a member of a body whose group
        // **mixes the two sides** — that one is keyed by its own token, not by
        // the group identity (`R0-MEMBER-THIS-STATIC-SCOPE`): the name comes
        // from the bodies beside the tree
        // (`R0-CLASSEXPR-MEMBER-OCCURRENCE`).
        .or_else(|| {
            type_bodies(declaring)
                .into_iter()
                .flat_map(|body| body.children.iter())
                .find(|symbol| symbol.identity == name_range || symbol.name_range == name_range)
                .map(|symbol| symbol.name.clone())
        })
        .or_else(|| {
            binding_at(&declaring.scope, name_range.start()).map(|symbol| symbol.name.clone())
        })
        .or_else(|| declaring.labels.name_at(name_range).map(str::to_string))
}

/// Whether a binding's alias token is a distinct token from its
/// imported-name token: an aliased named binding. The decision is the
/// spans', not the names' — `import { a as a }` spells both tokens `a`
/// but binds through two spans (the alias is a local name of its own),
/// while the unaliased `import { x }` serves both roles with one token.
/// Default and namespace bindings keep their single token (a default
/// import cannot alias, a namespace binding names no exported symbol).
pub(super) fn is_span_aliased(binding: &ImportBinding) -> bool {
    match &binding.imported {
        ImportedName::Named { name_range, .. } => *name_range != binding.binding_range,
        ImportedName::Default | ImportedName::Namespace => false,
    }
}

/// The source text an import binding's imported-name token spells: the
/// imported name when aliased, the alias token otherwise.
pub(super) fn imported_name_text(
    document: &crate::text::document::Document,
    binding: &ImportBinding,
) -> String {
    match &binding.imported {
        ImportedName::Named { name, .. } => name.clone(),
        _ => token_text(document.text(), binding.binding_range).to_string(),
    }
}

/// The symbol a resolved name identity belongs to, visible at `offset`: a
/// declaration of the **scope chain** (a parameter, a type parameter, a local
/// `type X = …`) or — for a declaration the symbol tree holds — the document
/// symbol itself. `None` for an identity no declaration of the file owns.
///
/// The scope chain is consulted first because
/// [`resolver::symbols`](super::resolver::symbols) walks only the document
/// symbol tree: a declaration a statement scope binds is invisible to it
/// (`R0-MEMBER-NESTED-CLASS-MERGE`).
pub(super) fn symbol_of_identity(
    file: &LoadedModule,
    offset: TextPosition,
    identity: TextRange,
) -> Option<&Symbol> {
    for scope in scope_chain(&file.scope, offset) {
        if let Some(symbol) = scope
            .symbols
            .iter()
            .find(|symbol| symbol.identity == identity)
        {
            return Some(symbol);
        }
    }
    symbols(&file.scope)
        .into_iter()
        .find(|symbol| symbol.identity == identity)
}

/// The member symbol a **member declaration token** binds: the child of some
/// type body whose own name token spans `offset`.
///
/// A token belongs to exactly one declaration, so this answer is unambiguous —
/// that is the whole point: the scan used to answer *the first same-named
/// member of the file*, which merged two classes' same-named members, a member
/// with a same-named module-scope binding and every signature of a member
/// overload group into one occurrence set
/// (`R0-MEMBER-OCCURRENCE-SCOPE`).
///
/// The occurrence's namespace is deliberately not consulted: the token *is* the
/// declaration's own name, so the member is what it spells whatever space the
/// body's syntax sits in (an interface member's name is type syntax, its
/// symbol a value-space field).
pub(super) fn member_at_token<'a>(
    file: &'a LoadedModule,
    offset: TextPosition,
    name: &str,
) -> Option<&'a Symbol> {
    member_token_at(file, offset, name).map(|(_, member)| member)
}

/// The pair [`member_at_token`] reads: the type body that declares the member
/// **and** the member itself. The body is what tells a group that mixes the two
/// sides from one that does not ([`Navigation::member_key`]).
pub(super) fn member_token_at<'a>(
    file: &'a LoadedModule,
    offset: TextPosition,
    name: &str,
) -> Option<(&'a Symbol, &'a Symbol)> {
    type_bodies(file).into_iter().find_map(|body| {
        body.children
            .iter()
            .find(|child| child.name == name && child.name_range.contains(offset))
            .map(|member| (body, member))
    })
}

/// The type body that declares `member`, when the symbol is one of its children.
pub(super) fn member_body<'a>(file: &'a LoadedModule, member: &Symbol) -> Option<&'a Symbol> {
    type_bodies(file).into_iter().find(|body| {
        body.children
            .iter()
            .any(|child| child.identity == member.identity)
    })
}

/// The **member** a declaration identity leads and the type body that declares
/// it, when that identity is a type-body member rather than a lexical binding
/// or a top-level declaration: the pair is what tells the occurrence scan to
/// classify same-text tokens by member resolution instead of the lexical rule
/// (see [`Navigation::scan_file`] and
/// [`Navigation::member_uses_in_other_files`]).
///
/// The identity is the declaration group's leader
/// ([`Symbol::identity`](crate::analysis::symbol::Symbol::identity)), so every
/// signature of a member overload group
/// ([`crate::analysis::scope`]'s member merge) answers the same pair.
pub(super) fn member_declaration(
    declaring: &LoadedModule,
    name_range: TextRange,
) -> Option<(&Symbol, &Symbol)> {
    type_bodies(declaring).into_iter().find_map(|body| {
        // The member's **own** token first ([`Navigation::member_key`]: a group
        // that mixes the two sides is keyed by it), then the binder's group
        // identity — which is the leader's own token, so a plain overload group
        // answers through this same lookup.
        body.children
            .iter()
            .find(|child| child.name_range == name_range || child.identity == name_range)
            .map(|member| (member, body))
    })
}

impl<'a> Navigation<'a> {
    /// The **type bodies** of this file that the expression ending at `end`
    /// provably produces, each with the **side** of it the expression reads: one
    /// body for every shape that names one, and **each constituent's** body for
    /// a value that is a **union** of them
    /// (`function make(): Box | Other`, `R0-MEMBER-RECEIVER-UNION-CARET`).
    ///
    /// This is [`Self::receiver_type_body`]'s plural form. The distinction is
    /// the union's: collapsing it to one branch would place the caret on a body
    /// the access does not belong to and drop the token from the other
    /// constituents' sets. A caller that cannot express several bodies reads
    /// [`Self::receiver_type_body`], which refuses a union rather than picking a
    /// branch.
    ///
    /// `None` for every expression this layer cannot read, and for a body of
    /// **another** file (the caller answers that through
    /// [`Self::access_member_identity`] or its lexical rule, exactly as it did
    /// before). The list is never empty. `depth` bounds the declarator chain, so
    /// an annotation or initializer cycle cannot recurse.
    pub(super) fn receiver_type_bodies_in_file<'b>(
        &self,
        file: &'b LoadedModule,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<Vec<(&'b Symbol, Side)>> {
        // The **value-flow** family (`(new Box()).m`, `make().m`, `h.box.m`),
        // read through the same identity axis the cross-file half uses, so the
        // caret and the occurrence scan agree about which bodies an expression
        // produces (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`). The axis carries a
        // union's several bodies as they are; the token-shape fallback below
        // owns the single-body shapes it declines.
        let module = self.graph.load(&file.path)?;
        if let Some(candidates) = self.value_type_body_candidates(&module, tokens, end, depth) {
            let mut bodies = Vec::with_capacity(candidates.len());
            for (path, identity, side) in candidates {
                if path != file.path {
                    return None;
                }
                let body = type_bodies(file)
                    .into_iter()
                    .find(|candidate| candidate.identity == identity)?;
                bodies.push((body, side));
            }
            return (!bodies.is_empty()).then_some(bodies);
        }
        self.receiver_body_fallback(file, tokens, end, depth)
            .map(|body| vec![body])
    }

    /// The **one type body** of this file that the expression ending at `end`
    /// provably produces, with the **side** of it the expression reads. `None`
    /// for an expression that produces no body this layer can name **and** for
    /// one that produces several (a union): a caller whose answer cannot express
    /// the union fails closed here rather than picking a branch
    /// (`R0-MEMBER-RECEIVER-UNION-CARET`).
    pub(super) fn receiver_type_body<'b>(
        &self,
        file: &'b LoadedModule,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<(&'b Symbol, Side)> {
        let mut bodies = self.receiver_type_bodies_in_file(file, tokens, end, depth)?;
        // Exactly one body: the value is that body, and the caller may compare
        // it against the member's own.
        (bodies.len() == 1).then(|| bodies.remove(0))
    }

    /// The single type body the expression ending at `end` produces through its
    /// **token shape**, for the shapes the identity axis declines: a
    /// construction, a class expression, `this`, or a declaration whose
    /// annotation/initializer proves a body. The caller answers a body of another
    /// file, and an expression this arm cannot read, through
    /// [`Self::access_member_identity`] or its lexical rule.
    ///
    /// `None` for a **value-flow property spelling** whose member read the axis
    /// declined (`make().box`): its name is no lexical binding, and the lexical
    /// reader would answer the first same-named declaration — the partial set
    /// the member read refuses (`R0-MEMBER-RECEIVER-UNION-CARET`).
    fn receiver_body_fallback<'b>(
        &self,
        file: &'b LoadedModule,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<(&'b Symbol, Side)> {
        let text = file.document.text();
        match tokens.get(end)?.kind {
            TokenKind::RParen => {
                // A call result is a construction or nothing at all: only the
                // `new C(…)` form reaches a type body here, and it reads the
                // instance side.
                let callee = new_callee_end(text, tokens, end)?;
                let body = self.chain_type_body(file, tokens, callee, depth)?;
                Some((body.0, Side::Instance))
            }
            // `const C = class { … }`: the initializer's own span ends at the
            // expression body's closing brace, so the body's *value* is the
            // class object — its static side.
            TokenKind::RBrace => class_expression_body(file, tokens[end].range.end())
                .map(|body| (body, Side::Static)),
            TokenKind::Ident => {
                let written = token_text(text, tokens[end].range);
                // `new C()`: [`receiver_end`] answers the construction's callee,
                // so the `new` prefix is the one trace that tells it from the
                // bare name — and the construction reads the instance side.
                if receiver_is_construction(tokens, text, end) {
                    return self
                        .chain_type_body(file, tokens, end, depth)
                        .map(|(body, _)| (body, Side::Instance));
                }
                match crate::analysis::arkui::is_this_receiver(written) {
                    true => self.this_type_body(file, tokens, end),
                    // A **value-flow property spelling** (`make().box`,
                    // `new Box().box`) is no lexical name: the identity axis's
                    // member-read clause owns the shape, and resolving the
                    // spelling here would bind the first same-named declaration
                    // — the partial answer the union member read refuses
                    // (`R0-MEMBER-RECEIVER-UNION-CARET`). A name chain
                    // (`h.box`) keeps this historical reader.
                    false
                        if is_property_access(tokens, end)
                            && receiver_is_value_flow(tokens, end) =>
                    {
                        None
                    }
                    false => self.declaration_type_body(file, tokens, end, written, depth),
                }
            }
            _ => None,
        }
    }

    /// Whether the receiver ending at `end` is a **single name of this file**
    /// whose own declaration writes a value type the receiver readers above
    /// could not read ([`declaration_writes_value_type`]).
    ///
    /// Only a **bare** name qualifies: a qualifier (`a.b.m`, `h.box.m`) is a
    /// member read whose own receiver walk answers it, and resolving the
    /// rightmost name of such a chain by bare name would be the lexical
    /// coincidence this family refuses.
    pub(super) fn receiver_writes_an_unread_value_type(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
    ) -> bool {
        if tokens.get(end).map(|token| token.kind) != Some(TokenKind::Ident) {
            return false;
        }
        // A bare name: no `.`/`?.`-qualified chain reaches it from the left.
        if identifier_chain(tokens, end) != Some((end, end)) {
            return false;
        }
        let text = file.document.text();
        let written = token_text(text, tokens[end].range);
        if crate::analysis::arkui::is_this_receiver(written) {
            return false;
        }
        let Some(AnchorTarget::Local { path, name_range }) =
            self.anchor_target(file, written, tokens[end].range.start())
        else {
            return false;
        };
        if path != file.path {
            return false;
        }
        let Some(declaration) = tokens.iter().position(|token| token.range == name_range) else {
            return false;
        };
        Self::declaration_writes_value_type(tokens, declaration)
    }

    /// Whether the declaration whose name token is at `name_index` writes a **type
    /// for its own value** — a `:` annotation on the binding itself (`b: Box`,
    /// `b?: Box`, `b!: Box`), whatever that type spells.
    ///
    /// The question is deliberately coarser than [`declaration_annotation`], and
    /// that is the whole point: a compound annotation (`Box[]`, `Array<Box>`,
    /// `() => Box`), a union of two bodies or an unresolved name is exactly what
    /// that reader refuses, and "this reader cannot read it" is **not** "there is no
    /// annotation". A declaration that writes one makes every `name.member` access a
    /// member read of *that type*, so the member's name is no lexical reference to a
    /// same-named binding of the file — the difference between "no target" and a
    /// wrong one (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`).
    ///
    /// A function-like declaration's own name is followed by its parameter list, so
    /// its **return** annotation answers `false` here: a return type is not the
    /// value's type.
    fn declaration_writes_value_type(tokens: &[Token], name_index: usize) -> bool {
        let mut index = name_index + 1;
        if tokens
            .get(index)
            .is_some_and(|token| matches!(token.kind, TokenKind::Question | TokenKind::Exclamation))
        {
            index += 1;
        }
        tokens
            .get(index)
            .is_some_and(|token| token.kind == TokenKind::Colon)
    }

    /// The type body the dotted chain ending at `end` names: one name (`Box`),
    /// or `ns.Box` through an **in-file** namespace (`R0-MEMBER-NESTED-TYPEBODY`).
    /// A deeper chain, and a namespace-qualified *value* (`ns.v`), keep the
    /// historical reading — that is `R0-QUALIFIED-MEMBER-RESOLUTION`. A
    /// qualified name is a **type** name, so it reads the body's static side
    /// (`R0-MEMBER-THIS-STATIC-SCOPE`).
    fn chain_type_body<'b>(
        &self,
        file: &'b LoadedModule,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<(&'b Symbol, Side)> {
        let (start, last) = identifier_chain(tokens, end)?;
        match (last - start) / 2 + 1 {
            2 => self
                .namespace_member_type_body(file, tokens, start, last)
                .map(|body| (body, Side::Static)),
            1 => {
                let written = token_text(file.document.text(), tokens[start].range);
                self.declaration_type_body(file, tokens, start, written, depth)
            }
            _ => None,
        }
    }

    /// The type body the name at `index` of this file binds, with the side of it
    /// the name reads: the declaration itself when it is a type body (the
    /// class's own name, its static side), or the type body a declarator's
    /// annotation or initializer proves (`const C = class { … }` — the class
    /// object, static; `const b: Box = …` and `const b = new Box()` — an
    /// instance).
    fn declaration_type_body<'b>(
        &self,
        file: &'b LoadedModule,
        tokens: &[Token],
        index: usize,
        written: &str,
        depth: usize,
    ) -> Option<(&'b Symbol, Side)> {
        let Some(AnchorTarget::Local { path, name_range }) =
            self.anchor_target(file, written, tokens[index].range.start())
        else {
            return None;
        };
        if path != file.path {
            return None;
        }
        if let Some(body) = type_body_at(file, name_range) {
            return Some((body, Side::Static));
        }
        if depth >= Self::EXPRESSION_DEPTH {
            return None;
        }
        let declaration = tokens.iter().position(|token| token.range == name_range)?;
        // `const x: typeof C = …`: the annotation is the class **object**, so
        // the value reads its static side
        // (`R0-MEMBER-THIS-STATIC-SCOPE`).
        if let Some((_, annotation_end)) =
            annotation_typeof_chain(tokens, file.document.text(), declaration)
        {
            return self
                .chain_type_body(file, tokens, annotation_end, depth + 1)
                .map(|(body, _)| (body, Side::Static));
        }
        if let Some((_, annotation_end)) =
            declaration_annotation(tokens, file.document.text(), declaration)
        {
            return self
                .chain_type_body(file, tokens, annotation_end, depth + 1)
                .map(|(body, _)| (body, Side::Instance));
        }
        let initializer_end = declaration_initializer(tokens, file.document.text(), declaration)?;
        self.receiver_type_body(file, tokens, initializer_end, depth + 1)
    }

    /// The type body whose own body group contains the `this` token at `index`,
    /// with the side of the class element the `this` sits in: the innermost
    /// enclosing body that establishes a `this`
    /// ([`Navigation::this_receiver_proof`]'s walk), when that body is a type
    /// body of this file.
    pub(super) fn this_type_body<'b>(
        &self,
        file: &'b LoadedModule,
        tokens: &[Token],
        index: usize,
    ) -> Option<(&'b Symbol, Side)> {
        let text = file.document.text();
        let mut at = index;
        for _ in 0..GROUP_DEPTH {
            let open = enclosing_group(tokens, at)?;
            match this_group(tokens, text, open, &file.braces) {
                ThisGroup::Transparent | ThisGroup::ObjectLiteral => at = open,
                // A brace the CST could not place names no owning type body.
                ThisGroup::Unknown => return None,
                ThisGroup::TypeBody { .. } => {
                    let body = type_body_at_body_brace(file, tokens, open)?;
                    let side = class_element_head(tokens, open, at)
                        .and_then(|head| element_head_side(tokens, text, head, at))?;
                    return Some((body, side));
                }
                ThisGroup::FunctionLike => {
                    let owner = enclosing_group(tokens, open)?;
                    return match this_group(tokens, text, owner, &file.braces) {
                        ThisGroup::TypeBody { .. } => {
                            let body = type_body_at_body_brace(file, tokens, owner)?;
                            let side = class_element_head(tokens, owner, open)
                                .and_then(|head| element_head_side(tokens, text, head, open))?;
                            Some((body, side))
                        }
                        // An object literal's method, a nested function: `this`
                        // belongs to a value this layer names no type body for.
                        _ => None,
                    };
                }
            }
        }
        None
    }
}
