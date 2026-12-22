//! The **member spelling** axis: which tokens of a file spell a member.
//!
//! [`collect_member_spellings`] walks a file's token run once and asks
//! [`member_spelling`] about every identifier; the answer is a
//! [`MemberSpelling`](super::model::MemberSpelling) — the member's own
//! declaration, a proven access (a [`ClassBindings`](super::model::ClassBindings)
//! lookup of the receiver's declared type, an object-literal receiver, a `this`
//! receiver), an object-pattern key, a string key, or `Undecided` with the
//! fallback the caller asked for. The key readers
//! ([`object_literal_property_name`], [`destructured_key`],
//! [`parameter_pattern_source`], [`declarator_pattern_source`],
//! [`string_key_identifier`], [`string_key_range`], [`string_content`]) live
//! here because a key is a spelling: it names the member and possibly a local.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`type_syntax`](super::type_syntax),
//! [`declaration_lookup`](super::declaration_lookup),
//! [`proof`](super::proof), [`value_shape`](super::value_shape).

use super::{
    ClassBindings, DestructuredKey, EditShape, MemberProof, MemberScan, MemberSpelling, Navigation,
    ObjectLiteralContext, Occurrence, PatternSource, Receiver, Role, Side, Undecided,
    UnprovableMemberUse,
    contextual::has_omitted_receiver,
    declaration_lookup::member_at_token,
    model::spelling_of_side,
    tokens::{
        enclosing_group, in_package_header, is_property_access, matching_group_end, member_side,
        receiver_end, receiver_is_value_flow, rendered_location, token_text,
    },
    type_annotation::annotation_chain,
    type_annotation::declarator_source,
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::scope::binding_at;
use crate::analysis::symbol::Symbol;
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;
use std::sync::Arc;

mod string;

pub(super) use self::string::{string_key_identifier, string_key_range};

/// One clause of the **member-spelling axis**: the spelling it claims, and the
/// reader that decides it ([`SpellingClause::reader`]).
///
/// The axis is the entry [`Navigation::member_spelling`] plus the ordered
/// registry [`SPELLING_CLAUSES`], and the entry **walks that array**: a clause's
/// position in it is the order the entry asks it in, and nothing else.
/// [`SpellingClause::reader`] is an exhaustive match naming the reader each
/// variant runs, so "which spelling is decided by which reader" is one table.
/// `tests/architecture/layer_guard.rs` pins the registry's length, so adding a spelling
/// is an explicit edit of that literal.
///
/// The clauses are deliberately **not** merged. Each is a different spelling with
/// its own earned divergence: a string key's range strips the quotes and reads
/// the receiver's side (`R0-MEMBER-THIS-STATIC-SCOPE`), a member declaration
/// token belongs to the body that declares it (`R0-MEMBER-OCCURRENCE-SCOPE`), an
/// access this layer cannot place keeps the declaring file's historical lexical
/// rule while every other file fails closed, and a pattern key never had a
/// lexical rule to fall back to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpellingClause {
    /// `x['m']`: the member's name is the string's **content**, so the range the
    /// rename rewrites strips the quotes, and the receiver's side decides exactly
    /// as it does for a dotted access (`R0-MEMBER-THIS-STATIC-SCOPE`).
    StringKey,
    /// The member's **own declaration token** inside a type body: this member's
    /// token joins the set, another body's is that other member's
    /// (`R0-MEMBER-OCCURRENCE-SCOPE`).
    MemberDeclaration,
    /// A **property access** `receiver.name`, classified by what its receiver
    /// proves (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`,
    /// `R0-MEMBER-UNSHIELDED-ACCESS-INCONSISTENT-EDIT`).
    PropertyAccess,
    /// An **object literal's key** whose literal has a written context of the
    /// member's owning type: `const value: Count = { payment: 0 }`, and a
    /// provable field re-assignment (`this.value = { payment: 1 }`) — the key
    /// spells the class's member rather than the literal's inferred shape
    ContextualObjectKey,
    /// An **object binding pattern key**: `const { m } = new C()`,
    /// `function f({ m }: Box)`, and the shorthand whose own name the edit has
    /// to keep (`{ m }` → `{ new: m }`).
    DestructuredKey,
}

impl SpellingClause {
    /// The reader that decides this clause — the axis's "which spelling is
    /// decided by which reader", as one exhaustive match over the registry's
    /// variants.
    pub(super) const fn reader(self) -> &'static str {
        match self {
            SpellingClause::StringKey => "string_key_range + access_receiver_proof",
            SpellingClause::MemberDeclaration => "member_at_token + member_side",
            SpellingClause::PropertyAccess => {
                "access_receiver_proof + member_fallback_cannot_place"
            }
            SpellingClause::ContextualObjectKey => {
                "contextual_object_key_context + member identity"
            }
            SpellingClause::DestructuredKey => {
                "destructured_key + destructured_source_is_type_body"
            }
        }
    }
}

/// The member-spelling axis's registry: every clause
/// [`Navigation::member_spelling`] walks, **in the order it walks them**.
///
/// This array is the axis's enumerable form (task N4).
/// `tests/architecture/layer_guard.rs` pins its length, so a new spelling is a new
/// variant, a new [`SpellingClause::reader`] arm, a new walk arm and an explicit
/// edit of that literal.
pub(super) const SPELLING_CLAUSES: &[SpellingClause] = &[
    // A **literal key** must be asked before the string-key clause: that
    // clause owns the `x['m']` access shape and rejects a key's string token as
    // "no spelling", which would hide a quoted object-literal key. The
    // contextual reader claims only a top-level key of a written-context
    // literal and defers every other string token.
    SpellingClause::ContextualObjectKey,
    SpellingClause::StringKey,
    SpellingClause::MemberDeclaration,
    SpellingClause::PropertyAccess,
    SpellingClause::DestructuredKey,
];

