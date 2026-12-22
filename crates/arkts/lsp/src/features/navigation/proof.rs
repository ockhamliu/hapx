//! The **receiver proofs** of the member axis: what a receiver expression can
//! be proven to read.
//!
//! [`receiver_proof`] is the entry that walks a receiver end through the
//! value/`this`/heritage/declared-type/union clauses; each clause is its own
//! named reader ([`value_receiver_proof`], [`this_receiver_proof`],
//! [`heritage_verdict`], [`heritage_reaches_class`],
//! [`declared_receiver_proof`], [`declaration_token_index`],
//! [`declaration_annotation_is_type_body`],
//! [`declaration_initializer_is_type_body`], [`expression_is_type_body`],
//! [`receiver_expression_is_type_body`],
//! [`destructured_source_is_type_body`], [`body_verdict`],
//! [`type_chain_is_type_body`], [`member_fallback_cannot_place`]).
//!
//! The value-export half of the same question — can a member be reached from
//! another file through a value the declaring module publishes — lives in
//! [`value_export`](super::value_export); the exported-name proof it consumes
//! is [`exports_type_body`] and [`exported_type_body`] here.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`type_syntax`](super::type_syntax),
//! [`syntax_regions`](super::syntax_regions),
//! [`declaration_lookup`](super::declaration_lookup),
//! [`value_shape`](super::value_shape), [`verdict`](super::verdict).

use super::{
    AnchorTarget, DestructuredKey, MemberProof, Navigation, PatternSource, Receiver, Side,
    containers::type_bodies,
    containers::{other_type_body_proof, type_body_heritage},
    model::with_side,
    syntax_regions::{declaration_initializer, type_body_body_brace},
    tokens::{
        GROUP_DEPTH, class_element_head, element_head_side, enclosing_group, identifier_chain,
        is_property_access, member_fallback_places, new_callee_end, receiver_is_construction,
        receiver_value_end, token_text,
    },
    type_annotation::{annotation_typeof_chain, declaration_annotation},
    type_syntax::{ThisGroup, this_group},
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::symbol::Symbol;
use crate::syntax::{Token, TokenKind};
use crate::text::{TextPosition, TextRange};
use std::sync::Arc;

/// One clause of the **receiver axis**: the shape it claims, and the reader that
/// decides it ([`ReceiverClause::reader`]).
///
/// The axis is the entry [`Navigation::receiver_proof`] plus the ordered
/// registry [`RECEIVER_CLAUSES`], and the entry **walks that array**: a clause's
/// position in it is the order the entry asks it in, and nothing else. The two
/// properties that make the axis enumerable rather than a list of names
/// scattered through the file are therefore structural:
///
/// * the walk's order is the registry's, so "this clause must be asked before
///   that one" is a position in one array;
/// * [`ReceiverClause::reader`] is an **exhaustive match** naming the reader each
///   variant runs, so "which shape is decided by which reader" is one table that
///   can be read top to bottom.
///
/// `tests/architecture/layer_guard.rs` pins the registry's length, so adding a shape is
/// an explicit edit of that literal.
///
/// The clauses are deliberately **not** merged into one predicate. Each carries a
/// difference an earlier fix batch earned, named in its own doc comment: the
/// construction's instance side versus a type name's static side
/// (`R0-MEMBER-THIS-STATIC-SCOPE`), the namespace alias's own export versus a
/// namespace's nested type body (`R0-MEMBER-NESTED-TYPEBODY`), the `this` walk
/// that is bound by the innermost enclosing body, and
/// the value-flow fallback that refuses rather than guesses
/// (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`). They answer the same question and are
/// not duplicates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReceiverClause {
    /// No dotted chain at all: a call result (`make().member`), a construction
    /// under parentheses (`(new Box()).member`) or any other expression
    /// (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`).
    ValueFlow,
    /// A chain longer than `alias.member` (`a.b.c.member`): a qualified path this
    /// model cannot follow. The clause has **no reader** — it answers
    /// [`Receiver::Unprovable`] by itself, which is the whole content of the
    /// shape.
    ChainTooDeep,
    /// `new Box()` / `new ns.Box()`: the construction's callee, read on the
    /// **instance** side (`R0-MEMBER-THIS-STATIC-SCOPE`).
    Construction,
    /// `this.constructor.member`: the class **object** the `constructor`
    /// property yields (TypeScript's `typeof Ctor`), never the declaring body's
    /// instance. The reference refuses the whole access
    /// (`canRename: false`) — the token belongs to no set — so the clause has
    /// **no reader** and answers [`Receiver::Different`] itself: the token is
    /// excluded from the member's set *and* from the refusal
    /// (`R0-MEMBER-THIS-STATIC-SCOPE`).
    ThisConstructor,
    /// `ns.Box.member` where `ns` is a namespace alias of the declaring module:
    /// the name that module exports, read off its export table.
    NamespaceExport,
    /// A **namespace's own member** that is a type body
    /// (`namespace NS { export class Box {} }`, in this file or in the file the
    /// namespace was imported from — `R0-MEMBER-NESTED-TYPEBODY`), and the
    /// `h.box.member` member read that shares the clause's position: when the
    /// namespace read finds nothing, the same two-name chain is a member read of
    /// a value (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`).
    NamespaceMemberTypeBody,
    /// `this.member` inside a type body's own span, decided by the innermost
    /// enclosing `this`-binding body. Nested functions and object literals are
    /// explicit exclusion cases.
    This,
    /// `Box.member` / `ns.member`: a name that resolves to the body itself —
    /// through the file's own scope chain or through one of the aliases that
    /// import it — read on the **static** side (`R0-MEMBER-THIS-STATIC-SCOPE`).
    TypeName,
    /// `b.m` with `b: Box`: the receiver's own declaration proves its type
    /// (annotation, construction initializer, class expression), and a
    /// declaration that proves nothing falls back to the value-flow clause.
    DeclaredReceiver,
}

