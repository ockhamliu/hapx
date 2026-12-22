//! Item and declaration parsing: the statement dispatch front end,
//! decorators, import/export/variable/field/function declarations,
//! parameter lists, binding patterns, and enum/type-alias bodies.
//!
//! Member-name grammar (probed against DevEco 26.0.0.821, customized
//! TypeScript `4.9.5-h1.AllScenario.devecostudio.r578`, ETS, parse-only, with
//! the committed driver
//! `node tests/reference/syntax/typescript_syntax_oracle.js <DevEco Contents>/plugins/openharmony/ace-server/node_modules/typescript/lib/typescript.js`
//! and the case list quoted in `tests/analysis/member_names.rs`):
//!
//! * a member name is an identifier/keyword, a private name, a literal, or a
//!   computed `[expr]`; a *bare* name is a member (`class A { x }` /
//!   `struct S { static }` / `interface I { x }` are zero-diagnostic
//!   properties) and so are the reserved words (`if`, `return`, `new`);
//! * `get`/`set` are accessor keywords only before a declared name and `(`
//!   (`class A { get() {} }` is a method named `get`, `class A { get x() {} }`
//!   a getter);
//! * `export` is a member modifier only when a member follows it
//!   (`class A { export static x = 1 }` vs `class A { export = 1 }`);
//! * member termination is ASI: a line break / body brace / end of file ends
//!   the member silently, a same-line token anchors TS 1005
//!   `';' expected.` without being consumed, and a comma is consumed with that
//!   report (`class A { x: number, y: string }` is one report plus both
//!   members).

use super::*;
use crate::ast::AccessorKind;
use crate::keyword::can_start_binding;
use crate::member_head::{
    is_class_member_modifier_keyword, is_ets_static_class_member_modifier_keyword,
    is_ets_static_member_modifier, is_ets_static_member_modifier_keyword, is_member_modifier,
    is_member_modifier_keyword, modifier_survives_line_break, starts_member_head,
};
use crate::tree::{import_type_modifier, inline_type_modifier};

/// TS 1068 member-start junk report, shared by every class/struct body.
const CLASS_MEMBER_EXPECTED: &str =
    "Unexpected token. A constructor, method, accessor, or property was expected.";
/// TS 1131 member-start junk report for interface bodies and type literals.
const PROPERTY_OR_SIGNATURE_EXPECTED: &str = "Property or signature expected.";

/// What kind of header a body declaration (`class`/`struct`/`interface`/
/// `enum`/`annotation`/class expression) is parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyHeader {
    /// A declaration at statement level.
    Declaration,
    /// A class *expression*. Two things differ from a declaration, both
    /// probed against DevEco 26.0.0.821:
    ///
    /// * a reserved word is never the expression's name — the reference
    ///   reports the missing `{` on it and leaves it to the enclosing
    ///   construct (`const C = class\nconst D = 1;` ends the class expression
    ///   at `class` and re-parses `const D = 1;` as a statement);
    /// * a missing opening brace *stops* at the current token instead of
    ///   finishing a statement, because the tokens after the header belong to
    ///   the construct that contains the expression (`const C = class;` leaves
    ///   the `;` to the declarator).
    ClassExpression,
}

/// One parsed enum body plus the facts the static ETS underlying-type rule
/// needs: whether the first member's initializer is a string literal, and
/// which members carry no initializer.
struct EnumBody {
    members: Vec<Item>,
    first_member_string_initializer: bool,
    members_without_initializer: Vec<TextRange>,
}

/// Whether a static ETS struct decorator declares an ArkUI component.
///
/// A struct without one of these decorators still parses, but its `build`
/// body stays ordinary code rather than an ArkUI 1.2 component context.
fn is_ets_static_component_decorator(name: &str) -> bool {
    matches!(name, "Component" | "ComponentV2" | "Entry" | "CustomDialog")
}

/// Whether `word` is a TypeScript keyword. Keyword *names* need a member
/// continuation to start a member, while plain identifiers never do (the
/// reference's `isKeyword`; the list is the customized TypeScript's
/// `textToKeywordObj` filtered to keyword tokens).
pub(super) fn is_member_name_keyword(word: &str) -> bool {
    matches!(
        word,
        "abstract"
            | "accessor"
            | "any"
            | "as"
            | "assert"
            | "asserts"
            | "async"
            | "await"
            | "bigint"
            | "boolean"
            | "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "constructor"
            | "continue"
            | "debugger"
            | "declare"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "from"
            | "function"
            | "get"
            | "global"
            | "if"
            | "implements"
            | "import"
            | "in"
            | "infer"
            | "instanceof"
            | "interface"
            | "intrinsic"
            | "is"
            | "keyof"
            | "lazy"
            | "let"
            | "module"
            | "namespace"
            | "never"
            | "new"
            | "null"
            | "number"
            | "object"
            | "of"
            | "out"
            | "override"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "readonly"
            | "require"
            | "return"
            | "satisfies"
            | "set"
            | "static"
            | "string"
            | "struct"
            | "super"
            | "switch"
            | "symbol"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "type"
            | "typeof"
            | "undefined"
            | "unique"
            | "unknown"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
    )
}

/// Whether `word` can be a parameter's own binding name.
///
/// The table is the scanner's shared [`can_start_binding`] (the complement of
/// [`crate::keyword::reserved_word`]), not a parameter-position word
/// list: the same predicate already decides whether an import clause's `type`
/// is a modifier and whether a shorthand binding can bind. `this` is the one
/// grammatical exception — a this-parameter is an ordinary parameter name to
/// the reference, and the committed positive baseline carries
/// `function f(this: void) {}` (`fn-this-void` in
/// `crates/arkts/lsp/tests/reference/types/type_cases.json`). Every other
/// reserved word cannot name a parameter.
///
/// # `return`'s registered deviation
///
/// The reference does **not** give `return` the `1359` missing-name shape the
/// other reserved words get. Its parameter-list reader decides whether an
/// element starts from the scanner token: `true`/`const`/`import`/`export`/
/// `void` are "starts", so the name parse fails with `1359` and leaves an
/// empty-named parameter, while `return` is not, so the reference aborts the
/// list with `1390` (`'return' is not allowed as a parameter name.`) and then
/// re-reads `return )` as a statement (`1109` on `)`). Measured with the
/// committed `typescript_syntax_oracle.js` driver against DevEco 26.0.0.851
/// (ETS restricted parse): `function f(return) {}` → 0 parameters,
/// `1390 [11,17)`, `1109 [17,18)`.
///
/// This layer keeps **one** name-rejection path for every reserved word and
/// therefore reports the unified `1359` shape (one empty-named parameter) for
/// `return` as well. That is a deliberate, registered deviation from the
/// reference (`1390`/`1109`), not an unexamined branch; it is still an
/// improvement over the base, which read `return` as the parameter's name.
fn parameter_binding_name(word: &str) -> bool {
    word == "this" || can_start_binding(word)
}

/// Recovery a binding-name position uses when the current token cannot
/// start one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BindingNameRecovery {
    /// The parameter/catch shape: one "expected parameter name" report on
    /// the junk token, which is then consumed so the enclosing loop keeps
    /// making progress.
    ParameterName,
    /// The variable-declarator list's continue-the-list shape: one
    /// "Variable declaration expected." report per junk token until a
    /// token that ends the list, with the binding-name parse retried so a
    /// following name still binds (baseline `decl-missing-variable-name`:
    /// `const = 1;` reports on `=` and on `1`, then `;` ends the list
    /// silently).
    ContinueDeclaratorList,
}

/// The shape of the destructuring pattern being parsed: its binding kind,
/// the CST node kind it completes as, its delimiters, and the error kind for
/// an unclosed one. Parsed identically for `{…}` and `[…]`, so the
/// pattern-element parser takes one of these instead of parallel parameters.
#[derive(Debug, Clone, Copy)]
struct PatternShape {
    kind: BindingKind,
    syntax_kind: super::SyntaxKind,
    open: TokenKind,
    close: TokenKind,
    error: SyntaxErrorKind,
}