/// What one clause answered about a token.
enum SpellingAnswer {
    /// The clause does not claim this token; the walk asks the next clause.
    NotThisSpelling,
    /// The clause claims the token and it is **no spelling of the member**: the
    /// token is not a name of the member at all, and no later clause claims a
    /// shape it could still classify.
    NotASpelling,
    /// The clause claims the token and classifies it.
    Spelling(MemberSpelling),
}

/// Whether the token at `index` is the **property name** of an object literal,
/// an object *type* literal or a destructuring pattern — `{ name: … }`,
/// `{ name() {} }`, `{ get name() {} }` — rather than a value reference.
///
/// A name in that position binds nothing and reads nothing: the shorthand
/// `{ name }` (which *is* a reference, or a binding of its own in a pattern) and
/// the computed `{ [name]: … }` are deliberately not matched, and neither is a
/// name in any other position. The enclosing `{ … }` group is not classified:
/// a non-shorthand name is a property name in an object literal, in an object
/// type and in a binding pattern alike, and a block's `name:` label is no
/// reference to a same-named binding either.
///
/// The three token shapes that look like a key and are **not** one are excluded
/// by asking the owner of each role rather than by reading the neighbouring
/// tokens: a type body's member ([`member_at_token`]), a statement label
/// (`labels`), and a name the **scope** binds (`binding_at`) — a later
/// parameter of a function-like (`function f(a: number, box: number)`) and a
/// later declarator of a multi-declarator statement (`let a = 1, box: number =
/// 2`) both put a `,` before the name and a `:` after it, which is exactly
/// `{ a: 1, box: 2 }`'s key shape. A shape test cannot tell them
/// apart; the scope owner can, and it is the only place the "this token
/// declares a parameter" question is asked.
pub(super) fn object_literal_property_name(
    file: &LoadedModule,
    tokens: &[Token],
    index: usize,
    name: &str,
) -> bool {
    let text = file.document.text();
    if tokens.get(index).map(|token| token.kind) != Some(TokenKind::Ident)
        || token_text(text, tokens[index].range) != name
    {
        return false;
    }
    // A type body's own member declaration token is a member, not a property
    // name: `class Box { run() {} }` reaches this test with the same token
    // shape, and its member resolution owns the token ([`member_at_token`]).
    if member_at_token(file, tokens[index].range.start(), name).is_some() {
        return false;
    }
    // A **declared name** — a function/method/constructor parameter, a catch
    // binding, or a local declarator — is that declaration's own token: it
    // binds a value, so it is no property name however the tokens beside it are
    // spelled.
    if binding_at(&file.scope, tokens[index].range.start()).is_some() {
        return false;
    }
    // A statement label (`outer: for (…) { break outer; }`) is a symbol of its
    // own and the label index owns its token — a block's `name:` is never a
    // property name.
    if file.labels.label_at(tokens[index].range.start()).is_some() {
        return false;
    }
    // A modifier between the separator and the name: `{ get name() {} }`,
    // `{ async name() {} }`, `class C { static name() {} }`.
    let mut before = index;
    while before > 0
        && tokens[before - 1].kind == TokenKind::Ident
        && matches!(
            token_text(text, tokens[before - 1].range),
            "get"
                | "set"
                | "async"
                | "static"
                | "readonly"
                | "declare"
                | "abstract"
                | "override"
                | "public"
                | "private"
                | "protected"
        )
    {
        before -= 1;
    }
    if before == 0
        || !matches!(
            tokens[before - 1].kind,
            TokenKind::LBrace | TokenKind::Comma
        )
    {
        return false;
    }
    match tokens.get(index + 1).map(|token| token.kind) {
        // `{ name: … }` — a property, an object type member and a binding
        // pattern key alike.
        Some(TokenKind::Colon) => true,
        // `{ name(…) … }` — an object-literal method or an object type's
        // method signature. The shape behind the parameter list is what
        // separates a member from a *call*, whose callee is a value reference
        // and which reaches this test whenever a `,` or a block's `{` happens
        // to precede it: `{ pick(); }`, `call(a, pick())`,
        // `const xs = [a, pick()]`, and the first statement of any body.
        Some(TokenKind::LParen | TokenKind::Lt) => member_shape_follows(tokens, index),
        _ => false,
    }
}

/// Whether the member token at `index` is followed by a member shape rather
/// than by a call terminator: the parameter list after the name — directly or
/// behind a generic parameter list — is closed by `)` and then either opened by
/// a body block (`{ run() {} }`) or annotated with a return type
/// (`{ run(): void }`, the object-type method signature).
///
/// A call leaves a terminator after `)`: `;`, `,`, `)`, `]` or a block's `}`.
/// Requiring a member shape is what keeps a call's callee a value reference.
fn member_shape_follows(tokens: &[Token], index: usize) -> bool {
    let mut cursor = index + 1;
    if tokens.get(cursor).map(|token| token.kind) == Some(TokenKind::Lt) {
        // A generic parameter list may nest (`run<Map<string, number>>()`), and
        // the lexer closes more than one level with a single token.
        let mut depth = 0i64;
        loop {
            let Some(token) = tokens.get(cursor) else {
                return false;
            };
            cursor += 1;
            match token.kind {
                TokenKind::Lt => depth += 1,
                TokenKind::Gt => depth -= 1,
                TokenKind::GtGt => depth -= 2,
                TokenKind::GtGtGt => depth -= 3,
                _ => {}
            }
            if depth <= 0 {
                break;
            }
        }
    }
    if tokens.get(cursor).map(|token| token.kind) != Some(TokenKind::LParen) {
        return false;
    }
    let Some(close) = matching_group_end(tokens, cursor) else {
        return false;
    };
    matches!(
        tokens.get(close + 1).map(|token| token.kind),
        Some(TokenKind::LBrace | TokenKind::Colon)
    )
}

