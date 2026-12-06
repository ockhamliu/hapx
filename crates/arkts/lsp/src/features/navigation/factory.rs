//! The **factory value** readers: what a function-like expression and a
//! composite object literal hand an importer.
//!
//! Two axes ask the same shape question and share these readers:
//!
//! * the **identity** axis reads the result of a call whose callee is a
//!   function-expression factory or an object-literal method
//!   ([`Navigation::called_result_declaration_token`],
//!   [`Navigation::declaration_result_annotation_start`],
//!   [`initializer_function_like_signature`]) — `R0-MEMBER-FACTORY-EXPRESSION`
//!   and `R0-MEMBER-OBJECT-LITERAL-METHOD-RESULT`;
//! * the **value-export** axis reads the *conservative* publication side: does a
//!   value expression prove the body, or **contain** it in a nested position
//!   ([`Navigation::value_proves_type_body`],
//!   [`Navigation::member_value_proves_type_body`],
//!   [`Navigation::object_literal_property_values_prove_type_body`]) —
//!   `R0-MEMBER-VALUE-EXPORT-COMPOSITE-VALUE-GAP`.
//!
//! The two answers are deliberately different: the identity reader answers the
//! precise body a receiver produces, while the export reader is a **refusal**
//! predicate that over-rejects rather than miss a partial edit. They share this
//! module because the shapes are the same — a declarator's initializer holding a
//! function expression, an object literal's key and its property values — and
//! keeping them together is what makes "which factory shapes are read" one file.
//!
//! A **declarator alias** (`const f = makeHolder; f()`) is resolved here too:
//! [`Navigation::initializer_alias_declaration`] names the declaration the
//! initializer's bare or namespace-qualified name resolves to, so the identity
//! axis can read the alias's call result as that declaration's own
//! (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`). The hop reads the initializer
//! **forward** and accepts only an explicit terminator (`;`, `,`, a closing
//! group, EOF) right after the name; a line break is no terminator, so an
//! ASI-terminated declaration fails closed rather than swallow the next
//! statement's name (`initializer_ends_explicitly`).
//!
//! The one attribute the two axes read **differently** is `async`: an `async`
//! call hands out a `Promise<T>`, not the `T` the annotation or body describes.
//! The shared shape records the modifier ([`FunctionLikeExpression::is_async`])
//! and every precise identity reader fails closed on it, while the value-export
//! reader keeps its own conservative token scan and refuses it on that side
//! independently.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`type_syntax`](super::type_syntax),
//! [`syntax_regions`](super::syntax_regions),
//! [`declaration_lookup`](super::declaration_lookup),
//! [`value_shape`](super::value_shape), [`proof`](super::proof),
//! [`value_export`](super::value_export).

