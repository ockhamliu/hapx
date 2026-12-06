//! The **value-export reachability** axis: whether a member's owning type body
//! leaves its declaring module as a value, which is what makes the member
//! reachable from a file the scan cannot enumerate
//! (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`, widened by
//! `R0-MEMBER-VALUE-EXPORT-ANNOTATION-GAP`).
//!
//! [`Navigation::member_value_export_route`] is the entry and answers a
//! [`ValueExportRoute`](super::model::ValueExportRoute) — the binding an export
//! row publishes ([`Navigation::exported_value_of_type_body`],
//! [`Navigation::exported_binding_type_is_body`],
//! [`Navigation::function_expression_result_is_type_body`],
//! [`Navigation::returned_value_is_type_body`],
//! [`Navigation::default_export_expression_is_body`],
//! [`Navigation::type_region_mentions_type_body`],
//! [`Navigation::token_names_type_body`]) or the module's own export
//! assignment ([`Navigation::export_assignment_of_type_body`]).
//! [`Navigation::declaration_reachable_from_another_file`],
//! [`Navigation::member_body_reachable_from_another_file`],
//! [`Navigation::container_member_reachable_from_another_file`] and
//! [`Navigation::type_body_reachable_from_another_file`] answer the same
//! question for a declaration rather than an anchor, and
//! [`export_clause_identifiers`] is the coarse export-list scan the local-alias
//! refusal filters by identity.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`type_syntax`](super::type_syntax),
//! [`syntax_regions`](super::syntax_regions),
//! [`declaration_lookup`](super::declaration_lookup),
//! [`value_shape`](super::value_shape), [`proof`](super::proof),
//! [`anchor`](super::anchor).

use super::{
    Anchor, AnchorTarget, ClassBindings, MemberProof, Navigation, Receiver, SymbolIdentity,
    ValueExportRoute,
    declaration_lookup::member_declaration,
    syntax_regions::{brace_range, declarator_initializer_span, matching_brace, member_body_brace},
    tokens::{member_side, token_text},
    type_annotation::declaration_type_region,
    type_syntax::expression_end,
};
use crate::analysis::item_tree::{ExportSource, ItemEntry, SymbolSpaces};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::symbol::Symbol;
use crate::syntax::{ItemKind, Token, TokenKind};
use crate::text::TextRange;
use std::sync::Arc;

/// One export row's proof that a value of the member's owning type body leaves
/// the declaring module, and **how** it leaves — the two facts
/// `R0-MEMBER-VALUE-EXPORT-REACHABILITY` used to read as one, because
/// the occurrence scan can enumerate an importer's spelling for one of them and
/// never for the other. The two arms are documented on [`ValueExportKind`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ValueExportProof {
    pub(super) kind: ValueExportKind,
    /// The exported name an importer binds — the name the refusal spells.
    pub(super) exported: String,
}

/// The half of [`ValueExportProof`] that decides *which* question the route
/// answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ValueExportKind {
    /// The row hands the body out as a **call result** (`export function make():
    /// Box`, an inferred `return`, a declarator whose function-like initializer
    /// proves the body): an importer spells `make().member`, its callee resolves
    /// through the import binding to this very declaration, and
    /// [`Navigation::declaration_result_type_body_identity`] /
    /// [`Navigation::declaration_result_type_bodies`] read that declaration's
    /// result — so the far spelling is enumerable and the route is the **file
    /// table's** question. Refusing it whatever the table holds is the
    /// over-rejection records.
    CallResult,
    /// The row hands the body out as a **value binding** (`export const box =
    /// new Box()`, `export let box: Box | null`, `export default new Box()`, a
    /// value asserted to the body): an importer spells `box.member`, and the
    /// receiver proof cannot follow an imported **name** to a value declarator's
    /// type (an imported name resolves to a type body or to the class expression
    /// a declarator holds, and a value declarator is neither), so no table state
    /// enumerates that spelling. The route stays the refusal it has always been.
    ValueBinding,
}

