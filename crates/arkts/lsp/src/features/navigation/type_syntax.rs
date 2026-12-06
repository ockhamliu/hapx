//! The token-run readers of **type syntax**: where a written type starts and
//! ends, and what kind of annotation a token position is.
//!
//! This is the lowest reader layer above the token primitives: it answers
//! "which token run is the annotation of this declarator/member/parameter"
//! ([`declaration_annotation`], [`annotation_chain`],
//! [`annotation_chain_nullish`], [`annotation_typeof_chain`],
//! [`read_type_annotation`], [`function_result_annotation`],
//! [`function_result_type_start`], [`crate::analysis::receiver::declaration_result`],
//! [`declaration_type_region`], [`type_region_end`], [`alias_type_start`],
//! [`heritage_chain`], [`group_owns_returns`], [`signature_limit`]), and the
//! group readers that tell a class/interface body from an object literal or a
//! block ([`this_group`], [`type_body_header`], [`signature_paren_before`],
//! [`parameter_list_before_body`], [`declarator_source`]).
//!
//! The type-naming readers of the *value* axis are separate: this module never
//! resolves a name, it only delimits the region a name was written in.
//!
//! Depends on: [`tokens`](super::tokens).

use super::tokens::{identifier_chain, matching_group_end, matching_group_start, token_text};
use crate::analysis::brace_context::{BraceContext, BraceContextIndex};
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;

/// How the group at `open` encloses a `this` token under analysis
/// ([`Navigation::this_receiver_proof`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ThisGroup {
    /// A group that establishes no `this` of its own: a parenthesised
    /// expression, a call's argument list, a bracket, a bare statement block, a
    /// `static { … }` block, an arrow function's body or parameter list, or an
    /// ArkUI component's trailing UI body. The walk continues outward.
    Transparent,
    /// A `{ … }` the CST could not place: it proves neither literal nor block.
    Unknown,
    /// The body or the parameter list of a non-arrow function-like construct
    /// (a method, a constructor, an accessor, a `function` declaration or
    /// expression): `this` inside it belongs to that construct.
    FunctionLike,
    /// A `{ … }` in expression position: an object literal, whose **methods and
    /// accessors** bind `this` to the literal itself. The walk treats the group
    /// as transparent ([`Navigation::this_receiver_proof`]): those binding
    /// members are groups of their own, reached and answered *before* the
    /// literal, so a walk that arrives here is in a position the literal does
    /// not bind, and the arm below is the one that decides a literal-owning
    /// function-like construct.
    ObjectLiteral,
    /// A `{ … }` that is a type body's own body, with whether its header
    /// carries a heritage clause ([`type_body_header`]).
    TypeBody { heritage: bool },
}

/// Classify the group at `open` for the `this` walk: [`BraceContextIndex`]
/// places a `:`-preceded brace, and an unplaced one is [`ThisGroup::Unknown`].
pub(super) fn this_group(
    tokens: &[Token],
    text: &str,
    open: usize,
    braces: &BraceContextIndex,
) -> ThisGroup {
    match tokens[open].kind {
        TokenKind::LBracket => ThisGroup::Transparent,
        TokenKind::LParen => match parameter_list_before_body(tokens, text, open, braces) {
            true => ThisGroup::FunctionLike,
            false => ThisGroup::Transparent,
        },
        TokenKind::LBrace => {
            // A parsed literal is conclusive. Reading a function signature
            // backwards first can cross a property separator and mistake a
            // previous value's call (`a: f(x), b: { ... }`) for this brace's
            // signature, hiding the literal's own receiver.
            if braces.context_at(tokens[open].range.start()) == Some(BraceContext::Expression) {
                return ThisGroup::ObjectLiteral;
            }
            // An ArkUI component's trailing block (`Column() { … }`) is the
            // component call's UI body, not a function body: it establishes no
            // receiver of its own, so the walk continues outward to the struct
            // instance the component is declared in. The CST
            // proves the placement from the `EtsComponentExpression` that owns
            // the block, so the arm is keyed on the node kind and never on the
            // component's spelling.
            if braces.context_at(tokens[open].range.start()) == Some(BraceContext::ComponentBody) {
                return ThisGroup::Transparent;
            }
            let before = open.checked_sub(1).map(|index| tokens[index]);
            // An arrow's body inherits the enclosing `this`.
            if before.map(|token| token.kind) == Some(TokenKind::Arrow) {
                return ThisGroup::Transparent;
            }
            // A `static { … }` block binds the class's own `this`.
            if let Some(token) = before
                && token.kind == TokenKind::Ident
                && token_text(text, token.range) == "static"
            {
                return ThisGroup::Transparent;
            }
            // A type body's own body: `class C … {`, `interface I … {`.
            if let Some(heritage) = type_body_header(tokens, text, open) {
                return ThisGroup::TypeBody { heritage };
            }
            // A function-like construct's body: `) … {` with only a return
            // annotation in between. A control statement's block is not one —
            // the head is the token before the *matching* `(`, not before the
            // `)` (`if (true) {`).
            if let Some(paren) = signature_paren_before(tokens, open) {
                let head = matching_group_start(tokens, paren)
                    .and_then(|start| start.checked_sub(1))
                    .map(|index| token_text(text, tokens[index].range));
                return match head {
                    Some("if" | "for" | "while" | "switch" | "catch" | "with") => {
                        ThisGroup::Transparent
                    }
                    _ => ThisGroup::FunctionLike,
                };
            }
            match before.map(|token| token.kind) {
                None | Some(TokenKind::Semi | TokenKind::LBrace | TokenKind::RBrace) => {
                    ThisGroup::Transparent
                }
                Some(TokenKind::Ident) => match token_text(text, before.expect("matched").range) {
                    "else" | "try" | "do" | "finally" => ThisGroup::Transparent,
                    _ => ThisGroup::ObjectLiteral,
                },
                // A proven expression is a literal; a proven statement is not.
                Some(TokenKind::Colon) => match braces.context_at(tokens[open].range.start()) {
                    Some(BraceContext::Expression) => ThisGroup::ObjectLiteral,
                    Some(BraceContext::Statement) => ThisGroup::Transparent,
                    // A component body is placed by the component expression
                    // that owns it and always follows its call head, never a
                    // `:`, so this pairing is contradictory input: prove
                    // neither reading.
                    Some(BraceContext::ComponentBody) => ThisGroup::Unknown,
                    None => ThisGroup::Unknown,
                },
                _ => ThisGroup::ObjectLiteral,
            }
        }
        _ => ThisGroup::Transparent,
    }
}