use super::{
    MemberProof, Navigation, Receiver, Side,
    declaration_lookup::member_at_token,
    syntax_regions::{
        declaration_initializer_start, declarator_initializer_span, inner_expression_end,
        matching_brace, member_body_brace,
    },
    tokens::{
        identifier_chain, identifier_chain_at, matching_group_end, matching_group_start, token_text,
    },
    type_annotation::{declaration_type_region, function_result_type_start},
    type_syntax::expression_end,
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::receiver::parameter_list_end;
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;
use std::path::PathBuf;
use std::sync::Arc;

/// What a declarator's initializer is when it is exactly **one function-like
/// expression**: the token after its return annotation's `:` (when it spells
/// one), whether the source spells the `async` modifier, and the body it hands
/// its result out of.
struct FunctionLikeExpression {
    /// The first token of the written return annotation (`(): Box => …`,
    /// `function (): Box { … }`), or `None` when the expression spells none.
    annotation: Option<usize>,
    /// Whether the source spells the `async` modifier before the expression.
    ///
    /// This is **load-bearing for the result**: an `async` call hands out a
    /// `Promise<T>`, not the `T` its annotation and body describe, so every
    /// precise reader fails closed on this shape rather than approximate the
    /// promise wrapper away. It is recorded here, once, in the shared shape —
    /// the two identity readers ([`Navigation::declaration_result_annotation_start`],
    /// [`Navigation::initializer_function_like_result_type_body_identity`]) both
    /// ask it — so no caller re-derives the modifier from the token text.
    is_async: bool,
    body: FunctionLikeBody,
}

/// The body of a [`FunctionLikeExpression`].
enum FunctionLikeBody {
    /// A `{ … }` block, as its brace pair.
    Block(usize, usize),
    /// A **concise arrow** body, as its first and last token.
    Concise(usize, usize),
}

/// The **first `=>`** at group depth zero in `[from, end]`: the arrow a
/// function type in a return annotation (`(): (a: number) => Box => …`) must
/// not be mistaken for. `None` when the span carries none.
fn arrow_token(tokens: &[Token], from: usize, end: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = from;
    while index <= end {
        match tokens.get(index)?.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                depth += 1;
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt => {
                depth = depth.saturating_sub(1);
            }
            TokenKind::GtGt => depth = depth.saturating_sub(2),
            TokenKind::GtGtGt => depth = depth.saturating_sub(3),
            TokenKind::Arrow if depth == 0 => return Some(index),
            _ => {}
        }
        index += 1;
    }
    None
}

/// The `[start, end]` span of an **object literal property value** the
/// declaration token at `declaration` spells: the token after the `:` through
/// the expression's end (the next `,`, `;` or closing group at depth 0).
///
/// `None` when the declaration is not a property key (no leading `{` or `,`
/// before the name, or no `:` after it). This keeps the reader from mistaking
/// a type annotation (`const x: T = …`) or a parameter (`(x: T)`) for a
/// property value.
fn object_literal_property_value_span(
    tokens: &[Token],
    declaration: usize,
) -> Option<(usize, usize)> {
    // The declaration must sit inside an object literal: preceded by `{` or `,`
    // at group depth 0.
    let mut depth = 0usize;
    let mut is_property_key = false;
    let mut walk = declaration;
    while walk > 0 {
        walk -= 1;
        match tokens[walk].kind {
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth += 1,
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                if depth == 0 {
                    is_property_key = tokens[walk].kind == TokenKind::LBrace;
                    break;
                }
                depth -= 1;
            }
            TokenKind::Comma if depth == 0 => {
                is_property_key = true;
                break;
            }
            TokenKind::Semi if depth == 0 => return None,
            _ => {}
        }
    }
    if !is_property_key {
        return None;
    }
    // The token immediately after the key must be `:`.
    let after_key = declaration + 1;
    if tokens.get(after_key).map(|t| t.kind) != Some(TokenKind::Colon) {
        return None;
    }
    let value_start = after_key + 1;
    let value_end = expression_end(tokens, value_start)?;
    if value_start > value_end {
        return None;
    }
    Some((value_start, value_end))
}

