//! The token memo and the token-run primitives — the family's one coordinate
//! boundary.
//!
//! [`Navigation::tokens`](super::Navigation::tokens) is the **only** place the
//! family lexes a document: it memoizes one shared token run per file path for
//! the request's lifetime, and every reader of a token run goes through it
//! (`R0-MEMBER-OCCURRENCE-SCOPE`'s scan asks the resolver once per token, so a
//! second lex per question would make one rename quadratic). `tests/architecture/layer_guard.rs`
//! pins this: inside `src/features/**` only this module may spell `lex(` or
//! convert an LSP position — the caret's own position → offset conversion
//! ([`caret_offset`]) and the internal → display rendering
//! ([`rendered_location`]) live here beside the memo for that reason.
//!
//! The rest of the module is the token-run algebra the axes are built from:
//! identifier chains ([`identifier_chain`], [`identifier_chain_at`],
//! [`token_index_at`]), bracket matching ([`enclosing_group`],
//! [`matching_group_end`], [`matching_group_start`]), receiver ends
//! ([`receiver_end`], [`receiver_value_end`], [`receiver_wrapping_end`],
//! [`receiver_assertion_end`], [`receiver_is_value_flow`]), `new`-callee ends
//! ([`new_callee_end`], [`new_callee_group`], [`receiver_is_construction`]),
//! property-access shape ([`is_property_access`]), and the member-side readers
//! ([`member_side`], [`member_side_is`], [`member_fallback_places`],
//! [`class_element_head`], [`element_head_side`], [`is_static_modifier`],
//! [`is_member_modifier`]).
//!
//! Depends on: [`model`](super::model) only.

use super::{Navigation, Side};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::symbol::Symbol;
use crate::syntax::member_head::{is_declaration_modifier, starts_reference_member_head};
use crate::syntax::{Token, TokenKind, lex};
use crate::text::document::Document;
use crate::text::{TextPosition, TextRange};
use std::sync::Arc;

/// The caret entry's LSP position → byte offset conversion.
///
/// It lives beside the token memo because this module is the family's **one**
/// coordinate boundary: `tests/architecture/layer_guard.rs` pins that inside `src/features/**`
/// only one file may spell `lex(`, `.offset(` or `.position(`, and the memo's
/// module is that file — the same reason [`rendered_location`] is here.
pub(super) fn caret_offset(document: &Document, position: lsp_types::Position) -> TextPosition {
    u32::from(document.line_index().offset(document.text(), position)).into()
}

/// Whether `range` is inside the file's static ETS package header.
///
/// The header is module identity, not a declaration or a reference: `package`
/// and every dotted segment spell no symbol, even when a member of the same
/// package has the same name. Every bare-name scan consults this before it
/// classifies a token.
pub(super) fn in_package_header(file: &LoadedModule, range: TextRange) -> bool {
    file.tree
        .package_headers
        .iter()
        .any(|header| header.contains_range(range))
}

