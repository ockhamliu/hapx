//! Syntax error produced by the lexer/parser. Ranges are byte ranges into
//! the source text; conversion to LSP ranges happens in `features`.

use crate::text::TextRange;

/// Stable kind of a syntax-stage error; the analysis layer maps these to its
/// diagnostic codes, so codes never depend on message text.
///
/// Lexical kinds whose conditions DevEco reports carry TypeScript-aligned
/// variants (see the analysis layer's diagnostic-code mapping table); kinds
/// without a
/// captured DevEco counterpart keep Rust-specific codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyntaxErrorKind {
    /// "Invalid character." (TS 1127): a character that cannot start any
    /// token (e.g. `#` outside a private name, `£`); anchored on the
    /// offending character, one character wide (two UTF-16 code units for an
    /// astral character).
    LexInvalidCharacter,
    LexUnterminatedString,
    LexUnterminatedTemplate,
    LexInvalidNumber,
    LexUnterminatedComment,
    /// "',' expected." (TS 1005), emitted where DevEco's parser reports it:
    /// a decimal digit run continues a radix-prefixed literal (`0b102`) or
    /// a C-style `for` head continues without its `;` separator.
    LexCommaExpected,
    /// "'X' expected." (TS 1005) for the non-comma forms DevEco reports at
    /// statement level: "';' expected." (missing third `for` separator),
    /// "'>' expected." (recovered generic group), "')' expected." (unclosed
    /// `for` head) and "'try' expected." (orphan `catch`/`finally`).
    LexTokenExpected,
    /// "Digit expected." (TS 1124): an exponent fragment of a decimal
    /// literal (`1e`, `1e+`) has no digits at the position where the scan
    /// stopped; anchored zero-width there.
    LexDigitExpected,
    /// "Hexadecimal digit expected." (TS 1125): a `0x` literal has no hex
    /// digits at the position where one was required, or a string-literal
    /// `\u` escape stops on a character that is not a hex digit (first
    /// invalid digit, closing quote, or an empty `\u{}`); anchored
    /// zero-width at that position.
    LexHexDigitExpected,
    /// "Binary digit expected." (TS 1177): a `0b` literal has no binary
    /// digits at the position where one was required.
    LexBinaryDigitExpected,
    /// "Octal digit expected." (TS 1178): an `0o` literal has no octal
    /// digits at the position where one was required.
    LexOctalDigitExpected,
    /// "Numeric separators are not allowed here." (TS 6188): a `_` sits at a
    /// forbidden position inside a numeric literal (a digit-fragment start or
    /// the literal's final character).
    LexNumericSeparatorNotAllowed,
    /// "Multiple consecutive numeric separators are not permitted." (TS
    /// 6189): two `_` separators appear back to back inside a numeric
    /// literal; anchored on the second separator character.
    LexConsecutiveNumericSeparators,
    /// "Invalid character." (TS 1127): a `\` starts a malformed identifier
    /// Unicode escape (`\uXXXX`/`\u{X…}`); anchored zero-width at the
    /// backslash. DevEco's scanner reports it before re-lexing the rest of
    /// the identifier.
    LexUnicodeEscapeInvalid,
    /// "Identifier expected." (TS 1003): a member or declaration name was
    /// required but the current token cannot start one; anchored on the
    /// current token (oracle probes `model?.`, `function (`).
    IdentifierExpected,
    /// "Type expected." (TS 1110): a type annotation position reached a
    /// token that cannot start a type; anchored on the current token
    /// (baseline `type-missing-after-colon`).
    TypeExpected,
    /// "Expression or comma expected." (TS 1137): an array literal element
    /// position reached a token that cannot start an element (oracle probe
    /// `[1, 2, ;`); the list stops so the following statement stays a
    /// sibling.
    ExpressionOrCommaExpected,
    /// "Variable declaration expected." (TS 1134): a declarator name
    /// position reached a token that cannot start a binding; anchored on
    /// the current token, one report per junk token until the declarator
    /// list can end (baseline `decl-missing-variable-name`).
    VariableDeclarationExpected,
    /// "An extended Unicode escape value must be between 0x0 and 0x10FFFF
    /// inclusive." (TS 1198): a string-literal `\u{…}` escape decodes above
    /// 0x10FFFF; anchored zero-width at the closing `}`.
    LexUnicodeEscapeValueOutOfRange,
    /// "Unterminated Unicode escape sequence." (TS 1199): a string-literal
    /// `\u{…}` escape meets a non-hex character (or the literal's
    /// terminator) before its closing `}`; anchored zero-width at that
    /// stop position.
    LexUnterminatedUnicodeEscape,
    /// "A bigint literal cannot use exponential notation." (TS 1352): a
    /// bigint literal carries an exponent; the whole literal is the range.
    LexBigIntExponentialNotation,
    /// "A bigint literal must be an integer." (TS 1353): a bigint literal
    /// carries a fraction; the whole literal is the range.
    LexBigIntMustBeInteger,
    UnexpectedToken,
    UnexpectedEof,
    /// "Nesting is too deep." (Rust-specific, code 2008): the input nests
    /// past the parser's recursion budget
    /// ([`crate::parser`]'s `MAX_PARSE_DEPTH`); anchored on the token
    /// where the refused production would have started, with the over-deep
    /// construct consumed as an `Error` node so the enclosing structure still
    /// closes normally. One over-deep construct can carry more than one
    /// report when its entry point reaches more than one refused production
    /// (see the parser module's measured counts).
    ///
    /// Deliberately diverges from the reference, which has no depth
    /// diagnostic: probed with the DevEco oracle, nested blocks/`while`s up
    /// to 1000 levels parse silently and 2000 nested blocks (or 5000 nested
    /// parens) die with a JavaScript `RangeError: Maximum call stack size
    /// exceeded`. See the parser's "Recursion budget" module documentation.
    NestingTooDeep,
    /// "Declaration or statement expected." (TS 1128): an `else` reached at
    /// statement position without a preceding `if` (orphan or duplicate);
    /// anchored on the keyword token.
    DeclarationExpected,
    /// "'catch' or 'finally' expected." (TS 1472): a `try` block with no
    /// `catch`/`finally` handler after it; anchored on the first token
    /// after the try block.
    CatchFinallyExpected,
    /// "Expression expected." (TS 1109): a `...` spread token reached in a
    /// bare expression position (initializer, assignment RHS, `return` or
    /// conditional operand); anchored on the `...` token. Call arguments,
    /// array/object literals, and parameter/binding lists consume `...`
    /// themselves and never produce this kind.
    ExpressionExpected,
    /// "Unexpected token. A constructor, method, accessor, or property was
    /// expected." (TS 1068): a class/struct body reached a token that cannot
    /// start a member; anchored on that token. DevEco probes:
    /// `class A { x() {}, y() {} }`, `class A { , y }`, `class A { = 1 }`,
    /// `class A { {} }`, `class A { x {} }` and `class A { 1n }` all report
    /// it (see `parse_items` for which tokens the body then skips and which
    /// end it).
    ClassMemberExpected,
    /// "Property or signature expected." (TS 1131): an interface body or a
    /// type literal reached a token that cannot start a type member;
    /// anchored on that token. DevEco probes: `interface I { x {} }` and
    /// `interface I { x = 1 }` report it on `x` and end the body, leaving
    /// `x …` to the enclosing statement list (TS 1005/TS 1128 follow from
    /// that re-parse); `interface I { x! }` behaves the same way.
    PropertyOrSignatureExpected,
    /// "An instantiation expression cannot be followed by a property access."
    /// (TS 1477): a bare instantiation expression (`f<number>`, the parser's
    /// `ExpressionWithTypeArguments`) reaches a `.` or a member-selecting
    /// `?.`; anchored on the `<…>` type-argument group. DevEco probes:
    /// `a<b>.c;`, `a<b>\n.c;`, `obj.f<number>.c;`, `a<b>?.c;`,
    /// `a<b>?.c.d;`, `a<b>?.c();`, `f<T>.x = 1;` and `x = a<b>?.c;` report it,
    /// while `a<b>?.[0];` / `a<b>?.();` (element access and call), `a<b>?.;`
    /// (no member name), `a<b> as any;`, `(a<b>).c;`, `a<b>()` and
    /// `new a<b>().c;` do not.
    InstantiationExpressionPropertyAccess,
    /// A static ETS character literal (`c'…'`) does not decode to exactly one
    /// UTF-16 code unit. Anchored on the
    /// whole literal. Only [`crate::LanguageMode::EtsStatic`] can produce it.
    EtsCharLiteralLength,
    /// A `package` declaration appeared outside the top level or a namespace
    /// Anchored on the
    /// `package` keyword.
    EtsPackageNotTopLevel,
    /// A `package` declaration carried a decorator, `export` or a modifier.
    /// Only a bare `package` at declaration start is a declaration. Anchored
    /// on the `package` keyword.
    EtsPackagePrefixed,
    /// A static ETS enum underlying type is not one of the supported types.
    /// Anchored on the `: type` annotation.
    EtsEnumUnderlyingType,
    /// A member of a non-integer static ETS enum has no initializer. Anchored
    /// on the member.
    EtsEnumMemberInitializerRequired,
    /// A modifier is not allowed on this declaration in static ETS. Anchored
    /// on the modifier token.
    EtsModifierNotAllowed,
    /// Whitespace separates `@` from `interface` in a static ETS annotation
    /// declaration. Anchored on the gap between the two tokens.
    EtsAnnotationWhitespace,
    /// A static ETS annotation declaration is not at the top level. Anchored
    /// on `@interface`.
    EtsAnnotationNotTopLevel,
    /// A static ETS annotation argument is not a constant literal shape.
    /// Anchored on the offending value.
    EtsInvalidAnnotationValue,
    /// An object argument to a static ETS annotation uses a shorthand or
    /// method member instead of `name: value`. Anchored on the member.
    EtsAnnotationArgumentInitializer,
    /// A static ETS annotation receives more than one argument. Anchored on
    /// the second argument.
    EtsAnnotationSingleArgument,
    /// A static ETS array creation dimension is empty (`new int[]`). Anchored
    /// on the closing `]`.
    EtsArrayDimensionRequired,
    MissingSemicolon,
    MissingBrace,
    /// "'{' or ';' expected." (TS 1144): a function or method body that does
    /// not open where the reference requires it — the current token is neither
    /// `{` nor one of the forms its body-or-semicolon rule accepts (`;`, a
    /// closer, end of file, or the ASI boundary of a bodyless signature).
    /// Anchored on the token that should have opened the body; the reference
    /// gives the construct an *empty* block without consuming that token, so
    /// the enclosing production re-parses the run (DevEco probe
    /// `class C { m(): this<T> {} }` → 1144 on the `<` + 1128 on the stray `}`).
    ///
    /// Deliberately distinct from [`Self::MissingBrace`]: that kind collects the
    /// missing-`{`/missing-`}` conditions the reference answers with TS 1005
    /// (unclosed type literal, mapped type, arrow or function body, class or
    /// struct body, …), whose Rust-specific 2004 is pinned by the tests that
    /// exercise those sites. This is the only 1144 site.
    BraceOrSemicolonExpected,
    MissingParen,
    MalformedImport,
    MalformedExport,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    pub range: TextRange,
    pub message: String,
    /// Kind when known; `None` maps to `SyntaxUnexpectedToken`.
    pub kind: Option<SyntaxErrorKind>,
}

impl SyntaxError {
    pub fn new(range: TextRange, message: impl Into<String>) -> Self {
        Self {
            range,
            message: message.into(),
            kind: None,
        }
    }

    pub fn with_kind(range: TextRange, kind: SyntaxErrorKind, message: impl Into<String>) -> Self {
        Self {
            range,
            message: message.into(),
            kind: Some(kind),
        }
    }
}