/// Whether the `{` at `open` opens a **type body**: the walk back over the
/// declaration's own name, modifiers and heritage clause reaches the
/// `class`/`interface`/`struct`/`enum`/`namespace` keyword. The answer carries
/// whether that header spells an `extends`/`implements` clause, whose inherited
/// members this model does not follow.
pub(super) fn type_body_header(tokens: &[Token], text: &str, open: usize) -> Option<bool> {
    let mut heritage = false;
    let mut index = open;
    let mut steps = 0;
    while index > 0 && steps < 64 {
        index -= 1;
        steps += 1;
        match tokens[index].kind {
            TokenKind::Ident => match token_text(text, tokens[index].range) {
                "class" | "interface" | "struct" | "enum" | "namespace" => return Some(heritage),
                "extends" | "implements" => heritage = true,
                _ => {}
            },
            TokenKind::Lt
            | TokenKind::Gt
            | TokenKind::Comma
            | TokenKind::Dot
            | TokenKind::Question
            | TokenKind::Pipe
            | TokenKind::Amp
            | TokenKind::LBracket
            | TokenKind::RBracket => {}
            _ => return None,
        }
    }
    None
}

/// Whether the `{` at `open` closes a function-like construct's signature: the
/// nearest `)` before it, reachable through a return-type annotation alone.
/// `None` for every other body shape (`if (…) {`, `= { … }`, `return { … }`).
fn signature_paren_before(tokens: &[Token], open: usize) -> Option<usize> {
    let mut index = open;
    let mut steps = 0;
    while index > 0 && steps < 32 {
        index -= 1;
        steps += 1;
        match tokens[index].kind {
            TokenKind::RParen => return Some(index),
            TokenKind::Ident
            | TokenKind::Dot
            | TokenKind::Lt
            | TokenKind::Gt
            | TokenKind::LBracket
            | TokenKind::RBracket
            | TokenKind::Comma
            | TokenKind::Colon
            | TokenKind::Question
            | TokenKind::Pipe
            | TokenKind::Amp => {}
            _ => return None,
        }
    }
    None
}