/// The **object binding pattern key** at `index`, when the token spells `name`
/// as a property key of an object pattern rather than as an identifier use:
/// `const { m } = …`, `const { m = 1 } = …`, `const { m: local } = …`,
/// `function f({ m }: Type)`.
///
/// Only a **top-level** pattern key is a member spelling
/// (`R0-MEMBER-PROOF-CONVERGENCE`): the key's own group must be a declarator's
/// own pattern or a parameter's own pattern. A key nested under a property name
/// (`const { a: { m } } = …`) reads a property of the value — a different
/// object, so it is not a candidate at all; a key nested in a list
/// (`const [{ m }] = xs`) and the `of`/`in` head of a `for` loop are candidates
/// whose value source this layer cannot read ([`PatternSource::Unreadable`]):
/// the rename fails closed for them rather than answer an edit set that may
/// leave them stale. An object *literal* key, an import specifier, a computed
/// key and every other shape is not a candidate.
///
/// The **value or type source** the pattern offers is the declarator's
/// initializer or its type annotation, or a parameter's annotation
/// ([`PatternSource`]); a `function f({ m })` parameter, whose key has no
/// source at all, is `None` — an untyped destructuring parameter is `any` to
/// the reference too, so no value or type relates it to a member.
pub(super) fn destructured_key(
    text: &str,
    tokens: &[Token],
    index: usize,
    name: &str,
) -> Option<DestructuredKey> {
    if tokens.get(index)?.kind != TokenKind::Ident || token_text(text, tokens[index].range) != name
    {
        return None;
    }
    if !matches!(
        tokens.get(index.checked_sub(1)?)?.kind,
        TokenKind::LBrace | TokenKind::Comma
    ) {
        return None;
    }
    // The next token decides the shorthand: a `:` makes the key a property name
    // over a separate local (`{ m: local }`), and the edit may rewrite it alone;
    // anything else binds the key's own name (`{ m }`, `{ m = 1 }`), so the
    // edit has to keep that name as the local.
    let shorthand = tokens.get(index + 1)?.kind != TokenKind::Colon;
    let open = enclosing_group(tokens, index)?;
    let close = matching_group_end(tokens, open)?;
    let before = tokens.get(open.checked_sub(1)?)?;
    let source = match before.kind {
        // The key's own group is a parameter's own pattern: its source is the
        // annotation after the list. A pattern **without** one has no value or
        // type source at all, so the key is not a candidate
        // (`function f({ m })`); so is a call's argument list.
        TokenKind::LParen => parameter_pattern_source(tokens, text, close)?,
        // The key's own group is a declarator's own pattern.
        TokenKind::Ident if matches!(token_text(text, before.range), "const" | "let" | "var") => {
            declarator_pattern_source(tokens, text, close)
        }
        // A later element of a list (`function f(a, { m }: Type)`): a parameter
        // only when the group it belongs to is the parameter list itself.
        TokenKind::Comma => match enclosing_group(tokens, open).map(|parent| tokens[parent].kind) {
            Some(TokenKind::LParen) => parameter_pattern_source(tokens, text, close)?,
            _ => PatternSource::Unreadable,
        },
        // A list element (`const [{ m }] = xs`): the element's type is not
        // readable, so the key is a candidate that fails closed.
        TokenKind::LBrace | TokenKind::LBracket => PatternSource::Unreadable,
        // A property's value (`const { a: { m } } = …`): the key reads a
        // property of the value, a different object — not a spelling of the
        // member at all. So is every other shape (an import specifier list, a
        // computed key, an assignment pattern).
        _ => return None,
    };
    Some(DestructuredKey { shorthand, source })
}

/// A **pattern shorthand's shape**, shared by the two readers that split the
/// shape's two ownerships by their **scope**: [`destructured_shorthand_key`]
/// (`const { m } = …`, the key *binds* the local) and
/// [`assignment_pattern_shorthand`] (`({ m } = o)`, the key *assigns* to one).
///
/// The question here is only *which token and which brace*: the token at `index`
/// spells `name`, sits where a shorthand can sit — a `{`/`,` before it and no `:`
/// after it, since a `:` makes the key a property name over a separate target
/// (`{ m: local }`) — and its own group is a **brace**, not an array element's
/// `[` (`const [a, m] = xs` has the same `,` before it but spells a plain
/// binding, and expanding it would write `[a, m: renamed]`). The brace's index
/// is the answer, so both readers ask their **position** and **scope** questions
/// about the very same group and cannot disagree about the shape underneath
/// them.
///
/// Deliberately independent of the pattern's **value or type source**: that
/// source is what [`destructured_key`] needs to decide *membership* (the member
/// direction), not the shape of a local rename. Reading it here made a pattern
/// whose annotation is not a bare identifier chain
/// (`function f(a, { m = 1 }: { m?: number } = {})`, `: {}`, an unannotated
/// parameter) answer `false` and fall through to a plain replacement, which
/// rewrote the **property key** and produced `{ renamed = 1 }`: the applied text
/// no longer reads `m`, and the reference reports `TS2339` on it (
/// boundary; measured on DevEco 26.0.0.851, whose `prefixText` there is `box: `).
fn shorthand_pattern_group(
    text: &str,
    tokens: &[Token],
    index: usize,
    name: &str,
) -> Option<usize> {
    if tokens.get(index).map(|token| token.kind) != Some(TokenKind::Ident)
        || token_text(text, tokens[index].range) != name
    {
        return None;
    }
    if !matches!(
        index
            .checked_sub(1)
            .and_then(|before| tokens.get(before))
            .map(|token| token.kind),
        Some(TokenKind::LBrace | TokenKind::Comma)
    ) {
        return None;
    }
    if tokens.get(index + 1).map(|token| token.kind) == Some(TokenKind::Colon) {
        return None;
    }
    let open = enclosing_group(tokens, index)?;
    (tokens.get(open).map(|token| token.kind) == Some(TokenKind::LBrace)).then_some(open)
}

