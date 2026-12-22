//! Type grammar: type annotations, predicates, the type binding-power
//! parser, type atoms, type literals and mapped types, and type
//! parameter and argument lists.

use super::*;

/// How far the reference lets a completed atom continue with the two
/// *entity-name* postfix steps (`.qualifier` and `<…>` type arguments). The
/// `[]` / `[K]` suffix stays shared by every atom (`parsePostfixType`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum PostfixQualifier {
    /// An entity name — `A`, `A.B`, `import("…").Foo`. The reference reads
    /// both the `.` chain and the type arguments inside `parseTypeReference`
    /// (`parseImportType` for the import form), so `A.foo<T>` is silent.
    EntityName,
    /// A keyword type (`string`, `number`, `undefined`, …). The reference's
    /// `parseNonArrayType` reads it as a keyword *only* while no `.` follows
    /// (`parseKeywordAndNoDot()` then `|| parseTypeReference()`), so a
    /// following `.` turns the whole thing into an entity name:
    /// `let x: string.foo;` and `let x: string.foo<T>;` are silent, while
    /// `let x: string<T>;` reports TS 1005 on the `<` (probes `kw-string-dot`,
    /// `string-foo-args`, `kw-string-args`).
    KeywordType,
    /// Neither: every other atom stops at a `.`/`<`.
    None,
}