/// The function-like expression a declarator's initializer `[start, end]` **is**
/// — `function [name](params) [: T] { … }` behind an optional `async`, or an
/// arrow `(params) [: T] => body` / `param => body` — or `None` for every other
/// initializer.
///
/// This is the shape reader behind `R0-MEMBER-FACTORY-EXPRESSION`: a factory
/// written as a function expression or an arrow spells its result either in its
/// own return annotation or in its own body, and nothing else in the
/// declaration does. Only the initializer's **whole** span counts, so a call, a
/// name, an object literal or any other expression answers `None` and the
/// caller keeps failing closed instead of reading a function nested inside it.
///
/// The optional leading `async` is **recorded**, not merely skipped
/// ([`FunctionLikeExpression::is_async`]): it changes the call's result to a
/// `Promise<T>`, so the precise identity readers refuse the shape instead of
/// answering the annotation or body the promise wraps.
fn initializer_function_like_signature(
    tokens: &[Token],
    text: &str,
    start: usize,
    end: usize,
) -> Option<FunctionLikeExpression> {
    if start > end {
        return None;
    }
    let mut head = start;
    let is_async = tokens
        .get(head)
        .is_some_and(|token| token.kind == TokenKind::Ident)
        && token_text(text, tokens[head].range) == "async";
    if is_async {
        head += 1;
    }
    // `function [name](params) [: T] { body }`.
    if tokens
        .get(head)
        .is_some_and(|token| token.kind == TokenKind::Ident)
        && token_text(text, tokens[head].range) == "function"
    {
        let mut at = head + 1;
        if tokens
            .get(at)
            .is_some_and(|token| token.kind == TokenKind::Ident)
        {
            at += 1;
        }
        if tokens.get(at).map(|token| token.kind) != Some(TokenKind::LParen) {
            return None;
        }
        let close = parameter_list_end(tokens, at)?;
        let annotation = (tokens.get(close + 1).map(|token| token.kind) == Some(TokenKind::Colon))
            .then_some(close + 2);
        let (open, brace_close) = member_body_brace(tokens, close + 1, end)?;
        return Some(FunctionLikeExpression {
            annotation,
            is_async,
            body: FunctionLikeBody::Block(open, brace_close),
        });
    }
    // An arrow: `(params) [: T] => body`, or the single-parameter `param => body`.
    let (annotation, arrow) = match tokens.get(head).map(|token| token.kind) {
        Some(TokenKind::LParen) => {
            let close = matching_group_end(tokens, head)?;
            match tokens.get(close + 1).map(|token| token.kind) {
                Some(TokenKind::Arrow) => (None, close + 1),
                Some(TokenKind::Colon) => (Some(close + 2), arrow_token(tokens, close + 2, end)?),
                _ => return None,
            }
        }
        Some(TokenKind::Ident) => (None, head + 1),
        _ => return None,
    };
    if tokens.get(arrow).map(|token| token.kind) != Some(TokenKind::Arrow) {
        return None;
    }
    let body_start = arrow + 1;
    let body = match tokens.get(body_start).map(|token| token.kind) {
        // A block-bodied arrow.
        Some(TokenKind::LBrace) => {
            FunctionLikeBody::Block(body_start, matching_brace(tokens, body_start, end)?)
        }
        // A concise body: the expression after the arrow.
        Some(_) => FunctionLikeBody::Concise(body_start, expression_end(tokens, body_start)?),
        None => return None,
    };
    Some(FunctionLikeExpression {
        annotation,
        is_async,
        body,
    })
}

/// Whether the token **right after** `index` is an **explicit** terminator of
/// the initializer that ends there: a depth-zero `;`, `,`, `)`/`]`/`}` closing
/// the surrounding group, the lexer's [`TokenKind::Eof`] (the file ends the
/// declaration, so `const f = makeHolder` at EOF is complete), or no token at
/// all.
///
/// A **line break is not one**. The lexer emits no newline token and this axis
/// models no ASI, so `const f = makeHolder` followed on the next line by
/// `const g = makeOther;` has no explicit boundary after `makeHolder` — the
/// next token is `const` — even though the reference reads the declaration as
/// ended by the line break. Any other token therefore means the initializer's
/// boundary is **unproven**, and the alias hop fails closed rather than read
/// the next statement's name as its target (the wrong-member edit review
/// 788 measured).
fn initializer_ends_explicitly(tokens: &[Token], index: usize) -> bool {
    matches!(
        tokens.get(index + 1).map(|token| token.kind),
        None | Some(
            TokenKind::Eof
                | TokenKind::Semi
                | TokenKind::Comma
                | TokenKind::RParen
                | TokenKind::RBracket
                | TokenKind::RBrace
        )
    )
}

