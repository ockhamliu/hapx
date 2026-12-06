//! The **written type annotation** readers: where a type starts and ends, what
//! a `:` spells, and whether a written type is one chain or a union /
//! intersection of chains.
//!
//! This is the annotation half of [`type_syntax`](super::type_syntax): it
//! answers "which token run is the annotation of this declarator/member/
//! parameter" ([`declaration_annotation`], [`annotation_chain`],
//! [`annotation_chain_nullish`], [`annotation_typeof_chain`],
//! [`read_type_annotation`], [`function_result_annotation`],
//! [`function_result_type_start`], [`declaration_type_region`],
//! [`type_region_end`], [`written_type_constituents`]), while the group readers
//! that tell a class/interface body from an object literal or a block stay in
//! [`type_syntax`](super::type_syntax).
//!
//! The type-naming readers of the *value* axis are separate: this module never
//! resolves a name, it only delimits the region a name was written in.
//!
//! Depends on: [`tokens`](super::tokens), and on
//! [`type_syntax`](super::type_syntax) for
//! [`expression_end`](super::type_syntax::expression_end).
use super::{
    tokens::{identifier_chain_at, token_text},
    type_syntax::expression_end,
};
use crate::analysis::receiver::{declaration_result, parameter_list_close, parameter_list_end};
use crate::syntax::{Token, TokenKind};

/// The dotted type-name chain **as a whole**, read from the token the
/// annotation starts at: `Box`, `ns.Box`, `window.WindowStage`.
///
/// The direction is load-bearing. Every caller hands over the annotation's
/// **first** type token — the one after the `:` — while [`identifier_chain`]
/// reads the token it is given as the chain's **last** one and walks left. Handing
/// a first token to it answers the single name that starts the annotation and
/// stops there, so a **qualified** annotation (`b: ns.Box`,
/// `windowStage: window.WindowStage`) never reaches the boundary check and the
/// whole annotation reads as unreadable: the value's declared type is lost and
/// the member access that depends on it falls back to the lexical rule or to no
/// answer at all. [`identifier_chain_at`] reads the chain both ways from a token
/// that is part of it, which is the reading a *first* token needs.
///
/// `None` when the token at `start` is no identifier, and for a token handed over
/// from the middle of a chain (a `.`-preceded token): the caller names the head,
/// and a chain whose head is not there is not this reader's chain.
fn annotation_name_chain(tokens: &[Token], start: usize) -> Option<(usize, usize)> {
    if tokens.get(start)?.kind != TokenKind::Ident {
        return None;
    }
    let (head, last) = identifier_chain_at(tokens, start);
    (head == start).then_some((head, last))
}

/// The dotted type-name chain that follows the `:` at `colon`: `Box`, `ns.Box`.
/// `None` when the annotation is not a plain dotted name, or when something
/// other than the end of the declaration's type position follows it (`Box |
/// null`, `Box[]`, `{ m(): void }`) — a compound annotation is not a proof this
/// layer can read.
pub(super) fn annotation_chain(
    tokens: &[Token],
    text: &str,
    colon: usize,
) -> Option<(usize, usize)> {
    if tokens.get(colon)?.kind != TokenKind::Colon {
        return None;
    }
    let (start, end) = annotation_name_chain(tokens, colon + 1)?;
    written_type_ends_before(tokens, text, end + 1).then_some((start, end))
}

/// The dotted type-name chain at `start`, tolerating a trailing run of
/// **nullish** union members: `Box`, `ns.Box`, `Box | null`, `Box | undefined`,
/// `Box | null | undefined`.
///
/// The reference reads every one of those as the body's own instance — it
/// type-checks through the union — and this layer reads the chain the same way,
/// which is why the shape is a *proof* here and not a guess
/// (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`). `None` for every other type: a union
/// of two bodies (`Box | Other`), an array, a type argument, a function type or
/// an unresolved name is not a proof this layer can read, so its caller keeps
/// failing closed.
///
/// `start` is the annotation's **first** type token, so the chain is read from
/// its head ([`annotation_name_chain`]); a **qualified** head is the whole chain
/// and not the one name it starts with, which is the defect this reader shares
/// with [`annotation_chain`].
fn annotation_chain_nullish(tokens: &[Token], text: &str, start: usize) -> Option<(usize, usize)> {
    let (start, end) = annotation_name_chain(tokens, start)?;
    let mut after = end + 1;
    while tokens.get(after).map(|token| token.kind) == Some(TokenKind::Pipe) {
        let word = tokens.get(after + 1)?;
        if word.kind != TokenKind::Ident
            || !matches!(token_text(text, word.range), "null" | "undefined")
        {
            return None;
        }
        after += 2;
    }
    tokens.get(after)?;
    written_type_ends_before(tokens, text, after).then_some((start, end))
}