/// The identifier tokens a file's **export clauses** carry: every token an
/// `export` edge can name a module-scope binding by.
///
/// The item tree's export table only records the rows that resolve to a
/// top-level declaration ([`ExportSource::Local`]); an `export { alias }`
/// clause naming an *import binding* produces no row at all (the lowering's
/// `by_name` map holds declarations, not bindings), so a token scan is the only
/// place that edge is visible.
///
/// The scan is deliberately coarse — it collects every identifier of an export
/// list, the single identifier expression of `export default`/`export =`, and
/// the alias token of `export * as alias` — because the caller filters the
/// collection by **symbol identity** ([`Navigation::export_clause_names_alias`]),
/// so spelling alone never decides. A declaration modifier (`export const x`,
/// `export function f`) opens no clause, and neither does an `export` used as a
/// property name: only `{`, `default`, `=` and `* as` after the keyword do.
pub(super) fn export_clause_identifiers(tokens: &[Token], text: &str) -> Vec<TextRange> {
    let kind = |index: usize| tokens.get(index).map(|token| token.kind);
    let word = |index: usize| match kind(index) {
        Some(TokenKind::Ident) => tokens.get(index).map(|token| token_text(text, token.range)),
        _ => None,
    };
    let identifier = |index: usize| match tokens.get(index) {
        Some(token) if token.kind == TokenKind::Ident => Some(token.range),
        _ => None,
    };
    let mut identifiers = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        if word(index) != Some("export") {
            index += 1;
            continue;
        }
        let mut clause = index + 1;
        // `export type { a }` / `export type * from …`: the modifier binds
        // nothing on its own, so the clause starts after it.
        if word(clause) == Some("type")
            && matches!(kind(clause + 1), Some(TokenKind::LBrace | TokenKind::Star))
        {
            clause += 1;
        }
        match kind(clause) {
            Some(TokenKind::LBrace) => {
                let mut depth = 0usize;
                let mut at = clause;
                while let Some(token) = tokens.get(at) {
                    match token.kind {
                        TokenKind::LBrace => depth += 1,
                        TokenKind::RBrace => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        TokenKind::Ident if depth == 1 => identifiers.push(token.range),
                        _ => {}
                    }
                    at += 1;
                }
                index = at;
            }
            Some(TokenKind::Star) if word(clause + 1) == Some("as") => {
                identifiers.extend(identifier(clause + 2));
                index = clause + 2;
            }
            Some(TokenKind::Ident) if word(clause) == Some("default") => {
                identifiers.extend(identifier(clause + 1));
                index = clause + 1;
            }
            Some(TokenKind::Eq) => {
                identifiers.extend(identifier(clause + 1));
                index = clause + 1;
            }
            _ => {}
        }
        index += 1;
    }
    identifiers
}

