//! The **call-result wrapper** conclusion: one rule that says whether the value
//! a direct call to a function-like declaration hands out is the type that
//! declaration's annotation (or its body's `return`) spells, or a **wrapper**
//! around it.
//!
//! # Why this layer exists
//!
//! Three axes answer questions about the receiver of a call, and each of them
//! used to decide the wrapper question for itself: the navigation identity axis
//! (`definition`, `references`, `rename`, `prepareRename`), `hover`'s same-file
//! lexical member fallback, and the declaration-driven expression projection
//! ([`super::sdk_surface`]) behind `completion` and signature help. They
//! disagreed for every un-modelled wrapper — an `async` declaration's
//! `Promise<T>`, an explicit `Promise<T>` annotation, a `T[]`/tuple annotation
//! — so one `make().run()` named a member on one axis and no member on another.
//!
//! This module is the one place that answers the question, and it answers it
//! from **tokens alone**: no snapshot, no module graph, no declaration lookup.
//! Every consumer reaches the same rule from the same two positions — the
//! callee's **name** token and the first token of its **return annotation** —
//! which the navigation family and the surface reader already compute for their
//! own purposes. A cross-file consumer does not re-decide the rule: the
//! declaring module renders the answer once as [`CallResult`] and the module
//! that spells the call reads it back.
//!
//! # What "wrapper" means here
//!
//! A wrapper *contains* the annotated type rather than being it, so the members
//! reachable through it are the **wrapper's** own — `Promise.then`,
//! `Array.length` — and never the inner body's. This layer models no `await`,
//! no generic substitution and no element access, so it recognises the three
//! shapes ArkTS writes and **refuses** them, rather than approximating the
//! wrapper away and answering a member of `T` for a receiver that is a
//! `Promise<T>`.
//!
//! # Which declaration a call reaches
//!
//! Naming the **wrapper** is only half the question. A file may spell the same
//! name twice — `class AsyncFactory { async make() }` next to `class
//! PlainFactory { make() }` — and only one of those is the declaration a given
//! `f.make()` reaches. A reader that picks the first one it finds lets an
//! unrelated declaration decide a member position, which turns an ordinary
//! receiver into a refusal (and, worse, an ordinary declaration into an answer
//! the navigation axis refuses).
//!
//! So [`callee_result`] pins the declaration **first**: it narrows the
//! candidates to the ones the receiver's own type body holds, and then requires
//! **exactly one** survivor. Anything else — no receiver type, no survivor, two
//! survivors — answers `None`, and `None` is deliberately the *fail-open*
//! answer: a read that cannot prove which declaration the call reaches must not
//! become a wrapper conclusion.
//!
//! Depends on: [`crate::syntax`] and [`crate::text::TextRange`].

use crate::syntax::member_head::is_declaration_modifier;
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;

/// The wrapper a function-like declaration spells around the type its
/// annotation (or its body's `return`) names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultWrapper {
    /// The **`async`** modifier: `async function make(): Box` hands out a
    /// `Promise` whose inner type is the annotation, so the **written** type is
    /// not the call result's.
    Async,
    /// An explicit `Promise<T>` annotation: the call result is the promise, and
    /// its members are `then`/`catch`/…, not `T`'s.
    Promise,
    /// A `T[]` array or a tuple annotation: the call result is the sequence, and
    /// `T`'s members are reachable only through an element access.
    Sequence,
}

/// What a direct call to a function-like declaration hands out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallResult {
    /// No wrapper: the call result is the declared (or body-inferred) type
    /// itself, so a member access on it names that body's member.
    Direct,
    /// A wrapper this layer recognises but does not project through. Every
    /// consumer fails closed on it: the inner type body's members are **not**
    /// the wrapper's members, and answering them is a wrong identity rather
    /// than a miss.
    Wrapped(ResultWrapper),
}

impl CallResult {
    /// Whether the call result is a wrapper rather than the annotated type
    /// itself.
    pub const fn is_wrapped(self) -> bool {
        matches!(self, CallResult::Wrapped(_))
    }

