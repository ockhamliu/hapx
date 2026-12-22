//! Parser abstraction and the fault-tolerant recursive-descent backend.
//!
//! The `Parser` trait isolates `analysis`/`features` from the concrete backend
//! (design §11). The backend is a self-owned recursive-descent parser covering
//! the T1 corpus; a Tree-sitter backend could be swapped in by implementing
//! `Parser` without touching callers. Tree-sitter was rejected for this
//! milestone: no maintained ArkTS grammar exists, and shipping a C toolchain
//! contradicts the "no Node/Java/C++ runtime" goal, while a hand-written
//! fault-tolerant lexer/parser gives deterministic recovery.
//!
//! # Recursion budget
//!
//! [`MAX_PARSE_DEPTH`] counts the parser productions live on the stack (blocks,
//! items, expressions, types, destructuring patterns, type-operator chains), and
//! every production that can reach itself enters [`State::enter_production`]
//! first. Three cycles reach none of those four entry points and are charged at
//! their own production instead: destructuring nests through
//! [`State::parse_binding_inner`], `keyof keyof … T` through the type atom, and
//! the callee of `new` through
//! [`State::parse_new_expression`](State::parse_new_expression). A class
//! expression is charged at its own production *on top of* the item, expression
//! and member-list productions its body already passes through, because its
//! per-level unit cost is the highest in the table below. An object literal's
//! member value is read with [`State::parse_expression_bp`], so `{ a: { a: … } }`
//! nests once per level exactly like a parenthesised or array literal.
//!
//! Exhausting the budget is *recoverable*: the parser reports
//! [`SyntaxErrorKind::NestingTooDeep`] at the token where the refused production
//! would have started, consumes the over-deep construct, and lets the enclosing
//! construct close normally, so the result is still a lossless, well-formed tree
//! with the enclosing structure intact.
//!
//! The number of reports for one over-deep construct depends on how many
//! separate productions its entry point reaches, and is measured rather than
//! argued: the refused production reports once and returns its `Error` node, an
//! enclosing production can find its own next step over budget (a `while`
//! refuses its condition's expression *and* its body's item list), and the
//! construct that gives up on the skipped tokens can add one ordinary syntax
//! report. Measured one level past the boundary on a 2 MiB thread: 1 depth
//! report for `switch`/`arrow`/`paren`/`type`/`keyof`/patterns, 2 for
//! `while`/`if`/`else if`/template/`A<B<…>>`/empty blocks, 3 for an empty-case
//! `switch` and ternaries, plus at most one follow-up report from the enclosing
//! production — never a report per level.
//!
//! ## Why 2 MiB, and why 128 units
//!
//! The language server parses on pooled worker threads, and
//! `std::thread::spawn` gives those threads a 2 MiB stack (only the main thread
//! gets the process's larger stack). A generated or hostile file must therefore
//! not drive the parser deeper than 2 MiB of frames.
//!
//! Measured on an explicitly sized 2 MiB thread in this crate's debug profile.
//! "crash" is the deepest input the pre-fix parser (no budget) survived
//! *including teardown on that thread*, "allows" is the deepest input that now
//! parses with zero diagnostics, and "stack" is the smallest thread stack that
//! deepest allowed input still needs (binary search over `stack_size`). The
//! numbers come from `examples/rev_deepnest_probe.rs` (`parse`/`chain` modes);
//! the shipped `examples/nesting_probe.rs` reproduces the crash column within
//! one or two levels for these generators.
//!
//! | input shape                          | crash | units/level | allows | stack   |
//! |--------------------------------------|-------|-------------|--------|---------|
//! | `switch (a) { case 1: … }`           | 277   | ~1.0        | 125    | 961 KiB |
//! | `const C = class { m() { … } };`     | n/a ※ | ~6.4        | 20     | 322 KiB |
//! | `if … else if …` chains              | 280   | ~1.0        | 124    | 945 KiB |
//! | `() => …` (expression body)          | 342   | ~1.0        | 125    | 753 KiB |
//! | `while (a) { … }` / `if (a) { … }`   | 138   | ~3.0        | 42     | 641 KiB |
//! | `try { … } finally { … }`            | 133   | ~3.1        | 41     | 657 KiB |
//! | `() => { return … }`                 | 144   | ~3.1        | 41     | 593 KiB |
//! | bare `{ … }` blocks                  | 271   | ~2.0        | 63     | 497 KiB |
//! | `` `…${`…`}…` `` templates           | 569   | ~1.0        | 125    | 465 KiB |
//! | `{ a: … }` object literals ※※※      | none  | ~1.0        | 125    | 465 KiB |
//! | `(`…`)` / `[`…`]` / `f(`…`)`         | 584   | ~1.0        | 125    | 449 KiB |
//! | `a ? … : …` ternaries                | 635   | ~1.0        | 125    | 417 KiB |
//! | nested `function f() { … }`          | 405   | ~2.0        | 62     | 337 KiB |
//! | `{ p: … }` type literals             | 1369  | ~1.0        | 125    | 177 KiB |
//! | `const [[[…]]] = x;` patterns        | 1352  | ~1.0        | 125    | 209 KiB |
//! | `function f([[…]]) {}` parameters    | 1351  | ~1.0        | 125    | 209 KiB |
//! | `(`…`)` type annotations             | 3363  | ~1.0        | 125    | 81 KiB  |
//! | `A<B<…>>` type arguments             | 3123  | ~1.0        | 125    | 81 KiB  |
//! | `keyof keyof … T` type operators     | 4109  | ~1.0        | 125    | 49 KiB  |
//! | `new new … A()` callee chains ※※     | 5037  | ~1.0        | 125    | 49 KiB  |
//! | `a.b.c…`, `f()()…`, `1+1+…` chains   | none  | 0           | unbounded | bounded by [`GreenNode`]'s iterative drop |
//!
//! ※ The class-expression row has no pre-budget crash column: before the
//! production existed, `class` in expression position was not parsed as a
//! nested construct at all, so no deepest surviving depth is defined. Its unit
//! cost is the highest per source level (statement, expression, class
//! expression, member list, member item and method body all stay live), which
//! is why its boundary is charged at its own production; 322 KiB is still a
//! third of the worst path's 961 KiB.
//!
//! ※※ The `new` row uses the shipped `examples/nesting_probe.rs`, whose
//! generator forms the callee cycle. `5037` is the measured pre-charge crash
//! threshold (5038 first died with a stack overflow on a 2 MiB thread,
//! including teardown); that boundary is frame-layout dependent, so treat it as
//! a measurement, not a constant. What is stable is that the pre-charge parser
//! recursed once per `new` with the counter untouched and aborted, and that 125
//! levels now parse and need 49 KiB.
//!
//! ※※※ The object-literal row is the structured member parser this budget now
//! covers; before it, nested braces were consumed by an explicit depth counter
//! and never reached the budget. Now **125** levels parse, **126** reports one
//! refusal, and `object 5000`/`20000` recover with that single report.
//!
//! The arithmetic: the most expensive guarded path — the `switch`/`else if`
//! chain — spends one budget unit per source level and its deepest allowed
//! input needs 961 KiB, i.e. 128 units × ~7.5 KiB ≈ 0.94 MiB, **47 %** of the
//! 2 MiB worker stack, a ~2.1× safety factor. The spread between shapes is wide
//! (128 units buy 125 levels of a cheap shape and 41 of an expensive one), so
//! the budget is charged per *live production*: one counter, one constant, and
//! the worst path decides the value. The margin also absorbs the debug/release
//! frame gap; the `keyof` row is the one case where in-thread teardown dies
//! before the parse does (4109 with teardown, 5466 without).
//!
//! ## Why it does not cost legitimate code anything
//!
//! 32 levels of *every* shape parse with zero diagnostics, and the allowance is
//! 125 levels for the cheapest shapes, 62–63 for bare blocks and nested
//! functions, 41–42 for the most expensive control statements and 20 for a
//! class expression nested inside another's method body. Real sources stay in
//! the single digits; `tests/syntax/deep_nesting.rs` pins a realistic ArkTS
//! component body and a large generated corpus.
//!
//! ## Divergence from the reference
//!
//! The customized TypeScript 4.9.5 in DevEco has no depth diagnostic: probed
//! with `tests/reference/syntax/typescript_syntax_oracle.js`, 1000 nested
//! blocks/`while`s parse with zero diagnostics, and 2000 nested blocks, 4000
//! nested parenthesised type annotations or 5000 nested parens abort the oracle
//! with `RangeError: Maximum call stack size exceeded`. Since the reference
//! neither survives nor reports, this crate cannot mirror a reference code;
//! `NestingTooDeep` is a Rust-specific syntax code (2008, beside 2001–2007) and
//! the divergence is recorded here on purpose.