/// Whether the token at `index` is a **shorthand object binding pattern key**:
/// the key of `const { m } = …` / `function f({ m }: T)` that binds the local
/// `m` without spelling a separate target. Renaming the local then has to keep
/// the key the token also spells (`m: new_name`), so this is the pattern half
/// of the local direction ([`Navigation::local_shorthand`]).
///
/// The shape reader is [`shorthand_pattern_group`]'s; the two halves here are
/// what a shape cannot answer. The **position half**
/// ([`enclosing_group_is_binding_pattern`]) keeps the same `{`/`, name`
/// neighbourhood from matching a **block**: a multi-declarator statement inside
/// any brace scope (`function f() { let a = 1, box = 2; }`, a bare block, a
/// `case` body, a `static` block, a `catch` body) stays a plain replacement,
/// because expanding it would write `let a = 1, box: renamed = 2;` — bad code
/// the reference rejects (`TS2304`). The **scope** answers the last question a
/// neighbourhood test cannot: the key is a name this scope **binds**
/// ([`binding_at`]), while an object literal's value read is not — so this never
/// fires for the literal shape [`Navigation::object_literal_shorthand_value`]
/// owns, and never for an assignment target
/// ([`assignment_pattern_shorthand`]'s side of the same shape).
///
/// A keyed pattern (`const { m: local } = …`) spells its target separately and
/// answers `false`, as does every non-pattern token.
pub(super) fn destructured_shorthand_key(
    file: &LoadedModule,
    tokens: &[Token],
    index: usize,
    name: &str,
) -> bool {
    let text = file.document.text();
    let Some(open) = shorthand_pattern_group(text, tokens, index, name) else {
        return false;
    };
    enclosing_group_is_binding_pattern(text, tokens, open)
        && binding_at(&file.scope, tokens[index].range.start()).is_some()
}

/// Whether the `{`/`[` group opened at `open` is a **binding pattern** rather
/// than a block or a body — the position half of
/// [`destructured_shorthand_key`], and the reason the `{`/`, name`
/// neighbourhood alone is ambiguous.
///
/// The classes are [`destructured_key`]'s own `before` classes — a parameter
/// list's `(` (`function f({ m })`, `catch ({ m })`, `([a, m]) => …`), a
/// declarator keyword (`const { m } = …`, `for (const [a, m] of xs)`), and a
/// later element of a list whose group is itself a pattern
/// (`function f(a, { m })`, `for (const [a, { m }] of xs)`) — plus a property's
/// value (`const { a: { m } } = o`), which is a pattern only while the group it
/// nests in is one.
///
/// That last rule is what a purely local reading cannot express, and why the
/// recursion is here. A `case`/label body also follows a `:`
/// (`switch (x) { case 1: { let a = 1, box = 2; } }`) — its parent brace is the
/// switch body, whose own position is a `)`-preceded block. A function/arrow
/// body follows `)`, a bare block follows nothing, `;` or another brace, and
/// `try`/`else`/`do`/`finally`/`static`/a namespace name follow an identifier
/// that is no declarator keyword: none of them reach a pattern class, so none of
/// them expands a multi-declarator statement (`let a = 1, box = 2;`) into
/// `box: renamed = 2` — bad code the reference rejects with `TS2304`.
fn enclosing_group_is_binding_pattern(text: &str, tokens: &[Token], open: usize) -> bool {
    if !matches!(
        tokens.get(open).map(|token| token.kind),
        Some(TokenKind::LBrace | TokenKind::LBracket)
    ) {
        return false;
    }
    let Some(before) = open.checked_sub(1).and_then(|index| tokens.get(index)) else {
        return false;
    };
    match before.kind {
        TokenKind::LParen => true,
        TokenKind::Ident => matches!(token_text(text, before.range), "const" | "let" | "var"),
        TokenKind::Comma => {
            enclosing_group(tokens, open).is_some_and(|parent| match tokens[parent].kind {
                TokenKind::LParen => true,
                TokenKind::LBrace | TokenKind::LBracket => {
                    enclosing_group_is_binding_pattern(text, tokens, parent)
                }
                _ => false,
            })
        }
        TokenKind::Colon | TokenKind::LBracket | TokenKind::LBrace => enclosing_group(tokens, open)
            .filter(|parent| {
                matches!(
                    tokens[*parent].kind,
                    TokenKind::LBrace | TokenKind::LBracket
                )
            })
            .is_some_and(|parent| enclosing_group_is_binding_pattern(text, tokens, parent)),
        _ => false,
    }
}