impl<'a> Navigation<'a> {
    /// The token that declares the result a **call's callee** names, when this
    /// layer can place it: a single name (`make`, resolved through the file's
    /// own declaration or one of its import bindings), or an **object literal's
    /// member** (`o.make`, the key token of the literal the head `o` holds —
    /// `R0-MEMBER-OBJECT-LITERAL-METHOD-RESULT`).
    ///
    /// `None` for a namespace qualifier (the namespace readers own that shape),
    /// for a chain deeper than two names, and for a head this layer cannot prove
    /// produces a literal: the caller keeps failing closed.
    ///
    /// The object-literal half is the resolution [`Self::annotated_result_type_bodies`]
    /// and [`Self::call_result_type_body_identity`] share, so the written
    /// annotation a caret places and the result the occurrence scan reads are
    /// always resolved from the same declaration.
    pub(super) fn called_result_declaration_token(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        callee: usize,
        depth: usize,
    ) -> Option<(Arc<LoadedModule>, Arc<[Token]>, usize)> {
        let text = file.document.text();
        let (start, last) = identifier_chain(tokens, callee)?;
        let chain_len = (last - start) / 2 + 1;
        match chain_len {
            1 => {
                let written = token_text(text, tokens[start].range);
                self.resolved_declaration_token(file, tokens, written, tokens[start].range.start())
            }
            2 => {
                let name = token_text(text, tokens[last].range);
                let (open, close) =
                    self.object_literal_group_for_receiver(file, tokens, start, depth)?;
                let property = self.object_literal_key(file, tokens, open, close, name)?;
                let declaration = tokens
                    .iter()
                    .position(|token| token.range == property.key)?;
                Some((Arc::clone(file), self.tokens(file), declaration))
            }
            _ => {
                // For 3+ name chains like `f.a.make`, recursively walk through
                // nested object literals. Start with the head and walk through
                // each property to find the final declaration.
                let mut current_end = start;
                let mut current_open = 0;
                let mut current_close = 0;
                for i in 0..(chain_len - 1) {
                    let name = token_text(text, tokens[current_end].range);
                    if i == 0 {
                        // First hop: find the object literal the head refers to
                        let (open, close) = self.object_literal_group_for_receiver(
                            file,
                            tokens,
                            current_end,
                            depth,
                        )?;
                        current_open = open;
                        current_close = close;
                    } else {
                        // Subsequent hops: find the property value from the previous hop
                        let property = self.object_literal_key(
                            file,
                            tokens,
                            current_open,
                            current_close,
                            name,
                        )?;
                        // Find the token index of the property key
                        let key_token = tokens
                            .iter()
                            .position(|token| token.range == property.key)?;
                        // The value follows the `:` after the key
                        if tokens.get(key_token + 1).map(|t| t.kind) != Some(TokenKind::Colon) {
                            return None;
                        }
                        let value_start = key_token + 2;
                        let value_end = expression_end(tokens, value_start)?;
                        // The value should be an object literal ending in `}`
                        if tokens.get(value_end).map(|t| t.kind) != Some(TokenKind::RBrace) {
                            return None;
                        }
                        let open = matching_group_start(tokens, value_end)?;
                        current_open = open;
                        current_close = value_end;
                    }
                    // Move to the next name in the chain
                    current_end += 2;
                    if i == chain_len - 2 {
                        // Last hop: find the final property
                        let final_name = token_text(text, tokens[current_end].range);
                        let property = self.object_literal_key(
                            file,
                            tokens,
                            current_open,
                            current_close,
                            final_name,
                        )?;
                        let declaration = tokens
                            .iter()
                            .position(|token| token.range == property.key)?;
                        return Some((Arc::clone(file), self.tokens(file), declaration));
                    }
                }
                None
            }
        }
    }