/// What a **type annotation** at `start` spells, as far as this layer can read
/// it. The distinction between the last two outcomes is load-bearing: a union of
/// bodies is not "no annotation", and a caller that treated it as one fell back
/// to the value's **body** and narrowed the declared type away.
pub(super) enum TypeAnnotation {
    /// One dotted chain, with any number of **nullish** union members
    /// (`Box`, `ns.Box`, `Box | null`, `Box | null | undefined`): the value is
    /// that body's instance. The payload is the chain's last token.
    Chain(usize),
    /// A union of two or more readable dotted chains (`Box | Other`): the value
    /// is one of them, and the access exists only while **every** constituent
    /// carries the name ([`Navigation::union_receiver_proof`]).
    Union(Vec<(usize, usize)>),
    /// An annotation is present but this layer cannot read it (`Box[]`,
    /// `Record<string, Box>`, `() => Box`, a type parameter, an alias): no
    /// proof, and **no fallback** to an initializer or a body `return`.
    Unreadable,
}

/// The annotation whose first type token is at `start` (the token after the
/// `:`), read as [`TypeAnnotation`]. Never fails: an unreadable annotation is an
/// outcome, not an error, so its caller cannot mistake it for "no annotation".
fn read_type_annotation(tokens: &[Token], text: &str, start: usize) -> TypeAnnotation {
    let mut constituents: Vec<(usize, usize)> = Vec::new();
    let mut index = start;
    loop {
        let (chain_start, chain_end) = identifier_chain_at(tokens, index);
        if chain_start != index {
            return TypeAnnotation::Unreadable;
        }
        constituents.push((chain_start, chain_end));
        if tokens.get(chain_end + 1).map(|token| token.kind) == Some(TokenKind::Pipe) {
            index = chain_end + 2;
            continue;
        }
        // The written type ends where the declaration's type position ends.
        // Everything else — a `<`, a `[`, a `(`, an `=>` — means this is a type
        // the layer does not read.
        return match written_type_ends_before(tokens, text, chain_end + 1) {
            true => break,
            false => TypeAnnotation::Unreadable,
        };
    }
    // The nullish members add no instance and are dropped; the remaining
    // constituents must be names, and at least one must survive.
    let bodies: Vec<(usize, usize)> = constituents
        .into_iter()
        .filter(|(start, _)| !is_nullish_chain(tokens, text, *start))
        .collect();
    match bodies.as_slice() {
        [] => TypeAnnotation::Unreadable,
        [only] => TypeAnnotation::Chain(only.1),
        _ => TypeAnnotation::Union(bodies),
    }
}

/// Whether the chain starting at `start` spells the nullish type `null` or
/// `undefined` — the union members that add no instance.
fn is_nullish_chain(tokens: &[Token], text: &str, start: usize) -> bool {
    tokens.get(start).is_some_and(|token| {
        token.kind == TokenKind::Ident
            && matches!(token_text(text, token.range), "null" | "undefined")
    })
}

/// What a function-like declaration spells after its parameter list about its
/// result.
pub(super) enum FunctionResult {
    /// **No** return annotation at all: the body's own `return` expressions are
    /// the only source of its type.
    NoAnnotation,
    /// An annotation is present, read as far as the layer can.
    Annotated(TypeAnnotation),
    /// A direct call to the declaration hands out a **wrapper** around whatever
    /// the annotation or the body's `return` spells
    /// ([`crate::analysis::receiver::call_result`]): the **`async`** modifier's
    /// promise, an explicit `Promise<T>` or a `T[]`/tuple annotation. The
    /// written type is then the wrapper's **inner** type, not the value's, so
    /// every result reader fails closed for it rather than binding the access
    /// to the annotation's body.
    ///
    /// The navigation family reads only *that* a wrapper is there — every
    /// wrapper is refused alike, and no member of any of them is the inner
    /// body's — so the kind itself stays in the shared axis
    /// ([`crate::analysis::receiver::ResultWrapper`]), where the one consumer
    /// that reports it asks for it.
    Wrapped,
}