use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;

use text_size::{TextRange, TextSize};

use super::ast::{
    Binding, BindingKind, Decorator, DynamicImport, DynamicImportSpecifier, FunctionSignature,
    Item, ItemKind, Module, Parameter, ParameterVisibility, TypeParameter,
};
use super::config::{ParseConfig, SyntaxFeature};
use super::declaration_head;
use super::error::{SyntaxError, SyntaxErrorKind};
use super::event::{Event, emit_token, emit_trivia, sink_file, syntax_kind};
use super::green::GreenNode;
use super::keyword::reserved_word;
use super::lexer::{Token, TokenKind, lex_with_mode};
use super::{LanguageMode, SyntaxKind};
use crate::text::FileText;

mod ets_static;
mod expression;
mod item;
mod statement;
mod types;

/// Rust-specific report for input that nests past [`MAX_PARSE_DEPTH`].
///
/// The reference has no counterpart (see the module documentation): it parses
/// thousands of levels silently and then dies with a JavaScript
/// `RangeError`, so this message is deliberately *not* phrased as a
/// TypeScript one.
const NESTING_TOO_DEEP: &str = "Nesting is too deep.";

/// One owner-held measurement handle, kept alive with a parse.
///
/// The syntax crate owns a parse's **lifetime**, not a consumer's metric
/// vocabulary: `arkts-syntax` must not depend on the language server's runtime
/// metrics. A consumer that accounts parses attaches its own guard
/// through [`ParseOutput::attach`], so the guard is released exactly when the
/// last clone of the parse is, without this crate naming that consumer's type.
///
/// `PartialEq` is always true: measurement state must not participate in a
/// value's equality, and two separately built parses of the same input are the
/// same parse.
#[derive(Clone)]
struct Owner(
    // Never read: the handle is held for its `Drop`, which is exactly what an
    // owner-held account is for. The lint is a false positive, so it is
    // expected rather than silenced.
    #[expect(
        dead_code,
        reason = "the owner handle is never read; it is held so its Drop runs with the last clone"
    )]
    Arc<dyn Any + Send + Sync>,
);

impl std::fmt::Debug for Owner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("owner")
    }
}

impl PartialEq for Owner {
    fn eq(&self, _other: &Owner) -> bool {
        true
    }
}

impl Eq for Owner {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseOutput {
    /// Lossless CST root. Its text always reconstructs the parser input.
    pub green: GreenNode,
    /// Compatibility outline projected by the legacy parser during M2.
    pub module: Module,
    pub errors: Vec<SyntaxError>,
    /// The consumer's owner-held measurement handle, when it attached one.
    ///
    /// This crate never reads it. It exists so a consumer's account (the
    /// language server's parse lifecycle guard, ) lives exactly as
    /// long as the parse: one attachment per construction, shared by every
    /// clone. See [`ParseOutput::attach`].
    ///
    /// The field is never read: it is held for its `Drop`, which is precisely
    /// what an owner-held account needs.
    owner: Option<Owner>,
}

impl ParseOutput {
    /// A parse result over its three observable parts, with no owner
    /// attachment.
    pub fn new(green: GreenNode, module: Module, errors: Vec<SyntaxError>) -> ParseOutput {
        ParseOutput {
            green,
            module,
            errors,
            owner: None,
        }
    }