impl<'a> Navigation<'a> {
    /// The anchor member's **value-export refusal**: the way its declaring module
    /// lets a file outside the snapshot reach the member through a value of the
    /// owning type body, without naming that body in an import the occurrence
    /// scan can follow — the shape-level refusal of
    /// `R0-MEMBER-VALUE-EXPORT-REACHABILITY` (named in
    /// `docs/arkts-lsp.md`), **fail closed in every table
    /// state for every shape the enumeration cannot reach** (see
    /// [`Self::rename_requires_complete_project`] for which positions that
    /// enumeration reads), widened by `R0-MEMBER-VALUE-EXPORT-ANNOTATION-GAP` to
    /// every spelling whose type position mentions the body, to inferred function
    /// returns, and to `export =`.
    ///
    /// `Some(route)` when the anchor's identity is a type-body member and the
    /// declaring module's export surface publishes such a value **in a shape a
    /// far spelling cannot be proved through**; `None` for every other anchor: an
    /// import binding, a module-scope declaration, a member whose owning body no
    /// export row publishes at all (the local negative controls), a member whose
    /// owning body the declaring module publishes only as a **type** — that route
    /// is [`Self::type_body_reachable_from_another_file`]'s, and it asks for the
    /// table rather than refusing outright — and a member whose owning body the
    /// module publishes as a **call result** (`export function make(): Box`,
    /// `export const f = => new Box`), which is 's over-rejection:
    ///
    /// The refusal does not depend on the table because no table state repairs
    /// it. An importer reaches the member through the value
    /// (`import { box } from './lib'; box.run()`) without ever *naming* the
    /// body, and the receiver proof cannot follow an imported **name** to a value
    /// declarator's type, so the occurrence scan cannot enumerate that spelling
    /// even with the whole project in the table. Answering the declaring file's
    /// tokens alone would be the partial WorkspaceEdit the fail-closed rename rule forbids: the
    /// reference reports `TS2339` on the importer once such an edit is applied
    /// (measured on r551 and r578, `tests/analysis/exported_body_table_edge.rs`
    /// and `tests/analysis/member_value_export_safety.rs`).
    ///
    /// **A call result is not that shape**. `make.member` resolves the
    /// callee through its import binding to the very declaration the export row
    /// sources, and the scan's own cross-file reader reads that declaration's
    /// result ([`Self::call_result_route_proves_body`]) — so the far spelling is
    /// enumerable, and a spelling the reader cannot read is an *undecidable
    /// candidate* the scan refuses the whole rename for
    /// (`R0-MEMBER-UNPROVABLE-FAR-SPELLING`, ), not a silent drop. The route
    /// is therefore [`Self::member_body_reachable_from_another_file`]'s — the
    /// **table's** question: refused while the table is unproven, answered
    /// exactly once it is complete. Reporting it here as well is what made a
    /// module-declared factory disagree with a third-module one.
    ///
    /// `None` when the declaring file cannot be loaded, because that is the one
    /// case where the value route is not *disproven*: this predicate is a
    /// refusal, and the callers already fail closed on an unreadable declaring
    /// file through [`Self::member_body_reachable_from_another_file`], which
    /// answers `true` there.
    pub(crate) fn member_value_export_route(&self, anchor: &Anchor) -> Option<ValueExportRoute> {
        // A **union member** anchor holds one member per constituent: a value
        // route of **any** of them is a route of the caret, and the whole rename
        // must refuse (`R0-MEMBER-RECEIVER-UNION-CARET`).
        if !anchor.union_members.is_empty() {
            return anchor.union_members.iter().find_map(|(path, name_range)| {
                self.member_value_export_route_at(path, *name_range)
            });
        }
        let SymbolIdentity::Declaration { path, name_range } = self.identity(anchor) else {
            return None;
        };
        self.member_value_export_route_at(&path, name_range)
    }

    /// The value-export refusal of the member declared at `(path, name_range)`,
    /// the per-member half of [`Self::member_value_export_route`].
    ///
    /// A [`ValueExportKind::CallResult`] proof answers `None`: the route is still
    /// reachable from another file ([`Self::member_body_reachable_from_another_file`]
    /// reads the same rows without the distinction) but it is the table's
    /// question, not a shape refusal.
    fn member_value_export_route_at(
        &self,
        path: &std::path::Path,
        name_range: TextRange,
    ) -> Option<ValueExportRoute> {
        let declaring = self.graph.load(path)?;
        let (member, body) = member_declaration(&declaring, name_range)?;
        self.exported_value_of_type_body(&declaring, member, body)
            .into_iter()
            .find(|proof| proof.kind == ValueExportKind::ValueBinding)
            .map(|proof| ValueExportRoute::Binding(proof.exported))
            .or_else(|| {
                self.export_assignment_of_type_body(&declaring, member, body)
                    .map(ValueExportRoute::Assignment)
            })
    }

    /// Whether the declaration an export row sources hands the body `body` out
    /// as a **call result** the occurrence scan's cross-file reader reads — the
    /// [`ValueExportKind::CallResult`] test, and the whole of.
    ///
    /// The readers are the scan's own, asked from the row's declaration instead
    /// of from an expression: an importer's `make().member` resolves its callee
    /// to this declaration ([`Self::called_result_declaration_token`] follows the
    /// import binding) and then runs
    /// [`Self::declaration_result_type_body_identity`] for one body or
    /// [`Self::declaration_result_type_bodies`] for the union/intersection/
    /// conditional plural. Reading the same two entries here is what makes "the
    /// route is enumerable" and "the scan enumerates it" one fact rather than two
    /// approximations of each other.
    ///
    /// `false` for every declaration whose call result the reader does not read —
    /// an `async` or wrapped result, an array or generic annotation, an overload
    /// group with no readable body, an object literal holding the function-like
    /// expression in a member — and for every nameless row, so those stay value
    /// bindings and keep the route's own refusal. That is the conservative side:
    /// their far spelling is `Unprovable`, which the scan reports rather than
    /// drops, so a refusal is never a stale importer.
    fn call_result_route_proves_body(
        &self,
        declaring: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        body: &Symbol,
    ) -> bool {
        if matches!(
            self.declaration_result_type_body_identity(declaring, tokens, index, 0),
            Some((path, identity, _)) if path == declaring.path && identity == body.identity
        ) {
            return true;
        }
        self.declaration_result_type_bodies(declaring, tokens, index, 0)
            .is_some_and(|bodies| {
                bodies.iter().any(|(path, identity, _)| {
                    *path == declaring.path && *identity == body.identity
                })
            })
    }