    /// The first token of the **written result annotation** the declaration at
    /// `declaration` spells: a function-like declaration's own `: T`
    /// (`function make(): Box`, a method `make(): Box { … }`), or the annotation
    /// of the function-like **expression** a value declarator holds
    /// (`const make = (): Box => …`, `const make = function (): Box { … }` —
    /// `R0-MEMBER-FACTORY-EXPRESSION`).
    ///
    /// `None` for a declaration that spells no return annotation this layer can
    /// place, so the caller falls through to the inferred-result readers rather
    /// than guessing a type. An **`async`** declaration is one such `None`: its
    /// annotation is the `Promise<T>`'s argument, not the call's result. Both
    /// spellings fail closed on that attribute — a function **declaration** is
    /// refused by [`function_result_type_start`], whose own async guard reads
    /// its written type as the promise's inner type, and a value declarator
    /// whose initializer is an `async` function-like **expression** by the
    /// attribute guard below — so neither arm hands the inner type out as the
    /// call's result. A non-async declaration's own signature is unaffected:
    /// `function make(): Box` is read by [`function_result_type_start`] before
    /// this branch.
    pub(super) fn declaration_result_annotation_start(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        declaration: usize,
    ) -> Option<usize> {
        if let Some(start) = function_result_type_start(tokens, module.document.text(), declaration)
        {
            return Some(start);
        }
        if let Some((start, end)) =
            declarator_initializer_span(tokens, module.document.text(), declaration)
        {
            let signature =
                initializer_function_like_signature(tokens, module.document.text(), start, end)?;
            if signature.is_async {
                return None;
            }
            return signature.annotation;
        }
        // An **object literal property value** whose value is a function-like
        // expression: `make: (): Box => …` or `make: function (): Box { … }`.
        // The declaration token is the property key; the value follows the `:`.
        let (start, end) = object_literal_property_value_span(tokens, declaration)?;
        let signature =
            initializer_function_like_signature(tokens, module.document.text(), start, end)?;
        if signature.is_async {
            return None;
        }
        signature.annotation
    }