/// Whether the identifier token at `index` is the name side of a property
/// access: the token before it is `.` or `?.`.
pub(super) fn is_property_access(tokens: &[Token], index: usize) -> bool {
    index > 0
        && matches!(
            tokens[index - 1].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
}

/// The index of the receiver expression's last token for the access whose name
/// token is at `index`, read off the flat token list: the name token's
/// predecessor is the `.`/`?.`/`[`, so the receiver expression ends two tokens
/// before it.
///
/// A `)` there is the receiver's own last token whether it closes a call, a
/// construction or a redundant group: the value-flow proofs decide which
/// ([`call_callee_end`], [`new_callee_end`], [`receiver_wrapping_end`]), and a
/// shape none of them reads stays unprovable rather than being mistaken for a
/// name (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`).
pub(super) fn receiver_end(index: usize) -> Option<usize> {
    index.checked_sub(2)
}

/// The last token of a `new C(…)` construction's callee chain, when the group
/// that ends at `end` is a matched parenthesis pair whose callee is preceded by
/// the `new` keyword: `C` of `new C(…)`, `ns.C` of `new ns.C(…)`. `None` for a
/// plain call (`factory()`), whose result this layer cannot type.
pub(super) fn new_callee_end(text: &str, tokens: &[Token], end: usize) -> Option<usize> {
    if tokens.get(end)?.kind != TokenKind::RParen {
        return None;
    }
    let mut open = end;
    let mut depth = 0usize;
    loop {
        match tokens[open].kind {
            TokenKind::RParen => depth += 1,
            TokenKind::LParen => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        open = open.checked_sub(1)?;
    }
    let callee = open.checked_sub(1)?;
    let (start, _) = identifier_chain(tokens, callee)?;
    let before = start.checked_sub(1)?;
    (token_text(text, tokens[before].range) == "new").then_some(callee)
}

/// The `(` group that holds a **conditional construction's** callee:
/// `new (c ? A : B)(…)` answers the group's opener, so a caller can read the
/// conditional's branches.
///
/// `None` for every other construction — a plain callee is
/// [`new_callee_end`]'s question — and for a `new` whose parentheses do not sit
/// exactly where the shape says (`new (c ? A : B)` with no argument list, a
/// damaged run).
pub(super) fn new_callee_group(text: &str, tokens: &[Token], end: usize) -> Option<usize> {
    if tokens.get(end)?.kind != TokenKind::RParen {
        return None;
    }
    let args_open = matching_group_start(tokens, end)?;
    let callee = args_open.checked_sub(1)?;
    if tokens[callee].kind != TokenKind::RParen {
        return None;
    }
    let group_open = matching_group_start(tokens, callee)?;
    let before = group_open.checked_sub(1)?;
    (token_text(text, tokens[before].range) == "new").then_some(group_open)
}

/// The last token of every **value branch** of the conditional expression the
/// group braced by `open` and `close` holds, in source order — the "then" and
/// "else" arms, with a nested conditional contributing its own arms wherever it
/// sits: `c ? A : d ? B : C` answers `A`, `B`, `C`, and
/// `c ? (d ? A : B) : C` answers `A`, `B`, `C` as well.
///
/// Every branch must be **one dotted chain** once its wrapping parentheses are
/// stripped, and a branch that is a conditional of its own contributes its arms
/// instead of a body of its own. A branch of any other expression shape is no
/// type name this reader can place, so the whole conditional answers `None` and
/// the caller fails closed. An empty answer for a group that holds no
/// conditional and for one whose `?`/`:` the scan cannot pair.
pub(super) fn conditional_branch_ends(
    tokens: &[Token],
    open: usize,
    close: usize,
) -> Option<Vec<usize>> {
    let mut ends = Vec::new();
    conditional_arm_ends(tokens, open, close, &mut ends)?;
    Some(ends)
}

/// The arm ends of one conditional expression inside the group `[open, close)`,
/// pushed onto `ends`: its `then` arm's end, then — for an arm that is a
/// conditional of its own — that arm's own ends in its place.
fn conditional_arm_ends(
    tokens: &[Token],
    open: usize,
    close: usize,
    ends: &mut Vec<usize>,
) -> Option<()> {
    let question = top_level_token(tokens, open + 1, close, TokenKind::Question)?;
    let colon = top_level_token(tokens, question + 1, close, TokenKind::Colon)?;
    let then_end = colon.checked_sub(1)?;
    // A branch that is a conditional of its own — bare or wrapped in
    // parentheses — contributes its own arms rather than one body.
    match naked_conditional(tokens, question + 1, then_end) {
        Some((inner_open, inner_close)) => {
            conditional_arm_ends(tokens, inner_open, inner_close, ends)?;
        }
        None => {
            let (then_start, then_end) = identifier_chain(tokens, then_end)?;
            if then_start != question + 1 {
                return None;
            }
            ends.push(then_end);
        }
    }
    let final_end = close.checked_sub(1)?;
    match naked_conditional(tokens, colon + 1, final_end) {
        Some((inner_open, inner_close)) => {
            conditional_arm_ends(tokens, inner_open, inner_close, ends)
        }
        None => {
            let (final_start, final_end) = identifier_chain(tokens, final_end)?;
            if final_start != colon + 1 {
                return None;
            }
            ends.push(final_end);
            Some(())
        }
    }
}

/// The `(open, close)` of the group the token run `[start, end]` is, when that
/// run is a **parenthesised conditional expression** and nothing else: the run
/// is one balanced `( … )` pair whose inside spells a `?` at depth zero. `None`
/// for a bare chain, for a group that wraps something else and for a damaged
/// run.
fn naked_conditional(tokens: &[Token], start: usize, end: usize) -> Option<(usize, usize)> {
    if tokens.get(start)?.kind != TokenKind::LParen || start >= end {
        return None;
    }
    if matching_group_end(tokens, start)? != end {
        return None;
    }
    top_level_token(tokens, start + 1, end, TokenKind::Question)?;
    Some((start, end))
}

/// The index of the first token of kind `wanted` in `[from, to)` that no group
/// nests inside — the `?`/`:` a conditional expression pairs.
fn top_level_token(tokens: &[Token], from: usize, to: usize, wanted: TokenKind) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = from;
    while index < to {
        let kind = tokens.get(index)?.kind;
        if kind == wanted && depth == 0 {
            return Some(index);
        }
        match kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// The last token of the expression inside the **wrapping parentheses** around
/// the expression ending at `end`: `(new Box())` answers the inner `)`, so the
/// value-flow proofs read what the parentheses wrap rather than the group
/// (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`).
///
/// A `)` this does not strip is a **call's or construction's own** parenthesis:
/// the token before its matching `(` is a callee — a name, another `)`, a `]` or
/// a `>` — and a group that continues an expression is no redundant wrapper.
fn receiver_wrapping_end(tokens: &[Token], end: usize) -> usize {
    let mut end = end;
    while tokens.get(end).map(|token| token.kind) == Some(TokenKind::RParen) {
        let Some(open) = matching_group_start(tokens, end) else {
            return end;
        };
        // An empty group is no expression, and a group whose opener continues a
        // callee is that callee's argument list.
        if open + 1 >= end {
            return end;
        }
        if open > 0
            && matches!(
                tokens[open - 1].kind,
                TokenKind::Ident
                    | TokenKind::RParen
                    | TokenKind::RBracket
                    | TokenKind::RBrace
                    | TokenKind::Gt
                    | TokenKind::GtGt
                    | TokenKind::GtGtGt
            )
        {
            return end;
        }
        end -= 1;
    }
    end
}

/// The last token of the receiver expression `end` reads, with its **postfix
/// non-null assertions** stripped: `this.b!.m` answers the `b`, so the value the
/// access reads is the one the assertion passes through. A `!` that ends the
/// receiver is always postfix — a prefix negation cannot end an expression —
/// and an assertion asserts the value's type, it does not change it
/// (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`).
fn receiver_assertion_end(tokens: &[Token], end: usize) -> usize {
    let mut end = end;
    while tokens.get(end).map(|token| token.kind) == Some(TokenKind::Exclamation) {
        end = end.saturating_sub(1);
    }
    end
}

/// The last token of the receiver expression ending at `end` with every
/// redundant wrapper removed: the **wrapping parentheses**
/// ([`receiver_wrapping_end`]) and the **postfix non-null assertions**
/// ([`receiver_assertion_end`]) the value passes through, in either nesting
/// order (`(x)!.m`, `(x!)!.m`).
pub(super) fn receiver_value_end(tokens: &[Token], end: usize) -> usize {
    let mut end = end;
    loop {
        let stripped = receiver_assertion_end(tokens, receiver_wrapping_end(tokens, end));
        if stripped == end {
            return end;
        }
        end = stripped;
    }
}

/// The last token of the **callee** of the call whose argument list closes at
/// `end`: `make` of `make()`, `make` of `ns.make()`, `get` of `h.get()`. `None`
/// for a construction (whose callee [`new_callee_end`] reads as a type name),
/// for a parenthesised expression and for every other shape.
pub(crate) fn call_callee_end(tokens: &[Token], end: usize) -> Option<usize> {
    if tokens.get(end)?.kind != TokenKind::RParen {
        return None;
    }
    let open = matching_group_start(tokens, end)?;
    let callee = open.checked_sub(1)?;
    identifier_chain(tokens, callee).map(|(_, last)| last)
}

/// Whether the receiver expression ending at `end` is a **value-flow** receiver:
/// a call result (`make()`, `new Box()`), or a member chain whose head is one
/// (`make().box`, `new Box().a.b`).
///
/// A lexical rule can never place such a receiver — its head is no name the
/// file's scopes bind — so an access this layer cannot prove is a candidate that
/// must **fail closed** rather than be handed to the fallback
/// ([`Navigation::member_spelling`], `R0-MEMBER-RECEIVER-TYPE-INFERENCE`).
pub(super) fn receiver_is_value_flow(tokens: &[Token], end: usize) -> bool {
    let mut at = receiver_value_end(tokens, end);
    loop {
        match tokens.get(at).map(|token| token.kind) {
            // A call's own `)` (or a construction's): the value is a result, not
            // a name.
            Some(TokenKind::RParen) => return true,
            Some(TokenKind::Ident) => {
                if at >= 2
                    && matches!(tokens[at - 1].kind, TokenKind::Dot | TokenKind::QuestionDot)
                    && matches!(tokens[at - 2].kind, TokenKind::Ident | TokenKind::RParen)
                {
                    // The head is the name itself, or a call/construction (whose
                    // parentheses `receiver_value_end` passes through, so the
                    // walk reaches the call's own `)` and answers `true`).
                    at = receiver_value_end(tokens, at - 2);
                    continue;
                }
                return false;
            }
            _ => return false,
        }
    }
}

/// The index of the opener of the innermost group that contains the token at
/// `at`: its `{`, `[` or `(`. Bracket kinds share one depth counter, so a
/// mismatched pair can never be read as a match.
pub(super) fn enclosing_group(tokens: &[Token], at: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = at;
    while index > 0 {
        index -= 1;
        match tokens[index].kind {
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth += 1,
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                if depth == 0 {
                    return Some(index);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

/// The index of the token that closes the group opened at `open`.
pub(crate) fn matching_group_end(tokens: &[Token], open: usize) -> Option<usize> {
    if !matches!(
        tokens.get(open)?.kind,
        TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace
    ) {
        return None;
    }
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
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

/// The index of the token that opens the group closed at `close`.
pub(crate) fn matching_group_start(tokens: &[Token], close: usize) -> Option<usize> {
    if !matches!(
        tokens.get(close)?.kind,
        TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace
    ) {
        return None;
    }
    let mut depth = 0usize;
    for index in (0..=close).rev() {
        match tokens[index].kind {
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth += 1,
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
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

/// How many enclosing groups a bounded ancestor walk may step through before
/// it fails closed.
///
/// The walks that read it (`this` receiver proofs, declaration and value-shape
/// reads, object-literal scans) step one group at a time and each step rescans
/// the tokens to its left, so the cap bounds the work a pathological source can
/// force. It counts **lexical** groups, not semantic owners: every ArkUI
/// container (`Column() { … }`) is a transparent group the `this` walk must
/// pass, so a realistic UI tree spends most of the budget before it reaches the
/// enclosing method. A cap of eight is exhausted by a page only a few
/// containers below `build()`; 64 keeps realistic nesting resolvable while the
/// rescans stay bounded.
pub(super) const GROUP_DEPTH: usize = 64;

/// The dotted identifier chain that ends at token `end` as `(start, end)` —
/// the first and last identifier token of `a.b.c`. The two are two tokens apart
/// per extra name (dots sit between them), so the number of names is
/// `(end - start) / 2 + 1`.
pub(crate) fn identifier_chain(tokens: &[Token], end: usize) -> Option<(usize, usize)> {
    if tokens[end].kind != TokenKind::Ident {
        return None;
    }
    let mut start = end;
    while start >= 2
        && matches!(
            tokens[start - 1].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
        && tokens[start - 2].kind == TokenKind::Ident
    {
        start -= 2;
    }
    Some((start, end))
}

/// The index of the token whose range contains `offset`: token ranges are
/// sorted and disjoint, so one binary search answers it. The occurrence scan
/// asks this once per token of a file, which keeps a scan linear in the file's
/// token count rather than quadratic.
pub(crate) fn token_index_at(tokens: &[Token], offset: TextPosition) -> Option<usize> {
    let index = tokens.partition_point(|token| token.range.end() <= offset);
    let token = tokens.get(index)?;
    (token.range.start() <= offset).then_some(index)
}

/// The **whole** dotted chain the identifier token at `index` belongs to, as
/// its first and last identifier indices, `.`/`?.`-separated: the chain of
/// `unit` in `outer.route.unit` is `outer … unit`, and so is the chain of
/// `outer`. [`identifier_chain`] reads one direction only (the path that ends
/// at a token), and resolving a **namespace path** needs both: the head to
/// resolve the qualifier and the tail to name the member
/// (`R0-QUALIFIED-MEMBER-RESOLUTION`).
pub(super) fn identifier_chain_at(tokens: &[Token], index: usize) -> (usize, usize) {
    let start = identifier_chain(tokens, index).map_or(index, |(start, _)| start);
    let mut last = index;
    while last + 2 < tokens.len()
        && matches!(
            tokens[last + 1].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
        && tokens[last + 2].kind == TokenKind::Ident
    {
        last += 2;
    }
    (start, last)
}

/// `uri:line+character` of `range` in `file`, the rendering the refusal
/// messages use.
pub(super) fn rendered_location(file: &LoadedModule, range: TextRange) -> String {
    let start = file
        .document
        .line_index()
        .position(file.document.text(), range.start());
    format!("{}:{}+{}", file.uri, start.line, start.character)
}

/// The side the member symbol `member` is declared on, read off the `static`
/// modifier that precedes its own name token in the declaring file's tokens.
///
/// `None` when the name token is not found — the caller then fails closed
/// rather than treating the member as an instance member
/// ([`Navigation::member_spelling`]).
pub(super) fn member_side(tokens: &[Token], text: &str, member: &Symbol) -> Option<Side> {
    let index = tokens
        .iter()
        .position(|token| token.range == member.name_range)?;
    // Walk back over the member's own head (`static m()`, `public static m()`,
    // `static get m()`, `static x = …`). The walk never leaves the member's own
    // span, so a previous element's modifier can never be read as this one's.
    let mut at = index;
    while at > 0 {
        let before = tokens[at - 1];
        if u32::from(before.range.start()) < u32::from(member.range.start())
            || before.kind != TokenKind::Ident
            || !is_member_modifier(token_text(text, before.range))
        {
            break;
        }
        at -= 1;
    }
    // A `static` in the head run is the modifier: the walk stopped at any token
    // that is no modifier, and a member whose **own name** is `static`
    // (`static() {}`, `static = 1`) has no head run at all.
    Some(
        match (at..index).any(|index| is_static_modifier(tokens, text, index)) {
            true => Side::Static,
            false => Side::Instance,
        },
    )
}

/// Whether the document-symbol fallback may answer the member of `body` on
/// `side` at a token whose own position is `enclosing` (`None` for a token in no
/// member body), when `members` are all the file's same-named members.
///
/// Inside a member body the position **proves** the side, and only the
/// enclosing body's own member of that side may answer: any other same-named
/// member is a different symbol, and answering it would merge the two
/// (`R0-MEMBER-THIS-STATIC-SCOPE`). Outside every member body the position
/// proves nothing, so a member answers only when the file's same-named members
/// all sit on one side — the shape whose side the file itself decides. A file
/// that declares the name on both sides answers **nothing** there: the token
/// may belong to either member, and the fail-closed answer is to bind neither
/// rather than hand it to the document's first one.
pub(super) fn member_fallback_places(
    body: TextRange,
    side: Side,
    enclosing: &Option<(TextRange, Side)>,
    members: &[(&Symbol, &Symbol, Side)],
) -> bool {
    match enclosing {
        Some((enclosing_body, enclosing_side)) => {
            *enclosing_body == body && *enclosing_side == side
        }
        None => {
            let mut sides = members.iter().map(|(_, _, side)| *side);
            match sides.next() {
                Some(only) => only == side && sides.all(|other| other == only),
                None => false,
            }
        }
    }
}

/// Whether the member symbol `member` is declared on `side` ([`member_side`]).
/// A member whose head the tokens do not carry matches no side: the caller then
/// treats the spelling as unnameable rather than answering the wrong same-named
/// member.
pub(super) fn member_side_is(tokens: &[Token], text: &str, member: &Symbol, side: Side) -> bool {
    member_side(tokens, text, member) == Some(side)
}

/// Whether `word` is a member-declaration modifier the side walk may step over.
///
/// The vocabulary itself is the shared declaration-head table
/// ([`crate::syntax::member_head::is_declaration_modifier`]): the accessor
/// keywords `get`/`set` are in it because they sit between a member's modifiers
/// and its name (`static get m()`), while `export`/`in` are not; a shape the
/// call-result walk reads as a modifier is a modifier here too, so the two
/// cannot disagree about what a declaration's head spells.
pub(super) fn is_member_modifier(word: &str) -> bool {
    is_declaration_modifier(word)
}

/// Whether the `static` token at `index` is the **modifier** of a class element
/// rather than an element whose own name is `static`: `static m()`, `static x`,
/// `static { … }`, `static [key]()` and `static #x` are modifiers, while
/// `static() {}`, `static: number`, `static = 1`, `static 1n = 1` and
/// `static @dec x = 1` name the member itself.
///
/// # The shared member-head table, read at the reference's width
///
/// The token classes come from the shared table
/// ([`crate::syntax::member_head::starts_reference_member_head`]), so this walk
/// carries no token set of its own: a class added to the shared table arrives
/// here unless it is one of the reference-rejected recovery pair.
///
///  probe measured the three shapes that used to disagree:
///
/// * `static #x: number = 1` and `static #m() {}` — the reference parses a
///   **static private** member with zero diagnostics (vanilla TS 4.9.5 and
///   DevEco's ETS build agree), and the parser models a field/function named
///   `#x`/`#m`; this walk therefore reads the static side. Before this walk
///   kept a six-class set of its own, missed `PrivateIdent`, and answered the
///   instance side, contradicting both the parser's CST and the reference.
/// * `static 1n = 1` and `static @dec x = 1` — the reference **rejects** the
///   shape (TS 1068/1128/1434 and TS 1436 in vanilla; TS 1005/1128 and
///   `';' expected.` in the ETS build) and reads `static` as the member's own
///   name, and the parser models an unnamed `Statement`, not a member. This walk
///   keeps the instance side, which is the reference's answer.
fn is_static_modifier(tokens: &[Token], text: &str, index: usize) -> bool {
    if tokens.get(index).map(|token| token.kind) != Some(TokenKind::Ident)
        || token_text(text, tokens[index].range) != "static"
    {
        return false;
    }
    matches!(
        tokens.get(index + 1).map(|token| token.kind),
        Some(kind) if starts_reference_member_head(kind)
    )
}

/// The index of the first token of the **class element** that contains `at`,
/// inside the type body whose own body brace is `body`: the element's modifiers
/// included (`static x = …` answers the `static` token).
///
/// The scan walks the body's tokens once, so the element boundaries are the
/// depth-zero `;` and the `}` that closes a previous element's body. `None`
/// when `at` is not inside the body, in which case the side is unprovable.
pub(super) fn class_element_head(tokens: &[Token], body: usize, at: usize) -> Option<usize> {
    if at <= body || tokens.get(body).map(|token| token.kind) != Some(TokenKind::LBrace) {
        return None;
    }
    let mut head = body + 1;
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().take(at).skip(body + 1) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket => depth = depth.saturating_sub(1),
            TokenKind::RBrace => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    head = index + 1;
                }
            }
            TokenKind::Semi if depth == 0 => head = index + 1,
            _ => {}
        }
    }
    Some(head)
}

/// The side of the class element that starts at `head` and contains `at`: a
/// `static` modifier before the element's name (`static m()`, `static x = …`,
/// `static { … }`) is the static side, everything else the instance side.
pub(super) fn element_head_side(
    tokens: &[Token],
    text: &str,
    head: usize,
    at: usize,
) -> Option<Side> {
    for index in head..at {
        match tokens[index].kind {
            // The element's name, computed name or parameter list: every
            // modifier is before it, so the answer is already decided.
            TokenKind::LParen
            | TokenKind::LBracket
            | TokenKind::LBrace
            | TokenKind::Semi
            | TokenKind::Comma => break,
            TokenKind::Ident if is_static_modifier(tokens, text, index) => {
                return Some(Side::Static);
            }
            _ => {}
        }
    }
    Some(Side::Instance)
}

/// Whether the receiver expression [`receiver_end`] collapsed to `end` is a
/// **construction** (`new C()`) rather than the bare type name (`C`): the
/// collapsed callee is followed by its argument list and preceded by `new`.
///
/// The two are the same token run to [`receiver_end`], so this is the only
/// trace that tells `new C().m` (an instance) from `C.m` (the static side); the
/// `(` after the callee keeps `new C.m()` — a member access on the class's
/// static side — out.
pub(super) fn receiver_is_construction(tokens: &[Token], text: &str, end: usize) -> bool {
    let Some((start, _)) = identifier_chain(tokens, end) else {
        return false;
    };
    start > 0
        && token_text(text, tokens[start - 1].range) == "new"
        && tokens.get(end + 1).map(|token| token.kind) == Some(TokenKind::LParen)
}

/// The source text of a byte range; empty when out of bounds (never happens
/// for lexer-produced tokens).
pub(crate) fn token_text(text: &str, range: TextRange) -> &str {
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    text.get(start..end).unwrap_or_default()
}

impl<'a> Navigation<'a> {
    /// The lexed tokens of one file, memoized for the request's lifetime: the
    /// occurrence scan asks the resolver once per token, and each of those
    /// questions needs the token run around it.
    pub(crate) fn token_run(&self, file: &LoadedModule) -> Arc<[Token]> {
        self.tokens(file)
    }

    pub(super) fn tokens(&self, file: &LoadedModule) -> Arc<[Token]> {
        if let Some(cached) = self.tokens.borrow().get(&file.path) {
            return Arc::clone(cached);
        }
        let text = file.document.text();
        let tokens = self
            .snapshot
            .file_id_for_path(&file.path)
            .and_then(|id| self.snapshot.parse_id(id))
            .map(|parsed| {
                self.snapshot.semantic_cache().navigation_tokens(
                    &parsed,
                    self.snapshot.cancelled(),
                    || {
                        // The parse cache's token cell is the family's one lex
                        // site; this counter records only an actual build.
                        self.snapshot.record_member_query_lex(text.len());
                        Arc::from(lex(text).tokens)
                    },
                )
            })
            .unwrap_or_else(|| {
                self.snapshot.record_member_query_lex(text.len());
                Arc::from(lex(text).tokens)
            });
        self.tokens
            .borrow_mut()
            .insert(file.path.clone(), Arc::clone(&tokens));
        tokens
    }

    /// The side the member `member` of `declaring` is declared on
    /// ([`member_side`]), read through the memoized token run so one rename
    /// request lexes the declaring file once whatever the number of scanned
    /// candidate files.
    pub(super) fn member_side_of(
        &self,
        declaring: &Arc<LoadedModule>,
        member: &Symbol,
    ) -> Option<Side> {
        let text = declaring.document.text();
        let tokens = self.tokens(declaring);
        member_side(&tokens, text, member)
    }

    /// The identity navigation keys the type-body member `member` by: the
    /// binder's declaration-group identity ([`Symbol::identity`]) — the
    /// group leader's own token, which is what makes an overload group one
    /// symbol — **unless** the group mixes the two sides.
    ///
    /// The binder merges a type body's same-named `function` members by
    /// **name alone** (`crate::analysis::scope`'s member merge), so a `static`
    /// member and an instance member of one name arrive here as a single group
    /// with one identity — while the reference reads them as two symbols whose
    /// declaration tokens and uses are two disjoint sets
    /// (`R0-MEMBER-THIS-STATIC-SCOPE`). Such a group is **split**: each member
    /// is keyed by its own declaration token, so the caret, the occurrence scan
    /// and every rename set separate the two. A group whose members all sit on
    /// one side keeps the binder's identity, and so does a member two same-side
    /// signatures share. A member whose side the tokens do not carry is keyed
    /// by its own token as well: an unreadable side never merges two symbols.
    pub(super) fn member_key(
        &self,
        file: &LoadedModule,
        body: &Symbol,
        member: &Symbol,
    ) -> TextRange {
        let text = file.document.text();
        let tokens = self.tokens(file);
        let Some(side) = member_side(&tokens, text, member) else {
            return member.name_range;
        };
        let mixed = body.children.iter().any(|child| {
            child.identity == member.identity
                && member_side(&tokens, text, child).is_some_and(|other| other != side)
        });
        match mixed {
            true => member.name_range,
            false => member.identity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::member_head::starts_member_head;

    /// The `static` head of `source`: whether navigation reads it as a modifier,
    /// whether each shared table accepts the token after it (the parser's wider
    /// one and the reference's), that token's kind, and the element side
    /// navigation answers.
    fn static_head(source: &str) -> (bool, bool, bool, Option<TokenKind>, Option<Side>) {
        let tokens = lex(source).tokens;
        let index = tokens
            .iter()
            .position(|token| {
                token.kind == TokenKind::Ident && token_text(source, token.range) == "static"
            })
            .expect("the fixture spells `static`");
        let next = tokens.get(index + 1).map(|token| token.kind);
        let body = tokens
            .iter()
            .position(|token| token.kind == TokenKind::LBrace)
            .expect("the fixture has a body brace");
        let head = class_element_head(&tokens, body, index).expect("element head");
        (
            is_static_modifier(&tokens, source, index),
            next.is_some_and(starts_member_head),
            next.is_some_and(starts_reference_member_head),
            next,
            element_head_side(&tokens, source, head, index + 1),
        )
    }

    /// navigation's `static` head walk asks the shared table at the
    /// **reference's** width, so the relation between the two tables is pinned
    /// here from the shapes outwards.
    ///
    /// The reference probe (vanilla TS 4.9.5 and DevEco 26.0.0.851's ETS build,
    /// `compilerSha256` a5edb97f…) is what decided the three shapes that used to
    /// disagree: `static #x` is a static private member with zero diagnostics
    /// (so navigation must read the static side), while `static 1n = 1` and
    /// `static @dec x = 1` are rejected (TS 1068/1128/1434 and TS 1436; the ETS
    /// build reports TS 1005/1128 and `';' expected.`) and the reference reads
    /// `static` as the member's own name (so navigation must keep the instance
    /// side, and the parser models an unnamed `Statement`).
    #[test]
    fn the_static_modifier_walk_reads_the_shared_table_at_the_references_width() {
        // The modifier heads both tables accept, and which navigation therefore
        // reads as the static side.
        for (source, next) in [
            ("class A { static m() {} }", TokenKind::Ident),
            ("class A { static x: number = 1; }", TokenKind::Ident),
            ("class A { static { } }", TokenKind::LBrace),
            ("class A { static [key]() {} }", TokenKind::LBracket),
            ("class A { static 'x': number = 1; }", TokenKind::String),
            ("class A { static 1: number = 1; }", TokenKind::Number),
            ("class A { static *gen() {} }", TokenKind::Star),
            ("class A { static async m() {} }", TokenKind::Ident),
            ("class A { static get x() { return 1; } }", TokenKind::Ident),
            ("class A { static readonly x = 1; }", TokenKind::Ident),
            ("class A { static x?: number; }", TokenKind::Ident),
            ("class A { static 0x10 = 1; }", TokenKind::Number),
            ("class A { static 1_000 = 1; }", TokenKind::Number),
            ("class A { static 'x-y' = 1; }", TokenKind::String),
            //  fix: a private name is a member head in both the
            // parser's CST and the reference, so `static #x` is static-side.
            (
                "class A { static #x: number = 1; }",
                TokenKind::PrivateIdent,
            ),
            ("class A { static #m() {} }", TokenKind::PrivateIdent),
            ("class A { static #x?: number; }", TokenKind::PrivateIdent),
            ("class A { public static #x = 1; }", TokenKind::PrivateIdent),
        ] {
            let (nav, shared, reference, kind, side) = static_head(source);
            assert_eq!(kind, Some(next), "{source}: fixture shape");
            assert!(nav, "{source}: navigation reads `static` as the modifier");
            assert!(shared, "{source}: the shared table accepts the member head");
            assert!(
                reference,
                "{source}: the reference accepts the member head too"
            );
            assert_eq!(side, Some(Side::Static), "{source}: static side");
        }
        // An element whose own name is `static`: neither table treats the next
        // token as a head, and both the parser and the reference read the member
        // as `static` on the instance side.
        for (source, next) in [
            ("class A { static() {} }", TokenKind::LParen),
            ("class A { static = 1; }", TokenKind::Eq),
            ("class A { static: number = 1; }", TokenKind::Colon),
        ] {
            let (nav, shared, reference, kind, side) = static_head(source);
            assert_eq!(kind, Some(next), "{source}: fixture shape");
            assert!(!nav, "{source}: navigation names the member `static`");
            assert!(!shared, "{source}: the shared table names it too");
            assert!(!reference, "{source}: and so does the reference's");
            assert_eq!(side, Some(Side::Instance), "{source}: instance side");
        }
        // The two classes the shared table carries for the parser's recovery of
        // invalid input: the reference rejects both shapes and reads the keyword
        // as the member's own name, so navigation keeps the instance side while
        // the parser's table still accepts the head.
        for (source, next) in [
            ("class A { static 1n = 1; }", TokenKind::BigInt),
            ("class A { static 1n() {} }", TokenKind::BigInt),
            ("class A { static @dec x = 1; }", TokenKind::At),
            ("class A { static @dec m() {} }", TokenKind::At),
        ] {
            let (nav, shared, reference, kind, side) = static_head(source);
            assert_eq!(kind, Some(next), "{source}: fixture shape");
            assert!(
                !nav && shared && !reference,
                "{source}: `{next:?}` is a recovery class: the parser accepts a head,                  the reference reads `static` as the name, and navigation follows the reference"
            );
            assert_eq!(
                side,
                Some(Side::Instance),
                "{source}: the reference reads the keyword as the instance-side member's name"
            );
        }
    }

    /// The relation the walk above depends on, checked over every class of the
    /// shared table rather than over the shapes: navigation's head set is the
    /// reference's, and the reference's is the shared table's minus `BigInt` and
    /// `At`.
    #[test]
    fn the_static_walk_agrees_with_the_reference_table_on_every_class() {
        let shared = [
            TokenKind::Ident,
            TokenKind::PrivateIdent,
            TokenKind::String,
            TokenKind::Number,
            TokenKind::BigInt,
            TokenKind::At,
            TokenKind::LBracket,
            TokenKind::Star,
            TokenKind::LBrace,
        ];
        for kind in shared {
            assert!(
                starts_member_head(kind),
                "{kind:?} is in the shared table by definition"
            );
            let expected = !matches!(kind, TokenKind::BigInt | TokenKind::At);
            assert_eq!(
                starts_reference_member_head(kind),
                expected,
                "{kind:?}: the reference's table is the shared table minus its recovery pair"
            );
        }
        for kind in [
            TokenKind::Colon,
            TokenKind::Question,
            TokenKind::LParen,
            TokenKind::Lt,
            TokenKind::Eq,
            TokenKind::Semi,
            TokenKind::Comma,
            TokenKind::RBrace,
            TokenKind::RBracket,
            TokenKind::Eof,
        ] {
            assert!(
                !starts_reference_member_head(kind),
                "{kind:?} is no member head in either table"
            );
        }
    }

    /// The member-side walk (`member_side`) steps over the shared
    /// **declaration-head** vocabulary, which is *not* the peel set: `get`/`set`
    /// sit between a member's modifiers and its name (`static get m()`), so a
    /// walk that read the peel set directly would stop on the accessor keyword
    /// and answer the instance side for a static accessor..
    #[test]
    fn the_member_side_walk_steps_over_accessor_keywords() {
        for (source, expected) in [
            (
                "class A { static get m() { return 1; } }",
                Some(Side::Static),
            ),
            ("class A { static set m(v: number) {} }", Some(Side::Static)),
            ("class A { get m() { return 1; } }", Some(Side::Instance)),
            ("class A { static async m() {} }", Some(Side::Static)),
            ("class A { async m() {} }", Some(Side::Instance)),
            ("class A { override m() {} }", Some(Side::Instance)),
            ("class A { static override m() {} }", Some(Side::Static)),
        ] {
            let tokens = lex(source).tokens;
            let name = tokens
                .iter()
                .find(|token| {
                    token.kind == TokenKind::Ident && token_text(source, token.range) == "m"
                })
                .unwrap_or_else(|| panic!("{source}: the fixture declares `m`"));
            let body_brace = tokens
                .iter()
                .position(|token| token.kind == TokenKind::LBrace)
                .expect("the fixture has a body brace");
            let element_start = tokens
                .get(body_brace + 1)
                .expect("the fixture has an element after the body brace")
                .range
                .start();
            let member = Symbol {
                name: "m".to_string(),
                kind: crate::analysis::symbol::SymbolKind::Function,
                range: TextRange::new(element_start, name.range.end()),
                name_range: name.range,
                identity: name.range,
                children: Vec::new(),
                decorators: Vec::new(),
            };
            assert_eq!(member_side(&tokens, source, &member), expected, "{source}");
        }
    }
}