/// The return annotation of the function-like declaration whose name token is at
/// `name_index` (`function make(): Box`, `function opt(): Box | null`,
/// `function u(): Box | Other`, `declare function opaque(): Box`), as the
/// [`FunctionResult`] outcome.
///
/// The declaration is first put to the **shared call-result conclusion**
/// ([`crate::analysis::receiver::declaration_result`]): a declaration whose direct call
/// hands out a wrapper — its **`async`** modifier, an explicit `Promise<T>`, a
/// `T[]`/tuple annotation — answers [`FunctionResult::Wrapped`] before its
/// annotation is read, because its written type is that wrapper's **inner** type
/// and never the call result's (`R0-MEMBER-ASYNC-DECLARATION-RESULT`). The same
/// conclusion is what [`function_result_type_start`] answers `None` for, so the
/// annotation readers and the inferred-`return` reader cannot disagree.
pub(super) fn function_result_annotation(
    tokens: &[Token],
    text: &str,
    name_index: usize,
) -> FunctionResult {
    let Some(close) = parameter_list_close(tokens, name_index) else {
        return FunctionResult::NoAnnotation;
    };
    if declaration_result(tokens, text, name_index).is_wrapped() {
        return FunctionResult::Wrapped;
    }
    if tokens.get(close + 1).map(|token| token.kind) != Some(TokenKind::Colon) {
        return FunctionResult::NoAnnotation;
    }
    FunctionResult::Annotated(read_type_annotation(tokens, text, close + 2))
}

/// The first token of the **return type** a function-like declaration spells
/// after its parameter list — the token after the `:` — or `None` when the
/// declaration spells no return annotation at all (`const make = () => …`, a
/// method without one) and when that annotation is a wrapper's **inner** type
/// ([`crate::analysis::receiver::CallResult::hides_the_written_type`]): the
/// **`async`** modifier's written type is the promise's and never the call
/// result's, so the shape readers walk nothing rather than the annotated body.
///
/// An explicit `Promise<T>` and a `T[]`/tuple annotation keep their index: those
/// **are** the call result's own written type, and the **shape readers**
/// ([`Navigation::call_result_shape_verdict`]) classify them — deciding that the
/// access is a member of the promise or of the sequence rather than of the inner
/// body — which needs the annotation's own position rather than a
/// [`TypeAnnotation`] summary.
pub(super) fn function_result_type_start(
    tokens: &[Token],
    text: &str,
    name_index: usize,
) -> Option<usize> {
    let close = parameter_list_close(tokens, name_index)?;
    if tokens.get(close + 1)?.kind != TokenKind::Colon {
        return None;
    }
    let start = close + 2;
    (!declaration_result(tokens, text, name_index).hides_the_written_type()).then_some(start)
}

/// Whether an **unresolvable bare constituent of an intersection**, written as
/// `written`, keeps the properties the other constituents contribute.
///
/// The reference's `T & unknown`, `T & object`, `T & void` and `T & number` /
/// `string` / `boolean` / `bigint` / `symbol` / `true` / `false` all widen
/// nothing away, so `T`'s members survive and the access is the member's. Every
/// other bare name this reader cannot resolve — `any`, `never`, `null`,
/// `undefined`, or a name the program does not resolve, whose error type the
/// reference treats as `any` — takes the member away instead: the access is
/// `NO_RENAME_INFO` in both installs. The list is deliberately narrow, so a
/// constituent outside it fails closed through the caller rather than being
/// guessed neutral.
pub(super) fn neutral_intersection_constituent(written: &str) -> bool {
    matches!(
        written,
        "unknown"
            | "object"
            | "void"
            | "number"
            | "string"
            | "boolean"
            | "bigint"
            | "symbol"
            | "true"
            | "false"
    )
}
/// Whether a **written type** is a union (`|`) or an intersection (`&`) of
/// constituents rather than one type.
///
/// The two forms read differently — a union asks every constituent, an
/// intersection is decided by its absorbing members — but they are the same
/// token shape, and one question about which of the two a region is keeps the
/// two readers from disagreeing about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompositeKind {
    Union,
    Intersection,
}