    /// Keep `guard` alive for as long as this parse (or any clone of it) is
    /// owned.
    ///
    /// `guard` is opaque to this crate: it is the consumer's measurement handle
    /// (the language server's parse lifecycle guard), which this crate only
    /// keeps alive. A caller that does not account parses simply does not call
    /// this, so sharing the parser costs a formatter no metric vocabulary.
    pub fn attach<T: Any + Send + Sync>(mut self, guard: Arc<T>) -> ParseOutput {
        let guard: Arc<dyn Any + Send + Sync> = guard;
        self.owner = Some(Owner(guard));
        self
    }
}

/// The parser.
///
/// It was introduced behind a `Parser` trait ("internal parser abstraction")
/// for a possible alternative backend, but that trait had exactly one
/// implementor and no generic or `dyn` consumer ever appeared (audit P3-14
/// / W14). The abstraction was therefore deleted rather than kept as a
/// single-implementation indirection; a future second backend can reintroduce
/// a trait when it has a second implementation to justify it.
#[derive(Debug, Clone, Copy, Default)]
pub struct RecursiveDescentParser;

/// Parser recursion budget: the number of recursive-descent productions that
/// may be live on the stack at once.
///
/// The value and the stack arithmetic behind it are documented in the
/// [module documentation](self#recursion-budget); the language server's
/// `tests/syntax/deep_nesting.rs` pins the boundary, the recovery, and the fact
/// that 32 levels of every guarded shape stay diagnostic-free.
const MAX_PARSE_DEPTH: usize = 128;

impl RecursiveDescentParser {
    /// Parse `source` with explicit language and grammar capability inputs.
    ///
    /// The tree's tokens read their text from a generation this call creates
    /// over `source`. A caller that already holds the immutable generation
    /// should use [`parse_file_with_config`](Self::parse_file_with_config),
    /// which shares it instead of copying the source once.
    pub fn parse_with_config(&mut self, source: &str, config: ParseConfig) -> ParseOutput {
        let text = FileText::from(source);
        self.parse_file_with_config(&text, config)
    }

    /// Parse an immutable text generation, with explicit language and grammar
    /// capability inputs.
    ///
    /// The tree does not own a copy of the text: every token stores a range
    /// bound to this generation and a clone of the generation handle, and
    /// [`GreenToken::text`](super::GreenToken::text) slices it. The tokens keep
    /// the generation alive for as long as the tree is read, so the caller does
    /// not have to outlive the parse or keep its own handle: dropping `text`
    /// after this call is safe. A caller that does keep it still shares the
    /// allocation.
    pub fn parse_file_with_config(&mut self, text: &FileText, config: ParseConfig) -> ParseOutput {
        let source = text.text();
        let lexed = lex_with_mode(source, config.language_mode);
        let lexical_errors = lexed.errors.clone();
        let folds = collect_folds(&lexed.tokens);
        let mut state = State {
            source,
            tokens: &lexed.tokens,
            cursor: 0,
            errors: lexed.errors,
            config,
            lexical_errors: &lexical_errors,
            events: vec![Event::StartNode {
                kind: super::SyntaxKind::SourceFile,
                forward_parent: None,
            }],
            event_cursor: 0,
            type_closers: 0,
            type_literal_abandoned: false,
            member_body_bailout: false,
            nested_bodies: vec![Vec::new()],
            depth: 0,
            dynamic_imports: Vec::new(),
            conditional_true_branch_annotated: HashMap::new(),
            ets_static: EtsStaticState::default(),
        };
        let items = state.parse_items(ItemContext::Module);
        state.finish_events();
        let mut errors = state.errors;
        let dynamic_imports = state.dynamic_imports;
        let module = Module {
            items,
            folds,
            dynamic_imports,
        };
        let events = state.events;
        let green = sink_file(text, &events);
        if config.language_mode == LanguageMode::EtsStatic {
            ets_static::validate_annotations(&green, &mut errors);
        }
        ParseOutput::new(green, module, errors)
    }

    /// Parse `source` with the default configuration.
    pub fn parse(&mut self, source: &str) -> ParseOutput {
        self.parse_with_config(source, ParseConfig::default())
    }

    /// Parse an immutable text generation with the default configuration.
    pub fn parse_file(&mut self, text: &FileText) -> ParseOutput {
        self.parse_file_with_config(text, ParseConfig::default())
    }
}

/// Parse `source` with the default backend. Never panics on arbitrary input.
pub fn parse_module(source: &str) -> ParseOutput {
    let mut parser = RecursiveDescentParser;
    parser.parse(source)
}

/// Parse `source` with explicit language and grammar capability inputs.
pub fn parse_module_with_config(source: &str, config: ParseConfig) -> ParseOutput {
    let mut parser = RecursiveDescentParser;
    parser.parse_with_config(source, config)
}

/// Parse an immutable text generation with explicit language and grammar
/// capability inputs, sharing that generation with the tree's tokens.
pub fn parse_file_with_config(text: &FileText, config: ParseConfig) -> ParseOutput {
    let mut parser = RecursiveDescentParser;
    parser.parse_file_with_config(text, config)
}

/// Parse an immutable text generation with the default backend.
pub fn parse_file(text: &FileText) -> ParseOutput {
    let mut parser = RecursiveDescentParser;
    parser.parse_file(text)
}

/// Nested static ETS (ArkTS 1.2) ArkUI and annotation context.
///
/// The flags are counters so nested components, builders and callbacks can
/// restore their enclosing context exactly. `Copy` keeps them inside the
/// parser's speculative snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct EtsStaticState {
    /// `@Component`/`@Entry`/`@ComponentV2`/`@CustomDialog` struct bodies.
    component: usize,
    /// Function or method bodies that use the ArkUI component DSL: `build`,
    /// `pageTransition`, `@Builder`, `@LocalBuilder` and UI callback arrows.
    ui_function: usize,
    /// ArkUI component children blocks.
    children: usize,
    /// `@Extend`/`@AnimatableExtend`/`@Styles` bodies, where a leading-dot
    /// attribute chain is the function body.
    extend: usize,
    /// The next function or arrow body is a UI callback argument
    /// (`ForEach`/`LazyForEach` arguments after the data source).
    next_callback: bool,
}

impl EtsStaticState {
    fn in_arkui_context(self) -> bool {
        self.ui_function > 0 || self.children > 0 || self.extend > 0
    }
}