/// Whether the token at `index` is the **target half of a destructuring
/// assignment's shorthand**: the `m` of `({ m } = o)`, `({ a: { m } } = o)`,
/// `[a, { m }] = xs`, `for ({ m } of xs)` and `for ({ m } in o)`.
///
/// The assignment target is the *other side* of [`destructured_shorthand_key`]
/// on the same token: `const { m } = o` **binds** `m` while `({ m } = o)`
/// assigns to a local that already exists, so the two shapes share one
/// declaration-syntax position and differ in exactly one fact — the scope that
/// owns the name. That is why the two readers are the two answers of one
/// question and are asked together ([`Navigation::local_shorthand`]): both
/// spell the property key beside the local's own name, so renaming the local
/// has to keep the key (`{ m: new_name }`) and a plain single-token rewrite
/// would rename the **property** instead.
///
/// The three halves are [`destructured_shorthand_key`]'s, in its order:
///
/// * **shape** — [`shorthand_pattern_group`], the *shared* reader: a `{`/`,`
///   before the name, no `:` after it, and a **brace** as the name's own group,
///   so both readers are handed the very same group to ask about;
/// * **position** ([`assignment_target_group`]) — that group sits where a
///   pattern sits and is closed by an assignment target (`=`) or by the
///   `of`/`in` of an iteration statement, which is what keeps a value literal
///   (`const o = { m }`) and a default's own value (`({ a = { m } } = o)`) out;
/// * **scope** — the *inverse* of [`destructured_shorthand_key`]'s
///   [`binding_at`] question: an assignment target declares nothing, so no
///   scope binds this token. A binding pattern's key (`const { m } = o`,
///   `function f({ m } = {})`) is bound and answers `false` here, exactly as an
///   assignment target answers `false` there.
pub(super) fn assignment_pattern_shorthand(
    file: &LoadedModule,
    tokens: &[Token],
    index: usize,
    name: &str,
) -> bool {
    let text = file.document.text();
    let Some(open) = shorthand_pattern_group(text, tokens, index, name) else {
        return false;
    };
    assignment_target_group(text, tokens, open)
        && binding_at(&file.scope, tokens[index].range.start()).is_none()
}

/// Whether the `{ … }` group opened at `open` is the **target of a
/// destructuring assignment** — the position half of
/// [`assignment_pattern_shorthand`].
///
/// Both ends of the group have to say so. Its **position** has to be a
/// pattern's: the classes are [`destructured_key`]'s own `before` classes (a
/// `(` — an enclosing pattern, the assignment's own parenthesis or a parameter
/// list — a declarator's `{`/`[`, a later comma-separated element, and a
/// property's `:` in `({ a: { m } } = o)`). A `=`-preceded group is left out on
/// purpose: `({ a = { m } } = o)`'s `{ m }` is the **default value** of `a`, a
/// value literal rather than a target, and so is every group a call's
/// parenthesis, a `return` or an initializer introduces.
///
/// Its **right edge** then has to close it into one: after the group and the
/// `)`/`]`/`}` of every pattern it nests in, `=` assigns into it
/// (`({ m } = o)`, `[a, { m }] = xs`) and the `of`/`in` of an iteration
/// statement iterates it (`for ({ m } of xs)`). Those are the only two ways a
/// pattern position is reached without a declaration, and neither `==`/`===`
/// nor `=>` is the `=` token, so a value beside a comparison keeps its
/// literal reading.
fn assignment_target_group(text: &str, tokens: &[Token], open: usize) -> bool {
    if tokens.get(open).map(|token| token.kind) != Some(TokenKind::LBrace) {
        return false;
    }
    let Some(close) = matching_group_end(tokens, open) else {
        return false;
    };
    if !matches!(
        open.checked_sub(1)
            .and_then(|before| tokens.get(before))
            .map(|token| token.kind),
        Some(
            TokenKind::LParen
                | TokenKind::LBracket
                | TokenKind::LBrace
                | TokenKind::Comma
                | TokenKind::Colon
        )
    ) {
        return false;
    }
    let mut after = close + 1;
    while matches!(
        tokens.get(after).map(|token| token.kind),
        Some(TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace)
    ) {
        after += 1;
    }
    match tokens.get(after).map(|token| token.kind) {
        Some(TokenKind::Eq) => true,
        Some(TokenKind::Ident) => matches!(token_text(text, tokens[after].range), "of" | "in"),
        _ => false,
    }
}

/// The source of a pattern that is a **parameter's own** pattern: the
/// annotation after the parameter list (`function f({ m }: Type)`). `None`
/// when there is none — an untyped destructuring parameter is `any` to the
/// reference too, so its key cannot name the member and the rename neither
/// edits nor refuses it.
fn parameter_pattern_source(tokens: &[Token], text: &str, close: usize) -> Option<PatternSource> {
    let annotation = annotation_chain(tokens, text, close + 1)?;
    Some(PatternSource::Parameter { annotation })
}

/// The source of a pattern that is a **declarator's own** pattern: the
/// initializer after `=` (`const { m } = new Box()`), the annotation after `:`
/// (`const { m }: Box = …`), or both. A declarator with neither is the `of`/`in`
/// head of a `for` loop — its key binds an element of an iterable whose element
/// type this layer does not model — so the key is a candidate that **fails
/// closed** rather than one silently dropped.
fn declarator_pattern_source(tokens: &[Token], text: &str, close: usize) -> PatternSource {
    let (receiver_end, annotation) = declarator_source(tokens, text, close + 1);
    if receiver_end.is_none() && annotation.is_none() {
        return PatternSource::Unreadable;
    }
    PatternSource::Declarator {
        receiver_end,
        annotation,
    }
}