    /// Whether the declaration's **written** return annotation is the wrapper's
    /// **inner** type rather than the call result's own type.
    ///
    /// True for the **`async`** modifier alone: `async function make(): Box`
    /// writes the promise's inner type, so a reader that walked the annotation
    /// *as the call result's type* would prove an instance the language denies.
    /// An explicit `function make(): Promise<Box>` and a `function make(): Box[]`
    /// write the call result's own type, and a reader that can classify it —
    /// deciding that the access is a member of the promise or of the sequence,
    /// not of `Box` — needs the annotation's position to do so.
    pub const fn hides_the_written_type(self) -> bool {
        matches!(self, CallResult::Wrapped(ResultWrapper::Async))
    }
}

/// Whether the function-like declaration whose **name** token is at `name_index`
/// carries the **`async`** modifier, read off the modifier run that precedes the
/// name: `async function make()`, `export async function make()`, `async m()` in
/// a class whose head may also spell `static`, and `{ async m() {} }` in an
/// object literal.
///
/// The walk stops at the first token that is neither a modifier
/// ([`is_declaration_modifier`]) nor the `function` keyword — the one token a
/// top-level declaration spells between `async` and the name — so an `async`
/// binding earlier in the statement is never read as this declaration's
/// modifier, and a member whose **own name** is `async` (`async() {}`,
/// `async: number`) starts its walk on a non-modifier and has no modifier run at
/// all. A generator's `*` is stepped over the same way, so `async function*
/// make()` is recognised too.
///
/// The vocabulary is
/// [`crate::syntax::member_head::is_declaration_modifier`], the shared
/// declaration-head word table that module owns; this layer
/// carries no word list of its own.
fn declaration_is_async(tokens: &[Token], text: &str, name_index: usize) -> bool {
    let mut index = name_index;
    while index > 0 {
        let before = tokens[index - 1];
        if before.kind == TokenKind::Star {
            index -= 1;
            continue;
        }
        if before.kind != TokenKind::Ident {
            return false;
        }
        let word = token_text(text, &before);
        if word == "async" {
            return true;
        }
        if word != "function" && !is_declaration_modifier(word) {
            return false;
        }
        index -= 1;
    }
    false
}

/// The wrapper the **type annotation** whose first token is at `start` spells,
/// or `None` for an annotation that is the value's own type.
///
/// The reader is deliberately narrow, because a wrong reading is a wrong answer
/// rather than a miss: it names exactly the two ArkTS spellings whose value is a
/// wrapper — an explicit `Promise<T>` and a `T[]`/tuple — and nothing else. A
/// nested wrapper (`Promise<Box[]>`, `Promise<Box>[]`) answers the **outer** one,
/// because that is what the call result is; a qualified `Promise` (`global.Promise<T>`)
/// and a like-named non-generic declaration (`Promise<T>`'s own instance type)
/// answer `None`, and a reader that cannot name the wrapper keeps failing closed
/// through its own consumer rather than guessing.
fn annotation_wrapper(tokens: &[Token], text: &str, start: usize) -> Option<ResultWrapper> {
    let first = tokens.get(start)?;
    if first.kind == TokenKind::LBracket {
        // A tuple annotation: `[Box, string]`.
        return Some(ResultWrapper::Sequence);
    }
    if first.kind != TokenKind::Ident {
        return None;
    }
    match tokens.get(start + 1).map(|token| token.kind) {
        Some(TokenKind::Lt) if token_text(text, first) == "Promise" => Some(ResultWrapper::Promise),
        Some(TokenKind::LBracket) => Some(ResultWrapper::Sequence),
        _ => None,
    }
}

/// The index of the `)` that closes the parameter list of the function-like
/// declaration whose name token is at `name_index` (`function make(…)`,
/// `make()`, `declare function opaque(…)`, with a `make<T>(…)` type-parameter
/// list skipped). `None` when the name is followed by no parameter list — a
/// declarator, a class name, a member without a signature.
///
/// It lives here because every reader of a declaration's **head** needs it and
/// the head is this module's subject: the navigation family's own annotation
/// readers step over the same list, and so does a caller that reaches this
/// conclusion from the anchor file's tokens alone.
pub fn parameter_list_close(tokens: &[Token], name_index: usize) -> Option<usize> {
    let mut index = name_index + 1;
    if tokens.get(index)?.kind == TokenKind::Lt {
        let mut depth = 0usize;
        loop {
            match tokens.get(index)?.kind {
                TokenKind::Lt => depth += 1,
                TokenKind::Gt => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        index += 1;
                        break;
                    }
                }
                TokenKind::GtGt => {
                    depth = depth.checked_sub(2)?;
                    if depth == 0 {
                        index += 1;
                        break;
                    }
                }
                _ => {}
            }
            index += 1;
        }
    }
    (tokens.get(index)?.kind == TokenKind::LParen).then(|| parameter_list_end(tokens, index))?
}