impl State<'_> {
    /// Parse a list of items/statements, one budget unit deeper.
    ///
    /// Over-budget input is refused by [`State::enter_production`]: the
    /// over-deep construct has already been reported and consumed, so the
    /// list simply ends and the enclosing construct closes normally.
    pub(super) fn parse_items(&mut self, context: ItemContext) -> Vec<Item> {
        if self.enter_production().is_err() {
            return Vec::new();
        }
        let items = self.parse_items_body(context);
        self.leave_production();
        items
    }

    fn parse_items_body(&mut self, context: ItemContext) -> Vec<Item> {
        let mut items = Vec::new();
        while !(self.at(TokenKind::Eof)
            || context != ItemContext::Module && self.at(TokenKind::RBrace))
        {
            if context == ItemContext::Block
                && self.at_module_only_declaration()
                && self.has_line_break_before_current()
            {
                break;
            }
            let member_junk = match context {
                ItemContext::Member if !self.at_member_item_start() => {
                    Some((SyntaxErrorKind::ClassMemberExpected, CLASS_MEMBER_EXPECTED))
                }
                ItemContext::TypeMember if !self.at_type_member_start() => Some((
                    SyntaxErrorKind::PropertyOrSignatureExpected,
                    PROPERTY_OR_SIGNATURE_EXPECTED,
                )),
                _ => None,
            };
            if let Some((kind, message)) = member_junk {
                if self.recover_member_junk(kind, message) {
                    self.member_body_bailout = true;
                    break;
                }
                continue;
            }
            let before = self.cursor;
            let bodies = self.nested_body_mark();
            if let Some(mut item) = self.parse_item(context) {
                // The arrow/function-expression bodies this item contains
                // become its member items, so the binder hangs their scopes
                // off the scope that owns the item.
                item.members.extend(self.take_nested_bodies(bodies));
                items.push(item);
            }
            if self.cursor == before {
                self.bump();
            }
        }
        items
    }

    /// The pending nested-body count of the frame the current item list fills
    /// (its mark for [`take_nested_bodies`](State::take_nested_bodies)).
    fn nested_body_mark(&self) -> usize {
        self.nested_bodies.last().map_or(0, Vec::len)
    }

    /// The nested-body items collected since `mark`: the arrow and
    /// function-expression bodies the item being completed contains.
    fn take_nested_bodies(&mut self, mark: usize) -> Vec<Item> {
        self.nested_bodies
            .last_mut()
            .map_or_else(Vec::new, |frame| frame.split_off(mark))
    }

    /// Open the nested-body frame of an arrow or function expression being
    /// parsed: its own bodies collect here and become the body item's members
    /// instead of leaking into the enclosing item.
    pub(super) fn push_nested_body_frame(&mut self) {
        self.nested_bodies.push(Vec::new());
    }

    /// Close the frame [`push_nested_body_frame`](State::push_nested_body_frame)
    /// opened and answer the bodies collected inside it.
    pub(super) fn pop_nested_body_frame(&mut self) -> Vec<Item> {
        self.nested_bodies.pop().unwrap_or_default()
    }

    /// Record one completed arrow/function-expression body item in the
    /// enclosing frame. Without a frame (defensive: the module frame is always
    /// there) the body is dropped, never attached to the wrong item.
    pub(super) fn push_nested_body(&mut self, item: Item) {
        if let Some(frame) = self.nested_bodies.last_mut() {
            frame.push(item);
        }
    }

    /// Attach the value bodies one declarator's initializer produced to that
    /// declarator, handing every non-literal body back to the enclosing frame.
    ///
    /// An [`ItemKind::ObjectLiteral`] container is attached **only when it is
    /// the declarator's initializer expression** — its span equals
    /// `initializer` — because only then are the literal's methods members of
    /// the value the declarator binds. As a sibling of the declarators the
    /// container could not be told apart from another declarator's value, and
    /// attaching a literal the initializer merely *contains* would name
    /// members of a value this layer cannot type: `const x = foo({ make(): Box
    /// { … } }); x.make().run()` would answer `completion` (the surface reads
    /// the container) while every navigation axis refuses — a fail-open answer
    /// on an `unknown` receiver, the very disagreement removes.
    ///
    /// A contained literal is therefore **dropped**, exactly as before this
    /// container existed: a call argument, a parenthesized expression, a
    /// conditional branch, an array element and a trailing `as`/`satisfies`
    /// assertion are values of their own, and this layer models no members for
    /// them. Every other attached body — an arrow, a function expression, a
    /// class expression — keeps the previous attachment (the enclosing item's
    /// members), so its body scope still hangs off the scope that owns the
    /// declaration.
    pub(super) fn attach_declarator_value(
        &mut self,
        declarator: &mut Item,
        value_bodies: Vec<Item>,
        initializer: Option<TextRange>,
    ) {
        for item in value_bodies {
            if item.kind == ItemKind::ObjectLiteral {
                if Some(item.range) == initializer {
                    declarator.members.push(item);
                }
            } else {
                self.push_nested_body(item);
            }
        }
    }

    /// The body item of an arrow or function expression: its parameters, its
    /// member items (the braced body when there is one, then the nested bodies
    /// collected inside it), and its spans. `name` stays `None`, so the binder
    /// opens the body scope without binding a name in the enclosing scope — a
    /// function expression's own name is local to its body and is not modelled
    /// yet (documented exclusion).
    pub(super) fn nested_body_item(
        kind: ItemKind,
        range: TextRange,
        body_range: TextRange,
        signature: Option<crate::ast::FunctionSignature>,
        members: Vec<Item>,
    ) -> Item {
        Item {
            kind,
            name: None,
            name_range: None,
            range,
            body_range: Some(body_range),
            is_export: false,
            decorators: Vec::new(),
            members,
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature,
        }
    }

    /// Report one token of member-start junk and decide the body's fate.
    ///
    /// DevEco probes: `class A { x() {}, y() {} }`, `class A { , y }`,
    /// `class A { = 1 }`, `class A { {} }` and `class A { 1n }` report
    /// TS 1068 on the offending token, while `interface I { x {} }` reports
    /// TS 1131 on the name. A token the reference skips is consumed and the
    /// list continues; anything else ends the body so the enclosing statement
    /// list parses it as a sibling (the probe
    /// `class A { {}\n}\nconst after = 1;` keeps `{}` as a block and `after`
    /// at top level). A token that already carries a report at its own range
    /// (the member tail's `';' expected.`) does not stack a second one.
    ///
    /// Returns `true` when the caller must end the member list, `false` when
    /// the token was consumed and the list continues.
    pub(super) fn recover_member_junk(&mut self, kind: SyntaxErrorKind, message: &str) -> bool {
        if !self.current_token_reported() {
            self.error_current(kind, message);
        }
        if self.at_skippable_member_junk() {
            self.bump();
            return false;
        }
        true
    }

    /// The interface/type-literal form of [`Self::recover_member_junk`],
    /// shared with the type-literal body parser (TS 1131).
    pub(super) fn recover_type_member_junk(&mut self) -> bool {
        self.recover_member_junk(
            SyntaxErrorKind::PropertyOrSignatureExpected,
            PROPERTY_OR_SIGNATURE_EXPECTED,
        )
    }

    /// Whether the token at the cursor can open a class/struct member
    /// (DevEco's `isClassMemberStart`).
    ///
    /// The reference peels modifier keywords first, then accepts `*`, a
    /// computed `[` name, a literal name and a plain identifier
    /// unconditionally; a *keyword* name is a member start only when a member
    /// continuation (`(` `<` `!` `:` `=` `?`) or an ASI boundary (`;`, `}`,
    /// end of file, or a line break) follows it. That is why
    /// `class A { if (x) {} }` is a method named `if`, `class A { return; }` a
    /// property named `return`, and `class A { return 1; }` member-start junk
    /// (TS 1068 on `return`, probed). A `(` is *not* a class member start:
    /// `class A { (v: string): number; }` reports TS 1068 there, while the
    /// same shape in an interface body is a call signature.
    fn at_member_item_start(&self) -> bool {
        if matches!(self.current().kind, TokenKind::At | TokenKind::Semi) {
            return true;
        }
        let mut offset = 0;
        // The reference keeps the last peeled modifier as the candidate name,
        // so `class A { export = 1 }` is still a member named `export`.
        let mut name = None;
        while self.nth_is_member_modifier(offset) {
            name = self.nth_text(offset);
            if self.nth_is_class_member_modifier(offset) {
                return true;
            }
            offset += 1;
        }
        // A static ETS `package` inside a member body is a member name, not a
        // package declaration. Without this arm the member-start junk path
        // ends the body and the enclosing declaration list reads the keyword
        // as a package declaration.
        if self.is_ets_static() && self.nth_word(offset, "package") {
            return true;
        }
        if self.nth_at(offset, TokenKind::Star) || self.nth_at(offset, TokenKind::LBracket) {
            return true;
        }
        if self.nth_is_name(offset) || self.nth_is_literal_member_name(offset) {
            name = self.nth_text(offset);
            offset += 1;
        }
        let Some(name) = name else {
            return false;
        };
        if !is_member_name_keyword(name) || matches!(name, "get" | "set") {
            return true;
        }
        match self.nth_kind(offset) {
            Some(
                TokenKind::LParen
                | TokenKind::Lt
                | TokenKind::Exclamation
                | TokenKind::Colon
                | TokenKind::Eq
                | TokenKind::Question
                // A `[` after the name is a member start whatever the name is
                // (`class A { if[1] = 2 }`, `class A { var[ ] }` and
                // `class A { constructor[ ] }` are all members, probed: the
                // reference reports the member tail's TS 1005 on the `[` and
                // keeps the group as the next member).
                | TokenKind::LBracket,
            ) => true,
            Some(TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof) | None => true,
            Some(_) => self.has_line_break_before(offset),
        }
    }

    /// Whether the token at the cursor can open an interface/type-literal
    /// member (DevEco's type-member start predicate).
    ///
    /// `(` `<` `get` `set` and a decorator open signatures directly; after
    /// modifier keywords and one name (or a computed `[` group) the next token
    /// must be a member continuation (`(` `<` `?` `:` `,`) or an ASI boundary.
    /// That is why `interface I { x; }` is a property signature while
    /// `interface I { x {} }`, `interface I { x = 1 }` and
    /// `interface I { x!: number }` report TS 1131 on the name (probed).
    pub(super) fn at_type_member_start(&self) -> bool {
        if self.at(TokenKind::At) {
            return true;
        }
        if matches!(self.current().kind, TokenKind::LParen | TokenKind::Lt)
            || self.at(TokenKind::Ident) && matches!(self.current_text(), "get" | "set")
        {
            return true;
        }
        let mut offset = 0;
        let mut consumed = false;
        while self.nth_is_member_modifier(offset) {
            consumed = true;
            offset += 1;
        }
        // See `at_member_item_start`: inside an interface or type literal a
        // static ETS `package` is a type-member name, never a package
        // declaration.
        if self.is_ets_static() && self.nth_word(offset, "package") {
            return true;
        }
        if self.nth_at(offset, TokenKind::LBracket) {
            return true;
        }
        if self.nth_is_name(offset) || self.nth_is_literal_member_name(offset) {
            consumed = true;
            offset += 1;
        }
        consumed && self.type_member_name_continues(offset)
    }

    fn type_member_name_continues(&self, offset: usize) -> bool {
        match self.nth_kind(offset) {
            Some(
                TokenKind::LParen
                | TokenKind::Lt
                | TokenKind::Question
                | TokenKind::Colon
                | TokenKind::Comma,
            ) => true,
            Some(TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof) | None => true,
            Some(_) => self.has_line_break_before(offset),
        }
    }

    /// Whether the token `offset` tokens ahead is a modifier keyword inside a
    /// member body. The reference's `isModifierKind` set, which includes the
    /// contextual `in` (`class A { in y = 1 }` is a property `y` with an `in`
    /// modifier, while `in x = 1;` at module level is an expression, probed).
    fn nth_is_member_modifier(&self, offset: usize) -> bool {
        self.nth_text(offset).is_some_and(|word| {
            if self.is_ets_static() {
                is_ets_static_member_modifier_keyword(word)
            } else {
                is_member_modifier_keyword(word)
            }
        })
    }

    /// Whether the token `offset` tokens ahead is a modifier that is a member
    /// start on its own (the reference's `isClassMemberModifier`):
    /// `static`/`public`/`private`/`protected`/`readonly`/`override`/
    /// `accessor`.
    fn nth_is_class_member_modifier(&self, offset: usize) -> bool {
        self.nth_text(offset).is_some_and(|word| {
            if self.is_ets_static() {
                is_ets_static_class_member_modifier_keyword(word)
            } else {
                is_class_member_modifier_keyword(word)
            }
        })
    }

    /// Whether the token at the cursor is a literal member name. DevEco
    /// probes: `class A { 'x': number }`, `class A { 'a-b'(): void }`,
    /// `class A { 1: number }`, `class A { 0x10: number }` and
    /// `class A { 1.5 }` are properties/methods named by the literal with
    /// zero diagnostics, while bigint (`class A { 1n }`) and template
    /// (`` class A { `x` } ``) names report TS 1068 and end the body.
    pub(super) fn at_literal_member_name(&self) -> bool {
        matches!(self.current().kind, TokenKind::String | TokenKind::Number)
    }

    pub(super) fn nth_is_literal_member_name(&self, offset: usize) -> bool {
        matches!(
            self.nth_kind(offset),
            Some(TokenKind::String | TokenKind::Number)
        )
    }

    /// Tokens the reference consumes as member-start junk after the TS 1068
    /// (class/struct) or TS 1131 (interface) report, continuing the body:
    /// everything that cannot itself start a statement or declaration, so the
    /// enclosing list would make no progress on it. DevEco probes: the comma
    /// and equals of the recovered member shapes, the closers of a stray
    /// group, and the `:` `?` `=>` `else` `case` `extends` `.` `...` `?.`
    /// families all keep the following member inside the body with exactly one
    /// report each, while `{`, operators and expression-starting literals end
    /// it.
    fn at_skippable_member_junk(&self) -> bool {
        matches!(
            self.current().kind,
            TokenKind::Comma
                | TokenKind::Eq
                | TokenKind::RParen
                | TokenKind::RBracket
                | TokenKind::Colon
                | TokenKind::Question
                | TokenKind::Arrow
                | TokenKind::Dot
                | TokenKind::QuestionDot
                | TokenKind::Ellipsis
        ) || matches!(self.current_text(), "else" | "case" | "extends")
    }

    fn at_module_only_declaration(&self) -> bool {
        self.word("export")
            || self.word("import")
                && !matches!(self.nth_kind(1), Some(TokenKind::LParen | TokenKind::Dot))
    }

    /// Whether `context` is a body whose members are declarations rather
    /// than statements (class/struct and interface bodies). The dispatch
    /// below is member-only for these contexts.
    fn member_position(context: ItemContext) -> bool {
        matches!(context, ItemContext::Member | ItemContext::TypeMember)
    }

    /// Parse one item/statement, one budget unit deeper.
    ///
    /// This is the entry point of the *unbraced* statement cycle
    /// (`if (a) if (b) … x;`) as well as of every list element, so it is
    /// guarded even though most calls also pass through
    /// [`State::parse_items`].
    pub(super) fn parse_item(&mut self, context: ItemContext) -> Option<Item> {
        if self.enter_production().is_err() {
            return None;
        }
        let item = self.parse_item_body(context);
        self.leave_production();
        item
    }

    fn parse_item_body(&mut self, context: ItemContext) -> Option<Item> {
        let marker = self.start_node();
        let item = self.parse_item_inner(context);
        if let Some(item) = &item {
            if item.kind == ItemKind::Statement {
                // Every statement kind except a bare block already completed
                // its own CST node (`ExpressionStatement`, `IfStatement`,
                // `ReturnStatement`, ...). Completing the item wrapper too
                // would double-nest each statement under an extra
                // `ExpressionStatement` layer (plan §7.9 item 3), so the
                // wrapper is dropped and the statement's own node stands
                // alone. Blocks keep the wrapper — it *is* the block's
                // `BlockStatement` node.
                self.abandon_node(marker);
            } else {
                self.complete_node(marker, syntax_kind(item.kind));
            }
        } else {
            self.abandon_node(marker);
        }
        item
    }

    fn parse_item_inner(&mut self, context: ItemContext) -> Option<Item> {
        let start = self.start();
        // A package declaration is accepted only as the first token of the
        // declaration. Reading it before decorators, `export` and the modifier
        // run is what keeps `export package x;`, `@A package y;` and
        // `declare package z;` out of the accepted grammar; those forms are
        // reported below when the keyword is reached with a prefix.
        if !Self::member_position(context) && self.is_ets_static() && self.word("package") {
            return Some(self.parse_package_declaration(start, context));
        }
        if self.at(TokenKind::At) && self.nth_word(1, "interface") {
            if !self.is_ets_static() {
                self.require_feature(
                    SyntaxFeature::AnnotationDeclaration,
                    "annotation declarations require the ArkTS syntax feature",
                );
            }
            return self.parse_annotation_declaration(start, context);
        }
        let decorators = self.parse_decorators();
        let decorated_start = decorators
            .first()
            .map_or(start, |decorator| decorator.range.start());
        // A decorated annotation declaration (`@Retention("SOURCE")
        // @interface Mark`) reaches `@interface` only after its decorators.
        if self.is_ets_static() && self.at(TokenKind::At) && self.nth_word(1, "interface") {
            let mut item = self.parse_annotation_declaration(start, context)?;
            item.decorators = decorators;
            return Some(item);
        }

        let mut is_export = false;
        // `export` is a member modifier with the same lookahead as the other
        // contextual keywords (DevEco probe: `class A { export static x = 1 }`
        // is a property `x` with the export modifier, while
        // `class A { export = 1 }` / `class A { export() {} }` /
        // `interface I { export: number }` declare members named `export`).
        // At module/block level the keyword always opens the export forms.
        if self.word("export") && (!Self::member_position(context) || self.nth_starts_member(1)) {
            is_export = true;
            self.bump();
            if self.word("type")
                && matches!(self.nth_kind(1), Some(TokenKind::Star | TokenKind::LBrace))
            {
                self.bump();
                return Some(self.parse_export(decorated_start));
            }
            if self.at(TokenKind::Star) || self.at(TokenKind::LBrace) {
                return Some(self.parse_export(decorated_start));
            }
            if self.word("default") {
                self.bump();
            }
            if self.at(TokenKind::Eq) {
                return self.parse_export_assignment(decorated_start, decorators);
            }
        }
        if is_export
            && self.is_ets_static()
            && self.at(TokenKind::At)
            && self.nth_word(1, "interface")
        {
            let mut item = self.parse_annotation_declaration(start, context)?;
            item.is_export = true;
            item.decorators = decorators;
            return Some(item);
        }
        let modifier_start = self.cursor;
        while self.current_is_modifier(context) {
            self.bump();
        }
        let modifier_end = self.cursor;

        // A class/struct/interface body holds **members**, not declarations:
        // the member-start lookahead that admitted this element
        // ([`Self::at_member_item_start`] / [`Self::at_type_member_start`])
        // already decided that the keyword here is a member name, so the
        // declaration forms below must not claim it. DevEco 26.0.0.821 probes
        // (parse-only): `class A { class: number }`, `class A { struct: number }`,
        // `class A { enum: number }`, `class A { namespace: number }`,
        // `class A { module: number }`, `class A { import: number }`,
        // `class A { function: number }` and `class A { const: number }` — and
        // the same eight shapes in an `interface` body — are members **named by
        // the keyword** with zero parse diagnostics. Whether a keyword opens a
        // declaration here is the lookahead's answer, not this dispatch's:
        // `class A { class {} }` stays member-start junk because `{` is not a
        // member continuation. `constructor` is the one member-position keyword
        // with a shape of its own and keeps it (TS 1005 `'(' expected.`), which
        // the member chain below owns.
        let member_only = Self::member_position(context);
        // Reaching `package` here means decorators, `export` or a modifier
        // preceded it: a bare package declaration returned above. Only the
        // bare form is a declaration, so report the prefix; the declaration is
        // still parsed for recovery and never becomes exported.
        let prefixed_package = !member_only && self.is_ets_static() && self.word("package");
        if prefixed_package {
            self.errors.push(SyntaxError::with_kind(
                self.current().range,
                SyntaxErrorKind::EtsPackagePrefixed,
                "A package declaration cannot have decorators, export or modifiers in static ETS",
            ));
        }
        let item = if prefixed_package {
            Some(self.parse_package_declaration(decorated_start, context))
        } else if !member_only
            && self.word("import")
            && !matches!(self.nth_kind(1), Some(TokenKind::LParen | TokenKind::Dot))
        {
            self.parse_import(decorated_start)
        } else if self.word("const")
            // `const` is a member modifier in the member-start *lookahead*
            // ([`Self::at_member_item_start`] peels it), so in a **class/struct**
            // body it keeps the declaration shape only while a binding name
            // follows it (`class A { const x = 1 }` is one member named `x`).
            // Otherwise it is the member name itself: `class A { const: number }`,
            // `class A { const = 1 }`, `class A { const() {} }`,
            // `class A { const; }` and `class A { const }` are all members
            // named `const` with zero parse diagnostics in the reference probe.
            // `let` and `var` are never modifiers: in a member body they are
            // always the name (`class A { var; }`, `class A { let = 1 }`,
            // `class A { var() {} }`, `class A { let<T>() {} }`, probed), and
            // the member-start lookahead rejects a following binding name
            // (`class A { var x = 1 }` is member-start junk).
            //
            // A **type body** (interface) is different: the reference does not
            // peel `const` there, so the keyword is an unannotated member named
            // `const` and the token behind it reports. DevEco 26.0.0.851 probe,
            // `compilerSha256` a5edb97f…d514 (customized TypeScript 4.9.5, ETS):
            // `interface I { const c: number; c: number; }` parses as members
            // `const` [14,19), `c` [20,30) and `c` [31,41) with parse
            // `1005 [20,21) "';' expected."`, and its checker adds
            // `7008 [14,19) "Member 'const' implicitly has an 'any' type."`
            // plus `2300 [20,21)`/`2300 [31,32)`. Reading it as a `const`
            // declaration here swallowed the whole `const c: number;`, so the
            // first `c` member and both 2300 records disappeared.
            && (!Self::member_position(context)
                || context != ItemContext::TypeMember && self.nth_starts_member(1))
        {
            // `const enum E { … }` is the reference's **single**
            // `EnumDeclaration` whose `ConstKeyword` is `const` as a modifier,
            // in both spellings (`const enum E { A }` and `const\nenum E { A }`).
            // Leaving it to `parse_variable` reads `enum` as a declarator name
            // in the same-line form (zero declarators after a line break) and
            // reports two phantom TS 1005 `',' expected.` diagnostics — issue
            // The `const`-as-modifier reading is not restricted to the
            // same line: the reference's lookahead ignores line breaks here.
            // The route stays outside member bodies, where `const` is the
            // member's own name or a modifier with member syntax behind it
            // (`class A { const enum E { A } }` is not one declaration in the
            // reference).
            if !Self::member_position(context) && self.nth_word(1, "enum") {
                self.bump();
                self.parse_body_declaration(decorated_start, ItemKind::Enum, &decorators)
            } else {
                self.parse_variable(decorated_start, Self::member_position(context))
            }
        } else if !Self::member_position(context) && matches!(self.current_text(), "let" | "var") {
            self.parse_variable(decorated_start, false)
        } else if !member_only && self.word("function") {
            self.parse_function(decorated_start, None, &decorators)
        } else if let Some(kind) = self.declaration_kind().filter(|_| !member_only) {
            if kind == ItemKind::Struct && !self.is_ets_static() {
                self.require_feature(
                    SyntaxFeature::StructDeclaration,
                    "struct declarations require the ArkTS syntax feature",
                );
            }
            self.parse_body_declaration(decorated_start, kind, &decorators)
        } else if self.word("type") && !member_only {
            // A type alias is a *statement* form: it can only appear where the
            // statement list parses declarations (module, namespace, block). A
            // class/struct/interface body has no type aliases, so a member
            // named `type` is dispatched by the ordinary member continuation
            // below (`type: string` a field, `type() {}` a method) exactly like
            // every other keyword member name. Consuming it here first is what
            // reported `expected '=' in type alias` on
            // `interface I { type: TextDecorationType }` and
            // `class C { private type?: T }` (DevEco probe: all three of
            // `class A { type: number }`, `struct S { type: string = '' }` and
            // `interface I { type: number }` are clean members, while
            // `class A { type Alias = string }` is member-start junk whose
            // alias is re-parsed as a sibling, probed).
            self.parse_type_alias(decorated_start)
        } else if Self::member_position(context) && self.starts_method() {
            self.parse_function(decorated_start, Some(ItemKind::Function), &decorators)
        } else if Self::member_position(context) && self.is_call_or_construct_signature() {
            // `(value: string): number;` call signature / `new (...): T;`
            // construct signature member: the head group and optional
            // return type are consumed structurally (positive corpus
            // `constructor-and-call-types`).
            self.parse_call_signature_member(decorated_start)
        } else if Self::member_position(context)
            && self.at(TokenKind::LBracket)
            && (self.nth_is_name(1) && self.nth_at(2, TokenKind::Colon)
                // An empty group is the reference's parameter-less
                // `IndexSignature` (`class A { []: number }` /
                // `class A { [ ]: number }` parse with zero diagnostics).
                || self.nth_at(1, TokenKind::RBracket))
        {
            // Member-position index signature (`readonly [key: string]:
            // number;` — the modifier loop already consumed `readonly`).
            // Previously the bracket group was swallowed as statement
            // remainder; the ASI statement terminator now surfaces it.
            self.parse_member_index_signature(decorated_start)
        } else if Self::member_position(context)
            && self.word("constructor")
            // A bare `constructor` (no parameter list) is the reference's
            // `Constructor` node with TS 1005 "'(' expected." anchored on the
            // token after the name (`class A { constructor }` reports at the
            // `}`); a real `constructor(...)` head stays a method.
            && !matches!(self.nth_kind(1), Some(TokenKind::LParen | TokenKind::Lt))
        {
            self.parse_constructor_member(decorated_start)
        } else if Self::member_position(context)
            && (self.at_name() || self.at_literal_member_name() || self.at(TokenKind::LBracket))
        {
            // Every name at member position declares a member: class, struct
            // and interface bodies hold no statements, so `class A { x }`,
            // `struct S { static }`, `interface I { x }`, the reserved-word
            // names (`if`, `return`, `new`, `export`), literal names
            // (`'x'`, `1`, `0x10`) and computed groups (closed or not) are all
            // fields (DevEco probe: each is a `PropertyDeclaration`/
            // `PropertySignature` with zero diagnostics, the literal text
            // being the name). The field tail owns the recovery.
            self.parse_field(decorated_start, context == ItemContext::TypeMember)
        } else {
            self.parse_statement(decorated_start, context != ItemContext::Module)
        };

        // A class declaration in static ETS accepts `declare`, `abstract`,
        // `final` and the export modifiers; every other modifier is reported.
        if self.is_ets_static()
            && item
                .as_ref()
                .is_some_and(|item| item.kind == ItemKind::Class)
        {
            self.report_disallowed_class_modifiers(modifier_start, modifier_end);
        }
        item.map(|mut item| {
            if item.kind == ItemKind::Package {
                // A package declaration is never an exported declaration and
                // carries no decorators, even when malformed input put those
                // prefixes in front of it (reported as `EtsPackagePrefixed`).
                item.is_export = false;
            } else {
                item.is_export = is_export;
                item.decorators = decorators;
            }
            item
        })
    }

    /// Parse a static ETS package declaration: `package a.b;`.
    ///
    /// The declaration is accepted at the top level and inside a namespace
    /// and reports [`SyntaxErrorKind::EtsPackageNotTopLevel`] in any other
    /// declaration list. A `package` keyword inside a class/struct/interface
    /// or type-literal member body never reaches this production: the
    /// member-start lookahead reads it as that body's member name, so it
    /// cannot escape the body as a declaration. A package in a namespace is
    /// accepted as a package-level declaration.
    ///
    /// The name is a dotted run of ordinary identifiers; a private name
    /// (`package #x;`) is not one. Package identity and resolution belong to
    /// the static binder, not this layer.
    fn parse_package_declaration(&mut self, start: TextSize, context: ItemContext) -> Item {
        let keyword = self.current().range;
        if !matches!(context, ItemContext::Module | ItemContext::Namespace) {
            self.errors.push(SyntaxError::with_kind(
                keyword,
                SyntaxErrorKind::EtsPackageNotTopLevel,
                "Package declarations are only allowed at the top level or in a namespace in static ETS",
            ));
        }
        self.bump();
        let mut name = String::new();
        let mut name_range = None;
        if self.at(TokenKind::Ident) {
            let first = self.current().range.start();
            let mut end = self.current().range.end();
            name.push_str(self.current_text());
            self.bump();
            while self.at(TokenKind::Dot) {
                self.bump();
                if !self.at(TokenKind::Ident) {
                    self.error_current(SyntaxErrorKind::IdentifierExpected, "Identifier expected.");
                    if self.at(TokenKind::PrivateIdent) {
                        self.bump();
                    }
                    break;
                }
                name.push('.');
                name.push_str(self.current_text());
                end = self.current().range.end();
                self.bump();
            }
            name_range = Some(TextRange::new(first, end));
        } else {
            self.error_current(SyntaxErrorKind::IdentifierExpected, "Identifier expected.");
            if self.at(TokenKind::PrivateIdent) {
                self.bump();
            }
        }
        self.finish_simple_statement();
        Item {
            kind: ItemKind::Package,
            name: (!name.is_empty()).then_some(name),
            name_range,
            range: TextRange::new(start, self.previous_end()),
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

    /// Report the modifiers a static ETS class declaration does not accept.
    ///
    /// The class rule allows `declare`, `abstract`, `final` and the export
    /// modifiers (the latter are recorded separately, not in this token run);
    /// every other modifier is `ets_modifier_not_allowed` on "a class".
    fn report_disallowed_class_modifiers(&mut self, start: usize, end: usize) {
        for index in start..end {
            let Some(token) = self.tokens.get(index) else {
                break;
            };
            let modifier = self.token_text(token);
            if matches!(modifier, "declare" | "abstract" | "final") {
                continue;
            }
            self.errors.push(SyntaxError::with_kind(
                token.range,
                SyntaxErrorKind::EtsModifierNotAllowed,
                format!("The '{modifier}' modifier is not allowed on a class in static ETS"),
            ));
        }
    }

    /// `export = <expression>;` (the TypeScript `ExportAssignment` written
    /// with `=`; module elements, so it is accepted in namespace bodies and
    /// blocks too).
    ///
    /// DevEco 26.0.0.821 probe (customized TypeScript 4.9.5, ETS,
    /// parse-only): the node parses with **zero parse diagnostics** — the
    /// ESNext checker reports TS 1203 later — and its expression is the
    /// ordinary assignment-level expression grammar. `export =` with no
    /// expression reports TS 1109 anchored on the token that cannot start one
    /// (zero-width at end of file), a line-break-separated declaration stays a
    /// sibling, and a same-line junk token gets TS 1005 `';' expected.` while
    /// the assignment ends at its expression (`export = 1, 2;` reports on the
    /// comma, `export = f const after = 1;` on the `const`). The statement
    /// list re-parses whatever follows as the next item, so no sibling is
    /// swallowed.
    fn parse_export_assignment(
        &mut self,
        start: TextSize,
        decorators: Vec<Decorator>,
    ) -> Option<Item> {
        self.bump();
        if self.at_export_assignment_boundary() || self.parse_expression_bp(2).is_none() {
            // TS 1109 "Expression expected." on the token that cannot start
            // the expression; the token itself is not consumed.
            self.expected_expression();
        }
        self.finish_simple_statement();
        Some(Item {
            kind: ItemKind::ExportAssignment,
            name: None,
            name_range: None,
            range: TextRange::new(start, self.previous_end()),
            body_range: None,
            // The item is returned directly rather than through the
            // `is_export`/`decorators` mapping at the end of
            // `parse_item_inner`: `export` is part of the construct, and a
            // leading decorator (which the reference keeps on the node) was
            // already parsed into `decorators`.
            is_export: true,
            decorators,
            members: Vec::new(),
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        })
    }

    /// Whether the token at the cursor cannot start the export assignment's
    /// expression and already belongs to the next statement:
    /// [`Self::at_expression_terminator`] covers `;`, `}`, end of file, and a
    /// line-break-preceded declaration, and the reference additionally anchors
    /// TS 1109 on a statement keyword spelled on the same line (`export =
    /// const x = 1;` reports on the whole `const` token and keeps `const x =
    /// 1;` as a sibling). `let` is deliberately absent: the reference reads it
    /// as an identifier and reports the missing `;` after it, which
    /// [`Self::finish_simple_statement`] reproduces.
    fn at_export_assignment_boundary(&self) -> bool {
        self.at_expression_terminator()
            || self.at(TokenKind::Ident)
                && matches!(
                    self.current_text(),
                    "break"
                        | "case"
                        | "catch"
                        | "const"
                        | "continue"
                        | "debugger"
                        | "default"
                        | "do"
                        | "else"
                        | "enum"
                        | "export"
                        | "extends"
                        | "finally"
                        | "for"
                        | "if"
                        | "return"
                        | "switch"
                        | "throw"
                        | "try"
                        | "var"
                        | "while"
                        | "with"
                )
    }

    fn parse_decorators(&mut self) -> Vec<Decorator> {
        let mut decorators = Vec::new();
        while self.at(TokenKind::At) {
            // `@interface` opens an annotation declaration, not one more
            // decorator. Stop before it so a decorated declaration such as
            // `@Retention("SOURCE") @interface Mark` keeps its declaration
            // head after the decorator list.
            if self.is_ets_static() && self.nth_word(1, "interface") {
                break;
            }
            let start = self.start();
            // Static ETS annotation uses are structured nodes so their
            // arguments can be validated after the tree exists. The ordinary
            // grammars keep the historical flat token run.
            let marker = self.is_ets_static().then(|| self.start_node());
            self.bump();
            let name = if self.at(TokenKind::Ident) {
                let name = self.current_text().to_string();
                self.bump();
                name
            } else {
                self.error_current(SyntaxErrorKind::UnexpectedToken, "expected decorator name");
                String::new()
            };
            if self.at(TokenKind::LParen) {
                if self.is_ets_static() {
                    // Annotation arguments are validated as constant shapes,
                    // never as scopes of their own. A malformed arrow or class
                    // value therefore must not leak its body items into the
                    // enclosing declaration.
                    self.push_nested_body_frame();
                    self.bump();
                    while !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
                        if self.parse_expression_bp(2).is_none() {
                            self.expected_expression();
                            break;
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
                        self.error_current(SyntaxErrorKind::LexTokenExpected, "')' expected.");
                    }
                    self.pop_nested_body_frame();
                } else {
                    self.skip_balanced(
                        TokenKind::LParen,
                        TokenKind::RParen,
                        SyntaxErrorKind::MissingParen,
                    );
                }
            }
            if let Some(marker) = marker {
                self.complete_node(marker, super::SyntaxKind::Decorator);
            }
            decorators.push(Decorator {
                name,
                range: TextRange::new(start, self.previous_end()),
            });
        }
        decorators
    }

    fn parse_annotation_declaration(
        &mut self,
        start: TextSize,
        context: ItemContext,
    ) -> Option<Item> {
        let at = self.current().range;
        let interface = self.tokens.get(self.cursor + 1).map(|token| token.range);
        if self.is_ets_static()
            && let Some(interface) = interface
        {
            let gap = TextRange::new(at.end(), interface.start());
            if gap.start() < gap.end() {
                self.errors.push(SyntaxError::with_kind(
                    gap,
                    SyntaxErrorKind::EtsAnnotationWhitespace,
                    "Whitespace is not allowed between `@` and `interface`",
                ));
            }
            if context != ItemContext::Module {
                self.errors.push(SyntaxError::with_kind(
                    TextRange::new(start, interface.end()),
                    SyntaxErrorKind::EtsAnnotationNotTopLevel,
                    "Annotation declarations are only allowed at the top level",
                ));
            }
        }
        self.bump();
        self.bump();
        Some(self.parse_named_body_declaration(
            start,
            ItemKind::Annotation,
            BodyHeader::Declaration,
            &[],
        ))
    }

    /// Whether the `type` token at the cursor is an import clause's *modifier*
    /// (`import type X from …`, `import type { A } from …`,
    /// `import type * as ns from …`) rather than the clause's own default
    /// binding.
    ///
    /// The reference's disambiguation (r551/r578 `parseImportDeclaration`):
    /// `type` is the modifier exactly when the clause continues after it with
    /// the rest of a clause — a `{`, a `*`, or a *binding identifier* that is
    /// not `from`. A reserved word cannot begin a binding, so it is not a
    /// continuation: `import type` at a newline before `export`/`const`/… is
    /// the reference's recovered `ImportEqualsDeclaration` (1005 `'=' expected`)
    /// with `type` as its name, and the following statement stays its own item
    /// — without the guard the keyword was read as the clause's default name
    /// and the whole declaration was swept into the import (probed: both
    /// installs reject exactly `break`/`case`/…/`with` and accept every other
    /// word, contextual keywords such as `let`/`type`/`as` included).
    /// `import type from './x'` and `import type, { a } from './x'` therefore
    /// bind a default named `type`, which keeps the modifier's spelling
    /// available as an ordinary binding name.
    ///
    /// The shape test is [`import_type_modifier`], shared with the two
    /// import-clause readers above this layer (`analysis/item_tree.rs`,
    /// `analysis/module_graph.rs`), which used to carry a weaker copy of it.
    /// Both sides pass [`can_start_binding`], so the reserved-word guard below
    /// is applied by every caller and the three answers cannot drift.
    fn at_import_type_modifier(&self) -> bool {
        self.at(TokenKind::Ident)
            && self.current_text() == "type"
            && import_type_modifier(self.nth_kind(1).zip(self.nth_text(1)), can_start_binding)
    }

    /// Whether the `type` token at the cursor is one **named element's** inline
    /// type-only modifier (`import { type X }`, `export { X, type Y as Z }`)
    /// rather than the element's name `type`.
    ///
    /// The decision is [`inline_type_modifier`], the same function
    /// `analysis/item_tree.rs`'s named-list clause walks use, so the outline
    /// and the bindings cannot disagree about which elements a `type` token
    /// belongs to. The token stream is this parser's own lookahead
    /// ([`State::nth_kind`]/[`State::nth_text`]): the tokens after `type`, in
    /// order, up to the `,`/`}`/end of file that ends the element — the
    /// boundary the helper reads as `None`.
    fn at_inline_type_modifier(&self) -> bool {
        self.at(TokenKind::Ident)
            && self.current_text() == "type"
            && inline_type_modifier(|offset| {
                let index = offset + 1;
                match self.nth_kind(index) {
                    None | Some(TokenKind::Comma | TokenKind::RBrace | TokenKind::Eof) => None,
                    Some(kind) => self.nth_text(index).map(|text| (kind, text)),
                }
            })
    }

    /// The `import` clause (`R1-TYPE-ONLY-IMPORT-EDGE`): the optional `type`
    /// modifier, one default/named/namespace binding group, and the specifier.
    ///
    /// `import type X from '…'` is legal TypeScript — the reference parses it
    /// as an `ImportDeclaration` with `importClause.isTypeOnly: true`, names it
    /// `X` and records the specifier, with **no** syntactic diagnostic — so the
    /// modifier is consumed as part of the clause header and the outline
    /// records no malformed-import error for it. Leaving the modifier in the
    /// name slot is what used to cost the whole clause its specifier: the
    /// loader reads a clause's specifier from this outline
    /// ([`Item::module_specifier`]), so the form contributed no closure edge
    /// at all.
    fn parse_import(&mut self, start: TextSize) -> Option<Item> {
        self.bump();
        let mut names = Vec::new();
        let mut name_range = None;
        let mut specifier = None;
        let mut malformed = false;

        if self.at(TokenKind::String) {
            specifier = Some(self.string_value());
            self.bump();
        } else {
            if self.at_import_type_modifier() {
                // The modifier binds nothing: the clause's own default (or the
                // named list, or the namespace binding) follows it.
                self.bump();
            }
            if self.at(TokenKind::Ident) {
                name_range = Some(self.current().range);
                names.push(self.current_text().to_string());
                self.bump();
                if self.at(TokenKind::Comma) {
                    self.bump();
                }
            }
            if self.at(TokenKind::Star) {
                self.bump();
                if self.word("as") {
                    self.bump();
                    if self.at(TokenKind::Ident) {
                        names.push(self.current_text().to_string());
                        self.bump();
                    } else {
                        malformed = true;
                    }
                } else {
                    malformed = true;
                }
            } else if self.at(TokenKind::LBrace) {
                self.bump();
                while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
                    // An inline `type` narrows this element alone, so it is
                    // consumed here: it is never a binding name and never a
                    // malformed-import report (the reference accepts
                    // `import { type X }` with no diagnostic).
                    if self.at_inline_type_modifier() {
                        self.bump();
                    }
                    if self.at(TokenKind::Ident) {
                        names.push(self.current_text().to_string());
                        self.bump();
                        if self.word("as") {
                            self.bump();
                            if self.at(TokenKind::Ident) {
                                names.push(self.current_text().to_string());
                                self.bump();
                            } else {
                                malformed = true;
                            }
                        }
                    } else {
                        malformed = true;
                        self.bump();
                    }
                    if self.at(TokenKind::Comma) {
                        self.bump();
                    } else if !self.at(TokenKind::RBrace) {
                        malformed = true;
                    }
                }
                if self.at(TokenKind::RBrace) {
                    self.bump();
                } else {
                    malformed = true;
                }
            }
            if self.word("from") {
                self.bump();
                if self.at(TokenKind::String) {
                    specifier = Some(self.string_value());
                    self.bump();
                } else {
                    malformed = true;
                }
            } else {
                malformed = true;
            }
        }
        let end = self.finish_statement(false);
        if malformed || specifier.is_none() {
            self.errors.push(SyntaxError::with_kind(
                TextRange::new(start, end),
                SyntaxErrorKind::MalformedImport,
                "malformed import declaration",
            ));
        }
        Some(Item {
            kind: ItemKind::Import,
            name: names.first().cloned(),
            name_range,
            range: TextRange::new(start, end),
            body_range: None,
            is_export: false,
            decorators: Vec::new(),
            members: Vec::new(),
            import_names: names,
            export_names: Vec::new(),
            module_specifier: specifier,
            signature: None,
        })
    }

    fn parse_export(&mut self, start: TextSize) -> Item {
        let mut names = Vec::new();
        let mut specifier = None;
        let mut malformed = false;
        if self.at(TokenKind::Star) {
            self.bump();
        } else if self.at(TokenKind::LBrace) {
            self.bump();
            while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
                // The export list's inline `type` is the same element-level
                // modifier the import list uses (`export { type X }`), so it
                // is consumed here and never becomes an exported name.
                if self.at_inline_type_modifier() {
                    self.bump();
                }
                if self.at(TokenKind::Ident) {
                    names.push(self.current_text().to_string());
                    self.bump();
                    if self.word("as") {
                        self.bump();
                        if self.at(TokenKind::Ident) {
                            names.push(self.current_text().to_string());
                            self.bump();
                        } else {
                            malformed = true;
                        }
                    }
                } else {
                    malformed = true;
                    self.bump();
                }
                if self.at(TokenKind::Comma) {
                    self.bump();
                } else if !self.at(TokenKind::RBrace) {
                    malformed = true;
                }
            }
            if self.at(TokenKind::RBrace) {
                self.bump();
            } else {
                malformed = true;
            }
        }
        if self.word("from") {
            self.bump();
            if self.at(TokenKind::String) {
                specifier = Some(self.string_value());
                self.bump();
            } else {
                malformed = true;
            }
        }
        let end = self.finish_statement(false);
        if malformed || (names.is_empty() && specifier.is_none()) {
            self.errors.push(SyntaxError::with_kind(
                TextRange::new(start, end),
                SyntaxErrorKind::MalformedExport,
                "malformed export declaration",
            ));
        }
        Item {
            kind: ItemKind::Export,
            name: None,
            name_range: None,
            range: TextRange::new(start, end),
            body_range: None,
            is_export: true,
            decorators: Vec::new(),
            members: Vec::new(),
            import_names: Vec::new(),
            export_names: names,
            module_specifier: specifier,
            signature: None,
        }
    }

    /// A token that can end the declarator/binding-element list the
    /// recovery stopped at: the separators, the closer, end of file, or a
    /// line-break-preceded strong declaration (the module-only boundary).
    fn at_binding_list_end(&self) -> bool {
        matches!(
            self.current().kind,
            TokenKind::Semi
                | TokenKind::Comma
                | TokenKind::RBrace
                | TokenKind::RBracket
                | TokenKind::RParen
                | TokenKind::Eof
        ) || self.starts_strong_declaration() && self.has_line_break_before_current()
    }

    /// Parse the binding target of one declarator: the binding pattern,
    /// the definite-assignment `!`, and the type annotation. Shared by
    /// variable declarations and for-head declarations. The pattern leaves
    /// (`{ x, y: z }` → `x`, `z`) are returned so the declarator item can
    /// record them as the binding targets the binder binds; an identifier
    /// binding answers an empty list (its own name is the target).
    pub(super) fn parse_declarator_prefix(
        &mut self,
        names: &mut Vec<(String, TextRange)>,
    ) -> (Binding, Vec<(String, TextRange)>) {
        let mut targets = Vec::new();
        let binding = self.parse_binding_inner(
            names,
            &mut targets,
            BindingNameRecovery::ContinueDeclaratorList,
        );
        // The definite-assignment `!` follows the reference's
        // `parseVariableDeclaration`, which reads it only when
        // `!scanner.hasPrecedingLineBreak()`: after a line break the `!` opens
        // the next statement instead (`let a` / newline / `!b`;,
        // DevEco probes `no-init-newline-bang`, `no-init-newline-plusplus`).
        if self.at(TokenKind::Exclamation) && !self.has_line_break_before_current() {
            self.bump();
        }
        if self.at(TokenKind::Colon) {
            self.parse_type_annotation();
        }
        (binding, targets)
    }

    /// A declarator item: the single-name binding the parser recorded, with
    /// one named leaf member per destructuring target (`{ a, b: c }` binds
    /// `a` and `c`). The binder binds the declarator's own name and its leaf
    /// targets alike (gap plan §7 item 3 pattern coverage); the leaves also
    /// give the outline the destructured names it previously dropped. An
    /// identifier binding takes no leaf members — its own name is its single
    /// target.
    pub(super) fn declarator_item(
        kind: ItemKind,
        range: TextRange,
        binding: &Binding,
        targets: Vec<(String, TextRange)>,
    ) -> Item {
        let mut item = Item::binding_leaf(kind, range, binding);
        if binding.kind != BindingKind::Identifier {
            item.members = targets
                .into_iter()
                .map(|(name, name_range)| Item::named_leaf(kind, name_range, name, name_range))
                .collect();
        }
        item
    }

    fn parse_variable(&mut self, start: TextSize, nested: bool) -> Option<Item> {
        let kind = match self.current_text() {
            "const" => ItemKind::Const,
            "let" => ItemKind::Let,
            _ => ItemKind::Var,
        };
        self.bump();
        let mut name = None;
        let mut name_range = None;
        // Fresh per declaration statement: every declarator of this one
        // declaration shares the vec, but it never leaks across statements
        // or into other scopes (see `diagnose_duplicate_binding_names`).
        let mut binding_names = Vec::new();
        // One item per declarator (gap plan §7 item 3): the binder and the
        // outline bind every declarator name, not only the first.
        let mut declarators = Vec::new();
        // Whether the list stopped at `isVariableDeclaratorListTerminator`'s
        // **automatic-semicolon-insertion** arm (a line break before the
        // current token) rather than at a `;` / `}` / end of file. The
        // declaration then ends at the previous token and the following
        // statement is left for the statement list.
        let mut asi_terminated = false;
        loop {
            // The reference's `isListTerminator` stops the list at a separator
            // or closer instead of starting another declarator, and its
            // `isVariableDeclaratorListTerminator` also stops at an `=>`
            // ("ERROR RECOVERY TWEAK … we've got an arrow function here").
            // Only the end of file and the arrow are applied here: the `;`/`}`
            // arm changes the recovery of the abandoned-annotation cells
            // pinned by `array_type_annotation` (`let x: { v: number }[]];`,
            // `let x2: (keyof { v: number });`), where this stage's extra
            // TS 1134 is a registered pre-existing divergence.
            // The arrow arm keeps an abandoned arrow initializer's declarator
            // list from fabricating declarators out of its body
            // (`let f = (): (A | B) => 1;` keeps the two reports of the
            // pre-existing parenthesised-return-type false positive). The
            // first declarator keeps its own recovery (`const 123abc = 1;`
            // reports TS 1134).
            if !declarators.is_empty() && (self.at(TokenKind::Eof) || self.at(TokenKind::Arrow)) {
                break;
            }
            // The reference tests `isListElement` before
            // `isVariableDeclaratorListTerminator` for **every** element, the
            // first one included, and the terminator's first arm is
            // `canParseSemicolon()` — a line break ends the list. A token that
            // cannot start a binding name (and is not one of the `;`/`}`/end
            // of file cases the recovery below keeps verbatim) therefore ends
            // a *zero-declarator* list silently, and stays for the enclosing
            // statement list.
            //
            // "Can start a binding name" is the scanner's `isIdentifier()`,
            // **not** this layer's `at_name()`: every word is an `Ident` token
            // here, while the reference's scanner gives each reserved word its
            // own keyword token. A reserved word after a line break therefore
            // ends the zero-declarator list (`var\nfunction f() {}` → `var`
            // alone, then an independent `FunctionDeclaration`), while the
            // contextual words the scanner keeps as identifiers
            // (`interface`/`namespace`/`module`/`let`/`type`/`declare`) stay
            // declarator names. [`reserved_word`] is that same
            // scanner table, so the two layers agree without a second list.
            //
            // DevEco probes (committed driver, ETS restricted parse; issues
            //
            // ```text
            // var\nfunction f() {}  FirstStatement [0,3); FunctionDeclaration [4,19)
            // var\nclass A {}       FirstStatement [0,3); ClassDeclaration [4,14)
            // var\nenum E { A }     FirstStatement [0,3); EnumDeclaration [4,16)
            // var\nconst y = 2;     FirstStatement [0,3); FirstStatement [4,16)
            // var\ntrue;            FirstStatement [0,3); ExpressionStatement [4,9)
            // var\ninterface I {}   one FirstStatement [0,18); 1005 [14,15), 1005 [16,17)
            // var\nlet x = 1;       one FirstStatement [0,14); 1005 [8,9), 1005 [10,11)
            // var\n)               FirstStatement [0,3) "var"; 1128 [4,5) on the `)`
            // var\n+ 1;            FirstStatement [0,3) "var"; ExpressionStatement [4,8)
            // var\n= 1;            FirstStatement [0,3) "var"; 1128 [4,5)
            // var\nx = 1;          FirstStatement [0,10) (one declarator)
            // var )                FirstStatement [0,5) "var )"; 1134 [4,5)
            // var                  FirstStatement [0,3) (zero declarators, no report)
            // ```
            //
            // The `var )` row is the same-line shape: no line break, so the
            // terminator does not fire and the continue-the-list 1134 stays.
            // The `var` row is end of file, which `canParseSemicolon()` also
            // accepts: the zero-declarator list ends at the keyword without
            // fabricating an empty declarator. This is also the arm that keeps
            // `function f(a var\n) {}`'s leftover `{}` out of the declaration:
            // the `Var` item ends at `var`, the `)` becomes the junk path's
            // 1128, and `{}` is a sibling `Block`, exactly as the reference
            // splits it.
            if declarators.is_empty()
                && (self.at(TokenKind::Eof)
                    || self.has_line_break_before_current()
                        && (self.current_reserved_word() || !self.at_name())
                        && !matches!(
                            self.current().kind,
                            TokenKind::LBrace
                                | TokenKind::LBracket
                                | TokenKind::Ellipsis
                                | TokenKind::Semi
                                | TokenKind::RBrace
                        ))
            {
                // End of file is not automatic semicolon insertion: routing it
                // through `finish_statement` (silent at end of file) keeps the
                // reference's empty list and its silence, instead of taking the
                // same-line ASI boundary's missing-`;` report.
                asi_terminated = self.has_line_break_before_current();
                break;
            }
            let marker = self.start_node();
            let declarator_start = self.start();
            let (binding, targets) = self.parse_declarator_prefix(&mut binding_names);
            if name.is_none() {
                name.clone_from(&binding.name);
                name_range = binding.name_range;
            }
            // The declarator's **own value** frame: an object literal the
            // initializer *is* attaches its methods to this declarator below,
            // while every other attached body goes back to the enclosing frame.
            self.push_nested_body_frame();
            let mut initializer = None;
            if self.at(TokenKind::Eq) {
                self.bump();
                let missing = matches!(
                    self.current().kind,
                    TokenKind::Comma | TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
                );
                if missing {
                    if self.at(TokenKind::Eof) {
                        self.error_current(
                            SyntaxErrorKind::UnexpectedEof,
                            "expected expression before end of file",
                        );
                        let error = self.start_node();
                        self.complete_node(error, super::SyntaxKind::Error);
                    } else {
                        self.expected_expression();
                    }
                } else {
                    // The initializer's own span: the only span an object
                    // literal may occupy to be *this* declarator's value.
                    let start = self.start();
                    self.parse_expression_bp(2);
                    let end = self.previous_end();
                    initializer = (end > start).then(|| TextRange::new(start, end));
                }
            }
            let value_bodies = self.pop_nested_body_frame();
            self.complete_node(marker, super::SyntaxKind::VariableDeclarator);
            let mut declarator = Self::declarator_item(
                kind,
                TextRange::new(declarator_start, self.previous_end().max(declarator_start)),
                &binding,
                targets,
            );
            self.attach_declarator_value(&mut declarator, value_bodies, initializer);
            declarators.push(declarator);

            if self.at(TokenKind::Comma) {
                self.bump();
                if matches!(
                    self.current().kind,
                    TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
                ) {
                    self.error_current(
                        SyntaxErrorKind::UnexpectedToken,
                        "expected variable declarator after ','",
                    );
                    break;
                }
                continue;
            }
            // `isVariableDeclaratorListTerminator`: the reference stops the
            // list at `canParseSemicolon()` — a `;`, a `}`, end of file, **or
            // a line break before the current token** — and at an `=>`.
            //
            // The line-break arm is automatic semicolon insertion, and it is
            // what ends a semicolon-less declarator before the statement that
            // follows it (`let tmp = new Info()` / newline / `next()`,
            // `let time: string = …` / newline / `return time`, and
            // `let pref = …` / newline / `await pref.put(…)`). Without it the
            // next statement's first token re-entered the declarator list, so
            // the reference-clean source collected spurious missing-separator
            // TS 1005 reports at every `.` of the call it swallowed, plus the
            // duplicate-binding cascade the fabricated declarators produced
            // The boundary belongs to the terminator, not to the
            // strong-declaration lookahead: an identifier expression statement
            // ends the list exactly like a following declaration does.
            if matches!(
                self.current().kind,
                TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
            ) {
                break;
            }
            if self.has_line_break_before_current() {
                asi_terminated = true;
                break;
            }
            // Missing declarator separator (DevEco continue-the-list shape,
            // oracle probes `const a { x } = 1;`, `let a = 1 let b = 2;`):
            // "',' expected." is reported once on the offending token, which
            // then either re-enters the list as the next declarator, is
            // consumed so the junk run re-enters the binding-name parse
            // (`const a ] = 1;`), or ends the statement here so the enclosing
            // list re-parses the remainder (`const a const after = 1;`,
            // `let x: string<T>;`).
            //
            // The reference's delimited-list recovery picks between the last
            // two with `isStartOfStatement()`: a token that can open a
            // statement ends the list *without being consumed*, and the
            // statement list re-parses it. That is what makes
            // `let x: string<T>;` report the missing separator on the `<` and
            // read `<T>;` as a type assertion (TS 1109 on the `;`), instead of
            // fabricating further declarators.
            let separator_reported = self.current_token_reported();
            if separator_reported && !self.starts_statement() {
                // A token that already carries a diagnostic at its own range
                // and cannot open a statement is consumed silently so the
                // declarator list continues — `let x: { v: number }.foo |
                // number;` reports the reference's two missing separators, on
                // the `.` and on the `|`, once the junk run re-entered the
                // list. (Nothing new is reported at a range that already has
                // one: the lexical 1127 of `const value = #;` stays alone.)
                self.bump();
                // `abortParsingListOrMoveToNextToken` re-tests
                // `isListTerminator` on the token it just moved to: a `;`, a
                // `}` or end of file ends the declarator list *without*
                // re-entering the binding-name parse, so the closer stays with
                // the statement (`let x: { v: number }.;` keeps the
                // reference's single TS 1005 on the `.`, `let y = 1;` after it
                // stays a sibling statement, and `.}` reports the closer as
                // TS 1128). Anything else still re-enters the list, which is
                // what keeps `.foo` and `. | number;` at their reference
                // reports. The *unreported* junk step below takes the same test
                // (`let x: { v: number }[]];` keeps the reference's single
                // TS 1005 on the `]` and ends the list at the `;`).
                if matches!(
                    self.current().kind,
                    TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
                ) {
                    break;
                }
                continue;
            }
            if !separator_reported {
                self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
            }
            if self.at_name() && !reserved_word(self.current_text())
                || matches!(
                    self.current().kind,
                    TokenKind::LBrace | TokenKind::LBracket | TokenKind::Ellipsis
                )
            {
                if separator_reported {
                    // An already-reported declarator start keeps the older
                    // finish-over-the-run recovery (`let x: 1.foo;`).
                    self.bump();
                    break;
                }
                continue;
            }
            if separator_reported {
                // Reaching here means the reported token can open a statement
                // (`let x: - -1;`: TS 1110 on the `-`). The older
                // finish-over-the-run recovery carries the rest of the line
                // inside the declaration — the pinned
                // `type_syntax::failed_type_annotation_keeps_the_declaration_span_honest`
                // behaviour, which the reference splits into a sibling
                // statement instead.
                self.bump();
                break;
            }
            if !self.current_reserved_word() && !self.starts_statement() {
                // Plain junk: consumed so the run re-enters the binding-name
                // parse (`const a ] = 1;`).
                self.bump();
                // The same `abortParsingListOrMoveToNextToken` ordering as the
                // already-reported step above: after consuming the junk the
                // declarator list re-tests `isListTerminator` on what it moved
                // to, so a `;`, a `}` or end of file ends the list here as
                // well. Without this the fabricated declarator ate the
                // separator: `let x: { v: number }[]];` reported a spurious
                // TS 1134 on the `;` (`VariableDeclarationExpected`) and
                // swallowed whatever declaration followed it
                // (`…[]]; let y = 1;` came back as one item `[0,35)` where the
                // reference keeps `[0,24)` + `[25,35)`). Anything else still
                // re-enters the list, which is what keeps `const a ] = 1;`
                // and `let x: { v: number }.foo )` at their reference reports.
                if matches!(
                    self.current().kind,
                    TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
                ) {
                    break;
                }
                continue;
            }
            // A reserved declaration keyword ends the statement here so the
            // enclosing list re-parses it as a sibling
            // (`const a const after = 1;`), and so does any other token that
            // can open a statement — the reference's
            // `abortParsingListOrMoveToNextToken` branch leaves it unconsumed
            // for the statement list (`let x: string<T>;`). The statement must
            // not run [`Self::finish_statement`] here, which would swallow the
            // run.
            self.diagnose_duplicate_binding_names(&binding_names);
            // The item range must match the CST node span: an abandoned
            // expression marker can already have emitted the next token's
            // leading trivia, so the emitted-event cursor bounds the node.
            let end = self.previous_end().max(TextSize::new(
                u32::try_from(self.event_cursor).expect("event cursor exceeds u32"),
            ));
            return Some(Item {
                kind: if nested && kind == ItemKind::Var {
                    ItemKind::Field
                } else {
                    kind
                },
                name,
                name_range,
                range: TextRange::new(start, end),
                body_range: None,
                is_export: false,
                decorators: Vec::new(),
                members: declarators,
                import_names: Vec::new(),
                export_names: Vec::new(),
                module_specifier: None,
                signature: None,
            });
        }
        self.diagnose_duplicate_binding_names(&binding_names);
        // The list can end at a boundary the declaration must not walk past:
        // a line-break-preceded declaration (`let a = 1` / newline / `let b`),
        // or the automatic-semicolon-insertion boundary the terminator above
        // just recorded. [`Self::finish_statement`] would otherwise swallow
        // the sibling statement, so the declaration ends at the previous
        // token; a same-line declaration left without a `;` still reports it.
        let end = if self.starts_strong_declaration() || asi_terminated {
            let end = self.previous_end();
            if !self.has_line_break_before_current() {
                self.errors.push(SyntaxError::with_kind(
                    TextRange::new(end, end),
                    SyntaxErrorKind::MissingSemicolon,
                    "expected ';'",
                ));
            }
            end
        } else {
            self.finish_statement(true)
        };
        Some(Item {
            kind: if nested && kind == ItemKind::Var {
                ItemKind::Field
            } else {
                kind
            },
            name,
            name_range,
            range: TextRange::new(start, end),
            body_range: None,
            is_export: false,
            decorators: Vec::new(),
            members: declarators,
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        })
    }

    /// One member-position call signature `(value: string): number;` or
    /// construct signature `new (value: number): Object;`. The paren head
    /// is skipped balanced and the optional return-type annotation is
    /// consumed; the item wrapper completed by [`Self::parse_item`] is the
    /// single `FunctionDeclaration` layer with no name.
    fn parse_call_signature_member(&mut self, start: TextSize) -> Option<Item> {
        if self.word("new") {
            self.bump();
        }
        self.skip_balanced(
            TokenKind::LParen,
            TokenKind::RParen,
            SyntaxErrorKind::MissingParen,
        );
        if self.at(TokenKind::Colon) {
            self.parse_return_type_annotation();
        }
        let end = if self.starts_declaration() {
            let end = self.previous_end();
            if !self.has_line_break_before_current() {
                self.errors.push(SyntaxError::with_kind(
                    TextRange::new(end, end),
                    SyntaxErrorKind::MissingSemicolon,
                    "expected ';'",
                ));
            }
            end
        } else {
            self.finish_statement(true)
        };
        Some(Item {
            kind: ItemKind::Function,
            name: None,
            name_range: None,
            range: TextRange::new(start, end),
            body_range: None,
            is_export: false,
            decorators: Vec::new(),
            members: Vec::new(),
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        })
    }

    /// One member-position index signature `[key: string]: number;`: the
    /// key name becomes the member's outline name and the two type
    /// annotations are consumed structurally. The item wrapper completed
    /// by [`Self::parse_item`] is the single `FieldDeclaration` layer, as
    /// with ordinary fields.
    fn parse_member_index_signature(&mut self, start: TextSize) -> Option<Item> {
        self.bump();
        let (name, name_range) = self.take_name(false);
        if self.at(TokenKind::Colon) {
            self.parse_type_annotation();
        }
        if self.at(TokenKind::RBracket) {
            self.bump();
        }
        if self.at(TokenKind::Colon) {
            self.parse_type_annotation();
        }
        let end = if self.starts_declaration() {
            let end = self.previous_end();
            if !self.has_line_break_before_current() {
                self.errors.push(SyntaxError::with_kind(
                    TextRange::new(end, end),
                    SyntaxErrorKind::MissingSemicolon,
                    "expected ';'",
                ));
            }
            end
        } else {
            self.finish_statement(true)
        };
        Some(Item {
            kind: ItemKind::Field,
            name,
            name_range,
            range: TextRange::new(start, end),
            body_range: None,
            is_export: false,
            decorators: Vec::new(),
            members: Vec::new(),
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        })
    }

    fn parse_field(&mut self, start: TextSize, type_member: bool) -> Option<Item> {
        let (name, name_range) = self.take_name(true);
        self.parse_field_tail(start, ItemKind::Field, name, name_range, type_member)
    }

    /// A bare `constructor` member: the reference parses a `Constructor` node
    /// and reports TS 1005 "'(' expected." on the token after the name
    /// (DevEco probes `class A { constructor }` → 1005 at `}`,
    /// `class A { constructor: number }` → 1005 at `:` with the annotation
    /// inside the node, `class A { static constructor }` → 1005 at `}`).
    ///
    /// The node keeps only a `;` and a `: type` annotation: every other
    /// following token stays outside it and is re-read from the member-start
    /// position (probes: `class A { constructor = 1 }` is the `Constructor`
    /// plus a property named `1`, `class A { constructor = 1, y = 2 }` adds a
    /// property `y`, `class A { constructor? x = 1 }` a property `x`,
    /// `class A { constructor[ ] }` an index signature, and
    /// `class A { constructor! }` ends the body).
    fn parse_constructor_member(&mut self, start: TextSize) -> Option<Item> {
        let name_range = self.current().range;
        self.bump();
        self.error_current(SyntaxErrorKind::LexTokenExpected, "'(' expected.");
        if self.at(TokenKind::Semi) {
            self.bump();
        } else if self.at(TokenKind::Colon) {
            self.parse_type_annotation();
        }
        Some(Item {
            kind: ItemKind::Function,
            name: Some("constructor".to_string()),
            name_range: Some(name_range),
            range: TextRange::new(start, self.previous_end().max(start)),
            body_range: None,
            is_export: false,
            decorators: Vec::new(),
            members: Vec::new(),
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        })
    }

    fn parse_field_tail(
        &mut self,
        start: TextSize,
        kind: ItemKind,
        name: Option<String>,
        name_range: Option<TextRange>,
        type_member: bool,
    ) -> Option<Item> {
        if matches!(
            self.current().kind,
            TokenKind::Question | TokenKind::Exclamation
        ) {
            self.bump();
        }
        if self.at(TokenKind::Colon) {
            self.parse_type_annotation();
        }
        if self.at(TokenKind::Eq) {
            self.bump();
            if self.at_expression_terminator() {
                self.expected_expression();
            } else {
                self.parse_expression_bp(2);
            }
        }
        // Member termination is DevEco's ASI shape: a `;` is consumed, a line
        // break / body brace / end of file ends the member silently, and any
        // other same-line token anchors TS 1005 "';' expected." on itself
        // without being consumed, so the following member still parses
        // (`class A { x y }` and `class A { x: number y: string }` are one
        // report plus both members). A comma right after the member is
        // consumed with that report (`class A { x, y }`, `class A { x = 1,
        // y = 2 }` and `class A { x: number, y: string }` are one TS 1005 on
        // the comma plus both members, per probe).
        let end = if self.at(TokenKind::Comma) {
            let end = self.previous_end();
            if !type_member {
                self.error_current(SyntaxErrorKind::LexTokenExpected, "';' expected.");
            }
            // Type members take a comma as a separator with no report
            // (DevEco probes `interface I { x: number, y: string }`,
            // `interface I { x, }` and `type T = { x: number, y: string }`
            // are clean), while class/struct members report TS 1005 on it.
            self.bump();
            end
        } else {
            if self.at(TokenKind::Semi) {
                self.bump();
            } else if !matches!(self.current().kind, TokenKind::Eof | TokenKind::RBrace)
                && !self.has_line_break_before_current()
                // A token that already carries a recovery report at its own
                // range (the unclosed computed name's `']' expected.`) does
                // not stack a second report here.
                && !self.current_token_reported()
            {
                self.error_current(SyntaxErrorKind::LexTokenExpected, "';' expected.");
            }
            self.previous_end()
        };
        Some(Item {
            kind,
            name,
            name_range,
            range: TextRange::new(start, end),
            body_range: None,
            is_export: false,
            decorators: Vec::new(),
            members: Vec::new(),
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        })
    }

    fn parse_function(
        &mut self,
        start: TextSize,
        forced: Option<ItemKind>,
        decorators: &[Decorator],
    ) -> Option<Item> {
        if forced.is_none() {
            self.bump();
        }
        if self.at(TokenKind::Star) {
            self.bump();
        }
        // A leading `get`/`set` reads as an accessor keyword only in member
        // position (`forced.is_some()`) and only when a declared name and `(`
        // follow it: a module-level `function get() {}` is a plain function
        // named `get`, and `class A { get() {} }` is a *method* named `get`
        // (DevEco probe: `MethodDeclaration` named `get`, zero diagnostics —
        // the accessor reading used to report TS 1003 on the `(`).
        let accessor = (forced.is_some()
            && matches!(self.current_text(), "get" | "set")
            && (self.nth_is_name(1) && self.nth_at(2, TokenKind::LParen)
                || self.nth_is_literal_member_name(1) && self.nth_at(2, TokenKind::LParen)
                || self.nth_at(1, TokenKind::LBracket) && self.computed_name_is_method(1)))
        .then(|| {
            if self.word("set") {
                AccessorKind::Set
            } else {
                AccessorKind::Get
            }
        });
        if accessor.is_some() {
            self.bump();
        }
        let (name, name_range) = self.take_name(forced.is_some());
        if name_range.is_none() {
            // TS 1003 "Identifier expected." anchored on the token that
            // cannot start one (baseline `decl-function-missing-name`). A
            // member-position computed name carries a name range but no
            // simple name, so it is not a missing name.
            self.error_current(SyntaxErrorKind::IdentifierExpected, "Identifier expected.");
        }
        // The optional marker of a callable member sits between the declared
        // name and the head it marks optional (`m?(x: number): void;`,
        // `m?<T>(x: T): void;` — DevEco parses both as a
        // `MethodDeclaration`/`MethodSignature` with the question token and
        // zero diagnostics). Only a member-position callable has one:
        // `function m?()` is not a declaration form, and `m?: T` is an
        // optional *property*, which never reaches this function.
        if forced.is_some()
            && self.at(TokenKind::Question)
            && matches!(self.nth_kind(1), Some(TokenKind::LParen | TokenKind::Lt))
        {
            self.bump();
        }
        let type_parameters = if self.at(TokenKind::Lt) {
            self.parse_declaration_type_parameters()
        } else {
            Vec::new()
        };
        let (mut signature, parameters_closed) = if self.at(TokenKind::LParen) {
            let (signature, closed) = self.parse_parameters();
            (Some(signature), closed)
        } else {
            self.error_current(SyntaxErrorKind::MissingParen, "expected '('");
            (None, false)
        };
        if let Some(signature) = &mut signature {
            signature.type_parameters = type_parameters;
            signature.accessor = accessor;
        }
        if let Some(signature) = signature.as_ref()
            && let Some(accessor) = signature.accessor
        {
            self.diagnose_accessor_parameters(accessor == AccessorKind::Set, &signature.parameters);
        }
        // A parameter list that ends unclosed at a strong declaration word
        // leaves that word for the enclosing statement list, and the reference
        // still ends this declaration with a **missing body**: it emits a
        // zero-width `Block` at the end of the parameter list. Measured with
        // the committed driver (DevEco 26.0.0.851, ETS restricted parse):
        //
        // ```text
        // function f(a var) {}
        //   FunctionDeclaration [0,12) with Block [12,12)
        //   FirstStatement [13,20) (VariableDeclarationList)
        //   diagnostics: 1005 [13,16) ',' expected., 1134 [16,17) Variable
        //                declaration expected.
        // function f(a class) {}
        //   FunctionDeclaration [0,12) with Block [12,12)
        //   ClassDeclaration [13,18), 1005 [18,19) '{' expected., Block [20,22)
        // ```
        //
        // `struct`/`enum`/`function` have the same zero-width `Block`; the
        // missing body is therefore projected on this shared early-return path
        // instead of adding a per-word table. Two boundaries
        // stay explicit:
        //
        // * A line break before the word is the ASI boundary: the reference
        //   leaves the declaration bodyless there (`function f(a\nvar x =
        //   1;` → `FunctionDeclaration [0,12)` with no `Block`), so the
        //   projection follows the same
        //   [`Self::has_line_break_before_current`] predicate the other
        //   recovery arms use.
        // * `import`/`export` are where this layer's
        //   [`Self::at_declaration_break`] recovery and the reference part
        //   ways: the reference keeps reading parameters and
        //   attaches the real `{}` body (`function f(a import)` →
        //   `FunctionDeclaration [0,23)` with `Block [21,23)`), while this
        //   layer ends the list at the word. The zero-width body here is the
        //   same missing-body projection, not a claim that the reference
        //   agrees on the body range of those two frozen shapes.
        //
        //  ② registers the *extra reports* of those two frozen
        // shapes, so the body deviation is not mistaken for the whole
        // difference:
        //
        // ```text
        // function f(a import) {}
        //   this layer: Import [13,23) re-read from the leftover `import) {}`
        //               + 2006 malformed import declaration [13,23)
        //   reference:  FunctionDeclaration [0,23) with real Block [21,23),
        //               only 1005 [13,19) ',' expected.
        // function f(a export) {}
        //   this layer: 1128 [19,20) on the `)` + sibling Block [21,23)
        //   reference:  FunctionDeclaration [0,23) with real Block [21,23),
        //               only 1005 [13,19) ',' expected.
        // ```
        //
        // The *class/struct tail* that follows this projection was the
        // registered residual of ①; aligned it by
        // changing the owner — `parse_named_body_declaration`'s header scan —
        // rather than this early-return path. The scan now stops at the
        // enclosing `)`, so the declaration ends at the last header token, the
        // missing body is reported there (`1005 "'{' expected."`), and the
        // statement list reads `{}` as a sibling `Block`:
        //
        // ```text
        // function f(a class) {}
        //   this layer: Function [0,12) with the zero-width missing body;
        //               Class [13,18), no body; 1005 [13,18) ',' expected.,
        //               1005 [18,19) '{' expected.; sibling Block [20,22)
        //   reference:  ClassDeclaration [13,18), 1005 [18,19) '{' expected.,
        //               sibling Block [20,22)
        // function f(a struct) {}
        //   this layer: Struct [13,19), no body; 1005 [19,20);
        //               sibling Block [21,23)
        // ```
        //
        // It reproduces without a parameter list (`class A ) {}`), which is why
        // the fix belongs to the class/struct body recovery and not here: this
        // path only projects the zero-width body and leaves the word for the
        // declaration parser. The same rule is why the `function f(a var\n) {}`
        // family's secondary report is now the reference's `1128 [17,18)` on
        // the `)`: the zero-declarator variable list ends at the line break and
        // the leftover `{}` is a sibling `Block`, not an object binding pattern
        // inside a fabricated declarator (see `parse_variable`'s ASI arm).
        //
        // The green `BlockStatement` sits after the separating trivia
        // (`[13,13)` for the first probe above) while `body_range` is
        // `[12,12)`; that one-byte trivia attribution is the difference
        // already registered for `function f(a return) {}`.
        // The same byte also moves the green **`FunctionDeclaration`** itself
        // from `[0,12)` to `[0,13)`: it owns the trivia before the word, not
        // only the zero-width `BlockStatement`.
        if !parameters_closed && self.starts_strong_declaration() {
            let end = self.previous_end().max(start);
            let body_range = (!self.has_line_break_before_current()).then(|| {
                let marker = self.start_node();
                self.complete_node(marker, super::SyntaxKind::BlockStatement);
                TextRange::empty(end)
            });
            return Some(Item {
                kind: forced.unwrap_or(ItemKind::Function),
                name,
                name_range,
                range: TextRange::new(start, end),
                body_range,
                is_export: false,
                decorators: Vec::new(),
                members: Vec::new(),
                import_names: Vec::new(),
                export_names: Vec::new(),
                module_specifier: None,
                signature,
            });
        }
        if self.at(TokenKind::Colon) {
            self.parse_return_type_annotation();
        }
        let ets_static_ui_body = self.is_ets_static()
            && ((name.as_deref().is_some_and(|name| {
                self.ets_static.component > 0 && matches!(name, "build" | "pageTransition")
            })) || decorators
                .iter()
                .any(|decorator| matches!(decorator.name.as_str(), "Builder" | "LocalBuilder")));
        let ets_static_extend_body = self.is_ets_static()
            && decorators.iter().any(|decorator| {
                matches!(
                    decorator.name.as_str(),
                    "Extend" | "AnimatableExtend" | "Styles"
                )
            });
        let ui_callback = self.take_ets_static_ui_callback();
        let (body_range, members, end) = if self.at(TokenKind::LBrace) {
            let open = self.start();
            self.bump();
            let members = self.with_ets_static_body_context(
                ets_static_ui_body || ui_callback,
                ets_static_extend_body,
                |parser| parser.parse_items(ItemContext::Block),
            );
            if self.at(TokenKind::RBrace) {
                self.bump();
                let end = self.previous_end();
                (Some(TextRange::new(open, end)), members, end)
            } else {
                let end = self.start();
                if self.at(TokenKind::Eof) {
                    // DevEco anchors "'}' expected." (TS 1005) zero-width at
                    // end of file, not on the opening brace (baseline
                    // `stmt-switch-missing-close-brace`).
                    self.error_current(SyntaxErrorKind::LexTokenExpected, "'}' expected.");
                } else {
                    self.errors.push(SyntaxError::with_kind(
                        TextRange::new(open, end),
                        SyntaxErrorKind::MissingBrace,
                        "expected '}' before end of file",
                    ));
                }
                (Some(TextRange::new(open, end)), members, end)
            }
        } else if self.at(TokenKind::Semi)
            || self.at(TokenKind::RBrace)
            || self.at(TokenKind::Eof)
            || self.has_line_break_before_current()
        {
            // The reference's `parseFunctionBlockOrSemicolon`: a body that
            // does not open here because the declaration ends instead —
            // `;`, a closer, end of file, or the ASI boundary of a signature
            // written without one — takes the semicolon and the construct has
            // no body.
            let end = self.finish_statement(false);
            (None, Vec::new(), end)
        } else {
            // TS 1144 "'{' or ';' expected." anchored on the token that should
            // have opened the body. The reference's `parseBlock` gives up
            // without consuming that token and produces an *empty* block, so
            // the enclosing production re-parses the run: in
            // `class C { m(): this<T> {} }` the class ends after `this`, the
            // member list bails out (the token cannot open a member and
            // already carries this report), `<T> {}` is re-read as a type
            // assertion and the stray `}` reports TS 1128. The report carries
            // its own kind — the shared `MissingBrace` belongs to the
            // missing-`{`/missing-`}` conditions the reference answers with
            // TS 1005 — and the code table publishes that kind as 1144.
            //
            // When a parameter list is abandoned at a statement-start token,
            // the missing-comma report already starts on this same token, so
            // the one-report-per-start rule in `error_at` drops this 1144
            // (the reference also reports no body diagnostic there; issue
            // The zero-width body still completes at `previous_end`.
            self.error_current(
                SyntaxErrorKind::BraceOrSemicolonExpected,
                "'{' or ';' expected.",
            );
            let marker = self.start_node();
            let end = self.previous_end();
            self.complete_node(marker, super::SyntaxKind::BlockStatement);
            (Some(TextRange::new(end, end)), Vec::new(), end)
        };
        Some(Item {
            kind: forced.unwrap_or(ItemKind::Function),
            name,
            name_range,
            range: TextRange::new(start, end),
            body_range,
            is_export: false,
            decorators: Vec::new(),
            members,
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature,
        })
    }

    fn diagnose_accessor_parameters(&mut self, setter: bool, parameters: &[Parameter]) {
        if !setter {
            if let Some(parameter) = parameters.first() {
                self.errors.push(SyntaxError::with_kind(
                    parameter.range,
                    SyntaxErrorKind::UnexpectedToken,
                    "a 'get' accessor cannot have parameters",
                ));
            }
            return;
        }
        match parameters {
            [] => {}
            [single] if !single.is_rest => (),
            [extra] if extra.is_rest => {
                self.errors.push(SyntaxError::with_kind(
                    extra.range,
                    SyntaxErrorKind::UnexpectedToken,
                    "a 'set' accessor parameter cannot be a rest parameter",
                ));
            }
            _ => {
                let extra = &parameters[1];
                self.errors.push(SyntaxError::with_kind(
                    extra.range,
                    SyntaxErrorKind::UnexpectedToken,
                    "a 'set' accessor must have exactly one parameter",
                ));
            }
        }
    }

    pub(super) fn parse_parameters(&mut self) -> (FunctionSignature, bool) {
        let open = self.start();
        self.bump();
        let mut parameters = Vec::new();
        let mut seen_optional = false;
        // Fresh per parameter list: one vec shared by every parameter of
        // this list (including pattern-destructured names), never leaking
        // into the body or other scopes (see `diagnose_duplicate_binding_names`).
        let mut binding_names = Vec::new();

        while !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
            // A declaration keyword at an element position cannot start a
            // parameter: the list ends here and the enclosing statement
            // list re-parses it as a sibling declaration (oracle probes
            // `function f(a; class After {}`, baseline
            // `decl-function-missing-close-paren`). The reference anchors the
            // word itself with TS 1390 (`'class' is not allowed as a parameter
            // name.`), so the break reports it before leaving the token in
            // place. Contextual keywords (`const`, `let`,
            // `interface`, `namespace`, `module`) stay parameter names in
            // DevEco's recovery (oracle probes `function f(a\nconst after =
            // 1;`, `function f(interface) {}`).
            if self.at_declaration_break() {
                self.report_parameter_declaration_break();
                break;
            }
            let parameter_start = self.start();
            let decorators = self.parse_decorators();
            let mut visibility = None;
            let mut is_readonly = false;
            let mut is_override = false;
            // A peel word is a parameter property modifier only when a
            // parameter binding head follows it — the reference's
            // `parseParameter` runs a modifier run and then parses the
            // parameter's own name, so `public x` is a modifier plus `x` while
            // `public: number` / `public` (end of list) is the name `public`
            // There is **no constructor-context gate**: measured
            // with the committed `typescript_syntax_oracle.js` driver (DevEco
            // 26.0.0.851, ETS restricted parse) and its 5-argument default
            // parse, `constructor(public: number)` is the parameter `public`
            // [22,28) with type `number` in both, while
            // `constructor(public x: number)` is one property `x` [29,30) with
            // `PublicKeyword`. The word set and the line-break exception are
            // the member-head predicates, not a second list
            // ([`Self::parameter_modifier_peels`]).
            while self.parameter_modifier_peels() {
                match self.current_text() {
                    "public" => visibility = Some(ParameterVisibility::Public),
                    "protected" => visibility = Some(ParameterVisibility::Protected),
                    "private" => visibility = Some(ParameterVisibility::Private),
                    "readonly" => is_readonly = true,
                    "override" => is_override = true,
                    _ => {}
                }
                self.bump();
            }
            let rest_range = if self.at(TokenKind::Ellipsis) {
                let range = self.current().range;
                self.bump();
                Some(range)
            } else {
                None
            };
            let is_rest = rest_range.is_some();
            // Per-binding leaf list: pattern targets (`{ x, y: z }` → x, z)
            // recorded on this parameter so the binder can bind them; an
            // identifier keeps the list empty (its name is the target).
            let mut pattern_targets = Vec::new();
            let binding = self.parse_binding_inner(
                &mut binding_names,
                &mut pattern_targets,
                BindingNameRecovery::ParameterName,
            );
            let question_range = if self.at(TokenKind::Question) {
                let range = self.current().range;
                self.bump();
                Some(range)
            } else {
                None
            };
            let is_optional = question_range.is_some();
            let type_range = if self.at(TokenKind::Colon) {
                self.parse_type_annotation()
            } else {
                None
            };
            let (initializer_range, equals_range) = if self.at(TokenKind::Eq) {
                let equals = self.current().range;
                self.bump();
                let initializer = self.parse_parameter_initializer();
                (initializer, Some(equals))
            } else {
                (None, None)
            };
            if let Some(question) = question_range.filter(|_| is_rest) {
                self.errors.push(SyntaxError::with_kind(
                    question,
                    SyntaxErrorKind::UnexpectedToken,
                    "a rest parameter cannot be optional",
                ));
            }
            if let Some(equals) = equals_range.filter(|_| is_rest) {
                self.errors.push(SyntaxError::with_kind(
                    TextRange::new(equals.start(), initializer_range.unwrap_or(equals).end()),
                    SyntaxErrorKind::UnexpectedToken,
                    "a rest parameter cannot have an initializer",
                ));
            }
            if !is_rest && !is_optional && initializer_range.is_none() && seen_optional {
                self.errors.push(SyntaxError::with_kind(
                    binding.range,
                    SyntaxErrorKind::UnexpectedToken,
                    "a required parameter cannot follow an optional parameter",
                ));
            }
            seen_optional |= is_optional;
            let parameter_end = self.previous_end().max(parameter_start);
            let is_pattern = binding.kind != BindingKind::Identifier;
            parameters.push(Parameter {
                binding,
                range: TextRange::new(parameter_start, parameter_end),
                decorators,
                is_rest,
                is_optional,
                type_range,
                initializer_range,
                visibility,
                is_readonly,
                is_override,
                binding_targets: if is_pattern {
                    pattern_targets
                } else {
                    Vec::new()
                },
            });
            if self.at(TokenKind::Comma) {
                if let Some(rest) = rest_range {
                    self.errors.push(SyntaxError::with_kind(
                        rest,
                        SyntaxErrorKind::UnexpectedToken,
                        "a rest parameter must be last in a parameter list",
                    ));
                }
                self.bump();
                continue;
            }
            if self.at(TokenKind::RParen) || self.at(TokenKind::Eof) {
                break;
            }
            // Missing parameter separator (DevEco continue-the-list shape,
            // oracle probes `function f(a b) {}`, `function f(a { x }) {}`,
            // `function f(a\nconst after = 1;`): "',' expected." is reported
            // once on the offending token, which re-enters the list as the
            // next parameter when it can start one; a reserved declaration
            // keyword ends the list for a sibling re-parse; other junk is
            // consumed so the loop head re-checks (`;` before a stray
            // `class`).
            //
            // A *reserved word* that can open a statement but not a
            // parameter also ends the list, leaving the word for the enclosing
            // statement list — the reference's
            // `abortParsingListOrMoveToNextToken` question, answered by the
            // existing [`Self::starts_statement`] predicate. Without this,
            // `return`/`super` (and `if`, `throw`, …) were consumed inside the
            // list and the reference's following statement disappeared (issue
            //  F1). `var` also ends the list, but it is also a
            // `starts_strong_declaration` word, so `parse_function` takes its
            // early-return path, which projects the reference's missing body
            // (zero-width `Block`; ①, see the registration comment
            // there). This arm only runs for reserved words, so punctuation
            // junk keeps its existing consume/re-check recovery (`;` before a
            // stray `class`, the `<` refused by the type-postfix grammar).
            if !self.current_token_reported() {
                self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
            }
            if self.starts_parameter() {
                // `starts_parameter`'s name arm accepts every scanner word so
                // the *head* of a list can report the reference's reserved-word
                // name rejection. At a recovery element
                // position the reference starts an element only when its
                // parameter-start table accepts the word: contextual keywords
                // and the `this` exception are names, the member-modifier
                // vocabulary is peeled into the next parameter, and a
                // declaration keyword ends the list. Any other reserved word is
                // junk the reference consumes *without* a parameter, so
                // `extends` is skipped here instead of being forged into an
                // empty-named parameter (`function f(interface I extends J {})
                // {}`: four parameters, not five — ). The two shared
                // tables, `parameter_binding_name` and `is_member_modifier`,
                // decide those arms; no parameter-position word list is added.
                if !self.current_reserved_word()
                    || parameter_binding_name(self.current_text())
                    || self.nth_is_member_modifier(0)
                {
                    continue;
                }
                if self.at_declaration_break() {
                    self.report_parameter_declaration_break();
                    break;
                }
                if self.at_parameter_type_junk() {
                    self.push_missing_parameter(&mut parameters);
                    self.bump();
                    continue;
                }
                if self.starts_statement() {
                    // Leave the word for the statement list, like the
                    // reference's list-abort path (`function f(a return) {}`:
                    // FunctionDeclaration [0,12), ReturnStatement [13,19);
                    //  F1).
                    break;
                }
                self.bump();
                continue;
            }
            if self.at_declaration_break() {
                break;
            }
            if self.at_parameter_type_junk() {
                // A token that can start a type but not a binding keeps its
                // element position as the reference's zero-width missing-name
                // parameter, then the junk token is consumed
                // (`function f(module "m" {}) {}` → `module [11,17)`, a
                // zero-width `[17,17)` and `{}` `[22,24)`; `function f(a "m")
                // {}` → `a [11,12)` and `[12,12)`; ). The literal
                // arm is the type atom's literal vocabulary, not a
                // module-name test: any string/number/bigint/template token in
                // this position recovers the same way.
                self.push_missing_parameter(&mut parameters);
                self.bump();
                continue;
            }
            self.bump();
        }
        self.diagnose_duplicate_binding_names(&binding_names);

        let closed = self.at(TokenKind::RParen);
        if closed {
            self.bump();
        } else if self.at(TokenKind::Eof) && !self.current_token_reported() {
            // DevEco anchors "')' expected." (TS 1005) zero-width at end of
            // file (oracle probe `function f(a\nconst after = 1;`); when an
            // inner unclosed structure already anchored its closer there
            // (`function f( {` reports "'}' expected." once), the list
            // stays silent. A break before a following declaration stays
            // covered by the separator report instead (baseline
            // `decl-function-missing-close-paren`).
            self.error_current(SyntaxErrorKind::LexTokenExpected, "')' expected.");
        }
        (
            FunctionSignature {
                parameters_range: TextRange::new(open, self.previous_end().max(open)),
                parameters,
                // Filled in by the declaration parser; a parameter list on its
                // own declares no type parameters.
                type_parameters: Vec::new(),
                accessor: None,
            },
            closed,
        )
    }

    /// Whether the current token can start a parameter (DevEco's
    /// continue-the-list recovery): a name token (reserved words included), a
    /// parameter binding head, `...`, or a decorator — contextual keywords such
    /// as `const` are accepted as recovery parameter names too because they are
    /// identifiers (oracle probe `function f(a\nconst after = 1;`).
    ///
    /// The second arm is the same head table as the modifier gate in
    /// [`Self::parse_parameters`], so the recovery path and the
    /// peel path cannot disagree about whether a word is a name or a modifier.
    /// The name arm deliberately includes the scanner's reserved words because
    /// the *head* of a list must still report the reference's missing-name
    /// rejection there: the loop head calls
    /// [`Self::parse_binding_inner`], which rejects the word as a *name* and
    /// leaves an empty-named parameter. At a recovery element position after a
    /// missing comma the same arm is too broad — a reserved word such as
    /// `extends` is not a parameter start there — so [`Self::parse_parameters`]
    /// narrows it with [`parameter_binding_name`], [`is_member_modifier`] and
    /// [`Self::at_parameter_type_junk`].
    /// `@` stays in the set for the missing-comma recovery only; it is not a
    /// binding head, so a decorator after a modifier word does not make that
    /// word a modifier (`constructor(public @dec x)` reads `public` as the
    /// first parameter's name, as the reference does).
    fn starts_parameter(&self) -> bool {
        self.at(TokenKind::At) || self.nth_is_name(0) || self.nth_starts_parameter_binding(0)
    }

    /// Whether the modifier word at the cursor is a parameter property's
    /// modifier rather than the parameter's own name.
    ///
    /// The peel set is [`is_member_modifier`] and the line-break exception
    /// [`modifier_survives_line_break`] — the member-head predicates, not a
    /// second word list. The binding head that must follow is
    /// [`Self::nth_starts_parameter_binding`], which no longer accepts the
    /// scanner's reserved words: `constructor(export class B {})`
    /// cannot peel `export` and read `class` as the parameter name any more.
    ///
    /// `export` also carries the reference's own extra lookahead:
    /// `canFollowExportModifier` narrows the shared `canFollowModifier` by
    /// excluding `{`, `*` and `as`. `*` is already outside the head table; `{`
    /// and `as` are excluded here so the word is not peeled into them.
    /// Measured with the committed `typescript_syntax_oracle.js` driver (DevEco
    /// 26.0.0.851, ETS restricted parse): `function f(export {}) {}` is **not**
    /// the parameter property `{}` — `export` is the failed binding name
    /// (`1359`), the empty-named parameter is `[11,17)`, `1005` anchors on `{`
    /// `[18,19)`, and `{}` is the *second* parameter `[18,20)` — while
    /// `function f(export [a]) {}` and `function f(export ...xs) {}` are one
    /// parameter with an `ExportKeyword` and no diagnostic. The 13-word peel
    /// set and the line-break exception are unchanged.
    fn parameter_modifier_peels(&self) -> bool {
        let is_modifier = if self.is_ets_static() {
            is_ets_static_member_modifier(self.current_text())
        } else {
            is_member_modifier(self.current_text())
        };
        if !is_modifier {
            return false;
        }
        if self.current_text() == "export" && matches!(self.nth_text(1), Some("{" | "as")) {
            return false;
        }
        self.nth_starts_parameter_binding(1)
            && (!self.has_line_break_before(1) || modifier_survives_line_break(self.current_text()))
    }

    /// Whether the token `offset` tokens ahead can start a parameter's binding
    /// head: a binding *name*, an object/array pattern, or a rest parameter's
    /// `...`.
    ///
    /// The identifier arm reuses the scanner's reserved-word table through
    /// [`parameter_binding_name`] / [`can_start_binding`] — the same predicate
    /// the import-clause readers and the shorthand-binding path use — so a word
    /// that cannot name a binding is not a parameter head here either. Before
    ///  every `Ident` counted, which let the modifier run peel `export` and
    /// then parse `class` as the parameter's name.
    ///
    /// Mirrors [`Self::nth_starts_member`], but with the parameter head table
    /// rather than [`starts_member_head`]: a parameter head carries no literal
    /// property name, generator `*`, decorator, or body brace. `{`/`[`/`...`
    /// keep their own arms because they are pattern/rest heads rather than
    /// names; the binding-name decision for the name itself is
    /// [`Self::parse_binding_inner`]'s.
    fn nth_starts_parameter_binding(&self, offset: usize) -> bool {
        match self.nth_kind(offset) {
            Some(TokenKind::Ident) => self.nth_text(offset).is_some_and(parameter_binding_name),
            Some(
                TokenKind::PrivateIdent
                | TokenKind::LBrace
                | TokenKind::LBracket
                | TokenKind::Ellipsis,
            ) => true,
            _ => false,
        }
    }

    /// Push the reference's missing-name recovery parameter: a zero-width
    /// `Parameter` anchored at the end of the previous token.
    ///
    /// The reference creates this node when a token that can start a type but
    /// not a binding occupies a parameter element position, and then consumes
    /// the token without making it part of the parameter. Measured with the
    /// committed `typescript_syntax_oracle.js` driver (DevEco 26.0.0.851, ETS
    /// restricted parse): `function f(module "m" {}) {}` is `module [11,17)`,
    /// the missing parameter `[17,17)` and `{}` `[22,24)`;
    /// `function f(a true) {}` is `a [11,12)` and `[12,12)`. The anchor is the
    /// previous token's end in every measured row, which is what
    /// [`Self::previous_end`] returns before the junk token is bumped.
    fn push_missing_parameter(&mut self, parameters: &mut Vec<Parameter>) {
        let anchor = self.previous_end();
        let range = TextRange::empty(anchor);
        parameters.push(Parameter {
            binding: Binding {
                kind: BindingKind::Identifier,
                name: None,
                name_range: None,
                range,
            },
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
        });
    }

    /// The declaration keywords that end a malformed parameter list so the
    /// following declaration is re-parsed as a sibling; narrower than the
    /// reserved-word set because DevEco still accepts `const`/`let` as
    /// recovery parameter names.
    ///
    /// `export` is the one word here that is also a parameter modifier, so it
    /// only ends the list when no parameter binding head follows. Measured with
    /// the committed driver in both parse modes: `class A { constructor(export
    /// x: number) {} }` is one parameter `x` carrying an `ExportKeyword`, and
    /// `function f(a export b) {}` is two parameters with `export` peeled into
    /// the second — ending the list there would drop the parameter (issue
    /// The predicate is the same binding-head lookahead the modifier run
    /// uses, not a second word list. After a reserved word cannot be that
    /// head, so `constructor(export class B {})` ends the list here instead of
    /// being forged into a parameter named `class` (fail-closed).
    ///
    /// `interface`, `namespace` and `module` are **not** break words (issue
    /// they are contextual keywords that [`parameter_binding_name`] (the
    /// scanner's [`can_start_binding`] table) accepts as names, and the
    /// reference parses `function f(interface) {}` as one parameter named
    /// `interface` with no diagnostic (same for `namespace`/`module`, driver
    /// probes in both parse modes). Keeping them here silently truncated the
    /// list and made the word a sibling declaration instead.
    fn at_declaration_break(&self) -> bool {
        if self.current_text() == "export" {
            return !self.nth_starts_parameter_binding(1);
        }
        matches!(
            self.current_text(),
            "class" | "struct" | "enum" | "function" | "import" | "export"
        )
    }

    /// Report the reference's parameter-name rejection for the declaration
    /// keyword that is ending the list (TS 1390, `'class' is not allowed as a
    /// parameter name.`), leaving the token in place so the enclosing item
    /// parser can re-read it as the sibling declaration.
    ///
    /// The kind is the shared [`SyntaxErrorKind::IdentifierExpected`] — this
    /// layer publishes no 1390 code (`analysis::diagnostics::DiagnosticCode`
    /// and its kind→code table are not part of this fix), so the reference
    /// code remains a registered limitation while the range and message match
    /// the reference. `import`/`export` are excluded: the reference reads those
    /// two as a *failed parameter element* (`1359` + an empty-named
    /// parameter), not as the list-abort shape this report describes, and this
    /// layer keeps its existing break recovery (including
    /// `constructor(export)`/`constructor(export )`, a frozen red line).
    fn report_parameter_declaration_break(&mut self) {
        if matches!(self.current_text(), "import" | "export") {
            return;
        }
        let message = format!(
            "'{}' is not allowed as a parameter name.",
            self.current_text()
        );
        self.error_current(SyntaxErrorKind::IdentifierExpected, &message);
    }

    /// Parse-level duplicate binding check (gap plan §7 item 2).
    ///
    /// Ownership decision: the parser reports duplicates only among names
    /// that provably share one lexical scope without an intervening brace
    /// boundary — the declarators of a single declaration list
    /// (`const a = 1, a = 2`) or the parameters of a single parameter list
    /// (`function f(a, a)`), including names introduced by one nested
    /// binding pattern. Callers own the name vec: `parse_variable` threads
    /// one vec across all declarators of the statement, and
    /// `parse_parameters` across all parameters of the list; both start the
    /// vec fresh so names never leak across separate statements, function
    /// boundaries, or from a parameter list into its body. Broader lexical
    /// analysis (statement-level shadowing, block scoping, class members,
    /// type namespaces) stays with the future P3 binder, so this check is
    /// deliberately conservative to avoid false positives.
    ///
    /// The error kind/message mirror the original within-pattern check, and
    /// every duplicate is anchored on the later occurrence's name range.
    pub(super) fn diagnose_duplicate_binding_names(&mut self, names: &[(String, TextRange)]) {
        for (index, (name, range)) in names.iter().enumerate() {
            if names[..index].iter().any(|(seen, _)| seen == name) {
                self.errors.push(SyntaxError::with_kind(
                    *range,
                    SyntaxErrorKind::UnexpectedToken,
                    format!("duplicate binding identifier '{name}'"),
                ));
            }
        }
    }

    /// Parse one binding target (identifier or pattern). Leaf names flow
    /// into `names` — the caller-owned duplicate-check list shared by one
    /// declaration/parameter list — and into `targets`, the per-binding
    /// leaf list a caller records on its parameter or declarator
    /// (gap plan §5.9 leftovers: destructured parameters bind their targets).
    ///
    /// When the token cannot start a binding the recovery decides the
    /// report; the caller's choice applies to the binding and to every
    /// nested pattern element: parameters and catch clauses report
    /// "expected parameter name" once on the junk token, while a variable
    /// declarator keeps DevEco's continue-the-list shape — one "Variable
    /// declaration expected." per junk token until the list can end,
    /// retrying the name parse so a following identifier still binds.
    /// Parse one binding pattern, one budget unit deeper.
    ///
    /// Destructuring nests through this production directly
    /// (`const [[[…]]] = x;`, `function f({ a: { b: … } }) {}`), so it is
    /// guarded like the statement and expression productions even though it
    /// is not reached through [`State::parse_items`].
    pub(super) fn parse_binding_inner(
        &mut self,
        names: &mut Vec<(String, TextRange)>,
        targets: &mut Vec<(String, TextRange)>,
        name_recovery: BindingNameRecovery,
    ) -> Binding {
        if self.enter_production().is_err() {
            // The over-deep pattern is already an error node; hand back the
            // unnamed binding the other binding-recovery paths produce.
            return Binding {
                kind: BindingKind::Identifier,
                name: None,
                name_range: None,
                range: TextRange::empty(self.start()),
            };
        }
        let binding = self.parse_binding_inner_body(names, targets, name_recovery);
        self.leave_production();
        binding
    }

    fn parse_binding_inner_body(
        &mut self,
        names: &mut Vec<(String, TextRange)>,
        targets: &mut Vec<(String, TextRange)>,
        name_recovery: BindingNameRecovery,
    ) -> Binding {
        let start = self.start();
        loop {
            if self.at_name() {
                // A parameter's own name is a binding identifier, and the
                // scanner's reserved words cannot be one: the reference reports
                // TS 1359 ("Identifier expected. 'export' is a reserved word
                // that cannot be used here."), consumes the word, and hands
                // back a missing name, so the list's separator/recovery decides
                // what follows (oracle probes `f(export {})`, `f(true)`,
                // `f(import)`; ). The word table is the shared
                // `reserved_word`/`can_start_binding` pair through
                // [`parameter_binding_name`], with the this-parameter as the
                // one grammatical exception; no parameter-position word list is
                // introduced here. Variable declarators keep their existing
                // shape (`ContinueDeclaratorList`).
                if matches!(name_recovery, BindingNameRecovery::ParameterName)
                    && !parameter_binding_name(self.current_text())
                {
                    let message = format!(
                        "Identifier expected. '{}' is a reserved word that cannot be used here.",
                        self.current_text()
                    );
                    self.error_current(SyntaxErrorKind::IdentifierExpected, &message);
                    self.bump();
                    return Binding {
                        kind: BindingKind::Identifier,
                        name: None,
                        name_range: None,
                        range: TextRange::empty(start),
                    };
                }
                let marker = self.start_node();
                let (name, name_range) = self.take_name(false);
                if let (Some(name), Some(range)) = (name.clone(), name_range) {
                    names.push((name.clone(), range));
                    targets.push((name, range));
                }
                self.complete_node(marker, super::SyntaxKind::BindingIdentifier);
                return Binding {
                    kind: BindingKind::Identifier,
                    name,
                    name_range,
                    range: TextRange::new(start, self.previous_end()),
                };
            }
            let shape = match self.current().kind {
                TokenKind::LBrace => Some(PatternShape {
                    kind: BindingKind::ObjectPattern,
                    syntax_kind: super::SyntaxKind::ObjectBindingPattern,
                    open: TokenKind::LBrace,
                    close: TokenKind::RBrace,
                    error: SyntaxErrorKind::MissingBrace,
                }),
                TokenKind::LBracket => Some(PatternShape {
                    kind: BindingKind::ArrayPattern,
                    syntax_kind: super::SyntaxKind::ArrayBindingPattern,
                    open: TokenKind::LBracket,
                    close: TokenKind::RBracket,
                    error: SyntaxErrorKind::UnexpectedEof,
                }),
                _ => None,
            };
            if let Some(shape) = shape {
                let marker = self.start_node();
                self.parse_binding_pattern(&shape, names, targets, name_recovery);
                self.complete_node(marker, shape.syntax_kind);
                return Binding {
                    kind: shape.kind,
                    name: None,
                    name_range: None,
                    range: TextRange::new(start, self.previous_end().max(start)),
                };
            }
            match name_recovery {
                BindingNameRecovery::ParameterName => {
                    self.error_current(SyntaxErrorKind::UnexpectedToken, "expected parameter name");
                    self.bump();
                    return Binding {
                        kind: BindingKind::Identifier,
                        name: None,
                        name_range: None,
                        range: TextRange::new(start, self.previous_end().max(start)),
                    };
                }
                BindingNameRecovery::ContinueDeclaratorList => {
                    self.error_current(
                        SyntaxErrorKind::VariableDeclarationExpected,
                        "Variable declaration expected.",
                    );
                    self.bump();
                    if self.at_binding_list_end() {
                        return Binding {
                            kind: BindingKind::Identifier,
                            name: None,
                            name_range: None,
                            range: TextRange::new(start, self.previous_end().max(start)),
                        };
                    }
                }
            }
        }
    }

    fn parse_binding_pattern(
        &mut self,
        shape: &PatternShape,
        names: &mut Vec<(String, TextRange)>,
        targets: &mut Vec<(String, TextRange)>,
        name_recovery: BindingNameRecovery,
    ) {
        let start = self.start();
        debug_assert!(self.at(shape.open));
        self.bump();
        while !self.at(shape.close) && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Comma) {
                let hole = (shape.kind == BindingKind::ArrayPattern).then(|| self.start_node());
                self.bump();
                if let Some(hole) = hole {
                    self.complete_node(hole, super::SyntaxKind::ArrayBindingHole);
                }
                continue;
            }
            let element = self.start_node();
            let rest = if self.at(TokenKind::Ellipsis) {
                let rest = self.start_node();
                self.bump();
                self.parse_binding_inner(names, targets, name_recovery);
                Some(rest)
            } else {
                None
            };
            let is_rest = rest.is_some();
            let property = if rest.is_none() && shape.kind == BindingKind::ObjectPattern {
                Some(self.start_node())
            } else {
                None
            };
            let computed_property = rest.is_none()
                && shape.kind == BindingKind::ObjectPattern
                && self.at(TokenKind::LBracket);
            if rest.is_none() {
                if shape.kind == BindingKind::ObjectPattern
                    && (self.at_name()
                        || matches!(self.current().kind, TokenKind::String | TokenKind::Number))
                {
                    if self.nth_at(1, TokenKind::Colon) {
                        self.bump();
                        self.bump();
                        self.parse_binding_inner(names, targets, name_recovery);
                    } else if self.at_name() && !reserved_word(self.current_text()) {
                        // A plain identifier binds by itself (shorthand).
                        self.parse_binding_inner(names, targets, name_recovery);
                    } else {
                        // Number, string, and reserved-word property names
                        // cannot bind without a value: DevEco reports the
                        // missing `:` on the token after the name and still
                        // parses the target from it when one can start there
                        // (baseline `lex-unicode-escape-out-of-range`, oracle
                        // probes `const { 1 }`, `const { return value }`).
                        self.bump();
                        self.error_current(SyntaxErrorKind::LexTokenExpected, "':' expected.");
                        if self.at_name()
                            || matches!(
                                self.current().kind,
                                TokenKind::LBrace | TokenKind::LBracket
                            )
                        {
                            // The target parsed after the failed `:` is
                            // junk recovery, not a real binding: it stays
                            // out of the duplicate-name set (mirrors the
                            // for-head recovery's exclusion, baseline
                            // `decl-function-missing-close-paren`).
                            let mut recovered_names = Vec::new();
                            let mut recovered_targets = Vec::new();
                            self.parse_binding_inner(
                                &mut recovered_names,
                                &mut recovered_targets,
                                name_recovery,
                            );
                        }
                    }
                } else if shape.kind == BindingKind::ObjectPattern && self.at(TokenKind::LBracket) {
                    self.bump();
                    if matches!(
                        self.current().kind,
                        TokenKind::RBracket | TokenKind::Comma | TokenKind::Colon | TokenKind::Eof
                    ) {
                        self.expected_expression();
                    } else {
                        self.parse_expression_bp(2);
                    }
                    if self.at(TokenKind::RBracket) {
                        self.bump();
                    } else {
                        self.error_current(
                            SyntaxErrorKind::UnexpectedToken,
                            "expected ']' after computed binding property",
                        );
                        while !matches!(
                            self.current().kind,
                            TokenKind::RBracket
                                | TokenKind::Comma
                                | TokenKind::Colon
                                | TokenKind::Eof
                        ) {
                            self.bump();
                        }
                    }
                    if self.at(TokenKind::Colon) {
                        self.bump();
                        self.parse_binding_inner(names, targets, name_recovery);
                    } else {
                        self.error_current(
                            SyntaxErrorKind::UnexpectedToken,
                            "expected ':' after computed binding property",
                        );
                    }
                } else {
                    self.parse_binding_inner(names, targets, name_recovery);
                }
            }
            if self.at(TokenKind::Eq) {
                if is_rest {
                    self.error_current(
                        SyntaxErrorKind::UnexpectedToken,
                        "rest element cannot have an initializer",
                    );
                }
                let default = self.start_node();
                self.bump();
                if matches!(self.current().kind, TokenKind::Comma | TokenKind::Eof)
                    || self.at(shape.close)
                {
                    self.expected_expression();
                } else {
                    self.parse_expression_bp(2);
                }
                self.complete_node(default, super::SyntaxKind::BindingDefaultValue);
            }
            if let Some(property) = property {
                let property_kind = if computed_property {
                    super::SyntaxKind::ComputedBindingProperty
                } else {
                    super::SyntaxKind::ObjectBindingProperty
                };
                self.complete_node(property, property_kind);
            }
            if let Some(rest) = rest {
                self.complete_node(rest, super::SyntaxKind::BindingRestElement);
            }
            self.complete_node(element, super::SyntaxKind::BindingElement);
            if self.at(TokenKind::Comma) {
                if is_rest {
                    self.error_current(
                        SyntaxErrorKind::UnexpectedToken,
                        "rest element must be last in a binding pattern",
                    );
                }
                self.bump();
            } else if !self.at(shape.close) && !self.at(TokenKind::Eof) {
                // Missing element separator (DevEco continue-the-list shape,
                // oracle probes `const { a b } = 1;`, `const { a 1 } = 1;`):
                // the report is skipped when a recovery diagnostic already
                // anchors on this token (`function f(a { return; }`), and a
                // token that can start an element re-enters the loop while
                // other junk is consumed.
                if !self.current_token_reported() {
                    self.error_current(SyntaxErrorKind::LexCommaExpected, "',' expected.");
                }
                if self.at_name()
                    || matches!(
                        self.current().kind,
                        TokenKind::LBrace
                            | TokenKind::LBracket
                            | TokenKind::Ellipsis
                            | TokenKind::String
                            | TokenKind::Number
                    )
                {
                    continue;
                }
                self.bump();
            }
        }
        if self.at(shape.close) {
            self.bump();
        } else if self.at(TokenKind::Eof) {
            // DevEco anchors the unclosed pattern's closer (TS 1005
            // "'}' expected." / "']' expected.") zero-width at end of file,
            // once — enclosing structures stay silent there (oracle probes
            // `function f( {`, `const [a`).
            self.error_current(
                SyntaxErrorKind::LexTokenExpected,
                if shape.kind == BindingKind::ArrayPattern {
                    "']' expected."
                } else {
                    "'}' expected."
                },
            );
        } else {
            self.errors.push(SyntaxError::with_kind(
                TextRange::new(start, self.start()),
                shape.error,
                "missing closing delimiter in binding pattern",
            ));
        }
    }

    fn parse_parameter_initializer(&mut self) -> Option<TextRange> {
        let start = self.start();
        if matches!(
            self.current().kind,
            TokenKind::Comma | TokenKind::RParen | TokenKind::Eof
        ) {
            self.expected_expression();
            return None;
        }
        self.parse_expression_bp(2);
        let end = self.previous_end();
        (end > start).then(|| TextRange::new(start, end))
    }

    fn parse_body_declaration(
        &mut self,
        start: TextSize,
        kind: ItemKind,
        decorators: &[Decorator],
    ) -> Option<Item> {
        self.bump();
        Some(self.parse_named_body_declaration(start, kind, BodyHeader::Declaration, decorators))
    }

    /// Parse a class expression (`class name? <header> { members }`, the
    /// `class` keyword included) as a [`super::SyntaxKind::ClassExpression`]
    /// node and record its body as an attached body item.
    ///
    /// The header is the declaration's flat token run and the member list the
    /// declaration's [`ItemContext::Member`] path
    /// ([`Self::parse_named_body_declaration`]), so a class expression carries
    /// exactly a class declaration's member structure and no production is
    /// duplicated. The completed node is an expression: nothing is declared in
    /// the enclosing scope, and the item is attached to the item whose
    /// expression contains it (exactly like an arrow or function-expression
    /// body) so its members' bodies open scopes off the enclosing scope.
    ///
    /// The construct is guarded by the shared recursion budget like every
    /// other production that can reach itself: `class { m() { … class … } }`
    /// nests through this entry point as well as through the item and
    /// expression cycles inside the body.
    pub(super) fn parse_class_expression(&mut self) -> CompletedMarker {
        if let Err(error) = self.enter_production() {
            return error;
        }
        let marker = self.start_node();
        let start = self.start();
        self.bump();
        self.push_nested_body_frame();
        let mut item = self.parse_named_body_declaration(
            start,
            ItemKind::Class,
            BodyHeader::ClassExpression,
            &[],
        );
        let nested = self.pop_nested_body_frame();
        let completed = self.complete_node(marker, super::SyntaxKind::ClassExpression);
        item.kind = ItemKind::ClassExpression;
        item.members.extend(nested);
        self.push_nested_body(item);
        self.leave_production();
        completed
    }

    /// The index just past the `>` that closes the `<…>` group starting at
    /// `index`, when the group is actually closed before the header runs out.
    ///
    /// A `<` in a header is not always a type-parameter/argument list: the
    /// pinned class-expression recovery accepts `class extends A < B {}` and
    /// `class < extends Base {}` as flat headers whose `{}` is still the body,
    /// and a comparison there has no matching `>`. Counting such a `<` as an
    /// open angle would swallow the body as a "type literal". The lookahead
    /// balances nested groups (a type literal inside the arguments is a group)
    /// and answers `None` when the tokens end, a `;`/top-level `}` arrives, or
    /// a closer appears with no open group before the matching `>`.
    fn matching_angle_end(&self, index: usize) -> Option<usize> {
        let mut angles = 0usize;
        let mut groups = 0usize;
        let mut index = index;
        while let Some(token) = self.tokens.get(index) {
            match token.kind {
                TokenKind::Lt => angles += 1,
                TokenKind::Gt => {
                    angles = angles.saturating_sub(1);
                    if angles == 0 {
                        return Some(index + 1);
                    }
                }
                TokenKind::GtGt => {
                    if angles <= 2 {
                        return Some(index + 1);
                    }
                    angles -= 2;
                }
                TokenKind::GtGtGt => {
                    if angles <= 3 {
                        return Some(index + 1);
                    }
                    angles -= 3;
                }
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => groups += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    groups = groups.checked_sub(1)?;
                }
                TokenKind::Semi if groups == 0 => return None,
                TokenKind::Eof => return None,
                _ => {}
            }
            index += 1;
        }
        None
    }

    /// Whether the token at `index` expects a type/expression whose object
    /// form starts with `{` — the header-position half of brace
    /// test.
    ///
    /// Only a `{` that starts in header position may be a type literal; after
    /// an identifier, `)`, `]`, `>` or `}`, the same token is the declaration
    /// body (`class A extends Base { … }`). Inside `<…>` the caller's angle
    /// depth already answers "header position", so this predicate is only
    /// consulted at angle depth zero.
    ///
    /// This is the half [`Self::header_brace_starts_body`] composes; keeping
    /// the word/kind table in one function is what makes the declaration scan
    /// and the class-expression body pass the same rule rather than two
    /// lookalikes.
    fn token_before_expects_type(&self, index: usize) -> bool {
        let Some(previous) = index
            .checked_sub(1)
            .and_then(|index| self.tokens.get(index))
        else {
            return false;
        };
        match previous.kind {
            TokenKind::Eq
            | TokenKind::Comma
            | TokenKind::Colon
            | TokenKind::Question
            | TokenKind::Pipe
            | TokenKind::Amp
            | TokenKind::Arrow
            | TokenKind::Lt => true,
            TokenKind::Ident => {
                let start = u32::from(previous.range.start()) as usize;
                let end = u32::from(previous.range.end()) as usize;
                matches!(
                    &self.source[start..end],
                    "extends"
                        | "implements"
                        | "keyof"
                        | "typeof"
                        | "infer"
                        | "new"
                        | "readonly"
                        | "unique"
                )
            }
            _ => false,
        }
    }

    /// The single "this `{` is the body, not header syntax" test shared by the
    /// declaration header scan and a class expression's body pass
    ///
    /// `brace` and `header_start` are absolute token indices; `header_start`
    /// is the first token of the header (the token after the declared name, or
    /// the token just past `class` for an anonymous expression). The first
    /// header token can never start a type literal (`class implements {}`
    /// names the class `implements`), so a `{` there is always the body. Any
    /// other `{` is the body only when the token before it cannot start a
    /// type/expression (`class A extends Base { … }`); directly after
    /// `extends`/`implements`/`=`/`,`/`:`/`?`/`|`/`&`/`=>`/`keyof`/`typeof`/
    /// `infer`/`new`/`readonly`/`unique` it is type syntax
    /// (`class extends { x: number } { … }`, `class A<T extends { x: number }>
    /// { … }`).
    ///
    /// Both callers gate this on angle zero: inside `<…>` a brace is always a
    /// type literal, so the predicate is not consulted there. The declaration
    /// scan calls it at `self.cursor`; the class-expression body pass calls it
    /// at `self.cursor + index`. One rule, two call sites — a change here
    /// reaches both paths.
    fn header_brace_starts_body(&self, brace: usize, header_start: usize) -> bool {
        brace == header_start || !self.token_before_expects_type(brace)
    }

    fn parse_named_body_declaration(
        &mut self,
        start: TextSize,
        kind: ItemKind,
        header: BodyHeader,
        decorators: &[Decorator],
    ) -> Item {
        // A reserved word is no class expression's name: the reference takes
        // a contextual keyword (`class implements {}` names it `implements`)
        // but never a reserved one (`class extends Base {}` is anonymous and
        // the reserved word stays header syntax).
        let (name, name_range) =
            if header == BodyHeader::Declaration || !self.current_reserved_word() {
                self.take_name(false)
            } else {
                (None, None)
            };
        if name.is_none() {
            match kind {
                // DevEco parses an anonymous class/struct declaration
                // silently: the body still parses and the following
                // declaration stays a sibling (baseline
                // `decl-class-missing-name` / `decl-struct-missing-name`).
                ItemKind::Class | ItemKind::Struct => {}
                ItemKind::Annotation => {
                    // TS 1003 "Identifier expected." anchored on the token
                    // that cannot start one (baseline
                    // `decl-annotation-missing-name`).
                    self.error_current(SyntaxErrorKind::IdentifierExpected, "Identifier expected.");
                }
                _ => {
                    self.error_current(
                        SyntaxErrorKind::UnexpectedToken,
                        "expected declaration name",
                    );
                }
            }
        }
        // A static ETS enum spells its underlying type as `: type` between the
        // name and the body. The ordinary TypeScript grammar has no such slot,
        // so it is read only in the explicit static mode and wrapped in its
        // own node; the header scan below then runs from the type's end.
        let mut enum_underlying = None;
        let mut enum_body = None;
        if kind == ItemKind::Enum && self.is_ets_static() && self.at(TokenKind::Colon) {
            let marker = self.start_node();
            let colon = self.current().range.start();
            let annotation = self.parse_type_annotation();
            self.complete_node(marker, super::SyntaxKind::EnumUnderlyingType);
            enum_underlying = annotation.map(|annotation| TextRange::new(colon, annotation.end()));
        }
        if header == BodyHeader::ClassExpression {
            // A class expression's header is not the declaration's: an
            // expression construct has no statement to finish over, and the
            // tokens after the header belong to the enclosing declarator,
            // argument list, array, conditional or block. The scan below
            // therefore stops at the boundaries of *this* construct instead of
            // running to the next statement separator.
            let header_len = self.class_expression_header_len();
            for _ in 0..header_len {
                self.bump();
            }
        } else {
            // The header scan stops at the tokens that end a declaration's
            // header at statement level: a body brace, a statement separator,
            // the enclosing closer, end of file, **and an unmatched `)`**
            // The `)` arm keeps this recovery from reading the
            // construct that contains the header as the header itself: in
            // `f(a class) {}` and `class A ) {}` the `)` belongs to the
            // enclosing list, and the `{` after it is a sibling statement, not
            // this declaration's body. DevEco probes (committed driver, DevEco
            // 26.0.0.851, ETS restricted parse):
            //
            // ```text
            // function f(a class) {}   ClassDeclaration [13,18), 1005 [18,19) "'{' expected.", Block [20,22)
            // function f(a struct) {}  StructDeclaration [13,19), 1005 [19,20), Block [21,23)
            // class A ) {}             ClassDeclaration [0,7),   1005 [8,9),   Block [10,12)
            // enum E ) {}              EnumDeclaration [0,6),    1005 [7,8),   Block [9,11)
            // interface I ) {}         InterfaceDeclaration [0,11), 1005 [12,13), Block [14,16)
            // namespace N ) {}         ModuleDeclaration [0,11), 1005 [12,13), Block [14,16)
            // module M ) {}            ModuleDeclaration [0,8),  1005 [9,10), Block [11,13)
            // ```
            //
            // "Unmatched" is load-bearing: a **paired** `)` belongs to the
            // header — a heritage call (`class A extends mixin(Base) {}`), a
            // parenthesised heritage expression (`class A extends (Base) {}`)
            // or a function type inside a type-parameter list
            // (`class A<T extends (x: number) => void> {}`). The reference
            // parses all of those as zero-diagnostic declarations with their
            // full body, so the scan tracks `(`/`[` depth and consults the
            // `)` stop only at depth zero. Probed against the same driver:
            //
            // ```text
            // class A extends mixin(Base) {}                    ClassDeclaration [0,30), no diagnostics
            // class A<T extends (x: number) => void> { x!: T }   ClassDeclaration [0,48), no diagnostics
            // class A implements I<(x: number) => void> { m() {} }  ClassDeclaration [0,52), no diagnostics
            // interface I<T extends (x: number) => void> { value: T }  InterfaceDeclaration [0,55), no diagnostics
            // ```
            //
            // A top-level `{` is **not** always this declaration's body: the
            // header itself can carry braces as type syntax. The
            // scan therefore pairs braces that start in header position and
            // stops only on the first brace that can be a body:
            //
            // * inside a `<…>` type-parameter/argument list (`angle` depth > 0)
            //   every `{` starts a type literal;
            // * at angle depth zero, a `{` directly after a token that cannot
            //   end a type/expression — `extends`/`implements` (heritage),
            //   `=`, `,`, `:`, `?`, `|`, `&`, `=>`, `keyof`/`typeof`/`infer`/
            //   `new`/`readonly`/`unique` — is a type literal or an object
            //   literal in a heritage expression;
            // * after a token that *can* end one (an identifier, `)`, `]`,
            //   `>` or `}`) a `{` is the body brace (`class A extends Base
            //   { … }`, `interface I extends Base<Box> { … }`).
            //
            // DevEco probes (committed driver, DevEco 26.0.0.851, ETS
            // restricted parse; every row is zero-diagnostic and its body is
            // the real member list):
            //
            // ```text
            // class A<T extends { x: number }> { y!: T }                 ClassDeclaration [0,42)
            // class A<T = { x: number }> { y!: T }                       ClassDeclaration [0,38)
            // class A extends B<{ a: number }> { m() {} }                ClassDeclaration [0,43)
            // class A extends { x: number } { y!: number }               ClassDeclaration [0,44)
            // class A implements { x: number } { y!: number }            ClassDeclaration [0,47)
            // interface I<T extends { x: number }> { y: T }              InterfaceDeclaration [0,45)
            // interface I extends { x: number } { y: string }             InterfaceDeclaration [0,47)
            // interface I<U extends Map<string, { x: number }>> { y: U } InterfaceDeclaration [0,58)
            // struct S<T extends { x: number }> { v!: T }                StructDeclaration [0,43)
            // const C = class extends B<{ a: number }> { m() {} }        FirstStatement [0,51)
            // ```
            //
            // The three kinds whose grammar has no type parameters or heritage
            // (`enum`, `namespace`, `module`) need no special arm: in valid
            // code the token before their first `{` is the declared name, so
            // the predicate answers "body". The reference splits
            // `enum E<T extends { x: number }>` at the `<`, so those invalid
            // headers are not pinned as one declaration.
            //
            // No word table is involved for the stop itself: the scan asks "is
            // the next token a body brace/separator/closer, or an unmatched
            // `)`", where "body brace" is the brace-at-header-position test
            // above. A `;`, a `}` at brace depth zero and end of file keep
            // their unconditional stop; a `;`/`}` inside a paired type literal
            // is header syntax and is consumed with it.
            // The first token after the declared name is never a type-literal
            // start: `class implements {}` names the class `implements` (a
            // contextual keyword), and its `{}` is the body. The same guard
            // covers an anonymous header (`class {}`, `class extends {}` keeps
            // `extends` as its first token, so the brace is not first).
            //
            // The two clauses above are `header_brace_starts_body`, which the
            // class-expression body pass also calls: one rule, so
            // fixing one path cannot leave the other behind again.
            let header_start = self.cursor;
            let mut parens = 0usize;
            let mut brackets = 0usize;
            let mut braces = 0usize;
            let mut angles = 0usize;
            loop {
                match self.current().kind {
                    TokenKind::Eof => break,
                    TokenKind::Semi if braces == 0 => break,
                    TokenKind::RBrace if braces == 0 && angles == 0 => break,
                    TokenKind::LBrace
                        if braces == 0
                            && parens == 0
                            && brackets == 0
                            && angles == 0
                            && self.header_brace_starts_body(self.cursor, header_start) =>
                    {
                        break;
                    }
                    TokenKind::RParen if parens == 0 && brackets == 0 && braces == 0 => break,
                    // A `:` at header position is not part of any
                    // class/struct/interface/enum header: colon is type syntax
                    // only inside a paired `(…)`, `[…]`, `{…}` or `<…>` group
                    // (a function type's parameter, a named tuple element, an
                    // object type member, a conditional type). Stopping here
                    // ends the declaration at the last consumed slot instead of
                    // swallowing the junk that follows the keyword, so the
                    // colon goes back to the enclosing statement list
                    // (`function f(class: number) {}` reports the missing body
                    // on the `:` and re-reads `number` as a statement).
                    TokenKind::Colon
                        if parens == 0 && brackets == 0 && braces == 0 && angles == 0 =>
                    {
                        break;
                    }
                    TokenKind::LParen => parens += 1,
                    TokenKind::RParen => parens = parens.saturating_sub(1),
                    TokenKind::LBracket => brackets += 1,
                    TokenKind::RBracket => brackets = brackets.saturating_sub(1),
                    TokenKind::LBrace => braces += 1,
                    TokenKind::RBrace => braces = braces.saturating_sub(1),
                    TokenKind::Lt if self.matching_angle_end(self.cursor).is_some() => {
                        angles += 1;
                    }
                    TokenKind::Gt => angles = angles.saturating_sub(1),
                    TokenKind::GtGt => angles = angles.saturating_sub(2),
                    TokenKind::GtGtGt => angles = angles.saturating_sub(3),
                    _ => {}
                }
                self.bump();
            }
        }
        let mut body_range = None;
        let mut members = Vec::new();
        let end = if self.at(TokenKind::LBrace) {
            let open = self.start();
            self.bump();
            members = if kind == ItemKind::Enum {
                let mut body = self.parse_enum_members();
                enum_body = Some((
                    body.first_member_string_initializer,
                    std::mem::take(&mut body.members_without_initializer),
                ));
                body.members
            } else if kind == ItemKind::Interface {
                // An interface body holds type members: `(value: string):
                // number` is a call signature there, and member-start junk is
                // TS 1131 "Property or signature expected." (DevEco probes
                // `interface I { (v: string): number; }` and
                // `interface I { x {} }`).
                self.parse_items(ItemContext::TypeMember)
            } else if kind == ItemKind::Namespace {
                // A namespace/module body holds statements and declarations
                // (DevEco probe: `namespace N { throw e; }` is a
                // `ThrowStatement` with zero diagnostics), so it uses the
                // module-like context instead of the member-only one.
                self.parse_items(ItemContext::Namespace)
            } else if kind == ItemKind::Struct
                && self.is_ets_static()
                && decorators
                    .iter()
                    .any(|decorator| is_ets_static_component_decorator(&decorator.name))
            {
                self.with_ets_static_context(true, false, false, false, |parser| {
                    parser.parse_items(ItemContext::Member)
                })
            } else {
                self.parse_items(ItemContext::Member)
            };
            if self.member_body_bailout {
                // The member list ended on junk the reference leaves to the
                // enclosing statement list (`class A { x {} }`: the class node
                // ends after `x`, `{}` is a sibling block and the stray `}`
                // reports TS 1128). No missing-`}` report: the body ends at the
                // last consumed token.
                self.member_body_bailout = false;
                let end = self.previous_end();
                body_range = Some(TextRange::new(open, end));
                end
            } else if self.at(TokenKind::RBrace) {
                self.bump();
                let end = self.previous_end();
                body_range = Some(TextRange::new(open, end));
                end
            } else {
                let end = self.start();
                body_range = Some(TextRange::new(open, end));
                if self.at(TokenKind::Eof) {
                    // DevEco anchors "'}' expected." (TS 1005) zero-width at
                    // end of file, not on the opening brace (baseline
                    // `arkui-component-unclosed-body`).
                    self.error_current(SyntaxErrorKind::LexTokenExpected, "'}' expected.");
                } else {
                    self.errors.push(SyntaxError::with_kind(
                        TextRange::new(open, end),
                        SyntaxErrorKind::MissingBrace,
                        "expected '}' before end of file",
                    ));
                }
                end
            }
        } else if header == BodyHeader::Declaration
            && matches!(self.current().kind, TokenKind::RParen | TokenKind::Colon)
        {
            // The header scan stopped on a token that cannot continue it — an
            // unbalanced `)` or a header-position `:`. The reference reports
            // the missing body there, ends the declaration at the last header
            // token, and leaves the token to the enclosing statement list.
            // That list skips a token that already carries a diagnostic at its
            // own range (the `current_token_reported` gate in the junk arm of
            // `parse_statement`), so the reference's single
            // `1005 "'{' expected."` does not turn into `1005` + `1128` on the
            // same byte, and the next `{…}` is a sibling `Block` (;
            // probe table on the header scan above). The `:` row is the same
            // contract one grammar slot earlier: the header ends after the
            // keyword/name the scan actually consumed, and the enclosing
            // statement list re-reads what follows the colon.
            //
            // Same-position dedupe covers the missing-name shapes too: the
            // reference's `enum )` reports `1003 Identifier expected.` on the
            // `)` and suppresses the body report at the same offset. The
            // shared [`State::error_at`] already implements that rule (one
            // report per start position), so this arm reports unconditionally
            // and `enum )`/`interface )` do not stack a second diagnostic on
            // the token whose name report is already anchored there.
            self.error_current(SyntaxErrorKind::LexTokenExpected, "'{' expected.");
            self.previous_end().max(start)
        } else {
            self.error_current(SyntaxErrorKind::MissingBrace, "expected '{'");
            match header {
                BodyHeader::Declaration => self.finish_statement(false),
                // The expression's span ends at the last header token; the
                // current token stays for the enclosing construct
                // (`const C = class;` leaves the `;` to the declarator).
                BodyHeader::ClassExpression => self.previous_end().max(start),
            }
        };
        if kind == ItemKind::Enum
            && self.is_ets_static()
            && let Some((first_member_string_initializer, missing)) = enum_body
        {
            self.validate_enum_underlying(
                enum_underlying,
                first_member_string_initializer,
                &missing,
            );
        }
        Item {
            kind,
            name,
            name_range,
            range: TextRange::new(start, end),
            body_range,
            is_export: false,
            decorators: Vec::new(),
            members,
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        }
    }

    /// Validate a static ETS enum's underlying type and the initializers the
    /// chosen type requires.
    ///
    /// The accepted underlying types and the integer/non-integer split are:
    /// `byte`, `char`, `short`, `int` and `long` are integer types;
    /// `float`, `double`, `string` and `number` are not. A non-integer enum
    /// requires an initializer on every member. An enum with no annotation is
    /// non-integer when its first member's initializer is a string literal.
    fn validate_enum_underlying(
        &mut self,
        annotation: Option<TextRange>,
        first_member_string_initializer: bool,
        members_without_initializer: &[TextRange],
    ) {
        let non_integer = match annotation {
            Some(range) => match self.enum_underlying_type(range) {
                Some(written) => match written {
                    "byte" | "char" | "short" | "int" | "long" => false,
                    "float" | "double" | "string" | "number" => true,
                    _ => {
                        self.errors.push(SyntaxError::with_kind(
                            range,
                            SyntaxErrorKind::EtsEnumUnderlyingType,
                            "This enum underlying type is not supported in static ETS",
                        ));
                        return;
                    }
                },
                None => {
                    self.errors.push(SyntaxError::with_kind(
                        range,
                        SyntaxErrorKind::EtsEnumUnderlyingType,
                        "This enum underlying type is not supported in static ETS",
                    ));
                    return;
                }
            },
            None => first_member_string_initializer,
        };
        if !non_integer {
            return;
        }
        for range in members_without_initializer {
            self.errors.push(SyntaxError::with_kind(
                *range,
                SyntaxErrorKind::EtsEnumMemberInitializerRequired,
                "Uninitialized members of non-integer enums is not supported in static ETS",
            ));
        }
    }

    /// The type name a static ETS enum underlying-type annotation spells.
    ///
    /// The answer is read from the annotation's **significant tokens**, not
    /// its raw text: comments and whitespace between `:` and the type are
    /// trivia, so `enum E: /* c */ int` and a line comment before the type
    /// name the same accepted type. A type that is more than one token
    /// (`Array<int>`, `A.B`, `int[]`) has no single name and is unsupported,
    /// exactly like an unknown one-word name.
    fn enum_underlying_type(&self, annotation: TextRange) -> Option<&str> {
        let mut tokens = self.tokens.iter().filter(|token| {
            token.range.start() >= annotation.start() && token.range.end() <= annotation.end()
        });
        let colon = tokens.next()?;
        if colon.kind != TokenKind::Colon {
            return None;
        }
        let name = tokens.next()?;
        if tokens.next().is_some() || name.kind != TokenKind::Ident {
            return None;
        }
        Some(self.token_text(name))
    }

    /// How many tokens a class expression's flat header holds from the cursor
    /// (which sits just past `class` and any name already taken).
    ///
    /// The declaration's header loop runs to the next `{`/`;`/`}`/end of file
    /// or unbalanced `)`, which is exactly right at statement
    /// level — nothing else can end a declaration — but an expression's
    /// construct is bounded by whatever contains it. Probed against DevEco
    /// 26.0.0.821 (`probe_tree.js`, TypeScript 4.9.5): `f(class)` ends the
    /// class expression at `class` with TS 1005 on the `)`, `[class, 1]` on
    /// the `,`, `c ? class : 1` on the `:`, and `const C = class\nconst D =
    /// 1;` on the `const`.
    ///
    /// Two passes:
    ///
    /// * **body** — the first `{` in *body* position at relative depth zero
    ///   a `{` that `header_brace_starts_body` accepts, i.e. not
    ///   one inside `<…>` and not one directly after `extends`/`implements`/
    ///   `=`/`,`/`:`/`?`/`|`/`&`/`=>`/`keyof`/… The same predicate decides
    ///   the declaration header's body brace, so
    ///   `class extends { x: number } { m() {} }` and
    ///   `class A extends { x: number } { y!: number }` agree. The construct
    ///   ending first (an unbalanced `)`/`]`/`}`, a `;`, end of file, or a
    ///   line-break-separated declaration) still stops the pass. `,` and `:`
    ///   deliberately do not end it: an `extends` clause may be a
    ///   comma-separated expression list (`class extends A, B {}`), and a `:`
    ///   inside a parenthesised heritage expression is a conditional's, not
    ///   the enclosing ternary's.
    /// * **no body** — the tokens that can still belong to a flat header
    ///   (`class extends Base`, `class<T>`), stopping at the first that cannot
    ///   (`const C = class extends` keeps `extends`, `f(class, 1)` keeps the
    ///   `,` and everything after it). No valid class expression reaches this
    ///   pass — a body is what makes it valid — so it may stop earlier than
    ///   the body pass: a declaration keyword ends it whatever the line break,
    ///   so `const C = class extends Base const D = 1;` keeps `extends Base`
    ///   and anchors the missing `{` on the `const` (which the reference then
    ///   re-parses as a statement). The body pass must not stop there:
    ///   `class extends ns.const {}` and
    ///   `class extends Array<import('./m').T> {}` are valid code.
    fn class_expression_header_len(&self) -> usize {
        // Body pass. `angles` is only advanced at group depth zero: a `<` in
        // a heritage expression inside parentheses (`class extends (a < b)
        // {…}`) is a comparison, and letting it outlive its `)` would turn the
        // body brace into a type literal. A `{` inside any group is paired by
        // `depth` without needing the header-position test.
        //
        // At depth/angle zero the brace is the body only when
        // `header_brace_starts_body` says so — the *same* predicate the
        // declaration header scan calls. Before this pass returned
        // on the first `{` outright, so `class extends { x: number } { … }`
        // took the heritage type literal as the body while the declaration
        // spelling of the same header was already fixed. The predicate
        // is applied at this pass's absolute index; the declaration scan
        // applies it at `self.cursor`. Both pass the header's first token as
        // `header_start`, so the first-token guard (`class implements {}`)
        // also agrees.
        let header_start = self.cursor;
        let mut depth = 0usize;
        let mut angles = 0usize;
        let mut index = 0;
        while let Some(token) = self.tokens.get(self.cursor + index) {
            if depth == 0 && angles == 0 {
                match token.kind {
                    TokenKind::LBrace
                        if self.header_brace_starts_body(self.cursor + index, header_start) =>
                    {
                        return index;
                    }
                    TokenKind::Eof
                    | TokenKind::Semi
                    | TokenKind::RBrace
                    | TokenKind::RParen
                    | TokenKind::RBracket => break,
                    _ => {}
                }
                if self.nth_starts_strong_declaration(index) && self.has_line_break_before(index) {
                    break;
                }
            }
            match token.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
            if depth == 0 {
                match token.kind {
                    TokenKind::Lt if self.matching_angle_end(self.cursor + index).is_some() => {
                        angles += 1;
                    }
                    TokenKind::Gt => angles = angles.saturating_sub(1),
                    TokenKind::GtGt => angles = angles.saturating_sub(2),
                    TokenKind::GtGtGt => angles = angles.saturating_sub(3),
                    _ => {}
                }
            }
            index += 1;
        }
        // No-body pass: the flat header is the longest prefix of tokens that
        // can still belong to this construct. Type literals and type arguments
        // are header tokens too, so a `{` in header position is
        // paired here instead of ending the header.
        let mut depth = 0usize;
        let mut angles = 0usize;
        let mut accepted = 0usize;
        let mut index = 0;
        while let Some(token) = self.tokens.get(self.cursor + index) {
            if depth == 0 && angles == 0 {
                match token.kind {
                    TokenKind::Eof
                    | TokenKind::Semi
                    | TokenKind::RBrace
                    | TokenKind::Comma
                    | TokenKind::Colon
                    | TokenKind::RParen
                    | TokenKind::RBracket => break,
                    TokenKind::LBrace => break,
                    _ => {}
                }
                if self.nth_starts_strong_declaration(index) {
                    break;
                }
            }
            match token.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
            if depth == 0 {
                match token.kind {
                    TokenKind::Lt if self.matching_angle_end(self.cursor + index).is_some() => {
                        angles += 1;
                    }
                    TokenKind::Gt => angles = angles.saturating_sub(1),
                    TokenKind::GtGt => angles = angles.saturating_sub(2),
                    TokenKind::GtGtGt => angles = angles.saturating_sub(3),
                    _ => {}
                }
            }
            accepted = index + 1;
            index += 1;
        }
        accepted
    }

    fn parse_enum_members(&mut self) -> EnumBody {
        let mut members = Vec::new();
        let mut first_member_string_initializer = false;
        let mut members_without_initializer = Vec::new();
        let mut index = 0usize;
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            let marker = self.start_node();
            let start = self.start();
            if self.at(TokenKind::Char) {
                // A character literal is an expression, not an enum member
                // name. Report it rather than dropping the member silently.
                self.error_current(SyntaxErrorKind::IdentifierExpected, "Identifier expected.");
            }
            let (name, name_range) = self.take_name(false);
            let has_initializer = self.at(TokenKind::Eq);
            if index == 0 && has_initializer && self.nth_at(1, TokenKind::String) {
                first_member_string_initializer = true;
            }
            while !matches!(
                self.current().kind,
                TokenKind::Comma | TokenKind::RBrace | TokenKind::Eof
            ) {
                self.bump();
            }
            let end = self.previous_end().max(start);
            if let Some(name) = name {
                let range = TextRange::new(start, end);
                let item = Item {
                    kind: ItemKind::EnumMember,
                    name: Some(name),
                    name_range,
                    range,
                    body_range: None,
                    is_export: false,
                    decorators: Vec::new(),
                    members: Vec::new(),
                    import_names: Vec::new(),
                    export_names: Vec::new(),
                    module_specifier: None,
                    signature: None,
                };
                if !has_initializer {
                    members_without_initializer.push(range);
                }
                self.complete_node(marker, syntax_kind(item.kind));
                members.push(item);
            } else {
                self.abandon_node(marker);
            }
            if self.at(TokenKind::Comma) {
                self.bump();
            }
            index += 1;
        }
        EnumBody {
            members,
            first_member_string_initializer,
            members_without_initializer,
        }
    }

    fn parse_type_alias(&mut self, start: TextSize) -> Option<Item> {
        self.require_type_syntax();
        self.bump();
        let (name, name_range) = self.take_name(false);
        // Type alias type parameter names are recorded on a synthesized
        // signature (gap plan §7 item 3) so the binder and the outline can
        // see generic aliases; aliases without type parameters keep
        // `signature: None`.
        let type_parameters = if self.at(TokenKind::Lt) {
            let list_start = self.start();
            let type_parameters = self.parse_declaration_type_parameters();
            let list_range = TextRange::new(list_start, self.previous_end().max(list_start));
            Some((type_parameters, list_range))
        } else {
            None
        };
        if self.at(TokenKind::Eq) {
            self.bump();
            if self.parse_type_bp(0).is_none() {
                self.error_current(SyntaxErrorKind::UnexpectedToken, "expected type");
            }
            if self.type_literal_abandoned {
                // The type literal was abandoned on a failed member key
                // (baseline `type-mapped-missing-in`): the alias ends at the
                // failure point and the enclosing statement list re-parses
                // the remainder as statements (oracle probe
                // `type T = { [K keyof U] }; const after = 1;` keeps the
                // sibling declaration).
                self.type_literal_abandoned = false;
                let signature =
                    type_parameters.map(|(type_parameters, parameters_range)| FunctionSignature {
                        parameters_range,
                        parameters: Vec::new(),
                        type_parameters,
                        accessor: None,
                    });
                return Some(Item {
                    kind: ItemKind::TypeAlias,
                    name,
                    name_range,
                    range: TextRange::new(start, self.previous_end().max(start)),
                    body_range: None,
                    is_export: false,
                    decorators: Vec::new(),
                    members: Vec::new(),
                    import_names: Vec::new(),
                    export_names: Vec::new(),
                    module_specifier: None,
                    signature,
                });
            }
        } else {
            self.error_current(
                SyntaxErrorKind::UnexpectedToken,
                "expected '=' in type alias",
            );
        }
        let end = if self.starts_declaration() {
            let end = self.previous_end();
            if !self.has_line_break_before_current() {
                self.errors.push(SyntaxError::with_kind(
                    TextRange::new(end, end),
                    SyntaxErrorKind::MissingSemicolon,
                    "expected ';'",
                ));
            }
            end
        } else {
            self.finish_statement(true)
        };
        let signature =
            type_parameters.map(|(type_parameters, parameters_range)| FunctionSignature {
                parameters_range,
                parameters: Vec::new(),
                type_parameters,
                accessor: None,
            });
        Some(Item {
            kind: ItemKind::TypeAlias,
            name,
            name_range,
            range: TextRange::new(start, end),
            body_range: None,
            is_export: false,
            decorators: Vec::new(),
            members: Vec::new(),
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature,
        })
    }

    /// The declared name at the cursor. `member` enables the member-position
    /// computed-name form (`['x']`, `[Symbol.iterator]`); declaration names
    /// (`class [k] {}`) keep the identifier-only rule and their TS 1003.
    pub(super) fn take_name(&mut self, member: bool) -> (Option<String>, Option<TextRange>) {
        if self.at_name() {
            let name = self.current_text().to_string();
            let range = self.current().range;
            self.bump();
            (Some(name), Some(range))
        } else if member && self.at_literal_member_name() {
            // Literal member name: the outline name is the literal text
            // (`'x'`, `1.5`, `0x10`) and the range the exact token (DevEco
            // probe: the reference's name node is the literal itself).
            let name = self.current_text().to_string();
            let range = self.current().range;
            self.bump();
            (Some(name), Some(range))
        } else if member && self.at(TokenKind::LBracket) {
            // Computed member name (`['x']`, `[Symbol.iterator]`, `[a + b]`):
            // one `ComputedPropertyName` node holding the ordinary expression
            // grammar. There is no simple name, so the outline keeps the
            // bracket span as the name range (DevEco probe: the member name is
            // a `ComputedPropertyName` node with zero parse diagnostics).
            let marker = self.start_node();
            let start = self.start();
            self.bump();
            if self.parse_expression_bp(0).is_none() {
                self.expected_expression();
            }
            if self.at(TokenKind::RBracket) {
                self.bump();
            } else {
                // TS 1005 "']' expected." anchored on the current token.
                self.error_current(SyntaxErrorKind::LexTokenExpected, "']' expected.");
            }
            self.complete_node(marker, super::SyntaxKind::ComputedPropertyName);
            (None, Some(TextRange::new(start, self.previous_end())))
        } else {
            (None, None)
        }
    }

    /// Whether the computed member name starting at `offset` (`[`) is a
    /// method/accessor head: `(` or `<` right after its closing `]`.
    pub(super) fn computed_name_is_method(&self, offset: usize) -> bool {
        matches!(
            self.index_after_computed_name(offset)
                .and_then(|after| self.nth_kind(after)),
            Some(TokenKind::LParen | TokenKind::Lt)
        )
    }

    fn declaration_kind(&self) -> Option<ItemKind> {
        match self.current_text() {
            "class" => Some(ItemKind::Class),
            "struct" => Some(ItemKind::Struct),
            // `interface` opens a declaration only when a name follows on
            // the same line; otherwise DevEco parses the identifier as an
            // expression statement (baseline `decl-interface-missing-name`
            // reports the missing `;` on the non-name token).
            "interface" if self.nth_is_name(1) && !self.has_line_break_before(1) => {
                Some(ItemKind::Interface)
            }
            "enum" => Some(ItemKind::Enum),
            "namespace" | "module" => Some(ItemKind::Namespace),
            _ => None,
        }
    }

    /// Whether the keyword at the cursor is a modifier here rather than the
    /// declared name itself.
    ///
    /// A contextual keyword only modifies a member when something that can
    /// start one follows it. When the next token instead shows the keyword is
    /// the member's own name — `static: number = 1`, `static() {}`,
    /// `static = 1`, `static<T>() {}`, `static;`, `static` before `}` — the
    /// member dispatch parses it as that name. DevEco 26.0.0.821 probe
    /// (customized TypeScript 4.9.5, ETS, parse-only): `class A { static:
    /// number = 1; }` is a `PropertyDeclaration` named `static` with zero
    /// parse diagnostics and `class A { static<T>(x: T) {} }` a
    /// `MethodDeclaration` named `static`, while `class A { static x }` keeps
    /// `static` as a modifier (for `static`, a following line break does not
    /// change that: the reference exempts exactly this word from the same-line
    /// rule, and class bodies have no automatic semicolon insertion).
    /// Module-level declarations keep the historical behavior — only member
    /// position has the modifier/name ambiguity the reference resolves by
    /// lookahead.
    ///
    /// The word list is
    /// [`crate::member_head::is_member_modifier`], the same peel set
    /// the analysis-side member reader skips, so the two layers cannot drift
    /// Three words keep a context gate of their own: `in` and
    /// `out` below, and `export`, which [`Self::parse_item_inner`]'s earlier
    /// gate peels (that gate also opens export declarations where those are
    /// legal) so this loop never claims it.
    ///
    /// `in` and `out` modify **only inside a member body** ( for
    /// `out`): the committed ETS-restricted reference driver peels `out` at a
    /// member head (`interface I { out x: number }` is one member `x`, no parse
    /// diagnostic) while `let out = 1` and `f(out)` keep the word an
    /// identifier. Consuming it outside a member body would turn every
    /// module-level `out` into a modifier.
    ///
    /// Both words are also **same-line** modifiers: a line break before the
    /// candidate member head ends the element and leaves the keyword as its own
    /// name. Measured with the committed driver (DevEco 26.0.0.851, ETS
    /// restricted parse; the 5-argument default parse and vanilla TS 4.9.5
    /// agree): `class A { out\n x = 1 }` is two `PropertyDeclaration`s,
    /// `out` [10,13) and `x` [15,20), and `interface I { out\n x: number }` is
    /// two `PropertySignature`s, `out` [14,17) and `x` [19,28), both with no
    /// parse diagnostic; `class A { in\n x = 1 }` and
    /// `interface I { in\n x: number }` have the same shape. Without this gate
    /// the keyword run swallowed the following member and dropped the keyword's
    /// own member from the outline.
    ///
    /// The **general** word path follows the same rule, with `static` as the
    /// one measured exception. Measured with the same driver (DevEco
    /// 26.0.0.851, ETS restricted parse): each row is **two**
    /// `PropertyDeclaration`s with no parse diagnostic, the keyword being the
    /// first member's own name. The 5-argument default parse and vanilla TS
    /// 4.9.5 agree with every row but `accessor\n x`, where both read **one**
    /// modifier-led member (`x` [10,25)); follows the committed restricted
    /// driver, so the parse here is the two-member shape:
    ///
    /// ```text
    /// class A { public\n x = 1 }    `public`   [10,16) + `x` [18,23)
    /// class A { readonly\n x = 1 }  `readonly` [10,18) + `x` [20,25)
    /// class A { declare\n x = 1 }   `declare`  [10,17) + `x` [19,24)
    /// class A { async\n m() {} }    `async`    [10,15) + `m` [17,23)
    /// class A { override\n x = 1 }  `override` [10,18) + `x` [20,25)
    /// class A { accessor\n x = 1 }  `accessor` [10,18) + `x` [20,25)
    /// ```
    ///
    /// `interface I { abstract\n m(): void }` is the same shape on type members
    /// (`abstract` [14,22) + `m` [24,33)). `class A { accessor\n x = 1 }` is
    /// the one measured row where the three parses disagree: the restricted
    /// driver reads `accessor` [10,18) + `x` [20,25), while the 5-argument
    /// default parse and vanilla TS 4.9.5 read one member `x` [10,25) with
    /// `accessor` as its modifier; the restricted driver is the authority, and
    /// the same-line `override`/`accessor` rows keep the default/vanilla shape
    /// (the registered boundary). `class A { static\n x = 1 }` stays
    /// **one** member (`x` [18,23) inside the member [10,23)): the reference's
    /// `tryParseModifier` asks `nextTokenCanFollowModifier` for every word and
    /// only `static`'s arm skips the same-line check. The gate below is
    /// therefore word-independent apart from that one exception
    /// ([`crate::member_head::modifier_survives_line_break`]), not a
    /// second list of gated words: `private` and `protected` (also in the peel
    /// set) split across a break exactly like the rows above
    /// (`class A { private\n x = 1 }` is `private` [10,17) + `x` [19,24);
    /// `class A { protected\n x = 1 }` is `protected` [10,19) + `x` [21,26)),
    /// so excluding them would need the second word list this change avoids.
    fn current_is_modifier(&self, context: ItemContext) -> bool {
        let member_context = matches!(context, ItemContext::Member | ItemContext::TypeMember);
        if matches!(self.current_text(), "in" | "out") {
            // `in` is a modifier only inside a member body: at module level the
            // reference keeps it an expression operator (`in x = 1;` reports
            // TS 1109 and parses `in x` as a binary expression, probed). `out`
            // has no expression meaning at all, so outside a member body it is
            // simply a name (`let out = 1`), never a modifier.
            return member_context && !self.has_line_break_before(1) && self.nth_starts_member(1);
        }
        if self.current_text() == "export" {
            return false;
        }
        // `native` and `final` are static-ETS-only modifiers. They keep their
        // identifier reading whenever no member head follows (`final = 1`) or
        // a line break separates them from it, following the same-line rule
        // used for every modifier except `static`.
        if self.is_ets_static() && matches!(self.current_text(), "native" | "final") {
            return self.nth_starts_member(1) && !self.has_line_break_before(1);
        }
        if !is_member_modifier(self.current_text()) {
            return false;
        }
        !member_context
            || (self.nth_starts_member(1)
                && (!self.has_line_break_before(1)
                    || modifier_survives_line_break(self.current_text())))
    }

    /// Whether the token `offset` tokens ahead can start a member after a
    /// modifier keyword.
    ///
    /// The table itself is [`crate::member_head::starts_member_head`],
    /// the single implementation the analysis-side member reader shares; this
    /// method only supplies the parser's token lookahead.
    fn nth_starts_member(&self, offset: usize) -> bool {
        self.nth_kind(offset).is_some_and(starts_member_head)
    }

    fn starts_method(&self) -> bool {
        (self.at_name() && self.nth_is_method_head(1))
            || (self.at_literal_member_name() && self.nth_is_method_head(1))
            || (matches!(self.current_text(), "get" | "set")
                && (self.nth_is_name(1) && self.nth_at(2, TokenKind::LParen)
                    || self.nth_is_literal_member_name(1) && self.nth_at(2, TokenKind::LParen)
                    || self.nth_at(1, TokenKind::LBracket)
                        && self.computed_name_is_method(1)))
            || (self.at(TokenKind::Star)
                && self.nth_is_name(1)
                && matches!(self.nth_kind(2), Some(TokenKind::LParen | TokenKind::Lt)))
            // Computed method/accessor name: `['x']() {}`, `[k]<T>() {}`,
            // `static [k]() {}` (DevEco probe: `MethodDeclaration` with a
            // `ComputedPropertyName`, zero parse diagnostics).
            || (self.at(TokenKind::LBracket) && self.computed_name_is_method(0))
    }

    /// Whether the token `offset` tokens ahead opens a callable member's head:
    /// the parameter list or type-parameter list directly, or an optional `?`
    /// marker before either (`m?(): void;`, `m?<T>(x: T): void;`).
    ///
    /// The `?` form is DevEco's optional method signature: `declare class A {
    /// m?(x: number): void; }`, `interface I { m?(): void; }` and
    /// `declare class A { 'm'?(x: number): void; }` all parse with zero
    /// diagnostics as a `MethodDeclaration`/`MethodSignature` carrying the
    /// question token, while `m?: T` stays an optional property (its `?` is
    /// followed by `:` and never reaches here).
    pub(super) fn nth_is_method_head(&self, offset: usize) -> bool {
        match self.nth_kind(offset) {
            Some(TokenKind::LParen | TokenKind::Lt) => true,
            Some(TokenKind::Question) => matches!(
                self.nth_kind(offset + 1),
                Some(TokenKind::LParen | TokenKind::Lt)
            ),
            _ => false,
        }
    }
}