    /// Every export row of `declaring` that publishes a **value** of the type
    /// body `body`, in export order — the exported name of each and how it hands
    /// the body out: a declarator whose annotation or
    /// initializer proves the body (`export const box = new Box()`,
    /// `export let box: Box = …`, `const box = new Box(); export { box }`,
    /// `export { box as widget }`, `export const box = { … } as Box`), a
    /// declarator whose **type position mentions** the body anywhere
    /// (`export let box: Box | null`, `export const boxes: Box[]`,
    /// `export const boxes: Record<string, Box>`,
    /// `export const f: () => Box`), a function whose return annotation mentions
    /// it or whose body returns a value that proves it
    /// (`export function make() { return new Box(); }`), or the nameless default
    /// expression (`export default new Box()`, reached as `d.run()`).
    ///
    /// The proof is the receiver walk's own ([`Self::declaration_annotation_is_type_body`],
    /// [`Self::declaration_initializer_is_type_body`],
    /// [`Self::type_chain_is_type_body`]) wherever the layers share a shape, and
    /// it runs inside the declaring file only — the import alias set is empty on
    /// purpose, because a name that resolves to *another* file is that file's
    /// body, not this one's. A body the export row publishes **by name**
    /// (`export class Box`, `export const C = class { … }`) is the type-side
    /// clause's shape and not consumed here: naming the body is exactly what
    /// makes the occurrence scan able to follow the importer.
    ///
    /// Only a row whose declaration occupies the **value** space can carry one
    /// (`export type T = Box[]` and `export interface I {{ b: Box }}` publish a
    /// type, not a value); the nameless `export default <expression>` row is
    /// exempt because the item tree gives the statement entry empty spaces.
    ///
    /// A `type`-modified row (`entry.type_only`) counts as a value row here on
    /// purpose: the criterion is the **declaration's**
    /// value space, and a written `import { box }` reaches that declaration
    /// through the row because the resolver does not consult the modifier — the
    /// same reason [`Self::declaration_reachable_from_another_file`] states. The
    /// catalog's narrowing (which would empty the row for a `const`) is right
    /// for *offering* a clause and wrong for *this* refusal: applying it here
    /// would drop the only guard over an importer the resolver still binds.
    ///
    /// The answer carries **how** each row hands the body out
    /// ([`ValueExportProof`]), because that is what decides whether an importer's
    /// spelling is one the occurrence scan can enumerate at all. The list is
    /// complete rather than "the first proving row" because the distinction is
    /// not order-dependent: a module that publishes the body through a **value
    /// binding** and through a **call result** has the value binding's
    /// unenumerable spelling among its routes whatever order the rows are
    /// written in, so [`Self::member_value_export_route`] must see it. This
    /// reader answers the *reachability* question unchanged — every proof is a
    /// route — and that caller is the only one that reads the distinction
    pub(super) fn exported_value_of_type_body(
        &self,
        declaring: &Arc<LoadedModule>,
        member: &Symbol,
        body: &Symbol,
    ) -> Vec<ValueExportProof> {
        let tokens = self.tokens(declaring);
        let bindings = ClassBindings::default();
        let proof = MemberProof {
            file: declaring,
            declaring,
            class: body,
            member,
            side: member_side(&tokens, declaring.document.text(), member),
            bindings: &bindings,
        };
        declaring
            .tree
            .exports
            .iter()
            .filter_map(|entry| {
                let ExportSource::Local(id) = &entry.source else {
                    return None;
                };
                let item = declaring.tree.get(*id)?;
                if item.name.is_some() && !item.spaces.contains(SymbolSpaces::VALUE) {
                    return None;
                }
                match item.name.as_deref() {
                    Some(_) => {
                        let index = tokens
                            .iter()
                            .position(|token| token.range == item.name_range)?;
                        self.exported_binding_type_is_body(&proof, &tokens, item, index)
                            .then(|| {
                                let kind = match self
                                    .call_result_route_proves_body(declaring, &tokens, index, body)
                                {
                                    true => ValueExportKind::CallResult,
                                    false => ValueExportKind::ValueBinding,
                                };
                                ValueExportProof {
                                    kind,
                                    exported: entry.exported.clone(),
                                }
                            })
                    }
                    // `export default <expression>`: the row sources a nameless
                    // statement entry, whose span is what holds the expression. A
                    // nameless row carries no declaration an importer's call could
                    // resolve, so it is a value binding by construction.
                    None => self
                        .default_export_expression_is_body(&proof, &tokens, item.range)
                        .then(|| ValueExportProof {
                            kind: ValueExportKind::ValueBinding,
                            exported: entry.exported.clone(),
                        }),
                }
            })
            .collect()
    }