impl State<'_> {
    /// The postfix qualifier of the word-shaped atoms that share one token
    /// kind in this lexer (`TokenKind::Ident`).
    ///
    /// The three sets are the reference's `parseNonArrayType` keyword table as
    /// measured on the installed DevEco build: `true`/`false`/`null` are
    /// literal types, `void` and the ETS `function` keyword are plain keyword
    /// types with no fallback (`let x: function;` and `let x: function[];` are
    /// silent while `let x: function.foo;` reports TS 1005 [15,16) on the `.`
    /// and `let x: function<T>;` TS 1005 [15,16) on the `<`), `this` is its own
    /// `ThisType`, and the ten keyword types below fall back to a type
    /// reference when a `.` follows.
    fn word_postfix_qualifier(text: &str) -> PostfixQualifier {
        match text {
            "any" | "unknown" | "never" | "undefined" | "string" | "number" | "bigint"
            | "boolean" | "symbol" | "object" => PostfixQualifier::KeywordType,
            "void" | "null" | "true" | "false" | "this" | "function" => PostfixQualifier::None,
            _ => PostfixQualifier::EntityName,
        }
    }

    /// Whether the token at the cursor can start a *type* but not a binding in
    /// a parameter-list recovery position — the reference's `isStartOfType`
    /// half of `isStartOfParameter`.
    ///
    /// This is not a parameter-position word list: it reuses the type
    /// grammar's own vocabulary. The literal arm is the parameter-start
    /// subset of [`State::parse_type_atom`]'s literal tokens
    /// ([`State::starts_literal_type`]); the word arm is
    /// [`State::word_postfix_qualifier`]'s keyword-type table plus the two
    /// type operators this module routes by name (`new` constructor types and
    /// `typeof` type queries). Callers resolve the two exceptions before
    /// asking: `this` is a this-parameter name and `function` is a declaration
    /// break, so neither reaches the word arm as a junk type start.
    ///
    /// Measured with the committed driver (DevEco 26.0.0.851, ETS restricted
    /// parse), these tokens keep a zero-width missing-name parameter at the
    /// previous token's end when they appear after a missing comma:
    /// `function f(module "m" {}) {}` (`[17,17)`), `function f(a "m") {}`
    /// (`[12,12)`), ``function f(a `t`) {}`` (`[12,12)`), and the same for
    /// numbers, bigints, `true`/`false`/`null`/`void`/`new`/`typeof`.
    ///
    /// Two boundaries are deliberate:
    ///
    /// * `Minus` is not part of the parameter-start set. The reference's
    ///   `isStartOfType(inStartOfParameter = true)` rejects the unary minus,
    ///   so `function f(a -1) {}` ends the list at `-` and parses `-1` as an
    ///   ExpressionStatement. list-abort covers *reserved words*
    ///   only, so this layer keeps the pre-existing in-list empty-named
    ///   parameter shape for `-`; the exact difference is registered in
    ///   `parser_registers_the_negative_literal_boundary`. Adding `Minus` here
    ///   would forge a zero-width parameter instead, which is not the
    ///   reference's shape either.
    /// * `TemplateHead` admits the *start* of an interpolated template literal
    ///   type, but this predicate only answers that question; the
    ///   parameter-list junk step consumes the head and does not run
    ///   [`State::parse_type_atom`]'s span loop. The reference's second
    ///   zero-width recovery after the template spans is therefore a
    ///   registered difference (see
    ///   `parser_registers_the_interpolated_template_parameter_boundary`).
    ///
    /// `extends` and the other reserved words that are neither names,
    /// modifiers, declaration breaks, nor type starts are *consumed* without a
    /// parameter; a reserved word that can open a statement ends the list
    /// instead.
    pub(super) fn at_parameter_type_junk(&self) -> bool {
        Self::starts_literal_type(self.current().kind)
            || self.current().kind == TokenKind::Ident
                && (Self::word_postfix_qualifier(self.current_text())
                    != PostfixQualifier::EntityName
                    || matches!(self.current_text(), "new" | "typeof"))
    }

    /// The literal-type token starts that [`State::parse_type_atom`] reads and
    /// that the parameter-start predicate also accepts.
    ///
    /// `String` / `Number` / `BigInt` / `Template` are complete one-token
    /// literal atoms; `TemplateHead` starts the multi-token template literal
    /// type that [`State::parse_type_atom`] continues through its spans. The
    /// parameter-start question is only "can a type start here?", so it uses
    /// the same set. `Minus` is deliberately absent: the reference's
    /// `isStartOfType(inStartOfParameter = true)` rejects the unary minus in a
    /// parameter position, so `f(a -1)` ends the list instead of keeping a
    /// zero-width parameter.
    fn starts_literal_type(kind: TokenKind) -> bool {
        matches!(
            kind,
            TokenKind::String
                | TokenKind::Number
                | TokenKind::BigInt
                | TokenKind::Template
                | TokenKind::TemplateHead
        )
    }

    pub(super) fn parse_type_annotation(&mut self) -> Option<TextRange> {
        self.parse_type_annotation_with_predicate(false)
    }

    pub(super) fn parse_return_type_annotation(&mut self) -> Option<TextRange> {
        self.parse_type_annotation_with_predicate(true)
    }

    fn parse_type_annotation_with_predicate(&mut self, allow_predicate: bool) -> Option<TextRange> {
        let marker = self.start_node();
        debug_assert!(self.at(TokenKind::Colon));
        self.require_type_syntax();
        self.bump();
        let start = self.start();
        let parsed = if self.at_type_recovery_boundary() {
            None
        } else if self.starts_type_predicate() {
            if !allow_predicate {
                self.error_current(
                    SyntaxErrorKind::UnexpectedToken,
                    "type predicates are only allowed in function and method return types",
                );
            }
            Some(self.parse_type_predicate())
        } else {
            self.parse_type_bp(0)
        };
        if parsed.is_none() {
            // TS 1110 "Type expected." anchored on the current token (the
            // token that should have started the type) (baseline
            // `type-missing-after-colon`, gap plan §7 item 1).
            self.error_current(SyntaxErrorKind::TypeExpected, "Type expected.");
            let marker = self.start_node();
            self.complete_node(marker, super::SyntaxKind::Error);
        }
        self.complete_node(marker, super::SyntaxKind::TypeAnnotation);
        let end = self.previous_end();
        (end > start).then(|| TextRange::new(start, end))
    }

    fn starts_type_predicate(&self) -> bool {
        self.word("asserts")
            || matches!(self.current_text(), "this") && self.nth_word(1, "is")
            || self.at_name() && self.nth_word(1, "is")
    }

    fn parse_type_predicate(&mut self) -> CompletedMarker {
        let marker = self.start_node();
        let assertion = if self.word("asserts") {
            self.bump();
            true
        } else {
            false
        };
        if self.at_name() && !self.word("is") {
            self.bump();
        } else {
            self.type_error("expected type predicate parameter");
        }
        if self.word("is") {
            self.bump();
            if self.parse_type_bp(0).is_none() {
                self.type_error("expected predicate type");
            }
        } else if !assertion {
            self.type_error("expected 'is' in type predicate");
        }
        self.complete_node(marker, super::SyntaxKind::TypePredicate)
    }

    /// Parse one type, one budget unit deeper.
    ///
    /// Recursive type forms (parenthesised, array, tuple, generic-argument,
    /// type-literal and function types) all re-enter here. An over-budget
    /// position yields the recovery's `Error` node as this production's
    /// result, so callers do not add a second report on the skipped tokens.
    pub(super) fn parse_type_bp(&mut self, minimum_bp: u8) -> Option<CompletedMarker> {
        if let Err(error) = self.enter_production() {
            return Some(error);
        }
        let parsed = self.parse_type_bp_body(minimum_bp);
        self.leave_production();
        parsed
    }

    fn parse_type_bp_body(&mut self, minimum_bp: u8) -> Option<CompletedMarker> {
        // A fresh type parse never inherits an earlier member abandonment;
        // the alias parser reads the flag right after its own top-level
        // parse (see `parse_type_alias`).
        self.type_literal_abandoned = false;
        // DevEco accepts a leading `|`/`&` in a type position (oracle
        // probes `type Value = | string;` and `type Value = & object;` are
        // silent), so the separator is consumed without a report.
        if matches!(self.current().kind, TokenKind::Pipe | TokenKind::Amp) {
            self.bump();
        }
        let mut left = self.parse_type_atom()?;
        loop {
            if self.word("extends") && minimum_bp == 0 {
                let marker = left.precede(&mut self.events);
                self.bump();
                if self.parse_type_bp(1).is_none() {
                    self.type_error("expected conditional type constraint");
                }
                if self.at(TokenKind::Question) {
                    self.bump();
                } else {
                    self.type_error("expected '?' in conditional type");
                }
                if self.parse_type_bp(0).is_none() {
                    self.type_error("expected true branch type");
                }
                if self.at(TokenKind::Colon) {
                    self.bump();
                } else {
                    self.type_error("expected ':' in conditional type");
                }
                if self.parse_type_bp(0).is_none() {
                    self.type_error("expected false branch type");
                }
                left = self.complete_node(marker, super::SyntaxKind::ConditionalType);
                continue;
            }
            let (left_bp, right_bp, kind) = match self.current().kind {
                TokenKind::Pipe => (1, 2, super::SyntaxKind::UnionType),
                TokenKind::Amp => (2, 3, super::SyntaxKind::IntersectionType),
                _ => break,
            };
            if left_bp < minimum_bp {
                break;
            }
            let marker = left.precede(&mut self.events);
            self.bump();
            if self.parse_type_bp(right_bp).is_none() {
                // TS 1110 "Type expected." anchored on the current token (the
                // missing union/intersection member) (baseline
                // `type-union-missing-right`, gap plan §7 item 1).
                self.error_current(SyntaxErrorKind::TypeExpected, "Type expected.");
                let marker = self.start_node();
                self.complete_node(marker, super::SyntaxKind::Error);
            }
            left = self.complete_node(marker, kind);
        }
        Some(left)
    }

    /// Parse one type atom and its postfix suffixes (`A.B`, `A<T>`, `A[]`,
    /// `A[K]`).
    ///
    /// Every atom that the reference parses *below* its postfix loop — name
    /// references, literals, template literal types, tuples, type literals,
    /// mapped types, import types and parenthesised types — must reach the
    /// shared `[` / `[K]` loop at the end of this function. The atoms above
    /// that loop (`new` constructor types, `infer` and the `keyof`/`readonly`/
    /// `unique`/`typeof` operators) return early on purpose; each early return
    /// carries the reference evidence for that decision.
    ///
    /// The `.`-qualifier chain and the `<…>` type arguments are *not* part of
    /// that shared loop: the reference reads both inside `parseTypeReference`
    /// (and `parseImportType`), i.e. only when the atom is an entity name.
    /// Every other atom stops at a `.`/`<` exactly like the reference's
    /// `parsePostfixType`, whose only continuation is `[`. Deviating cells
    /// where the reference *is* silent (a `<` that the enclosing expression
    /// reads as a comparison operator after an `as` type) and the diagnostics
    /// the enclosing production then owns are recorded in
    /// `tests/syntax/type_postfix_entity.rs`.
    fn parse_type_atom(&mut self) -> Option<CompletedMarker> {
        if self.word("new") || self.word("abstract") && self.nth_word(1, "new") {
            let marker = self.start_node();
            if self.word("abstract") {
                self.bump();
            }
            self.bump();
            if self.at(TokenKind::Lt) {
                self.parse_declaration_type_parameters();
            }
            if self.at(TokenKind::LParen) {
                self.parse_function_type_parameters();
            } else {
                self.type_error("expected constructor type parameter list");
            }
            if self.at(TokenKind::Arrow) {
                self.bump();
            } else {
                self.type_error("expected '=>' in constructor type");
            }
            if self.parse_type_bp(0).is_none() {
                self.type_error("expected constructed type");
            }
            // Deliberately early: the reference parses `new (…) => T` at its
            // `parseType` level, *above* the postfix loop
            // (`isStartOfFunctionTypeOrConstructorType`), so an array suffix
            // binds to the constructed type and never to the constructor
            // type. `let x: new () => number [];` is a `ConstructorType`
            // wrapping `ArrayType(number)` — the return-type parse above
            // already consumed the suffix, so falling through would have
            // nothing to absorb; an array *of* constructor types needs
            // parentheses (probes `ctor-postfix`, `ctor-array`,
            // `ctor-lit-array`, `ctor-array-paren` are all silent).
            return Some(self.complete_node(marker, super::SyntaxKind::ConstructorType));
        }

        if self.word("infer") {
            let marker = self.start_node();
            self.bump();
            if self.at_name() {
                self.bump();
            } else {
                self.type_error("expected inferred type parameter name");
            }
            if self.word("extends") {
                self.bump();
                if self.parse_type_bp(1).is_none() {
                    self.type_error("expected inferred type constraint");
                }
            }
            // Deliberately early: the reference parses `infer T` in
            // `parseTypeOperatorOrHigher`, above the postfix loop, and does
            // *not* absorb a suffix. `let x: infer V[];` reports TS 1005
            // "',' expected." on the `[` (probe `infer-array-plain`), and
            // `U extends infer V[] ? …` reports TS 1005 "'?' expected." on the
            // same token (probe `infer-array-cond`), so widening this arm
            // would silently accept source the reference rejects.
            return Some(self.complete_node(marker, super::SyntaxKind::InferType));
        }

        if matches!(
            self.current_text(),
            "keyof" | "readonly" | "unique" | "typeof"
        ) {
            // The type-operator cycle (`keyof keyof … T`) recurses through
            // this atom rather than through `parse_type_bp`, so it charges
            // the shared budget here too.
            if let Err(error) = self.enter_production() {
                return Some(error);
            }
            let marker = self.start_node();
            self.bump();
            if self.parse_type_atom().is_none() {
                // TS 1110 "Type expected." anchored on the current token.
                self.error_current(SyntaxErrorKind::TypeExpected, "Type expected.");
            }
            self.leave_production();
            // Deliberately early: the reference parses these operators in
            // `parseTypeOperatorOrHigher`, above the postfix loop, and the
            // operand recursion above already goes through this same atom —
            // i.e. it *does* absorb the suffix. `let x: keyof T[];` is
            // `TypeOperator(ArrayType(T))` and `keyof T[][]` nests both
            // suffixes inside the operator (probes `keyof-array`,
            // `typeop-postfix`, `typeof-array` are silent and have exactly
            // that shape). Falling through would be a structural no-op that
            // could only re-wrap an already-complete postfix chain.
            return Some(self.complete_node(marker, super::SyntaxKind::TypeOperator));
        }

        let marker = self.start_node();
        // How far this atom may continue with the entity-name postfix steps;
        // see [`PostfixQualifier`]. `this` is not an entity name: the
        // reference reports TS 1005 on the `.` in `let x: this.foo;` (probe
        // `kw-this-dot`), and neither is any literal, tuple, type literal,
        // mapped type, template literal, parenthesised or array type.
        let (mut completed, qualifier) = match self.current().kind {
            TokenKind::Ident if self.word("import") && self.nth_at(1, TokenKind::LParen) => {
                self.bump();
                self.skip_balanced(
                    TokenKind::LParen,
                    TokenKind::RParen,
                    SyntaxErrorKind::MissingParen,
                );
                while self.at(TokenKind::Dot) {
                    self.bump();
                    if self.at_name() {
                        self.bump();
                    } else {
                        self.type_error("expected imported type name");
                        break;
                    }
                }
                // The reference parses `import("…")` in `parseNonArrayType`,
                // i.e. *below* the postfix loop: `let x: import("./a")[];`,
                // `let x: import("./a").Foo[];` and
                // `let x: import("./a").Foo[K];` are all silent with the
                // suffix wrapped around the import type (probes
                // `import-array`, `import-dot-array`, `import-index`), so
                // fall through to the shared loop instead of returning here.
                (
                    self.complete_node(marker, super::SyntaxKind::ImportType),
                    PostfixQualifier::EntityName,
                )
            }
            TokenKind::Ident | TokenKind::PrivateIdent => {
                let is_this = self.word("this");
                let qualifier = Self::word_postfix_qualifier(self.current_text());
                self.bump();
                let kind = if is_this {
                    super::SyntaxKind::ThisType
                } else {
                    super::SyntaxKind::TypeReference
                };
                (self.complete_node(marker, kind), qualifier)
            }
            TokenKind::Minus
                if matches!(
                    self.nth_kind(1),
                    Some(TokenKind::Number | TokenKind::BigInt)
                ) =>
            {
                // A negative numeric literal type: DevEco parses the `-` and
                // the literal into a `LiteralType` (probes `let x: -1;`,
                // `type T = -1;`, `let x: Array<-1>;`, `let x: - 1;`,
                // `-1.5`, `-1n`, `-0x10`, `let x: -1[];`, `let x: (-1);` and
                // `let x = 1 as -1;` are all clean); any other operand keeps
                // TS 1110 "Type expected." anchored on the `-` (probes
                // `let x: +1;`, `let x: -\"a\";`, `let x: -true;`).
                self.bump();
                self.bump();
                (
                    self.complete_node(marker, super::SyntaxKind::LiteralType),
                    PostfixQualifier::None,
                )
            }
            TokenKind::TemplateHead => {
                self.bump();
                loop {
                    if self.parse_type_bp(0).is_none() {
                        self.type_error("expected type in template literal type");
                    }
                    if self.at(TokenKind::TemplateMiddle) {
                        self.bump();
                        continue;
                    }
                    if self.at(TokenKind::TemplateTail) {
                        self.bump();
                    } else {
                        self.type_error("expected template literal type continuation");
                    }
                    break;
                }
                // The reference parses template literal types in
                // `parseNonArrayType`, below the postfix loop:
                // `let x: \`a${string}\`[];` is silent and yields
                // `ArrayType(TemplateLiteralType(…))` (probe `tmpl-array`),
                // so fall through to the shared loop.
                (
                    self.complete_node(marker, super::SyntaxKind::TemplateLiteralType),
                    PostfixQualifier::None,
                )
            }
            kind if Self::starts_literal_type(kind) => {
                self.bump();
                (
                    self.complete_node(marker, super::SyntaxKind::LiteralType),
                    PostfixQualifier::None,
                )
            }
            TokenKind::LBracket => {
                self.bump();
                while !self.at(TokenKind::RBracket) && !self.at(TokenKind::Eof) {
                    if self.at(TokenKind::Comma) {
                        // An element position that cannot start a type after
                        // the separator: TS 1110 "Type expected." anchored on
                        // the token (baseline `type-tuple-missing-element`,
                        // gap plan §7 item 1). The hole is still consumed so
                        // the trailing elements keep their nodes.
                        self.error_current(SyntaxErrorKind::TypeExpected, "Type expected.");
                        self.bump();
                        continue;
                    }
                    if self.at(TokenKind::Ellipsis) {
                        self.bump();
                    }
                    let labeled = self.at_name()
                        && (self.nth_at(1, TokenKind::Colon)
                            || self.nth_at(1, TokenKind::Question)
                                && self.nth_at(2, TokenKind::Colon));
                    if labeled {
                        self.bump();
                        if self.at(TokenKind::Question) {
                            self.bump();
                        }
                        self.bump();
                    }
                    if self.parse_type_bp(0).is_none() {
                        // TS 1110 "Type expected." anchored on the current
                        // token (the missing tuple element) (baseline
                        // `type-tuple-missing-element`, gap plan §7 item 1).
                        self.error_current(SyntaxErrorKind::TypeExpected, "Type expected.");
                        self.bump();
                    }
                    // An optional element marker: the reference wraps the
                    // element in an `OptionalType` and is silent
                    // (`let ot: [number?] = [];`, probe), so the marker is
                    // consumed and the element list continues.
                    if self.at(TokenKind::Question) {
                        self.bump();
                    }
                    if self.at(TokenKind::Comma) {
                        self.bump();
                    } else if self.at(TokenKind::RBracket) || self.at(TokenKind::Eof) {
                        break;
                    } else {
                        // Missing element separator: the reference's
                        // `parseDelimitedList` reports TS 1005 on the junk
                        // token — deduplicated against a refusal the element
                        // itself already anchored there — and then lets the
                        // run continue the element list, so a following type
                        // is read as the next element (probe
                        // `let x: [{ v: number }.foo];` is one TS 1005 on the
                        // `.`, with `foo` kept as a second tuple element).
                        if !self.current_token_reported() {
                            self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
                        }
                        // A declaration keyword or a statement separator
                        // cannot continue the element list: the reference's
                        // `abortParsingListOrMoveToNextToken` leaves it for the
                        // enclosing list, so a missing closer never swallows
                        // the following declaration (baseline
                        // `tuple_type_missing_close_recovers_before_following_declaration`).
                        if matches!(
                            self.current().kind,
                            TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
                        ) || self.current_reserved_word()
                        {
                            break;
                        }
                        self.bump();
                    }
                }
                if self.at(TokenKind::RBracket) {
                    self.bump();
                } else {
                    self.type_error("expected ']'");
                }
                // The reference parses tuple types in `parseNonArrayType`,
                // below the postfix loop: `let x: [number][];` is silent and
                // yields `ArrayType(TupleType(…))` (probes `tuple-array`,
                // `tuple-array2`, `tuple-index`), so fall through to the
                // shared loop.
                (
                    self.complete_node(marker, super::SyntaxKind::TupleType),
                    PostfixQualifier::None,
                )
            }
            TokenKind::LParen => {
                if self.parenthesized_type_is_function() {
                    self.parse_function_type_parameters();
                    if self.at(TokenKind::Arrow) {
                        self.bump();
                    } else {
                        // TS 1005 "\u{27}=>\u{27} expected." anchored on the current
                        // token — a parameter-list-shaped paren group
                        // without the arrow parses its return type anyway
                        // (baseline `type-function-missing-arrow`, gap plan
                        // §7 item 1).
                        self.error_current(
                            SyntaxErrorKind::LexTokenExpected,
                            "\u{27}=>\u{27} expected.",
                        );
                    }
                    let return_type = if self.starts_type_predicate() {
                        Some(self.parse_type_predicate())
                    } else {
                        self.parse_type_bp(0)
                    };
                    if return_type.is_none() {
                        self.type_error("expected function return type");
                    }
                    (
                        self.complete_node(marker, super::SyntaxKind::FunctionType),
                        PostfixQualifier::None,
                    )
                } else {
                    self.bump();
                    self.parse_type_bp(0);
                    if self.at(TokenKind::RParen) {
                        self.bump();
                    } else {
                        self.error_current(SyntaxErrorKind::MissingParen, "expected ')'");
                    }
                    (
                        self.complete_node(marker, super::SyntaxKind::ParenthesizedType),
                        PostfixQualifier::None,
                    )
                }
            }
            TokenKind::LBrace => {
                // A type literal and a mapped type are ordinary non-array
                // atoms: the reference parses them in `parseNonArrayType`,
                // below the postfix loop, so `let x: { v: number }[];`,
                // `let x: { v: number }[number];` and
                // `type M = { [K in keyof T]: T[K] }[];` are silent and yield
                // `ArrayType(TypeLiteral)` / `IndexedAccessType(TypeLiteral)`
                // / `ArrayType(MappedType)` (probes `lit-prop`, `lit-index`,
                // `mapped-array`). Returning early here left the suffix to the
                // enclosing statement or parameter list, which read it as a
                // sibling `ArrayBindingPattern` — a phantom parameter — plus
                // a bogus "',' expected.". Complete the atom and let the
                // shared postfix loop below absorb the suffix.
                if self.type_literal_is_mapped() {
                    self.parse_mapped_type_body();
                    (
                        self.complete_node(marker, super::SyntaxKind::MappedType),
                        PostfixQualifier::None,
                    )
                } else {
                    self.parse_type_literal_body();
                    (
                        self.complete_node(marker, super::SyntaxKind::TypeLiteral),
                        PostfixQualifier::None,
                    )
                }
            }
            _ => {
                self.abandon_node(marker);
                return None;
            }
        };

        if qualifier != PostfixQualifier::None {
            // `A.B` / `A.B.C` — the qualifier chain belongs to the entity
            // name; the reference reads it in `parseEntityNameOfTypeReference`
            // before any type arguments, so `let x: A.foo<T>;` is silent while
            // `let x: A<T>.foo;` reports TS 1005 on the `.` (probes
            // `let-generic-dot-args`, `let-generic-dot`). Keyword types enter
            // this path too, because a `.` demotes them to a type reference
            // (see [`PostfixQualifier::KeywordType`]).
            let mut qualified = qualifier == PostfixQualifier::EntityName;
            while self.at(TokenKind::Dot) {
                qualified = true;
                let wrapper = completed.precede(&mut self.events);
                self.bump();
                if self.at_name() {
                    self.bump();
                } else {
                    self.error_current(SyntaxErrorKind::UnexpectedToken, "expected type name");
                }
                completed = self.complete_node(wrapper, super::SyntaxKind::QualifiedType);
            }
            // `<…>` type arguments. `import("./a")<T>` and
            // `import("./a").Foo<T>` stay legal here: the group is the import
            // type's own argument list. A bare keyword type does not take
            // them (`let x: string<T>;` reports TS 1005 on the `<`, probe
            // `kw-string-args`), only the entity name the `.` produced
            // (`let x: string.foo<T>;` is silent, probe `string-foo-args`).
            if qualified && self.at(TokenKind::Lt) {
                let wrapper = completed.precede(&mut self.events);
                self.parse_type_arguments();
                completed = self.complete_node(wrapper, super::SyntaxKind::GenericType);
            }
        } else if self.at(TokenKind::Dot) {
            // A `.` can never continue a completed non-entity atom: the
            // reference's `parsePostfixType` has no `.` step, so the type ends
            // and the enclosing production reports its missing separator on
            // this token. Probe evidence (all TS 1005 at the `.`): variable
            // declaration `let x: { v: number }.foo;` and
            // `let x: (A).foo;` -> "',' expected."; `type X = [number].foo;` ->
            // "';' expected."; parameter list and tuple element ->
            // "',' expected."; type argument -> "'>' expected."; class/interface
            // member -> "';' expected."; `as` type `z as { v: number }.foo` ->
            // "',' expected."; angle assertion `<{ v: number }.foo>1` ->
            // "'>' expected.". Reporting here keeps the token with the
            // enclosing production -- it still owns the recovery, and its own
            // report on the same start is deduplicated by `error_at` -- while
            // guaranteeing the reference's code and range even where that
            // production would otherwise stay silent (`type X = { v: number
            // }.foo;`) or use a Rust-only code and wording
            // (`Array<{ v: number }.foo>`, `[{ v: number }.foo]`).
            self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
        }
        // A `<` after a non-entity atom is deliberately *not* reported here:
        // the reference's reading depends on the enclosing production. In a
        // pure type position it reports TS 1005 on the `<` (variable
        // declaration, parameter list, type argument, tuple element, alias --
        // the token is left to the enclosing parser, which reports it in the
        // first two), but after an `as`/`satisfies` type the `<` is a
        // comparison operator of the *expression* and the reference is silent:
        // `let y = z as { v: number } < T > 1;` and its tuple/array/paren/
        // literal/template twins are all clean. Reporting from the type parser
        // would fabricate an error there, so the `<` is left unconsumed and
        // unreported.
        while self.at(TokenKind::LBracket) {
            let wrapper = completed.precede(&mut self.events);
            self.bump();
            let kind = if self.at(TokenKind::RBracket) {
                super::SyntaxKind::ArrayType
            } else {
                self.parse_type_bp(0);
                super::SyntaxKind::IndexedAccessType
            };
            if self.at(TokenKind::RBracket) {
                self.bump();
            } else {
                self.type_error("expected ']'");
            }
            completed = self.complete_node(wrapper, kind);
        }
        Some(completed)
    }

    fn type_literal_is_mapped(&self) -> bool {
        let mut offset = 1;
        if matches!(
            self.nth_kind(offset),
            Some(TokenKind::Plus | TokenKind::Minus)
        ) {
            offset += 1;
        }
        if self.nth_word(offset, "readonly") {
            offset += 1;
        }
        self.nth_at(offset, TokenKind::LBracket)
            && self.nth_is_name(offset + 1)
            && self.nth_word(offset + 2, "in")
    }

    fn parse_type_literal_body(&mut self) {
        let open = self.start();
        debug_assert!(self.at(TokenKind::LBrace));
        self.bump();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            if matches!(self.current().kind, TokenKind::Semi | TokenKind::Comma) {
                self.bump();
                continue;
            }
            if self.starts_strong_declaration() && self.has_line_break_before_current() {
                self.errors.push(SyntaxError::with_kind(
                    TextRange::new(open, self.start()),
                    SyntaxErrorKind::MissingBrace,
                    "expected '}' before following declaration",
                ));
                return;
            }
            if !self.at_type_member_start() {
                // Type-member junk takes the same shapes as an interface body
                // (probe `type T = { x {} };` reports TS 1131 at `x`, the
                // literal ends before it and the remainder is re-parsed as
                // statements).
                if self.recover_type_member_junk() {
                    self.type_literal_abandoned = true;
                    return;
                }
                continue;
            }
            self.parse_type_literal_member();
            if self.type_literal_abandoned {
                // DevEco abandons the whole literal on a `[` member key
                // followed by neither `]` nor `in` (baseline
                // `type-mapped-missing-in`): the closer and the
                // missing-brace report are left to the enclosing statement
                // list, which re-parses the remainder as statements.
                return;
            }
        }
        if self.at(TokenKind::RBrace) {
            self.bump();
        } else {
            self.errors.push(SyntaxError::with_kind(
                TextRange::new(open, self.start()),
                SyntaxErrorKind::MissingBrace,
                "expected '}' after type literal",
            ));
        }
    }

    fn parse_type_literal_member(&mut self) {
        let member = self.start_node();
        // Deliberately narrower than the shared member-head lookahead
        // a type
        // literal peels `readonly` before anything but the member
        // continuations `:`/`?`/`(`, so `type T = { readonly<T>(x: T): void }`
        // is the call signature whose leading `readonly` was consumed, while
        // `{ readonly: number }`, `{ readonly?: T }` and `{ readonly(): void }`
        // name the member `readonly`. Replacing this gate with the shared table
        // would change those shapes' CST, so the analysis reader reconstructs
        // this decision from the tokens the parser kept rather than sharing it.
        if self.word("readonly")
            && !matches!(
                self.nth_kind(1),
                Some(TokenKind::Colon | TokenKind::Question | TokenKind::LParen)
            )
        {
            self.bump();
        }

        let kind = if self.at(TokenKind::LBracket) && self.type_member_is_index_signature() {
            self.parse_type_index_signature();
            super::SyntaxKind::TypeIndexSignature
        } else if self.at(TokenKind::LBracket) {
            // A `[` member key without an index-signature `:`: DevEco parses
            // a bare key type and expects `]` (oracle probe
            // `type T = { [K ]; };` is silent). A key followed by neither
            // `]` nor a mapped-type `in` reports TS 1005 "']' expected." on
            // the offending token and abandons the whole literal (baseline
            // `type-mapped-missing-in`); the enclosing statement list
            // re-parses the remainder as statements. A balanced `]` ends
            // the member silently at a separator or continues as a computed
            // member name (`readonly [Symbol.iterator](): Iterator<T>`,
            // `['value']?: T`).
            self.bump();
            if self.parse_type_bp(0).is_none() {
                self.type_error("expected type literal member key");
            }
            if self.at(TokenKind::RBracket) {
                self.bump();
                if matches!(
                    self.current().kind,
                    TokenKind::Semi | TokenKind::Comma | TokenKind::RBrace | TokenKind::Eof
                ) {
                    super::SyntaxKind::TypeIndexSignature
                } else {
                    if self.at(TokenKind::Question) {
                        self.bump();
                    }
                    if matches!(self.current().kind, TokenKind::Lt | TokenKind::LParen) {
                        self.parse_type_callable_signature();
                        super::SyntaxKind::TypeMethodSignature
                    } else if self.at(TokenKind::Colon) {
                        self.parse_type_annotation();
                        super::SyntaxKind::TypePropertySignature
                    } else {
                        self.type_error("expected ':' in property signature");
                        super::SyntaxKind::TypePropertySignature
                    }
                }
            } else {
                self.error_current(SyntaxErrorKind::LexTokenExpected, "']' expected.");
                self.type_literal_abandoned = true;
                super::SyntaxKind::Error
            }
        } else if matches!(self.current_text(), "get" | "set")
            && !matches!(
                self.nth_kind(1),
                Some(TokenKind::Colon | TokenKind::Question)
            )
        {
            let setter = self.word("set");
            self.bump();
            if !self.parse_type_member_name() {
                self.type_error("expected accessor name");
            }
            let parameters = if self.at(TokenKind::LParen) {
                let open = self.start();
                let count = self.parse_function_type_parameters();
                (count, TextRange::new(open, self.previous_end()))
            } else {
                self.type_error("expected accessor parameter list");
                (0, TextRange::empty(self.start()))
            };
            let (parameter_count, parameter_range) = parameters;
            if setter && parameter_count != 1 {
                self.errors.push(SyntaxError::with_kind(
                    parameter_range,
                    SyntaxErrorKind::UnexpectedToken,
                    "a 'set' accessor must have exactly one parameter",
                ));
            } else if !setter && parameter_count > 0 {
                self.errors.push(SyntaxError::with_kind(
                    parameter_range,
                    SyntaxErrorKind::UnexpectedToken,
                    "a 'get' accessor cannot have parameters",
                ));
            }
            if !setter {
                if self.at(TokenKind::Colon) {
                    self.parse_type_annotation();
                } else {
                    self.type_error("expected getter return type");
                }
            }
            super::SyntaxKind::TypeAccessorSignature
        } else if self.word("new")
            && matches!(self.nth_kind(1), Some(TokenKind::Lt | TokenKind::LParen))
        {
            self.bump();
            self.parse_type_callable_signature();
            super::SyntaxKind::TypeConstructSignature
        } else if matches!(self.current().kind, TokenKind::Lt | TokenKind::LParen) {
            self.parse_type_callable_signature();
            super::SyntaxKind::TypeCallSignature
        } else if self.at_type_member_name() {
            self.parse_type_member_name();
            if self.at(TokenKind::Question) {
                self.bump();
            }
            if matches!(self.current().kind, TokenKind::Lt | TokenKind::LParen) {
                self.parse_type_callable_signature();
                super::SyntaxKind::TypeMethodSignature
            } else {
                if self.at(TokenKind::Colon) {
                    self.parse_type_annotation();
                } else {
                    self.type_error("expected ':' in property signature");
                }
                super::SyntaxKind::TypePropertySignature
            }
        } else {
            self.type_error("expected type member");
            if !matches!(
                self.current().kind,
                TokenKind::Semi | TokenKind::Comma | TokenKind::RBrace | TokenKind::Eof
            ) {
                self.bump();
            }
            super::SyntaxKind::Error
        };
        self.complete_node(member, kind);
    }

    fn parse_type_callable_signature(&mut self) {
        if self.at(TokenKind::Lt) {
            self.parse_declaration_type_parameters();
        }
        if self.at(TokenKind::LParen) {
            self.parse_function_type_parameters();
        } else {
            self.type_error("expected parameter list in callable signature");
        }
        if self.at(TokenKind::Colon) {
            self.parse_return_type_annotation();
        } else {
            self.type_error("expected return type in callable signature");
        }
    }

    fn parse_type_index_signature(&mut self) {
        debug_assert!(self.at(TokenKind::LBracket));
        self.bump();
        if self.at_name() {
            self.bump();
        } else {
            self.type_error("expected index parameter name");
        }
        if self.at(TokenKind::Colon) {
            self.parse_type_annotation();
        } else {
            self.type_error("expected ':' after index parameter");
        }
        if self.at(TokenKind::RBracket) {
            self.bump();
        } else {
            self.type_error("expected ']' after index parameter");
        }
        if self.at(TokenKind::Colon) {
            self.parse_type_annotation();
        } else {
            self.type_error("expected index signature value type");
        }
    }

    fn type_member_is_index_signature(&self) -> bool {
        self.at(TokenKind::LBracket) && self.nth_is_name(1) && self.nth_at(2, TokenKind::Colon)
    }

    fn parse_type_member_name(&mut self) -> bool {
        if matches!(
            self.current().kind,
            TokenKind::Ident | TokenKind::PrivateIdent | TokenKind::String | TokenKind::Number
        ) {
            self.bump();
            true
        } else if self.at(TokenKind::LBracket) {
            self.skip_balanced(
                TokenKind::LBracket,
                TokenKind::RBracket,
                SyntaxErrorKind::UnexpectedToken,
            )
        } else {
            false
        }
    }

    fn at_type_member_name(&self) -> bool {
        self.at_name()
            || matches!(
                self.current().kind,
                TokenKind::String | TokenKind::Number | TokenKind::LBracket
            )
    }

    fn parse_mapped_type_body(&mut self) {
        let open = self.start();
        debug_assert!(self.at(TokenKind::LBrace));
        self.bump();
        if matches!(self.current().kind, TokenKind::Plus | TokenKind::Minus) {
            self.bump();
        }
        if self.word("readonly") {
            self.bump();
        }

        let parameter = self.start_node();
        if self.at(TokenKind::LBracket) {
            self.bump();
        } else {
            self.type_error("expected '[' in mapped type");
        }
        if self.at_name() {
            self.bump();
        } else {
            self.type_error("expected mapped type parameter name");
        }
        if self.word("in") {
            self.bump();
        } else {
            self.type_error("expected 'in' in mapped type");
        }
        if self.parse_type_bp(0).is_none() {
            self.type_error("expected mapped type key constraint");
        }
        if self.word("as") {
            self.bump();
            if self.parse_type_bp(0).is_none() {
                self.type_error("expected mapped type remapped key");
            }
        }
        if self.at(TokenKind::RBracket) {
            self.bump();
        } else {
            self.type_error("expected ']' in mapped type");
        }
        self.complete_node(parameter, super::SyntaxKind::MappedTypeParameter);

        if matches!(self.current().kind, TokenKind::Plus | TokenKind::Minus) {
            self.bump();
        }
        if self.at(TokenKind::Question) {
            self.bump();
        }
        if self.at(TokenKind::Colon) {
            self.bump();
            let value = self.start_node();
            if self.parse_type_bp(0).is_none() {
                self.type_error("expected mapped property type");
            }
            self.complete_node(value, super::SyntaxKind::MappedTypeValue);
        } else {
            self.type_error("expected ':' in mapped type");
        }
        if matches!(self.current().kind, TokenKind::Semi | TokenKind::Comma) {
            self.bump();
        }
        if self.at(TokenKind::RBrace) {
            self.bump();
        } else {
            self.errors.push(SyntaxError::with_kind(
                TextRange::new(open, self.start()),
                SyntaxErrorKind::MissingBrace,
                "expected '}' after mapped type",
            ));
        }
    }

    pub(super) fn parse_type_arguments(&mut self) {
        debug_assert!(self.at(TokenKind::Lt));
        self.bump();
        while !self.at(TokenKind::Eof) {
            if self.take_type_close() {
                return;
            }
            if self.parse_type_bp(0).is_none() {
                self.type_error("expected type argument");
                break;
            }
            if self.take_type_close() {
                return;
            }
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            break;
        }
        self.type_error("expected '>'");
    }

    pub(super) fn take_type_close(&mut self) -> bool {
        if self.type_closers > 0 {
            self.type_closers -= 1;
            return true;
        }
        match self.current().kind {
            TokenKind::Gt => {
                self.bump();
                true
            }
            TokenKind::GtGt => {
                self.bump();
                self.type_closers = 1;
                true
            }
            TokenKind::GtGtGt => {
                self.bump();
                self.type_closers = 2;
                true
            }
            _ => false,
        }
    }

    fn parse_function_type_parameters(&mut self) -> usize {
        debug_assert!(self.at(TokenKind::LParen));
        self.bump();
        let mut parameters = 0usize;
        while !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Ellipsis) {
                self.bump();
            }
            if self.at_name() {
                self.bump();
                parameters += 1;
            } else {
                self.type_error("expected function type parameter");
                break;
            }
            if self.at(TokenKind::Question) {
                self.bump();
            }
            if self.at(TokenKind::Colon) {
                self.parse_type_annotation();
            } else {
                self.type_error("expected ':' in function type parameter");
            }
            if self.at(TokenKind::Comma) {
                self.bump();
            } else {
                break;
            }
        }
        if self.at(TokenKind::RParen) {
            self.bump();
        } else {
            self.type_error("expected ')' in function type");
        }
        parameters
    }

    pub(super) fn at_type_recovery_boundary(&self) -> bool {
        matches!(
            self.current().kind,
            TokenKind::Semi
                | TokenKind::Comma
                | TokenKind::RParen
                | TokenKind::RBrace
                | TokenKind::Arrow
                | TokenKind::Eof
        ) || self.starts_declaration() && self.has_line_break_before_current()
    }

    fn parenthesized_type_is_function(&self) -> bool {
        if !matches!(
            self.nth_kind(1),
            Some(TokenKind::Ident | TokenKind::Ellipsis | TokenKind::RParen)
        ) {
            return false;
        }
        let mut depth = 0usize;
        let mut index = self.cursor;
        let mut saw_parameter_colon = false;
        let mut saw_question = false;
        while let Some(token) = self.tokens.get(index) {
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        // A parameter-list-shaped paren group — a type
                        // annotation after a name at depth 1 — starts a
                        // function type even when the `=>` is missing;
                        // DevEco reports the missing arrow on the return
                        // type instead (baseline
                        // `type-function-missing-arrow`).
                        if saw_parameter_colon {
                            return true;
                        }
                        return self
                            .tokens
                            .get(index + 1)
                            .is_some_and(|next| next.kind == TokenKind::Arrow);
                    }
                }
                // A conditional type puts its `?` before its first `:` at
                // this depth, so any depth-1 `?` ahead of a `:` means that
                // colon is the branch separator (`(A extends B ? C : D)`),
                // not a parameter annotation. A group whose only colons
                // follow `?` markers falls back to the arrow check below,
                // which still resolves optional parameters
                // (`(value?: string) => void`).
                TokenKind::Question if depth == 1 => {
                    saw_question = true;
                }
                TokenKind::Colon if depth == 1 && !saw_question => {
                    saw_parameter_colon = true;
                }
                TokenKind::Eof => return false,
                _ => {}
            }
            index += 1;
        }
        false
    }

    /// Parse a `<T, U extends V = W>` type parameter list, returning the
    /// declared names with their name spans (gap plan §7 item 3: the binder
    /// and outline need the names; constraints/defaults stay CST-only).
    pub(super) fn parse_declaration_type_parameters(&mut self) -> Vec<TypeParameter> {
        let list = self.start_node();
        let start = self.start();
        debug_assert!(self.at(TokenKind::Lt));
        self.bump();
        let mut type_parameters = Vec::new();

        while !self.at(TokenKind::Eof) {
            if self.take_type_close() {
                self.complete_node(list, super::SyntaxKind::TypeParameterList);
                return type_parameters;
            }
            if self.at(TokenKind::LParen) {
                self.errors.push(SyntaxError::with_kind(
                    TextRange::new(start, self.start()),
                    SyntaxErrorKind::UnexpectedToken,
                    "expected '>' before parameter list",
                ));
                let error = self.start_node();
                self.complete_node(error, super::SyntaxKind::Error);
                self.complete_node(list, super::SyntaxKind::TypeParameterList);
                return type_parameters;
            }

            let parameter = self.start_node();
            if self.at_name() {
                let name = self.current_text().to_string();
                let name_range = self.current().range;
                self.bump();
                type_parameters.push(TypeParameter { name, name_range });
            } else {
                self.type_error("expected type parameter name");
                self.complete_node(parameter, super::SyntaxKind::TypeParameter);
                break;
            }
            if self.word("extends") {
                self.bump();
                if self.parse_type_bp(0).is_none() {
                    self.type_error("expected type parameter constraint");
                }
            }
            if self.at(TokenKind::Eq) {
                self.bump();
                if self.parse_type_bp(0).is_none() {
                    self.type_error("expected default type");
                }
            }
            self.complete_node(parameter, super::SyntaxKind::TypeParameter);

            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            if self.take_type_close() {
                self.complete_node(list, super::SyntaxKind::TypeParameterList);
                return type_parameters;
            }
            self.type_error("expected ',' or '>' after type parameter");
            if !self.at(TokenKind::Eof) {
                self.bump();
            }
        }
        self.errors.push(SyntaxError::with_kind(
            TextRange::new(start, self.start()),
            SyntaxErrorKind::UnexpectedEof,
            "missing closing '>' for type parameters",
        ));
        self.complete_node(list, super::SyntaxKind::TypeParameterList);
        type_parameters
    }
}