struct State<'a> {
    source: &'a str,
    tokens: &'a [Token],
    cursor: usize,
    errors: Vec<SyntaxError>,
    config: ParseConfig,
    lexical_errors: &'a [SyntaxError],
    events: Vec<Event>,
    event_cursor: usize,
    /// Virtual `>` tokens remaining after consuming a lexer `>>`/`>>>`
    /// token while recursively parsing nested generic arguments.
    type_closers: usize,
    /// Set when a type-literal member failed in a shape DevEco recovers by
    /// abandoning the whole literal (a `[` member key followed by neither
    /// `]` nor `in`, baseline `type-mapped-missing-in`); the type-alias
    /// parser ends the alias at the failure point and lets the enclosing
    /// statement list re-parse the remainder.
    type_literal_abandoned: bool,
    /// Set when a class/struct/interface member list hit member-start junk
    /// the reference leaves to the enclosing statement list (DevEco probe
    /// `class A { x {} }`: the class ends after `x` and `{}` is a sibling
    /// block). The body declaration consumes the flag instead of reporting a
    /// missing `}`.
    member_body_bailout: bool,
    /// Nested-body frames (N1 follow-up): the arrow and function-expression
    /// bodies the parser has completed but not yet attached to an item. The
    /// innermost frame belongs to the arrow/function expression being parsed,
    /// so a nested body never escapes into its enclosing one; [`parse_items`]
    /// drains the frame into each completed statement/member item, which is
    /// where the binder hangs the body scope.
    ///
    /// [`parse_items`]: State::parse_items
    nested_bodies: Vec<Vec<crate::ast::Item>>,
    /// Live recursive-descent productions, i.e. the current parse depth in
    /// [`MAX_PARSE_DEPTH`] units. Every guarded production enters and leaves
    /// it exactly once via [`State::with_recursion_budget`], so a failed
    /// speculative parse restores it by unwinding like any other frame.
    depth: usize,
    /// Every expression-position `import('…')` the parse has seen, in source
    /// order. The CST keeps the call's ordinary `CallExpression` shape — this
    /// is the *record* the import resolver's consumers read
    /// ([`DynamicImport`]); the reader that fills it
    /// ([`State::record_dynamic_import`]) never changes the tree, so no
    /// existing parse behavior moves.
    dynamic_imports: Vec<DynamicImport>,
    /// The decision `expression::State::parse_conditional_true_branch` reached
    /// for each conditional true branch, keyed by that branch's cursor and the
    /// `type_closers` count there: whether the branch may read the
    /// conditional's `:` as an arrow return-type annotation. The decision
    /// follows from the token stream at that position alone, so a speculative
    /// rollback never invalidates an entry — and reusing it is what keeps the
    /// fallback re-parse from re-deciding every nested conditional, which
    /// would make a chain of nested annotated-arrow branches exponential in
    /// the chain's depth.
    conditional_true_branch_annotated: HashMap<(usize, usize), bool>,
    /// The explicit static ETS (ArkTS 1.2) context flags.
    ///
    /// Every field stays at its default outside [`LanguageMode::EtsStatic`]:
    /// the ordinary ArkTS 1.1, TypeScript and JavaScript grammar never reads
    /// or changes them.
    ets_static: EtsStaticState,
}

/// The complete mutable parser state a speculative parse can disturb. Used by
/// [`State::try_parse`] and by the arrow-header lookahead in
/// `expression::State::parenthesized_expression_is_arrow`, the parser's two
/// speculative reads: the former decides whether a `<` after an expression
/// opens a call's type arguments (the reference re-parses the same tokens as a
/// comparison when the type-argument reading does not hold); the latter
/// decides whether a parenthesized group is a typed arrow parameter list (the
/// group is re-parsed as a parenthesized expression when no genuine `=>`
/// closes the header).
#[derive(Debug, Clone, Copy)]
pub struct Snapshot {
    cursor: usize,
    events: usize,
    event_cursor: usize,
    errors: usize,
    type_closers: usize,
    type_literal_abandoned: bool,
    member_body_bailout: bool,
    /// How many [`DynamicImport`] records the outline held when the snapshot
    /// was taken. A speculative branch that parsed an `import(…)` expression
    /// and was then rolled back must not leave its record behind, so the
    /// record list is part of the restorable state exactly like the event
    /// stream and the diagnostics.
    dynamic_imports: usize,
    ets_static: EtsStaticState,
    // `conditional_true_branch_annotated` is deliberately absent: its entries
    // record a pure function of the token stream, so a rolled-back parse leaves
    // them correct and reusable rather than stale.
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemContext {
    Module,
    /// A class/struct/annotation body: every name declares a member, and
    /// member-start junk is TS 1068.
    Member,
    /// An interface body: type members only (the reference parses call and
    /// construct signatures here), and member-start junk is TS 1131
    /// "Property or signature expected.".
    TypeMember,
    /// A `namespace`/`module` body: declarations *and* statements, exactly
    /// like the module scope (DevEco probe: `namespace N { throw e; }`,
    /// `namespace N { do { } while (a); }` and `namespace N { x: number }`
    /// parse as statements with zero diagnostics, so the member-only dispatch
    /// must not apply there).
    Namespace,
    Block,
}

#[derive(Debug, Clone, Copy)]
pub struct Marker(usize);

#[derive(Debug, Clone, Copy)]
pub struct CompletedMarker(usize);

impl CompletedMarker {
    /// Create a marker that will wrap this completed node without moving the
    /// existing event stream. This is the core operation needed by Pratt
    /// parsers for left-hand-side expressions.
    pub fn precede(self, events: &mut Vec<Event>) -> Marker {
        let marker = Marker(events.len());
        events.push(Event::Tombstone);
        let distance = marker.0.saturating_sub(self.0);
        let distance = u32::try_from(distance).expect("event stream exceeds u32 marker distance");
        let Event::StartNode { forward_parent, .. } = &mut events[self.0] else {
            panic!("completed marker no longer points to a start node");
        };
        *forward_parent = Some(distance);
        marker
    }
}

impl State<'_> {
    fn type_error(&mut self, message: &str) {
        self.error_current(SyntaxErrorKind::UnexpectedToken, message);
        let marker = self.start_node();
        self.complete_node(marker, super::SyntaxKind::Error);
    }

    fn expected_expression(&mut self) {
        // TS 1109 "Expression expected." anchored on the current token
        // (baseline `expr-missing-binary-operand`, gap plan §7 item 1).
        self.error_current(SyntaxErrorKind::ExpressionExpected, "Expression expected.");
        let marker = self.start_node();
        self.complete_node(marker, super::SyntaxKind::Error);
    }

    fn at_expression_terminator(&self) -> bool {
        matches!(
            self.current().kind,
            TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
        ) || self.starts_strong_declaration() && self.has_line_break_before_current()
    }