    /// The value of the declaring file's **export assignment** that publishes
    /// the type body `body` — `export = Box`, reached by a closed importer as
    /// `import B = require('./lib'); new B().run()`.
    ///
    /// The item tree records `export =` as *no* export row (the parser's
    /// `ExportAssignment` declares no name, so the lowering skips it), which is
    /// why the row walk above cannot see it and the route is read off the
    /// declaring file's tokens: the only shape an `export` token can introduce
    /// with an `=` is the assignment itself, and the expression after it is
    /// proved the way a `default` expression is. `Some(expression_text)` for the
    /// first such assignment that proves the body.
    pub(super) fn export_assignment_of_type_body(
        &self,
        declaring: &Arc<LoadedModule>,
        member: &Symbol,
        body: &Symbol,
    ) -> Option<String> {
        let text = declaring.document.text();
        let tokens = self.tokens(declaring);
        let bindings = ClassBindings::default();
        let proof = MemberProof {
            file: declaring,
            declaring,
            class: body,
            member,
            side: member_side(&tokens, text, member),
            bindings: &bindings,
        };
        tokens.iter().enumerate().find_map(|(index, token)| {
            if token.kind != TokenKind::Ident || token_text(text, token.range) != "export" {
                return None;
            }
            if tokens.get(index + 1)?.kind != TokenKind::Eq {
                return None;
            }
            let start = index + 2;
            let end = expression_end(&tokens, start)?;
            self.value_proves_type_body(&proof, &tokens, start, end, 0)
                .then(|| {
                    token_text(
                        text,
                        TextRange::new(tokens[start].range.start(), tokens[end].range.end()),
                    )
                    .to_string()
                })
        })
    }