impl ReceiverClause {
    /// The reader that decides this clause — the axis's "which shape is decided
    /// by which reader", as one exhaustive match over the registry's variants.
    pub(super) const fn reader(self) -> &'static str {
        match self {
            ReceiverClause::ValueFlow => "value_receiver_proof",
            ReceiverClause::ChainTooDeep => "(no reader: the clause answers Unprovable itself)",
            ReceiverClause::Construction => "type_chain_is_type_body (instance side)",
            ReceiverClause::ThisConstructor => "(no reader: the clause answers Different itself)",
            ReceiverClause::NamespaceExport => "exported_type_body",
            ReceiverClause::NamespaceMemberTypeBody => {
                "resolved_namespace_member_type_body, else value_receiver_proof"
            }
            ReceiverClause::This => "this_receiver_proof",
            ReceiverClause::TypeName => "type_chain_is_type_body (static side)",
            ReceiverClause::DeclaredReceiver => {
                "declared_receiver_proof, else value_receiver_proof"
            }
        }
    }
}

/// The receiver axis's registry: every clause [`Navigation::receiver_proof`]
/// walks, **in the order it walks them**.
///
/// This array is the axis's enumerable form (task N4). `tests/architecture/layer_guard.rs`
/// pins its length, so a new shape is a new variant, a new
/// [`ReceiverClause::reader`] arm, a new walk arm and an explicit edit of that
/// literal — never an extra `if` in the middle of the entry.
pub(super) const RECEIVER_CLAUSES: &[ReceiverClause] = &[
    ReceiverClause::ValueFlow,
    ReceiverClause::ChainTooDeep,
    ReceiverClause::Construction,
    ReceiverClause::ThisConstructor,
    ReceiverClause::NamespaceExport,
    ReceiverClause::NamespaceMemberTypeBody,
    ReceiverClause::This,
    ReceiverClause::TypeName,
    ReceiverClause::DeclaredReceiver,
];

/// The `(head, tail)` of a receiver chain that spells exactly `names`
/// identifiers, or `None` when the receiver has no chain or a longer one.
fn chain_of(chain: Option<(usize, usize)>, names: usize) -> Option<(usize, usize)> {
    let (start, last) = chain?;
    ((last - start) / 2 + 1 == names).then_some((start, last))
}

impl<'a> Navigation<'a> {
    /// The recursion bound of one expression proof, counted in value hops.
    ///
    /// Four is the **measured** depth of the shipped `EntryAbility` chain
    /// (`let win = windowStage.getMainWindowSync();` then
    /// `win.getWindowAvoidArea(…).topRect.height`): the carried local, the call
    /// result it carries, the call's receiver, and that receiver's own
    /// declared type. A three-hop budget answers the shorter carried-result
    /// shape (`const area = w.getWindowAvoidArea(…); area.topRect.height`) but
    /// not this one, and four answers both (both are pinned by
    /// `tests/features/imported_sdk_members.rs`).
    ///
    /// The bound is a **resource** limit, not a correctness rule: every hop
    /// inside it still has to prove its body, and an expression that would need
    /// a fifth hop refuses and answers nothing rather than guessing one. Raising
    /// it from two therefore widens what can be *proved*, never what can be
    /// assumed.
    pub(super) const EXPRESSION_DEPTH: usize = 4;