/// The index of the `)` that closes the parameter list opened at `open`.
pub fn parameter_list_end(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = open;
    loop {
        match tokens.get(index)?.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
}

/// The whole conclusion for one function-like declaration, from its **name**
/// token alone: whether a direct call hands out the type its annotation (or its
/// body's `return`) spells, or a **wrapper** around it.
///
/// The `async` modifier is read first, because an `async` declaration's written
/// annotation is the promise's **inner** type: asking which wrapper the
/// annotation spells afterwards would answer the wrapper the author wrote rather
/// than the one the language wrapped the call in. A declaration that spells no
/// return annotation at all — an unannotated function, a method without a return
/// type, an arrow function — wraps nothing: a body `return` may still produce a
/// promise, but that is an `await`-bound value this layer does not infer, and a
/// reader that cannot name the wrapper keeps failing closed through its own
/// consumer rather than guessing.
pub fn declaration_result(tokens: &[Token], text: &str, name_index: usize) -> CallResult {
    if declaration_is_async(tokens, text, name_index) {
        return CallResult::Wrapped(ResultWrapper::Async);
    }
    match result_annotation_start(tokens, name_index) {
        Some(start) => match annotation_wrapper(tokens, text, start) {
            Some(wrapper) => CallResult::Wrapped(wrapper),
            None => CallResult::Direct,
        },
        None => CallResult::Direct,
    }
}

/// The **callee** of the call expression whose last token is `tokens[end]`, as
/// the index of the token that names it: `make` for `make()` and for `f.make()`,
/// because the member the call reaches is `make` either way — the receiver `f`
/// names a **type**, and a type's members are not what decides what a call hands
/// out.
///
/// `None` for an expression that is not a call (`f`, `(f)`, `arr[0]`, a bare
/// identifier), for a call whose argument list never opens, and for a callee the
/// tokens do not spell as a name (`(0, f)()`), so a caller that resolves names
/// finds nothing rather than the wrong declaration.
pub fn call_callee_name_index(tokens: &[Token], end: usize) -> Option<usize> {
    if tokens.get(end)?.kind != TokenKind::RParen {
        return None;
    }
    let open = argument_list_open(tokens, end)?;
    let callee = open.checked_sub(1)?;
    (tokens.get(callee)?.kind == TokenKind::Ident).then_some(callee)
}

/// The **conclusion for the declaration a call actually reaches**, read from one
/// file's own tokens.
///
/// `callee` is the callee name token of the call — the one
/// [`call_callee_name_index`] names — and `candidates` the **name-token ranges**
/// of the file's function-like declarations spelling that name: the member
/// `make` for `f.make()`, the function `make` for `make()`.
///
/// The candidate set is narrowed twice before anything is concluded:
///
/// * to the declarations the **receiver's own type body** holds, whenever these
///   tokens name such a body — `new Factory()`, a local
///   `const f = new Factory()` or `const f: Factory` — because a member is only
///   reachable through the type it is declared on;
/// * to **exactly one** survivor, whose [`declaration_result`] is the answer.
///
/// `None` whenever the call cannot be pinned: the receiver names no type body
/// (`f.make().run()` where `f` comes from a factory call, or any receiver
/// declared in another module), the body holds no candidate of that name, the
/// body holds several, or — with no body at all — the file spells the name more
/// than once. That is the **fail-open** answer on purpose: a consumer asked
/// "is this receiver wrapped?" refuses nothing on a read that failed. The
/// opposite mistake is the one this rule exists to prevent — concluding
/// *wrapped* from a declaration the call never reaches, which is the very
/// contradiction between the axes this layer unifies.
pub fn callee_result(
    tokens: &[Token],
    text: &str,
    callee: usize,
    candidates: &[TextRange],
) -> Option<CallResult> {
    let body =
        receiver_type_name(tokens, text, callee).and_then(|name| type_body(tokens, text, name));
    let declaration = only_candidate(candidates, body)?;
    let index = tokens.iter().position(|token| token.range == declaration)?;
    Some(declaration_result(tokens, text, index))
}

/// The one candidate `candidates` leaves after the optional `body` narrowing —
/// `None` for none and for more than one, because a call the reader cannot pin
/// to a single declaration must reach no conclusion.
fn only_candidate(candidates: &[TextRange], body: Option<TextRange>) -> Option<TextRange> {
    let mut found = None;
    for range in candidates {
        if let Some(body) = body
            && !body.contains_range(*range)
        {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(*range);
    }
    found
}

/// The name token of the type the **receiver** of the member call at `callee`
/// has, or `None` when these tokens spell no type body at all.
///
/// A receiver this reader can follow is a **bare name** — the value's own type,
/// which its local binding may spell — or a **constructor call**, `new
/// Factory(…)` or a bare `Factory(…)`. Anything longer (`a.b`, `a.m()`, `a[i]`)
/// has a type of its own that this layer does not model, so it names nothing
/// rather than naming the root's type in its place.
fn receiver_type_name(tokens: &[Token], text: &str, callee: usize) -> Option<usize> {
    let dot = callee.checked_sub(1)?;
    if !matches!(
        tokens.get(dot)?.kind,
        TokenKind::Dot | TokenKind::QuestionDot
    ) {
        // A bare call reaches the module scope, which holds no single type body.
        return None;
    }
    let receiver = dot.checked_sub(1)?;
    if tokens.get(receiver)?.kind == TokenKind::Ident {
        return binding_type_name(tokens, text, receiver);
    }
    let open = argument_list_open(tokens, receiver)?;
    ident_index(tokens, open.checked_sub(1)?)
}

/// The name token of the type a **local binding** of the identifier at `name`
/// spells — its initializer's `new` target (`const f = new Factory()`) or its
/// declared annotation (`const f: Factory`).
///
/// `None` when the file binds that name no way this reader follows (through a
/// factory call, a destructuring pattern, a parameter, another module) or binds
/// it to **two** different types: a second spelling is a question this reader
/// cannot answer, and answering it by picking one would be a guess.
fn binding_type_name(tokens: &[Token], text: &str, name: usize) -> Option<usize> {
    let spelled = token_text(text, tokens.get(name)?);
    let mut found = None;
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != TokenKind::Ident || token_text(text, token) != spelled {
            continue;
        }
        // A declarator name is spelled right after `const`/`let`/`var`; only
        // then is what follows it this binding's own annotation or initializer.
        let declared = index
            .checked_sub(1)
            .and_then(|at| tokens.get(at))
            .is_some_and(|head| matches!(token_text(text, head), "const" | "let" | "var"));
        if !declared {
            continue;
        }
        let annotated = match tokens.get(index + 1).map(|next| next.kind) {
            Some(TokenKind::Colon) => ident_index(tokens, index + 2),
            Some(TokenKind::Eq) => initializer_type_name(tokens, text, index + 2),
            _ => None,
        };
        let Some(annotated) = annotated else {
            continue;
        };
        match found {
            None => found = Some(annotated),
            Some(earlier) if tokens[earlier].range == tokens[annotated].range => {}
            Some(_) => return None,
        }
    }
    found
}

/// The type a binding's **initializer** names: `new Factory()` names the class it
/// constructs, and a bare `newFactory()` names what this file's single
/// `function newFactory` **writes** as its result.
///
/// The second reading is one hop, off a **written** annotation, and it is what
/// keeps `const f = newFactory()` from falling back to the uniqueness
/// requirement on a file that spells `make` twice: the receiver is provably an
/// `AsyncFactory`, so its member is decidable without guessing. It stops there —
/// a factory that returns another factory, an unannotated one, a member factory
/// or one declared in another module names nothing, because following the chain
/// would mean inferring a type this layer does not model.
fn initializer_type_name(tokens: &[Token], text: &str, at: usize) -> Option<usize> {
    if token_text(text, tokens.get(at)?) == "new" {
        return ident_index(tokens, at + 1);
    }
    let callee = ident_index(tokens, at)?;
    if tokens.get(callee + 1)?.kind != TokenKind::LParen {
        return None;
    }
    let close = parameter_list_close(tokens, only_declaration(tokens, text, callee)?)?;
    if tokens.get(close + 1)?.kind != TokenKind::Colon {
        return None;
    }
    ident_index(tokens, close + 2)
}

/// The one token index at which this file spells the name at `at` in its own
/// `function name(…)` head — the unique declaration a bare call reaches.
/// `None` when the file spells no such head, and when it spells more than one:
/// an ambiguous callee is a question this reader cannot answer.
fn only_declaration(tokens: &[Token], text: &str, at: usize) -> Option<usize> {
    let spelled = token_text(text, tokens.get(at)?);
    let mut found = None;
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != TokenKind::Ident || token_text(text, token) != spelled {
            continue;
        }
        let head = index
            .checked_sub(1)
            .map(|before| token_text(text, &tokens[before]));
        if head != Some("function") {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(index);
    }
    found
}

/// The range of the `{ … }` **body** of the `class`, `struct` or `interface`
/// this file declares under the name the token at `use_site` spells.
///
/// `None` when the file declares no such type: the name is a variable, a call or
/// an import, the declaration lives in another module, or the head cannot be
/// closed. Two declarations of one name are a duplicate-name error the binder
/// already reports, so the first is the body's.
fn type_body(tokens: &[Token], text: &str, use_site: usize) -> Option<TextRange> {
    let spelled = token_text(text, tokens.get(use_site)?);
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != TokenKind::Ident || token_text(text, token) != spelled {
            continue;
        }
        let head = index.checked_sub(1).map(|at| token_text(text, &tokens[at]));
        if !matches!(head, Some("class" | "struct" | "interface")) {
            continue;
        }
        let open = body_open(tokens, index + 1)?;
        let close = matching_brace(tokens, open)?;
        return Some(TextRange::new(
            tokens[open].range.start(),
            tokens[close].range.end(),
        ));
    }
    None
}