    /// Whether the declaration `item` an export row sources has the type body
    /// `proof.class` as its **value type**: a declarator's annotation
    /// (`export let box: Box`) or initializer (`export const box = new Box()`),
    /// a type position that mentions the body anywhere (`Box | null`,
    /// `() => Box`, `Record<string, Box>`, `Box[]`), or a function's inferred
    /// return (`export function make() { return new Box(); }`).
    ///
    /// The clauses are ordered from the precise to the conservative:
    ///
    /// 1. the annotation **is** the body (a bare chain, the receiver walk's own
    ///    proof);
    /// 2. the type position **mentions** the body — the conservative widening of
    ///    `R0-MEMBER-VALUE-EXPORT-ANNOTATION-GAP`: a union, an optional, an array,
    ///    a type argument or a function type that names the body can hand an
    ///    importer an instance of it, and the layer does not model type
    ///    arguments well enough to tell `Record<string, Box>` from `Box`;
    /// 3. an exported **function** whose body returns a value that proves the
    ///    body (no annotation to read at all);
    /// 4. the declarator's **initializer**, read past an annotation this layer
    ///    cannot parse ([`declarator_initializer_end`]) — the other half of the
    ///    same gap, where `declaration_initializer` used to discard the
    ///    initializer with the annotation.
    ///
    /// A shape this answers `true` for is a **refusal** in every table state, so
    /// the conservative clauses over-reject rather than miss: that over-rejection
    /// is the accepted cost of the refusal, not a claim that every mentioned
    /// occurrence really carries an instance.
    fn exported_binding_type_is_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        item: &ItemEntry,
        index: usize,
    ) -> bool {
        if matches!(
            self.declaration_annotation_is_type_body(proof, tokens, index),
            Receiver::Same(_)
        ) {
            return true;
        }
        if declaration_type_region(tokens, index).is_some_and(|(start, end)| {
            self.type_region_mentions_type_body(proof, tokens, start, end)
        }) {
            return true;
        }
        if item.kind == ItemKind::Function
            && item
                .body_range
                .is_some_and(|range| self.returned_value_is_type_body(proof, tokens, range))
        {
            return true;
        }
        if matches!(item.kind, ItemKind::Const | ItemKind::Let | ItemKind::Var)
            && declarator_initializer_span(tokens, proof.file.document.text(), index).is_some_and(
                |(start, end)| self.member_value_proves_type_body(proof, tokens, start, end, 0),
            )
        {
            return true;
        }
        false
    }

    /// Whether a **function-like expression** whose tokens span `[start, end]`
    /// hands an importer an instance of the member's owning type body through its
    /// **result** — the expression-initializer clause of the value route
    /// (`R0-MEMBER-VALUE-EXPORT-EXPRESSION-INITIALIZER-GAP`).
    ///
    /// The span is a `const`/`let`/`var` declarator's initializer
    /// (`export const f = function () { return new Box(); }`) or the expression
    /// of an `export default` row. A function/arrow **expression** is the
    /// declarator item itself, so it has no `body_range` and no annotation: the
    /// only place its result is written down is its own body, and an importer's
    /// `f().run()` sees exactly that inferred result.
    ///
    /// The proof is **enumerative over the positions that introduce a function
    /// body** — the same spirit as the rest of this route, which reads proven
    /// value-flow positions rather than looking for the body's *name*. Three
    /// positions are recognised inside the span, and a block body's `return`
    /// expressions are proved exactly as an exported function declaration's are
    /// ([`Self::returned_value_is_type_body`]):
    ///
    /// * a **`function` keyword**: a plain, `async` or generator function
    ///   expression — parenthesised, behind `as`, nested, the callee of an
    ///   IIFE, or a value inside an exported object literal;
    /// * an **`arrow` token**: a block body, or a **concise** body proved as the
    ///   expression it is (`() => new Box()`), descending through redundant
    ///   wrapping parentheses ([`inner_expression_end`]) so the outer `)`
    ///   cannot hide the call;
    /// * a **method-like header**: a parameter list's `)` directly before a
    ///   brace block, which is what an object-literal or class member spells —
    ///   `{{ f() {{ … }} }}`, `{{ get f() {{ … }} }}`, `{{ set f(v) {{ … }} }}`,
    ///   computed (`{{ [key]() {{ … }} }}`) and string keys, and the
    ///   `async`/generator/`static` variants — and also what a statement header
    ///   spells (`if (…) {{ … }}`, `switch (…) {{ … }}`), whose `return`s belong
    ///   to the enclosing function all the same.
    ///
    /// The positions are looked for **anywhere** in the span, which is the
    /// conservative side on purpose: the answer is a refusal in every table
    /// state, so a shape this clause over-rejects costs a rename, while a shape
    /// it misses is the partial edit R0 forbids. A body whose only `return`
    /// proves something else (`return 1`, `return b.run()`) is not a route.
    /// **A position outside this list is not covered** — the honest residual of
    /// an enumerative proof, and the reason the real fix stays
    /// `R2-RENAME-INDEX-FIRST`.
    pub(super) fn function_expression_result_is_type_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        start: usize,
        end: usize,
        depth: usize,
    ) -> bool {
        if depth > Self::EXPRESSION_DEPTH {
            return false;
        }
        let text = proof.file.document.text();
        let mut index = start;
        // The closing braces of the function-like bodies entered so far, nearest
        // last: a `=` seen **inside** one of them is a local declaration, not a
        // member's field initializer, and is not a position this proof reads.
        let mut body_closes: Vec<usize> = Vec::new();
        // Parenthesis/bracket depth inside the members: `(x = new Box()) => …`
        // and `f(x = new Box())` put an `=` at a parameter position, which is
        // not a member's field either.
        let mut groups = 0usize;
        while index <= end && index < tokens.len() {
            while body_closes.last().is_some_and(|close| index > *close) {
                body_closes.pop();
            }
            let token = &tokens[index];
            match token.kind {
                TokenKind::LParen | TokenKind::LBracket => groups += 1,
                TokenKind::RParen | TokenKind::RBracket => groups = groups.saturating_sub(1),
                _ => {}
            }
            if token.kind == TokenKind::Ident && token_text(text, token.range) == "function" {
                // `function [name](params) [: T] { body }`
                if let Some((open, close)) = member_body_brace(tokens, index + 1, end) {
                    body_closes.push(close);
                    if self.returned_value_is_type_body(
                        proof,
                        tokens,
                        brace_range(tokens, open, close),
                    ) {
                        return true;
                    }
                }
            } else if token.kind == TokenKind::Arrow {
                match tokens.get(index + 1).map(|next| next.kind) {
                    // A block-bodied arrow: its `return` expressions, exactly
                    // like a function expression's.
                    Some(TokenKind::LBrace) => {
                        if let Some(close) = matching_brace(tokens, index + 1, end) {
                            let (open, close) = (index + 1, close);
                            body_closes.push(close);
                            if self.returned_value_is_type_body(
                                proof,
                                tokens,
                                brace_range(tokens, open, close),
                            ) {
                                return true;
                            }
                        }
                    }
                    // A concise body: the expression after the arrow, read
                    // through its own parentheses.
                    Some(_) => {
                        if let Some(body_end) = expression_end(tokens, index + 1)
                            && self.value_proves_type_body(
                                proof,
                                tokens,
                                index + 1,
                                body_end.min(end),
                                depth + 1,
                            )
                        {
                            return true;
                        }
                    }
                    None => {}
                }
            } else if token.kind == TokenKind::RParen
                && matches!(
                    tokens.get(index + 1).map(|next| next.kind),
                    Some(TokenKind::LBrace) | Some(TokenKind::Colon)
                )
            {
                // A **method-like header**: the `)` of a member's parameter list
                // before its brace block. That is how an object-literal or class
                // member spells its body (`{{ f() {{ … }} }}`,
                // `{{ f(): Box {{ … }} }}`, `{{ get f() {{ … }} }}`,
                // `{{ [key]() {{ … }} }}`, `{{ 'f'() {{ … }} }}`, the
                // `async`/generator/`static` variants), and a statement header
                // (`if (…) {{ … }}`) has the same shape — its `return`s belong to
                // the enclosing function.
                if let Some((open, close)) = member_body_brace(tokens, index + 1, end) {
                    body_closes.push(close);
                    // The **return annotation**, when the header spells one, is
                    // everything between the `:` and the body brace —
                    // [`member_body_brace`] already skipped the annotation's own
                    // brace groups (an object type like `{{ a: Box }}`), so this
                    // region is the annotation and not the body. A return type
                    // that mentions the body is a route on its own: the method
                    // hands that type out, whether or not its `return` writes a
                    // value the receiver walk can prove (an object literal
                    // `return {{ a: new Box() }}` cannot be proved, and the
                    // reference still reaches the member through it).
                    let colon = index + 1;
                    if tokens.get(colon).map(|token| token.kind) == Some(TokenKind::Colon)
                        && self.type_region_mentions_type_body(proof, tokens, colon + 1, open)
                    {
                        return true;
                    }
                    if self.returned_value_is_type_body(
                        proof,
                        tokens,
                        brace_range(tokens, open, close),
                    ) {
                        return true;
                    }
                }
            } else if token.kind == TokenKind::Eq && body_closes.is_empty() && groups == 0 {
                // A **field-initializer position**: a member's own `=` inside a
                // class-expression or object-literal span
                // (`class {{ make = factory; }}`, `class {{ make = () => …; }}`,
                // `class {{ make = new Box(); }}`). The value the field holds is
                // the value an importer's `new C().make()` sees.
                if let Some(initializer) = expression_end(tokens, index + 1)
                    && self.member_value_proves_type_body(
                        proof,
                        tokens,
                        index + 1,
                        initializer.min(end),
                        depth + 1,
                    )
                {
                    return true;
                }
            }
            index += 1;
        }
        false
    }

    /// Whether any identifier token in `[start, end)` names the type body
    /// `proof.class` ([`Self::token_names_type_body`]): the conservative
    /// "mentions" half of [`Self::exported_binding_type_is_body`], applied to a
    /// **type position** only. An expression that merely contains the body's name
    /// (`export const u = new Box().run()`) is not a mention — that is why the
    /// initializer keeps its own precise proof.
    pub(super) fn type_region_mentions_type_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        start: usize,
        end: usize,
    ) -> bool {
        (start..end).any(|index| self.token_names_type_body(proof, tokens, index))
    }

    /// Whether the identifier token at `index` names the type body
    /// `proof.class` in `proof.file`: the same declaration **identity**, not the
    /// same spelling, so a same-named other body, a shadowing local and a
    /// same-named import never answer.
    fn token_names_type_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        index: usize,
    ) -> bool {
        let Some(token) = tokens.get(index) else {
            return false;
        };
        if token.kind != TokenKind::Ident || proof.class.name.is_empty() {
            return false;
        }
        let written = token_text(proof.file.document.text(), token.range);
        if written != proof.class.name {
            return false;
        }
        matches!(
            self.anchor_target(proof.file, written, token.range.start()),
            Some(AnchorTarget::Local { name_range, .. }) if name_range == proof.class.identity
        )
    }

    /// Whether one of the `return` expressions inside `range` (an exported
    /// function's body) proves the type body `proof.class`
    /// (`export function make() {{ return new Box(); }}`).
    ///
    /// The returned expression is proved by the receiver walk's own
    /// [`Self::expression_is_type_body`], so `return b.run()` and `return 1` are
    /// not routes while `return new Box()` and `return b` with `b: Box` are. A
    /// `return` inside a nested function or block counts too: the annotation the
    /// layer would otherwise read is absent, and the conservative side of the
    /// refusal is to take any returned value that proves the body.
    fn returned_value_is_type_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        range: TextRange,
    ) -> bool {
        let text = proof.file.document.text();
        tokens.iter().enumerate().any(|(index, token)| {
            token.kind == TokenKind::Ident
                && range.contains(token.range.start())
                && token_text(text, token.range) == "return"
                && expression_end(tokens, index + 1).is_some_and(|end| {
                    self.value_proves_type_body(proof, tokens, index + 1, end, 0)
                })
        })
    }

    /// Whether a nameless export row is the **`export default <expression>`**
    /// route and its expression proves the type body `proof.class`
    /// (`export default new Box()`, imported as `import d from './lib';
    /// d.run()`).
    ///
    /// A nameless row is not necessarily a default expression: a **destructured**
    /// declaration (`export const { m } = new Box()`) is recorded without a name
    /// too, and its span publishes the pattern's own bindings — `m`, not a value
    /// of the body — so only a span that really starts `export default` is read
    /// here, and only its expression's own last token (past a trailing `;`) is
    /// handed to the proof.
    fn default_export_expression_is_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        range: TextRange,
    ) -> bool {
        let text = proof.file.document.text();
        let row: Vec<usize> = tokens
            .iter()
            .enumerate()
            .filter(|(_, token)| {
                token.kind != TokenKind::Semi && range.contains(token.range.start())
            })
            .map(|(index, _)| index)
            .collect();
        let [first, second, expression @ ..] = row.as_slice() else {
            return false;
        };
        if token_text(text, tokens[*first].range) != "export"
            || token_text(text, tokens[*second].range) != "default"
        {
            return false;
        }
        let (Some(start), Some(end)) = (expression.first(), expression.last()) else {
            return false;
        };
        self.value_proves_type_body(proof, tokens, *start, *end, 0)
    }
}