    fn skip_balanced(&mut self, open: TokenKind, close: TokenKind, error: SyntaxErrorKind) -> bool {
        let start = self.start();
        self.bump();
        let mut depth = 1usize;
        let mut brace_depth = 0usize;
        let mut bracket_depth = 0usize;
        let mut completed_brace_group = false;
        while !self.at(TokenKind::Eof) {
            if depth == 1
                && brace_depth == 0
                && bracket_depth == 0
                && completed_brace_group
                && self.starts_strong_declaration()
                && self.has_line_break_before_current()
            {
                self.errors.push(SyntaxError::with_kind(
                    TextRange::new(start, self.start()),
                    error,
                    "missing closing delimiter",
                ));
                return false;
            }
            if self.at(TokenKind::LBrace) {
                brace_depth += 1;
            } else if self.at(TokenKind::RBrace) && brace_depth > 0 {
                brace_depth -= 1;
                completed_brace_group |= brace_depth == 0;
            } else if self.at(TokenKind::LBracket) {
                bracket_depth += 1;
            } else if self.at(TokenKind::RBracket) && bracket_depth > 0 {
                bracket_depth -= 1;
            } else if self.at(open) {
                depth += 1;
            } else if self.at(close) {
                depth -= 1;
                self.bump();
                if depth == 0 {
                    return true;
                }
                continue;
            }
            self.bump();
        }
        self.errors.push(SyntaxError::with_kind(
            TextRange::new(start, self.start()),
            error,
            "missing closing delimiter",
        ));
        false
    }

    /// The declaration-start table lives in [`declaration_head`] so the
    /// read-side readers that delimit a declaration's type region ask the same
    /// question of the same token.
    fn starts_declaration(&self) -> bool {
        declaration_head::starts_declaration(self.tokens, self.source, self.cursor)
    }

    /// Whether the current token can open a statement: the reference's
    /// `isStartOfStatement()`, which its delimited-list recovery consults
    /// through `isInSomeParsingContext()` before deciding what to do with a
    /// token that cannot continue the list it is filling
    /// (`abortParsingListOrMoveToNextToken`: leave the token for the enclosing
    /// list when it can open one, otherwise consume it and keep going).
    ///
    /// The positive set is `isStartOfStatement()`'s: the statement keywords,
    /// `{` / `;` / `@`, and everything `isStartOfExpression()` accepts — the
    /// left-hand-side starts (identifiers, literals, `(`, `[`, `` ` ``,
    /// `this` / `super` / `new` / `function` / `class`), the prefix operators,
    /// `<` (an angle-bracket type assertion) and, as error tolerance, any
    /// binary-operator token. The words that the reference does *not* read as
    /// statement starts (`else`, `case`, `extends`) and the punctuation that
    /// cannot begin an expression (`.`, `?.`, `]`, `)`, `,`, `:`, `?`, `=`,
    /// `=>`, `...`) are excluded — all of them are tokens the reference
    /// consumes and keeps filling its list with (probes `const a ] = 1;`,
    /// `let a = 1 let b = 2;`, `let x: { v: number }.foo | number;`).
    ///
    /// An invalid-character token (`#`, `£`) counts as a statement start: the
    /// scanner has already reported TS 1127 for it, and the reference's
    /// scanner reads `#` as a private identifier — its list recovery leaves
    /// the token to the statement list, which re-reads it without a second
    /// report (probes `#;` and `const value = #;`: one TS 1127 each).
    fn starts_statement(&self) -> bool {
        if self.at(TokenKind::Unknown) {
            return true;
        }
        if self.at_name() {
            return !matches!(self.current_text(), "else" | "case" | "extends");
        }
        matches!(
            self.current().kind,
            // `isStartOfStatement()`'s own tokens: `;`, `{`, `@`.
            TokenKind::Semi
                | TokenKind::LBrace
                | TokenKind::At
                // `isStartOfExpression()`'s left-hand-side starts.
                | TokenKind::PrivateIdent
                | TokenKind::Number
                | TokenKind::BigInt
                | TokenKind::String
                | TokenKind::Char
                | TokenKind::Regex
                | TokenKind::Template
                | TokenKind::TemplateHead
                | TokenKind::LParen
                | TokenKind::LBracket
                // …, its prefix operators and the type assertion's `<`.
                | TokenKind::Plus
                | TokenKind::Minus
                | TokenKind::Tilde
                | TokenKind::Exclamation
                | TokenKind::PlusPlus
                | TokenKind::MinusMinus
                | TokenKind::Lt
                // …, and its error tolerance for a leading binary operator.
                | TokenKind::QuestionQuestion
                | TokenKind::AmpAmp
                | TokenKind::PipePipe
                | TokenKind::Pipe
                | TokenKind::Caret
                | TokenKind::Amp
                | TokenKind::EqEq
                | TokenKind::BangEq
                | TokenKind::EqEqEq
                | TokenKind::BangEqEq
                | TokenKind::Gt
                | TokenKind::LtEq
                | TokenKind::GtEq
                | TokenKind::LtLt
                | TokenKind::GtGt
                | TokenKind::GtGtGt
                | TokenKind::Star
                | TokenKind::Slash
                | TokenKind::Percent
                | TokenKind::StarStar
                // The scanner's own `/` for a regular expression literal.
                | TokenKind::SlashEq
        )
    }

    fn starts_strong_declaration(&self) -> bool {
        self.nth_starts_strong_declaration(0)
    }

    fn nth_starts_strong_declaration(&self, offset: usize) -> bool {
        let token_index = self.cursor + offset;
        if self.tokens.get(token_index).is_some_and(|token| {
            token.kind == TokenKind::Ident
                && &self.source[usize::from(token.range.start())..usize::from(token.range.end())]
                    == "const"
        }) && token_index
            .checked_sub(1)
            .and_then(|index| self.tokens.get(index))
            .is_some_and(|token| {
                &self.source[usize::from(token.range.start())..usize::from(token.range.end())]
                    == "as"
            })
            && !self.has_line_break_before(offset)
        {
            return false;
        }
        self.nth_at(offset, TokenKind::At)
            || self.tokens.get(self.cursor + offset).is_some_and(|token| {
                if token.kind != TokenKind::Ident {
                    return false;
                }
                let start = u32::from(token.range.start()) as usize;
                let end = u32::from(token.range.end()) as usize;
                matches!(
                    &self.source[start..end],
                    "import"
                        | "export"
                        | "const"
                        | "let"
                        | "var"
                        | "function"
                        | "class"
                        | "struct"
                        | "interface"
                        | "enum"
                        | "namespace"
                        | "module"
                        | "type"
                )
            })
    }

    fn has_line_break_before_current(&self) -> bool {
        let start = u32::from(self.current().range.start()) as usize;
        let previous_end = self
            .cursor
            .checked_sub(1)
            .and_then(|index| self.tokens.get(index))
            .map_or(start, |token| u32::from(token.range.end()) as usize);
        self.source[previous_end.min(start)..start].contains(['\n', '\r'])
    }

