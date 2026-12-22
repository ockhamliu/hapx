//! Expression parsing: the Pratt expression core, prefix/postfix
//! chains, call arguments, arrow and template expressions, and the
//! initializer candidacy lookahead.

use super::*;

/// The binding power both of a conditional's branches are read at.
///
/// The reference reads each branch with `parseAssignmentExpressionOrHigher`
/// (`parseConditionalExpressionRest`), so the assignment level is their floor:
/// `=` (`2`), the right-associative conditional spine (`3`) and the arrow forms
/// stay inside a branch, while a `,` (`1`) ends it — the comma of
/// `c ? y, z : b` must **not** be folded into a `SequenceExpression`, which the
/// reference answers with TS 1005 "':' expected." on the comma (;
///  already read the false branch at this power). The
/// parenthesized form `c ? (y, z) : b` is a `SequenceExpression` inside its own
/// group and is unaffected, because the group re-enters at power `0`.
const CONDITIONAL_BRANCH_BP: u8 = 2;

/// Which arguments of a call are direct UI callbacks in the current
/// ArkUI rendering context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArkUiArgumentContext {
    None,
    /// `ForEach`/`LazyForEach`: every argument after the data source.
    SkipFirst,
    /// `Repeat(...).each(...)` / `.template(...)`: every argument.
    All,
}