/// Whether the `(` at `open` is the **parameter list** of a non-arrow
/// function-like construct with a body: the head before it is not a control
/// statement's keyword, and the group ends at a `{` (through an optional
/// return-type annotation). A call's argument list and an arrow's parameters
/// both answer `false`; so does a component call whose `{` is its trailing UI
/// body rather than a function body.
fn parameter_list_before_body(
    tokens: &[Token],
    text: &str,
    open: usize,
    braces: &BraceContextIndex,
) -> bool {
    let Some(close) = matching_group_end(tokens, open) else {
        return false;
    };
    let Some(head) = open.checked_sub(1) else {
        return false;
    };
    if tokens[head].kind != TokenKind::Ident
        || matches!(
            token_text(text, tokens[head].range),
            "if" | "for" | "while" | "switch" | "catch" | "with"
        )
    {
        return false;
    }
    let mut index = close + 1;
    if tokens
        .get(index)
        .is_some_and(|token| token.kind == TokenKind::Colon)
    {
        let mut steps = 0;
        while steps < 32 {
            index += 1;
            steps += 1;
            match tokens.get(index).map(|token| token.kind) {
                Some(TokenKind::LBrace) => break,
                Some(
                    TokenKind::Semi
                    | TokenKind::Eq
                    | TokenKind::Arrow
                    | TokenKind::RParen
                    | TokenKind::Comma,
                )
                | None => return false,
                _ => {}
            }
        }
    }
    tokens.get(index).is_some_and(|token| {
        token.kind == TokenKind::LBrace
            && braces.context_at(token.range.start()) != Some(BraceContext::ComponentBody)
    })
}