impl<'a> Navigation<'a> {
    /// Collect one file's same-named member spellings into `scan`: the uses this
    /// layer proves, and the first spelling it cannot decide (see
    /// [`Self::member_spelling`]).
    pub(super) fn collect_member_spellings(
        &self,
        scan: &mut MemberScan,
        proof: &MemberProof<'_>,
        name: &str,
        fallback: Undecided,
    ) {
        let text = proof.file.document.text();
        let tokens = self.tokens(proof.file);
        for (index, _) in tokens.iter().enumerate() {
            if in_package_header(proof.file, tokens[index].range) {
                continue;
            }
            let Some(spelling) = self.member_spelling(&tokens, index, name, proof, fallback) else {
                continue;
            };
            match spelling {
                MemberSpelling::Member {
                    range,
                    preserve_local,
                    declaration,
                } => {
                    // Another file's **member declaration token** is read
                    // through that file's own token approximation, which
                    // answers the *first* same-named member
                    // (`R0-MEMBER-OCCURRENCE-SCOPE`). The token is only this
                    // member's when that approximation resolves to it **in the
                    // declaring file**: a member's identity is a range inside
                    // its own file, so a same-named member of another body in
                    // another file can share it byte for byte
                    // (`class A { run() {} }` / `class B { run() {} }`), and the
                    // identity test alone would fold that other body's member
                    // into this one's set.
                    if declaration
                        && (proof.file.path != proof.declaring.path
                            || !self
                                .member_declaration_is_member(proof, &tokens, text, range, name))
                    {
                        continue;
                    }
                    scan.uses.push(Occurrence {
                        uri: proof.file.uri.clone(),
                        range,
                        role: Role::Use,
                        renamable: true,
                        text: name.to_string(),
                        edit: EditShape::of_key(preserve_local),
                    });
                }
                MemberSpelling::Undecided { range } => {
                    if scan.unprovable.is_none() {
                        scan.unprovable = Some(UnprovableMemberUse {
                            location: rendered_location(proof.file, range),
                        });
                    }
                }
                // A token proved to name another symbol: neither an edit nor a
                // refusal, in this file and in every other.
                MemberSpelling::Excluded => {}
                // Only the declaring file's own scan produces the lexical
                // fallback, and that scan reads its uses through
                // [`Self::scan_file`]; nothing to collect here.
                MemberSpelling::LexicalRule => {}
            }
        }
    }

    /// The **member spelling** the token at `index` of the proof's file is, if
    /// it is one: the same name written as a type-body member declaration token,
    /// a property access, an object binding pattern key or a string-key access,
    /// with what this layer can prove about the value or type the spelling reads
    /// (see [`MemberSpelling`]).
    ///
    /// The proof is what keeps the classification honest: a property access counts as the
    /// member only when its receiver is provably the member's own type body
    /// ([`Self::receiver_proof`]) — `this.m` inside the body, `new C().m`,
    /// `C.m`, `new ns.C().m`, or a receiver whose own declaration proves its type
    /// (`b.m` with `b: C`, `const b = new C()`). An access this layer cannot
    /// prove is **not** swallowed into the member's set; `fallback` decides what
    /// becomes of it (see [`Undecided`]), and an access whose receiver is proved
    /// another symbol is [`MemberSpelling::Excluded`].
    ///
    /// The pattern and string-key spellings follow the same rule — `const { m } =
    /// new C()` and `new C()['m']` join the set — and an undecidable one of those
    /// is [`MemberSpelling::Undecided`] in **every** mode: no lexical rule ever
    /// read them, so an answered rename would leave them stale silently.
    ///
    /// A receiver the layer can prove is **another** symbol
    /// ([`Receiver::Different`]) is [`MemberSpelling::Excluded`]: out of the
    /// edit set *and* out of the refusal, in this file and in every other
    /// (`R0-MEMBER-PROOF-CONVERGENCE`).
    pub(super) fn member_spelling(
        &self,
        tokens: &[Token],
        index: usize,
        name: &str,
        proof: &MemberProof<'_>,
        fallback: Undecided,
    ) -> Option<MemberSpelling> {
        for clause in SPELLING_CLAUSES {
            match self.spelling_clause(*clause, tokens, index, name, proof, fallback) {
                SpellingAnswer::NotThisSpelling => {}
                SpellingAnswer::NotASpelling => {
                    // Only the two clauses whose reader can *reject* a token
                    // shape answer "no spelling": the string key whose content is
                    // not the member's name, and the token that is no pattern
                    // key. The member-declaration and property-access clauses
                    // classify every token they claim.
                    debug_assert!(
                        matches!(
                            *clause,
                            SpellingClause::StringKey | SpellingClause::DestructuredKey
                        ),
                        "the {} clause cannot answer `no spelling`",
                        clause.reader()
                    );
                    return None;
                }
                SpellingAnswer::Spelling(spelling) => return Some(spelling),
            }
        }
        // No clause claims this token: it is not a spelling of the member at
        // all.
        None
    }