impl State<'_> {
    /// Parse one expression, one budget unit deeper.
    ///
    /// Every recursive expression form (parenthesised groups, array and
    /// object literals, call arguments, arrows, templates, ternary and
    /// binary right-hand sides) re-enters here, so the budget bounds
    /// expression nesting as well as statement nesting. An over-budget
    /// position yields the recovery's `Error` node as this production's
    /// result, so callers do not add a second report on the skipped tokens.
    pub(super) fn parse_expression_bp(&mut self, minimum_bp: u8) -> Option<CompletedMarker> {
        self.parse_expression_bp_with(minimum_bp, true)
    }

    /// [`Self::parse_expression_bp`] with the leading parenthesized group's
    /// return-type annotation reading switched off.
    ///
    /// This is the reference's `allowReturnTypeInArrowFunction: false`
    /// reading, which
    /// [`Self::parse_conditional_true_branch`] falls back to when the
    /// annotated reading would steal a conditional's own `:`. Every other
    /// expression position — including constructions nested inside the branch,
    /// which re-enter through [`Self::parse_expression_bp`] — keeps the
    /// default `true`, so only that branch's own leading group is affected.
    fn parse_expression_bp_with(
        &mut self,
        minimum_bp: u8,
        allow_return_type_annotation: bool,
    ) -> Option<CompletedMarker> {
        if let Err(error) = self.enter_production() {
            return Some(error);
        }
        let expression = self.parse_expression_bp_body(minimum_bp, allow_return_type_annotation);
        self.leave_production();
        expression
    }

    fn parse_expression_bp_body(
        &mut self,
        minimum_bp: u8,
        allow_return_type_annotation: bool,
    ) -> Option<CompletedMarker> {
        // The prefix expression's first token and start offset: the bare arrow
        // form (`item => item + 1`) takes its single parameter from exactly
        // that token.
        let prefix_cursor = self.cursor;
        let prefix_start = self.start();
        let mut left = self.parse_prefix_expression(allow_return_type_annotation)?;
        let mut bare_parameter = self.bare_arrow_parameter(prefix_cursor);
        let mut first_iteration = true;
        // Cleared for exactly one iteration after an `as`/`satisfies`
        // assertion completes: the reference reads the assertion at its binary
        // level (`parseBinaryExpressionRest`) and re-enters that loop — not the
        // postfix/member chain below it — so a `.`, `(` or `<…>` group that
        // follows the asserted *type* belongs to the enclosing production
        // (see the `as` arm below).
        let mut postfix_allowed = true;
        loop {
            if !first_iteration {
                // Only a directly-following `=>` reads the prefix as a
                // parameter; once the expression grew (postfix chain, infix
                // operator, assertion) the left side is no longer a binding.
                bare_parameter = None;
            }
            first_iteration = false;
            if postfix_allowed && let Some(postfix) = self.parse_postfix_expression(left) {
                left = postfix;
                continue;
            }
            postfix_allowed = true;
            if matches!(self.current_text(), "as" | "satisfies") && minimum_bp <= 11 {
                if self.config.language_mode == super::LanguageMode::JavaScript
                    || self.word("satisfies")
                        && self.config.language_mode == super::LanguageMode::ArkTs
                {
                    self.error_current(
                        SyntaxErrorKind::UnexpectedToken,
                        "type assertion operator is not available in this language mode",
                    );
                }
                let kind = if self.word("as") {
                    super::SyntaxKind::TypeAssertionExpression
                } else {
                    super::SyntaxKind::SatisfiesExpression
                };
                let marker = left.precede(&mut self.events);
                self.bump();
                if self.at_type_recovery_boundary() || self.parse_type_bp(0).is_none() {
                    self.type_error("expected type after assertion operator");
                }
                left = self.complete_node(marker, kind);
                // The assertion is complete as a binary-level operand: the
                // next iteration must not read a postfix/member chain on it.
                // The reference stops the expression after the asserted type,
                // so `let y = z as A<T>.foo;` leaves the `.foo` to the
                // declarator list (TS 1005 on the `.`) and
                // `let y = z as import("./a")<T><U>;` reads the second `<` as
                // the expression's comparison operator (TS 1109 on the `;`).
                // Parenthesised assertions are unaffected: `(z as A).foo` and
                // `(z as A)<T>` were read inside the group, before this loop
                // sees the postfix.
                postfix_allowed = false;
                continue;
            }
            if self.at(TokenKind::Arrow) && minimum_bp <= 2 {
                let marker = left.precede(&mut self.events);
                let signature = bare_parameter.take();
                self.push_nested_body_frame();
                self.bump();
                let body_start = self.start();
                let block = self.parse_arrow_body();
                let body_end = self.previous_end().max(body_start);
                let nested = self.pop_nested_body_frame();
                left = self.complete_node(marker, super::SyntaxKind::ArrowFunctionExpression);
                if let Some(parameter) = signature {
                    // The unparenthesized single-parameter arrow: the binder
                    // gets the parameter the CST keeps as an expression.
                    let range = TextRange::new(prefix_start, body_end.max(prefix_start));
                    let body_range = block
                        .as_ref()
                        .and_then(|block| block.body_range)
                        .unwrap_or(range);
                    let members = block.into_iter().chain(nested).collect();
                    let item = Self::nested_body_item(
                        ItemKind::ArrowFunction,
                        range,
                        body_range,
                        Some(FunctionSignature {
                            parameters_range: parameter.range,
                            parameters: vec![parameter],
                            accessor: None,
                            type_parameters: Vec::new(),
                        }),
                        members,
                    );
                    self.push_nested_body(item);
                }
                continue;
            }
            if self.at(TokenKind::Question) && minimum_bp <= 3 {
                let marker = left.precede(&mut self.events);
                self.bump();
                self.parse_conditional_true_branch();
                // The reference reads the false branch as an
                // `AssignmentExpression`, so the arrow/assignment level binds
                // inside it: `c ? b : y => z` is `c ? b : (y => z)`, not
                // `(c? b: y) => z`. The conditional's own left
                // binding power stays `3` — the nested conditional is read by
                // this same loop at `2 <= 3`, which keeps
                // `a ? b : c ? d : e` right-associative — and a comma (`1`)
                // still ends the branch, as it does in the reference. Both
                // branches share [`CONDITIONAL_BRANCH_BP`] so the comma rule
                // cannot drift between them.
                if self.parse_expression_bp(CONDITIONAL_BRANCH_BP).is_none() {
                    self.expected_expression();
                }
                left = self.complete_node(marker, super::SyntaxKind::ConditionalExpression);
                continue;
            }
            let Some((left_bp, right_bp, kind)) = self.infix_binding_power() else {
                break;
            };
            if left_bp < minimum_bp {
                break;
            }
            let marker = left.precede(&mut self.events);
            self.bump();
            if self.parse_expression_bp(right_bp).is_none() {
                self.expected_expression();
            }
            left = self.complete_node(marker, kind);
        }
        Some(left)
    }

    /// Parse a conditional expression's true branch and consume the `:` that
    /// closes it.
    ///
    /// The branch may start with a parenthesized parameter list that owns a
    /// return-type annotation (`(a): T => b`), but only while the conditional
    /// can still close with its own `:` afterwards: in `c ? (a): T => b : d`
    /// the trailing `: d` belongs to the conditional, while in
    /// `c ? (a) : x => y` the annotated-arrow reading would steal the
    /// conditional's `:` and the reference reads `(a)` as an ordinary group
    /// instead (`c ? (a) : (x => y)`). The branch is therefore parsed
    /// speculatively with the annotation allowed, and rolled back to the
    /// reference's `allowReturnTypeInArrowFunction: false` reading — the
    /// group's arrow evidence must then be its own directly following `=>` —
    /// whenever that reading consumed the colon or introduced a diagnostic
    ///
    /// The decision is memoized per branch position (see
    /// [`State::conditional_true_branch_annotated`]): it follows from the token
    /// stream alone, and without the memo the fallback re-parse would re-decide
    /// every nested conditional it walks, doubling the work per nesting level.
    ///
    /// The branch itself is read at the reference's **assignment** level
    /// ([`Self::read_conditional_true_branch`]'s `CONDITIONAL_BRANCH_BP`), not
    /// at the expression level: `parseAssignmentExpressionOrHigher` is what
    /// `parseConditionalExpressionRest` uses for the true branch, so a comma
    /// ends the branch exactly as it ends the false branch — it must not be
    /// consumed as a `SequenceExpression` (, see
    /// `CONDITIONAL_BRANCH_BP`).
    fn parse_conditional_true_branch(&mut self) {
        let key = (self.cursor, self.type_closers);
        if let Some(&annotated) = self.conditional_true_branch_annotated.get(&key) {
            self.read_conditional_true_branch(annotated);
            return;
        }
        // The speculative read must not leak the arrow bodies it completes
        // into the enclosing frame: `Snapshot` covers events, diagnostics and
        // the recovery flags but not `nested_bodies`, so the one-shot frame
        // below is their rollback — the same guard
        // [`Self::parenthesized_expression_is_arrow`] uses for its own
        // speculative parameter read. A kept read hands its bodies back to the
        // enclosing frame, so a genuine annotated arrow still opens its scope.
        self.push_nested_body_frame();
        let snapshot = self.snapshot();
        let errors = self.errors.len();
        let annotated = self.parse_expression_bp(CONDITIONAL_BRANCH_BP).is_some()
            && self.cursor > key.0
            && self.errors.len() == errors
            && self.at(TokenKind::Colon);
        let speculative = self.pop_nested_body_frame();
        self.conditional_true_branch_annotated
            .insert(key, annotated);
        if annotated {
            // The speculative parse is already the branch's parse.
            for item in speculative {
                self.push_nested_body(item);
            }
            self.bump();
            return;
        }
        self.restore(snapshot);
        self.read_conditional_true_branch(false);
    }

    /// Read a conditional's true branch with the decided annotation reading and
    /// consume the `:` that closes the conditional.
    fn read_conditional_true_branch(&mut self, annotated: bool) {
        let parsed = if annotated {
            self.parse_expression_bp(CONDITIONAL_BRANCH_BP)
        } else {
            self.parse_expression_bp_with(CONDITIONAL_BRANCH_BP, false)
        };
        if parsed.is_none() {
            self.expected_expression();
        }
        if self.at(TokenKind::Colon) {
            self.bump();
        } else {
            // TS 1005 "':' expected." anchored on the current token.
            self.error_current(SyntaxErrorKind::LexTokenExpected, "':' expected.");
        }
    }

    fn parse_prefix_expression(
        &mut self,
        allow_return_type_annotation: bool,
    ) -> Option<CompletedMarker> {
        if self.word("async")
            && self.nth_at(1, TokenKind::LParen)
            && !self.has_line_break_before(1)
            && self.expression_tail_contains_arrow(1)
        {
            return Some(self.parse_typed_arrow_expression(false, true));
        }
        if self.at(TokenKind::LParen)
            && self.parenthesized_expression_is_arrow(allow_return_type_annotation)
        {
            return Some(self.parse_typed_arrow_expression(false, false));
        }
        if self.at(TokenKind::Lt) && self.generic_expression_is_arrow() {
            return Some(self.parse_typed_arrow_expression(true, false));
        }
        if self.word("function") {
            // `function name?(params) { ... }` in expression position: the
            // declaration grammar's shape, parsed as an expression so its body
            // opens a lexical scope (N1 follow-up).
            return Some(self.parse_function_expression());
        }
        // A dynamic `import('…')` is an **expression**, not a declaration
        // clause: record it for the import resolver's consumers, then fall
        // through to the ordinary identifier + call parse below, which already
        // builds the right CST. Recording never changes the tree, so the type
        // position's `ImportType`, the namespace corpus and the recovery
        // behavior all stay byte-identical.
        if self.word("import") && self.nth_at(1, TokenKind::LParen) {
            self.record_dynamic_import();
        }
        if self.word("class") {
            // `class name? <header> { members }` in expression position: the
            // declaration grammar's header and body shape (see
            // [`State::parse_class_expression`]).
            return Some(self.parse_class_expression());
        }
        if self.at(TokenKind::Lt) {
            // Legacy angle-bracket type assertion `<Type>expr` (positive
            // corpus `expr-angle-assertion`). `>`-closers reuse the type
            // close helper so nested generic arguments lexed as `>>`
            // terminate the assertion correctly.
            let marker = self.start_node();
            self.bump();
            if self.parse_type_bp(0).is_none() {
                self.type_error("expected type in angle assertion");
            }
            if !self.take_type_close() {
                self.type_error("expected '>' in angle assertion");
            }
            if self.parse_expression_bp(16).is_none() {
                self.expected_expression();
            }
            return Some(self.complete_node(marker, super::SyntaxKind::TypeAssertionExpression));
        }
        if self.word("new") {
            return Some(self.parse_new_expression());
        }
        if self.word("yield") {
            // `yield` is a prefix expression whose operand is
            // assignment-level (a comma binds looser, TS YieldExpression);
            // a bare `yield` before a line break / terminator stays
            // operand-free (positive corpus `function* values() { yield 1; }`).
            let marker = self.start_node();
            self.bump();
            if self.at(TokenKind::Star) {
                self.bump();
            }
            if !self.at_expression_terminator()
                && !self.has_line_break_before_current()
                && self.parse_expression_bp(2).is_none()
            {
                self.expected_expression();
            }
            return Some(self.complete_node(marker, super::SyntaxKind::YieldExpression));
        }
        if matches!(
            self.current().kind,
            TokenKind::Exclamation
                | TokenKind::Tilde
                | TokenKind::Plus
                | TokenKind::Minus
                // Prefix `++`/`--` share the unary node: the typed AST keeps
                // the operator token, and the positive corpus pins
                // `let total = ++base * 2` as error-free.
                | TokenKind::PlusPlus
                | TokenKind::MinusMinus
        ) || matches!(self.current_text(), "delete" | "void" | "typeof" | "await")
        {
            let marker = self.start_node();
            self.bump();
            if self.parse_expression_bp(16).is_none() {
                self.expected_expression();
            }
            return Some(self.complete_node(marker, super::SyntaxKind::PrefixUnaryExpression));
        }
        let marker = self.start_node();
        let kind = match self.current().kind {
            TokenKind::Ident | TokenKind::PrivateIdent => super::SyntaxKind::IdentifierExpression,
            TokenKind::Number
            | TokenKind::BigInt
            | TokenKind::String
            | TokenKind::Regex
            | TokenKind::Template => super::SyntaxKind::LiteralExpression,
            TokenKind::TemplateHead => return Some(self.parse_template_expression(marker)),
            TokenKind::LParen => {
                self.bump();
                // An empty parenthesized group is a missing expression:
                // DevEco reports TS 1109 anchored on the closing paren
                // (baseline `expr-new-missing-target`, gap plan §7 item 1).
                if self.at(TokenKind::RParen) {
                    self.expected_expression();
                }
                self.parse_expression_bp(0);
                if self.at(TokenKind::RParen) {
                    self.bump();
                } else {
                    self.error_current(SyntaxErrorKind::LexTokenExpected, "')' expected.");
                }
                return Some(
                    self.complete_node(marker, super::SyntaxKind::ParenthesizedExpression),
                );
            }
            TokenKind::LBracket => {
                self.bump();
                // `list_ended` marks a recovery stop the loop already
                // reported, so the trailing `]` expectation is only checked
                // at end of file (oracle probe `[1, 2`).
                let mut list_ended = false;
                while !self.at(TokenKind::RBracket) && !self.at(TokenKind::Eof) {
                    if self.starts_strong_declaration() && self.has_line_break_before_current() {
                        // DevEco anchors the missing element separator on the
                        // boundary token and leaves it for the enclosing list
                        // (oracle probe `[1, 2\nconst after = 3;`).
                        self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
                        list_ended = true;
                        break;
                    }
                    if self.at(TokenKind::Comma) {
                        self.bump();
                        continue;
                    }
                    if self.at(TokenKind::Ellipsis) {
                        let spread = self.start_node();
                        self.bump();
                        if self.parse_expression_bp(2).is_none() {
                            self.bump();
                        }
                        self.complete_node(spread, super::SyntaxKind::SpreadElement);
                    } else if self.parse_expression_bp(2).is_none() {
                        // An element position that cannot start an element:
                        // TS 1137, then the list stops so the following
                        // statement stays a sibling (oracle probe
                        // `[1, 2, ;`).
                        self.error_current(
                            SyntaxErrorKind::ExpressionOrCommaExpected,
                            "Expression or comma expected.",
                        );
                        list_ended = true;
                        break;
                    }
                    if self.at(TokenKind::Comma) {
                        self.bump();
                        continue;
                    }
                    if self.at(TokenKind::RBracket) || self.at(TokenKind::Eof) {
                        break;
                    }
                    // Separator position: a `;` is reported and consumed as
                    // the list's delimiter (baseline `expr-unclosed-array`),
                    // and a token that can start an element gets the separator
                    // report before re-parsing as the next element (DevEco
                    // cascade `[1 2 3;`). Junk that cannot start an element
                    // (member-level index signatures like
                    // `readonly [key: string]`) keeps the previous silent
                    // skip so the trailing tokens stay diagnostic-free.
                    if self.at(TokenKind::Semi) {
                        self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
                        self.bump();
                        list_ended = true;
                        break;
                    }
                    if self.starts_strong_declaration() && self.has_line_break_before_current() {
                        self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
                        list_ended = true;
                        break;
                    }
                    if self.separator_junk_starts_element() {
                        self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
                        continue;
                    }
                    self.bump();
                }
                if self.at(TokenKind::RBracket) {
                    self.bump();
                } else if !list_ended && self.at(TokenKind::Eof) {
                    // TS 1005 anchored zero-width at end of file
                    // (oracle probe `[1, 2`).
                    self.error_current(SyntaxErrorKind::LexTokenExpected, "']' expected.");
                }
                return Some(self.complete_node(marker, super::SyntaxKind::ArrayExpression));
            }
            TokenKind::LBrace => {
                let start = self.start();
                // The literal's own frame: its **named methods** collect here
                // and become one [`ItemKind::ObjectLiteral`] container for the
                // declarator that holds the literal. Every other attached body
                // the literal contains (an arrow or function-expression
                // property value, a class expression) is handed back to the
                // enclosing frame, so its scope still hangs off the enclosing
                // item exactly as before. A **nested literal** — a property
                // value's own `{ … }` — is not a declaration of *this* literal
                // and is dropped: the value's members are reached through a
                // property this layer does not model, so recording them would
                // make `f.make` name a method of `f.a`.
                self.push_nested_body_frame();
                self.parse_object_literal_body();
                let collected = self.pop_nested_body_frame();
                let mut methods = Vec::new();
                for item in collected {
                    if is_object_literal_method(&item) {
                        methods.push(item);
                    } else if item.kind != ItemKind::ObjectLiteral {
                        self.push_nested_body(item);
                    }
                }
                let end = self.previous_end().max(start);
                let completed = self.complete_node(marker, super::SyntaxKind::ObjectExpression);
                if !methods.is_empty() {
                    self.push_nested_body(Item::object_literal(
                        TextRange::new(start, end),
                        methods,
                    ));
                }
                return Some(completed);
            }
            TokenKind::Ellipsis => {
                // `...` is only valid in call arguments, array/object
                // literals, and parameter or binding lists, whose parsers
                // consume the token themselves. In every other expression
                // position DevEco reports "Expression expected." (TS 1109)
                // anchored on the `...` token (§7.8 probes: initializers,
                // assignment RHS, `return` and conditional operands).
                // Recovery consumes the token and parses the operand so the
                // containing declaration or statement stays intact.
                self.error_current(SyntaxErrorKind::ExpressionExpected, "Expression expected.");
                self.bump();
                // Assignment-level binding power (comma binds lower), so a
                // following declarator stays with its own list. A missing
                // operand stays the single local 1109 report instead of
                // stacking a second "expected expression" on the terminator.
                self.parse_expression_bp(2);
                return Some(self.complete_node(marker, super::SyntaxKind::Error));
            }
            _ => {
                self.abandon_node(marker);
                return None;
            }
        };
        self.bump();
        Some(self.complete_node(marker, kind))
    }

    /// Record the expression-position `import(…)` at the current token,
    /// **without changing the tree**.
    ///
    /// The call is read from the token run, not by parsing: the ordinary
    /// identifier + call parse already builds the right CST
    /// (`CallExpression(IdentifierExpression("import"), args)`), and leaving it
    /// untouched is what keeps every existing parse observation byte-identical
    /// — the type position's `ImportType`, the namespace corpus, and the
    /// recovery behavior of
    /// `statement_syntax::dynamic_import_is_not_a_module_recovery_boundary`.
    ///
    /// The record is exactly the question the resolver's consumers ask: the
    /// whole `import(…)` span, plus the single string-literal argument when
    /// there is exactly one. Every other argument shape — a template, a
    /// variable, a call, a second argument, an empty list — is recorded with
    /// `specifier: None`, so a consumer fails closed instead of guessing a
    /// target. The [`DynamicImport`] carries the raw literal text (quotes
    /// removed by the parser outline's one stripping rule) and the literal
    /// token's own span.
    pub(super) fn record_dynamic_import(&mut self) {
        if !(self.word("import") && self.nth_at(1, TokenKind::LParen)) {
            return;
        }
        let start = self.current().range.start();
        let open = self.cursor + 1;
        let mut depth = 0usize;
        let mut close = None;
        let mut index = open;
        while let Some(token) = self.tokens.get(index) {
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        close = Some(index);
                        break;
                    }
                }
                TokenKind::Eof => break,
                _ => {}
            }
            index += 1;
        }
        let end = close
            .and_then(|close| self.tokens.get(close))
            .map_or_else(|| self.current().range.end(), |token| token.range.end());
        let range = TextRange::new(start, end);
        // Deduplicate by span: a speculative branch may have recorded this same
        // expression before the cursor was restored.
        if self
            .dynamic_imports
            .last()
            .is_some_and(|recorded| recorded.range == range)
        {
            return;
        }
        let specifier = close.and_then(|close| {
            let [only] = &self.tokens[open + 1..close] else {
                return None;
            };
            if only.kind != TokenKind::String {
                return None;
            }
            let text = crate::tree::strip_quotes_unconditional(
                &self.source[usize::from(only.range.start())..usize::from(only.range.end())],
            );
            Some(DynamicImportSpecifier {
                text,
                range: only.range,
            })
        });
        self.dynamic_imports
            .push(DynamicImport { range, specifier });
    }

    fn parse_typed_arrow_expression(
        &mut self,
        generic: bool,
        asynchronous: bool,
    ) -> CompletedMarker {
        let marker = self.start_node();
        let start = self.start();
        if generic {
            self.require_type_syntax();
        }
        if asynchronous {
            self.bump();
        }
        if generic {
            self.parse_arrow_type_parameters();
        }
        // The arrow's own bodies collect in their own frame while its
        // signature and body parse; see [`State::nested_bodies`].
        self.push_nested_body_frame();
        let (signature, _closed) = self.parse_parameters();
        if self.at(TokenKind::Colon) {
            self.parse_return_type_annotation();
        }
        if self.at(TokenKind::Arrow) {
            self.bump();
        } else {
            // TS 1005 "'=>' expected." anchored on the current token (DevEco
            // form for a missing arrow, oracle probe `type Handler = (value:
            // string) number;`).
            self.error_current(
                SyntaxErrorKind::LexTokenExpected,
                "\u{27}=>\u{27} expected.",
            );
        }
        let body_start = self.start();
        let block = self.parse_arrow_body();
        let body_end = self.previous_end().max(body_start);
        let nested = self.pop_nested_body_frame();
        let end = body_end.max(start);
        let completed = self.complete_node(marker, super::SyntaxKind::ArrowFunctionExpression);
        let body_range = block
            .as_ref()
            .and_then(|block| block.body_range)
            .unwrap_or_else(|| TextRange::new(start, end));
        let members = block.into_iter().chain(nested).collect();
        let item = Self::nested_body_item(
            ItemKind::ArrowFunction,
            TextRange::new(start, end),
            body_range,
            Some(signature),
            members,
        );
        self.push_nested_body(item);
        completed
    }

    fn parse_arrow_type_parameters(&mut self) {
        debug_assert!(self.at(TokenKind::Lt));
        let start = self.start();
        self.bump();
        let mut depth = 1usize;
        while !self.at(TokenKind::Eof) {
            if depth == 1 && self.at(TokenKind::LParen) {
                self.errors.push(SyntaxError::with_kind(
                    TextRange::new(start, self.start()),
                    SyntaxErrorKind::UnexpectedToken,
                    "expected '>' before arrow parameters",
                ));
                let marker = self.start_node();
                self.complete_node(marker, super::SyntaxKind::Error);
                return;
            }
            let closes = match self.current().kind {
                TokenKind::Lt => {
                    depth += 1;
                    0
                }
                TokenKind::Gt => 1,
                TokenKind::GtGt => 2,
                TokenKind::GtGtGt => 3,
                _ => 0,
            };
            self.bump();
            if closes >= depth && closes > 0 {
                return;
            }
            depth -= closes;
        }
        self.type_error("expected '>' in arrow type parameters");
    }

    /// Is the parenthesized group at the cursor a **typed arrow** parameter
    /// list?
    ///
    /// The answer is the arrow grammar itself, not a token heuristic: a `)`
    /// followed directly by `=>` is an arrow, and a `)` followed by `:`
    /// (a return-type annotation) is an arrow only when the group is a
    /// well-formed parameter list **and** a genuine `=>` follows the
    /// annotation. The annotation's extent needs no separate grammar — the
    /// arrow's `=>` is the one that exists in the header's tail, whether the
    /// type is a plain reference or a function type that itself contains
    /// `=>`. Treating `:` itself as proof is what made a conditional's colon —
    /// `new (c ? (d ? A : B) : C)()` — look like an arrow.
    ///
    /// The one non-arrow tail kept is a header truncated at a statement or
    /// type boundary (`(value: Input):` at end of line): there the arrow
    /// production owns the colon and reports the missing `=>`, so recovering
    /// there keeps the following declaration intact.
    ///
    /// Registered residual: the direct-`=>` shortcut accepts a
    /// group the reference abandons as a parameter list. For
    /// `const g = (a do) => a;` this layer builds
    /// `ArrowFunctionExpression [10,15)` with `1005 [13,15) "',' expected."` +
    /// `1005 [15,16)`; the reference gives up at the missing `)`
    /// (`1005 "')' expected."`), then reports `1109 [15,16)` and
    /// `1128 [17,19)`, reads `(a)` as `ParenthesizedExpression [10,12)`, and
    /// parses `do`/`;` as statements. The reference-side "arrow parameter
    /// position" is therefore unreachable: the difference is *when* the arrow
    /// is abandoned, not the parameter-list end. Registered in
    /// `parser_registers_the_return_comma_and_arrow_parameter_residuals` and
    /// `docs/arkts-lsp.md` — not aligned.
    ///
    /// `allow_return_type_annotation` is the reference's
    /// `allowReturnTypeInArrowFunction`: the reading that
    /// [`Self::parse_conditional_true_branch`] falls back to when an annotated
    /// arrow would steal the `:` a conditional needs to close itself. In that
    /// reading the group can still be an arrow only when `=>` directly follows
    /// its `)`, which is why that check stays ahead of the flag.
    ///
    /// Both checks are read off a speculative parse that is rolled back
    /// before returning, so the caller re-parses the same tokens as the
    /// chosen production.
    fn parenthesized_expression_is_arrow(&mut self, allow_return_type_annotation: bool) -> bool {
        let Some(close) = self.matching_paren_index() else {
            return false;
        };
        let next = self.tokens.get(close + 1).map(|token| token.kind);
        // A directly following `=>` is the arrow's own: this is the shape
        // every no-annotation arrow has, and it stays a pure token read.
        if next == Some(TokenKind::Arrow) {
            return true;
        }
        if next != Some(TokenKind::Colon) {
            return false;
        }
        // The annotation reading is off in the fallback: a conditional's true
        // branch reserves the `:` that closes it for the conditional itself, so
        // the branch's leading group cannot own one. In `c ? (a) : x => y` the
        // `=>` follows the false branch's arrow, not `(a)`, which is the
        // conditional's true branch; the caller then reads the group as an
        // ordinary parenthesized expression.
        if !allow_return_type_annotation {
            return false;
        }
        // `) : …` is a return-type annotation only behind a well-formed
        // parameter list closed at its own `)`. A conditional's `:` has no
        // matching parameter list. The parameter list is speculative: its
        // events, diagnostics and nested bodies are rolled back below.
        let snapshot = self.snapshot();
        let errors = self.errors.len();
        self.push_nested_body_frame();
        let (_, closed) = self.parse_parameters();
        let parameter_list = closed && self.errors.len() == errors && self.cursor == close + 1;
        self.cursor = close + 2;
        let annotation_truncated = self.at_type_recovery_boundary();
        self.pop_nested_body_frame();
        self.restore(snapshot);
        parameter_list
            && (annotation_truncated
                || self.expression_tail_contains_arrow(close + 1 - self.cursor))
    }

    /// Index of the `)` matching the `(` at the cursor, or `None` when the
    /// group is never closed or runs into end of file.
    fn matching_paren_index(&self) -> Option<usize> {
        let mut depth = 0usize;
        for (offset, token) in self.tokens.get(self.cursor..)?.iter().enumerate() {
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(self.cursor + offset);
                    }
                }
                TokenKind::Eof => return None,
                _ => {}
            }
        }
        None
    }

    fn generic_expression_is_arrow(&self) -> bool {
        self.expression_tail_contains_arrow(0)
    }

    fn expression_tail_contains_arrow(&self, offset: usize) -> bool {
        self.tokens[self.cursor + offset..]
            .iter()
            .take_while(|token| !matches!(token.kind, TokenKind::Semi | TokenKind::Eof))
            .any(|token| token.kind == TokenKind::Arrow)
    }

    /// Parse one `new` expression, one budget unit deeper.
    ///
    /// The callee of a `new` is read by [`State::parse_prefix_expression`],
    /// not by [`State::parse_expression_bp`], so `new new … A()` is a cycle
    /// that reaches none of the productions charged above this one: without
    /// the charge here the chain recursed once per `new` with the budget
    /// untouched. This production is the cycle's only entry point, so
    /// charging it once charges each `new` exactly once — a chain of `n`
    /// `new`s costs `n` units, the same one-unit-per-source-level accounting
    /// as the guarded expression forms. An over-budget position yields the
    /// recovery's `Error` node as this production's result, anchored on the
    /// refused `new`, so the enclosing prefix expression does not add a
    /// second report on the skipped tokens.
    fn parse_new_expression(&mut self) -> CompletedMarker {
        if let Err(error) = self.enter_production() {
            return error;
        }
        let expression = self.parse_new_expression_body();
        self.leave_production();
        expression
    }

    fn parse_new_expression_body(&mut self) -> CompletedMarker {
        let marker = self.start_node();
        self.bump();
        let Some(mut callee) = self.parse_prefix_expression(true) else {
            self.expected_expression();
            return self.complete_node(marker, super::SyntaxKind::NewExpression);
        };
        loop {
            let is_arguments = matches!(self.current().kind, TokenKind::LParen | TokenKind::Lt);
            if !matches!(
                self.current().kind,
                TokenKind::Dot
                    | TokenKind::LBracket
                    | TokenKind::LParen
                    | TokenKind::Exclamation
                    | TokenKind::Lt
            ) {
                break;
            }
            let Some(postfix) = self.parse_postfix_expression(callee) else {
                break;
            };
            callee = postfix;
            if is_arguments {
                break;
            }
        }
        self.complete_node(marker, super::SyntaxKind::NewExpression)
    }

    fn parse_template_expression(&mut self, marker: Marker) -> CompletedMarker {
        debug_assert!(self.at(TokenKind::TemplateHead));
        self.bump();
        self.parse_template_parts();
        self.complete_node(marker, super::SyntaxKind::TemplateExpression)
    }

    /// Parses `${expression}` interpolations after a template head or middle
    /// chunk until the template tail closes the literal.
    fn parse_template_parts(&mut self) {
        loop {
            if self.parse_expression_bp(0).is_none() {
                self.expected_expression();
            }
            if self.at(TokenKind::TemplateMiddle) {
                self.bump();
                continue;
            }
            if self.at(TokenKind::TemplateTail) {
                self.bump();
            } else if !self.at(TokenKind::Eof) {
                self.error_current(
                    SyntaxErrorKind::UnexpectedToken,
                    "expected template continuation",
                );
            }
            break;
        }
    }

    /// Parse an arrow body: a braced block (answered as the block item the
    /// binder binds the body declarations from) or an expression. `None` for
    /// the expression body — the arrow's own span is then its scope span.
    ///
    /// The next-function flag selects whether this arrow's body is a UI
    /// callback: UI callbacks (`ForEach`/`LazyForEach` after the data source,
    /// `Repeat.each`/`Repeat.template`) enter the ArkUI rendering context,
    /// while every other arrow resets it so callback context never leaks.
    fn parse_arrow_body(&mut self) -> Option<Item> {
        let is_ui_callback = self.take_next_arkui_dsl_function();
        self.with_arkui_dsl_function_context(is_ui_callback, |state| {
            if state.at(TokenKind::LBrace) {
                return Some(state.parse_braced_body("expected '}' after arrow function body"));
            }
            if state.at_expression_terminator() || state.parse_expression_bp(2).is_none() {
                state.expected_expression();
            }
            None
        })
    }

    /// The parameter of an unparenthesized single-parameter arrow (`item =>
    /// item + 1`), when the arrow's left side is exactly the identifier token
    /// at `cursor`. The CST keeps that identifier as an expression node, so
    /// the binder is handed the binding here instead.
    fn bare_arrow_parameter(&self, cursor: usize) -> Option<Parameter> {
        if self.cursor != cursor + 1 {
            return None;
        }
        let token = self.tokens.get(cursor)?;
        if token.kind != TokenKind::Ident {
            return None;
        }
        let range = token.range;
        let name = self
            .source
            .get(u32::from(range.start()) as usize..u32::from(range.end()) as usize)?;
        if reserved_word(name) {
            return None;
        }
        let binding = Binding {
            kind: BindingKind::Identifier,
            name: Some(name.to_string()),
            name_range: Some(range),
            range,
        };
        Some(Parameter {
            binding,
            range,
            decorators: Vec::new(),
            is_rest: false,
            is_optional: false,
            type_range: None,
            initializer_range: None,
            visibility: None,
            is_readonly: false,
            is_override: false,
            binding_targets: Vec::new(),
        })
    }

    /// Parse a function expression (`function name?(params) { ... }`), which
    /// the expression grammar previously left to recovery. The name stays in
    /// the CST only: the binder opens the body scope with the parameters and
    /// binds no name in the enclosing scope (a function expression's own name
    /// is local to its body — documented exclusion).
    fn parse_function_expression(&mut self) -> CompletedMarker {
        let marker = self.start_node();
        let start = self.start();
        self.bump();
        if self.at(TokenKind::Star) {
            self.bump();
        }
        if self.at_name() && !self.word("function") {
            self.take_name(false);
        }
        self.push_nested_body_frame();
        let (signature, _closed) = if self.at(TokenKind::LParen) {
            let (signature, closed) = self.parse_parameters();
            (Some(signature), closed)
        } else {
            self.error_current(SyntaxErrorKind::MissingParen, "expected '('");
            (None, false)
        };
        if self.at(TokenKind::Colon) {
            self.parse_return_type_annotation();
        }
        let body_start = self.start();
        let is_ui_callback = self.take_next_arkui_dsl_function();
        let block = if self.at(TokenKind::LBrace) {
            Some(
                self.with_arkui_dsl_function_context(is_ui_callback, |state| {
                    state.parse_braced_body("expected '}' after function body")
                }),
            )
        } else {
            // A bodyless function expression is a recovered shape: the
            // reference reports "';' expected." through the statement
            // terminator and the expression declares nothing to bind.
            self.finish_simple_statement();
            None
        };
        let body_end = self.previous_end().max(body_start);
        let nested = self.pop_nested_body_frame();
        let end = body_end.max(start);
        let completed = self.complete_node(marker, super::SyntaxKind::FunctionExpression);
        if let Some(signature) = signature {
            let body_range = block
                .as_ref()
                .and_then(|block| block.body_range)
                .unwrap_or_else(|| TextRange::new(start, end));
            let members = block.into_iter().chain(nested).collect();
            let item = Self::nested_body_item(
                ItemKind::Function,
                TextRange::new(start, end),
                body_range,
                Some(signature),
                members,
            );
            self.push_nested_body(item);
        }
        completed
    }

    /// Parse a `{ ... }` body into its block item, completing the CST node as
    /// a `BlockStatement`. Shared by arrow bodies and function expressions,
    /// whose statements the binder binds in the body scope.
    fn parse_braced_body(&mut self, missing_brace: &str) -> Item {
        let marker = self.start_node();
        let open = self.start();
        self.bump();
        let members = self.parse_items(ItemContext::Block);
        let end = if self.at(TokenKind::RBrace) {
            self.bump();
            self.previous_end()
        } else {
            let end = self.start();
            self.errors.push(SyntaxError::with_kind(
                TextRange::new(open, end),
                SyntaxErrorKind::MissingBrace,
                missing_brace,
            ));
            end
        };
        self.complete_node(marker, super::SyntaxKind::BlockStatement);
        Item {
            kind: ItemKind::Block,
            name: None,
            name_range: None,
            range: TextRange::new(open, end),
            body_range: Some(TextRange::new(open, end)),
            is_export: false,
            decorators: Vec::new(),
            members,
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        }
    }

    fn parse_postfix_expression(&mut self, left: CompletedMarker) -> Option<CompletedMarker> {
        let token_kind = self.current().kind;
        if token_kind == TokenKind::Lt {
            // `<`…`>` after a left-hand-side expression: the reference reads
            // it as type arguments when the lookahead accepts them and as a
            // comparison otherwise; a failed speculation falls through to the
            // ordinary `infix_binding_power` comparison below.
            return self.parse_expression_type_arguments(left);
        }
        if token_kind == TokenKind::QuestionDot && self.nth_at(1, TokenKind::Lt) {
            // `?.`…`<`…`>`: the optional-call forms of the same lookahead.
            if let Some(completed) = self.parse_optional_type_arguments(left) {
                return Some(completed);
            }
        }
        // `?.(` selects no member: the optional chain continues with an
        // optional call, so the node completes as a `CallExpression` whose
        // argument list is parsed below.
        let optional_call =
            token_kind == TokenKind::QuestionDot && self.nth_at(1, TokenKind::LParen);
        let (kind, bracketed) = if optional_call {
            (super::SyntaxKind::CallExpression, true)
        } else {
            match token_kind {
                TokenKind::Dot => (super::SyntaxKind::MemberExpression, false),
                TokenKind::QuestionDot => (super::SyntaxKind::OptionalChainExpression, false),
                TokenKind::LBracket => (super::SyntaxKind::ElementAccessExpression, true),
                TokenKind::LParen => (super::SyntaxKind::CallExpression, true),
                TokenKind::Exclamation if self.has_line_break_before_current() => {
                    // The reference's `parsePostfixExpression` reads the
                    // non-null assertion only while
                    // `!scanner.hasPrecedingLineBreak()`; after a line break
                    // the `!` opens the next statement as a prefix unary
                    // expression.
                    return None;
                }
                TokenKind::Exclamation => (super::SyntaxKind::NonNullExpression, false),
                TokenKind::PlusPlus | TokenKind::MinusMinus
                    if self.has_line_break_before_current() =>
                {
                    // The same restricted production gates the postfix update
                    // on `!scanner.hasPrecedingLineBreak()`; after a line break
                    // the `++` / `--` is the prefix of the next statement
                    return None;
                }
                TokenKind::PlusPlus | TokenKind::MinusMinus => {
                    (super::SyntaxKind::PostfixUpdateExpression, false)
                }
                TokenKind::TemplateHead | TokenKind::Template => {
                    // Tagged template: the node wraps the tag expression and
                    // a first-class template-literal node (plan §7.9 item 3).
                    (super::SyntaxKind::TaggedTemplateExpression, false)
                }
                _ => return None,
            }
        };
        let marker = left.precede(&mut self.events);
        // The template-literal node must start before the head (or whole)
        // template token is bumped so that token lands inside it.
        let template = matches!(token_kind, TokenKind::TemplateHead | TokenKind::Template)
            .then(|| self.start_node());
        self.bump();
        match token_kind {
            TokenKind::Dot => {
                if self.at_name() {
                    self.bump();
                } else {
                    // TS 1003 "Identifier expected." anchored on the current
                    // token (baseline `expr-invalid-optional-chain`).
                    self.error_current(SyntaxErrorKind::IdentifierExpected, "Identifier expected.");
                }
            }
            TokenKind::QuestionDot if optional_call => {
                self.bump();
                let callback_context =
                    self.arkui_argument_context_at_lparen(self.cursor.saturating_sub(1));
                self.parse_call_arguments(callback_context);
            }
            TokenKind::QuestionDot => {
                if self.at(TokenKind::LBracket) {
                    // `a?.[key]` is an optional element access.
                    self.bump();
                    self.parse_expression_bp(0);
                    if self.at(TokenKind::RBracket) {
                        self.bump();
                    } else {
                        self.error_current(SyntaxErrorKind::LexTokenExpected, "']' expected.");
                    }
                } else if self.at_name() {
                    self.bump();
                } else {
                    // TS 1003 "Identifier expected." anchored on the current
                    // token (baseline `expr-invalid-optional-chain`).
                    self.error_current(SyntaxErrorKind::IdentifierExpected, "Identifier expected.");
                }
            }
            TokenKind::LBracket => {
                self.parse_expression_bp(0);
                if self.at(TokenKind::RBracket) {
                    self.bump();
                } else {
                    self.error_current(SyntaxErrorKind::LexTokenExpected, "']' expected.");
                }
            }
            TokenKind::TemplateHead => {
                // Tagged template: the head token was consumed into the
                // template node above and the interpolation list continues
                // the template.
                self.parse_template_parts();
                self.complete_node(
                    template.expect("tagged template owns a template node"),
                    super::SyntaxKind::TemplateExpression,
                );
            }
            TokenKind::Template => {
                // Tagged template without substitutions; the whole template
                // token was consumed into the template node above.
                self.complete_node(
                    template.expect("tagged template owns a template node"),
                    super::SyntaxKind::TemplateExpression,
                );
            }
            TokenKind::LParen => {
                let callback_context =
                    self.arkui_argument_context_at_lparen(self.cursor.saturating_sub(1));
                self.parse_call_arguments(callback_context);
            }
            _ => debug_assert!(!bracketed),
        }
        Some(self.complete_node(marker, kind))
    }

    /// The type-argument forms of a postfix chain: `f<number>(1)` (a call
    /// carrying type arguments), `` f<string>`tpl` `` (a tagged template) and
    /// the bare instantiation expression `f<number>` (TypeScript's
    /// `ExpressionWithTypeArguments`). Returns `None` when the reference reads
    /// the `<` as a comparison instead, which leaves the token to the ordinary
    /// binary-operator path.
    ///
    /// DevEco probes (`tests/syntax/expressions.rs`): the group is type
    /// arguments when the token after `>` is `(` or a template, or when it is
    /// a token that cannot start an expression (`;` `)` `]` `}` `,` `.` `=`
    /// `?` `&&` `||` `??` `as` `in` `instanceof` …) or sits after a line break;
    /// it stays a comparison for `<` `>` `+` `-` and for any token that can
    /// start an expression (`f<number> x`, `f<number> 1`, `f<number> [0]`,
    /// `f<number> {a: 1}`, `f<number> !x`, `f<number> <u>(1)`).
    fn parse_expression_type_arguments(
        &mut self,
        left: CompletedMarker,
    ) -> Option<CompletedMarker> {
        /// Which of the reference's shapes the accepted group belongs to.
        #[derive(Debug, Clone, Copy)]
        enum Form {
            Call,
            TaggedTemplate,
            Instantiation,
        }

        let group_start = self.start();
        let form = self.try_parse(|state| {
            if !state.parse_expression_type_argument_group() {
                return None;
            }
            if !state.type_arguments_follow_in_expression() {
                return None;
            }
            Some(match state.current().kind {
                TokenKind::LParen => Form::Call,
                TokenKind::Template | TokenKind::TemplateHead => Form::TaggedTemplate,
                _ => Form::Instantiation,
            })
        })?;
        let group_range = TextRange::new(group_start, self.previous_end());

        let marker = left.precede(&mut self.events);
        match form {
            Form::Call => {
                self.bump();
                let callback_context =
                    self.arkui_argument_context_at_lparen(self.cursor.saturating_sub(1));
                self.parse_call_arguments(callback_context);
                Some(self.complete_node(marker, super::SyntaxKind::CallExpression))
            }
            Form::TaggedTemplate => {
                let template = self.start_node();
                let has_substitutions = self.at(TokenKind::TemplateHead);
                self.bump();
                if has_substitutions {
                    self.parse_template_parts();
                }
                self.complete_node(template, super::SyntaxKind::TemplateExpression);
                Some(self.complete_node(marker, super::SyntaxKind::TaggedTemplateExpression))
            }
            Form::Instantiation => {
                if self.at_instantiation_property_access() {
                    // TS 1477: a bare instantiation expression may not be the
                    // callee of a property access; the reference anchors the
                    // report on the type-argument group.
                    self.error_at(
                        group_range,
                        SyntaxErrorKind::InstantiationExpressionPropertyAccess,
                        "An instantiation expression cannot be followed by a property access.",
                    );
                }
                Some(self.complete_node(marker, super::SyntaxKind::ExpressionWithTypeArguments))
            }
        }
    }

    /// Whether the token at the cursor is the property access a bare
    /// instantiation expression may not be followed by (TS 1477): a `.` or a
    /// `?.` that selects a *member*. `?.[…]` and `?.(…)` are an element access
    /// and a call, and a `?.` without a member name is the ordinary TS 1003
    /// recovery, so none of those report it (DevEco probes `a<b>?.[0];`,
    /// `a<b>?.();` and `a<b>?.;`).
    fn at_instantiation_property_access(&self) -> bool {
        match self.current().kind {
            TokenKind::Dot => true,
            TokenKind::QuestionDot => self.nth_is_name(1),
            _ => false,
        }
    }

    /// The `?.`…`<`…`>` forms: `a?.<number>(1)` (an optional call carrying
    /// type arguments), `` a?.<number>`tpl` `` (an optional tagged template)
    /// and the `a?.<number>;` shape, where the reference still builds a
    /// `CallExpression` and reports its missing `(` on the following token.
    /// Returns `None` when the reference reads the `?.` as a broken member
    /// access instead (`a?.<number> 1` reports TS 1003 on the `<`, probed).
    fn parse_optional_type_arguments(&mut self, left: CompletedMarker) -> Option<CompletedMarker> {
        /// Which of the reference's `?.`-with-type-arguments shapes the
        /// accepted group belongs to.
        #[derive(Debug, Clone, Copy)]
        enum Form {
            Call,
            TaggedTemplate,
            /// `a?.<number>;`: the group is type arguments and the reference's
            /// `CallExpression` reports the missing argument list on the next
            /// token instead of ending the expression.
            MissingArguments,
        }

        let form = self.try_parse(|state| {
            state.bump();
            if !state.parse_expression_type_argument_group() {
                return None;
            }
            if !state.type_arguments_follow_in_expression() {
                return None;
            }
            Some(match state.current().kind {
                TokenKind::LParen => Form::Call,
                TokenKind::Template | TokenKind::TemplateHead => Form::TaggedTemplate,
                _ => Form::MissingArguments,
            })
        })?;

        let marker = left.precede(&mut self.events);
        match form {
            Form::Call => {
                self.bump();
                let callback_context =
                    self.arkui_argument_context_at_lparen(self.cursor.saturating_sub(1));
                self.parse_call_arguments(callback_context);
                Some(self.complete_node(marker, super::SyntaxKind::CallExpression))
            }
            Form::TaggedTemplate => {
                let template = self.start_node();
                let has_substitutions = self.at(TokenKind::TemplateHead);
                self.bump();
                if has_substitutions {
                    self.parse_template_parts();
                }
                self.complete_node(template, super::SyntaxKind::TemplateExpression);
                Some(self.complete_node(marker, super::SyntaxKind::TaggedTemplateExpression))
            }
            Form::MissingArguments => {
                // TS 1005 "'(' expected." anchored on the token that should
                // have opened the argument list.
                self.error_current(SyntaxErrorKind::LexTokenExpected, "'(' expected.");
                Some(self.complete_node(marker, super::SyntaxKind::CallExpression))
            }
        }
    }

    /// Whether the token at the cursor lets an accepted `<`…`>` group stay
    /// type arguments: the reference's `canFollowTypeArgumentsInExpression`.
    ///
    /// A `(` or a template can follow a call's type arguments directly; `<`
    /// and `>` never make sense (a `>` is ambiguous with a re-scanned `>>`),
    /// and `+`/`-` stay comparisons by construction. Every other token keeps
    /// the group when a line break precedes it, when it is a binary operator,
    /// or when it cannot start an expression at all.
    fn type_arguments_follow_in_expression(&self) -> bool {
        match self.current().kind {
            TokenKind::LParen | TokenKind::Template | TokenKind::TemplateHead => true,
            TokenKind::Lt | TokenKind::Gt | TokenKind::Plus | TokenKind::Minus => false,
            _ => self.has_line_break_before_current() || !self.at_expression_start(),
        }
    }

    /// Parse one `<`…`>` type-argument group into a `TypeArguments` node and
    /// report whether it closed. Only ever called inside
    /// [`Self::try_parse`], so a failed group is rolled back rather than
    /// reported.
    fn parse_expression_type_argument_group(&mut self) -> bool {
        debug_assert!(self.at(TokenKind::Lt));
        let marker = self.start_node();
        self.bump();
        loop {
            if self.take_type_close() {
                self.complete_node(marker, super::SyntaxKind::TypeArguments);
                return true;
            }
            if self.parse_type_bp(0).is_none() {
                return false;
            }
            if self.take_type_close() {
                self.complete_node(marker, super::SyntaxKind::TypeArguments);
                return true;
            }
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            return false;
        }
    }

    /// Whether the token at the cursor can start an expression. Mirrors the
    /// reference's `isStartOfExpression`: identifiers and the literals always
    /// can, keywords only when they are expression keywords (`this`, `new`,
    /// `typeof`, …), while operator and statement keywords cannot.
    fn at_expression_start(&self) -> bool {
        match self.current().kind {
            TokenKind::Ident => {
                let text = self.current_text();
                !super::item::is_member_name_keyword(text)
                    || matches!(
                        text,
                        "this"
                            | "super"
                            | "new"
                            | "typeof"
                            | "void"
                            | "delete"
                            | "await"
                            | "yield"
                            | "async"
                            | "function"
                            | "class"
                            | "true"
                            | "false"
                            | "null"
                            | "import"
                    )
            }
            TokenKind::Number
            | TokenKind::BigInt
            | TokenKind::String
            | TokenKind::Regex
            | TokenKind::Template
            | TokenKind::TemplateHead
            | TokenKind::PrivateIdent
            | TokenKind::LParen
            | TokenKind::LBracket
            | TokenKind::LBrace
            | TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Tilde
            | TokenKind::Exclamation
            | TokenKind::PlusPlus
            | TokenKind::MinusMinus
            | TokenKind::Lt
            | TokenKind::At => true,
            _ => false,
        }
    }

    /// Parses a call argument list once the opening parenthesis is consumed.
    /// A `...argument` becomes a `SpreadElement` node wrapping the spread
    /// operand (plan §7.9 item 3); a missing spread operand keeps the single
    /// "Expression expected." report, while a token that cannot start a
    /// plain argument stays silent until the missing `)` is reported
    /// (oracle probe `model?.( ;`, baseline `expr-unclosed-call`).
    ///
    /// `callback_context` is the UI-callback shape of the call being parsed
    /// (`ForEach`/`LazyForEach` after the first argument, or
    /// `Repeat.each`/`Repeat.template`). The pending function flag is set for
    /// only that argument's direct function/arrow so a nested ordinary
    /// callback does not inherit the ArkUI rendering context.
    pub(super) fn parse_call_arguments(&mut self, callback_context: ArkUiArgumentContext) {
        let mut argument_index = 0usize;
        while !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
            let spread = self.at(TokenKind::Ellipsis).then(|| self.start_node());
            if spread.is_some() {
                self.bump();
            }
            let is_ui_callback = match callback_context {
                ArkUiArgumentContext::None => false,
                ArkUiArgumentContext::SkipFirst => argument_index > 0,
                ArkUiArgumentContext::All => true,
            };
            let previous = self.arkui_dsl_next_function;
            self.arkui_dsl_next_function = is_ui_callback;
            let argument = self.parse_expression_bp(2);
            self.arkui_dsl_next_function = previous;
            argument_index += 1;
            if argument.is_none() {
                if let Some(spread) = spread {
                    self.expected_expression();
                    self.complete_node(spread, super::SyntaxKind::SpreadElement);
                }
                break;
            }
            if let Some(spread) = spread {
                self.complete_node(spread, super::SyntaxKind::SpreadElement);
            }
            if self.at(TokenKind::Comma) {
                self.bump();
            } else {
                break;
            }
        }
        if self.at(TokenKind::RParen) {
            self.bump();
        } else if self.at(TokenKind::RBrace) {
            // A component trailing-block close takes priority over the
            // argument list's own `)` (DevEco reports the missing argument
            // separator, TS 1005, baseline
            // `arkui-component-expression-missing-close`).
            self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
        } else {
            // TS 1005 anchored on the current token (baseline
            // `expr-unclosed-call`).
            self.error_current(SyntaxErrorKind::LexTokenExpected, "')' expected.");
        }
    }

    fn token_source_text(&self, index: usize) -> Option<&str> {
        let range = self.tokens.get(index)?.range;
        self.source
            .get(usize::from(range.start())..usize::from(range.end()))
    }

    /// Matching opening delimiter for a closer at `close_index`, scanning
    /// backwards over tokens.
    fn matching_open_token_back(
        &self,
        close_index: usize,
        open: TokenKind,
        close: TokenKind,
    ) -> Option<usize> {
        let mut depth = 0usize;
        for index in (0..=close_index).rev() {
            let kind = self.tokens.get(index)?.kind;
            if kind == close {
                depth += 1;
            } else if kind == open {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            } else if kind == TokenKind::Eof {
                return None;
            }
        }
        None
    }

    /// Start index of a balanced `<...>` type-argument group ending just
    /// before `end_exclusive`, when one is present.
    fn type_arguments_start(&self, end_exclusive: usize) -> Option<usize> {
        let last = end_exclusive.checked_sub(1)?;
        let mut depth = match self.tokens.get(last)?.kind {
            TokenKind::Gt => 1usize,
            TokenKind::GtGt => 2,
            TokenKind::GtGtGt => 3,
            _ => return None,
        };
        let mut index = last;
        while depth > 0 {
            index = index.checked_sub(1)?;
            let kind = self.tokens.get(index)?.kind;
            depth = match kind {
                TokenKind::Lt => depth.checked_sub(1)?,
                TokenKind::Gt => depth + 1,
                TokenKind::GtGt => depth + 2,
                TokenKind::GtGtGt => depth + 3,
                TokenKind::Eof | TokenKind::Semi | TokenKind::RBrace => return None,
                _ => depth,
            };
            if depth == 0 {
                return Some(index);
            }
        }
        None
    }

    /// Identifier just before the expression ending at `end_exclusive`,
    /// skipping balanced `<...>` type-argument groups when present.
    fn identifier_before_type_arguments(&self, mut end_exclusive: usize) -> Option<usize> {
        while let Some(start) = self.type_arguments_start(end_exclusive) {
            end_exclusive = start;
        }
        let identifier = end_exclusive.checked_sub(1)?;
        (self.tokens.get(identifier)?.kind == TokenKind::Ident).then_some(identifier)
    }

    /// The attribute identifier and its receiver dot for a member call whose
    /// opening `(` is at `lparen_index`, skipping an optional-call `?.` and/or
    /// a balanced `<...>` type-argument group written between the name and
    /// the `(`.
    fn attribute_before_call_arguments(&self, lparen_index: usize) -> Option<(usize, usize)> {
        let mut end = lparen_index;
        loop {
            if end > 0 && self.tokens.get(end - 1)?.kind == TokenKind::QuestionDot {
                end -= 1;
                continue;
            }
            if let Some(start) = self.type_arguments_start(end) {
                end = start;
                continue;
            }
            break;
        }
        let attribute = end.checked_sub(1)?;
        if self.tokens.get(attribute)?.kind != TokenKind::Ident {
            return None;
        }
        let dot = attribute.checked_sub(1)?;
        matches!(
            self.tokens.get(dot)?.kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
        .then_some((attribute, dot))
    }

    /// Root identifier of the call/member chain ending at `end_exclusive`:
    /// callee identifiers traversed through calls, static member accesses and
    /// parenthesised argument lists.
    fn chain_root_identifier(&self, mut end_exclusive: usize) -> Option<usize> {
        loop {
            let last = end_exclusive.checked_sub(1)?;
            match self.tokens.get(last)?.kind {
                TokenKind::RParen => {
                    let open =
                        self.matching_open_token_back(last, TokenKind::LParen, TokenKind::RParen)?;
                    let identifier = self.identifier_before_type_arguments(open)?;
                    if let Some(dot) = identifier.checked_sub(1)
                        && matches!(
                            self.tokens[dot].kind,
                            TokenKind::Dot | TokenKind::QuestionDot
                        )
                    {
                        end_exclusive = dot;
                        continue;
                    }
                    return Some(identifier);
                }
                TokenKind::Gt | TokenKind::GtGt | TokenKind::GtGtGt => {
                    let identifier = self.identifier_before_type_arguments(end_exclusive)?;
                    if let Some(dot) = identifier.checked_sub(1)
                        && matches!(
                            self.tokens[dot].kind,
                            TokenKind::Dot | TokenKind::QuestionDot
                        )
                    {
                        end_exclusive = dot;
                        continue;
                    }
                    return Some(identifier);
                }
                TokenKind::Ident => {
                    if let Some(dot) = last.checked_sub(1)
                        && matches!(
                            self.tokens[dot].kind,
                            TokenKind::Dot | TokenKind::QuestionDot
                        )
                    {
                        end_exclusive = dot;
                        continue;
                    }
                    return Some(last);
                }
                TokenKind::QuestionDot => {
                    end_exclusive = last;
                }
                _ => return None,
            }
        }
    }

    /// Classify the call whose opening `(` is at `lparen_index` as a UI
    /// callback call in the current ArkUI rendering context.
    fn arkui_argument_context_at_lparen(&self, lparen_index: usize) -> ArkUiArgumentContext {
        let Some(lparen) = self.tokens.get(lparen_index) else {
            return ArkUiArgumentContext::None;
        };
        if !self.in_arkui_dsl_context() || lparen.kind != TokenKind::LParen {
            return ArkUiArgumentContext::None;
        }
        if let Some((attribute_index, dot)) = self.attribute_before_call_arguments(lparen_index) {
            let attribute = self.token_source_text(attribute_index).unwrap_or_default();
            let root = self
                .chain_root_identifier(dot)
                .and_then(|index| self.token_source_text(index))
                .unwrap_or_default();
            return if root == "Repeat" && matches!(attribute, "each" | "template") {
                ArkUiArgumentContext::All
            } else {
                ArkUiArgumentContext::None
            };
        }
        let root = self
            .chain_root_identifier(lparen_index)
            .and_then(|index| self.token_source_text(index))
            .unwrap_or_default();
        if matches!(root, "ForEach" | "LazyForEach") {
            ArkUiArgumentContext::SkipFirst
        } else {
            ArkUiArgumentContext::None
        }
    }

    fn infix_binding_power(&self) -> Option<(u8, u8, super::SyntaxKind)> {
        use TokenKind as T;
        let result = match self.current().kind {
            T::Eq
            | T::PlusEq
            | T::MinusEq
            | T::StarEq
            | T::SlashEq
            | T::PercentEq
            | T::StarStarEq
            | T::AmpEq
            | T::PipeEq
            | T::CaretEq
            | T::LtLtEq
            | T::GtGtEq
            | T::GtGtGtEq
            | T::AmpAmpEq
            | T::PipePipeEq
            | T::QuestionQuestionEq => (2, 2, super::SyntaxKind::AssignmentExpression),
            T::QuestionQuestion => (4, 5, super::SyntaxKind::BinaryExpression),
            T::PipePipe => (5, 6, super::SyntaxKind::BinaryExpression),
            T::AmpAmp => (6, 7, super::SyntaxKind::BinaryExpression),
            T::Pipe => (7, 8, super::SyntaxKind::BinaryExpression),
            T::Caret => (8, 9, super::SyntaxKind::BinaryExpression),
            T::Amp => (9, 10, super::SyntaxKind::BinaryExpression),
            T::EqEq | T::BangEq | T::EqEqEq | T::BangEqEq => {
                (10, 11, super::SyntaxKind::BinaryExpression)
            }
            T::Lt | T::Gt | T::LtEq | T::GtEq => (11, 12, super::SyntaxKind::BinaryExpression),
            T::LtLt | T::GtGt | T::GtGtGt => (12, 13, super::SyntaxKind::BinaryExpression),
            T::Plus | T::Minus => (13, 14, super::SyntaxKind::BinaryExpression),
            T::Star | T::Slash | T::Percent => (14, 15, super::SyntaxKind::BinaryExpression),
            T::StarStar => (15, 15, super::SyntaxKind::BinaryExpression),
            T::Comma => (1, 2, super::SyntaxKind::SequenceExpression),
            _ if matches!(self.current_text(), "in" | "instanceof") => {
                (11, 12, super::SyntaxKind::BinaryExpression)
            }
            _ => return None,
        };
        Some(result)
    }

    /// Whether a junk token at an element-separator position can start an
    /// element itself (the DevEco `parseDelimitedList` cascade): a token that
    /// starts a Pratt expression re-enters the list as the next element,
    /// while other junk keeps the previous silent skip.
    fn separator_junk_starts_element(&self) -> bool {
        matches!(
            self.current().kind,
            TokenKind::Ident
                | TokenKind::PrivateIdent
                | TokenKind::Number
                | TokenKind::BigInt
                | TokenKind::String
                | TokenKind::Regex
                | TokenKind::Template
                | TokenKind::TemplateHead
                | TokenKind::LParen
                | TokenKind::LBracket
                | TokenKind::LBrace
                | TokenKind::Minus
                | TokenKind::Plus
                | TokenKind::Exclamation
                | TokenKind::Tilde
                | TokenKind::Ellipsis
        )
    }

    /// The body of an object literal, after its opening `{`.
    ///
    /// Every element becomes a structured node: a
    /// [`SyntaxKind::PropertyAssignment`] (`key: value`), a
    /// [`SyntaxKind::ShorthandPropertyAssignment`] (`{ key }`), a
    /// `FunctionDeclaration` method, a [`SyntaxKind::SpreadElement`], or — for
    /// ArkUI's bodyless child and every other expression-shaped element — an
    /// ordinary expression node directly under
    /// [`SyntaxKind::ObjectExpression`]. The element list is therefore no
    /// longer a flat token run.
    ///
    /// The member-level recovery is the flat body's, unchanged: a `;` between
    /// members, a strong declaration after a line break when a member already
    /// precedes it, and end of file keep
    /// [`Self::parse_object_literal_recovery`]'s exact anchors, and a missing
    /// `}` reports zero-width at end of file. No missing member separator is
    /// reported — the previous body skipped those tokens silently, and this
    /// one must not invent a diagnostic in their place.
    ///
    /// A member's value and a method's head/body are now real productions, so
    /// **malformed** nested input takes the ordinary expression/statement
    /// diagnostics instead of the flat skipper's silence (`{ m( {} }` reports
    /// the missing `)`, `{ a: (1 }` the missing `)`, and so on). Every such
    /// shape is invalid in the reference too, which reports an error there as
    /// well; no input the reference accepts gains a diagnostic.
    fn parse_object_literal_body(&mut self) {
        self.bump();
        loop {
            if self.at(TokenKind::RBrace) {
                self.bump();
                return;
            }
            if self.at(TokenKind::Eof) {
                // TS 1005 anchored zero-width at end of file.
                self.error_current(SyntaxErrorKind::LexTokenExpected, "'}' expected.");
                return;
            }
            if self.at(TokenKind::Semi) {
                // A `;` between members anchors the missing property
                // separator; DevEco consumes it and keeps parsing members
                // (baseline `expr-unclosed-object`, oracle probe
                // `const v = { a: 1; b };`).
                if !self.current_token_reported() {
                    self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
                }
                self.bump();
                self.parse_object_literal_recovery();
                return;
            }
            // A strong declaration is a *swallowed* member boundary only when
            // the literal has already read a member: the first element has no
            // separator to miss, so a keyword that is also an ordinary property
            // name opens the member list normally. `XComponent({\n type:
            // XComponentType.SURFACE, controller })` and
            // `.decoration({\n type: TextDecorationType.LineThrough })` name a
            // property and were reported as a missing comma before.
            let has_preceding_member =
                self.cursor > 0 && self.tokens[self.cursor - 1].kind != TokenKind::LBrace;
            if has_preceding_member
                && self.starts_strong_declaration()
                && self.has_line_break_before_current()
            {
                // The boundary token anchors the missing separator report
                // and is re-parsed as the next member: object literals have
                // no ASI, so DevEco keeps the literal open across line
                // breaks (oracle probes `const v = { a: 1\nconst after =
                // 3;`, baseline `expr-unclosed-object`). After a consumed
                // comma the member starts directly without a report
                // (oracle probe `const v = { a: 1,\nconst after = 3;`).
                let previous_is_comma =
                    self.cursor > 0 && self.tokens[self.cursor - 1].kind == TokenKind::Comma;
                if !previous_is_comma && !self.current_token_reported() {
                    self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
                }
                self.parse_object_literal_recovery();
                return;
            }
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            let before = self.cursor;
            self.parse_object_literal_member();
            if self.cursor == before {
                // A shape the member parser could not place: consume one token
                // silently, exactly as the previous flat body did, so the loop
                // always makes progress and never invents a diagnostic.
                self.bump();
            }
        }
    }

    /// One object-literal element, in the order the class/struct member parser
    /// reads its own members:
    ///
    /// * `...expr` — a [`SyntaxKind::SpreadElement`];
    /// * ArkUI's leading-dot attribute element (`{ .width(100) }`) in a verified
    ///   rendering context — the shared attribute chain, which carries no member
    ///   node; outside one the dot is an unexpected token;
    /// * a method head (`name`/computed name followed by `(`/`<` whose balanced
    ///   parameter list is followed by `{` or a return-type `:`) — a
    ///   `FunctionDeclaration`;
    /// * `[expr]: value` — a computed-key
    ///   [`SyntaxKind::PropertyAssignment`];
    /// * `key: value` — a [`SyntaxKind::PropertyAssignment`];
    /// * `key` / `key = default` — a
    ///   [`SyntaxKind::ShorthandPropertyAssignment`];
    /// * a bodyless `(`/`<` head (`{ T() }`) — an ordinary expression, which the
    ///   Pratt parser completes as a `CallExpression`.
    fn parse_object_literal_member(&mut self) {
        if self.at(TokenKind::Ellipsis) {
            let spread = self.start_node();
            self.bump();
            self.parse_expression_bp(2);
            self.complete_node(spread, super::SyntaxKind::SpreadElement);
            return;
        }
        if self.at(TokenKind::Dot) {
            // ArkUI's leading-dot attribute element (`{ .width(100) }`): the
            // same chain the statement parser reads, with no member node of its
            // own and no diagnostic. It is only syntax in a verified ArkUI
            // rendering context; an ordinary object literal reports the
            // unexpected dot and recovers at the following token.
            if self.in_arkui_dsl_context() {
                self.require_feature(
                    SyntaxFeature::ArkUiDsl,
                    "leading component attributes require the ArkUI DSL syntax feature",
                );
                self.parse_arkui_attribute_chain();
                return;
            }
            self.error_current(SyntaxErrorKind::UnexpectedToken, "Unexpected token.");
            self.bump();
            return;
        }
        if self.starts_object_literal_method() {
            self.parse_object_literal_method();
            return;
        }
        if self.at(TokenKind::LBracket) {
            self.parse_object_literal_computed_member();
            return;
        }
        if self.at_name() || self.at_literal_member_name() {
            if self.nth_is_method_head(1) {
                // A `(`/`<` head whose parameter list is *not* followed by a
                // body brace or a return type is ArkUI's bodyless child
                // component (`Foo({ T() })`): an ordinary call, not a method.
                self.parse_expression_bp(2);
                return;
            }
            if self.nth_at(1, TokenKind::Colon) {
                let marker = self.start_node();
                self.bump();
                self.bump();
                self.parse_expression_bp(2);
                self.complete_node(marker, super::SyntaxKind::PropertyAssignment);
                return;
            }
            if self.at_name() && !reserved_word(self.current_text()) {
                let marker = self.start_node();
                self.bump();
                if self.at(TokenKind::Eq) {
                    // The tolerated CoverInitializedName `{ key = default }`.
                    self.bump();
                    self.parse_expression_bp(2);
                }
                self.complete_node(marker, super::SyntaxKind::ShorthandPropertyAssignment);
            }
        }
    }

    /// `[expr]: value` — a computed-key [`SyntaxKind::PropertyAssignment`]
    /// whose first child is the [`SyntaxKind::ComputedPropertyName`] node
    /// [`State::take_name`] builds. A computed `(`/`<` head that the method
    /// lookahead rejected is an ordinary expression (`[k](1)` is a call of the
    /// array `[k]`), and an unclosed bracket group keeps the previous body's
    /// silence: one token is consumed and the member loop re-checks.
    fn parse_object_literal_computed_member(&mut self) {
        let Some(after) = self.index_after_computed_name(0) else {
            return;
        };
        if matches!(
            self.nth_kind(after),
            Some(TokenKind::LParen | TokenKind::Lt)
        ) {
            self.parse_expression_bp(2);
            return;
        }
        let marker = self.start_node();
        self.take_name(true);
        if self.at(TokenKind::Colon) {
            self.bump();
            self.parse_expression_bp(2);
        }
        self.complete_node(marker, super::SyntaxKind::PropertyAssignment);
    }

    /// Whether the cursor opens an object-literal **method** element.
    ///
    /// The head shapes are the class/struct member parser's: `name(`, `name<`,
    /// `*name(`, `get`/`set name(`, `async [*] name(`, and their computed-name
    /// forms. Every head carries the bodyless-child disambiguation: a balanced
    /// parameter list must be followed by `{` or a return-type `:` to be a
    /// method, so ArkUI's `{ T() }` stays an ordinary expression.
    fn starts_object_literal_method(&self) -> bool {
        // `*name(` / `*name<`.
        if self.at(TokenKind::Star) {
            return self.nth_is_name(1) && self.object_literal_method_body_follows(2);
        }
        // `get name(` / `set name(` / `get [k](` — accessors. A `get`/`set`
        // that does not head an accessor is the member's own name and is read
        // by the property/shorthand branches below.
        if matches!(self.current_text(), "get" | "set") {
            if (self.nth_is_name(1) || self.nth_is_literal_member_name(1))
                && self.object_literal_method_body_follows(2)
            {
                return true;
            }
            if self.nth_at(1, TokenKind::LBracket) && self.computed_head_follows_body(1) {
                return true;
            }
        }
        // `async name(` / `async *name(` / `async [k](`.
        if self.word("async") {
            let name = if self.nth_at(1, TokenKind::Star) {
                2
            } else {
                1
            };
            if (self.nth_is_name(name) || self.nth_is_literal_member_name(name))
                && self.object_literal_method_body_follows(name + 1)
            {
                return true;
            }
            if self.nth_at(1, TokenKind::LBracket) && self.computed_head_follows_body(1) {
                return true;
            }
        }
        // A plain or literal name directly followed by a head.
        if (self.at_name() || self.at_literal_member_name())
            && self.nth_is_method_head(1)
            && self.object_literal_method_body_follows(1)
        {
            return true;
        }
        // A computed name directly followed by a head.
        self.at(TokenKind::LBracket) && self.computed_head_follows_body(0)
    }

    /// Whether the computed name at `offset` (`[`) is followed by a `(`/`<`
    /// head whose parameter list opens a method body.
    fn computed_head_follows_body(&self, offset: usize) -> bool {
        match self.index_after_computed_name(offset) {
            Some(after)
                if matches!(
                    self.nth_kind(after),
                    Some(TokenKind::LParen | TokenKind::Lt)
                ) =>
            {
                self.object_literal_method_body_follows(after)
            }
            _ => false,
        }
    }

    /// Whether the `(`/`<` method head at `offset` (relative to the cursor) is
    /// followed by a body brace or a return-type `:`. This is the `)`-then-`{`
    /// disambiguation the issue names, and it is a lookahead only: the group is
    /// scanned, never parsed, so it cannot emit a diagnostic or charge the
    /// recursion budget. Damaged input that never closes the group answers
    /// `false` (the bodyless reading), and the member loop's one-token skip
    /// keeps progress.
    fn object_literal_method_body_follows(&self, offset: usize) -> bool {
        let Some(after) = self.index_after_parameter_list(offset) else {
            return false;
        };
        matches!(
            self.nth_kind(after),
            Some(TokenKind::LBrace | TokenKind::Colon)
        )
    }

    /// The offset (relative to the cursor) just past the balanced parameter
    /// list that begins at `offset` — a `(` group, or a `<…>` type-parameter
    /// group followed by one. `None` when the list is not closed before a
    /// separator or end of file.
    fn index_after_parameter_list(&self, offset: usize) -> Option<usize> {
        let mut index = self.cursor + offset;
        if self.tokens.get(index)?.kind == TokenKind::Lt {
            // Skip the type-parameter group: nested brackets (`f<T extends (a:
            // B) => C>()`) are balanced with it, and a `>` run the lexer folded
            // into one token closes as many levels as it has characters.
            let mut angles = 0usize;
            let mut groups: Vec<TokenKind> = Vec::new();
            loop {
                match self.tokens.get(index)?.kind {
                    TokenKind::Lt => angles += 1,
                    TokenKind::Gt => angles = angles.saturating_sub(1),
                    TokenKind::GtGt => angles = angles.saturating_sub(2),
                    TokenKind::GtGtGt => angles = angles.saturating_sub(3),
                    TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                        groups.push(self.tokens[index].kind);
                    }
                    TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                        groups.pop();
                    }
                    TokenKind::Eof | TokenKind::Semi => return None,
                    _ => {}
                }
                index += 1;
                if angles == 0 && groups.is_empty() {
                    break;
                }
            }
        }
        if self.tokens.get(index)?.kind != TokenKind::LParen {
            return None;
        }
        let mut depth = 0usize;
        loop {
            match self.tokens.get(index)?.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(index + 1 - self.cursor);
                    }
                }
                TokenKind::Eof => return None,
                _ => {}
            }
            index += 1;
        }
    }

    /// One object-literal method element, completed as the
    /// [`SyntaxKind::FunctionDeclaration`] the class/struct member parser
    /// builds: the leading modifier token (`get`, `set`, `async`, `*`) stays a
    /// direct child so the prefix is distinguishable, the name declares, and
    /// the parameter list, optional return type and body are child nodes. The
    /// body is a real [`SyntaxKind::BlockStatement`] parsed by the statement
    /// grammar, so `return`, labels and `switch` cases inside it parse
    /// normally.
    ///
    /// A method with a **simple name** also records the declaration item the
    /// enclosing object literal contributes ([`ItemKind::ObjectLiteral`]): the
    /// same named [`ItemKind::Function`] a class method records, so the binder
    /// binds `f.make` as a `SymbolKind::Function` child of `f` and the surface
    /// reader sees the same member. A computed name (`{ [k]() {} }`) carries no
    /// simple name to bind and records nothing, exactly as before.
    fn parse_object_literal_method(&mut self) -> CompletedMarker {
        let marker = self.start_node();
        let start = self.start();
        if self.at(TokenKind::Star) {
            self.bump();
        }
        if matches!(self.current_text(), "get" | "set")
            && ((self.nth_is_name(1) || self.nth_is_literal_member_name(1))
                && self.object_literal_method_body_follows(2)
                || self.nth_at(1, TokenKind::LBracket) && self.computed_head_follows_body(1))
        {
            self.bump();
        } else if self.word("async")
            && ((self.nth_is_name(1) || self.nth_is_literal_member_name(1))
                && self.object_literal_method_body_follows(2)
                || self.nth_at(1, TokenKind::Star)
                    && self.nth_is_name(2)
                    && self.object_literal_method_body_follows(3)
                || self.nth_at(1, TokenKind::LBracket) && self.computed_head_follows_body(1))
        {
            self.bump();
            if self.at(TokenKind::Star) {
                self.bump();
            }
        }
        let (name, name_range) = self.take_name(true);
        let type_parameters = if self.at(TokenKind::Lt) {
            self.parse_declaration_type_parameters()
        } else {
            Vec::new()
        };
        let signature = if self.at(TokenKind::LParen) {
            let (mut signature, _closed) = self.parse_parameters();
            signature.type_parameters = type_parameters;
            Some(signature)
        } else {
            None
        };
        if self.at(TokenKind::Colon) {
            self.parse_return_type_annotation();
        }
        let (body_range, members) = if self.at(TokenKind::LBrace) {
            self.parse_object_literal_method_body()
        } else {
            (None, Vec::new())
        };
        let end = self.previous_end().max(start);
        let completed = self.complete_node(marker, super::SyntaxKind::FunctionDeclaration);
        if let (Some(name), Some(name_range)) = (name, name_range) {
            self.push_nested_body(Item {
                kind: ItemKind::Function,
                name: Some(name),
                name_range: Some(name_range),
                range: TextRange::new(start, end),
                body_range,
                is_export: false,
                decorators: Vec::new(),
                members,
                import_names: Vec::new(),
                export_names: Vec::new(),
                module_specifier: None,
                signature,
            });
        }
        completed
    }

    /// The braced body of an object-literal method, completed as a
    /// [`SyntaxKind::BlockStatement`]: the class/struct method body's recovery
    /// (a missing `}` reports here at end of file, and the range otherwise)
    /// around the ordinary statement list, so the body is a real block rather
    /// than a flat token run. Answers the body's brace span (for the method
    /// item the binder opens the body scope from) and the body's statement
    /// items.
    fn parse_object_literal_method_body(&mut self) -> (Option<TextRange>, Vec<Item>) {
        let marker = self.start_node();
        let open = self.start();
        self.bump();
        // An object literal can be the callback argument itself, but its
        // methods are ordinary functions and never inherit the pending UI
        // callback context. Consume the flag so it cannot leak past this body,
        // then parse the body with ArkUI rendering syntax disabled.
        self.take_next_arkui_dsl_function();
        let members = self.without_arkui_dsl_context(|state| state.parse_items(ItemContext::Block));
        let end = if self.at(TokenKind::RBrace) {
            self.bump();
            self.previous_end()
        } else {
            let end = self.start();
            if self.at(TokenKind::Eof) {
                self.error_current(SyntaxErrorKind::LexTokenExpected, "'}' expected.");
            } else {
                self.errors.push(SyntaxError::with_kind(
                    TextRange::new(open, end),
                    SyntaxErrorKind::MissingBrace,
                    "expected '}' before end of file",
                ));
            }
            end
        };
        self.complete_node(marker, super::SyntaxKind::BlockStatement);
        (Some(TextRange::new(open, end)), members)
    }

    /// Member parsing once an object literal is in recovery (entered after a
    /// `;` or a strong-declaration boundary inside an unclosed literal,
    /// baseline `expr-unclosed-object`). Mirrors the binding-pattern shape:
    /// number/string/reserved-word property names cannot bind without a
    /// value, so the missing `:` (TS 1005) is reported on the token after
    /// the name with the value still parsed from it; a plain identifier
    /// followed by junk re-enters the member list after one separator
    /// report; end of file anchors "'}' expected." zero-width once.
    fn parse_object_literal_recovery(&mut self) {
        loop {
            if self.at(TokenKind::RBrace) {
                self.bump();
                return;
            }
            if self.at(TokenKind::Eof) {
                if !self.current_token_reported() {
                    self.error_current(SyntaxErrorKind::LexTokenExpected, "'}' expected.");
                }
                return;
            }
            self.parse_object_recovery_member();
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            if self.at(TokenKind::RBrace) {
                self.bump();
                return;
            }
            if self.at(TokenKind::Eof) {
                if !self.current_token_reported() {
                    self.error_current(SyntaxErrorKind::LexTokenExpected, "'}' expected.");
                }
                return;
            }
            if !self.current_token_reported() {
                self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
            }
            if self.starts_object_member() {
                continue;
            }
            self.bump();
        }
    }

    fn starts_object_member(&self) -> bool {
        matches!(
            self.current().kind,
            TokenKind::Ident
                | TokenKind::PrivateIdent
                | TokenKind::String
                | TokenKind::Number
                | TokenKind::BigInt
                | TokenKind::LBracket
                | TokenKind::Ellipsis
        )
    }

    /// One object-literal member in recovery. Value-less member positions
    /// keep the old skipper's silence (no operand report), so the member
    /// ends and the separator check takes over.
    fn parse_object_recovery_member(&mut self) {
        if self.at(TokenKind::Ellipsis) {
            let spread = self.start_node();
            self.bump();
            self.parse_expression_bp(2);
            self.complete_node(spread, super::SyntaxKind::SpreadElement);
            return;
        }
        if self.at(TokenKind::LBracket) {
            // Computed member name in recovery: skip to the matching `]`,
            // then the optional value.
            self.skip_balanced(
                TokenKind::LBracket,
                TokenKind::RBracket,
                SyntaxErrorKind::UnexpectedToken,
            );
            if self.at(TokenKind::Colon) {
                self.bump();
                self.parse_expression_bp(2);
            }
            return;
        }
        if !(self.at_name() || matches!(self.current().kind, TokenKind::String | TokenKind::Number))
        {
            // Junk at a member-start position keeps the previous silent
            // skip.
            self.bump();
            return;
        }
        if self.nth_at(1, TokenKind::Colon) {
            self.bump();
            self.bump();
            self.parse_expression_bp(2);
            return;
        }
        if self.at(TokenKind::LParen) {
            // Method-shaped head: the parameter group and optional return
            // type are consumed without inventing diagnostics.
            self.skip_balanced(
                TokenKind::LParen,
                TokenKind::RParen,
                SyntaxErrorKind::MissingParen,
            );
            if self.at(TokenKind::Colon) {
                self.parse_return_type_annotation();
            }
            return;
        }
        let shorthand = self.at_name() && !reserved_word(self.current_text());
        self.bump();
        if shorthand {
            if self.at(TokenKind::Eq) {
                self.bump();
                self.parse_expression_bp(2);
            }
            return;
        }
        // Number, string, and reserved-word names cannot bind without a
        // value: the missing `:` is reported on the token after the name
        // and the value is still parsed from it (baseline
        // `expr-unclosed-object`, oracle probes `const v = { return };`,
        // `const v = { a: 1\nfunction after() {}`).
        self.error_current(SyntaxErrorKind::LexTokenExpected, "':' expected.");
        self.parse_expression_bp(2);
    }
}

/// Whether an item collected while parsing an object literal's body is one of
/// the literal's **named methods** — the only declaration shape the literal
/// contributes.
///
/// A method records the same named [`ItemKind::Function`] a class method does,
/// so the binder binds `f.make` as a `SymbolKind::Function` child of `f` and
/// the surface reader sees one member shape for both containers. Everything
/// else a literal contains is an expression, not a declaration of the literal:
/// a `key: value` arrow or function expression (nameless by construction) and a
/// class expression are handed back to the enclosing frame, so they stay the
/// enclosing item's attached bodies, and a **nested literal's own container is
/// dropped** — its methods belong to the property that holds it, a shape this
/// layer does not model, so `f.make` must never name a member of `f.a`.
fn is_object_literal_method(item: &Item) -> bool {
    item.kind == ItemKind::Function && item.name.is_some()
}
