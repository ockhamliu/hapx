//! Statement-level parsing: control-flow heads, orphan handler
//! keyword recovery, statement termination, and the shared statement
//! finisher used by both statement and declaration parsers.

use super::item::BindingNameRecovery;
use super::*;

impl State<'_> {
    pub(super) fn parse_statement(&mut self, start: TextSize, nested: bool) -> Option<Item> {
        if self.at(TokenKind::Semi) {
            let marker = self.start_node();
            self.bump();
            self.complete_node(marker, super::SyntaxKind::EmptyStatement);
            return Some(self.statement_item(start));
        }
        if self.at(TokenKind::LBrace) {
            let open = self.start();
            self.bump();
            let members = self.parse_items(ItemContext::Block);
            let end = if self.at(TokenKind::RBrace) {
                self.bump();
                self.previous_end()
            } else {
                let end = self.start();
                if self.at(TokenKind::Eof) {
                    // DevEco anchors "'}' expected." (TS 1005) zero-width at
                    // end of file, not on the opening brace.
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
            return Some(Item {
                kind: ItemKind::Block,
                name: None,
                name_range: None,
                range: TextRange::new(start, end),
                body_range: Some(TextRange::new(open, end)),
                is_export: false,
                decorators: Vec::new(),
                members,
                import_names: Vec::new(),
                export_names: Vec::new(),
                module_specifier: None,
                signature: None,
            });
        }
        let statement_kind = match self.current_text() {
            "return" => {
                self.parse_value_statement(super::SyntaxKind::ReturnStatement, true);
                return Some(self.statement_item(start));
            }
            "throw" => {
                self.parse_value_statement(super::SyntaxKind::ThrowStatement, false);
                return Some(self.statement_item(start));
            }
            "if" => super::SyntaxKind::IfStatement,
            "while" => super::SyntaxKind::WhileStatement,
            "do" => super::SyntaxKind::DoWhileStatement,
            "for" => self.for_statement_kind(),
            "switch" => super::SyntaxKind::SwitchStatement,
            "try" => super::SyntaxKind::TryStatement,
            "else" => {
                self.parse_orphan_handler_keyword("else");
                return Some(self.statement_item(start));
            }
            _ if self.at(TokenKind::Ellipsis) => {
                self.parse_spread_statement();
                return Some(self.statement_item(start));
            }
            "catch" | "finally" => {
                let keyword = self.current_text().to_string();
                self.parse_orphan_handler_keyword(&keyword);
                return Some(self.statement_item(start));
            }
            "break" => {
                self.parse_jump_statement(super::SyntaxKind::BreakStatement);
                return Some(self.statement_item(start));
            }
            "continue" => {
                self.parse_jump_statement(super::SyntaxKind::ContinueStatement);
                return Some(self.statement_item(start));
            }
            "debugger" => {
                self.parse_debugger_statement();
                return Some(self.statement_item(start));
            }
            "with" => super::SyntaxKind::WithStatement,
            _ if self.at_name() && self.nth_at(1, TokenKind::Colon) => {
                self.parse_labeled_statement();
                return Some(self.statement_item(start));
            }
            // Junk that can never start a statement (closers, separators,
            // stray `}` at module level): DevEco reports "Declaration or
            // statement expected." (TS 1128) once and skips the token, but
            // consumes it silently when a recovery diagnostic already
            // anchors on its own range (oracle probes `x ] y;`, `x ] ] y;`,
            // `x ; ] y;`, `) x;`, `, x;`, `? x;`).
            _ if matches!(
                self.current().kind,
                TokenKind::RBracket
                    | TokenKind::RParen
                    | TokenKind::Comma
                    | TokenKind::Colon
                    | TokenKind::Question
                    | TokenKind::RBrace
            ) =>
            {
                let marker = self.start_node();
                if !self.current_token_reported() {
                    self.error_current(
                        SyntaxErrorKind::DeclarationExpected,
                        "Declaration or statement expected.",
                    );
                }
                self.bump();
                self.complete_node(marker, super::SyntaxKind::Error);
                return None;
            }
            _ => {
                let statement = self.parse_expression_statement();
                let mut item = self.statement_item(start);
                if nested && self.at_previous_call_start(start) {
                    item.kind = ItemKind::Call;
                    // The item wrapper completed by `parse_item` is the
                    // single statement layer (`CallExpression`); the inner
                    // marker would duplicate it (plan §7.9 item 3).
                    self.abandon_node(statement);
                } else {
                    self.complete_node(statement, super::SyntaxKind::ExpressionStatement);
                }
                return Some(item);
            }
        };
        let marker = self.start_node();
        // Control-flow statements own their heads/handlers/bodies as member
        // items (gap plan §7 item 3) so the binder can attach nested scopes
        // to the correct parent scope. The returned items are the member
        // list of the statement item below, in source order.
        let (members, body_range) = match statement_kind {
            super::SyntaxKind::IfStatement => (self.parse_if_statement(), None),
            super::SyntaxKind::WhileStatement => (self.parse_while_statement(), None),
            super::SyntaxKind::DoWhileStatement => (self.parse_do_while_statement(), None),
            super::SyntaxKind::ForStatement
            | super::SyntaxKind::ForInStatement
            | super::SyntaxKind::ForOfStatement => self.parse_for_statement(),
            super::SyntaxKind::SwitchStatement => (self.parse_switch_statement(), None),
            super::SyntaxKind::TryStatement => (self.parse_try_statement(), None),
            super::SyntaxKind::WithStatement => (self.parse_with_statement(), None),
            _ => unreachable!("statement kind was dispatched above"),
        };
        self.complete_node(marker, statement_kind);
        let mut item = self.statement_item(start);
        item.members = members;
        // For statements record their `(...)` head span on `body_range` so
        // the binder can classify the loop scope without relying on member
        // shapes; other control statements keep `None`.
        item.body_range = body_range;
        Some(item)
    }

    fn statement_item(&self, start: TextSize) -> Item {
        Item {
            kind: ItemKind::Statement,
            name: None,
            name_range: None,
            range: TextRange::new(start, self.previous_end().max(start)),
            body_range: None,
            is_export: false,
            decorators: Vec::new(),
            members: Vec::new(),
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        }
    }

    /// Registered expression-layer residual: when a parameter
    /// list is abandoned at `return`, the recovery re-reads `return, b` with a
    /// missing left operand. This layer finishes the `ReturnStatement` at the
    /// comma (`[13,19)`) and reads `b` as its own `ExpressionStatement`
    /// (`[21,22)`); the reference keeps one `ReturnStatement [13,22)` whose
    /// `BinaryExpression [19,22)` contains the missing `Identifier [19,19)`,
    /// `CommaToken [19,20)` and `b`. Both sides report the same three
    /// diagnostics (`1005 [13,19)`, `1109 [19,20)`, `1005 [22,23)`).
    ///
    /// A legal `return a, b;` merges through `SequenceExpression`, so the
    /// split is this recovery context's missing operand, not a general return
    /// rule; the comma production is `expression.rs`. Registered in
    /// `parser_registers_the_return_comma_and_arrow_parameter_residuals` and
    /// `docs/arkts-lsp-roadmap.md` §4 — not aligned.
    fn parse_value_statement(&mut self, kind: super::SyntaxKind, allows_line_break: bool) {
        let marker = self.start_node();
        self.bump();
        let line_break = self.has_line_break_before_current();
        if !self.at_expression_terminator() && (!line_break || !allows_line_break) {
            if line_break && !allows_line_break {
                self.error_current(
                    SyntaxErrorKind::UnexpectedToken,
                    "line break is not allowed after 'throw'",
                );
            } else if self.parse_expression_bp(0).is_none() {
                self.expected_expression();
            }
        } else if !allows_line_break {
            self.expected_expression();
        }
        self.finish_simple_statement();
        self.complete_node(marker, kind);
    }

    fn parse_jump_statement(&mut self, kind: super::SyntaxKind) {
        let marker = self.start_node();
        self.bump();
        if !self.has_line_break_before_current() && self.at_name() {
            self.bump();
        }
        self.finish_simple_statement();
        self.complete_node(marker, kind);
    }

    fn parse_debugger_statement(&mut self) {
        let marker = self.start_node();
        self.bump();
        self.finish_simple_statement();
        self.complete_node(marker, super::SyntaxKind::DebuggerStatement);
    }

    fn parse_labeled_statement(&mut self) {
        let marker = self.start_node();
        self.bump();
        debug_assert!(self.at(TokenKind::Colon));
        self.bump();
        if matches!(self.current().kind, TokenKind::Eof | TokenKind::RBrace) {
            self.error_current(
                SyntaxErrorKind::UnexpectedToken,
                "expected statement after label",
            );
        } else {
            self.parse_item(ItemContext::Block);
        }
        self.complete_node(marker, super::SyntaxKind::LabeledStatement);
    }

    fn parse_with_statement(&mut self) -> Vec<Item> {
        if self.config.language_mode != super::LanguageMode::JavaScript {
            self.error_current(
                SyntaxErrorKind::UnexpectedToken,
                "with statements are only available in JavaScript mode",
            );
        }
        self.bump();
        self.parse_control_condition();
        self.parse_control_body("with").into_iter().collect()
    }

    /// Parses the contents of an expression statement and returns the
    /// statement marker for the caller to complete (plan §7.9 item 3): the
    /// statement item wrapper completed by [`Self::parse_item`] represents
    /// the statement when the trailing-block classification upgrades it to
    /// a `CallExpression`, and otherwise the caller completes this marker
    /// as the single `ExpressionStatement` layer.
    ///
    /// A trailing block after a call inside a verified ArkUI rendering
    /// context (and with the ArkUI DSL feature) wraps the completed call in a
    /// first-class `EtsComponentExpression` via [`CompletedMarker::precede`]:
    /// the child block and the attribute chain written around the block
    /// become children of that node. Outside a rendering context the call
    /// statement ends and the brace opens the next statement (ordinary
    /// expression grammar), while inside one a disabled feature reports the
    /// gate error.
    fn parse_expression_statement(&mut self) -> Marker {
        let marker = self.start_node();
        if self.at(TokenKind::Dot) && self.in_arkui_dsl_context() {
            self.require_feature(
                SyntaxFeature::ArkUiDsl,
                "leading component attributes require the ArkUI DSL syntax feature",
            );
            self.parse_arkui_attribute_chain();
            self.finish_simple_statement();
            return marker;
        }
        if self.is_call_or_construct_signature() {
            // A module-level call-signature-shaped head cannot continue an
            // expression statement; the whole group stays absorbed here
            // (member position is handled by the member dispatch instead).
            self.skip_statement_remainder();
            return marker;
        }
        let expression = self.parse_expression_bp(0);
        if expression.is_none() {
            // Operator junk that cannot start an expression (&&, *, =, …)
            // still belongs to the expression grammar: DevEco reports
            // TS 1109 anchored on it and the statement absorbs the rest
            // (oracle probes `&& x;`, `* x;`). Closers never reach here —
            // the statement dispatch reports TS 1128 for them.
            self.expected_expression();
            if !matches!(self.current().kind, TokenKind::Eof | TokenKind::RBrace) {
                self.bump();
            }
            self.skip_statement_remainder();
            return marker;
        }
        if self.at(TokenKind::LBrace) {
            let call = expression.filter(|expression| {
                self.completed_kind(*expression) == super::SyntaxKind::CallExpression
            });
            if self.in_arkui_dsl_context() {
                if let Some(call) = call
                    && self.config.supports(SyntaxFeature::ArkUiDsl)
                {
                    let component = call.precede(&mut self.events);
                    if let Some(body) = self.parse_item(ItemContext::Block) {
                        self.push_nested_body(body);
                    }
                    self.parse_arkui_attribute_chain();
                    self.complete_node(component, super::SyntaxKind::EtsComponentExpression);
                    self.finish_simple_statement();
                    return marker;
                }
                if call.is_some() {
                    self.require_feature(
                        SyntaxFeature::ArkUiDsl,
                        "component trailing blocks require the ArkUI DSL syntax feature",
                    );
                }
            } else if call.is_some() {
                // An ordinary call followed by a block is two statements when
                // separated by a line break (ASI), and reports the same-line
                // missing `;` otherwise. It is never a component expression.
                self.finish_simple_statement();
                return marker;
            }
            // A same-line `{` after a lone identifier ends an incomplete
            // expression statement: DevEco reports the missing `;` on the `{`
            // (baseline `decl-interface-missing-name` covers
            // `interface { value: number; }`) and parses the block as the
            // following statement. A line break before the `{` is ASI (the
            // block stays a silent sibling), and recovered shapes whose
            // expression is not a lone identifier — e.g. the orphan-catch
            // remnant `(error) { … }` (`stmt-try-missing-braces`) — stay
            // silent as before.
            if !self.has_line_break_before_current()
                && expression.is_some_and(|expression| {
                    self.completed_kind(expression) == super::SyntaxKind::IdentifierExpression
                })
            {
                self.error_current(SyntaxErrorKind::LexCommaExpected, "';' expected.");
                // The block is the *next* statement: DevEco leaves it to the
                // statement list (probe `x {} b: string` is an expression
                // statement, a block and a labeled statement, with the single
                // TS 1005 report on the `{`; `class A { x {} }` and
                // `interface I { x {} }` rely on the same sibling shape).
                return marker;
            }
            // Non-call expressions (including recovered shapes such as the
            // orphan-catch remnant `(error) { … }`) and feature-disabled
            // trailing blocks keep the existing sibling-block recovery.
            self.parse_item(ItemContext::Block);
            if self.in_arkui_dsl_context() {
                self.parse_arkui_attribute_chain();
            }
            self.finish_simple_statement();
            return marker;
        }
        self.finish_simple_statement();
        marker
    }

    pub(super) fn parse_arkui_attribute_chain(&mut self) {
        while self.at(TokenKind::Dot) {
            self.bump();
            if self.at_name() {
                self.bump();
            } else {
                self.error_current(
                    SyntaxErrorKind::UnexpectedToken,
                    "expected component attribute name",
                );
                return;
            }
            if self.at(TokenKind::LParen) {
                let snapshot = self.snapshot();
                let errors = self.errors.len();
                self.push_nested_body_frame();
                self.bump();
                self.parse_call_arguments(super::expression::ArkUiArgumentContext::None);
                let bodies = self.pop_nested_body_frame();
                if self.errors.len() == errors {
                    for body in bodies {
                        self.push_nested_body(body);
                    }
                } else {
                    self.restore(snapshot);
                    self.skip_arkui_attribute_arguments(SyntaxErrorKind::MissingParen);
                }
            }
        }
    }

    /// Recover an ArkUI attribute call's malformed argument list without
    /// swallowing the enclosing block or the next declaration.
    ///
    /// The shared [`State::skip_balanced`] is a whole-file delimiter skipper
    /// for expression heads; an attribute chain sits inside a component
    /// statement, so an unclosed `(` must stop at the enclosing `}` or at a
    /// line-break-separated strong declaration and leave that token for its
    /// owner. The report keeps the shared TS 1005 "missing closing delimiter"
    /// shape anchored from the opening `(` to the recovery point.
    fn skip_arkui_attribute_arguments(&mut self, error: SyntaxErrorKind) {
        debug_assert!(self.at(TokenKind::LParen));
        let start = self.start();
        self.bump();
        let mut parens = 1usize;
        let mut braces = 0usize;
        let mut brackets = 0usize;
        while !self.at(TokenKind::Eof) {
            if parens == 1
                && braces == 0
                && brackets == 0
                && self.starts_strong_declaration()
                && self.has_line_break_before_current()
            {
                self.errors.push(SyntaxError::with_kind(
                    TextRange::new(start, self.start()),
                    error,
                    "missing closing delimiter",
                ));
                return;
            }
            match self.current().kind {
                TokenKind::LParen => {
                    parens += 1;
                }
                TokenKind::RParen => {
                    parens -= 1;
                    self.bump();
                    if parens == 0 {
                        return;
                    }
                    continue;
                }
                TokenKind::LBrace => braces += 1,
                TokenKind::RBrace if braces > 0 => braces -= 1,
                TokenKind::RBrace => {
                    self.errors.push(SyntaxError::with_kind(
                        TextRange::new(start, self.start()),
                        error,
                        "missing closing delimiter",
                    ));
                    return;
                }
                TokenKind::LBracket => brackets += 1,
                TokenKind::RBracket if brackets > 0 => brackets -= 1,
                _ => {}
            }
            self.bump();
        }
        self.errors.push(SyntaxError::with_kind(
            TextRange::new(start, self.start()),
            error,
            "missing closing delimiter",
        ));
    }

    pub(super) fn is_call_or_construct_signature(&self) -> bool {
        let start = if self.at(TokenKind::LParen) {
            self.cursor
        } else if self.word("new") && self.nth_at(1, TokenKind::LParen) {
            self.cursor + 1
        } else {
            return false;
        };
        let mut depth = 0usize;
        for (index, token) in self.tokens.iter().enumerate().skip(start) {
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return self
                            .tokens
                            .get(index + 1)
                            .is_some_and(|next| next.kind == TokenKind::Colon);
                    }
                }
                TokenKind::Eof => break,
                _ => {}
            }
        }
        false
    }

    /// Diagnose an `else`/`catch`/`finally` reached at statement position:
    /// DevEco reports `else` without `if` and a duplicate `else` as
    /// "Declaration or statement expected." (TS 1128) anchored on the
    /// keyword token, and an orphan `catch` as "'try' expected." (TS 1005)
    /// anchored on the keyword. Recovery consumes exactly the keyword token
    /// so the statement's body (and any following sibling statements) are
    /// parsed as their own nodes.
    fn parse_orphan_handler_keyword(&mut self, keyword: &str) {
        let marker = self.start_node();
        if keyword == "else" {
            self.error_current(
                SyntaxErrorKind::DeclarationExpected,
                "Declaration or statement expected.",
            );
        } else {
            self.error_current(SyntaxErrorKind::LexTokenExpected, "'try' expected.");
        }
        self.bump();
        // The keyword's clause body stays reachable: parse it as a statement
        // item so a block or single statement after the orphan keyword is a
        // sibling node instead of being swallowed by the error. A repeated
        // orphan keyword is left for the enclosing statement list so each
        // one gets its own report.
        let repeats = match keyword {
            "else" => self.word("else"),
            "catch" | "finally" => matches!(self.current_text(), "catch" | "finally"),
            _ => false,
        };
        if !matches!(self.current().kind, TokenKind::Eof | TokenKind::RBrace) && !repeats {
            self.parse_item(ItemContext::Block);
        }
        self.complete_node(marker, super::SyntaxKind::Error);
    }

    /// A `...` token at statement position: DevEco reports
    /// "Declaration or statement expected." (TS 1128) anchored on the
    /// token (§7.8 probe `function f() { ...merged; }`). Recovery consumes
    /// the token and parses the operand statement inside the error node so
    /// following statements stay siblings; a repeated `...` is left for the
    /// enclosing statement list so each one gets its own report.
    fn parse_spread_statement(&mut self) {
        let marker = self.start_node();
        self.error_current(
            SyntaxErrorKind::DeclarationExpected,
            "Declaration or statement expected.",
        );
        self.bump();
        let repeats = self.at(TokenKind::Ellipsis);
        if !matches!(self.current().kind, TokenKind::Eof | TokenKind::RBrace) && !repeats {
            self.parse_item(ItemContext::Block);
        }
        self.complete_node(marker, super::SyntaxKind::Error);
    }

    /// The `then` branch and (when present) the `else` branch, in source
    /// order. Branches are owned statement items so their blocks nest in the
    /// enclosing scope instead of disappearing from the outline.
    fn parse_if_statement(&mut self) -> Vec<Item> {
        self.bump();
        self.parse_control_condition();
        let mut members = Vec::new();
        members.extend(self.parse_control_body("if"));
        if self.word("else") {
            self.bump();
            members.extend(self.parse_control_body("else"));
            // A second `else` after an if/else pair is a duplicate: DevEco
            // reports "Declaration or statement expected." (TS 1128) anchored
            // on the extra keyword and recovers with the following statement
            // as a sibling, which the orphan-keyword path reproduces.
            if self.word("else") {
                self.parse_orphan_handler_keyword("else");
            }
        }
        members
    }

    fn parse_while_statement(&mut self) -> Vec<Item> {
        self.bump();
        self.parse_control_condition();
        self.parse_control_body("while").into_iter().collect()
    }

    fn parse_do_while_statement(&mut self) -> Vec<Item> {
        self.bump();
        let members = self
            .parse_control_body("do")
            .into_iter()
            .collect::<Vec<_>>();
        if self.word("while") {
            self.bump();
            self.parse_control_condition();
            self.finish_simple_statement();
        } else {
            // TS 1005 "'while' expected." anchored on the current token
            // (baseline `stmt-do-missing-while`, gap plan §7 item 1).
            self.error_current(SyntaxErrorKind::LexTokenExpected, "'while' expected.");
        }
        members
    }

    fn for_statement_kind(&self) -> super::SyntaxKind {
        let mut depth = 0usize;
        for token in &self.tokens[self.cursor..] {
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                TokenKind::Ident if depth == 1 => {
                    let start = usize::from(token.range.start());
                    let end = usize::from(token.range.end());
                    match &self.source[start..end] {
                        "of" => return super::SyntaxKind::ForOfStatement,
                        "in" => return super::SyntaxKind::ForInStatement,
                        _ => {}
                    }
                }
                TokenKind::Eof => break,
                _ => {}
            }
        }
        super::SyntaxKind::ForStatement
    }

    /// The for-head declaration items (if any) followed by the loop body,
    /// in source order (gap plan §7 item 3), plus the `(...)` head span when
    /// the head parsed (the binder's loop-scope marker).
    fn parse_for_statement(&mut self) -> (Vec<Item>, Option<TextRange>) {
        self.bump();
        if self.word("await") {
            self.bump();
        }
        let mut members = Vec::new();
        let mut head_range = None;
        if self.at(TokenKind::LParen) {
            let head_start = self.start();
            members.extend(self.parse_for_head());
            head_range = Some(TextRange::new(
                head_start,
                self.previous_end().max(head_start),
            ));
        } else {
            self.error_current(SyntaxErrorKind::MissingParen, "expected '(' after 'for'");
        }
        members.extend(self.parse_control_body("for"));
        (members, head_range)
    }

    /// Parse a `for` head clause by clause.
    ///
    /// `for-of`/`for-in` heads with a declaration left-hand side
    /// (`for (const item of items)`) are parsed structurally so the loop
    /// binding reaches the binder; every other for-of/for-in head keeps the
    /// generic balanced skip. C-style heads are parsed section by section so
    /// the two `;` separators can be validated the way DevEco does
    /// (gap plan §7 item 2, baseline `stmt-for-missing-*-separator`):
    ///
    /// * a missing second separator (between the initializer and the
    ///   condition) is "',' expected." (TS 1005) anchored on the first token
    ///   after the initializer. When that token is an identifier followed by
    ///   `<`, DevEco re-parses the run as generic type arguments and reports
    ///   a second "',' expected." on the `<` plus "'>' expected." on the
    ///   token where the group ends;
    /// * a missing third separator (between the condition and the update)
    ///   is "';' expected." anchored on the first token of the update
    ///   expression; a missing update before `)` stays silent;
    /// * an unclosed head reports "')' expected." on the token that starts
    ///   the loop body (baseline `stmt-for-missing-close-paren`).
    ///
    /// Recovery consumes at most the head itself, so the body and the
    /// statements after it stay sibling nodes.
    fn parse_for_head(&mut self) -> Vec<Item> {
        debug_assert!(self.at(TokenKind::LParen));
        if self.head_is_for_of_or_in() {
            return self.parse_for_of_in_head();
        }
        self.bump();
        let mut members = Vec::new();
        // Whether the condition section still reports its missing `;` on
        // its own: the generic-group recovery below already emitted the
        // second-separator cascade, so DevEco stays silent afterwards.
        let mut condition_error_enabled = true;
        // Initializer section.
        if self.at(TokenKind::Semi) {
            self.bump();
        } else if !self.at_for_head_end() {
            let declaration = matches!(self.current_text(), "const" | "let" | "var");
            if declaration {
                if let Some((item, enabled)) = self.parse_for_head_declaration() {
                    members.push(item);
                    condition_error_enabled = enabled;
                }
            } else {
                self.parse_expression_bp(0);
            }
            if self.at(TokenKind::Semi) {
                self.bump();
            } else if self.at(TokenKind::RParen) {
                // The head ended right after the initializer: both
                // separators are missing and DevEco anchors the first on
                // the closing paren. At end of file the unclosed-paren
                // report below covers the head.
                self.error_current(
                    SyntaxErrorKind::LexCommaExpected,
                    if declaration {
                        "',' expected."
                    } else {
                        "';' expected."
                    },
                );
            } else {
                condition_error_enabled = self.recover_for_head_second_separator(declaration);
            }
        }
        // Condition section; the update follows directly when its `;` is
        // missing (DevEco anchors "';' expected." on the update's first
        // token, baseline stmt-for-missing-third-separator) or on the
        // closing paren when the condition ends the head (baseline
        // stmt-for-missing-second-semicolon).
        if !self.at_for_head_end() && !self.at_for_head_boundary() {
            if self.at(TokenKind::Semi) {
                self.bump();
            } else {
                self.parse_expression_bp(0);
                if self.at(TokenKind::Semi) {
                    self.bump();
                } else if condition_error_enabled {
                    // TS 1005 "';' expected." anchored on the token where the
                    // separator should have been — including the closing
                    // paren that ends the head.
                    self.error_current(SyntaxErrorKind::LexTokenExpected, "';' expected.");
                }
            }
            self.parse_for_head_update();
        }
        if self.at(TokenKind::RParen) {
            self.bump();
        } else {
            self.error_current(SyntaxErrorKind::LexTokenExpected, "')' expected.");
        }
        members
    }

    /// A line-break-preceded strong declaration (`import`/`export`/`const`
    /// and friends) ends a malformed `for` head, mirroring the boundary
    /// [`Self::skip_balanced`] uses: the statement becomes a node of the
    /// enclosing list instead of head junk.
    fn at_for_head_boundary(&self) -> bool {
        self.starts_strong_declaration() && self.has_line_break_before_current()
    }

    /// Parse the `const`/`let`/`var` declarator list of a `for` head into a
    /// declaration item whose members are the per-declarator items the
    /// binder binds into the loop scope (gap plan §7 item 3). After a
    /// declarator, any token other than `,`, `;`, `)` or `of`/`in` gets the
    /// DevEco "',' expected." recovery described on [`Self::parse_for_head`].
    fn parse_for_head_declaration(&mut self) -> Option<(Item, bool)> {
        let head_start = self.start();
        let kind = match self.current_text() {
            "const" => ItemKind::Const,
            "let" => ItemKind::Let,
            _ => ItemKind::Var,
        };
        // The CST wrapper spans the declaration keyword through the last
        // declarator, matching the item range the projection uses.
        let list = self.start_node();
        self.bump();
        // Fresh per declaration: every declarator of this one head shares
        // the vec (see `diagnose_duplicate_binding_names`).
        let mut binding_names = Vec::new();
        let mut declarators = Vec::new();
        let mut first_name = None;
        let mut first_name_range = None;
        // The "',' expected." recovery re-parses the run after it as
        // declarators (DevEco's continue-the-list shape). Those recovered
        // names take no part in the duplicate check: the baseline cascade
        // (stmt-for-missing-second-separator) reports only the separator
        // errors.
        let mut in_recovery = false;
        loop {
            let declarator = self.start_node();
            let declarator_start = self.start();
            let (binding, targets) = self.parse_declarator_prefix(&mut binding_names);
            if first_name.is_none() {
                first_name.clone_from(&binding.name);
                first_name_range = binding.name_range;
            }
            // The declarator's own value frame, exactly as
            // [`Self::parse_variable`] opens it: an object literal the
            // initializer *is* attaches its methods to this declarator.
            self.push_nested_body_frame();
            let mut initializer = None;
            if self.at(TokenKind::Eq) {
                self.bump();
                let start = self.start();
                if self.parse_expression_bp(2).is_none() {
                    self.expected_expression();
                }
                let end = self.previous_end();
                initializer = (end > start).then(|| TextRange::new(start, end));
            }
            let value_bodies = self.pop_nested_body_frame();
            self.complete_node(declarator, super::SyntaxKind::VariableDeclarator);
            let mut declarator_item = Self::declarator_item(
                kind,
                TextRange::new(declarator_start, self.previous_end().max(declarator_start)),
                &binding,
                targets,
            );
            self.attach_declarator_value(&mut declarator_item, value_bodies, initializer);
            declarators.push(declarator_item);
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            if self.at(TokenKind::Semi)
                || self.at(TokenKind::RParen)
                || self.at(TokenKind::Eof)
                || matches!(self.current_text(), "of" | "in")
                || self.at_for_head_boundary()
            {
                break;
            }
            self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
            in_recovery = true;
            if self.at(TokenKind::Lt) {
                self.bump();
                if self.parse_type_bp(0).is_none() {
                    self.complete_node(list, super::SyntaxKind::VariableDeclaration);
                    return Some((
                        Item {
                            kind,
                            name: first_name,
                            name_range: first_name_range,
                            range: TextRange::new(head_start, self.previous_end().max(head_start)),
                            body_range: None,
                            is_export: false,
                            decorators: Vec::new(),
                            members: declarators,
                            import_names: Vec::new(),
                            export_names: Vec::new(),
                            module_specifier: None,
                            signature: None,
                        },
                        false,
                    ));
                }
                if self.at(TokenKind::Gt) {
                    self.bump();
                } else {
                    self.error_current(SyntaxErrorKind::LexTokenExpected, "'>' expected.");
                }
                break;
            }
            if !self.at_name() {
                break;
            }
            // The identifier re-enters the loop as the next declarator's
            // binding, mirroring DevEco's continue-the-list recovery.
        }
        self.complete_node(list, super::SyntaxKind::VariableDeclaration);
        if !in_recovery {
            self.diagnose_duplicate_binding_names(&binding_names);
        }
        // After a recovery pass DevEco stays silent for the rest of the head
        // (the cascade already carried the separator reports).
        Some((
            Item {
                kind,
                name: first_name,
                name_range: first_name_range,
                range: TextRange::new(head_start, self.previous_end().max(head_start)),
                body_range: None,
                is_export: false,
                decorators: Vec::new(),
                members: declarators,
                import_names: Vec::new(),
                export_names: Vec::new(),
                module_specifier: None,
                signature: None,
            },
            !in_recovery,
        ))
    }

    /// Parse a `for-of`/`for-in` head whose left-hand side is a
    /// `const`/`let`/`var` declaration: `for (const item of items)`. The
    /// loop binding is parsed structurally (one declarator, optional type,
    /// no initializer) so the binder can bind it in the loop scope; the CST
    /// gains the same `VariableDeclaration` wrapper the C-style head uses.
    ///
    /// Recovery mirrors the previous balanced skip: shapes the old
    /// `skip_balanced` accepted silently (a missing iterable, a missing
    /// `of`/`in`, junk before `)`) still produce no diagnostic, and an
    /// unclosed head keeps the "missing closing delimiter" report with its
    /// strong-declaration boundary so later declarations are never swallowed.
    /// Non-declaration left-hand sides (`for (x of items)`) keep the generic
    /// balanced skip: assignment targets introduce no binding.
    fn parse_for_of_in_head(&mut self) -> Vec<Item> {
        debug_assert!(self.at(TokenKind::LParen));
        if !matches!(
            self.nth_kind(1),
            Some(TokenKind::Ident | TokenKind::PrivateIdent)
        ) || !matches!(self.nth_text(1), Some("const") | Some("let") | Some("var"))
        {
            // Non-declaration head: parse the target expression and the
            // iterable expression so they appear as CST nodes for the
            // lowering pass.
            return self.parse_for_of_in_non_decl_head();
        }
        let kind = match self.nth_text(1) {
            Some("const") => ItemKind::Const,
            Some("let") => ItemKind::Let,
            _ => ItemKind::Var,
        };
        self.bump();
        // The CST wrapper spans the declaration keyword through the
        // declarator; the item range matches it exactly.
        let list = self.start_node();
        let head_start = self.start();
        self.bump();
        let declarator = self.start_node();
        let declarator_start = self.start();
        let mut binding_names = Vec::new();
        let (binding, targets) = self.parse_declarator_prefix(&mut binding_names);
        self.complete_node(declarator, super::SyntaxKind::VariableDeclarator);
        self.diagnose_duplicate_binding_names(&binding_names);
        self.complete_node(list, super::SyntaxKind::VariableDeclaration);
        let head_end = self.previous_end().max(head_start);
        let declarators = vec![Self::declarator_item(
            kind,
            TextRange::new(declarator_start, self.previous_end().max(declarator_start)),
            &binding,
            targets,
        )];
        if self.at_name() && matches!(self.current_text(), "of" | "in") {
            self.bump();
            // A missing iterable stays silent, matching the balanced skip.
            if !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
                self.parse_expression_bp(0);
            }
        }
        if self.at(TokenKind::RParen) {
            self.bump();
        } else {
            self.recover_for_of_head(head_start);
        }
        vec![Item {
            kind,
            name: binding.name,
            name_range: binding.name_range,
            range: TextRange::new(head_start, head_end),
            body_range: None,
            is_export: false,
            decorators: Vec::new(),
            members: declarators,
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        }]
    }

    /// Non-declaration for-of/for-in head: parse the target expression and
    /// the iterable expression so they appear as CST nodes for the lowering
    /// pass. Returns no items (no binding), but the expression nodes
    /// are created in the green tree so `loop_parts` can find them.
    fn parse_for_of_in_non_decl_head(&mut self) -> Vec<Item> {
        debug_assert!(self.at(TokenKind::LParen));
        let head_start = self.start();
        self.bump(); // consume `(`
        // Parse the target expression (e.g., `v`, `[a, b]`, `{ a }`, `o.x`).
        // Use binding power 12 to stop before `in` (which has left binding
        // power 11); `of` is not a binary operator so it stops naturally.
        if !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
            self.parse_expression_bp(12);
        }
        // Parse the `of`/`in` keyword.
        if self.at_name() && matches!(self.current_text(), "of" | "in") {
            self.bump();
        }
        // Parse the iterable expression (e.g., `xs`, `o`).
        if !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
            self.parse_expression_bp(0);
        }
        if self.at(TokenKind::RParen) {
            self.bump();
        } else {
            self.recover_for_of_head(head_start);
        }
        Vec::new()
    }

    /// Skip to the closing `)` of a malformed for-of/for-in head, mirroring
    /// [`Self::skip_balanced`]: nested parentheses are honored, a
    /// line-break-preceded strong declaration ends the head with a
    /// "missing closing delimiter" report so the statement list keeps the
    /// following declaration, and end of file reports the same way.
    fn recover_for_of_head(&mut self, head_start: TextSize) {
        let mut depth = 1usize;
        while !self.at(TokenKind::Eof) {
            if depth == 1
                && self.starts_strong_declaration()
                && self.has_line_break_before_current()
            {
                break;
            }
            match self.current().kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        self.bump();
                        return;
                    }
                }
                _ => {}
            }
            self.bump();
        }
        self.errors.push(SyntaxError::with_kind(
            TextRange::new(head_start, self.start()),
            SyntaxErrorKind::MissingParen,
            "missing closing delimiter",
        ));
    }

    /// Recovery after a missing second `for`-head separator. Returns `true`
    /// when the head continues with a condition whose missing separator
    /// errors stay enabled (the plain skip path); `false` when the head
    /// ended first or the generic-group cascade already emitted the
    /// second-separator errors, in which case DevEco stays silent for the
    /// rest of the head (baseline stmt-for-missing-second-separator).
    fn recover_for_head_second_separator(&mut self, declaration: bool) -> bool {
        if declaration && self.at_name() && self.nth_at(1, TokenKind::Lt) {
            // DevEco cascade: the run is re-parsed as an identifier with an
            // unterminated generic type argument list.
            self.bump();
            self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
            self.bump();
            while !self.at(TokenKind::Semi)
                && !self.at(TokenKind::RParen)
                && !self.at(TokenKind::Eof)
            {
                self.bump();
            }
            if self.at(TokenKind::Semi) {
                self.error_current(SyntaxErrorKind::LexTokenExpected, "'>' expected.");
                self.bump();
                return false;
            }
            return false;
        }
        while !self.at(TokenKind::Semi)
            && !self.at(TokenKind::RParen)
            && !self.at(TokenKind::Eof)
            && !self.at_for_head_boundary()
        {
            self.bump();
        }
        if self.at(TokenKind::Semi) {
            self.bump();
            return true;
        }
        false
    }

    fn parse_for_head_update(&mut self) {
        if self.at_for_head_end() || self.at(TokenKind::Semi) || self.at_for_head_boundary() {
            return;
        }
        self.parse_expression_bp(0);
    }

    /// The head ends at the closing `)` or at the end of the file.
    fn at_for_head_end(&self) -> bool {
        self.at(TokenKind::Eof) || self.at(TokenKind::RParen)
    }

    /// Lookahead: does the parenthesized head at the current `(` contain a
    /// depth-1 `of`/`in` identifier? Mirrors the scan in
    /// [`Self::for_statement_kind`] so the head path always agrees with the
    /// dispatched node kind.
    fn head_is_for_of_or_in(&self) -> bool {
        let mut depth = 0usize;
        for token in &self.tokens[self.cursor..] {
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    if depth == 0 {
                        return false;
                    }
                    depth -= 1;
                }
                TokenKind::Semi if depth == 0 => return false,
                TokenKind::Ident if depth == 1 => {
                    let start = usize::from(token.range.start());
                    let end = usize::from(token.range.end());
                    if matches!(&self.source[start..end], "of" | "in") {
                        return true;
                    }
                }
                TokenKind::Eof => return false,
                _ => {}
            }
        }
        false
    }

    /// The case-body statements flattened in source order (gap plan §7
    /// item 3): all cases share one lexical scope, which the binder models
    /// as the switch statement's own scope.
    fn parse_switch_statement(&mut self) -> Vec<Item> {
        self.bump();
        self.parse_control_condition();
        if !self.at(TokenKind::LBrace) {
            // TS 1005 "'{' expected." anchored on the current token.
            self.error_current(SyntaxErrorKind::LexTokenExpected, "'{' expected.");
            return Vec::new();
        }
        self.bump();
        let mut members = Vec::new();
        while !matches!(self.current().kind, TokenKind::RBrace | TokenKind::Eof) {
            if matches!(self.current_text(), "case" | "default") {
                members.extend(self.parse_switch_case());
            } else {
                self.error_current(
                    SyntaxErrorKind::UnexpectedToken,
                    "expected 'case' or 'default'",
                );
                members.extend(self.parse_item(ItemContext::Block));
            }
        }
        if self.at(TokenKind::RBrace) {
            self.bump();
        } else {
            // TS 1005 "'}' expected." anchored zero-width at end of file
            // (baseline `stmt-switch-missing-close-brace`, gap plan §7
            // item 1).
            self.error_current(SyntaxErrorKind::LexTokenExpected, "'}' expected.");
        }
        members
    }

    fn parse_switch_case(&mut self) -> Vec<Item> {
        let marker = self.start_node();
        let is_default = self.word("default");
        self.bump();
        if !is_default && self.parse_expression_bp(2).is_none() {
            self.expected_expression();
        }
        if self.at(TokenKind::Colon) {
            self.bump();
        } else {
            // TS 1005 "':' expected." anchored on the current token (the
            // statement that should have been the label's body) (baseline
            // `stmt-switch-case-missing-colon`, gap plan §7 item 1).
            self.error_current(SyntaxErrorKind::LexTokenExpected, "':' expected.");
        }
        let mut statements = Vec::new();
        while !matches!(self.current().kind, TokenKind::RBrace | TokenKind::Eof)
            && !matches!(self.current_text(), "case" | "default")
        {
            statements.extend(self.parse_item(ItemContext::Block));
        }
        self.complete_node(marker, super::SyntaxKind::SwitchCase);
        statements
    }

    /// The try block, the catch clause (with its binding, if any), and the
    /// finally block, in source order (gap plan §7 item 3).
    fn parse_try_statement(&mut self) -> Vec<Item> {
        self.bump();
        let mut members = Vec::new();
        let try_block = self.parse_required_block();
        let has_try_block = try_block.is_some();
        members.extend(try_block);
        let mut has_handler = false;
        if self.word("catch") {
            has_handler = true;
            members.push(self.parse_catch_clause());
        }
        if self.word("finally") {
            has_handler = true;
            let marker = self.start_node();
            self.bump();
            members.extend(self.parse_required_block());
            self.complete_node(marker, super::SyntaxKind::FinallyClause);
        }
        if !has_handler {
            if matches!(self.current_text(), "catch" | "finally") {
                // A second handler after try/catch(/finally) is the same
                // orphan-keyword shape DevEco reports at statement position.
                let keyword = self.current_text().to_string();
                self.parse_orphan_handler_keyword(&keyword);
            } else if has_try_block {
                // DevEco anchors "'catch' or 'finally' expected." (TS 1472)
                // on the first token after a *closed* try block (baseline
                // `stmt-try-missing-handler`). When the block itself was
                // missing, the "'{' expected." report covers the failure
                // and a following `catch` reaches the orphan path instead
                // (baseline `stmt-try-missing-braces`).
                self.error_current(
                    SyntaxErrorKind::CatchFinallyExpected,
                    "'catch' or 'finally' expected.",
                );
            }
        }
        members
    }

    /// Parse one `catch (binding) { ... }` clause. The binding is recorded
    /// on the clause item — a simple identifier on the `name` slot,
    /// destructured names as declarator members — so the binder can bind it
    /// in the catch scope (gap plan §7 item 3). The clause was previously a
    /// balanced skip, so recovery keeps its silence: a malformed binding
    /// list reports no more than the missing-closing-delimiter error the
    /// skip produced.
    fn parse_catch_clause(&mut self) -> Item {
        let clause_start = self.start();
        let marker = self.start_node();
        self.bump();
        let mut binding: Option<Binding> = None;
        let mut pattern_names: Vec<(String, TextRange)> = Vec::new();
        if self.at(TokenKind::LParen) {
            let open = self.start();
            self.bump();
            if !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
                // The catch binding's pattern leaves already land in
                // `pattern_names` (they become declarator members below); the
                // per-binding target list the parameter path records is not
                // needed here.
                let mut binding_targets = Vec::new();
                binding = Some(self.parse_binding_inner(
                    &mut pattern_names,
                    &mut binding_targets,
                    BindingNameRecovery::ParameterName,
                ));
                if self.at(TokenKind::Colon) {
                    self.parse_type_annotation();
                }
            }
            if self.at(TokenKind::RParen) {
                self.bump();
            } else {
                self.errors.push(SyntaxError::with_kind(
                    TextRange::new(open, self.start()),
                    SyntaxErrorKind::MissingParen,
                    "missing closing delimiter",
                ));
            }
        }
        let mut members = Vec::new();
        let identifier_bound = binding.as_ref().and_then(|binding| binding.name.as_ref());
        if identifier_bound.is_none() {
            // Destructured catch bindings have no single name: their binding
            // targets become declarator members the binder reads.
            for (name, name_range) in &pattern_names {
                members.push(Item {
                    kind: ItemKind::Expression,
                    name: Some(name.clone()),
                    name_range: Some(*name_range),
                    range: *name_range,
                    body_range: None,
                    is_export: false,
                    decorators: Vec::new(),
                    members: Vec::new(),
                    import_names: Vec::new(),
                    export_names: Vec::new(),
                    module_specifier: None,
                    signature: None,
                });
            }
        }
        members.extend(self.parse_required_block());
        self.complete_node(marker, super::SyntaxKind::CatchClause);
        let (name, name_range) = binding
            .map(|binding| (binding.name, binding.name_range))
            .unwrap_or((None, None));
        Item {
            kind: ItemKind::Statement,
            name,
            name_range,
            range: TextRange::new(clause_start, self.previous_end().max(clause_start)),
            body_range: None,
            is_export: false,
            decorators: Vec::new(),
            members,
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        }
    }

    fn parse_control_condition(&mut self) {
        if self.at(TokenKind::LParen) {
            self.bump();
            if self.at(TokenKind::RParen) || self.parse_expression_bp(0).is_none() {
                self.expected_expression();
            }
            if self.at(TokenKind::RParen) {
                self.bump();
            } else {
                // TS 1005 "')' expected." anchored on the token that starts
                // the body (baseline `stmt-if-missing-close-paren`, gap
                // plan §7 item 1).
                self.error_current(SyntaxErrorKind::LexTokenExpected, "')' expected.");
            }
        } else {
            // TS 1005 "'(' expected." anchored on the current token.
            self.error_current(SyntaxErrorKind::LexTokenExpected, "'(' expected.");
        }
    }

    /// Parse the body of a control statement (`if`/`while`/`do`/`for`/
    /// `with`) as an owned statement item so the binder attaches its scopes
    /// to the correct parent (gap plan §7 item 3). `None` when no statement
    /// follows (the error-node recovery below keeps the CST lossless).
    fn parse_control_body(&mut self, keyword: &str) -> Option<Item> {
        if self.at(TokenKind::Eof)
            || self.at(TokenKind::RBrace)
            || keyword == "if" && self.word("else")
        {
            self.error_current(
                SyntaxErrorKind::UnexpectedToken,
                format!("expected statement after '{keyword}'").as_str(),
            );
            let marker = self.start_node();
            self.complete_node(marker, super::SyntaxKind::Error);
            None
        } else {
            self.parse_item(ItemContext::Block)
        }
    }

    fn parse_required_block(&mut self) -> Option<Item> {
        if self.at(TokenKind::LBrace) {
            self.parse_item(ItemContext::Block)
        } else {
            // TS 1005 "'{' expected." anchored on the current token (the
            // token that should have opened the block) (baseline
            // `stmt-try-missing-braces`, gap plan §7 item 1).
            self.error_current(SyntaxErrorKind::LexTokenExpected, "'{' expected.");
            None
        }
    }

    /// Statement termination with DevEco's ASI shape: a `;` is consumed, a
    /// line break / block close / end of file ends the statement silently,
    /// and any other same-line token anchors TS 1005 "';' expected." on
    /// itself without being consumed — the enclosing statement list re-parses
    /// it (oracle probes `keyof T;`, `x y;`, baseline
    /// `type-mapped-missing-in`).
    pub(super) fn finish_simple_statement(&mut self) {
        if self.at(TokenKind::Semi) {
            self.bump();
            return;
        }
        if matches!(self.current().kind, TokenKind::Eof | TokenKind::RBrace)
            || self.has_line_break_before_current()
        {
            return;
        }
        self.error_current(SyntaxErrorKind::LexTokenExpected, "';' expected.");
    }

    /// The absorbing terminator used by the recovered-statement shapes whose
    /// report already anchors on the junk that follows (statement-position
    /// operator junk, oracle probes `&& x;`, `* x;`): the remainder up to the
    /// next `;` / line-break boundary belongs to the same statement node.
    fn skip_statement_remainder(&mut self) {
        while !matches!(
            self.current().kind,
            TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
        ) {
            if self.starts_strong_declaration() && self.has_line_break_before_current() {
                return;
            }
            self.bump();
        }
        if self.at(TokenKind::Semi) {
            self.bump();
        }
    }

    fn at_previous_call_start(&self, start: TextSize) -> bool {
        self.tokens.iter().any(|token| {
            token.range.start() == start
                && token.kind == TokenKind::Ident
                && self.tokens.iter().any(|next| {
                    next.range.start() == token.range.end() && next.kind == TokenKind::LParen
                })
        })
    }

    pub(super) fn finish_statement(&mut self, require_semicolon: bool) -> TextSize {
        let mut parens = 0usize;
        let mut brackets = 0usize;
        let mut braces = 0usize;
        while !self.at(TokenKind::Eof) {
            let has_line_break = self.has_line_break_before_current();
            // The token at the finishing position is already the next
            // statement, so it must be able to end the current one: without
            // this boundary a semicolon-less import/export (or a field or
            // type alias) silently absorbs every following declaration.
            if parens == 0
                && brackets == 0
                && braces == 0
                && self.starts_declaration()
                && (has_line_break || self.starts_strong_declaration())
            {
                let end = self.previous_end();
                if require_semicolon && !has_line_break {
                    self.errors.push(SyntaxError::with_kind(
                        TextRange::new(end, end),
                        SyntaxErrorKind::MissingSemicolon,
                        "expected ';'",
                    ));
                }
                return end;
            }
            if self.at(TokenKind::Semi)
                && (parens > 0 || brackets > 0 || braces > 0)
                && self.nth_starts_strong_declaration(1)
                && self.has_line_break_before(1)
            {
                let kind = if parens > 0 {
                    SyntaxErrorKind::MissingParen
                } else {
                    SyntaxErrorKind::UnexpectedToken
                };
                self.errors.push(SyntaxError::with_kind(
                    self.current().range,
                    kind,
                    "unclosed delimiter before following declaration",
                ));
                self.bump();
                return self.previous_end();
            }
            match self.current().kind {
                TokenKind::LParen => parens += 1,
                TokenKind::RParen => parens = parens.saturating_sub(1),
                TokenKind::LBracket => brackets += 1,
                TokenKind::RBracket => brackets = brackets.saturating_sub(1),
                TokenKind::LBrace => braces += 1,
                TokenKind::RBrace if braces > 0 => braces -= 1,
                TokenKind::Semi if parens == 0 && brackets == 0 && braces == 0 => {
                    self.bump();
                    return self.previous_end();
                }
                TokenKind::RBrace if parens == 0 && brackets == 0 => break,
                _ => {}
            }
            self.bump();
        }
        self.previous_end()
    }
}