    /// One clause of the member-spelling axis: whether it claims this token, and
    /// what it classified. The arms mirror the clause docs of
    /// [`SpellingClause`]; nothing here decides anything a clause does not name.
    fn spelling_clause(
        &self,
        clause: SpellingClause,
        tokens: &[Token],
        index: usize,
        name: &str,
        proof: &MemberProof<'_>,
        fallback: Undecided,
    ) -> SpellingAnswer {
        let text = proof.file.document.text();
        match clause {
            SpellingClause::StringKey => {
                if tokens.get(index).map(|token| token.kind) != Some(TokenKind::String) {
                    return SpellingAnswer::NotThisSpelling;
                }
                let Some(range) = string_key_range(text, tokens, index, name) else {
                    return SpellingAnswer::NotASpelling;
                };
                SpellingAnswer::Spelling(match self.access_receiver_proof(proof, tokens, index) {
                    Receiver::Same(side) => spelling_of_side(side, proof.side, range, false, false),
                    Receiver::Different => MemberSpelling::Excluded,
                    Receiver::Unprovable => MemberSpelling::Undecided { range },
                })
            }
            SpellingClause::MemberDeclaration => {
                if tokens.get(index).map(|token| token.kind) != Some(TokenKind::Ident)
                    || token_text(text, tokens[index].range) != name
                {
                    return SpellingAnswer::NotThisSpelling;
                }
                let range = tokens[index].range;
                let Some(declared) = member_at_token(proof.file, range.start(), name) else {
                    return SpellingAnswer::NotThisSpelling;
                };
                // A same-named member of the **other side** of the same body is
                // another body's token too: the binder's member merge keys on the
                // name alone, so the identity agrees there and only the side
                // separates them (`R0-MEMBER-THIS-STATIC-SCOPE`).
                SpellingAnswer::Spelling(match declared.identity == proof.member.identity {
                    true => spelling_of_side(
                        member_side(tokens, text, declared).unwrap_or(Side::Instance),
                        proof.side,
                        range,
                        false,
                        true,
                    ),
                    false => MemberSpelling::Excluded,
                })
            }
            SpellingClause::PropertyAccess => {
                if tokens.get(index).map(|token| token.kind) != Some(TokenKind::Ident)
                    || token_text(text, tokens[index].range) != name
                    || !is_property_access(tokens, index)
                {
                    return SpellingAnswer::NotThisSpelling;
                }
                let range = tokens[index].range;
                if let Some(spelling) =
                    self.implicit_attribute_spelling(proof, tokens, index, name, range)
                {
                    return SpellingAnswer::Spelling(spelling);
                }
                SpellingAnswer::Spelling(match self.access_receiver_proof(proof, tokens, index) {
                    Receiver::Same(side) => spelling_of_side(side, proof.side, range, false, false),
                    Receiver::Different => MemberSpelling::Excluded,
                    // A receiver this layer cannot prove to be the member's body,
                    // but *can* prove to be an **object literal** (or a value
                    // initialized with one): the literal is no type body and
                    // cannot inherit the member, so the token names the literal's
                    // own property. Excluding it is what keeps the edit set
                    // consistent with the property-name rule — the literal's key
                    // is excluded too, and rewriting only the access would rename
                    // a property that no longer exists
                    // (`R0-MEMBER-UNSHIELDED-ACCESS-INCONSISTENT-EDIT`).
                    Receiver::Unprovable
                        if self.access_receiver_is_object_literal(proof.file, tokens, index) =>
                    {
                        MemberSpelling::Excluded
                    }
                    Receiver::Unprovable => match fallback {
                        // A **value-flow** receiver this layer cannot read — a
                        // call result, a construction, a member read of one. No
                        // scope of the file binds its head, so the lexical rule
                        // cannot place the token: the rule's answer would be a
                        // coin flip between a genuine use the receiver proof
                        // could not reach and an unrelated access, and dropping
                        // the genuine one is the silent partial edit this refuses
                        // (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`).
                        Undecided::Lexical
                            if index
                                .checked_sub(2)
                                .is_some_and(|end| receiver_is_value_flow(tokens, end)) =>
                        {
                            MemberSpelling::Undecided { range }
                        }
                        // The declaring file's historical lexical rule keeps an
                        // access it cannot place — but only while the file's own
                        // members decide the side. A file that declares the name
                        // on **both** sides leaves the token ambiguous, and a set
                        // that guessed one side would be a partial edit for the
                        // other (`R0-MEMBER-THIS-STATIC-SCOPE`).
                        Undecided::Lexical if self.member_fallback_cannot_place(proof, range) => {
                            MemberSpelling::Undecided { range }
                        }
                        Undecided::Lexical => MemberSpelling::LexicalRule,
                        Undecided::Refuse => MemberSpelling::Undecided { range },
                    },
                })
            }
            SpellingClause::ContextualObjectKey => {
                let Some(token) = tokens.get(index) else {
                    return SpellingAnswer::NotThisSpelling;
                };
                if !matches!(token.kind, TokenKind::Ident | TokenKind::String) {
                    return SpellingAnswer::NotThisSpelling;
                }
                if token.kind == TokenKind::Ident && token_text(text, token.range) != name {
                    return SpellingAnswer::NotThisSpelling;
                }
                let Some((property, context)) =
                    self.contextual_object_key_context(proof.file, tokens, index, name)
                else {
                    return SpellingAnswer::NotThisSpelling;
                };
                // A string key's edit target is its content, an identifier
                // key's its own token range.
                let range = property.key;
                match context {
                    // An inferred literal's key is its own property symbol.
                    ObjectLiteralContext::Inferred => SpellingAnswer::NotThisSpelling,
                    ObjectLiteralContext::Bodies(bodies) => {
                        let mut same = 0usize;
                        let mut unprovable = false;
                        for (path, identity) in &bodies {
                            match self.contextual_body_receiver(proof, path, *identity) {
                                Receiver::Same(_) => same += 1,
                                Receiver::Different => {}
                                Receiver::Unprovable => unprovable = true,
                            }
                        }
                        if same > 0 {
                            // One proven body, read on the member's instance
                            // side: the key is the member's spelling. A union
                            // or intersection that also proves the member is no
                            // single answer, and the other side is another
                            // symbol — both fail closed.
                            match same == 1
                                && bodies.len() == 1
                                && matches!(proof.side, Some(Side::Instance))
                            {
                                true => SpellingAnswer::Spelling(MemberSpelling::Member {
                                    range,
                                    preserve_local: property.shorthand,
                                    declaration: false,
                                }),
                                false => {
                                    SpellingAnswer::Spelling(MemberSpelling::Undecided { range })
                                }
                            }
                        } else if unprovable {
                            // A heritage chain this layer cannot read may reach
                            // the member: refuse rather than drop the key.
                            SpellingAnswer::Spelling(MemberSpelling::Undecided { range })
                        } else {
                            // Every context body is provably not the member's.
                            SpellingAnswer::Spelling(MemberSpelling::Excluded)
                        }
                    }
                    ObjectLiteralContext::Ambiguous => {
                        SpellingAnswer::Spelling(MemberSpelling::Undecided { range })
                    }
                }
            }
            SpellingClause::DestructuredKey => {
                if tokens.get(index).map(|token| token.kind) != Some(TokenKind::Ident)
                    || token_text(text, tokens[index].range) != name
                {
                    return SpellingAnswer::NotThisSpelling;
                }
                let Some(key) = destructured_key(text, tokens, index, name) else {
                    return SpellingAnswer::NotASpelling;
                };
                let range = tokens[index].range;
                SpellingAnswer::Spelling(
                    match self.destructured_source_is_type_body(proof, tokens, &key) {
                        Receiver::Same(side) => {
                            spelling_of_side(side, proof.side, range, key.shorthand, false)
                        }
                        Receiver::Different => MemberSpelling::Excluded,
                        Receiver::Unprovable => MemberSpelling::Undecided { range },
                    },
                )
            }
        }
    }