    fn has_line_break_before(&self, offset: usize) -> bool {
        let Some(token) = self.tokens.get(self.cursor + offset) else {
            return false;
        };
        let start = u32::from(token.range.start()) as usize;
        let previous_end = self
            .cursor
            .checked_add(offset)
            .and_then(|index| index.checked_sub(1))
            .and_then(|index| self.tokens.get(index))
            .map_or(start, |previous| u32::from(previous.range.end()) as usize);
        self.source[previous_end.min(start)..start].contains(['\n', '\r'])
    }

    /// The current string token's value, under the **parser outline's**
    /// contract: the first and last byte removed unconditionally, `""` for a
    /// token shorter than two bytes.
    ///
    /// [`strip_quotes_unconditional`](crate::tree::strip_quotes_unconditional)
    /// is the one implementation of that contract (moved there by
    /// `R1-SYNTAX-TRAVERSAL-SINGLE-SOURCE-FOLLOWUP`), and it is deliberately
    /// **not** the readers' `tree::strip_quotes`: the parser has already
    /// checked the token kind, so it strips the delimiters it knows are there
    /// even when the literal is unterminated, while the clause readers leave
    /// such a token alone.
    fn string_value(&self) -> String {
        crate::tree::strip_quotes_unconditional(self.current_text())
    }

    fn error_current(&mut self, kind: SyntaxErrorKind, message: &str) {
        self.error_at(self.current().range, kind, message);
    }

    /// Report `kind` at an explicit range, keeping the "one report per start
    /// position" rule of [`Self::error_current`]. Used where the reference
    /// anchors on a construct the cursor already left (TS 1477 anchors on the
    /// `<…>` type-argument group of an instantiation expression).
    fn error_at(&mut self, range: TextRange, kind: SyntaxErrorKind, message: &str) {
        // DevEco drops a report whose *start* equals the last reported
        // error's start (TypeScript's `parseErrorAtPosition`), which is why an
        // unclosed body at end of file carries a single zero-width closer
        // report: DevEco probes `class A { constructor` and
        // `class A { if (x) {` both report one TS 1005 "'}' expected." at end
        // of file, not one per unclosed construct.
        if self
            .errors
            .last()
            .is_some_and(|error| error.range.start() == range.start())
        {
            return;
        }
        self.errors
            .push(SyntaxError::with_kind(range, kind, message));
    }

    fn require_feature(&mut self, feature: SyntaxFeature, message: &str) {
        if !self.config.supports(feature) {
            self.error_current(SyntaxErrorKind::UnexpectedToken, message);
        }
    }

    fn require_type_syntax(&mut self) {
        if self.config.language_mode == super::LanguageMode::JavaScript {
            self.error_current(
                SyntaxErrorKind::UnexpectedToken,
                "TypeScript type syntax is not available in JavaScript",
            );
        }
    }

    fn word(&self, word: &str) -> bool {
        self.at(TokenKind::Ident) && self.current_text() == word
    }

    /// Whether the explicit static ETS (ArkTS 1.2) grammar is selected.
    ///
    /// Every static-only production and diagnostic is gated on this answer, so
    /// the same bytes keep their ArkTS 1.1/TypeScript/JavaScript reading unless
    /// the caller asked for [`LanguageMode::EtsStatic`].
    fn is_ets_static(&self) -> bool {
        self.config.language_mode == LanguageMode::EtsStatic
    }

    /// Whether the cursor sits inside a static ETS ArkUI 1.2 context.
    fn in_ets_static_arkui_context(&self) -> bool {
        self.is_ets_static() && self.ets_static.in_arkui_context()
    }

    /// Run `parse` with the given static ETS context increments applied.
    ///
    /// The increments are visible only inside the closure, so a nested body
    /// always restores its enclosing context even when the body is malformed.
    fn with_ets_static_context<T>(
        &mut self,
        component: bool,
        ui_function: bool,
        children: bool,
        extend: bool,
        parse: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let saved = self.ets_static;
        if component {
            self.ets_static.component += 1;
        }
        if ui_function {
            self.ets_static.ui_function += 1;
        }
        if children {
            self.ets_static.children += 1;
        }
        if extend {
            self.ets_static.extend += 1;
        }
        let result = parse(self);
        self.ets_static = saved;
        result
    }

    /// Run a function/arrow body with the UI context reset, then optionally
    /// activate its own UI flag. The component counter is kept: it selects a
    /// struct's `build`/`pageTransition` render method, not a nested body's
    /// component context. This prevents an ordinary nested function or arrow
    /// from inheriting `ui_function`/`children`/`extend` from its caller.
    fn with_ets_static_body_context<T>(
        &mut self,
        ui_function: bool,
        extend: bool,
        parse: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let saved = self.ets_static;
        self.ets_static.ui_function = 0;
        self.ets_static.children = 0;
        self.ets_static.extend = 0;
        self.ets_static.next_callback = false;
        if ui_function {
            self.ets_static.ui_function += 1;
        }
        if extend {
            self.ets_static.extend += 1;
        }
        let result = parse(self);
        self.ets_static = saved;
        result
    }

    /// Take the pending UI-callback marker for the next function body.
    fn take_ets_static_ui_callback(&mut self) -> bool {
        let pending = self.ets_static.next_callback;
        self.ets_static.next_callback = false;
        pending
    }

    fn nth_word(&self, offset: usize, word: &str) -> bool {
        let Some(token) = self.tokens.get(self.cursor + offset) else {
            return false;
        };
        if token.kind != TokenKind::Ident {
            return false;
        }
        let start = u32::from(token.range.start()) as usize;
        let end = u32::from(token.range.end()) as usize;
        &self.source[start..end] == word
    }

    fn at_name(&self) -> bool {
        matches!(
            self.current().kind,
            TokenKind::Ident | TokenKind::PrivateIdent
        )
    }

    /// Whether the word cannot be a binding identifier. The table itself lives
    /// in [`keyword`] so the two import-clause readers above this layer apply
    /// the same words; see that module for the difference from the caret side's
    /// larger navigation table.
    fn current_reserved_word(&self) -> bool {
        self.at(TokenKind::Ident) && reserved_word(self.current_text())
    }