/// The `{` that opens the **body** of a type head starting after `name`, with
/// the `extends`/`implements` clause and the type-parameter list stepped over —
/// a type argument may itself be an object type, so a bare "first `{`" would
/// stop inside the head.
fn body_open(tokens: &[Token], name: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut index = name;
    loop {
        match tokens.get(index)?.kind {
            TokenKind::Lt => depth += 1,
            TokenKind::Gt => depth -= 1,
            TokenKind::GtGt => depth -= 2,
            TokenKind::LBrace if depth <= 0 => return Some(index),
            _ => {}
        }
        index += 1;
    }
}

/// The `}` that closes the `{` at `open`.
fn matching_brace(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token.kind {
            TokenKind::LBrace => depth += 1,
            TokenKind::RBrace => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// The `(` that opens the argument list the `)` at `close` closes.
fn argument_list_open(tokens: &[Token], close: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().take(close + 1).rev() {
        match token.kind {
            TokenKind::RParen => depth += 1,
            TokenKind::LParen => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// The index of the token at `index` when it spells a name.
fn ident_index(tokens: &[Token], index: usize) -> Option<usize> {
    (tokens.get(index)?.kind == TokenKind::Ident).then_some(index)
}

/// The first token of the **return type** the function-like declaration whose
/// name token is at `name_index` spells after its parameter list — the token
/// after the `:` — or `None` when it spells none.
fn result_annotation_start(tokens: &[Token], name_index: usize) -> Option<usize> {
    let close = parameter_list_close(tokens, name_index)?;
    (tokens.get(close + 1)?.kind == TokenKind::Colon).then_some(close + 2)
}

/// The token's source text; empty when the range is not on a character boundary
/// (which the lexer never produces), so a damaged run names no wrapper.
fn token_text<'t>(text: &'t str, token: &Token) -> &'t str {
    let start = usize::from(token.range.start());
    let end = usize::from(token.range.end());
    text.get(start..end).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::lex;

    /// The index of the `occurrence`-th identifier token spelling `name`.
    fn name_token(tokens: &[Token], source: &str, name: &str, occurrence: usize) -> Option<usize> {
        tokens
            .iter()
            .enumerate()
            .filter(|(_, token)| {
                token.kind == TokenKind::Ident && token_text(source, token) == name
            })
            .nth(occurrence)
            .map(|(index, _)| index)
    }

    /// The whole conclusion for `source`, read off its `name` declaration.
    fn conclusion(source: &str, name: &str, occurrence: usize) -> CallResult {
        let tokens = lex(source).tokens;
        let index = name_token(&tokens, source, name, occurrence)
            .unwrap_or_else(|| panic!("`{name}`#{occurrence} is not in `{source}`"));
        declaration_result(&tokens, source, index)
    }

    /// A declaration's **own** modifier run is read: every shape that spells
    /// `async` for a declaration is recognised, an `async` of a previous
    /// element, a statement or a property key never leaks into the next
    /// declaration, and a member whose own name is `async` names no modifier.
    /// Every `false` row is a declaration whose call hands out its own type, so
    /// the whole conclusion — not the modifier alone — is what is pinned.
    #[test]
    fn the_async_modifier_is_read_from_the_declaration_modifier_run() {
        for (source, name, occurrence, expected) in [
            (
                "async function f(): Box { return new Box(); }",
                "f",
                0,
                true,
            ),
            (
                "export async function f(): Box { return new Box(); }",
                "f",
                0,
                true,
            ),
            ("export default async function f(): Box {}", "f", 0, true),
            (
                "async function* f(): Box { yield new Box(); }",
                "f",
                0,
                true,
            ),
            (
                "namespace N { export async function f(): Box {} }",
                "f",
                0,
                true,
            ),
            (
                "class C { async f(): Box { return new Box(); } }",
                "f",
                0,
                true,
            ),
            ("class C { static async f(): Box {} }", "f", 0, true),
            ("const o = { async f(): Box {} };", "f", 0, true),
            ("function f(): Box { return new Box(); }", "f", 0, false),
            ("export function f(): Box {}", "f", 0, false),
            ("function async(): Box {}", "async", 0, false),
            ("class C { async(): Box {} }", "async", 0, false),
            ("const o = { async: new Box() };", "async", 0, false),
            ("const f = async (): Box => new Box();", "f", 0, false),
            ("class C { async f(): Box {} g(): Box {} }", "g", 0, false),
            ("const async = 1;\nfunction f(): Box {}", "f", 0, false),
        ] {
            assert_eq!(
                conclusion(source, name, occurrence).is_wrapped(),
                expected,
                "`{source}` (`{name}`): the modifier is read off its own run"
            );
        }
    }

    /// The three wrapper spellings the layer refuses, and the contrast it keeps:
    /// the `async` modifier outranks the annotation it wraps, `Promise<T>` and a
    /// `T[]`/tuple annotation are wrappers of a plain declaration, and an
    /// unannotated declaration wraps nothing.
    #[test]
    fn the_three_wrapper_shells_are_refused_and_a_plain_type_is_not() {
        assert_eq!(
            conclusion("async function f(): Box { return new Box(); }", "f", 0),
            CallResult::Wrapped(ResultWrapper::Async),
            "the modifier is the wrapper, whatever the annotation inside it spells"
        );
        assert_eq!(
            conclusion("async function f(): Promise<Box> {}", "f", 0),
            CallResult::Wrapped(ResultWrapper::Async),
            "an explicit `Promise<T>` under `async` is the inner type, not a second wrapper"
        );
        assert_eq!(
            conclusion("function f(): Promise<Box> { return new Box(); }", "f", 0),
            CallResult::Wrapped(ResultWrapper::Promise),
            "an explicit `Promise<T>` annotation is a wrapper"
        );
        assert_eq!(
            conclusion("function f(): Box[] { return []; }", "f", 0),
            CallResult::Wrapped(ResultWrapper::Sequence),
            "a `T[]` annotation is a wrapper"
        );
        assert_eq!(
            conclusion("function f(): [Box, string] { return [a, 'b']; }", "f", 0),
            CallResult::Wrapped(ResultWrapper::Sequence),
            "a tuple annotation is a wrapper too"
        );
        assert_eq!(
            conclusion(
                "class C { async f(): Box { return new Box(); } g(): Box { return new Box(); } }",
                "g",
                0
            ),
            CallResult::Direct,
            "the non-async sibling of an async method wraps nothing"
        );
        assert_eq!(
            conclusion("function f(): Box { return new Box(); }", "f", 0),
            CallResult::Direct,
            "the plain control keeps its own type"
        );
        assert_eq!(
            conclusion("function f() { return new Box(); }", "f", 0),
            CallResult::Direct,
            "and an unannotated declaration has no annotation to wrap"
        );
    }

    /// The failure boundary: a reader that cannot name the wrapper answers
    /// nothing rather than a guess, and a nested wrapper answers the **outer**
    /// one — that is the shape the call result actually has.
    #[test]
    fn an_unreadable_annotation_names_no_wrapper() {
        for (source, expected) in [
            ("function f(): global.Promise<Box> {}", CallResult::Direct),
            ("function f(): Record<string, Box> {}", CallResult::Direct),
            (
                "function f(): Box | Other { return a; }",
                CallResult::Direct,
            ),
            (
                "function f(): Promise<Box[]> {}",
                CallResult::Wrapped(ResultWrapper::Promise),
            ),
            (
                "function f(): Box[][] {}",
                CallResult::Wrapped(ResultWrapper::Sequence),
            ),
            ("function f(): Array<Box> {}", CallResult::Direct),
        ] {
            assert_eq!(
                conclusion(source, "f", 0),
                expected,
                "`{source}`: only the outer spelling names the value's own shape"
            );
        }
    }

    /// The **callee** of a call expression is the name the call reaches, for a
    /// bare call and for a method call alike, and a receiver that is not a call
    /// names none — so a consumer that resolves names never reads the type a
    /// receiver spells where a declaration's result is what is wrapped.
    #[test]
    fn the_callee_is_the_name_the_call_reaches() {
        for (source, expected) in [
            ("make()", Some("make")),
            ("f.make()", Some("make")),
            ("f?.make()", Some("make")),
            ("f[0]", None),
            ("f", None),
            ("(f)", None),
        ] {
            let tokens = lex(source).tokens;
            // Each source is one bare expression, so the token the reader must
            // answer for is the one before the lexer's end marker.
            let end = tokens
                .iter()
                .rposition(|token| token.kind != TokenKind::Eof)
                .expect("a source with at least one token");
            assert_eq!(
                call_callee_name_index(&tokens, end)
                    .map(|index| token_text(source, &tokens[index])),
                expected,
                "`{source}`: the callee is named only for a call"
            );
        }
    }

    /// `is_wrapped` is the one predicate every consumer asks, so it is pinned on
    /// both answers rather than through a match at each call site.
    #[test]
    fn the_predicate_answers_the_same_conclusion() {
        assert!(!CallResult::Direct.is_wrapped());
        for wrapper in [
            ResultWrapper::Async,
            ResultWrapper::Promise,
            ResultWrapper::Sequence,
        ] {
            assert!(CallResult::Wrapped(wrapper).is_wrapped(), "{wrapper:?}");
        }
    }

    /// The name-token ranges of the declarations a caller collects from the
    /// binder's **function-like** symbols: every occurrence of `name` that opens
    /// a parameter list, minus the call site under test and the `f.` in
    /// `f.make()`. A call site is never a binder symbol, so the helper keeps it
    /// out the way the symbol tree would.
    fn candidates(tokens: &[Token], source: &str, name: &str, call: usize) -> Vec<TextRange> {
        tokens
            .iter()
            .enumerate()
            .filter(|(index, token)| {
                let before = index.checked_sub(1).map(|at| tokens[at].kind);
                *index != call
                    && token.kind == TokenKind::Ident
                    && token_text(source, token) == name
                    && tokens.get(index + 1).map(|next| next.kind) == Some(TokenKind::LParen)
                    && !matches!(before, Some(TokenKind::Dot | TokenKind::QuestionDot))
            })
            .map(|(_, token)| token.range)
            .collect()
    }

    /// The conclusion for the **last call** of `source`, through the whole rule.
    fn pinned(source: &str, name: &str) -> Option<CallResult> {
        let tokens = lex(source).tokens;
        let end = tokens
            .iter()
            .rposition(|token| token.kind == TokenKind::RParen)
            .expect("a source with at least one call");
        let callee = call_callee_name_index(&tokens, end).expect("the last token closes a call");
        callee_result(
            &tokens,
            source,
            callee,
            &candidates(&tokens, source, name, callee),
        )
    }

    /// A same-name declaration the call does **not** reach decides nothing: the
    /// rule narrows to the receiver's own type body first, so the wrapped `make`
    /// declared first cannot refuse the plain receiver — and the plain one
    /// declared first cannot answer for the wrapped receiver either.
    #[test]
    fn the_callee_is_pinned_to_the_receivers_own_type_body() {
        const DECLARATIONS: &str = "class Box { run(): void {} }\nclass AsyncFactory { async make(): Box { return new Box(); } }\nclass PlainFactory { make(): Box { return new Box(); } }\n";
        for (receiver, expected) in [
            (
                "const f = new PlainFactory();\nconst a = f.make();\n",
                Some(CallResult::Direct),
            ),
            (
                "const f = new AsyncFactory();\nconst a = f.make();\n",
                Some(CallResult::Wrapped(ResultWrapper::Async)),
            ),
            (
                "const f: AsyncFactory = new AsyncFactory();\nconst a = f.make();\n",
                Some(CallResult::Wrapped(ResultWrapper::Async)),
            ),
            // A body that declares no `make` of its own leaves the call unpinned
            // rather than reaching for the same-name declarations elsewhere.
            (
                "class Other { run(): void {} }\nconst f = new Other();\nconst a = f.make();\n",
                None,
            ),
        ] {
            let source = format!("{DECLARATIONS}{receiver}");
            assert_eq!(
                pinned(&source, "make"),
                expected,
                "`{receiver}`: only the receiver's own type body decides"
            );
        }
    }

    /// When the receiver names no type body the rule demands **one** survivor, and
    /// it reaches a factory's *written* result rather than the chain behind it —
    /// so the same file spelled twice decides the same way, and a receiver the
    /// tokens cannot follow decides nothing at all.
    #[test]
    fn an_unnameable_receiver_falls_back_to_one_candidate_and_no_further() {
        const DECLARATIONS: &str = "class Box { run(): void {} }\nclass AsyncFactory { async make(): Box { return new Box(); } }\nclass PlainFactory { make(): Box { return new Box(); } }\n";
        for (receiver, expected) in [
            // One hop, off the factory's written return annotation.
            (
                "function build(): AsyncFactory { return new AsyncFactory(); }\nconst f = build();\nconst a = f.make();\n",
                Some(CallResult::Wrapped(ResultWrapper::Async)),
            ),
            // The same factory without a written result stops the hop.
            (
                "function build() { return new AsyncFactory(); }\nconst f = build();\nconst a = f.make();\n",
                None,
            ),
            // A factory this file declares twice is a question the hop cannot answer.
            (
                "function build(): PlainFactory { return new PlainFactory(); }\nfunction build(): AsyncFactory { return new AsyncFactory(); }\nconst f = build();\nconst a = f.make();\n",
                None,
            ),
            // No binding this reader follows at all.
            (
                "function build(): AsyncFactory { return new AsyncFactory(); }\nconst a = build().make();\n",
                None,
            ),
        ] {
            let source = format!("{DECLARATIONS}{receiver}");
            assert_eq!(
                pinned(&source, "make"),
                expected,
                "`{receiver}`: the uniqueness requirement, and nothing past it"
            );
        }
    }

    /// A bare call reaches the module scope, which holds no single type body: the
    /// single declaration decides, and two same-name declarations do not.
    #[test]
    fn a_bare_call_needs_one_module_scope_declaration() {
        assert_eq!(
            pinned(
                "class Box { run(): void {} }\nasync function make(): Box { return new Box(); }\nconst a = make();\n",
                "make"
            ),
            Some(CallResult::Wrapped(ResultWrapper::Async)),
            "the only `make` decides"
        );
        assert_eq!(
            pinned(
                "class Box { run(): void {} }\nfunction make(): Box { return new Box(); }\nconst a = make();\n",
                "make"
            ),
            Some(CallResult::Direct),
            "and the only `make` decides when it is the plain one"
        );
        assert_eq!(
            pinned(
                "class Box { run(): void {} }\nasync function make(): Box { return new Box(); }\nfunction make(): Box { return new Box(); }\nconst a = make();\n",
                "make"
            ),
            None,
            "two module-scope declarations leave the call unpinned"
        );
    }

    /// A receiver whose type body is a declaration this file spells twice is a
    /// question the rule answers with the same discipline everywhere else.
    #[test]
    fn no_candidate_and_no_body_are_both_unpinned() {
        assert_eq!(
            pinned(
                "class Box { run(): void {} }\nfunction other(): Box { return new Box(); }\nconst a = other();\n",
                "make"
            ),
            None,
            "a callee this file does not declare names no wrapper"
        );
        assert_eq!(
            pinned("const a = f.make();\n", "make"),
            None,
            "and a receiver bound nowhere names none either"
        );
    }
}