/// The **written type** that starts at `start`, as the kind of composite it is
/// and the end token of every constituent in source order — the shape
/// [`Navigation::written_type_receiver_verdict`] reads.
///
/// The reader is deliberately narrow, because a wrong split is a wrong answer
/// rather than a miss: it splits only where the writer spells a top-level
/// `|`/`&` (nesting inside parentheses, brackets, braces and type-argument
/// angles is not a split), and every constituent must be **one dotted chain**
/// that the region boundary follows. A conditional type
/// (`boolean extends true ? A : B`) and every other shape — a mapped type, a
/// template literal type, a function type, a constituent with type arguments —
/// answers `None`, and the caller keeps failing closed rather than guessing a
/// constituent.
///
/// A chain the region continues (`Box[]`, `Array<Box>`) answers `None` too: the
/// constituent is that whole type, not the name it starts with, and this reader
/// does not model it.
pub(super) fn written_type_constituents(
    tokens: &[Token],
    start: usize,
) -> Option<(CompositeKind, Vec<usize>)> {
    let mut kind: Option<CompositeKind> = None;
    let mut ends = Vec::new();
    let mut index = start;
    loop {
        let (chain_start, chain_end) = identifier_chain_at(tokens, index);
        if chain_start != index || tokens.get(index)?.kind != TokenKind::Ident {
            return None;
        }
        match tokens.get(chain_end + 1)?.kind {
            TokenKind::Pipe | TokenKind::Amp => {
                let written = match tokens[chain_end + 1].kind {
                    TokenKind::Pipe => CompositeKind::Union,
                    _ => CompositeKind::Intersection,
                };
                match kind {
                    Some(previous) if previous != written => return None,
                    None => kind = Some(written),
                    _ => {}
                }
                ends.push(chain_end);
                index = chain_end + 2;
            }
            boundary if type_region_boundary(boundary) => {
                ends.push(chain_end);
                return kind.map(|kind| (kind, ends));
            }
            _ => return None,
        }
    }
}

/// The type annotation that follows the name token at `name_index`, skipping an
/// optional `?`/`!` between (`b?: Box`, `b!: Box`), where the type is a dotted
/// chain or a nullish union of one (`b: Box`, `b: ns.Box`, `b: Box | null`,
/// `b: ns.Box | null`).
///
/// The nullish members are not a widening of *what counts as a proof*: the
/// reference reads `b: Box | null` + `b.run()` as the instance member (it
/// type-checks through the union), and a value the annotation types is a
/// construction of the body, never its static side, whatever the union spells.
pub(super) fn declaration_annotation(
    tokens: &[Token],
    text: &str,
    name_index: usize,
) -> Option<(usize, usize)> {
    let mut index = name_index + 1;
    if tokens
        .get(index)
        .is_some_and(|token| matches!(token.kind, TokenKind::Question | TokenKind::Exclamation))
    {
        index += 1;
    }
    if tokens.get(index)?.kind != TokenKind::Colon {
        return None;
    }
    annotation_chain_nullish(tokens, text, index + 1)
}

/// The dotted chain of a `: typeof <chain>` annotation (`x: typeof C`,
/// `x: typeof ns.C`): the type body's **static** side, the one annotation form
/// that flips the side every other annotation reads.
///
/// `None` for every annotation that is no plain `typeof` chain, and for a
/// `typeof` chain something other than a declaration boundary follows
/// (`typeof C | null`, `typeof C[]`, `type Alias = typeof C`): those are not a
/// proof this layer can read, so the caller keeps failing closed.
pub(super) fn annotation_typeof_chain(
    tokens: &[Token],
    text: &str,
    name_index: usize,
) -> Option<(usize, usize)> {
    let mut index = name_index + 1;
    if tokens
        .get(index)
        .is_some_and(|token| matches!(token.kind, TokenKind::Question | TokenKind::Exclamation))
    {
        index += 1;
    }
    if tokens.get(index)?.kind != TokenKind::Colon {
        return None;
    }
    let keyword = index + 1;
    if tokens.get(keyword)?.kind != TokenKind::Ident
        || token_text(text, tokens[keyword].range) != "typeof"
    {
        return None;
    }
    let (start, end) = annotation_name_chain(tokens, keyword + 1)?;
    written_type_ends_before(tokens, text, end + 1).then_some((start, end))
}