    /// The **omitted-receiver ArkUI attribute** at `index`, when it names the
    /// proof's member.
    ///
    /// `@Styles` and `@Extend(Component)` bodies write an attribute chain with
    /// no receiver (`@Styles card() { .width(1) }`), so there is no expression
    /// for the ordinary receiver proof to read. The chain's implicit base is
    /// the SDK attribute face the declaration already belongs to, and the
    /// member resolution is the same one hover/definition use. A token whose
    /// implicit base resolves to another declaration is excluded instead of
    /// joined, exactly as a proven different receiver is.
    fn implicit_attribute_spelling(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        index: usize,
        name: &str,
        range: TextRange,
    ) -> Option<MemberSpelling> {
        let parsed = self.snapshot.parse_uri(&proof.file.uri)?;
        if !has_omitted_receiver(&parsed.output.green, range) {
            return None;
        }
        let member = self.implicit_attribute_member(proof.file, tokens, index, name, true)?;
        Some(
            if member.declaration.module.path == proof.declaring.path
                && member.declaration.name_range == proof.member.name_range
            {
                MemberSpelling::Member {
                    range,
                    preserve_local: false,
                    declaration: false,
                }
            } else {
                MemberSpelling::Excluded
            },
        )
    }

    /// Whether the receiver of the access whose name token is at `index` is
    /// provably the member's own type body: the name token's own predecessor is
    /// the `.`/`?.`/`[` and the receiver expression ends one token before it.
    fn access_receiver_proof(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        index: usize,
    ) -> Receiver {
        let Some(end) = receiver_end(index) else {
            return Receiver::Unprovable;
        };
        self.receiver_proof(proof, tokens, end)
    }

    /// How `file` can bind the type body `class` declared in `declaring`: the
    /// local aliases that resolve to its declaration (direct, default and
    /// re-export chains alike) and the namespace aliases of the declaring
    /// module.
    pub(super) fn class_bindings(
        &self,
        file: &Arc<LoadedModule>,
        declaring: &Arc<LoadedModule>,
        class: &Symbol,
    ) -> ClassBindings {
        let mut bindings = ClassBindings::default();
        let mut resolves = 0usize;
        for binding in &file.tree.imports {
            resolves += 1;
            let Some(resolved) = self
                .semantics()
                .import_binding_answer(file, binding)
                .resolved
            else {
                continue;
            };
            if resolved.path != declaring.path {
                continue;
            }
            if resolved.module_target
                || self.resolved_declaration_is_namespace(&resolved, declaring)
            {
                // A whole-module target (`import * as ns`) or a **named import
                // of a namespace declaration** (`import { NS } from './lib'`
                // with `export namespace NS { … }`): both name the declaring
                // module's namespace, so `ns.Box` / `NS.Box` reaches a class
                // nested in it (`R0-MEMBER-NESTED-TYPEBODY`).
                if !bindings.namespaces.contains(&binding.binding) {
                    bindings.namespaces.push(binding.binding.clone());
                }
            } else if (resolved.name_range == class.name_range
                || self.declaration_holds_class_expression(declaring, &resolved, class))
                && !bindings.named.contains(&binding.binding)
            {
                // The body's own name (`import { Box }`) or the declarator that
                // holds the expression (`import { C }` with
                // `export const C = class { … }`).
                bindings.named.push(binding.binding.clone());
            }
        }
        self.snapshot.record_class_bindings(resolves);
        bindings
    }
}