    /// Whether a recovery diagnostic was already anchored on the current
    /// token. DevEco's recovery consumes an already-reported token silently
    /// at the next separator/junk check instead of stacking a second report
    /// on the same range (oracle probes `x ] y;`, `function f(a { return; }`).
    ///
    /// The scanner's reports are collected before the parse starts, so a
    /// lexical diagnostic anchored on the current token is never the *last*
    /// element of [`Self::errors`] once the parser has reported anything; the
    /// reference reports them inline, where its `parseErrorAtPosition` dedupes
    /// against the immediately preceding report. Both sources are one stream
    /// here: an invalid character that already carries TS 1127 must not
    /// collect a second report at the same range (`let x: { v: number }.foo
    /// £;` — the reference has `1005[20,21)` + `1127[25,26)` and no third
    /// report, where this stage used to add `1005[25,26)`).
    fn current_token_reported(&self) -> bool {
        let range = self.current().range;
        self.errors.last().is_some_and(|error| error.range == range)
            || self.lexical_errors.iter().any(|error| error.range == range)
    }

    fn nth_is_name(&self, offset: usize) -> bool {
        matches!(
            self.nth_kind(offset),
            Some(TokenKind::Ident | TokenKind::PrivateIdent)
        )
    }

    /// The index (relative to the cursor) of the token right after the `]`
    /// that closes the bracket group at `offset`, when that group is a
    /// well-formed computed member name (`['x']`, `[Symbol.iterator]`,
    /// `[a + b]`, `[a[0]]`). `None` when the group is never closed before a
    /// statement separator or end of file, so callers fall back to the
    /// index-signature or statement recovery.
    fn index_after_computed_name(&self, offset: usize) -> Option<usize> {
        let mut depth = 0usize;
        let mut index = self.cursor + offset;
        while let Some(token) = self.tokens.get(index) {
            match token.kind {
                TokenKind::LBracket => depth += 1,
                TokenKind::RBracket => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(index - self.cursor + 1);
                    }
                }
                TokenKind::Eof | TokenKind::Semi => return None,
                _ => {}
            }
            index += 1;
        }
        None
    }

    fn at(&self, kind: TokenKind) -> bool {
        self.current().kind == kind
    }

    fn nth_at(&self, offset: usize, kind: TokenKind) -> bool {
        self.nth_kind(offset) == Some(kind)
    }

    fn nth_kind(&self, offset: usize) -> Option<TokenKind> {
        self.tokens
            .get(self.cursor + offset)
            .map(|token| token.kind)
    }

    fn current(&self) -> &Token {
        &self.tokens[self.cursor.min(self.tokens.len().saturating_sub(1))]
    }

    fn current_text(&self) -> &str {
        let range = self.current().range;
        &self.source[u32::from(range.start()) as usize..u32::from(range.end()) as usize]
    }

    /// The source text of an arbitrary token of this parse.
    fn token_text(&self, token: &Token) -> &str {
        let range = token.range;
        &self.source[u32::from(range.start()) as usize..u32::from(range.end()) as usize]
    }

    /// The source text of the token `offset` tokens ahead, if any.
    fn nth_text(&self, offset: usize) -> Option<&str> {
        let token = self.tokens.get(self.cursor + offset)?;
        let start = u32::from(token.range.start()) as usize;
        let end = u32::from(token.range.end()) as usize;
        Some(&self.source[start..end])
    }

    fn start(&self) -> TextSize {
        self.current().range.start()
    }

    fn previous_end(&self) -> TextSize {
        self.cursor
            .checked_sub(1)
            .and_then(|index| self.tokens.get(index))
            .map_or(self.start(), |token| token.range.end())
    }

    fn bump(&mut self) {
        if self.cursor + 1 < self.tokens.len() {
            let token = &self.tokens[self.cursor];
            let start = usize::from(token.range.start());
            emit_trivia(
                self.source,
                self.event_cursor,
                start,
                self.lexical_errors,
                &mut self.events,
            );
            emit_token(
                super::SyntaxKind::Token(token.kind),
                token.range,
                self.lexical_errors,
                &mut self.events,
            );
            self.event_cursor = usize::from(token.range.end());
            self.cursor += 1;
        }
    }

    fn start_node(&mut self) -> Marker {
        let boundary = usize::from(self.start());
        emit_trivia(
            self.source,
            self.event_cursor,
            boundary,
            self.lexical_errors,
            &mut self.events,
        );
        self.event_cursor = boundary;
        let marker = Marker(self.events.len());
        self.events.push(Event::Tombstone);
        marker
    }

    fn complete_node(&mut self, marker: Marker, kind: super::SyntaxKind) -> CompletedMarker {
        self.events[marker.0] = Event::StartNode {
            kind,
            forward_parent: None,
        };
        self.events.push(Event::FinishNode);
        CompletedMarker(marker.0)
    }

    fn abandon_node(&mut self, marker: Marker) {
        self.events[marker.0] = Event::Tombstone;
    }

    /// The node kind a completed marker will carry (its start event's kind).
    fn completed_kind(&self, marker: CompletedMarker) -> super::SyntaxKind {
        match self.events.get(marker.0) {
            Some(Event::StartNode { kind, .. }) => *kind,
            _ => super::SyntaxKind::Error,
        }
    }

    /// The spelling of a completed expression that is exactly one bare
    /// identifier, if it is one. A member, optional chain, call, parenthesized
    /// group or non-null expression is not a bare callee and answers `None`.
    fn completed_identifier_text(&self, marker: CompletedMarker) -> Option<String> {
        if self.completed_kind(marker) != super::SyntaxKind::IdentifierExpression {
            return None;
        }
        let mut index = marker.0;
        while let Some(event) = self.events.get(index) {
            match event {
                Event::Token(_, range) => {
                    return self
                        .source
                        .get(usize::from(range.start())..usize::from(range.end()))
                        .map(str::to_owned);
                }
                Event::FinishNode => return None,
                Event::StartNode { .. } | Event::Tombstone => {}
            }
            index += 1;
        }
        None
    }

    /// Save every piece of mutable parse state a speculative parse can
    /// touch, so the attempt can be rolled back exactly through
    /// [`Self::restore`]: [`Self::try_parse`] on failure, and the arrow-header
    /// lookahead after every attempt.
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            cursor: self.cursor,
            events: self.events.len(),
            event_cursor: self.event_cursor,
            errors: self.errors.len(),
            type_closers: self.type_closers,
            type_literal_abandoned: self.type_literal_abandoned,
            member_body_bailout: self.member_body_bailout,
            dynamic_imports: self.dynamic_imports.len(),
            ets_static: self.ets_static,
        }
    }

    fn restore(&mut self, snapshot: Snapshot) {
        self.cursor = snapshot.cursor;
        self.events.truncate(snapshot.events);
        self.event_cursor = snapshot.event_cursor;
        self.errors.truncate(snapshot.errors);
        self.type_closers = snapshot.type_closers;
        self.type_literal_abandoned = snapshot.type_literal_abandoned;
        self.member_body_bailout = snapshot.member_body_bailout;
        self.dynamic_imports.truncate(snapshot.dynamic_imports);
        self.ets_static = snapshot.ets_static;
    }

    /// Run `parse` speculatively: its events and diagnostics survive only
    /// when it returns `Some`. A `None` restores the cursor, the event
    /// stream, the diagnostics and every recovery flag, so the caller can
    /// fall back to the non-speculative reading of the same tokens.
    pub(super) fn try_parse<T>(&mut self, parse: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        let snapshot = self.snapshot();
        match parse(self) {
            Some(value) => Some(value),
            None => {
                self.restore(snapshot);
                None
            }
        }
    }

    /// Enter one guarded recursive-descent production, or recover when the
    /// recursion budget is spent.
    ///
    /// This is the single place the parser's recursion budget is charged:
    /// every production that can reach itself through the recursive descent
    /// enters here once — [`State::parse_items`], [`State::parse_item`],
    /// [`State::parse_expression_bp`], [`State::parse_type_bp`],
    /// [`State::parse_binding_inner`], [`State::parse_class_expression`],
    /// [`State::parse_new_expression`] and the type-operator arm of the type
    /// atom — so the counter is the number of live productions no matter
    /// which mix of blocks, statements, expressions, types, destructuring
    /// patterns, `keyof`/`readonly`/`unique`/`typeof` chains and `new` callees
    /// the input nests. The list is exhaustive rather than illustrative: a
    /// production that can reach itself without passing any of these entries
    /// would recurse past the budget without ever charging it, which is the
    /// defect the `new` entry was added to close.
    ///
    /// `Ok(())` means the caller may descend and must call
    /// [`Self::leave_production`] when its body returns. `Err(marker)` means
    /// the budget was already exhausted: [`Self::report_recursion_limit`] has
    /// reported the refusal on the current token and consumed the over-deep
    /// construct, and `marker` is the completed `Error` node that took its
    /// place. Callers that return a node hand that marker back as their
    /// result, which keeps the enclosing *expression* production from
    /// stacking a second report ("Expression expected.", …) on the recovered
    /// tokens; a production that has a further step of its own left (a
    /// `while` condition followed by its body, a statement list followed by
    /// its closer) can still find that step over budget and report once more,
    /// as the module documentation's measured counts record.
    fn enter_production(&mut self) -> Result<(), CompletedMarker> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(self.report_recursion_limit());
        }
        self.depth += 1;
        Ok(())
    }

    fn leave_production(&mut self) {
        self.depth -= 1;
    }

    /// Report a budget refusal, consume the over-deep construct, and return
    /// the `Error` node that replaces it. One refusal gets one report; the
    /// module documentation records how many refusals a given shape's entry
    /// point reaches, and why that is more than one for a `while` or a
    /// `switch` case.
    ///
    /// Called at the token that would have opened the construct one level too
    /// deep. The cursor always advances, so no caller can loop on a refused
    /// production. See [`Self::skip_refused_construct`] for how much is
    /// consumed.
    fn report_recursion_limit(&mut self) -> CompletedMarker {
        self.error_current(SyntaxErrorKind::NestingTooDeep, NESTING_TOO_DEEP);
        let marker = self.start_node();
        let before = self.cursor;
        self.skip_refused_construct();
        // A refused production must never leave the cursor where it was: the
        // enclosing loop would otherwise re-enter it forever.
        if self.cursor == before && !self.at(TokenKind::Eof) {
            self.bump();
        }
        self.complete_node(marker, super::SyntaxKind::Error)
    }

    /// Consume the refused construct without descending into it.
    ///
    /// The refused token starts a construct whose full extent only the
    /// recursive descent knows (`{ {`, `while (a) {`, `() =>`, `f(` …), so
    /// the recovery consumes the remainder of that construct instead of
    /// guessing its shape:
    ///
    /// * bracket groups are consumed balanced, so a `{`/`(`/`[` construct
    ///   (a block, a parenthesised group, a call, an array literal) is
    ///   swallowed exactly, and every following sibling still parses;
    /// * a `;` or a line break before a strong declaration at relative depth
    ///   zero ends the construct, and both stay for the enclosing parser;
    /// * a closer at relative depth zero belongs to an enclosing construct
    ///   and stays for its parser, so the enclosing block/argument list still
    ///   closes normally;
    /// * at module level with no such boundary the skip runs to end of file.
    ///
    /// The result is one diagnostic for the whole over-deep construct rather
    /// than one per level, and a tree whose enclosing structure is intact.
    fn skip_refused_construct(&mut self) {
        let mut expected: Vec<TokenKind> = Vec::new();
        loop {
            match self.current().kind {
                TokenKind::Eof => return,
                TokenKind::LBrace => expected.push(TokenKind::RBrace),
                TokenKind::LParen => expected.push(TokenKind::RParen),
                TokenKind::LBracket => expected.push(TokenKind::RBracket),
                TokenKind::RBrace | TokenKind::RParen | TokenKind::RBracket => {
                    if expected.last() != Some(&self.current().kind) {
                        return;
                    }
                    expected.pop();
                }
                TokenKind::Semi if expected.is_empty() => return,
                _ if expected.is_empty()
                    && self.starts_strong_declaration()
                    && self.has_line_break_before_current() =>
                {
                    return;
                }
                _ => {}
            }
            self.bump();
        }
    }

    fn finish_events(&mut self) {
        emit_trivia(
            self.source,
            self.event_cursor,
            self.source.len(),
            self.lexical_errors,
            &mut self.events,
        );
        self.event_cursor = self.source.len();
        self.events.push(Event::FinishNode);
    }
}

fn collect_folds(tokens: &[Token]) -> Vec<TextRange> {
    let mut stack = Vec::new();
    let mut folds = Vec::new();
    for token in tokens {
        match token.kind {
            TokenKind::LBrace => stack.push(token.range.start()),
            TokenKind::RBrace => {
                if let Some(start) = stack.pop() {
                    folds.push(TextRange::new(start, token.range.end()));
                }
            }
            _ => {}
        }
    }
    folds.sort_by_key(|range| (range.start(), range.end()));
    folds
}