/// The first token of the type a `type X = …` alias names: the token after the
/// `=`, when the declaration the name token at `name_index` opens is such an
/// alias. `None` for every other declaration, for an alias whose `=` never
/// comes (a damaged run), and for one whose `=` the scan cannot reach before its
/// own declaration ends.
///
/// An alias's **type-parameter list** (`type Pair<T> = …`) is stepped over: it
/// belongs to the alias's own name, not to the aliased type, so a reader of the
/// aliased type starts after it either way.
pub(super) fn alias_type_start(tokens: &[Token], name_index: usize) -> Option<usize> {
    let mut angles = 0usize;
    let mut index = name_index + 1;
    while let Some(token) = tokens.get(index) {
        match token.kind {
            TokenKind::Lt => angles += 1,
            TokenKind::Gt => angles = angles.saturating_sub(1),
            TokenKind::GtGt => angles = angles.saturating_sub(2),
            TokenKind::GtGtGt => angles = angles.saturating_sub(3),
            TokenKind::Eq if angles == 0 => return Some(index + 1),
            TokenKind::Semi | TokenKind::Comma | TokenKind::RParen | TokenKind::RBrace
                if angles == 0 =>
            {
                return None;
            }
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace if angles == 0 => {
                return None;
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// The declaration a **type name** of a file's annotation binds, as far as the
/// shape readers need it.
pub(super) enum ResolvedTypeName {
    /// A `type X = …` alias of the same file: the alias declaration's own name
    /// range (its identity, which is what a cycle guard keys on) and the first
    /// token of the aliased type, read one step on.
    Alias {
        /// The alias declaration's name token — the site a step is.
        declaration: TextRange,
        /// The first token of the aliased type.
        start: usize,
    },
    /// A **type parameter** — a value of the argument's type, never the class of
    /// the same name.
    TypeParameter,
    /// Any other declaration; the caller keeps failing closed.
    Other,
}

/// The last token index a **function-like signature's** own body brace can
/// occupy, searched from `from`: the token before the first structural `;` (a
/// `declare` signature has no body) or before the group that closes the
/// signature, so a body brace of a *later* declaration is never read as this
/// one's. The token list's end when neither appears.
pub(super) fn signature_limit(tokens: &[Token], from: usize) -> usize {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(from) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                if depth == 0 {
                    return index.saturating_sub(1);
                }
                depth -= 1;
            }
            TokenKind::Semi if depth == 0 => return index.saturating_sub(1),
            _ => {}
        }
    }
    tokens.len().saturating_sub(1)
}

/// Whether the `{` group at `open` is a body whose `return`s belong to **that**
/// construct rather than to an enclosing function: a method's, accessor's,
/// constructor's or function expression's brace body, an object literal, a
/// nested type body, an arrow's block body and a `static { … }` block.
/// [`Navigation::return_value_type_body_identity`] skips those, so a `return`
/// inside a nested function is never read as the factory's own result.
pub(super) fn group_owns_returns(
    tokens: &[Token],
    text: &str,
    open: usize,
    braces: &BraceContextIndex,
) -> bool {
    if let Some(before) = open.checked_sub(1) {
        if tokens[before].kind == TokenKind::Arrow {
            return true;
        }
        if tokens[before].kind == TokenKind::Ident
            && token_text(text, tokens[before].range) == "static"
        {
            return true;
        }
    }
    matches!(
        this_group(tokens, text, open, braces),
        ThisGroup::FunctionLike | ThisGroup::ObjectLiteral | ThisGroup::TypeBody { .. }
    )
}

/// The dotted chain of the **first heritage clause** in the type body header
/// that ends at the `{` at `open`: the chain after `extends` in
/// `class Sub extends Base {`, `interface I extends A {`.
///
/// `None` when the header spells no `extends`, and for every heritage that is no
/// plain dotted chain — `extends mixin(Base)`, `extends Base<T>`,
/// `extends A, B` (whose *second* base may reach the body when the first does
/// not) and a chain the tokens cut off. A heritage this layer cannot follow is
/// no proof, so the caller keeps failing closed.
pub(super) fn heritage_chain(tokens: &[Token], text: &str, open: usize) -> Option<(usize, usize)> {
    let mut keyword = open;
    let mut steps = 0;
    while keyword > 0 && steps < 64 {
        keyword -= 1;
        steps += 1;
        if tokens[keyword].kind == TokenKind::Ident
            && matches!(
                token_text(text, tokens[keyword].range),
                "class" | "interface" | "struct"
            )
        {
            break;
        }
    }
    let mut index = keyword + 1;
    while index < open {
        if tokens[index].kind == TokenKind::Ident
            && token_text(text, tokens[index].range) == "extends"
        {
            let (start, end) = identifier_chain(tokens, index + 1)?;
            // Only a chain that ends where the body begins is the whole clause:
            // a type-argument list or a second base makes it unreadable here.
            return (tokens.get(end + 1)?.kind == TokenKind::LBrace).then_some((start, end));
        }
        index += 1;
    }
    None
}

/// The last token of the expression that starts at `start`, read to the end of
/// its declarator: the token before a `;`, `,` or closing bracket at depth
/// zero. `None` when `start` is already outside the token list.
pub(super) fn expression_end(tokens: &[Token], start: usize) -> Option<usize> {
    tokens.get(start)?;
    let mut depth = 0usize;
    let mut last = start;
    for (index, token) in tokens.iter().enumerate().skip(start) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                if depth == 0 {
                    return Some(last);
                }
                depth -= 1;
            }
            TokenKind::Semi | TokenKind::Comma if depth == 0 => return Some(last),
            _ => {}
        }
        last = index;
    }
    Some(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::brace_context::BraceContextIndex;
    use crate::syntax::lex;

    #[test]
    fn a_component_trailing_block_is_transparent_and_a_method_body_is_not() {
        // `Column() { … }` follows a `)` whose head is an identifier, so the
        // flat run reads it as a function-like signature; the CST proves it the
        // component's UI body. The block establishes no receiver of its own, so
        // the `this` walk must continue outward — while the very same shape on a
        // method (`build { … }`) still binds `this`.
        let source = "@Component\nstruct P {\n  build() {\n    Column() {\n      Text('x');\n    }\n  }\n}\n";
        let tokens = lex(source).tokens;
        let braces = BraceContextIndex::build(&crate::syntax::parse(source).green);
        let open = |occurrence: usize| {
            tokens
                .iter()
                .enumerate()
                .filter(|(_, token)| token.kind == TokenKind::LBrace)
                .nth(occurrence)
                .expect("brace")
                .0
        };
        assert_eq!(
            this_group(&tokens, source, open(2), &braces),
            ThisGroup::Transparent,
            "the component's trailing block inherits the enclosing instance"
        );
        assert_eq!(
            this_group(&tokens, source, open(1), &braces),
            ThisGroup::FunctionLike,
            "`build()`'s own body still establishes its `this`"
        );
    }

    #[test]
    fn parsed_literals_precede_signature_guesses_without_reclassifying_bodies() {
        for (source, brace, expected) in [
            (
                "const o = { a: f(x), b: { c } };",
                1,
                ThisGroup::ObjectLiteral,
            ),
            ("const o = { a: f(x), b: { c", 1, ThisGroup::ObjectLiteral),
            (
                "const o = { m(): Result { return 1; } };",
                1,
                ThisGroup::FunctionLike,
            ),
            (
                "const o = { m() { outer: { pick } } };",
                2,
                ThisGroup::Transparent,
            ),
            (
                "const o = { m() { switch (x) { case 1: { pick } } } };",
                3,
                ThisGroup::Transparent,
            ),
            (
                "const o = { m() { return { a: : { pick } }; } };",
                3,
                ThisGroup::Unknown,
            ),
        ] {
            let tokens = lex(source).tokens;
            let open = tokens
                .iter()
                .enumerate()
                .filter(|(_, token)| token.kind == TokenKind::LBrace)
                .nth(brace)
                .expect("brace")
                .0;
            // This helper classifies a token run from inline text and holds no
            // `AnalysisSnapshot`, so there is no parse entry (and no
            // `ParseCache`) to ask. The direct parse stays, and it is
            // deliberately uncounted: the `Parse` counter observes the
            // snapshot's parse boundary, not every `syntax::parse` call
            // Threading a snapshot through a pure token reader
            // just to unify the call shape would buy no answer.
            let braces = BraceContextIndex::build(&crate::syntax::parse(source).green);
            assert_eq!(
                this_group(&tokens, source, open, &braces),
                expected,
                "{source}"
            );
        }
    }
}