    /// The type body a **value declarator's function-like initializer** produces
    /// (`R0-MEMBER-FACTORY-EXPRESSION`): the type its own return annotation
    /// spells (`const make = (): Box => new Box()`), the type body every `return`
    /// of its block body produces
    /// (`const make = () => { return new Box(); }`), or the type body its
    /// **concise body** expression produces (`const make = () => new Box()`).
    ///
    /// `None` for an **`async`** initializer, whose call hands out a
    /// `Promise<T>` rather than the `T` its annotation or body describes: this
    /// single-body answer does not model the promise wrapper, so it fails closed
    /// instead of approximating the result. (The **value-export** axis keeps its
    /// own, independently conservative refusal of the same spelling —
    /// [`Self::value_proves_type_body`] and `value_export`'s token scan — so a
    /// shape this reader refuses may still cost an export-side rename; the two
    /// axes deliberately answer different questions.)
    ///
    /// `None` too for an initializer that is no whole function-like expression,
    /// for an annotation this single-body answer cannot read (a union, an array,
    /// a generic), and for an inferred result the expression readers cannot
    /// name: the caller keeps failing closed rather than proving a body the
    /// declaration denies.
    pub(super) fn initializer_function_like_result_type_body_identity(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        declaration: usize,
        depth: usize,
    ) -> Option<(PathBuf, TextRange, Side)> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        let (start, end) = declarator_initializer_span(tokens, module.document.text(), declaration)
            .or_else(|| object_literal_property_value_span(tokens, declaration))?;
        let signature =
            initializer_function_like_signature(tokens, module.document.text(), start, end)?;
        if signature.is_async {
            return None;
        }
        if let Some(annotation) = signature.annotation {
            let (chain_start, chain_end) = identifier_chain_at(tokens, annotation);
            // The annotation must be exactly one dotted chain ending where the
            // arrow or the body brace begins: anything the reader continues past
            // (`Box[]`, `Box | Other`, `Box<T>`) is a shape this single-body
            // answer does not model.
            if chain_start != annotation
                || !matches!(
                    tokens.get(chain_end + 1).map(|token| token.kind),
                    Some(TokenKind::Arrow | TokenKind::LBrace)
                )
            {
                return None;
            }
            return self
                .annotated_chain_result_type_body_identity(module, tokens, chain_end, depth);
        }
        match signature.body {
            FunctionLikeBody::Block(open, close) => {
                self.return_value_type_body_identity(module, tokens, open, close, depth + 1)
            }
            FunctionLikeBody::Concise(start, end) => {
                let end = inner_expression_end(tokens, start, end);
                self.value_type_body_identity(module, tokens, end, depth + 1)
            }
        }
    }

    /// The **result of a call through a declarator alias**
    /// (`const f = makeHolder; f()`): the declaration the initializer names
    /// ([`Self::initializer_alias_declaration`]) and then that declaration's own
    /// result, asked through the same reader a direct call uses
    /// ([`Self::declaration_result_type_body_identity`]).
    ///
    /// The hop is the whole proof: nothing here decides a body, and the answer
    /// is exactly as strong as the aliased declaration's own result. `None` when
    /// the initializer names no declaration this layer resolves, when the
    /// binding is reassignable, and when the aliased declaration's result is
    /// unreadable — the caller keeps failing closed for all three.
    pub(super) fn aliased_result_type_body_identity(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        declaration: usize,
        depth: usize,
    ) -> Option<(PathBuf, TextRange, Side)> {
        let (aliased, aliased_tokens, declaration) =
            self.initializer_alias_declaration(module, tokens, declaration, depth)?;
        self.declaration_result_type_body_identity(
            &aliased,
            &aliased_tokens,
            declaration,
            depth + 1,
        )
    }

    /// The **declaration a declarator's initializer names**, as the module it is
    /// declared in, that module's tokens and the token index of its own name:
    /// the value-flow hop of a **declarator alias**
    /// (`const f = makeHolder; f().box.run()`, `const f = ns.makeHolder; f()`).
    ///
    /// The initializer must be a **plain name** or a **namespace-qualified**
    /// one — the two shapes the layer's other "name → declaration" readers
    /// already resolve ([`Self::resolved_declaration_token`] for a binding of
    /// this file or an import, [`Self::resolved_namespace_member_declaration`]
    /// for a whole-module alias and an in-file namespace). Nothing here decides
    /// a declaration: the caller re-asks
    /// [`Self::declaration_result_type_body_identity`] of the resolved
    /// declaration, so an alias is exactly as provable as its target and never
    /// more. A deeper chain (`const f = a.b.make`), a call
    /// (`const f = pick()`), an object literal and every other initializer
    /// answer `None`: those are other readers' questions, and guessing the
    /// rightmost name would be the lexical coincidence this family refuses.
    ///
    /// **The boundary is proven forward, never inferred from an expression
    /// end.** The chain must start at the initializer's first token
    /// ([`declaration_initializer_start`]) and be followed immediately by an
    /// **explicit** terminator ([`initializer_ends_explicitly`]: `;`, `,`,
    /// `)`/`]`/`}`, or EOF). A line break is not one — the lexer has no
    /// newline token and ASI is not modelled — so
    /// `const f = makeHolder` followed by `const g = makeOther;` has an
    /// unproven boundary and this hop fails closed instead of reading the next
    /// statement's `makeOther`. Reading backwards from the expression's end
    /// (`expression_end`, which stops only at `;`/`,`/closing groups/EOF) is
    /// exactly the ASI-crossing wrong-member edit that
    /// measured.
    ///
    /// A **shadowing binding** is followed as the file resolves it — a
    /// parameter or local named `makeHolder` *is* what `const f = makeHolder`
    /// reads — so a shadowed import proves nothing and keeps failing closed.
    /// `depth` is the caller's, so an alias cycle (`const a = b; const b = a`)
    /// terminates on the shared [`Self::EXPRESSION_DEPTH`] budget.
    ///
    /// Only a **`const`** declarator is followed. Assignment flow is not
    /// modelled by this axis, so a `let`/`var` binding (`let f = makeHolder;
    /// f = other; f().box.run()`) could call a declaration other than the one
    /// its initializer names: proving the initializer's result there would
    /// rename a token that is not this member — a wrong edit, not a miss. A
    /// field initializer (`class C { f = makeHolder }`) spells no binding
    /// keyword and is refused for the same reason. Both are the fail-closed
    /// side of the alias rule, where the reference (which models assignment)
    /// still answers the whole set.
    fn initializer_alias_declaration(
        &self,
        module: &Arc<LoadedModule>,
        tokens: &[Token],
        declaration: usize,
        depth: usize,
    ) -> Option<(Arc<LoadedModule>, Arc<[Token]>, usize)> {
        if depth > Self::EXPRESSION_DEPTH {
            return None;
        }
        let text = module.document.text();
        let keyword = tokens.get(declaration.checked_sub(1)?)?;
        if token_text(text, keyword.range) != "const" {
            return None;
        }
        let start = declaration_initializer_start(tokens, text, declaration)?;
        // The initializer must **start** with a name: the chain readers below
        // answer a chain for an identifier token, and a non-name head (a call,
        // a literal, the empty `Eof` token of a truncated `const f =`) is
        // another reader's question.
        if tokens.get(start).map(|token| token.kind) != Some(TokenKind::Ident) {
            return None;
        }
        // A bare name, or `ns.name`: the two chain lengths whose target
        // declaration the readers above already name. A longer chain is this
        // layer's unread shape, not a name it may shorten. The chain must be
        // the initializer's **whole** span: `chain_start != start` means the
        // initializer begins with something else (a call, a literal), and an
        // absent explicit terminator means it may continue into another
        // statement — both answer `None`.
        let (chain_start, last) = identifier_chain_at(tokens, start);
        if chain_start != start || !initializer_ends_explicitly(tokens, last) {
            return None;
        }
        match (last - chain_start) / 2 + 1 {
            1 => self.resolved_declaration_token(
                module,
                tokens,
                token_text(text, tokens[chain_start].range),
                tokens[chain_start].range.start(),
            ),
            2 => self.resolved_namespace_member_declaration(module, tokens, chain_start, last),
            _ => None,
        }
    }

    /// The **value span** a function-valued member declaration answers for
    /// `textDocument/definition`: the arrow or function expression its
    /// initializer spells, from the parameter list through the body.
    ///
    /// The reference service defines `this.onSend` to the anonymous function,
    /// not to the property name, when the field holds
    /// `onSend = (…) => { … }` (measured against the bundled TypeScript
    /// service). The property name stays the symbol's identity for references
    /// and rename, so this reader is definition-only and never rewrites an
    /// occurrence. A non-member declarator and an initializer that is not one
    /// whole function-like expression answer `None`.
    pub(crate) fn member_function_value_span(
        &self,
        path: &std::path::Path,
        name_range: TextRange,
    ) -> Option<TextRange> {
        let module = self.graph.load(path)?;
        let tokens = self.tokens(&module);
        let text = module.document.text();
        let name = token_text(text, name_range);
        let index = tokens.iter().position(|token| token.range == name_range)?;
        member_at_token(&module, name_range.start(), name)?;
        let (start, end) = declarator_initializer_span(&tokens, text, index)?;
        initializer_function_like_signature(&tokens, text, start, end)?;
        Some(TextRange::new(
            tokens[start].range.start(),
            tokens[end].range.end(),
        ))
    }

    /// Whether the **value expression** `[start, end]` publishes the type body
    /// `proof.class`: the precise receiver proof ([`Self::expression_is_type_body`]),
    /// a **function-like expression** whose own result proves it
    /// ([`Self::function_expression_result_is_type_body`]), or an **object
    /// literal** one of whose property values proves it (`{{ a: new Box() }}`)
    /// — the **composite** positions a closed importer reaches without ever
    /// naming the body (`o.a.run()`, `o.make().run()`), registered as
    /// `R0-MEMBER-VALUE-EXPORT-COMPOSITE-VALUE-GAP`.
    ///
    /// Conservative by construction: the answer is a refusal in every table
    /// state, so a shape this reads costs a rename, while a shape it misses is
    /// the partial edit R0 forbids.
    pub(super) fn value_proves_type_body(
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
        let end = end.min(tokens.len().saturating_sub(1));
        if start > end {
            return false;
        }
        let last = inner_expression_end(tokens, start, end);
        if matches!(
            self.expression_is_type_body(proof, tokens, last, 0),
            Receiver::Same(_)
        ) {
            return true;
        }
        if self.function_expression_result_is_type_body(proof, tokens, start, last, depth) {
            return true;
        }
        // A value that **contains** the body in a nested position: an object
        // literal's property values are values an importer reaches through it.
        if let Some((open, close)) =
            self.object_literal_group_for_receiver(proof.file, tokens, last, depth)
            && self
                .object_literal_property_values_prove_type_body(proof, tokens, open, close, depth)
        {
            return true;
        }
        false
    }

    /// [`Self::value_proves_type_body`] widened by the **name** position a
    /// member's value is written in: a bare identifier holds whatever its own
    /// declaration's type region proves (`class {{ make = factory; }}` and
    /// `{{ make: factory }}` with `function factory(): Box`). The class-field
    /// and object-property positions share this reader, so the two spellings of
    /// a member holding a function value cannot disagree.
    pub(super) fn member_value_proves_type_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        start: usize,
        end: usize,
        depth: usize,
    ) -> bool {
        if self.value_proves_type_body(proof, tokens, start, end, depth) {
            return true;
        }
        if depth > Self::EXPRESSION_DEPTH {
            return false;
        }
        let end = end.min(tokens.len().saturating_sub(1));
        if start != end || tokens[start].kind != TokenKind::Ident {
            return false;
        }
        let text = proof.file.document.text();
        let written = token_text(text, tokens[start].range);
        let Some(declaration) =
            self.declaration_token_index(proof.file, tokens, written, tokens[start].range.start())
        else {
            return false;
        };
        declaration_type_region(tokens, declaration)
            .is_some_and(|(from, to)| self.type_region_mentions_type_body(proof, tokens, from, to))
    }

    /// Whether some property value of the **object literal** braced by
    /// `open`/`close` publishes the type body `proof.class`: every top-level
    /// `name: value` pair and every **shorthand** `{{ name }}`, read through
    /// [`Self::member_value_proves_type_body`]. Only the literal's own top level
    /// is read — a value nested in a property value is reached by that value's
    /// own recursion — and a **method** member's body is read by the caller's
    /// method-like-header position instead.
    pub(super) fn object_literal_property_values_prove_type_body(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        open: usize,
        close: usize,
        depth: usize,
    ) -> bool {
        if depth > Self::EXPRESSION_DEPTH {
            return false;
        }
        let mut groups = 0usize;
        let mut index = open + 1;
        while index < close {
            match tokens[index].kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                    groups += 1;
                    index += 1;
                    continue;
                }
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    groups = groups.saturating_sub(1);
                    index += 1;
                    continue;
                }
                _ => {}
            }
            if groups != 0 {
                index += 1;
                continue;
            }
            if tokens[index].kind == TokenKind::Colon {
                if let Some(end) = expression_end(tokens, index + 1) {
                    let end = end.min(close.saturating_sub(1));
                    if end > index
                        && self.member_value_proves_type_body(
                            proof,
                            tokens,
                            index + 1,
                            end,
                            depth + 1,
                        )
                    {
                        return true;
                    }
                }
            } else if tokens[index].kind == TokenKind::Ident {
                // A **shorthand** `{{ value }}`: the key and the value are one
                // token, and the value is the local it binds.
                let before = index.checked_sub(1).map(|at| tokens[at].kind);
                let after = tokens.get(index + 1).map(|token| token.kind);
                if matches!(before, Some(TokenKind::LBrace | TokenKind::Comma))
                    && matches!(after, Some(TokenKind::Comma | TokenKind::RBrace))
                    && self.member_value_proves_type_body(proof, tokens, index, index, depth + 1)
                {
                    return true;
                }
            }
            index += 1;
        }
        false
    }
}