    /// Whether the receiver expression whose **last token** is `end` is provably
    /// the member's own type body.
    ///
    /// This is the **entry of the receiver axis**, and the axis is enumerable:
    /// the entry walks [`RECEIVER_CLAUSES`] in order and answers the first clause
    /// that applies, so which shape is asked when — and which reader decides it
    /// ([`ReceiverClause::reader`]) — is one table rather than a chain of `if`s.
    /// A clause whose reader answers [`Receiver::Unprovable`] falls through to
    /// the next one only where its own doc comment says so; those fall-throughs
    /// are the deliberate differences the clause list encodes.
    ///
    /// The shapes the layer can prove, in the order it asks them:
    ///
    /// * a **value-flow** expression (`make().member`) — the body the expression
    ///   provably produces, or a refusal (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`);
    /// * a chain deeper than `alias.member`, refused;
    /// * `new Box()` / `new ns.Box()` — the construction's callee, instance side
    ///   (`R0-MEMBER-THIS-STATIC-SCOPE`);
    /// * `this.constructor.member` — the class object rather than the instance,
    ///   so the access belongs to no set (`R0-MEMBER-THIS-STATIC-SCOPE`);
    /// * `ns.Box.member` through a namespace alias of the declaring module, then
    ///   a namespace's own nested type body (`R0-MEMBER-NESTED-TYPEBODY`);
    /// * `this.member` in the body that binds it;
    /// * `Box.member` / `ns.member` — a name resolving to the body itself, static
    ///   side;
    /// * `b.member` with `b: Box` — the receiver's own declaration proves its
    ///   type.
    ///
    /// Everything else — a deeper chain, a declared type this layer cannot read,
    /// a `this` another body binds — is not provable. The caller decides whether
    /// that means the lexical rule or a refusal (see [`Self::member_spelling`]);
    /// a receiver that is provably a **different** body is neither (see
    /// [`Receiver::Different`]).
    pub(super) fn receiver_proof(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        end: usize,
    ) -> Receiver {
        let text = proof.file.document.text();
        let chain = identifier_chain(tokens, end);
        for clause in RECEIVER_CLAUSES {
            if let Some(verdict) = self.receiver_clause(*clause, proof, tokens, chain, end, text) {
                return verdict;
            }
        }
        // Unreachable for the registry above — its last clause is terminal, and
        // every chain shape reaches one — and the fail-closed answer if a clause
        // is ever removed from it. The assertion names the registry through
        // [`ReceiverClause::reader`], so the reader that was supposed to decide
        // this shape is in the message rather than in the reader's head.
        let registry: Vec<&str> = RECEIVER_CLAUSES
            .iter()
            .map(|clause| clause.reader())
            .collect();
        debug_assert!(
            registry.is_empty(),
            "no receiver clause decided this receiver; the registry is {registry:?}"
        );
        Receiver::Unprovable
    }