/// The index of the **last token of the type position** that follows the
/// declaration name at `name_index`, as `(start, end)` — the region a
/// conservative "this declaration's type mentions the body" scan reads:
///
/// * a declarator's annotation (`box: Box | null`), from the `:` to the
///   declarator's own `=` (or its `;`/`,` when it has no initializer);
/// * a function's **return** annotation (`make(): Box | null`), read after the
///   parameter list so a parameter's own annotation is never part of it, to the
///   body brace or the signature's `;`.
///
/// `None` when the declaration spells no type at all (`const box = new Box()`).
/// `[`declaration_annotation`] answers the *precise* question ("is this a bare
/// chain to the body?"); this accessor is the raw span the conservative half
/// needs, because a union, an array, a type argument or a function type is
/// exactly what it cannot parse and exactly what may still mention the body
/// (`R0-MEMBER-VALUE-EXPORT-ANNOTATION-GAP`).
pub(super) fn declaration_type_region(
    tokens: &[Token],
    name_index: usize,
) -> Option<(usize, usize)> {
    let mut index = name_index + 1;
    if tokens
        .get(index)
        .is_some_and(|token| matches!(token.kind, TokenKind::Question | TokenKind::Exclamation))
    {
        index += 1;
    }
    if tokens.get(index)?.kind == TokenKind::LParen {
        // A function-like declaration: skip its own parameter list first, so a
        // parameter annotation (`f(b: Box): Other`) is never the return type.
        let close = parameter_list_end(tokens, index)?;
        return Some(type_region_end(tokens, close + 1, RegionEnd::BodyBrace));
    }
    if tokens.get(index)?.kind != TokenKind::Colon {
        return None;
    }
    Some(type_region_end(tokens, index + 1, RegionEnd::Initializer))
}

/// What terminates a type region: a declarator's `=`/`;`/`,`, or a function
/// signature's body brace / `;`.
#[derive(Clone, Copy)]
enum RegionEnd {
    Initializer,
    BodyBrace,
}