    /// One clause of the receiver axis: `None` when the clause does not apply to
    /// this receiver, `Some(verdict)` when it decides it. The arms mirror the
    /// clause docs of [`ReceiverClause`]; nothing here decides anything the
    /// clause does not name.
    fn receiver_clause(
        &self,
        clause: ReceiverClause,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        chain: Option<(usize, usize)>,
        end: usize,
        text: &str,
    ) -> Option<Receiver> {
        match clause {
            ReceiverClause::ValueFlow => match chain {
                None => Some(self.value_receiver_proof(proof, tokens, end, 0)),
                Some(_) => None,
            },
            ReceiverClause::ChainTooDeep => match chain {
                Some((start, last)) if (last - start) / 2 + 1 > 2 => Some(Receiver::Unprovable),
                _ => None,
            },
            ReceiverClause::Construction => match chain {
                Some(_) if receiver_is_construction(tokens, text, end) => Some(with_side(
                    self.type_chain_is_type_body(proof, tokens, end),
                    Side::Instance,
                )),
                _ => None,
            },
            ReceiverClause::ThisConstructor => {
                let (start, last) = chain_of(chain, 2)?;
                (crate::analysis::arkui::is_this_receiver(token_text(text, tokens[start].range))
                    && token_text(text, tokens[last].range) == "constructor")
                    .then_some(Receiver::Different)
            }
            ReceiverClause::NamespaceExport => {
                let (start, last) = chain_of(chain, 2)?;
                let written = token_text(text, tokens[start].range);
                if !proof
                    .bindings
                    .namespaces
                    .iter()
                    .any(|alias| alias == written)
                {
                    return None;
                }
                match self.exported_type_body(proof, token_text(text, tokens[last].range)) {
                    // The namespace alias's export table answered nothing: the
                    // same chain may still be a namespace's own nested body, or a
                    // member read — the next clause decides.
                    Receiver::Unprovable => None,
                    proven => Some(proven),
                }
            }
            ReceiverClause::NamespaceMemberTypeBody => {
                let (start, last) = chain_of(chain, 2)?;
                match self.resolved_namespace_member_type_body(proof.file, tokens, start, last) {
                    Some((body_path, body_identity)) => {
                        if body_path == proof.declaring.path
                            && body_identity == proof.class.identity
                        {
                            // A qualified name is a **type name**, so it reads the
                            // body's static side: `ns.Box.member` is `Box.member`.
                            return Some(Receiver::Same(Side::Static));
                        }
                        Some(
                            match other_type_body_proof(proof, tokens, text, body_identity) {
                                Some(false) => Receiver::Different,
                                Some(true) | None => Receiver::Unprovable,
                            },
                        )
                    }
                    // `h.box.member` / `this.held.member`: a **member read** of a
                    // value whose own declaration proves its type
                    // (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`).
                    None => Some(self.value_receiver_proof(proof, tokens, end, 0)),
                }
            }
            ReceiverClause::This => {
                let (start, _) = chain_of(chain, 1)?;
                (crate::analysis::arkui::is_this_receiver(token_text(text, tokens[start].range)))
                    .then(|| self.this_receiver_proof(proof, tokens, start))
            }
            ReceiverClause::TypeName => {
                let (start, _) = chain_of(chain, 1)?;
                match self.type_chain_is_type_body(proof, tokens, start) {
                    Receiver::Unprovable => None,
                    proven => Some(with_side(proven, Side::Static)),
                }
            }
            ReceiverClause::DeclaredReceiver => {
                let (start, _) = chain_of(chain, 1)?;
                let written = token_text(text, tokens[start].range);
                match self.declared_receiver_proof(proof, tokens, start, written) {
                    Receiver::Unprovable => Some(self.value_receiver_proof(proof, tokens, end, 0)),
                    proven => Some(proven),
                }
            }
        }
    }

    /// How a **value-flow** receiver relates to the member's type body: the
    /// body the expression provably produces
    /// ([`Self::value_type_body_identity`]) decides it
    /// ([`Self::body_verdict`]), and an expression whose value this layer cannot
    /// read is [`Receiver::Unprovable`] — never a guess
    /// (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`).
    fn value_receiver_proof(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Receiver {
        // `new C(…)` under any wrapping first: the construction proof reads the
        // callee through every alias the qualified-name proof knows
        // (`import * as ns`, `import { Box as B }`), which the identity axis
        // answers for a named import but not for a whole-module one — so the
        // construction is read where it always was, and the identity axis
        // decides everything else.
        let callee = new_callee_end(
            proof.file.document.text(),
            tokens,
            receiver_value_end(tokens, end),
        );
        if let Some(callee) = callee {
            match with_side(
                self.type_chain_is_type_body(proof, tokens, callee),
                Side::Instance,
            ) {
                Receiver::Unprovable => {}
                proven => return proven,
            }
        }
        // A **conditional construction** (`new (c ? A : B)()`) is decided from
        // its branches — as one type when their declaration shapes agree, as a
        // union when they do not
        // (`R0-MEMBER-NAMESPACE-FACTORY-AND-TERNARY-NEW`).
        if let Some(verdict) = self.ternary_construction_receiver_proof(proof, tokens, end, depth) {
            return verdict;
        }
        // A **union** result (`function make(): Box | Other`) is decided by its
        // constituents, before the single-body path — which cannot express one
        // and would otherwise fall back to the body's `return`.
        if let Some(verdict) = self.union_call_receiver_proof(proof, tokens, end, depth) {
            return verdict;
        }
        // A **written composite result** the union reader does not own — an
        // intersection, and a conditional type whose value is its else arm —
        // is read from the same annotation by the written-type twin of the
        // identity axis's reader
        // (`R0-MEMBER-FACTORY-EXPRESSION`). Asked before the single-body path
        // for the union's reason: the identity axis places these shapes, so the
        // occurrence scan must classify them the same way.
        if let Some(verdict) = self.written_type_receiver_verdict(proof, tokens, end, depth) {
            return verdict;
        }
        // A **member read of a union value** (`function makeHolder(): Holder |
        // OtherHolder; makeHolder().box.run()`) is decided by the member's own
        // declaration in **every** constituent, before the single-body path —
        // which cannot express the union, and whose lexical fallback would
        // otherwise place the access on the first same-named declaration and
        // drop it from the other constituents' sets
        // (`R0-MEMBER-RECEIVER-UNION-CARET`).
        if let Some(verdict) = self.union_member_read_receiver_proof(proof, tokens, end, depth) {
            return verdict;
        }
        match self.value_type_body_identity(proof.file, tokens, end, depth) {
            Some((path, identity, side)) => self.body_verdict(proof, &path, identity, side),
            None => self
                .call_result_shape_verdict(proof, tokens, end, depth)
                .unwrap_or(Receiver::Unprovable),
        }
    }

    /// How a **named** type body a value-flow expression produces relates to the
    /// member's own body: the member's own body on the side the expression reads
    /// is [`Receiver::Same`]; a body that provably cannot carry the member is
    /// [`Receiver::Different`]; one that might inherit it, and one the table
    /// cannot read, are [`Receiver::Unprovable`].
    ///
    /// The proof of "provably cannot carry it" is the declaration's own header,
    /// exactly as [`other_type_body_proof`] reads it: a body with no
    /// `extends`/`implements` clause can only carry the member by declaring it,
    /// and a body that declares its own member of the name shadows any inherited
    /// one. A declared **heritage clause** is not followed here, so it keeps
    /// failing closed.
    pub(super) fn body_verdict(
        &self,
        proof: &MemberProof<'_>,
        path: &std::path::Path,
        identity: TextRange,
        side: Side,
    ) -> Receiver {
        if path == proof.declaring.path && identity == proof.class.identity {
            return Receiver::Same(side);
        }
        let module = match path == proof.file.path {
            true => Arc::clone(proof.file),
            false => match self.graph.load(path) {
                Some(module) => module,
                None => return Receiver::Unprovable,
            },
        };
        let Some(body) = type_bodies(&module)
            .into_iter()
            .find(|candidate| candidate.identity == identity)
        else {
            return Receiver::Unprovable;
        };
        let tokens = self.tokens(&module);
        let text = module.document.text();
        match type_body_heritage(&module, &tokens, text, body.name_range) {
            Some(false) => Receiver::Different,
            Some(true) => match body
                .children
                .iter()
                .any(|child| child.name == proof.member.name)
            {
                true => Receiver::Different,
                false => Receiver::Unprovable,
            },
            None => Receiver::Unprovable,
        }
    }

    /// Whether the `this` token at `index` provably denotes the member's own
    /// type body as its receiver.
    ///
    /// `this` is bound by the **innermost** enclosing body that establishes one,
    /// not by the declaring type body's span: a nested
    /// class's method, an object literal's method and a plain function all give
    /// `this` their own meaning, and only the member's own body — a method, a
    /// field initializer, a getter, a static method — gives it the member's
    /// instance. The walk outward from the token skips the groups that do not
    /// establish one (parenthesised expressions and argument lists, brackets,
    /// bare blocks, `static { … }` blocks, arrow bodies and arrow parameter
    /// lists, and the **object literal** itself — see below) and decides at the
    /// first group that does ([`Self::this_group`]): the member's own body is
    /// [`Receiver::Same`], a body the layer can prove belongs to something else
    /// is [`Receiver::Different`], and anything it cannot read — a class whose
    /// heritage clause it cannot follow — fails closed.
    ///
    /// An object literal binds `this` only inside its **methods and accessors**,
    /// and the walk reaches those before the literal: their body and parameter
    /// list are groups of their own, answered by the function-like arm with the
    /// literal as the owner. Reaching the literal group therefore means the
    /// `this` sits in a position the literal does not bind — a property value
    /// (an arrow's expression body included), a computed key, a spread — where
    /// `this` belongs to whatever encloses the literal, exactly as an arrow's
    /// does. Treating the literal as transparent there is what keeps an arrow
    /// property's `this.run()` in the member's set, while the literal's own members
    /// keep answering [`Receiver::Different`] through the arm below.
    fn this_receiver_proof(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        index: usize,
    ) -> Receiver {
        let text = proof.file.document.text();
        // The member's own body brace, when this file carries the declaration:
        // in another file the walk can only ever reach a *subclass* of it
        // ([`Self::heritage_verdict`]), because no other body's brace is the
        // member's.
        let body = match proof.file.path == proof.declaring.path {
            true => match type_body_body_brace(tokens, proof.class) {
                // Without the body's own brace nothing tells the member's body
                // from any other: refuse rather than guess in either direction.
                Some(body) => Some(body),
                None => return Receiver::Unprovable,
            },
            false => None,
        };
        let mut at = index;
        for _ in 0..GROUP_DEPTH {
            let Some(open) = enclosing_group(tokens, at) else {
                return Receiver::Unprovable;
            };
            match this_group(tokens, text, open, &proof.file.braces) {
                // A group that establishes no `this` of its own, the object
                // literal included: the literal's binding members are answered
                // before the walk gets here (see the method's documentation).
                ThisGroup::Transparent | ThisGroup::ObjectLiteral => at = open,
                // A brace the CST could not place proves no owning body: the
                // walk refuses rather than answer the group around it.
                ThisGroup::Unknown => return Receiver::Unprovable,
                ThisGroup::TypeBody { .. } => {
                    // The side comes from the class element the walk arrived
                    // through: `static { … }` and a static field initializer
                    // bind the class's own `this`, every other element the
                    // instance's. An element whose side cannot be read fails
                    // closed rather than answering the first same-named member
                    // (`R0-MEMBER-THIS-STATIC-SCOPE`).
                    let Some(side) = class_element_head(tokens, open, at)
                        .and_then(|head| element_head_side(tokens, text, head, at))
                    else {
                        return Receiver::Unprovable;
                    };
                    if body == Some(open) {
                        return Receiver::Same(side);
                    }
                    return self.heritage_verdict(proof, proof.file, tokens, open, side);
                }
                // `this` inside a function-like body or parameter list belongs
                // to that construct: the group that declares the construct is
                // its owner, and `this` is the owner's receiver.
                ThisGroup::FunctionLike => {
                    let Some(owner) = enclosing_group(tokens, open) else {
                        // A top-level plain function: `this` is dynamic there.
                        return Receiver::Different;
                    };
                    if !matches!(
                        this_group(tokens, text, owner, &proof.file.braces),
                        ThisGroup::TypeBody { .. }
                    ) {
                        // A method of an object literal, and a function declared
                        // inside another function or block, bind `this` to
                        // something that is not the member's instance.
                        return Receiver::Different;
                    }
                    let Some(side) = class_element_head(tokens, owner, open)
                        .and_then(|head| element_head_side(tokens, text, head, open))
                    else {
                        return Receiver::Unprovable;
                    };
                    if body == Some(owner) {
                        return Receiver::Same(side);
                    }
                    return self.heritage_verdict(proof, proof.file, tokens, owner, side);
                }
            }
        }
        Receiver::Unprovable
    }

    /// Whether the declaration of the receiver name `written` in the proof's
    /// file proves the receiver's type is the member's own body: an explicit
    /// annotation (`b: Box`, `const b: Box = …`) or a construction initializer
    /// (`const b = new Box()`). Both are read off the declaration's own tokens,
    /// so the proof never leaves the file's text, and the initializer may name
    /// one further declaration (`const b = box` with `box: Box`), bounded by
    /// [`Self::expression_is_type_body`]'s depth.
    ///
    /// A **property spelling** (`makeHolder().box`) is no name a scope
    /// declares: its receiver is the member read of the value-flow head, and
    /// [`Self::value_receiver_proof`] decides it — the first same-named
    /// declaration is never the answer
    /// (`R0-MEMBER-RECEIVER-UNION-CARET`).
    fn declared_receiver_proof(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        start: usize,
        written: &str,
    ) -> Receiver {
        if is_property_access(tokens, start) {
            return Receiver::Unprovable;
        }
        let Some(declaration) =
            self.declaration_token_index(proof.file, tokens, written, tokens[start].range.start())
        else {
            return Receiver::Unprovable;
        };
        match self.declaration_annotation_is_type_body(proof, tokens, declaration) {
            Receiver::Unprovable => {
                self.declaration_initializer_is_type_body(proof, tokens, declaration, 0)
            }
            proven => proven,
        }
    }

    /// The index of the token that declares `name` in `file` itself, when the
    /// name written at `offset` resolves to a declaration of that file.
    pub(super) fn declaration_token_index(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        name: &str,
        offset: TextPosition,
    ) -> Option<usize> {
        let AnchorTarget::Local { path, name_range } = self.anchor_target(file, name, offset)?
        else {
            return None;
        };
        if path != file.path {
            return None;
        }
        tokens.iter().position(|token| token.range == name_range)
    }

    /// Whether the annotation that follows the declaration's name token is the
    /// member's own type body (`b: Box`). An annotation names an **instance**:
    /// the value it types is a construction of the body, never the body's static
    /// side — except for the one annotation form that flips the side, `typeof C`,
    /// which is the class object itself (`R0-MEMBER-THIS-STATIC-SCOPE`).
    ///
    /// Reading `typeof C` as an instance would be worse than a miss: the access
    /// would be *proved* to read the other side and **excluded**, leaving a
    /// stale spelling behind — the partial edit this rule exists to prevent.
    pub(super) fn declaration_annotation_is_type_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        declaration: usize,
    ) -> Receiver {
        let text = proof.file.document.text();
        if let Some((_, end)) = annotation_typeof_chain(tokens, text, declaration) {
            return with_side(
                self.type_chain_is_type_body(proof, tokens, end),
                Side::Static,
            );
        }
        let Some((_, end)) = declaration_annotation(tokens, text, declaration) else {
            return Receiver::Unprovable;
        };
        with_side(
            self.type_chain_is_type_body(proof, tokens, end),
            Side::Instance,
        )
    }