/// The span `[start, end)` of a type region, ended by the first depth-zero token
/// [`RegionEnd`] names. Group depth is tracked through `()`, `[]` and `{}`, and
/// angle depth through `<`/`>` (including the `>>` and `>>>` a nested generic
/// lexes as), so a `,` inside `Record<string, Box>` and a `=>` inside
/// `() => Box` do not end the region while the declarator's own `=` does.
fn type_region_end(tokens: &[Token], start: usize, end_kind: RegionEnd) -> (usize, usize) {
    let mut index = start;
    let mut depth = 0usize;
    let mut angles = 0usize;
    while let Some(token) = tokens.get(index) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                if depth == 0
                    && matches!(end_kind, RegionEnd::BodyBrace)
                    && token.kind == TokenKind::LBrace
                {
                    return (start, index);
                }
                depth += 1;
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                if depth == 0 {
                    return (start, index);
                }
                depth -= 1;
            }
            TokenKind::Lt => angles += 1,
            TokenKind::Gt => angles = angles.saturating_sub(1),
            TokenKind::GtGt => angles = angles.saturating_sub(2),
            TokenKind::GtGtGt => angles = angles.saturating_sub(3),
            TokenKind::Semi | TokenKind::Comma if depth == 0 && angles == 0 => {
                return (start, index);
            }
            TokenKind::Eq if depth == 0 && angles == 0 => {
                if matches!(end_kind, RegionEnd::Initializer) {
                    return (start, index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    (start, index)
}
/// The value or type source that follows a declarator's binding pattern, read
/// from the token after the pattern's closing brace: the initializer after `=`
/// (`const { m } = new Box()`), the annotation chain after `:`
/// (`const { m }: Box = …`), or both.
pub(super) fn declarator_source(
    tokens: &[Token],
    text: &str,
    after: usize,
) -> (Option<usize>, Option<(usize, usize)>) {
    let mut index = after;
    let mut annotation = None;
    if tokens
        .get(index)
        .is_some_and(|token| token.kind == TokenKind::Colon)
    {
        let Some(chain) = annotation_chain(tokens, text, index) else {
            return (None, None);
        };
        annotation = Some(chain);
        index = chain.1 + 1;
    }
    if tokens
        .get(index)
        .is_some_and(|token| token.kind == TokenKind::Eq)
    {
        return (expression_end(tokens, index + 1), annotation);
    }
    (None, annotation)
}

/// Whether `kind` ends a **type position**: the boundary tokens a declaration's
/// annotation runs into (`const x: Box = …`, `function make(): Box { … }`,
/// `type A = Box;`, `(x: Box)`, `[Box]`), and end of file, where a declaration
/// may end without any terminator at all (`declare function opaque(): Box` at
/// the end of an ambient file). A type region that ends in one of these is read
/// to its end; anything else means the annotation continues into a syntax the
/// shape readers must consider (`Box | null`, `Box & Other`, `Array<Box>`).
pub(super) fn type_region_boundary(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Eq
            | TokenKind::Comma
            | TokenKind::Semi
            | TokenKind::RParen
            | TokenKind::LBrace
            | TokenKind::RBrace
            | TokenKind::RBracket
            | TokenKind::Eof
    )
}

/// Whether the **written type** that has just been read ends before the token
/// at `after` — the one fact every annotation reader shares about the end of a
/// type position.
///
/// A type position ends at a [`type_region_boundary`] token, and, for a
/// declaration written without its optional terminator, at the
/// **automatic-semicolon-insertion boundary** the parser itself accepts
/// ([`crate::syntax::ends_declaration`]): end of file, or a line break before
/// the next declaration head. That is the shape every ambient declaration file
/// may ship — `@ohos/hypium` 1.0.25 writes `export declare function
/// expect(actualValue?: allExpectType): Assert` with no `;` at `index.ets`:93 and
/// `export function expect(actualValue?: any): Assert` at `index.d.ts`:97 — and
/// without this arm the whole annotation read as unreadable, so the declaration
/// kept its name but lost its result type.
///
/// It is deliberately the parser's own predicate rather than a second grammar:
/// a token that continues a type (`|`, `&`, `<`, `[`, `.`, `?`, `=>`) never
/// starts a declaration, so no type is cut in half here.
pub(super) fn written_type_ends_before(tokens: &[Token], text: &str, after: usize) -> bool {
    match tokens.get(after) {
        Some(next) => {
            type_region_boundary(next.kind) || crate::syntax::ends_declaration(tokens, text, after)
        }
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::lex;

    /// The index of the `occurrence`-th identifier token spelling `name`.
    fn name_token(tokens: &[Token], source: &str, name: &str, occurrence: usize) -> usize {
        tokens
            .iter()
            .enumerate()
            .filter(|(_, token)| {
                token.kind == TokenKind::Ident && token_text(source, token.range) == name
            })
            .nth(occurrence)
            .map(|(index, _)| index)
            .unwrap_or_else(|| panic!("`{name}`#{occurrence} is not in `{source}`"))
    }

    /// The object-literal method the integration suite cannot reach on this
    /// baseline: the **result reader** recognises the wrapper the `async`
    /// modifier spells and fails closed, while its non-async sibling keeps its
    /// annotation. This is the layer-down evidence for
    /// `R0-MEMBER-ASYNC-DECLARATION-RESULT` on `{ async f() {} }`, independent of
    ///  receiver axis.
    #[test]
    fn the_result_readers_recognise_an_object_literal_async_method() {
        let async_source = "const o = { async f(): Box { return new Box(); } };";
        let async_tokens = lex(async_source).tokens;
        let f = name_token(&async_tokens, async_source, "f", 0);
        assert!(matches!(
            function_result_annotation(&async_tokens, async_source, f),
            FunctionResult::Wrapped
        ));
        assert_eq!(
            function_result_type_start(&async_tokens, async_source, f),
            None
        );

        let sync_source = "const o = { f(): Box { return new Box(); } };";
        let sync_tokens = lex(sync_source).tokens;
        let f = name_token(&sync_tokens, sync_source, "f", 0);
        assert!(matches!(
            function_result_annotation(&sync_tokens, sync_source, f),
            FunctionResult::Annotated(_)
        ));
        assert!(function_result_type_start(&sync_tokens, sync_source, f).is_some());
    }

    /// The shared wrapper conclusion reaches **both** readers, and it splits
    /// them exactly where the two wrappers differ.
    ///
    /// The annotation reader refuses every wrapper, because no reader may hand a
    /// caller the inner body. The shape reader refuses only the **`async`**
    /// modifier, whose written type is the promise's *inner* type: an explicit
    /// `Promise<T>` and a `T[]`/tuple annotation **are** the call result's own
    /// written type, and `call_result_shape_verdict` needs their position to
    /// classify the access as a member of the promise or of the sequence rather
    /// than of the inner body — which is what keeps a `Box[]` rename from
    /// rewriting an access the annotation denies.
    #[test]
    fn the_result_readers_refuse_every_wrapper_spelling() {
        for (source, wrapped, hides) in [
            ("async function f(): Box { return new Box(); }", true, true),
            (
                "function f(): Promise<Box> { return new Box(); }",
                true,
                false,
            ),
            ("function f(): Box[] { return []; }", true, false),
            (
                "function f(): [Box, string] { return [a, 'b']; }",
                true,
                false,
            ),
            ("function f(): Box { return new Box(); }", false, false),
        ] {
            let tokens = lex(source).tokens;
            let f = name_token(&tokens, source, "f", 0);
            assert_eq!(
                matches!(
                    function_result_annotation(&tokens, source, f),
                    FunctionResult::Wrapped
                ),
                wrapped,
                "`{source}`: the annotation reader refuses every wrapped result"
            );
            assert_eq!(
                function_result_type_start(&tokens, source, f).is_some(),
                !hides,
                "`{source}`: the shape reader walks only an annotation that is the call result's own type"
            );
        }
    }

    /// The **declaration-ending** arm of the shared type-region fact: an
    /// ambient signature written without its optional `;` still reads its whole
    /// result type, while a continuation that follows the chain keeps the type
    /// open — so `Box | Other` stays a union and `Box[]` stays unreadable rather
    /// than being cut down to `Box`.
    #[test]
    fn a_bodyless_signature_ends_its_result_type_without_a_semicolon() {
        for source in [
            // End of file, the next declaration on a new line, and the `;` form
            // are all the declaration's own end.
            "declare function f(): Box",
            "declare function f(): Box\nexport declare function g(): Other",
            "declare function f(): Box\nconst value = 1;",
            "declare function f(): Box;",
        ] {
            let tokens = lex(source).tokens;
            let f = name_token(&tokens, source, "f", 0);
            assert_eq!(
                match function_result_annotation(&tokens, source, f) {
                    FunctionResult::Annotated(TypeAnnotation::Chain(end)) => Some(end),
                    FunctionResult::Wrapped => panic!("`{source}`: the result is a wrapper"),
                    FunctionResult::NoAnnotation => panic!("`{source}`: the result is unannotated"),
                    FunctionResult::Annotated(_) => panic!("`{source}`: the result is no chain"),
                },
                Some(name_token(&tokens, source, "Box", 0)),
                "`{source}`: the annotation ends at the declaration's own end"
            );
        }

        let union = "declare function f(): Box | Other\nexport declare function g(): void";
        let union_tokens = lex(union).tokens;
        assert!(
            matches!(
                function_result_annotation(
                    &union_tokens,
                    union,
                    name_token(&union_tokens, union, "f", 0)
                ),
                FunctionResult::Annotated(TypeAnnotation::Union(_))
            ),
            "a union that spans the line break is still read as a union"
        );

        let array = "declare function f(): Box[]";
        let array_tokens = lex(array).tokens;
        let f = name_token(&array_tokens, array, "f", 0);
        assert!(
            matches!(
                function_result_annotation(&array_tokens, array, f),
                FunctionResult::Wrapped
            ),
            "an array annotation is the sequence wrapper, never the body it starts with"
        );
    }
}