    /// Whether the declaring file's document-symbol fallback can place a
    /// same-named token at `range` at all: the token's own member body proves a
    /// side and the file declares the name on it there, or the token sits in no
    /// member body and the file declares the name on one side only.
    ///
    /// When it cannot, the access may still be a use of the member — a `super`
    /// or inherited receiver this model does not follow reads a body it cannot
    /// name — and the declaring file's historical lexical rule may not answer
    /// it: the rename **fails closed** instead
    /// (`R0-MEMBER-THIS-STATIC-SCOPE`). Refusing here is what keeps the rule
    /// "exclude only a spelling proved to name the other side" honest: an
    /// access that only *defaults* to a side is no proof.
    pub(super) fn member_fallback_cannot_place(
        &self,
        proof: &MemberProof<'_>,
        range: TextRange,
    ) -> bool {
        let enclosing = self.enclosing_member_side(proof.file, range.start());
        let members = self.member_candidates(proof.file, &proof.member.name);
        !members.iter().any(|(body, _, side)| {
            member_fallback_places(body.identity, *side, &enclosing, &members)
        })
    }

    /// Whether the initializer of the declaration whose name token is at
    /// `declaration` provably produces the member's own type body
    /// (`const b = new Box()`).
    fn declaration_initializer_is_type_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        declaration: usize,
        depth: usize,
    ) -> Receiver {
        let Some(end) = declaration_initializer(tokens, proof.file.document.text(), declaration)
        else {
            return Receiver::Unprovable;
        };
        self.receiver_expression_is_type_body(proof, tokens, end, depth)
    }

    /// Whether the expression whose last token is `end` provably **produces**
    /// the member's type body: `new Box()`, `new ns.Box()`, the body's own name,
    /// or a bare name whose own declaration proves its type. `depth` bounds the
    /// declaration chain (`const a = b` with `b: Box` is one step; a cycle of
    /// aliases stops at [`Self::EXPRESSION_DEPTH`]).
    pub(super) fn expression_is_type_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Receiver {
        let text = proof.file.document.text();
        if tokens
            .get(end)
            .is_some_and(|token| token.kind == TokenKind::RParen)
        {
            // A construction `new C(…)`: only the `new` form produces the body,
            // and it produces an **instance** of it.
            let Some(callee) = new_callee_end(text, tokens, end) else {
                return Receiver::Unprovable;
            };
            return with_side(
                self.type_chain_is_type_body(proof, tokens, callee),
                Side::Instance,
            );
        }
        match self.type_chain_is_type_body(proof, tokens, end) {
            Receiver::Unprovable => {}
            // A bare type **name** in value position is the body's static side
            // (`const c = C`), while the declared value of a construction or an
            // annotation is its instance (`R0-MEMBER-THIS-STATIC-SCOPE`).
            proven => return with_side(proven, Side::Static),
        }
        if depth >= Self::EXPRESSION_DEPTH || tokens[end].kind != TokenKind::Ident {
            return Receiver::Unprovable;
        }
        let written = token_text(text, tokens[end].range);
        let Some(declaration) =
            self.declaration_token_index(proof.file, tokens, written, tokens[end].range.start())
        else {
            return Receiver::Unprovable;
        };
        match self.declaration_annotation_is_type_body(proof, tokens, declaration) {
            Receiver::Unprovable => {
                self.declaration_initializer_is_type_body(proof, tokens, declaration, depth + 1)
            }
            proven => proven,
        }
    }

    /// Whether the expression ending at `end` produces the member's own type
    /// body **as a receiver**: [`Self::expression_is_type_body`] plus the
    /// **value-flow** family (`const b = make();`, `const b = (make());`,
    /// `const b = h.box;`) — the shapes a receiver read may sit on but the
    /// export routes must not read (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`).
    ///
    /// The two questions are deliberately separate. `expression_is_type_body` is
    /// also the value-export predicate's own reader, where a **call's result**
    /// is exactly the shape the batch-4 arbitration refuses to read
    /// (`N13`–`N15` in `member_value_export_safety`: a class field holding a
    /// call must not fire the route), so widening it there would refuse renames
    /// the reference answers as local.
    fn receiver_expression_is_type_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Receiver {
        let value_flow = tokens.get(end).map(|token| token.kind) == Some(TokenKind::RParen)
            || receiver_value_end(tokens, end) != end
            || matches!(
                identifier_chain(tokens, end),
                Some((start, last)) if (last - start) / 2 + 1 == 2
            );
        if value_flow {
            match self.value_receiver_proof(proof, tokens, end, depth) {
                // An unprovable value-flow expression falls through to the arms
                // the receiver proof answered before this package.
                Receiver::Unprovable => {}
                proven => return proven,
            }
        }
        self.expression_is_type_body(proof, tokens, end, depth)
    }

    /// Whether the **value or type source** of the object binding pattern that
    /// binds `key` provably reads the member's own type body: the declarator's
    /// initializer (`const { m } = new Box()`, `const { m } = box` with
    /// `box: Box`), or the parameter's type annotation
    /// (`function f({ m }: Box)`) — the shapes [`destructured_key`] reads. A
    /// pattern whose source cannot be read ([`PatternSource::Unreadable`]) is
    /// [`Receiver::Unprovable`], never silently dropped.
    pub(super) fn destructured_source_is_type_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        key: &DestructuredKey,
    ) -> Receiver {
        match &key.source {
            PatternSource::Declarator {
                annotation: Some((_, end)),
                ..
            }
            | PatternSource::Parameter {
                annotation: (_, end),
            } => with_side(
                self.type_chain_is_type_body(proof, tokens, *end),
                Side::Instance,
            ),
            PatternSource::Declarator {
                receiver_end: Some(end),
                ..
            } => self.receiver_expression_is_type_body(proof, tokens, *end, 0),
            // A pattern with no readable value or type source: its key may be a
            // use of the member, so the rename fails closed rather than answer
            // an edit set that may leave it stale.
            PatternSource::Declarator { .. } | PatternSource::Unreadable => Receiver::Unprovable,
        }
    }

    /// How the declaring module's export named `name` relates to the member's
    /// type body ([`Self::exports_type_body`]).
    pub(super) fn exported_type_body(&self, proof: &MemberProof<'_>, name: &str) -> Receiver {
        self.exports_type_body(proof.declaring, name, proof.class)
    }

    /// Whether the declaring file exports `name` as exactly the member's type
    /// body. A namespace alias names the body's **static** side
    /// (`ns.Box.member`), exactly like the body's own name.
    fn exports_type_body(
        &self,
        declaring: &Arc<LoadedModule>,
        name: &str,
        class: &Symbol,
    ) -> Receiver {
        match self.graph.resolve_export(&declaring.path, name) {
            Some(resolved)
                if !resolved.module_target
                    && resolved.path == declaring.path
                    && resolved.name_range == class.name_range =>
            {
                Receiver::Same(Side::Static)
            }
            _ => Receiver::Unprovable,
        }
    }
}
