use arkts_lsp::syntax::error::SyntaxErrorKind;
use arkts_lsp::syntax::{
    BindingKind, FunctionSignature, GreenElement, GreenNode, Item, ItemKind, ParameterVisibility,
    ParseConfig, ParseOutput, SyntaxError, SyntaxFeature, SyntaxKind, TokenKind, lex, parse,
    parse_with_config, reserved_word,
};
use arkts_lsp::text::TextRange;

fn kinds(source: &str) -> Vec<TokenKind> {
    lex(source)
        .tokens
        .into_iter()
        .map(|token| token.kind)
        .collect()
}

fn error_kinds(errors: &[SyntaxError]) -> Vec<arkts_lsp::syntax::error::SyntaxErrorKind> {
    errors.iter().filter_map(|error| error.kind).collect()
}

fn count_nodes(root: &GreenNode, kind: SyntaxKind) -> usize {
    fn collect(node: &GreenNode, kind: SyntaxKind, count: &mut usize) {
        if node.kind() == kind {
            *count += 1;
        }
        for child in node.children() {
            if let GreenElement::Node(child) = child {
                collect(&child, kind, count);
            }
        }
    }
    let mut count = 0;
    collect(root, kind, &mut count);
    count
}

/// Every node's kind and absolute range, in pre-order. The compatibility
/// outline records item ranges; a CST-node assertion (the reference's
/// `ReturnStatement` vs an expression statement) needs the green tree.
fn node_ranges(root: &GreenNode) -> Vec<(SyntaxKind, TextRange)> {
    fn collect(node: &GreenNode, start: usize, ranges: &mut Vec<(SyntaxKind, TextRange)>) {
        ranges.push((
            node.kind(),
            range(start, start + usize::from(node.text_len())),
        ));
        let mut cursor = start;
        for child in node.children() {
            let advance = usize::from(child.text_len());
            if let GreenElement::Node(node) = &child {
                collect(node, cursor, ranges);
            }
            cursor += advance;
        }
    }
    let mut ranges = Vec::new();
    collect(root, 0, &mut ranges);
    ranges
}

/// Every function signature under `item`, in source order.
///
/// An arrow's signature hangs off the `ArrowFunction` item the parser attaches
/// to its declarator, so a test over `const f = (public) => {}` reaches it
/// through the declarator's members rather than `items[0].signature`.
fn signatures(item: &Item) -> Vec<&FunctionSignature> {
    fn walk<'a>(item: &'a Item, out: &mut Vec<&'a FunctionSignature>) {
        if let Some(signature) = &item.signature {
            out.push(signature);
        }
        for member in &item.members {
            walk(member, out);
        }
    }
    let mut out = Vec::new();
    walk(item, &mut out);
    out
}

/// The one signature under `item`, asserting there is exactly one.
fn only_signature(item: &Item) -> &FunctionSignature {
    let signatures = signatures(item);
    assert_eq!(signatures.len(), 1, "one signature");
    signatures[0]
}

fn range(start: usize, end: usize) -> TextRange {
    TextRange::new((start as u32).into(), (end as u32).into())
}

fn assert_no_errors(output: &ParseOutput) {
    assert!(output.errors.is_empty(), "{:?}", output.errors);
}

fn duplicate_binding_errors(errors: &[SyntaxError]) -> Vec<&SyntaxError> {
    errors
        .iter()
        .filter(|error| error.message.starts_with("duplicate binding identifier '"))
        .collect()
}

/// Asserts a duplicate-binding error is anchored exactly on `[start, end)`
/// and that the source slice there is `name` (guards offset arithmetic).
fn assert_anchored_on(source: &str, error: &SyntaxError, name: &str, start: usize, end: usize) {
    assert_eq!(&source[start..end], name, "offsets must point at {name:?}");
    assert_eq!(
        error.range,
        TextRange::new((start as u32).into(), (end as u32).into())
    );
}

#[test]
fn lexer_uses_longest_punctuation_match_and_keeps_eof() {
    assert_eq!(
        kinds("a?.b ??= c === d => e ... f"),
        [
            TokenKind::Ident,
            TokenKind::QuestionDot,
            TokenKind::Ident,
            TokenKind::QuestionQuestionEq,
            TokenKind::Ident,
            TokenKind::EqEqEq,
            TokenKind::Ident,
            TokenKind::Arrow,
            TokenKind::Ident,
            TokenKind::Ellipsis,
            TokenKind::Ident,
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lexer_covers_assignment_and_decimal_optional_chain_boundaries() {
    assert_eq!(
        kinds("a &&= b ||= .5; a?.b; a?.3:0"),
        [
            TokenKind::Ident,
            TokenKind::AmpAmpEq,
            TokenKind::Ident,
            TokenKind::PipePipeEq,
            TokenKind::Number,
            TokenKind::Semi,
            TokenKind::Ident,
            TokenKind::QuestionDot,
            TokenKind::Ident,
            TokenKind::Semi,
            TokenKind::Ident,
            TokenKind::Question,
            TokenKind::Number,
            TokenKind::Colon,
            TokenKind::Number,
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lexer_reports_unterminated_and_invalid_inputs_without_panicking() {
    for (source, expected) in [
        (
            "'open",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexUnterminatedString,
        ),
        (
            "`open",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexUnterminatedTemplate,
        ),
        (
            "/* open",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexUnterminatedComment,
        ),
        (
            "\\",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexUnicodeEscapeInvalid,
        ),
    ] {
        let output = lex(source);
        assert!(
            error_kinds(&output.errors).contains(&expected),
            "source: {source:?}"
        );
        assert_eq!(
            output.tokens.last().map(|token| token.kind),
            Some(TokenKind::Eof)
        );
    }
}

/// Unterminated strings/templates/comments, radix digit expectations, and
/// numeric separators carry the ranges the committed DevEco baseline reports
/// (TS 1002/1010/1125/1160/1177/1178/6188/6189): zero-width where a scan
/// stopped, spanning the stray decimal digit run for the radix comma case,
/// and one character wide on the violating separator for 6188/6189.
#[test]
fn lexer_anchors_unterminated_and_radix_errors_like_the_reference() {
    for (source, kind, range) in [
        (
            "'open",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexUnterminatedString,
            (5, 5),
        ),
        (
            "const value = 'open\nconst after = 1;",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexUnterminatedString,
            (19, 19),
        ),
        (
            "`open ${name};",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexUnterminatedTemplate,
            (14, 14),
        ),
        (
            "const before = 1; /* open",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexUnterminatedComment,
            (25, 25),
        ),
        (
            "0x",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexHexDigitExpected,
            (2, 2),
        ),
        (
            "0b",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexBinaryDigitExpected,
            (2, 2),
        ),
        (
            "0o89",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexOctalDigitExpected,
            (2, 2),
        ),
        // DevEco stops the radix literal at `0b10` and reports the stray
        // decimal digit run with "',' expected." (TS 1005).
        (
            "0b102",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexCommaExpected,
            (4, 5),
        ),
        // Baseline `lex-numeric-double-separator`: one 6189 per violating
        // separator, anchored on the second `_` (one character wide).
        (
            "const a = 1__2;\nconst after = 1;",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexConsecutiveNumericSeparators,
            (12, 13),
        ),
        // Baseline `lex-numeric-trailing-separator`: the final `_` is a
        // forbidden position, reported one character wide on the `_`.
        (
            "const a = 1_;\nconst after = 1;",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexNumericSeparatorNotAllowed,
            (11, 12),
        ),
        // Baseline `lex-numeric-separator-before-fraction`: the `_` before
        // the fraction is trailing for the integer fragment and reported
        // with 6188 too.
        (
            "const a = 1_.5;\nconst after = 1;",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexNumericSeparatorNotAllowed,
            (11, 12),
        ),
    ] {
        let output = lex(source);
        assert_eq!(
            error_kinds(&output.errors),
            [kind],
            "source: {source:?}, errors: {:?}",
            output.errors
        );
        let error = &output.errors[0];
        assert_eq!(
            (
                usize::from(error.range.start()),
                usize::from(error.range.end())
            ),
            range,
            "source: {source:?}"
        );
    }
}

/// Numeric separators are validated per TypeScript scanner rules
/// (TS 6188/6189): one report per violating separator, anchored on the
/// separator character, while the literal still scans as a single recovery
/// token. Bigint suffix misuse keeps the Rust-specific whole-literal report.
#[test]
fn lexer_rejects_invalid_numeric_separator_positions_and_radix_digits() {
    use arkts_lsp::syntax::error::SyntaxErrorKind::{
        LexConsecutiveNumericSeparators, LexNumericSeparatorNotAllowed,
    };
    for (source, kind, range, message) in [
        (
            "0x_1",
            LexNumericSeparatorNotAllowed,
            (2, 3),
            "Numeric separators are not allowed here.",
        ),
        (
            "0b1__0",
            LexConsecutiveNumericSeparators,
            (4, 5),
            "Multiple consecutive numeric separators are not permitted.",
        ),
        (
            "1__0",
            LexConsecutiveNumericSeparators,
            (2, 3),
            "Multiple consecutive numeric separators are not permitted.",
        ),
        (
            "1_",
            LexNumericSeparatorNotAllowed,
            (1, 2),
            "Numeric separators are not allowed here.",
        ),
        (
            "1._0",
            LexNumericSeparatorNotAllowed,
            (2, 3),
            "Numeric separators are not allowed here.",
        ),
        (
            "1e_2",
            LexNumericSeparatorNotAllowed,
            (2, 3),
            "Numeric separators are not allowed here.",
        ),
        (
            "1e2_",
            LexNumericSeparatorNotAllowed,
            (3, 4),
            "Numeric separators are not allowed here.",
        ),
        // The range must point at the separator character itself.
        (
            "1__2_3",
            LexConsecutiveNumericSeparators,
            (2, 3),
            "Multiple consecutive numeric separators are not permitted.",
        ),
    ] {
        let output = lex(source);
        assert_eq!(
            error_kinds(&output.errors),
            [kind],
            "source: {source:?}, errors: {:?}",
            output.errors
        );
        assert_eq!(output.errors.len(), 1, "source: {source:?}");
        let error = &output.errors[0];
        assert_eq!(
            (
                usize::from(error.range.start()),
                usize::from(error.range.end())
            ),
            range,
            "separator range in {source:?}"
        );
        assert_eq!(error.message, message, "message in {source:?}");
        assert_eq!(
            usize::from(output.tokens[0].range.end()),
            source.len(),
            "invalid literal should remain one recovery token: {source:?}"
        );
        assert_eq!(
            output.tokens[0].kind,
            TokenKind::Number,
            "token kind for {source:?}"
        );
    }

    // BigInt suffix misuse keeps the whole literal as one BigInt recovery
    // token but reports the DevEco codes captured in the baseline
    // (`lex-bigint-*`, gap plan §7.8): a fraction is TS 1353 and an
    // exponent is TS 1352, spanning the whole literal.
    use arkts_lsp::syntax::error::SyntaxErrorKind::{
        LexBigIntExponentialNotation, LexBigIntMustBeInteger,
    };
    for (source, kind, message) in [
        (
            "1.5n",
            LexBigIntMustBeInteger,
            "A bigint literal must be an integer.",
        ),
        (
            "1.0n",
            LexBigIntMustBeInteger,
            "A bigint literal must be an integer.",
        ),
        (
            "1e2n",
            LexBigIntExponentialNotation,
            "A bigint literal cannot use exponential notation.",
        ),
    ] {
        let output = lex(source);
        assert_eq!(
            error_kinds(&output.errors),
            [kind],
            "source: {source:?}, errors: {:?}",
            output.errors
        );
        let error = &output.errors[0];
        assert_eq!(
            (
                usize::from(error.range.start()),
                usize::from(error.range.end())
            ),
            (0, source.len()),
            "bigint misuse spans the whole literal in {source:?}"
        );
        assert_eq!(error.message, message, "message in {source:?}");
        assert_eq!(output.tokens[0].kind, TokenKind::BigInt);
        assert_eq!(
            usize::from(output.tokens[0].range.end()),
            source.len(),
            "invalid literal should remain one recovery token: {source:?}"
        );
    }

    // An empty exponent (`1e`, `1e+`) reports TS 1124 "Digit expected."
    // zero-width at the scan stop (baseline `lex-empty-exponent`); the
    // literal stays one Number recovery token.
    use arkts_lsp::syntax::error::SyntaxErrorKind::LexDigitExpected;
    for (source, at) in [("1e", 2), ("1e+", 3)] {
        let output = lex(source);
        assert_eq!(
            error_kinds(&output.errors),
            [LexDigitExpected],
            "source: {source:?}, errors: {:?}",
            output.errors
        );
        let error = &output.errors[0];
        assert_eq!(
            (
                usize::from(error.range.start()),
                usize::from(error.range.end())
            ),
            (at, at),
            "1124 is zero-width at the scan stop in {source:?}"
        );
        assert_eq!(error.message, "Digit expected.", "message in {source:?}");
        assert_eq!(output.tokens[0].kind, TokenKind::Number);
        assert_eq!(usize::from(output.tokens[0].range.end()), source.len());
    }

    // `1en` composes both defects in the reference's emission order: 1124
    // zero-width at the empty exponent, then 1352 over the whole literal.
    let composed_bigint = lex("1en");
    let composed_bigint_errors: Vec<(usize, usize, &str)> = composed_bigint
        .errors
        .iter()
        .map(|error| {
            (
                usize::from(error.range.start()),
                usize::from(error.range.end()),
                error.message.as_str(),
            )
        })
        .collect();
    assert_eq!(
        composed_bigint_errors,
        [
            (2, 2, "Digit expected."),
            (0, 3, "A bigint literal cannot use exponential notation."),
        ],
        "composed bigint defects: {composed_bigint_errors:?}"
    );
    assert_eq!(composed_bigint.tokens[0].kind, TokenKind::BigInt);
    assert_eq!(usize::from(composed_bigint.tokens[0].range.end()), 3);

    // A radix literal whose stray decimal run is separated from the valid
    // radix digits by a separator reports both anchored defects: TS 6188 on
    // the separator (the digit run ends there) and the stray-run "','
    // expected." (TS 1005) over the stray run, matching DevEco's scanner +
    // parser pair; the literal still scans as one recovery token.
    let composed = lex("0b1_2;");
    let composed_errors: Vec<(usize, usize, &str)> = composed
        .errors
        .iter()
        .map(|error| {
            (
                usize::from(error.range.start()),
                usize::from(error.range.end()),
                error.message.as_str(),
            )
        })
        .collect();
    assert_eq!(
        composed_errors,
        [
            (3, 4, "Numeric separators are not allowed here."),
            (4, 5, "',' expected."),
        ],
        "composed radix separator defects: {composed_errors:?}"
    );
    assert_eq!(composed.tokens[0].kind, TokenKind::Number);
    assert_eq!(usize::from(composed.tokens[0].range.end()), 5);

    for source in ["0b10_10", "0o7_5", "0xff_ff", "1_000", "1.2_5", "1e2_0"] {
        let output = lex(source);
        assert!(
            output.errors.is_empty(),
            "source: {source:?}, errors: {:?}",
            output.errors
        );
        assert_eq!(output.tokens[0].kind, TokenKind::Number);
    }
    assert!(lex("1_000n").errors.is_empty(), "1_000n");
}

/// Malformed identifier Unicode escapes report TS 1127 "Invalid character."
/// zero-width anchored at the backslash (baseline `lex-unicode-escape-*`,
/// gap plan §7.3). The escape stays part of one identifier token and the
/// token stream continues normally after it.
#[test]
fn lexer_anchors_malformed_identifier_unicode_escapes_like_the_reference() {
    use arkts_lsp::syntax::error::SyntaxErrorKind::LexUnicodeEscapeInvalid;
    for (source, range) in [
        ("const \\u12x = 1;", (6, 6)),
        ("const \\uD800x = 1;", (6, 6)),
        ("const \\u{110000}x = 1;", (6, 6)),
        ("\\uZZZZ", (0, 0)),
        ("const \\u{} = 1;", (6, 6)),
    ] {
        let output = lex(source);
        assert_eq!(
            error_kinds(&output.errors),
            [LexUnicodeEscapeInvalid],
            "source: {source:?}, errors: {:?}",
            output.errors
        );
        let error = &output.errors[0];
        assert_eq!(
            (
                usize::from(error.range.start()),
                usize::from(error.range.end())
            ),
            range,
            "1127 is zero-width at the backslash in {source:?}"
        );
        assert_eq!(error.message, "Invalid character.");
    }

    // Baseline `lex-unicode-escape-short`: the malformed escape is reported
    // once; DevEco's scanner drops the backslash alone and re-lexes from the
    // next character, so the declarator name is `u12x` — pinned by the
    // committed baseline tree (Identifier 0:7-0:11) and the oracle probe
    // (`const \u12x = 1;` reports only the zero-width 1127).
    let short = lex("const \\u12x = 1;\nconst after = 2;");
    let ident_texts: Vec<&str> = short
        .tokens
        .iter()
        .filter(|token| token.kind == TokenKind::Ident)
        .map(|token| {
            &"const \\u12x = 1;\nconst after = 2;"
                [usize::from(token.range.start())..usize::from(token.range.end())]
        })
        .collect();
    assert_eq!(
        ident_texts,
        ["const", "u12x", "const", "after"],
        "the dropped backslash stays outside the token stream and later tokens survive"
    );
    assert_eq!(
        short
            .tokens
            .iter()
            .map(|token| token.kind)
            .collect::<Vec<_>>(),
        [
            TokenKind::Ident,
            TokenKind::Ident,
            TokenKind::Eq,
            TokenKind::Number,
            TokenKind::Semi,
            TokenKind::Ident,
            TokenKind::Ident,
            TokenKind::Eq,
            TokenKind::Number,
            TokenKind::Semi,
            TokenKind::Eof,
        ],
        "token stream is continuous around the zero-width 1127 report"
    );
}

/// Characters that cannot start any token (`#` outside a private-name
/// context, currency symbols) report TS 1127 "Invalid character." anchored
/// on the offending character, one character wide (gap plan §7.8 decision:
/// the non-backslash illegal-character report converges to the reference's
/// 1127 instead of the Rust-specific 1001). The `#`-prefixed private
/// identifier form stays diagnostic-free, matching the reference.
#[test]
fn lexer_anchors_non_backslash_illegal_characters_one_character_wide() {
    use arkts_lsp::syntax::error::SyntaxErrorKind::LexInvalidCharacter;

    for (source, range) in [
        ("const value = #;", (14, 15)),
        ("const value = £;", (14, 16)),
        ("const value = €;", (14, 17)),
        ("#", (0, 1)),
    ] {
        let output = lex(source);
        assert_eq!(
            error_kinds(&output.errors),
            [LexInvalidCharacter],
            "source: {source:?}, errors: {:?}",
            output.errors
        );
        let error = &output.errors[0];
        assert_eq!(
            (
                usize::from(error.range.start()),
                usize::from(error.range.end())
            ),
            range,
            "1127 covers exactly the offending character in {source:?}"
        );
        assert_eq!(error.message, "Invalid character.");
    }

    // A `#` followed by an identifier stays a private-name token with no
    // diagnostic (baseline `lex-private-name-outside-class`).
    assert!(
        lex("const value = #private;").errors.is_empty(),
        "#private outside a class must stay diagnostic-free"
    );
}

/// The UTF-8 encoding of U+FEFF, the file-leading byte-order mark
/// is about. Written as `\u{FEFF}` so the test source itself is plain UTF-8
/// without a hidden mark of its own.
const BOM: &str = "\u{FEFF}";

/// A file-leading BOM is an encoding marker, not source text: `lex` skips it
/// and reports nothing ( — three real `.ets` files of the
/// `sample-project` sample open with U+FEFF, hvigor compiles them,
/// and the checker reported TS 1127 at 1:1 for each).
///
/// The mark is skipped **in place**: the token stream is the unmarked file's,
/// and every token after the mark carries the offset it has in the text that
/// was handed in. That is the property the checker's `offset` field and the
/// UTF-16 projection of `analysis`/`features` both rest on, so it is pinned
/// token by token rather than by "no diagnostics" alone.
#[test]
fn lexer_treats_a_file_leading_byte_order_mark_as_trivia() {
    let marked = format!("{BOM}const value = 1;\n");
    let plain = "const value = 1;\n";

    let lexed = lex(&marked);
    assert!(lexed.errors.is_empty(), "errors: {:?}", lexed.errors);

    let reference = lex(plain);
    assert_eq!(
        lexed
            .tokens
            .iter()
            .map(|token| token.kind)
            .collect::<Vec<_>>(),
        reference
            .tokens
            .iter()
            .map(|token| token.kind)
            .collect::<Vec<_>>(),
        "the mark contributes no token kind of its own"
    );
    for (token, unmarked) in lexed.tokens.iter().zip(&reference.tokens) {
        let start = usize::from(token.range.start());
        let end = usize::from(token.range.end());
        assert_eq!(
            (start, end),
            (
                usize::from(unmarked.range.start()) + BOM.len(),
                usize::from(unmarked.range.end()) + BOM.len()
            ),
            "every range keeps its offset in the marked text"
        );
        assert_eq!(
            &marked[start..end],
            &plain[usize::from(unmarked.range.start())..usize::from(unmarked.range.end())],
            "and names the same text"
        );
    }
    assert_eq!(
        lexed.tokens.last().map(|token| token.range),
        Some(TextRange::new(
            (marked.len() as u32).into(),
            (marked.len() as u32).into()
        )),
        "the EOF token anchors at the marked text's end"
    );

    // A file that is nothing but a mark is empty source, not one illegal
    // character: one EOF token, no report.
    let only_mark = lex(BOM);
    assert!(
        only_mark.errors.is_empty(),
        "errors: {:?}",
        only_mark.errors
    );
    assert_eq!(only_mark.tokens.len(), 1);
    assert_eq!(only_mark.tokens[0].kind, TokenKind::Eof);

    // Skipping the mark in the lexer must not lose it from the lossless CST:
    // the trivia walk re-emits the `[0, 3)` gap, so the tree still
    // reconstructs the input byte for byte and adds no item of its own.
    let tree = parse(&marked);
    assert!(tree.errors.is_empty(), "errors: {:?}", tree.errors);
    assert_eq!(
        tree.green.text(),
        marked,
        "the CST stays lossless over a marked file"
    );
    assert_eq!(
        tree.module.items.len(),
        parse(plain).module.items.len(),
        "the mark is not an item"
    );

    // The mark is not trivia that eats the next line: `#!` right after it is
    // still the file's first line, so the shebang is skipped as usual.
    const SHEBANG: &str = "#!/usr/bin/env arkts\n";
    let shebang = lex(&format!("{BOM}{SHEBANG}const after = 1;\n"));
    assert!(shebang.errors.is_empty(), "errors: {:?}", shebang.errors);
    assert_eq!(shebang.tokens[0].kind, TokenKind::Ident);
    assert_eq!(
        usize::from(shebang.tokens[0].range.start()),
        BOM.len() + SHEBANG.len(),
        "the shebang after the mark is leading trivia, not tokens"
    );
}

/// Skipping the mark must not skip the character after it — the failure mode a
/// "drop the first character" fix would have. A real illegal character keeps
/// its own TS 1127 report at its own offset, with and without a preceding
/// mark, and the report covers the character rather than the mark.
#[test]
fn lexer_reports_real_illegal_characters_after_a_file_leading_byte_order_mark() {
    use arkts_lsp::syntax::error::SyntaxErrorKind::LexInvalidCharacter;

    for (source, range, character) in [
        // The mark sits at bytes 0..3 and is *not* the report; the offending
        // character follows it at 3.
        (format!("{BOM}£"), (3, 5), "£"),
        (format!("{BOM}#"), (3, 4), "#"),
        // A four-byte character covers both of its UTF-16 code units.
        (format!("{BOM}😀"), (3, 7), "😀"),
        // The mark shifts the whole line without moving the report: the `£`
        // is at 17, which is 14 + BOM.len() of the unmarked twin below.
        (
            format!("{BOM}const value = £;\nconst after = 1;\n"),
            (17, 19),
            "£",
        ),
    ] {
        let output = lex(&source);
        assert_eq!(
            error_kinds(&output.errors),
            [LexInvalidCharacter],
            "source: {source:?}, errors: {:?}",
            output.errors
        );
        let error = &output.errors[0];
        assert_eq!(
            (
                usize::from(error.range.start()),
                usize::from(error.range.end())
            ),
            range,
            "1127 covers the offending character, not the mark, in {source:?}"
        );
        assert_eq!(&source[range.0..range.1], character);
        assert_eq!(error.message, "Invalid character.");
    }

    // Without a mark, an illegal character in the very first position is
    // still reported at that position — the unmarked behavior is unchanged,
    // and the first character is never dropped as if it were a mark.
    for (source, range) in [("£", (0, 2)), ("#", (0, 1)), ("😀", (0, 4))] {
        let output = lex(source);
        assert_eq!(
            error_kinds(&output.errors),
            [LexInvalidCharacter],
            "source: {source:?}, errors: {:?}",
            output.errors
        );
        assert_eq!(
            (
                usize::from(output.errors[0].range.start()),
                usize::from(output.errors[0].range.end())
            ),
            range,
            "the unmarked twin of a marked case reports at {range:?} in {source:?}"
        );
    }
}

/// Malformed `\u` escapes inside string literals report the codes captured
/// in the committed baseline (`lex-string-unicode-escape-*`, gap plan
/// §7.2): TS 1125 "Hexadecimal digit expected." zero-width at the first
/// position where a hex digit was required, TS 1198 for an extended escape
/// value above 0x10FFFF zero-width at the closing `}`. The two remaining
/// malformed brace forms verified against the installed reference (but
/// outside the committed manifest) report TS 1199 "Unterminated Unicode
/// escape sequence." zero-width at the stop position. Every malformed
/// escape stays inside one String token ending at its closing quote.
#[test]
fn lexer_anchors_malformed_string_unicode_escapes_like_the_reference() {
    use arkts_lsp::syntax::error::SyntaxErrorKind::{
        LexHexDigitExpected, LexUnicodeEscapeValueOutOfRange, LexUnterminatedUnicodeEscape,
    };

    for (source, at, kind, message) in [
        (
            "const text = \"\\uZZZZ\";",
            16,
            LexHexDigitExpected,
            "Hexadecimal digit expected.",
        ),
        (
            "const text = \"\\u12x\";",
            18,
            LexHexDigitExpected,
            "Hexadecimal digit expected.",
        ),
        (
            "const text = \"\\u12\";",
            18,
            LexHexDigitExpected,
            "Hexadecimal digit expected.",
        ),
        (
            "const text = \"\\u{}\";",
            17,
            LexHexDigitExpected,
            "Hexadecimal digit expected.",
        ),
        (
            "const text = \"\\u{110000}\";",
            23,
            LexUnicodeEscapeValueOutOfRange,
            "An extended Unicode escape value must be between 0x0 and 0x10FFFF inclusive.",
        ),
        (
            "const text = \"\\u{110\";",
            20,
            LexUnterminatedUnicodeEscape,
            "Unterminated Unicode escape sequence.",
        ),
        (
            "const text = \"\\u{1Z}\";",
            18,
            LexUnterminatedUnicodeEscape,
            "Unterminated Unicode escape sequence.",
        ),
    ] {
        let output = lex(source);
        assert_eq!(
            error_kinds(&output.errors),
            [kind],
            "source: {source:?}, errors: {:?}",
            output.errors
        );
        let error = &output.errors[0];
        assert_eq!(
            (
                usize::from(error.range.start()),
                usize::from(error.range.end())
            ),
            (at, at),
            "the escape diagnostic is zero-width in {source:?}"
        );
        assert_eq!(error.message, message, "message in {source:?}");
        // The literal remains a single String token ending at the closing
        // quote; the semicolon and later tokens survive.
        let string_token = output
            .tokens
            .iter()
            .find(|token| token.kind == TokenKind::String)
            .expect("String token");
        let quote = source.find('"').expect("opening quote");
        assert_eq!(
            &source[usize::from(string_token.range.start())..usize::from(string_token.range.end())],
            &source[quote..source.len() - 1],
            "the String token spans the quoted literal in {source:?}"
        );
        let string_index = output
            .tokens
            .iter()
            .position(|token| token.kind == TokenKind::String)
            .expect("String token");
        assert_eq!(output.tokens[string_index + 1].kind, TokenKind::Semi);
    }

    // Recovery around a malformed escape does not swallow the sibling
    // declaration on the following line (manifest shape).
    let multi = lex("const text = \"\\uZZZZ\";\nconst after = 1;");
    assert_eq!(
        error_kinds(&multi.errors),
        [LexHexDigitExpected],
        "single 1125 report across lines: {:?}",
        multi.errors
    );
    assert!(multi.tokens.iter().any(|token| {
        token.kind == TokenKind::Ident
            && &"const text = \"\\uZZZZ\";\nconst after = 1;"
                [usize::from(token.range.start())..usize::from(token.range.end())]
                == "after"
    }));

    for source in [
        "\"\\u0041\"",
        "\"\\u{41}\"",
        "\"\\u{10FFFF}\"",
        "\"caf\\u00e9 \\uD800 \\u{10400}\"",
    ] {
        let output = lex(source);
        assert!(
            output.errors.is_empty(),
            "valid escapes must not report in {source:?}: {:?}",
            output.errors
        );
        assert_eq!(
            output
                .tokens
                .iter()
                .map(|token| token.kind)
                .collect::<Vec<_>>(),
            [TokenKind::String, TokenKind::Eof],
            "token kinds in {source:?}"
        );
    }
}

#[test]
fn lexer_bounds_malformed_regexp_and_unicode_escape_recovery() {
    let regexp = lex("const value = /open\nconst after = 1;");
    assert_eq!(regexp.tokens[3].kind, TokenKind::Slash);
    assert!(regexp.tokens.iter().any(|token| {
        token.kind == TokenKind::Ident
            && &"const value = /open\nconst after = 1;"
                [usize::from(token.range.start())..usize::from(token.range.end())]
                == "after"
    }));

    let flags = lex("const value = /ok/ggz; const after = 1;");
    let regex = flags
        .tokens
        .iter()
        .find(|token| token.kind == TokenKind::Regex)
        .expect("regexp token");
    assert_eq!(
        &"const value = /ok/ggz; const after = 1;"
            [usize::from(regex.range.start())..usize::from(regex.range.end())],
        "/ok/ggz"
    );

    for source in [
        "const \\u0030name = 1; const after = 2;",
        "const \\u{} = 1; const after = 2;",
        "const \\u{110000} = 1; const after = 2;",
    ] {
        let output = lex(source);
        assert!(
            error_kinds(&output.errors)
                .contains(&arkts_lsp::syntax::error::SyntaxErrorKind::LexUnicodeEscapeInvalid),
            "source: {source:?}, errors: {:?}",
            output.errors
        );
        assert!(output.tokens.iter().any(|token| {
            token.kind == TokenKind::Ident
                && &source[usize::from(token.range.start())..usize::from(token.range.end())]
                    == "after"
        }));
    }
}

#[test]
fn lexer_accepts_unicode_identifier_escapes_and_ecmascript_continuations() {
    let output = lex("const \\u0061 = 1; let caf\\u00e9 = 2; const \\u{10400}x = 3; #\\u0061");
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(
        output
            .tokens
            .iter()
            .filter(|token| matches!(token.kind, TokenKind::Ident | TokenKind::PrivateIdent))
            .map(
                |token| &"const \\u0061 = 1; let caf\\u00e9 = 2; const \\u{10400}x = 3; #\\u0061"
                    [usize::from(token.range.start())..usize::from(token.range.end())]
            )
            .collect::<Vec<_>>(),
        [
            "const",
            "\\u0061",
            "let",
            "caf\\u00e9",
            "const",
            "\\u{10400}x",
            "#\\u0061"
        ]
    );
}

#[test]
fn lexer_distinguishes_regular_expressions_from_division() {
    assert_eq!(
        kinds("const matcher = /[a-z]+\\/item/giu; const ratio = total / count;"),
        [
            TokenKind::Ident,
            TokenKind::Ident,
            TokenKind::Eq,
            TokenKind::Regex,
            TokenKind::Semi,
            TokenKind::Ident,
            TokenKind::Ident,
            TokenKind::Eq,
            TokenKind::Ident,
            TokenKind::Slash,
            TokenKind::Ident,
            TokenKind::Semi,
            TokenKind::Eof,
        ]
    );
    assert_eq!(
        kinds("return /ok/;"),
        [
            TokenKind::Ident,
            TokenKind::Regex,
            TokenKind::Semi,
            TokenKind::Eof
        ]
    );
}

#[test]
fn lexer_tokenizes_template_interpolations_and_nested_templates() {
    assert_eq!(
        kinds("`hello ${user.name}, ${count + 1}!`"),
        [
            TokenKind::TemplateHead,
            TokenKind::Ident,
            TokenKind::Dot,
            TokenKind::Ident,
            TokenKind::TemplateMiddle,
            TokenKind::Ident,
            TokenKind::Plus,
            TokenKind::Number,
            TokenKind::TemplateTail,
            TokenKind::Eof,
        ]
    );
    assert_eq!(
        kinds("`outer ${{ value: `inner ${name}` }.value}`"),
        [
            TokenKind::TemplateHead,
            TokenKind::LBrace,
            TokenKind::Ident,
            TokenKind::Colon,
            TokenKind::TemplateHead,
            TokenKind::Ident,
            TokenKind::TemplateTail,
            TokenKind::RBrace,
            TokenKind::Dot,
            TokenKind::Ident,
            TokenKind::TemplateTail,
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lexer_reports_unterminated_template_interpolation() {
    for source in ["`open ${name", "`open ${{ name: 'value' }"] {
        let output = lex(source);
        assert_eq!(
            error_kinds(&output.errors),
            [arkts_lsp::syntax::error::SyntaxErrorKind::LexUnterminatedTemplate],
            "source: {source:?}"
        );
    }
}

/// Asserts that `source` lexes to exactly `expected` tokens followed by
/// `Eof`, comparing kinds and resolving every range through the source — a
/// span that is not a character boundary inside the input panics here, so
/// the slices double as the boundary contract.
fn assert_tokens(source: &str, expected: &[(TokenKind, &str)]) {
    let lexed = lex(source);
    assert_eq!(lexed.tokens.len(), expected.len() + 1, "source: {source:?}");
    assert_eq!(lexed.tokens[expected.len()].kind, TokenKind::Eof);
    for (index, (kind, text)) in expected.iter().enumerate() {
        let token = lexed.tokens[index];
        assert_eq!(token.kind, *kind, "source {source:?}, token {index}");
        assert_eq!(
            &source[usize::from(token.range.start())..usize::from(token.range.end())],
            *text,
            "source {source:?}, token {index}"
        );
    }
}

/// A template escape consumes one whole *character*, never a fixed number of
/// bytes: `\` followed by a multi-byte character used to step into the
/// middle of it and panic in the character-length helper ("byte index N is
/// not a char boundary"). The crash was reachable from an ordinary
/// `textDocument/didOpen`, so these cases pin both halves of the repair —
/// the walk advances past a whole character, and the spans it produces stay
/// on boundaries (resolving them through the source below would panic
/// otherwise). The escaped-character forms (`\$`, `` \` ``) also pin the
/// scan's semantics: an escaped character is literal text, it never opens an
/// interpolation and never terminates the template.
#[test]
fn lexer_consumes_a_whole_character_after_a_template_escape() {
    let cases: &[(&str, &[(TokenKind, &str)])] = &[
        // A three-byte CJK character and a four-byte astral character in the
        // tail segment.
        ("`\\中`", &[(TokenKind::Template, "`\\中`")]),
        ("`\\😀`", &[(TokenKind::Template, "`\\😀`")]),
        // The same characters in the middle segment reached after `${}`.
        (
            "`a${x}\\中${y}b`",
            &[
                (TokenKind::TemplateHead, "`a${"),
                (TokenKind::Ident, "x"),
                (TokenKind::TemplateMiddle, "}\\中${"),
                (TokenKind::Ident, "y"),
                (TokenKind::TemplateTail, "}b`"),
            ],
        ),
        (
            "`a${x}\\😀`",
            &[
                (TokenKind::TemplateHead, "`a${"),
                (TokenKind::Ident, "x"),
                (TokenKind::TemplateTail, "}\\😀`"),
            ],
        ),
        // An escaped backtick is literal text, so the CJK character behind it
        // and the final backtick still belong to the same template.
        ("`\\`中`", &[(TokenKind::Template, "`\\`中`")]),
        // An escaped `$` does not open an interpolation.
        ("`\\${x}`", &[(TokenKind::Template, "`\\${x}`")]),
    ];
    for (source, expected) in cases {
        let lexed = lex(source);
        assert!(lexed.errors.is_empty(), "{source:?}: {:?}", lexed.errors);
        assert_tokens(source, expected);
    }
}

/// The escape walk's end-of-input behaviour: a trailing lone `\` and an
/// escape over the final character both stop at the end of the source
/// instead of indexing past it. An unterminated segment keeps the TS 1160
/// anchor, zero-width at the end of the input.
#[test]
fn lexer_stops_the_template_escape_walk_at_end_of_input() {
    let cases: &[(&str, &[(TokenKind, &str)])] = &[
        // Lone backslash at the very end of the source.
        ("`a\\", &[(TokenKind::Template, "`a\\")]),
        ("`中\\", &[(TokenKind::Template, "`中\\")]),
        // A backslash immediately before the closing backtick escapes it, so
        // the template stays open to the end of the source.
        ("`中\\`", &[(TokenKind::Template, "`中\\`")]),
        // An escape over the final multi-byte character of an unterminated
        // template.
        ("`a\\中", &[(TokenKind::Template, "`a\\中")]),
        (
            "`a${x}\\中",
            &[
                (TokenKind::TemplateHead, "`a${"),
                (TokenKind::Ident, "x"),
                (TokenKind::TemplateTail, "}\\中"),
            ],
        ),
    ];
    for (source, expected) in cases {
        assert_tokens(source, expected);
        let lexed = lex(source);
        assert_eq!(
            error_kinds(&lexed.errors),
            [arkts_lsp::syntax::error::SyntaxErrorKind::LexUnterminatedTemplate],
            "source: {source:?}"
        );
        let at = source.len() as u32;
        assert_eq!(
            lexed.errors[0].range,
            TextRange::new(at.into(), at.into()),
            "source: {source:?}"
        );
    }
}

/// Exhaustive sweep over every short input built from the characters that
/// drive the scanner's byte-level walks (quote and template delimiters,
/// backslash, `${`, a slash, a newline) plus a character of every UTF-8 width
/// (one, two, three and four bytes), up to four units long. Exhaustive rather
/// than sampled because the whole family is small enough to enumerate and it
/// covers every position a byte-level skip can land on; a sampled input has
/// to guess which escape straddles a multi-byte character. Every case must
/// lex into tokens whose ranges are real character boundaries inside the
/// source — the parser and the feature layer slice the source by those
/// ranges — and must survive a parse whose lossless CST still reconstructs
/// the input, so an off-boundary span fails here at the point of impact
/// instead of in whatever consumes it first.
#[test]
fn lexer_spans_stay_on_character_boundaries_for_short_generated_inputs() {
    const ALPHABET: &[&str] = &[
        "`", "\\", "$", "{", "}", "'", "\"", "/", "\n", "a", "é", "中", "😀",
    ];
    fn sweep(prefix: &mut String, units: usize, check: &mut impl FnMut(&str)) {
        check(prefix);
        if units == 0 {
            return;
        }
        for unit in ALPHABET {
            prefix.push_str(unit);
            sweep(prefix, units - 1, check);
            prefix.truncate(prefix.len() - unit.len());
        }
    }
    let mut checked = 0usize;
    sweep(&mut String::new(), 4, &mut |source| {
        checked += 1;
        let lexed = lex(source);
        let mut previous_end = 0usize;
        for token in &lexed.tokens {
            let start = usize::from(token.range.start());
            let end = usize::from(token.range.end());
            assert!(
                start >= previous_end && end >= start && end <= source.len(),
                "source {source:?}: token {token:?} is out of order or out of range"
            );
            assert!(
                source.is_char_boundary(start) && source.is_char_boundary(end),
                "source {source:?}: token {token:?} is not on a character boundary"
            );
            previous_end = end;
        }
        assert_eq!(
            lexed.tokens.last().map(|token| token.kind),
            Some(TokenKind::Eof),
            "source: {source:?}"
        );
        assert_eq!(previous_end, source.len(), "source: {source:?}");
        for error in &lexed.errors {
            let start = usize::from(error.range.start());
            let end = usize::from(error.range.end());
            assert!(
                start <= end && end <= source.len(),
                "source {source:?}: error {error:?} is out of range"
            );
            assert!(
                source.is_char_boundary(start) && source.is_char_boundary(end),
                "source {source:?}: error {error:?} is not on a character boundary"
            );
        }
        let parsed = parse(source);
        assert_eq!(parsed.green.text(), source, "source: {source:?}");
    });
    assert_eq!(
        checked,
        (0..=4)
            .map(|power| ALPHABET.len().pow(power))
            .sum::<usize>()
    );
}

#[test]
fn parser_builds_declarations_decorators_and_nested_members() {
    let output = parse(
        "@Entry\n@Component\nstruct Page {\n  count: number = 0;\n  build() { Column() {} }\n}\n",
    );
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items.len(), 1);
    let page = &output.module.items[0];
    assert_eq!(page.kind, ItemKind::Struct);
    assert_eq!(page.name.as_deref(), Some("Page"));
    assert!(page.has_decorator("Entry"));
    assert!(page.has_decorator("Component"));
    assert_eq!(page.members.len(), 2);
    assert_eq!(page.members[0].kind, ItemKind::Field);
    assert_eq!(page.members[0].name.as_deref(), Some("count"));
    assert_eq!(page.members[1].kind, ItemKind::Function);
    assert_eq!(page.members[1].name.as_deref(), Some("build"));
    assert_eq!(output.module.folds.len(), 3);
}

#[test]
fn parser_extracts_import_and_export_module_specifiers() {
    let output =
        parse("import value, { helper as h } from './helper';\nexport { value } from './value';\n");
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items.len(), 2);
    assert_eq!(output.module.items[0].kind, ItemKind::Import);
    assert_eq!(output.module.items[0].module_path(), Some("./helper"));
    assert_eq!(
        output.module.items[0].import_names,
        ["value", "helper", "h"]
    );
    assert_eq!(output.module.items[1].kind, ItemKind::Export);
    assert_eq!(output.module.items[1].module_path(), Some("./value"));
    assert_eq!(output.module.items[1].export_names, ["value"]);
}

#[test]
fn parser_keeps_braced_initializers_inside_the_declaration() {
    let output = parse(
        "const point: Point = { x: 1, nested: { y: 2 } };\nconst callback = () => { return point.x; };",
    );
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items.len(), 2);
    assert_eq!(output.module.items[0].name.as_deref(), Some("point"));
    assert_eq!(output.module.items[1].name.as_deref(), Some("callback"));
}

#[test]
fn parser_accepts_object_and_array_binding_patterns() {
    for source in [
        "const { title, count: total = 0, ...rest } = model;",
        "const [first, , third = 3, ...tail] = values;",
    ] {
        let output = parse(source);
        assert!(output.errors.is_empty(), "{source}: {:?}", output.errors);
        assert_eq!(output.module.items.len(), 1, "{source}");
        assert_eq!(output.module.items[0].kind, ItemKind::Const, "{source}");
    }
}

#[test]
fn parser_does_not_treat_const_assertion_as_a_new_declaration() {
    let output = parse("const directions = ['up', 'down'] as const;");
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items.len(), 1);
    assert_eq!(output.module.items[0].name.as_deref(), Some("directions"));
}

#[test]
fn parser_recognizes_generic_functions_and_methods() {
    let output = parse(
        "function first<T extends Map<string, Array<number>>>(value: T): T { return value; }\nclass Box { map<T, U>(value: T, convert: (value: T) => U): U { return convert(value); } }",
    );
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items[0].kind, ItemKind::Function);
    assert_eq!(output.module.items[0].name.as_deref(), Some("first"));
    let class = &output.module.items[1];
    assert_eq!(class.kind, ItemKind::Class);
    assert_eq!(class.members.len(), 1);
    assert_eq!(class.members[0].kind, ItemKind::Function);
    assert_eq!(class.members[0].name.as_deref(), Some("map"));
}

#[test]
fn parser_builds_structured_function_parameters() {
    let source = "function render(@Inject service: Service, { title, count = 0 }: Model, [first, ...rest]: string[], suffix?: string = '!'): void {}";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    let signature = output.module.items[0]
        .signature
        .as_ref()
        .expect("function signature");
    assert_eq!(signature.parameters.len(), 4);
    assert_eq!(
        signature.parameters[0].binding.name.as_deref(),
        Some("service")
    );
    assert_eq!(signature.parameters[0].decorators[0].name, "Inject");
    assert_eq!(
        signature.parameters[1].binding.kind,
        BindingKind::ObjectPattern
    );
    assert_eq!(
        signature.parameters[2].binding.kind,
        BindingKind::ArrayPattern
    );
    assert!(signature.parameters[3].is_optional);
    assert!(signature.parameters[3].initializer_range.is_some());

    for parameter in &signature.parameters {
        let start = usize::from(parameter.range.start());
        let end = usize::from(parameter.range.end());
        assert!(start < end);
        assert!(source.is_char_boundary(start) && source.is_char_boundary(end));
        if let Some(range) = parameter.type_range {
            assert!(!source[usize::from(range.start())..usize::from(range.end())].is_empty());
        }
    }
}

#[test]
fn parser_retains_constructor_parameter_property_modifiers() {
    let output = parse(
        "class Service { constructor(public readonly name: string, protected override value = 1, private secret?: string) {} }",
    );
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    let signature = output.module.items[0].members[0]
        .signature
        .as_ref()
        .expect("constructor signature");
    assert_eq!(signature.parameters.len(), 3);
    assert_eq!(
        signature.parameters[0].visibility,
        Some(ParameterVisibility::Public)
    );
    assert!(signature.parameters[0].is_readonly);
    assert_eq!(
        signature.parameters[1].visibility,
        Some(ParameterVisibility::Protected)
    );
    assert!(signature.parameters[1].is_override);
    assert_eq!(
        signature.parameters[2].visibility,
        Some(ParameterVisibility::Private)
    );
}

#[test]
fn parser_follows_typescript_automatic_semicolon_insertion() {
    let output = parse(
        "const first = 1\nconst second = 2\ntype Name = string\nstruct Model {\n  id: number\n  title: string\n}\n",
    );
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items.len(), 4);
    assert_eq!(output.module.items[0].name.as_deref(), Some("first"));
    assert_eq!(output.module.items[1].name.as_deref(), Some("second"));
    assert_eq!(output.module.items[2].name.as_deref(), Some("Name"));
    assert_eq!(output.module.items[3].members.len(), 2);
}

#[test]
fn parser_recognizes_arkts_annotation_declarations() {
    let output = parse(
        "@interface Route {\n  name: string = ''\n  paths: string[] = []\n}\n@Route({ name: 'home' })\nclass Home {}",
    );
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items.len(), 2);
    let annotation = &output.module.items[0];
    assert_eq!(annotation.kind, ItemKind::Annotation);
    assert_eq!(annotation.name.as_deref(), Some("Route"));
    assert_eq!(annotation.members.len(), 2);
    assert_eq!(output.module.items[1].kind, ItemKind::Class);
    assert!(output.module.items[1].has_decorator("Route"));
}

#[test]
fn parser_gates_arkts_declarations_by_language_mode_without_losing_structure() {
    let source = "struct Model { id: number }\n@interface Route { path: string }\nclass Tail {}";
    let arkts = parse_with_config(source, ParseConfig::arkts());
    assert!(arkts.errors.is_empty(), "{:?}", arkts.errors);

    let typescript = parse_with_config(source, ParseConfig::typescript());
    assert_eq!(typescript.green.text(), source);
    assert_eq!(typescript.module.items.len(), 3);
    assert_eq!(typescript.module.items[0].kind, ItemKind::Struct);
    assert_eq!(typescript.module.items[1].kind, ItemKind::Annotation);
    assert_eq!(typescript.module.items[2].name.as_deref(), Some("Tail"));
    assert_eq!(
        error_kinds(&typescript.errors),
        [
            arkts_lsp::syntax::error::SyntaxErrorKind::UnexpectedToken,
            arkts_lsp::syntax::error::SyntaxErrorKind::UnexpectedToken,
        ]
    );
}

#[test]
fn parser_supports_named_feature_overrides_independently_of_api_level() {
    let source = "struct Model {}\n@interface Route {}";
    let config = ParseConfig::typescript()
        .with_api_level(20)
        .with_feature(SyntaxFeature::StructDeclaration);
    let output = parse_with_config(source, config);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert!(output.errors[0].message.contains("annotation declarations"));
}

#[test]
fn parser_recognizes_generators_accessors_and_private_members() {
    let output = parse(
        "function* values(): Iterable<number> { yield 1; }\nclass Store {\n  #value: number = 0\n  get value(): number { return this.#value; }\n  set value(next: number) { this.#value = next; }\n  *entries(): Iterable<number> { yield this.#value; }\n}",
    );
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items[0].name.as_deref(), Some("values"));
    let store = &output.module.items[1];
    assert_eq!(store.members.len(), 4);
    assert_eq!(store.members[0].name.as_deref(), Some("#value"));
    assert_eq!(store.members[1].name.as_deref(), Some("value"));
    assert_eq!(store.members[2].name.as_deref(), Some("value"));
    assert_eq!(store.members[3].name.as_deref(), Some("entries"));
}

#[test]
fn parser_recovers_after_a_malformed_declaration() {
    let output = parse("const 123abc = 1;\nconst good = 2;\n");
    assert!(
        error_kinds(&output.errors)
            .contains(&arkts_lsp::syntax::error::SyntaxErrorKind::VariableDeclarationExpected)
    );
    assert!(
        output
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("good"))
    );
}

#[test]
fn parser_reports_structural_errors_with_stable_kinds() {
    for (source, expected) in [
        (
            "const a =",
            arkts_lsp::syntax::error::SyntaxErrorKind::UnexpectedEof,
        ),
        (
            "struct S {",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexTokenExpected,
        ),
        (
            // DevEco anchors the innermost unclosed closer at end of file
            // once (oracle probe `function f( {` reports "'}' expected."
            // zero-width); the parameter list stays silent there.
            "function f( {",
            arkts_lsp::syntax::error::SyntaxErrorKind::LexTokenExpected,
        ),
        (
            "import { from './x';",
            arkts_lsp::syntax::error::SyntaxErrorKind::MalformedImport,
        ),
        (
            "export * from ;",
            arkts_lsp::syntax::error::SyntaxErrorKind::MalformedExport,
        ),
    ] {
        let output = parse(source);
        assert!(
            error_kinds(&output.errors).contains(&expected),
            "source {source:?}, errors: {:?}",
            output.errors
        );
    }
}

#[test]
fn arbitrary_utf8_is_recoverable() {
    for source in ["", "你好", "😀", "struct 页面 { build() {} }", "\0\u{7f}"] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert!(output.module.items.len() <= source.chars().count().saturating_add(1));
    }
}

#[test]
fn parser_reports_duplicates_across_declarators_of_one_declaration() {
    let source = "const a = 1, a = 2;";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let duplicates = duplicate_binding_errors(&output.errors);
    assert_eq!(duplicates.len(), 1, "{:?}", output.errors);
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(
        duplicates[0].kind,
        Some(arkts_lsp::syntax::error::SyntaxErrorKind::UnexpectedToken)
    );
    assert_eq!(duplicates[0].message, "duplicate binding identifier 'a'");
    assert_anchored_on(source, duplicates[0], "a", 13, 14);
    assert_eq!(
        count_nodes(&output.green, SyntaxKind::VariableDeclarator),
        2,
        "both declarators must remain CST nodes"
    );
    assert_eq!(count_nodes(&output.green, SyntaxKind::BindingIdentifier), 2);
    assert_eq!(output.module.items.len(), 1);
    assert_eq!(output.module.items[0].kind, ItemKind::Const);
    assert_eq!(output.module.items[0].name.as_deref(), Some("a"));
}

#[test]
fn parser_anchors_cross_declarator_duplicates_on_the_last_occurrence() {
    let source = "let a, b, a;";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let duplicates = duplicate_binding_errors(&output.errors);
    assert_eq!(duplicates.len(), 1, "{:?}", output.errors);
    assert_eq!(duplicates[0].message, "duplicate binding identifier 'a'");
    assert_anchored_on(source, duplicates[0], "a", 10, 11);
    assert_eq!(
        count_nodes(&output.green, SyntaxKind::VariableDeclarator),
        3,
        "all three declarators must remain CST nodes"
    );
}

#[test]
fn parser_reports_cross_declarator_duplicates_through_export() {
    let source = "export const a = 1, a = 2;";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let duplicates = duplicate_binding_errors(&output.errors);
    assert_eq!(duplicates.len(), 1, "{:?}", output.errors);
    assert_eq!(duplicates[0].message, "duplicate binding identifier 'a'");
    assert_anchored_on(source, duplicates[0], "a", 20, 21);
    assert_eq!(output.module.items.len(), 1);
    assert_eq!(output.module.items[0].kind, ItemKind::Const);
    assert!(output.module.items[0].is_export);
    assert_eq!(
        count_nodes(&output.green, SyntaxKind::VariableDeclarator),
        2
    );
}

#[test]
fn parser_reports_duplicates_across_parameters_of_one_list() {
    let source = "function f(a, a) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let duplicates = duplicate_binding_errors(&output.errors);
    assert_eq!(duplicates.len(), 1, "{:?}", output.errors);
    assert_eq!(duplicates[0].message, "duplicate binding identifier 'a'");
    assert_anchored_on(source, duplicates[0], "a", 14, 15);
    let signature = output.module.items[0]
        .signature
        .as_ref()
        .expect("function signature");
    assert_eq!(signature.parameters.len(), 2);
    assert_eq!(count_nodes(&output.green, SyntaxKind::BindingIdentifier), 2);
}

#[test]
fn parser_reports_cross_parameter_duplicates_with_pattern_first() {
    let source = "function f({x}, x) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let duplicates = duplicate_binding_errors(&output.errors);
    assert_eq!(duplicates.len(), 1, "{:?}", output.errors);
    assert_eq!(duplicates[0].message, "duplicate binding identifier 'x'");
    assert_anchored_on(source, duplicates[0], "x", 16, 17);
    let signature = output.module.items[0]
        .signature
        .as_ref()
        .expect("function signature");
    assert_eq!(signature.parameters.len(), 2);
    assert_eq!(
        signature.parameters[0].binding.kind,
        BindingKind::ObjectPattern
    );
    assert_eq!(
        signature.parameters[1].binding.kind,
        BindingKind::Identifier
    );
    assert_eq!(
        count_nodes(&output.green, SyntaxKind::ObjectBindingPattern),
        1,
        "pattern parameter must remain a CST node"
    );
    assert_eq!(count_nodes(&output.green, SyntaxKind::BindingIdentifier), 2);
}

#[test]
fn parser_keeps_within_pattern_nested_duplicates() {
    let source = "function f({a, b: a}) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let duplicates = duplicate_binding_errors(&output.errors);
    assert_eq!(duplicates.len(), 1, "{:?}", output.errors);
    assert_eq!(duplicates[0].message, "duplicate binding identifier 'a'");
    assert_anchored_on(source, duplicates[0], "a", 18, 19);
    let signature = output.module.items[0]
        .signature
        .as_ref()
        .expect("function signature");
    assert_eq!(signature.parameters.len(), 1);
    assert_eq!(
        signature.parameters[0].binding.kind,
        BindingKind::ObjectPattern
    );
    assert_eq!(
        count_nodes(&output.green, SyntaxKind::ObjectBindingPattern),
        1
    );
    assert_eq!(count_nodes(&output.green, SyntaxKind::BindingIdentifier), 2);
}

#[test]
fn parser_reports_duplicates_in_arrow_and_method_parameter_lists() {
    let arrow_source = "(a, a) => {}";
    let arrow = parse(arrow_source);
    assert_eq!(arrow.green.text(), arrow_source);
    let arrow_duplicates = duplicate_binding_errors(&arrow.errors);
    assert_eq!(arrow_duplicates.len(), 1, "{:?}", arrow.errors);
    assert_eq!(
        arrow_duplicates[0].message,
        "duplicate binding identifier 'a'"
    );
    assert_anchored_on(arrow_source, arrow_duplicates[0], "a", 4, 5);
    assert!(
        arrow
            .green
            .contains_node(SyntaxKind::ArrowFunctionExpression)
    );
    assert_eq!(count_nodes(&arrow.green, SyntaxKind::BindingIdentifier), 2);

    let method_source = "class C { m(a, a) {} }";
    let method = parse(method_source);
    assert_eq!(method.green.text(), method_source);
    let method_duplicates = duplicate_binding_errors(&method.errors);
    assert_eq!(method_duplicates.len(), 1, "{:?}", method.errors);
    assert_anchored_on(method_source, method_duplicates[0], "a", 15, 16);
    let class = &method.module.items[0];
    assert_eq!(class.kind, ItemKind::Class);
    assert_eq!(class.members.len(), 1);
    assert_eq!(
        class.members[0]
            .signature
            .as_ref()
            .expect("method signature")
            .parameters
            .len(),
        2
    );

    let constructor_source = "class C { constructor(private a, private a) {} }";
    let constructor = parse(constructor_source);
    assert_eq!(constructor.green.text(), constructor_source);
    let constructor_duplicates = duplicate_binding_errors(&constructor.errors);
    assert_eq!(constructor_duplicates.len(), 1, "{:?}", constructor.errors);
    assert_anchored_on(constructor_source, constructor_duplicates[0], "a", 41, 42);
    let signature = constructor.module.items[0].members[0]
        .signature
        .as_ref()
        .expect("constructor signature");
    assert_eq!(signature.parameters.len(), 2);
    assert_eq!(
        signature.parameters[0].visibility,
        Some(ParameterVisibility::Private)
    );
    assert_eq!(
        signature.parameters[1].visibility,
        Some(ParameterVisibility::Private)
    );
}

#[test]
fn parser_never_flags_duplicates_across_separate_scopes() {
    let cases = [
        // Separate statements own separate name sets.
        ("const a = 1;\nconst a = 2;", 2),
        // Outer declaration vs inner function parameter.
        ("const a = 1;\nfunction g(a) {}", 1),
        // Distinct declarator names in one declaration.
        ("const a = 1, b = 2;", 2),
        // Parameter list vs the function body.
        ("function f(a) { const a = 2; }", 1),
        // The structurally parsed for-of head declarator plus the fresh
        // body declaration.
        ("for (const a of xs) { const a = 1; }", 2),
    ];
    for (source, declarators) in cases {
        let output = parse(source);
        assert_eq!(output.green.text(), source, "{source}");
        assert!(output.errors.is_empty(), "{source}: {:?}", output.errors);
        assert_eq!(
            count_nodes(&output.green, SyntaxKind::VariableDeclarator),
            declarators,
            "{source}"
        );
    }

    let blocks = parse("{ let x; }\n{ let x; }");
    assert_eq!(blocks.green.text(), "{ let x; }\n{ let x; }");
    assert!(blocks.errors.is_empty(), "{:?}", blocks.errors);
    assert_eq!(
        count_nodes(&blocks.green, SyntaxKind::VariableDeclarator),
        2
    );
    assert_eq!(blocks.module.items.len(), 2);
    assert_eq!(blocks.module.items[0].kind, ItemKind::Block);
    assert_eq!(blocks.module.items[1].kind, ItemKind::Block);
}

#[test]
fn type_parameter_names_are_recorded_on_functions_and_type_aliases() {
    let source = "function select<T extends Base, U = T>(value: U): T { return value as T; }\ntype Result<T extends object = {}> = T | undefined;\ntype Plain = number;";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);

    // The function records both type parameter names with their spans.
    let function = &output.module.items[0];
    let signature = function.signature.as_ref().expect("function signature");
    let names: Vec<&str> = signature
        .type_parameters
        .iter()
        .map(|parameter| parameter.name.as_str())
        .collect();
    assert_eq!(names, ["T", "U"]);
    let t_start = source.find("<T extends").expect("T") as u32 + 1;
    assert_eq!(
        u32::from(signature.type_parameters[0].name_range.start()),
        t_start
    );
    // Parameters are unaffected by the type parameter bookkeeping.
    assert_eq!(signature.parameters.len(), 1);

    // The alias with type parameters synthesizes a signature carrying the
    // names; a plain alias keeps `signature: None`.
    let alias = &output.module.items[1];
    let alias_signature = alias.signature.as_ref().expect("alias signature");
    let names: Vec<&str> = alias_signature
        .type_parameters
        .iter()
        .map(|parameter| parameter.name.as_str())
        .collect();
    assert_eq!(names, ["T"]);
    assert!(alias_signature.parameters.is_empty());
    let list_start = source.find("<T extends object").expect("alias list") as u32;
    assert_eq!(
        u32::from(alias_signature.parameters_range.start()),
        list_start
    );
    assert!(output.module.items[2].signature.is_none());

    // Methods record their names too.
    let source = "class Box { map<T, U>(value: T): U { return value as U; } }";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    let method = &output.module.items[0].members[0];
    let names: Vec<&str> = method
        .signature
        .as_ref()
        .expect("method signature")
        .type_parameters
        .iter()
        .map(|parameter| parameter.name.as_str())
        .collect();
    assert_eq!(names, ["T", "U"]);
}

#[test]
fn generic_functions_bind_type_parameters_visible_to_the_binder() {
    // Gap plan §7 item 3: the recorded names reach the binder — a generic
    // function keeps its symbol shape and the binder reports no diagnostics
    // for reusing a type parameter name in two unrelated declarations.
    let source = "function first<T>(value: T): T { return value; }\nfunction second<T>(value: T): T { return value; }\n";
    let scope = arkts_lsp::analysis::scope::bind_parsed(&parse(source));
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    assert_eq!(scope.symbols.len(), 2);
    assert_eq!(scope.symbols[0].name, "first");
    assert_eq!(scope.symbols[1].name, "second");
}

/// A depth-1 `:` only marks a parenthesized type as a function type when no
/// `?` precedes it; conditional types keep their branch separator and the
/// missing-arrow probe keeps its single 1005 (baseline
/// `type-function-missing-arrow`, gap plan §7 item 1).
#[test]
fn parenthesized_conditional_types_do_not_parse_as_function_types() {
    // The conditional's `:` sits at paren depth 1 but follows its `?`; the
    // whole alias must parse silently like the reference parser.
    let output = parse("type T = (A extends B ? C : D);");
    assert!(output.errors.is_empty(), "{:?}", output.errors);

    // A conditional nested inside an annotated outer parameter and a
    // conditional carrying a function type stay silent too.
    let output = parse("type P = (x: (A extends B ? C : D)) => void;");
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    let output = parse("type Q = (A extends B ? (value: string) => void : never);");
    assert!(output.errors.is_empty(), "{:?}", output.errors);

    // Optional parameters annotate with `?` before the colon; the arrow
    // fallback keeps them function types (silent with the arrow).
    let output = parse("type R = (value?: string) => void;");
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    let output = parse("type S = (first: string, second?: number) => void;");
    assert!(output.errors.is_empty(), "{:?}", output.errors);

    // The pinned missing-arrow shape still produces exactly the one
    // "'=>' expected." (TS 1005) on the return type — the depth-1 `:`
    // without a preceding `?` marks the group as a function type.
    let output = parse("type Handler = (value: string) number;");
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(output.errors[0].message, "'=>' expected.");
    assert_eq!(
        output.errors[0].kind,
        Some(arkts_lsp::syntax::error::SyntaxErrorKind::LexTokenExpected)
    );
}

// ------------------------- member modifier keywords used as member names

/// The exact source text a byte range covers.
fn slice(source: &str, range: TextRange) -> &str {
    &source[usize::from(range.start())..usize::from(range.end())]
}

/// `(kind, name, full text)` for the direct members of the first top-level
/// item, in source order. The name is empty when the member recovered
/// without one.
fn member_shapes(source: &str) -> Vec<(ItemKind, String, String)> {
    parse(source).module.items[0]
        .members
        .iter()
        .map(|member| {
            (
                member.kind,
                member.name.clone().unwrap_or_default(),
                slice(source, member.range).to_string(),
            )
        })
        .collect()
}

/// The parser's structural shape for a clean class body: the member texts,
/// the recovered-`Error` node count, and the binder's document-symbol
/// children (name, kind) — the projection document symbols consume.
#[test]
fn member_modifier_keywords_used_as_names_parse_as_the_member_name() {
    // DevEco 26.0.0.821 probe (customized TypeScript 4.9.5, ETS, parse-only):
    // each spelling below declares a member *named* by the contextual
    // keyword with zero parse diagnostics. `static: number = 1` is a
    // `PropertyDeclaration` named `static`, `static<T>(value: T) {}` a
    // `MethodDeclaration` named `static`, and `static() {}` a method named
    // `static` — the keyword is a modifier only when a member follows it.
    let source = "\
class A {
  static: number = 1;
  readonly: string = 'x';
  public: number = 2;
  private: number = 3;
  protected: number = 4;
  abstract: number = 5;
  declare: number = 6;
  override: number = 7;
  async: number = 8;
  accessor: number = 9;
  public() {}
  static() {}
  get: number = 10;
  set: number = 11;
  static<T>(value: T) {}
  async() {}
  static = 12;
  static;
  get static() { return 1; }
  set static(value: number) {}
}
";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    // The `:` used to fall into an `Error` node after the swallowed
    // modifier; a clean parse leaves none behind.
    assert_eq!(count_nodes(&output.green, SyntaxKind::Error), 0);

    let expected = [
        (ItemKind::Field, "static", "static: number = 1;"),
        (ItemKind::Field, "readonly", "readonly: string = 'x';"),
        (ItemKind::Field, "public", "public: number = 2;"),
        (ItemKind::Field, "private", "private: number = 3;"),
        (ItemKind::Field, "protected", "protected: number = 4;"),
        (ItemKind::Field, "abstract", "abstract: number = 5;"),
        (ItemKind::Field, "declare", "declare: number = 6;"),
        (ItemKind::Field, "override", "override: number = 7;"),
        (ItemKind::Field, "async", "async: number = 8;"),
        (ItemKind::Field, "accessor", "accessor: number = 9;"),
        (ItemKind::Function, "public", "public() {}"),
        (ItemKind::Function, "static", "static() {}"),
        (ItemKind::Field, "get", "get: number = 10;"),
        (ItemKind::Field, "set", "set: number = 11;"),
        (ItemKind::Function, "static", "static<T>(value: T) {}"),
        (ItemKind::Function, "async", "async() {}"),
        (ItemKind::Field, "static", "static = 12;"),
        (ItemKind::Field, "static", "static;"),
        (ItemKind::Function, "static", "get static() { return 1; }"),
        (ItemKind::Function, "static", "set static(value: number) {}"),
    ];
    assert_eq!(
        member_shapes(source),
        expected
            .iter()
            .map(|(kind, name, text)| (*kind, (*name).to_string(), (*text).to_string()))
            .collect::<Vec<_>>()
    );

    // Every declared name is a range over the keyword token itself, and the
    // binder projects the same names as document-symbol children (the
    // repeated `static`/`public`/`async` names are legal here; their
    // duplicate-member reporting is the binder's type-body rule, not a parse
    // diagnostic).
    let class = &output.module.items[0];
    for member in &class.members {
        let name = member.name.as_deref().expect("member name");
        assert_eq!(slice(source, member.name_range.expect("name range")), name);
    }
    let scope = arkts_lsp::analysis::scope::bind_parsed(&output);
    let children: Vec<(&str, arkts_lsp::analysis::symbol::SymbolKind)> = scope.symbols[0]
        .children
        .iter()
        .map(|symbol| (symbol.name.as_str(), symbol.kind))
        .collect();
    use arkts_lsp::analysis::symbol::SymbolKind;
    let expected_children: Vec<(&str, SymbolKind)> = expected
        .iter()
        .map(|(kind, name, _)| {
            (
                *name,
                if *kind == ItemKind::Function {
                    SymbolKind::Function
                } else {
                    SymbolKind::Field
                },
            )
        })
        .collect();
    assert_eq!(children, expected_children);
}

#[test]
fn struct_member_modifier_keywords_used_as_names_parse_as_the_member_name() {
    // The struct body shares the member dispatch, so the same rule applies.
    let source = "\
struct S {
  static: number = 1;
  readonly() {}
  static;
  get: number = 2;
}
";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(count_nodes(&output.green, SyntaxKind::Error), 0);
    assert_eq!(
        member_shapes(source),
        [
            (
                ItemKind::Field,
                "static".to_string(),
                "static: number = 1;".to_string()
            ),
            (
                ItemKind::Function,
                "readonly".to_string(),
                "readonly() {}".to_string()
            ),
            (ItemKind::Field, "static".to_string(), "static;".to_string()),
            (
                ItemKind::Field,
                "get".to_string(),
                "get: number = 2;".to_string()
            ),
        ]
    );
}

#[test]
fn interface_member_modifier_keywords_used_as_names_parse_as_the_member_name() {
    // Interface bodies share the member dispatch: the keyword is a property
    // signature name unless a member follows it (DevEco probe:
    // `interface I { readonly: number; }` is a `PropertySignature` named
    // `readonly`).
    let source =
        "interface I { readonly: number; public: number; static: string; readonly x: number; }";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(count_nodes(&output.green, SyntaxKind::Error), 0);
    assert_eq!(
        member_shapes(source),
        [
            (
                ItemKind::Field,
                "readonly".to_string(),
                "readonly: number;".to_string()
            ),
            (
                ItemKind::Field,
                "public".to_string(),
                "public: number;".to_string()
            ),
            (
                ItemKind::Field,
                "static".to_string(),
                "static: string;".to_string()
            ),
            (
                ItemKind::Field,
                "x".to_string(),
                "readonly x: number;".to_string()
            ),
        ]
    );
}

/// the reference's member-head vocabulary is **context dependent**,
/// and a type body is where it differs from a class body. Every row below
/// carries the read-only DevEco 26.0.0.851 probe record (`compilerSha256`
/// a5edb97fa194adb6a0cb4dd45ec924371c98982e051303c580dec3721169d514,
/// customized TypeScript 4.9.5 ETS) so the divergence cannot drift silently.
///
/// # Which parse mode a probe reads
///
/// Which of the two parse modes a call reads is decided by the options carried
/// in `ts.createSourceFile`'s sixth argument (observed locally, not a documented
/// contract): compiler options containing `ets` select the ETS-restricted
/// parse; omitting the argument, or passing options without `ets`, selects the
/// default parse, whose result agrees with vanilla TypeScript 4.9.5 (`sha256`
/// 2e78d8d8d3b631646830e478dbee1ca109474840fe5ed7ca6c5b418f2e20b1a2). Both
/// committed drivers pass compiler options containing `ets` there —
/// `typescript_syntax_oracle.js` and `type_oracle.js`'s `createHost`
/// (`createSourceFile(fileName, source, options.target, true,
/// ts.ScriptKind.ETS, options)`) — so both read the restricted side. Note that
/// this customized compiler's default compiler host also passes the compiler
/// options as that sixth argument (measured:
/// `createCompilerHost(options).getSourceFile` and the `createProgram` default
/// host both pass six arguments, the sixth being the same object as the
/// compilerOptions; vanilla 4.9.5's default host passes four), so the
/// default-parse side cannot be reproduced with a `createProgram` carrying
/// `ets`.
///
/// Probe:
/// `node crates/arkts/lsp/tests/reference/syntax/typescript_syntax_oracle.js \
///   "$HAPX_DEVECO_ROOT/plugins/openharmony/ace-server/node_modules/typescript/lib/typescript.js"`
/// with `{"treeMode":"full","cases":[{"id":"...","source":"..."}]}` on stdin.
/// The type driver reaches the same restricted parse:
/// `interface I { accessor x: number; x: number; }` and
/// `class A { static { } }` are `status: "skipped", reason: "parse-errors"`
/// there.
///
/// * `interface I { const c: number; c: number; }` — restricted-parse members
///   `const` [14,19) (unannotated), `c` [20,30), `c` [31,41) with parse
///   `1005 [20,21) "';' expected."`; its checker adds `7008 [14,19)` and
///   `2300 [20,21)`/`2300 [31,32)`. Fixed here: a type-body `const` is the
///   member's own name, so all three members survive. (The default parse gives
///   the same shape, so this row is not mode-dependent.)
/// * `interface I { default d: number; d: number; }` — restricted-parse members
///   `default` [14,21) (unannotated), `d` [22,32), `d` [33,43) with parse
///   `1005 [22,23)`. Ours matches; the unannotated member is dropped by the
///   CST-side *reader* (`analysis::type_members::COVERAGE`), and TS 7008 is a
///   checker rule this layer does not implement.
/// * `interface I { out x: number }` — **both** parses **peel** `out`: one
///   member `x` [14,27) and no parse diagnostic (the checker adds
///   `1070 [14,17) "'out' modifier cannot appear on a type member."`). Ours
///   matches: one member `x` at the same range with no parse diagnostic
///   The peel is
///   member-position only — see
///   [`out_is_peeled_only_in_member_modifier_position`].
/// * `interface I { accessor x: number }` / `override x: number` — the
///   restricted parse reads `accessor` as an unannotated member name with
///   `1005 [23,24)` (which is why the type driver reports the case as
///   `parse-errors`), while the default parse and vanilla TS peel it as a
///   modifier and report `1070 [14,22) "'accessor' modifier cannot appear on a
///   type member."`. Ours peels, matching the default parse/vanilla but
///   diverging from the submitted ETS reference; registered as a boundary.
///   The class same-line form (`class A { override x = 1 }`,
///   `class A { accessor x = 1 }`) has the same three-way shape and is pinned
///   class-side by
///   [`a_line_break_before_a_member_head_ends_the_modifier_run`].
#[test]
fn type_body_modifier_vocabulary_is_pinned_against_the_reference() {
    let members = |source: &str| -> Vec<(ItemKind, String, u32, u32)> {
        parse(source).module.items[0]
            .members
            .iter()
            .map(|member| {
                (
                    member.kind,
                    member.name.clone().unwrap_or_default(),
                    u32::from(member.range.start()),
                    u32::from(member.range.end()),
                )
            })
            .collect()
    };
    let errors = |source: &str| -> Vec<(u32, u32, String)> {
        parse(source)
            .errors
            .iter()
            .map(|error| {
                (
                    u32::from(error.range.start()),
                    u32::from(error.range.end()),
                    error.message.clone(),
                )
            })
            .collect()
    };

    // The fixed row: the reference's three members, at its own ranges.
    let source = "interface I { const c: number; c: number; }\n";
    assert_eq!(errors(source), vec![(20, 21, "';' expected.".to_string())]);
    assert_eq!(
        members(source)
            .iter()
            .map(|(_, name, start, end)| (name.as_str(), *start, *end))
            .collect::<Vec<_>>(),
        vec![("const", 14, 19), ("c", 20, 30), ("c", 31, 41)]
    );

    // The row that already matches the reference's parse shape.
    let source = "interface I { default d: number; d: number; }\n";
    assert_eq!(errors(source), vec![(22, 23, "';' expected.".to_string())]);
    assert_eq!(
        members(source)
            .iter()
            .map(|(_, name, _, _)| name.as_str())
            .collect::<Vec<_>>(),
        ["default", "d", "d"]
    );

    // Converged: the committed ETS-restricted driver peels `out`
    // at a member head, as do the default parse and vanilla TS. One member `x`
    // [14,27) carrying the `out` modifier, zero parse diagnostics. The peel
    // set is `13 = 15 - {const, default}` and is shared with
    // `type_body::read_member`; the member-position gate is asserted by
    // `out_is_peeled_only_in_member_modifier_position`.
    let source = "interface I { out x: number }\n";
    assert!(errors(source).is_empty(), "{:?}", errors(source));
    assert_eq!(
        members(source)
            .iter()
            .map(|(_, name, start, end)| (name.as_str(), *start, *end))
            .collect::<Vec<_>>(),
        vec![("x", 14, 27)]
    );

    // Registered boundary: the ETS-restricted parse (both committed drivers)
    // reads `accessor`/`override` as unannotated member names; the default
    // parse and vanilla TS peel them. We peel, matching the default parse but
    // not the submitted ETS reference.
    for source in [
        "interface I { accessor x: number }\n",
        "interface I { override x: number }\n",
    ] {
        assert!(
            errors(source).is_empty(),
            "{source:?}: {:?}",
            errors(source)
        );
        assert_eq!(
            members(source)
                .iter()
                .map(|(_, name, start, end)| (name.as_str(), *start, *end))
                .collect::<Vec<_>>(),
            vec![("x", 14, 32)],
            "{source:?}"
        );
    }
}

/// `out` is a member modifier **only where a member head can
/// follow it**, and an ordinary identifier everywhere else.
///
/// # The reference measurement
///
/// The committed `typescript_syntax_oracle.js` driver passes compiler options
/// as `ts.createSourceFile`'s sixth argument (ETS-restricted parse); every row
/// below was measured with it against DevEco 26.0.0.851 (`compilerSha256`
/// a5edb97fa194adb6a0cb4dd45ec924371c98982e051303c580dec3721169d514):
///
/// ```text
/// form                                   reference parse result
/// interface I { out x: number }          PropertySignature `x` [14,27), OutKeyword
///                                        [14,17), no parse diagnostic
/// class A { out y: string }              PropertyDeclaration `y` [10,23), OutKeyword
///                                        [10,13), no parse diagnostic
/// class A { public out y = 1 }           one PropertyDeclaration `y` [10,26),
/// class A { out public y = 1 }           modifiers Public+Out, no diagnostic
/// class A { static out y = 1 }           one PropertyDeclaration `y` [10,26),
/// class A { out static y = 1 }           modifiers Static+Out, no diagnostic
/// interface I { readonly out x: number } one PropertySignature `x` [14,36),
/// interface I { out readonly x: number } modifiers Readonly+Out, no diagnostic
/// interface I { out m(x: number): void } MethodSignature `m` [14,36), OutKeyword,
///                                        no parse diagnostic
/// interface I { out out: number }        PropertySignature named `out` [14,29),
///                                        the first `out` is the OutKeyword
/// class A { out out = 1 }                PropertyDeclaration named `out` [10,21)
/// class A { out = 1 }                    PropertyDeclaration named `out` [10,17),
/// class A { out() {} }                   MethodDeclaration named `out` [10,18),
/// class A { out: number }                PropertyDeclaration named `out` [10,21),
/// class A { out; }                       PropertyDeclaration named `out` [10,14)
/// class A { out public }                 PropertyDeclaration named `public`
///                                        [10,20) with OutKeyword (no diagnostic)
/// class A { public out }                 PropertyDeclaration named `out`
///                                        [10,20) with PublicKeyword (no diagnostic)
/// interface I { out readonly }           PropertySignature named `readonly`
///                                        [14,26) with OutKeyword (no diagnostic)
/// class A { out                          PropertyDeclaration named `out` [10,13)
///                                        + TS 1005 "'}' expected." @13
/// interface I { out: }                   PropertySignature named `out` [14,18)
///                                        + TS 1110 "Type expected." @19..20
/// class A { out\n x = 1 }                **two** PropertyDeclaration:
///                                        `out` [10,13), `x` [15,20), no diagnostic
/// interface I { out\n x: number }         **two** PropertySignature:
///                                        `out` [14,17), `x` [19,28), no diagnostic
/// class A { in\n x = 1 }                 **two** PropertyDeclaration:
///                                        `in` [10,12), `x` [14,19), no diagnostic
/// interface I { in\n x: number }          **two** PropertySignature:
///                                        `in` [14,16), `x` [18,27), no diagnostic
/// class A { static\n x = 1 }             one PropertyDeclaration: `static`
///                                        modifier on `x` [10,23) (the exception)
/// let out = 1;                           FirstStatement, no diagnostic
/// function f(out: number) { … }          Parameter named `out`, no diagnostic
/// function out() {} / type out = number; declaration named `out`, no diagnostic
/// ```
///
/// The reference's answer is therefore the **lookahead**: `out` is a modifier
/// when a member head follows it **on the same line** (`x`, `'x'`, `1`, `#x`,
/// `[k]`, `*`, `(`), and the member's own name otherwise (`out = 1`, `out()`,
/// `out:`, `out;`, `out` before `}`/EOF, and `out` before a line break).
/// `class A { out public }` is the sharpest no-break row: after peeling `out`,
/// `public` is followed by `}` and becomes the **name**. The line-break rows are
/// 's measurement; `in` shares the branch and the same gate, so its
/// existing newline boundary is fixed with `out`. `static` is the measured
/// exception (one member across the break). The other peel words were the
/// separately registered follow-up and now share the same gate (,
/// [`a_line_break_before_a_member_head_ends_the_modifier_run`]); this test
/// still pins only `in`/`out`.
///
/// The implementation is the shared peel set
/// ([`crate::syntax::member_head::is_member_modifier`]) plus the parser's
/// member-context gate in `current_is_modifier`, the same gate `in` uses. No
/// word list is added here: the identifier rows (`let out`, `f(out)`,
/// `type out`) are the gate failing, not a special case.
#[test]
fn out_is_peeled_only_in_member_modifier_position() {
    fn members(source: &str) -> Vec<(String, u32, u32)> {
        parse(source).module.items[0]
            .members
            .iter()
            .map(|member| {
                (
                    member.name.clone().unwrap_or_default(),
                    u32::from(member.name_range.expect("member name").start()),
                    u32::from(member.range.end()),
                )
            })
            .collect()
    }
    fn errors(source: &str) -> Vec<(u32, u32, String)> {
        parse(source)
            .errors
            .iter()
            .map(|error| {
                (
                    u32::from(error.range.start()),
                    u32::from(error.range.end()),
                    error.message.clone(),
                )
            })
            .collect()
    }

    // Success path: the reference peels `out` and keeps one member, at the
    // reference's own name where a member head follows. `(source, name,
    // name start, member end)`.
    for (source, name, start, end) in [
        ("interface I { out x: number }\n", "x", 18, 27),
        ("class A { out y: string }\n", "y", 14, 23),
        // `out` combined with another modifier, both orders.
        ("class A { public out y = 1 }\n", "y", 21, 26),
        ("class A { out public y = 1 }\n", "y", 21, 26),
        ("class A { static out y = 1 }\n", "y", 21, 26),
        ("class A { out static y = 1 }\n", "y", 21, 26),
        ("interface I { readonly out x: number }\n", "x", 27, 36),
        ("interface I { out readonly x: number }\n", "x", 27, 36),
        // A method signature peels it too.
        ("interface I { out m(x: number): void }\n", "m", 18, 36),
        // `out out`: the first is the modifier, the second the name.
        ("interface I { out out: number }\n", "out", 18, 29),
        ("class A { out out = 1 }\n", "out", 14, 21),
    ] {
        assert!(
            errors(source).is_empty(),
            "{source:?}: {}",
            errors(source)
                .iter()
                .map(|(start, end, message)| format!("{start}..{end} {message}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        assert_eq!(
            members(source),
            vec![(name.to_string(), start, end)],
            "{source:?}"
        );
    }

    // The line-break boundary: a break before the candidate
    // member head ends the element, so `out`/`in` are their own members and the
    // next line is another. Removing `has_line_break_before(1)` from
    // `current_is_modifier` merges each pair into one member and turns this
    // list red. `static` is the measured exception and stays one member.
    for (source, expected) in [
        (
            "class A { out\n x = 1 }\n",
            vec![("out", 10, 13), ("x", 15, 20)],
        ),
        (
            "interface I { out\n x: number }\n",
            vec![("out", 14, 17), ("x", 19, 28)],
        ),
        (
            "class A { in\n x = 1 }\n",
            vec![("in", 10, 12), ("x", 14, 19)],
        ),
        (
            "interface I { in\n x: number }\n",
            vec![("in", 14, 16), ("x", 18, 27)],
        ),
        ("class A { static\n x = 1 }\n", vec![("x", 18, 23)]),
    ] {
        assert!(
            errors(source).is_empty(),
            "{source:?}: {}",
            errors(source)
                .iter()
                .map(|(start, end, message)| format!("{start}..{end} {message}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        assert_eq!(
            members(source),
            expected
                .iter()
                .map(|(name, start, end)| ((*name).to_string(), *start, *end))
                .collect::<Vec<_>>(),
            "{source:?}"
        );
    }

    // Boundary: no member head follows, so `out` stays the member's own name
    // (the reference reports the same shape, with no parse diagnostic).
    for (source, name, start, end) in [
        ("class A { out = 1 }\n", "out", 10, 17),
        ("class A { out() {} }\n", "out", 10, 18),
        ("class A { out: number }\n", "out", 10, 21),
        ("class A { out; }\n", "out", 10, 14),
        ("class A { out }\n", "out", 10, 13),
        ("interface I { out: number }\n", "out", 14, 25),
        // The lookahead keeps the *last* keyword as the candidate name:
        // `out public` peels `out` and names the member `public`; the other
        // order peels `public` and names the member `out`.
        ("class A { out public }\n", "public", 14, 20),
        ("class A { public out }\n", "out", 17, 20),
        ("interface I { out readonly }\n", "readonly", 18, 26),
    ] {
        assert!(
            errors(source).is_empty(),
            "{source:?}: {}",
            errors(source)
                .iter()
                .map(|(start, end, message)| format!("{start}..{end} {message}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        assert_eq!(
            members(source),
            vec![(name.to_string(), start, end)],
            "{source:?}"
        );
    }

    // Boundary: outside a member body `out` is an identifier. These are the
    // rows a global keywordization (a bare `is_member_modifier` test without
    // the member-context gate) would read as a modifier and fail to parse.
    for source in [
        "let out = 1;\n",
        "const out: number = 1;\n",
        "var out: number;\n",
        "function out() {}\n",
        "type out = number;\n",
        "function f(out: number) { return out; }\n",
        "function f() { let out = 1; return out; }\n",
    ] {
        let output = parse(source);
        assert!(
            output.errors.is_empty(),
            "{source:?}: {}",
            output
                .errors
                .iter()
                .map(|error| error.message.clone())
                .collect::<Vec<_>>()
                .join(", ")
        );
        assert_eq!(
            count_nodes(&output.green, SyntaxKind::Error),
            0,
            "{source:?}"
        );
    }
    let declaration = parse("let out = 1;\n");
    assert_eq!(declaration.module.items[0].kind, ItemKind::Let);
    assert_eq!(declaration.module.items[0].name.as_deref(), Some("out"));
    assert_eq!(
        slice(
            "let out = 1;\n",
            declaration.module.items[0].name_range.expect("name")
        ),
        "out"
    );
    let parameter = parse("function f(out: number) { return out; }\n");
    assert_eq!(
        parameter.module.items[0]
            .signature
            .as_ref()
            .expect("signature")
            .parameters[0]
            .binding
            .name
            .as_deref(),
        Some("out")
    );
    let alias = parse("type out = number;\n");
    assert_eq!(alias.module.items[0].kind, ItemKind::TypeAlias);
    assert_eq!(alias.module.items[0].name.as_deref(), Some("out"));
    let function = parse("function out() {}\n");
    assert_eq!(function.module.items[0].kind, ItemKind::Function);
    assert_eq!(function.module.items[0].name.as_deref(), Some("out"));

    // Failure path: a damaged or incomplete sequence never swallows `out` into
    // a modifier run. `out` keeps its name and the parser still reports the
    // missing piece (the reference's 1005/1110), so the element stays
    // attributable instead of vanishing into an unnamed member.
    for (source, name, start, end, expected_start) in [
        ("class A { out", "out", 10, 13, 13u32),
        ("interface I { out: }\n", "out", 14, 18, 18),
    ] {
        let found = errors(source);
        assert_eq!(
            members(source),
            vec![(name.to_string(), start, end)],
            "{source:?}"
        );
        assert!(
            found.iter().any(|(start, _, _)| *start >= expected_start),
            "{source:?}: expected a report at/after {expected_start}, got {found:?}"
        );
        assert!(
            found.iter().all(|(_, _, message)| !message.contains("out")),
            "{source:?}: `out` is the name, not the damaged piece: {found:?}"
        );
    }
}

/// a line break between a member modifier and the candidate member
/// head ends the element, so the keyword is the member's **own name** and the
/// next line is another member — for every peel word except `static`.
///
/// # The reference measurement
///
/// Measured with the committed `typescript_syntax_oracle.js` driver (DevEco
/// 26.0.0.851, `compilerSha256`
/// a5edb97fa194adb6a0cb4dd45ec924371c98982e051303c580dec3721169d514,
/// ETS-restricted parse). Every row below is **two** members with no parse
/// diagnostic, the keyword being the first member's own name. The 5-argument
/// default parse and vanilla TypeScript 4.9.5 agree with all of them except
/// `accessor\n x`: there both read **one** modifier-led member (`x` [10,25),
/// `accessor` the modifier), while the restricted driver reads the two-member
/// shape. takes the committed restricted driver as the authority,
/// including that row; the same-line rows below keep the default/vanilla shape
/// and are the registered boundary (interface form in
/// `type_body_modifier_vocabulary_is_pinned_against_the_reference`, class form
/// by the `override`/`accessor` rows in this test).
///
/// ```text
/// class A { public\n x = 1 }     `public`   [10,16) + `x` [18,23)
/// class A { readonly\n x = 1 }   `readonly` [10,18) + `x` [20,25)
/// class A { declare\n x = 1 }    `declare`  [10,17) + `x` [19,24)
/// class A { async\n m() {} }     `async`    [10,15) + `m` [17,23)
/// class A { override\n x = 1 }   `override` [10,18) + `x` [20,25)
/// class A { accessor\n x = 1 }   `accessor` [10,18) + `x` [20,25)
/// interface I { abstract\n m(): void }  `abstract` [14,22) + `m` [24,33)
/// class A { static\n x = 1 }     **one** member `x` [18,23), node [10,23)
/// class A { private\n x = 1 }    `private` [10,17) + `x` [19,24)
/// class A { protected\n x = 1 }  `protected` [10,19) + `x` [21,26)
/// ```
///
/// The implementation is the reference's own rule: one word-independent gate
/// over the shared peel set (`member_head::is_member_modifier`) plus the single
/// measured exception `static`
/// (`member_head::modifier_survives_line_break`). It is deliberately not a list
/// of the seven words: `private`/`protected` are also peel words and the
/// reference splits them at a break exactly like the rows above, so excluding
/// them would need the second word list this change avoids.
///
/// Same-line rows must not move: each word still turns one member into a
/// modifier (`class A { override x = 1 }` stays one member `x` [19,24) here
/// even though the ETS-restricted parse reads `override x`/`accessor x` as two
/// members plus `1005`; the 5-argument default parse and vanilla TS 4.9.5 read
/// the one modifier-led member this test pins). That **same-line** choice is
/// the registered default-parse boundary pinned for interface members by
/// `type_body_modifier_vocabulary_is_pinned_against_the_reference` (2160-2179)
/// and for class members by the `override`/`accessor` rows here.
#[test]
fn a_line_break_before_a_member_head_ends_the_modifier_run() {
    fn members(source: &str) -> Vec<(String, u32, u32)> {
        parse(source).module.items[0]
            .members
            .iter()
            .map(|member| {
                (
                    member.name.clone().unwrap_or_default(),
                    u32::from(member.name_range.expect("member name").start()),
                    u32::from(member.range.end()),
                )
            })
            .collect()
    }
    fn errors(source: &str) -> Vec<(u32, u32, String)> {
        parse(source)
            .errors
            .iter()
            .map(|error| {
                (
                    u32::from(error.range.start()),
                    u32::from(error.range.end()),
                    error.message.clone(),
                )
            })
            .collect()
    }
    fn pinned(source: &str, expected: &[(&str, u32, u32)]) {
        let found = errors(source);
        assert!(
            found.is_empty(),
            "{source:?}: {}",
            found
                .iter()
                .map(|(start, end, message)| format!("{start}..{end} {message}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        assert_eq!(
            members(source),
            expected
                .iter()
                .map(|(name, start, end)| ((*name).to_string(), *start, *end))
                .collect::<Vec<_>>(),
            "{source:?}"
        );
    }

    // Success path: the seven words the reference measured, plus the other two
    // peel words that split the same way. Removing the `has_line_break_before`
    // term from `current_is_modifier` merges each pair into one member and
    // turns every row red.
    for (source, expected) in [
        (
            "class A { public\n x = 1 }\n",
            &[("public", 10, 16), ("x", 18, 23)][..],
        ),
        (
            "class A { readonly\n x = 1 }\n",
            &[("readonly", 10, 18), ("x", 20, 25)][..],
        ),
        (
            "class A { declare\n x = 1 }\n",
            &[("declare", 10, 17), ("x", 19, 24)][..],
        ),
        (
            "class A { async\n m() {} }\n",
            &[("async", 10, 15), ("m", 17, 23)][..],
        ),
        (
            "class A { override\n x = 1 }\n",
            &[("override", 10, 18), ("x", 20, 25)][..],
        ),
        (
            "class A { accessor\n x = 1 }\n",
            &[("accessor", 10, 18), ("x", 20, 25)][..],
        ),
        (
            "interface I { abstract\n m(): void }\n",
            &[("abstract", 14, 22), ("m", 24, 33)][..],
        ),
        (
            "class A { private\n x = 1 }\n",
            &[("private", 10, 17), ("x", 19, 24)][..],
        ),
        (
            "class A { protected\n x = 1 }\n",
            &[("protected", 10, 19), ("x", 21, 26)][..],
        ),
    ] {
        pinned(source, expected);
    }

    // The measured exception: `static` stays a modifier across the break, so
    // this is one member whose name is the second word.
    pinned("class A { static\n x = 1 }\n", &[("x", 18, 23)]);

    // Same-line controls: the gate must not touch the modifier shape. `async`
    // is a method head rather than a property; the rest are properties.
    pinned("class A { public x = 1 }\n", &[("x", 17, 22)]);
    pinned("class A { readonly x = 1 }\n", &[("x", 19, 24)]);
    pinned("class A { declare x = 1 }\n", &[("x", 18, 23)]);
    pinned("class A { async m() {} }\n", &[("m", 16, 22)]);
    // Class-side pin of the registered same-line divergence: the restricted
    // parse reads each of these as two members plus `1005`, while the default
    // parse, vanilla TS 4.9.5 and this implementation read one modifier-led
    // member. Do not "fix" these rows to the restricted shape.
    pinned("class A { override x = 1 }\n", &[("x", 19, 24)]);
    pinned("class A { accessor x = 1 }\n", &[("x", 19, 24)]);
    pinned("interface I { abstract m(): void }\n", &[("m", 23, 32)]);
    pinned("class A { static x = 1 }\n", &[("x", 17, 22)]);

    // The keyword may also be the member's own name *and* be followed by a
    // member head: on one line the first word is the modifier, across a break
    // both words are names.
    pinned("class A { public public = 1 }\n", &[("public", 17, 27)]);
    pinned(
        "class A { public\n public = 1 }\n",
        &[("public", 10, 16), ("public", 18, 28)],
    );

    // A comment between the break and the head does not re-attach the keyword,
    // and a member head on the next line with no indentation is the same shape.
    pinned(
        "class A { public\n /* c */ x = 1 }\n",
        &[("public", 10, 16), ("x", 26, 31)],
    );
    pinned(
        "class A { public\nx = 1 }\n",
        &[("public", 10, 16), ("x", 17, 22)],
    );

    // Failure path: `public` before the closing brace is the name, and the
    // member is not swallowed; an unterminated body keeps the member and
    // reports the missing piece instead of dropping `public` into a modifier
    // run.
    pinned("class A { public\n }\n", &[("public", 10, 16)]);
    let found = errors("class A { public");
    assert_eq!(
        members("class A { public"),
        vec![("public".to_string(), 10, 16)]
    );
    assert!(
        found.iter().any(|(start, _, _)| *start >= 16),
        "expected a report at/after 16, got {found:?}"
    );

    // Identifier positions are untouched: outside a member body the gate is
    // not consulted, so the word keeps its module-level meaning.
    let declaration = parse("let public = 1;\n");
    assert_eq!(declaration.module.items[0].kind, ItemKind::Let);
    assert_eq!(declaration.module.items[0].name.as_deref(), Some("public"));
    let constant = parse("const public = 1;\n");
    assert_eq!(constant.module.items[0].kind, ItemKind::Const);
    assert_eq!(constant.module.items[0].name.as_deref(), Some("public"));
    let alias = parse("type public = number;\n");
    assert_eq!(alias.module.items[0].kind, ItemKind::TypeAlias);
    assert_eq!(alias.module.items[0].name.as_deref(), Some("public"));
}

/// `class A { static { … } }` stays an ECMAScript 2022 **static
/// initialization block** in this implementation.
///
/// Records (DevEco 26.0.0.851, `compilerSha256`
/// a5edb97fa194adb6a0cb4dd45ec924371c98982e051303c580dec3721169d514,
/// customized TypeScript 4.9.5 ETS; vanilla TypeScript 4.9.5 `sha256`
/// 2e78d8d8d3b631646830e478dbee1ca109474840fe5ed7ca6c5b418f2e20b1a2). The
/// variable is **`ts.createSourceFile`'s sixth argument**, which selects this
/// build's ETS-restricted parse; **both** committed drivers pass the compiler
/// options there (`typescript_syntax_oracle.js`, and `type_oracle.js`'s
/// `createHost`: `createSourceFile(fileName, source, options.target, true,
/// ts.ScriptKind.ETS, options)`), so both read the restricted side — the type
/// driver reports `class A { static { } }` as `status: "skipped",
/// reason: "parse-errors"`.
///
/// * **Restricted parse (both committed drivers):**
///   `class A { static { } }` reports
///   `1146 [16,16) "Declaration expected."`,
///   `1005 [17,18) "';' expected."`,
///   `1128 [21,22) "Declaration or statement expected."`
///   and models a member named `static` plus a `Block`. `static {}` and
///   `static { this.x = 1; }` get the same three codes at their own offsets
///   (`1128` at 20 and 33 respectively). This is the **submitted reference's**
///   answer, so keeping the block is a registered divergence from it.
/// * **Default parse (omitting the sixth argument, or passing options without
///   `ets`) and vanilla TypeScript 4.9.5:** no parse diagnostics and a
///   `ClassStaticBlockDeclaration` — `[10,20)` for `static { }`, `[10,19)` for
///   `static {}`; the only record for `static { this.x = 1; }` is the checker's
///   `2339 [24,25) "Property 'x' does not exist on type 'typeof A'."`.
///
/// We keep the block: it is standard ECMAScript 2022 / TypeScript 4.4+ syntax,
/// the default parse and vanilla agree, and the CST/analysis/navigation model
/// resolves the block's static `this`
/// (`tests/analysis/member_static_scope.rs`,
/// `tests/features/rename_closure.rs`). Implementing the restricted side's
/// recovery would delete that capability, so the decision is pinned here — this
/// test fails if `static {` is ever changed to recovery (mutating
/// `starts_member_head` to drop `LBrace` reddens it with `';' expected.` at
/// 17..18 and `Declaration or statement expected.` at 21..22). The neighbouring
/// `static` shapes keep their own answers and are asserted alongside, so the
/// two paths cannot pollute each other. The parse-mode ownership question —
/// which mode the repository's parser should treat as its reference — is
/// registered as the follow-up.
#[test]
fn a_class_static_initialization_block_stays_a_static_block() {
    for (source, text) in [
        ("class A { static { } }", "static { }"),
        ("class A { static {} }", "static {}"),
        (
            "class A { static { this.x = 1; } }",
            "static { this.x = 1; }",
        ),
    ] {
        let output = parse(source);
        assert!(output.errors.is_empty(), "{source:?}: {:?}", output.errors);
        assert_eq!(
            count_nodes(&output.green, SyntaxKind::Error),
            0,
            "{source:?}: the block must not go through recovery"
        );
        assert_eq!(
            member_shapes(source),
            vec![(ItemKind::Block, String::new(), text.to_string())],
            "{source:?}"
        );
    }

    // A nested class keeps its own block, and a field after the block is a
    // sibling member — the recovery side would have swallowed both.
    assert_eq!(
        member_shapes("class A { static { } x = 1 }"),
        vec![
            (ItemKind::Block, String::new(), "static { }".to_string()),
            (ItemKind::Field, "x".to_string(), "x = 1".to_string()),
        ]
    );
    let output = parse("class A { static { class B { static { } } } }");
    assert!(output.errors.is_empty(), "{:?}", output.errors);

    // `static` as the member's own name or as a modifier of something else is
    // decided by the member-head lookahead, not by the block: all of these stay
    // clean and none becomes a block.
    for (source, expected) in [
        ("class A { static() {} }", (ItemKind::Function, "static")),
        ("class A { static = 1 }", (ItemKind::Field, "static")),
        ("class A { static: number }", (ItemKind::Field, "static")),
        ("class A { static #x = 1 }", (ItemKind::Field, "#x")),
        (
            "class A { static get x() { return 1; } }",
            (ItemKind::Function, "x"),
        ),
    ] {
        let output = parse(source);
        assert!(output.errors.is_empty(), "{source:?}: {:?}", output.errors);
        assert_eq!(
            member_shapes(source),
            vec![(
                expected.0,
                expected.1.to_string(),
                slice(source, output.module.items[0].members[0].range).to_string()
            )],
            "{source:?}"
        );
    }
}

#[test]
fn legal_member_modifier_combinations_keep_their_parse_shape() {
    // The lookahead only turns a keyword into a name when no member can
    // follow it, so every legal modifier combination keeps the exact member
    // text and shape it had before (`public static readonly x`,
    // `static async foo`, `public get x`, `private static [key: string]`,
    // generator/accessor chains, and a modifier followed by a line break).
    let source = "\
class A {
  public static readonly x: number = 1;
  static async foo() {}
  public get xy() { return 1; }
  private static [key: string]: number;
  static *gen() {}
  readonly get z() { return 2; }
  static y: number = 3;
  public static plain = 4;
  static #secret = 6;
  static
  w: number = 5;
}
";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(count_nodes(&output.green, SyntaxKind::Error), 0);
    assert_eq!(
        member_shapes(source),
        [
            (
                ItemKind::Field,
                "x".to_string(),
                "public static readonly x: number = 1;".to_string()
            ),
            (
                ItemKind::Function,
                "foo".to_string(),
                "static async foo() {}".to_string()
            ),
            (
                ItemKind::Function,
                "xy".to_string(),
                "public get xy() { return 1; }".to_string()
            ),
            (
                ItemKind::Field,
                "key".to_string(),
                "private static [key: string]: number;".to_string()
            ),
            (
                ItemKind::Function,
                "gen".to_string(),
                "static *gen() {}".to_string()
            ),
            (
                ItemKind::Function,
                "z".to_string(),
                "readonly get z() { return 2; }".to_string()
            ),
            (
                ItemKind::Field,
                "y".to_string(),
                "static y: number = 3;".to_string()
            ),
            (
                ItemKind::Field,
                "plain".to_string(),
                "public static plain = 4;".to_string()
            ),
            (
                ItemKind::Field,
                "#secret".to_string(),
                "static #secret = 6;".to_string()
            ),
            (
                ItemKind::Field,
                "w".to_string(),
                "static\n  w: number = 5;".to_string()
            ),
        ]
    );
}

#[test]
fn member_keyword_name_keeps_its_field_when_the_initializer_is_broken() {
    // `static` is the member name, so the field survives and the broken
    // initializer reports the usual 1109 `Expression expected.` on the `;`
    // (the same recovery as `x = ;`), keeping the following member.
    let source = "class A { static = ; x: number = 1; }";
    let output = parse(source);
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(arkts_lsp::syntax::error::SyntaxErrorKind::ExpressionExpected)
    );
    assert_eq!(slice(source, output.errors[0].range), ";");
    assert_eq!(
        member_shapes(source),
        [
            (
                ItemKind::Field,
                "static".to_string(),
                "static = ;".to_string()
            ),
            (
                ItemKind::Field,
                "x".to_string(),
                "x: number = 1;".to_string()
            ),
        ]
    );
}

#[test]
fn lone_member_modifier_keyword_does_not_swallow_following_members() {
    // A malformed member holding only `static` stays one member: the next
    // member and the following top-level declaration survive. DevEco parses
    // `static;` as a property named `static` and reports nothing.
    let source = "class A {\n  static;\n  x: number = 1;\n}\nconst after = 2;\n";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(
        member_shapes(source),
        [
            (ItemKind::Field, "static".to_string(), "static;".to_string()),
            (
                ItemKind::Field,
                "x".to_string(),
                "x: number = 1;".to_string()
            ),
        ]
    );
    assert!(output.module.items[1].name.as_deref() == Some("after"));

    // Without the semicolon the member still ends at the class brace and is
    // now a field named by the keyword (the bare member-name follow-up), and
    // the sibling declaration survives.
    let source = "class A {\n  static\n}\nconst after = 2;\n";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items[0].members.len(), 1);
    assert_eq!(output.module.items[0].members[0].kind, ItemKind::Field);
    assert_eq!(
        output.module.items[0].members[0].name.as_deref(),
        Some("static")
    );
    assert!(
        output
            .module
            .items
            .iter()
            .any(|item| item.name.as_deref() == Some("after"))
    );

    // The struct body keeps its following member too.
    let source = "struct S {\n  static;\n  readonly: number = 1;\n}\n";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(
        member_shapes(source),
        [
            (ItemKind::Field, "static".to_string(), "static;".to_string()),
            (
                ItemKind::Field,
                "readonly".to_string(),
                "readonly: number = 1;".to_string()
            ),
        ]
    );
}

/// a modifier word in **parameter position** is the parameter's
/// own name unless a binding head follows it, and that rule is independent of
/// the enclosing function kind.
///
/// Measured with the committed `typescript_syntax_oracle.js` driver (DevEco
/// 26.0.0.851, ETS restricted parse) and its 5-argument default parse: both
/// read `function f(public: number)` as one `Parameter` named `public`
/// `[11,25)` with type `NumberKeyword` `[19,25)` and no parse diagnostic. The
/// free function cannot own a parameter property, so the word is not peeled.
#[test]
fn parser_reads_parameter_modifier_words_as_names() {
    let source = "function f(public: number) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.name.as_deref(), Some("public"));
    assert_eq!(parameter.binding.name_range, Some(range(11, 17)));
    assert_eq!(parameter.type_range, Some(range(19, 25)));
    assert_eq!(parameter.visibility, None);
    assert!(!parameter.is_readonly);
    assert!(!parameter.is_override);

    // A method parameter list has the same shape (`public` `[12,18)`, type
    // `[20,26)`), so this is not a "free function only" special case.
    let source = "class A { m(public: number) {} }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let method = &output.module.items[0].members[0];
    let signature = only_signature(method);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.name.as_deref(), Some("public"));
    assert_eq!(parameter.binding.name_range, Some(range(12, 18)));
    assert_eq!(parameter.type_range, Some(range(20, 26)));
    assert_eq!(parameter.visibility, None);
}

/// The arrow-parameter regression from: the old unconditional peel
/// consumed `public`, then the body `{}` was recovered as an `ObjectPattern`
/// parameter and the arrow lost its `Block`. Both measured references read one
/// parameter `public` and a normal body.
#[test]
fn parser_keeps_arrow_parameters_that_are_modifier_words() {
    for (source, type_range) in [
        ("const f = (public) => {};", None),
        ("const g = (public: number) => {};", Some(range(19, 25))),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_no_errors(&output);
        let signature = only_signature(&output.module.items[0]);
        assert_eq!(signature.parameters.len(), 1, "{source}");
        let parameter = &signature.parameters[0];
        assert_eq!(
            parameter.binding.name.as_deref(),
            Some("public"),
            "{source}"
        );
        assert_eq!(
            parameter.binding.name_range,
            Some(range(11, 17)),
            "{source}"
        );
        assert_eq!(parameter.type_range, type_range, "{source}");
        assert_eq!(parameter.visibility, None, "{source}");
        assert_eq!(
            count_nodes(&output.green, SyntaxKind::BlockStatement),
            1,
            "{source}"
        );
        assert!(
            output
                .green
                .contains_node(SyntaxKind::ArrowFunctionExpression),
            "{source}"
        );
    }
}

/// The constructor parameter-property shapes that must **not** change: a
/// binding head after the modifier keeps it a property. The measured reference
/// ranges are `x` `[29,30)` / type `[32,38)` for `public x`, and `y`
/// `[31,32)` / type `[34,40)` for `readonly y`.
#[test]
fn parser_keeps_constructor_parameter_properties_with_ranges() {
    let source = "class A { constructor(public x: number) {} }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.name.as_deref(), Some("x"));
    assert_eq!(parameter.binding.name_range, Some(range(29, 30)));
    assert_eq!(parameter.range, range(22, 38));
    assert_eq!(parameter.type_range, Some(range(32, 38)));
    assert_eq!(parameter.visibility, Some(ParameterVisibility::Public));
    assert!(!parameter.is_readonly);

    let source = "class A { constructor(readonly y: string) {} }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.name.as_deref(), Some("y"));
    assert_eq!(parameter.binding.name_range, Some(range(31, 32)));
    assert_eq!(parameter.range, range(22, 40));
    assert_eq!(parameter.type_range, Some(range(34, 40)));
    assert_eq!(parameter.visibility, None);
    assert!(parameter.is_readonly);
}

/// A modifier followed by a second copy of the same word: the first is the
/// modifier, the second (now followed by `:`) is the name. Measured `[29,35)`
/// for the name with a `PublicKeyword` child.
#[test]
fn parser_allows_a_constructor_parameter_property_named_like_its_modifier() {
    let source = "class A { constructor(public public: number) {} }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.name.as_deref(), Some("public"));
    assert_eq!(parameter.binding.name_range, Some(range(29, 35)));
    assert_eq!(parameter.visibility, Some(ParameterVisibility::Public));
    assert_eq!(parameter.type_range, Some(range(37, 43)));
}

/// Every word in `member_head::is_member_modifier`'s peel set follows the same
/// gate, so the parameter path carries no word list of its own.
///
/// `accessor` and `override` are the registered boundary: the committed
/// ETS-restricted driver reads `constructor(override x: number)` as two
/// parameters plus `1005`, while the 5-argument default parse and vanilla TS
/// 4.9.5 read one property `x`; this implementation follows the default side
/// for those two same-line rows, exactly like `current_is_modifier`. Every
/// other row agrees across both parses.
#[test]
fn parser_peels_every_member_modifier_word_before_a_parameter_binding() {
    let words = [
        "abstract",
        "accessor",
        "async",
        "declare",
        "export",
        "in",
        "out",
        "override",
        "private",
        "protected",
        "public",
        "readonly",
        "static",
    ];
    for word in words {
        let source = format!("class A {{ constructor({word} x: number) {{}} }}");
        let output = parse(&source);
        assert_eq!(output.green.text(), source);
        assert!(
            output.errors.is_empty(),
            "{word}: {source}: {:?}",
            output.errors
        );
        let signature = only_signature(&output.module.items[0].members[0]);
        assert_eq!(signature.parameters.len(), 1, "{word}: {source}");
        let parameter = &signature.parameters[0];
        let name_start = 22 + word.len() + 1;
        assert_eq!(parameter.binding.name.as_deref(), Some("x"), "{word}");
        assert_eq!(
            parameter.binding.name_range,
            Some(range(name_start, name_start + 1)),
            "{word}"
        );
        assert_eq!(
            parameter.type_range,
            Some(range(name_start + 3, name_start + 9)),
            "{word}"
        );
        let (visibility, is_readonly, is_override) = match word {
            "public" => (Some(ParameterVisibility::Public), false, false),
            "protected" => (Some(ParameterVisibility::Protected), false, false),
            "private" => (Some(ParameterVisibility::Private), false, false),
            "readonly" => (None, true, false),
            "override" => (None, false, true),
            _ => (None, false, false),
        };
        assert_eq!(parameter.visibility, visibility, "{word}");
        assert_eq!(parameter.is_readonly, is_readonly, "{word}");
        assert_eq!(parameter.is_override, is_override, "{word}");
    }
}

/// Without a following binding head the word **is** the parameter name — in a
/// constructor too, so this is not decided by the enclosing function kind.
/// Measured with both parses: name `[22,28)` (`readonly` `[22,30)`, `static`
/// `[22,28)`) and no parse diagnostic.
#[test]
fn parser_reads_modifier_words_without_binding_heads_as_parameter_names() {
    for word in ["public", "readonly", "static"] {
        let source = format!("class A {{ constructor({word}: number) {{}} }}");
        let output = parse(&source);
        assert_eq!(output.green.text(), source);
        assert_no_errors(&output);
        let signature = only_signature(&output.module.items[0].members[0]);
        assert_eq!(signature.parameters.len(), 1, "{word}");
        let parameter = &signature.parameters[0];
        assert_eq!(parameter.binding.name.as_deref(), Some(word), "{word}");
        assert_eq!(
            parameter.binding.name_range,
            Some(range(22, 22 + word.len())),
            "{word}"
        );
        assert_eq!(
            parameter.type_range,
            Some(range(22 + word.len() + 2, 22 + word.len() + 8)),
            "{word}"
        );
        assert_eq!(parameter.visibility, None, "{word}");
        assert!(!parameter.is_readonly, "{word}");
        assert!(!parameter.is_override, "{word}");
    }

    // A free function can still peel a word when a *binding head* follows it:
    // the reference reads one parameter named `public` with a `PublicKeyword`.
    let source = "function f(public public: number) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.name.as_deref(), Some("public"));
    assert_eq!(parameter.binding.name_range, Some(range(18, 24)));
    assert_eq!(parameter.visibility, Some(ParameterVisibility::Public));
    assert_eq!(parameter.type_range, Some(range(26, 32)));
}

/// The same-line half of the gate, shared with the member path through
/// `modifier_survives_line_break`.
#[test]
fn parser_gates_parameter_modifiers_on_the_same_line() {
    // `public` then a break: the break ends the modifier run, `public` is the
    // first parameter and `x` the second; the missing comma is reported at
    // `x` (measured `1005 [31,32)`).
    let source = "class A { constructor(public\n  x) {} }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert_eq!(signature.parameters.len(), 2);
    assert_eq!(
        signature.parameters[0].binding.name.as_deref(),
        Some("public")
    );
    assert_eq!(signature.parameters[0].range, range(22, 28));
    assert_eq!(signature.parameters[0].visibility, None);
    assert_eq!(signature.parameters[1].binding.name.as_deref(), Some("x"));
    assert_eq!(signature.parameters[1].range, range(31, 32));
    assert_eq!(output.errors.len(), 1);
    assert_eq!(output.errors[0].range, range(31, 32));
    assert_eq!(output.errors[0].message, "',' expected.");

    // `static` is the one measured word that survives a break, so this is one
    // property `x` [22,32) (the exception `modifier_survives_line_break`
    // answers; ).
    let source = "class A { constructor(static\n  x) {} }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.name.as_deref(), Some("x"));
    assert_eq!(parameter.range, range(22, 32));
    assert_eq!(parameter.type_range, None);

    // A break before the annotation is not before a binding head: the word
    // stays the name and its type still parses (measured `[22,37)`).
    let source = "class A { constructor(public\n: number) {} }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.name.as_deref(), Some("public"));
    assert_eq!(parameter.binding.name_range, Some(range(22, 28)));
    assert_eq!(parameter.range, range(22, 37));
    assert_eq!(parameter.type_range, Some(range(31, 37)));
}

/// A comment is not a line break, and `@` is not a binding head.
#[test]
fn parser_does_not_treat_comments_or_decorators_as_binding_heads() {
    // Comment only: `public` still modifies `x` (measured one parameter `x`
    // [35,36), no diagnostic).
    let source = "class A { constructor(public /*c*/ x) {} }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.name.as_deref(), Some("x"));
    assert_eq!(parameter.visibility, Some(ParameterVisibility::Public));

    // Decorator after the word: `public` is the first parameter's name and the
    // decorated `x` is the continue-the-list recovery parameter, with the
    // missing comma at `@` (measured `1005 [29,30)`).
    let source = "class A { constructor(public @dec x) {} }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.errors.len(), 1);
    assert_eq!(output.errors[0].range, range(29, 30));
    assert_eq!(output.errors[0].message, "',' expected.");
    let signature = only_signature(&output.module.items[0].members[0]);
    assert_eq!(signature.parameters.len(), 2);
    assert_eq!(
        signature.parameters[0].binding.name.as_deref(),
        Some("public")
    );
    assert_eq!(signature.parameters[0].range, range(22, 28));
    assert_eq!(signature.parameters[0].visibility, None);
    assert_eq!(signature.parameters[1].decorators.len(), 1);
    assert_eq!(signature.parameters[1].decorators[0].name, "dec");
    assert_eq!(signature.parameters[1].binding.name.as_deref(), Some("x"));
}

/// The missing-comma recovery still sees a modifier word as the start of the
/// next parameter and then peels it (measured two parameters, the second named
/// `b` with a `PublicKeyword`, `1005 [13,19)`).
#[test]
fn parser_recovers_a_missing_comma_before_a_parameter_modifier() {
    let source = "function f(a public b) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.errors.len(), 1);
    assert_eq!(output.errors[0].range, range(13, 19));
    assert_eq!(output.errors[0].message, "',' expected.");
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 2);
    assert_eq!(signature.parameters[0].binding.name.as_deref(), Some("a"));
    assert_eq!(signature.parameters[0].range, range(11, 12));
    assert_eq!(signature.parameters[1].binding.name.as_deref(), Some("b"));
    assert_eq!(signature.parameters[1].range, range(13, 21));
    assert_eq!(
        signature.parameters[1].visibility,
        Some(ParameterVisibility::Public)
    );
}

/// Damaged lists stay fail-closed: the word becomes the parameter name rather
/// than a forged parameter property, and the missing/truncated tail is reported
/// without panicking.
#[test]
fn parser_fails_closed_on_a_damaged_parameter_prefix() {
    // End of file after the word: one parameter named `public`, no visibility,
    // and the reference's `1005` at the end of input.
    let source = "class A { constructor(public";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.name.as_deref(), Some("public"));
    assert_eq!(parameter.range, range(22, 28));
    assert_eq!(parameter.visibility, None);
    assert_eq!(output.errors.len(), 1);
    assert_eq!(output.errors[0].range, range(28, 28));
    assert_eq!(output.errors[0].message, "')' expected.");

    // `public:` with no type: the word is the name and the annotation
    // recovers as an empty type (measured `1110` at `[29,29)`), no panic.
    let source = "class A { constructor(public:";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.name.as_deref(), Some("public"));
    assert_eq!(parameter.range, range(22, 29));
    assert_eq!(parameter.visibility, None);
    assert_eq!(output.errors.len(), 1);
    assert_eq!(output.errors[0].range, range(29, 29));
    assert_eq!(output.errors[0].message, "Type expected.");
}

/// `export` is the one declaration keyword that is also in the modifier peel
/// set, so it is peeled before a binding head instead of ending the list
///
/// Measured with the committed driver in both parse modes:
/// `class A { constructor(export x: number) {} }` is one parameter `x`
/// `[29,30)` carrying an `ExportKeyword` and no diagnostic;
/// `function f(a export b) {}` is two parameters with `export` peeled into the
/// second and `1005` at `[13,19)`. The AST records no `is_export` on a
/// parameter (the word only widens the parameter's range to `[22,38)`), unlike
/// the reference's CST keyword child.
#[test]
fn parser_peels_export_before_a_parameter_binding() {
    let source = "class A { constructor(export x: number) {} }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.name.as_deref(), Some("x"));
    assert_eq!(parameter.binding.name_range, Some(range(29, 30)));
    assert_eq!(parameter.range, range(22, 38));
    assert_eq!(parameter.type_range, Some(range(32, 38)));
    assert_eq!(parameter.visibility, None);
    assert!(!parameter.is_readonly);
    assert!(!parameter.is_override);

    // In the missing-comma recovery position the word is peeled into the
    // *next* parameter rather than ending the list.
    let source = "function f(a export b) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.errors.len(), 1);
    assert_eq!(output.errors[0].range, range(13, 19));
    assert_eq!(output.errors[0].message, "',' expected.");
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 2);
    assert_eq!(signature.parameters[0].binding.name.as_deref(), Some("a"));
    assert_eq!(signature.parameters[1].binding.name.as_deref(), Some("b"));
    assert_eq!(signature.parameters[1].range, range(13, 21));
}

/// The reverse boundary of the `export` refinement: without a following
/// binding head the word still ends the parameter list like the other
/// declaration keywords, and no parameter is forged.
#[test]
fn parser_keeps_the_declaration_break_for_a_bare_export() {
    for source in [
        "class A { constructor(export) {} }",
        "class A { constructor(export ) {} }",
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        let signature = only_signature(&output.module.items[0].members[0]);
        assert!(signature.parameters.is_empty(), "{source}");
        assert_eq!(signature.parameters_range, range(21, 22), "{source}");
        assert!(
            !output.errors.is_empty(),
            "{source}: the truncated list must report"
        );
        assert!(
            output.errors.iter().any(|error| error
                .message
                .contains("A constructor, method, accessor, or property was expected.")),
            "{source}: {:?}",
            output.errors
        );
    }
}

/// The module-level `export` declarations are `at_declaration_break`'s
/// original responsibility and are unchanged by the parameter refinement.
#[test]
fn parser_keeps_module_level_export_declarations() {
    let source = "export class A {}";
    let output = parse(source);
    assert_no_errors(&output);
    assert_eq!(output.module.items.len(), 1);
    assert_eq!(output.module.items[0].kind, ItemKind::Class);
    assert_eq!(output.module.items[0].name.as_deref(), Some("A"));
    assert!(output.module.items[0].is_export);

    let source = "export function g() {}";
    let output = parse(source);
    assert_no_errors(&output);
    assert_eq!(output.module.items.len(), 1);
    assert_eq!(output.module.items[0].kind, ItemKind::Function);
    assert!(output.module.items[0].is_export);
    assert!(
        only_signature(&output.module.items[0])
            .parameters
            .is_empty()
    );

    let source = "export interface I {}";
    let output = parse(source);
    assert_no_errors(&output);
    assert_eq!(output.module.items.len(), 1);
    assert_eq!(output.module.items[0].kind, ItemKind::Interface);
    assert!(output.module.items[0].is_export);

    // The export-clause item keeps its existing (malformed, empty-clause)
    // shape; this only pins that the parameter refinement did not steal it.
    let source = "export {}";
    let output = parse(source);
    assert_eq!(output.module.items.len(), 1);
    assert_eq!(output.module.items[0].kind, ItemKind::Export);
    assert!(output.module.items[0].is_export);
}

/// Every remaining declaration keyword is not a modifier, so it still ends
/// the parameter list at an element position: the malformed function keeps
/// only its first parameter and the keyword re-parses as a sibling
/// declaration. `interface` used to be in this row; removed it
/// because the reference accepts it as a parameter name (see
/// [`parser_accepts_contextual_declaration_words_as_parameter_names`]).
#[test]
fn parser_keeps_the_declaration_break_for_non_modifier_keywords() {
    for (source, kind, name) in [
        ("function f(a class After {}) {}", ItemKind::Class, "After"),
        ("function f(a import b) {}", ItemKind::Import, "b"),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        let signature = only_signature(&output.module.items[0]);
        assert_eq!(signature.parameters.len(), 1, "{source}");
        assert_eq!(
            signature.parameters[0].binding.name.as_deref(),
            Some("a"),
            "{source}"
        );
        assert_eq!(signature.parameters_range, range(10, 12), "{source}");
        let sibling = output
            .module
            .items
            .iter()
            .find(|item| item.kind == kind)
            .unwrap_or_else(|| panic!("{source}: sibling declaration of {kind:?}"));
        assert_eq!(sibling.name.as_deref(), Some(name), "{source}");
        assert_eq!(
            sibling.range,
            range(13, sibling.range.end().into()),
            "{source}"
        );
    }
}

/// `export` no longer peels before a reserved word. The binding
/// head is a *binding name*, and the scanner's reserved words cannot be one
/// (the shared `keyword::can_start_binding` table), so the modifier run stops,
/// `at_declaration_break` ends the parameter list, and the declaration
/// re-parses as a sibling. Fail-closed by choice: **zero** parameters are
/// fabricated and no parameter is named `class`/`function`/`import`.
///
/// Reference (committed `typescript_syntax_oracle.js`, DevEco 26.0.0.851, ETS
/// restricted parse): `constructor(export class B {})` keeps the
/// `ExportKeyword` and reports `1359` with a *missing* identifier — one
/// parameter `[22,28)` carrying `ExportKeyword` + empty `Identifier`, then
/// `1128` on `)` `[39,40)` and on `}` `[41,42)`, and the reclaimed `class B {}`
/// is a sibling (not exported). This implementation takes the issue's
/// fail-closed branch instead of reproducing that empty-named parameter.
#[test]
fn parser_fails_closed_when_export_precedes_a_reserved_word() {
    // Constructor: no parameter, and the reclaimed `export class B {}` is a
    // sibling declaration. The constructor member itself stops at the word.
    let source = "class A { constructor(export class B {}) }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert!(signature.parameters.is_empty(), "{:?}", output.errors);
    assert_eq!(output.module.items.len(), 2);
    assert_eq!(output.module.items[1].kind, ItemKind::Class);
    assert_eq!(output.module.items[1].name.as_deref(), Some("B"));
    assert!(!output.errors.is_empty());

    // Free function: the same break, and the class declaration is reclaimed.
    let source = "function f(export class B {}) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0]);
    assert!(signature.parameters.is_empty());
    assert_eq!(output.module.items[1].kind, ItemKind::Class);
    assert_eq!(output.module.items[1].name.as_deref(), Some("B"));
    assert!(!output.errors.is_empty());

    // `function` and `import` are reserved too, so neither can become a name.
    for (source, kind, name) in [
        ("function f(export function) {}", ItemKind::Function, None),
        (
            "function f(export import b) {}",
            ItemKind::Import,
            Some("b"),
        ),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        let signature = only_signature(&output.module.items[0]);
        assert!(
            signature.parameters.is_empty(),
            "{source}: {:?}",
            output.errors
        );
        let sibling = output
            .module
            .items
            .iter()
            .skip(1)
            .find(|item| item.kind == kind)
            .unwrap_or_else(|| panic!("{source}: reclaimed {kind:?} declaration"));
        assert_eq!(sibling.name.as_deref(), name, "{source}");
        assert!(!output.errors.is_empty(), "{source}");
    }
}

/// `interface` is a *contextual* keyword, not one of the scanner's reserved
/// words, so it stays a binding name: `export interface I {}` peels `export`
/// and reads `interface` as the parameter, exactly like the reference
/// (measured: three parameters — `interface` `[18,27)`, `I` `[28,29)` and the
/// `{}` pattern `[30,32)` — with `1005` on each missing separator). This pins
/// that the fix is the shared reserved-word table, not a parameter word list
/// that also swallows contextual keywords.
#[test]
fn parser_keeps_interfaces_contextual_keyword_as_a_parameter_name() {
    let source = "function f(export interface I {}) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 3);
    assert_eq!(
        signature.parameters[0].binding.name.as_deref(),
        Some("interface")
    );
    assert_eq!(signature.parameters[0].range, range(11, 27));
    assert_eq!(signature.parameters[1].binding.name.as_deref(), Some("I"));
    assert_eq!(
        signature.parameters[2].binding.kind,
        BindingKind::ObjectPattern
    );
    assert_eq!(signature.parameters[2].range, range(30, 32));
    assert_eq!(output.errors.len(), 2);
    assert_eq!(output.errors[0].range, range(28, 29));
    assert_eq!(output.errors[0].message, "',' expected.");
    assert_eq!(output.errors[1].range, range(30, 31));
}

/// `export {}` used to forge **one** parameter covering both tokens with zero
/// errors (`ExportKeyword` + object pattern). The reference's
/// `canFollowExportModifier` excludes `{`, so `export` is not a parameter
/// modifier there: measured shape is the empty-named parameter `[22,28)`,
/// `1005` on `{` `[29,30)`, then the object pattern as the *second* parameter
/// `[29,31)`. This implementation matches that shape (including the free
/// function row `[11,17)` / `[18,20)`), so the acceptance's reference branch is
/// met for this malformed form.
#[test]
fn parser_keeps_export_out_of_an_object_pattern_binding_head() {
    let source = "class A { constructor(export {}) }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert_eq!(signature.parameters.len(), 2, "{:?}", output.errors);
    assert_eq!(
        signature.parameters[0].binding.kind,
        BindingKind::Identifier
    );
    assert_eq!(signature.parameters[0].binding.name.as_deref(), None);
    assert_eq!(signature.parameters[0].binding.name_range, None);
    assert_eq!(signature.parameters[0].range, range(22, 28));
    assert_eq!(
        signature.parameters[1].binding.kind,
        BindingKind::ObjectPattern
    );
    assert_eq!(signature.parameters[1].range, range(29, 31));
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::IdentifierExpected)
    );
    assert_eq!(output.errors[0].range, range(22, 28));
    assert_eq!(
        output.errors[0].message,
        "Identifier expected. 'export' is a reserved word that cannot be used here."
    );
    assert_eq!(output.errors[1].range, range(29, 30));
    assert_eq!(output.errors[1].message, "',' expected.");

    // Free function: same shape one list level out.
    let source = "function f(export {}) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 2);
    assert_eq!(signature.parameters[0].range, range(11, 17));
    assert_eq!(
        signature.parameters[1].binding.kind,
        BindingKind::ObjectPattern
    );
    assert_eq!(signature.parameters[1].range, range(18, 20));
    assert_eq!(output.errors.len(), 2);
    assert_eq!(output.errors[0].range, range(11, 17));
    assert_eq!(output.errors[1].range, range(18, 19));
}

/// The export exclusion above is narrow: `[` and `...` are still parameter
/// binding heads after `export`, and every other modifier word still peels
/// before a pattern. Reference rows (same driver): `constructor(export [])` is
/// one parameter `[22,31)` with `ExportKeyword` + `ArrayBindingPattern` and no
/// diagnostic; `function f(export ...xs) {}` is one rest parameter `[11,23)`;
/// `function f(public {a}: any) {}` is one `PublicKeyword` + object pattern
/// `[11,26)`, while `static {a}` peels `static` without recording visibility.
#[test]
fn parser_still_peels_modifiers_before_pattern_and_rest_binding_heads() {
    for (source, kind, parameter_range) in [
        (
            "class A { constructor(export []) }",
            BindingKind::ArrayPattern,
            range(22, 31),
        ),
        (
            "class A { constructor(export [a]) {} }",
            BindingKind::ArrayPattern,
            range(22, 32),
        ),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_no_errors(&output);
        let signature = only_signature(&output.module.items[0].members[0]);
        assert_eq!(signature.parameters.len(), 1, "{source}");
        assert_eq!(signature.parameters[0].binding.kind, kind, "{source}");
        assert_eq!(signature.parameters[0].range, parameter_range, "{source}");
    }

    let source = "function f(export ...xs) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert!(parameter.is_rest);
    assert_eq!(parameter.binding.name.as_deref(), Some("xs"));
    assert_eq!(parameter.range, range(11, 23));

    // Every non-`export` modifier keeps peeling before `{` (the export
    // exclusion must not leak into the shared peel set).
    let source = "function f(public {a}: any) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.kind, BindingKind::ObjectPattern);
    assert_eq!(parameter.visibility, Some(ParameterVisibility::Public));
    assert_eq!(parameter.range, range(11, 26));

    let source = "function f(static {a}: any) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.kind, BindingKind::ObjectPattern);
    assert_eq!(parameter.visibility, None);
    assert_eq!(parameter.range, range(11, 26));
}

/// A reserved word in the parameter's *name* position is reported through the
/// shared reserved-word table instead of being accepted as the name. The word
/// is consumed and the parameter keeps a missing name, so the enclosing list
/// keeps making progress (reference: TS 1359
/// `Identifier expected. '<word>' is a reserved word that cannot be used
/// here.`, with a missing identifier).
///
/// The reference's 1359 shape holds for `true`/`const`/`import`/`export`/
/// `void` (measured with the committed driver); `import`/`export` do not reach
/// this test
/// because this layer's `at_declaration_break` ends the list first (their
/// pre-existing 0-parameter deviation, pinned by the declaration-break tests).
///
/// **Registered deviation: `return`.** The reference does not
/// give `return` the 1359 shape: its parameter-list reader refuses the word
/// and aborts the list with TS 1390 (`'return' is not allowed as a parameter
/// name.` at `[11,17)`) plus TS 1109 (`Expression expected.` at `[17,18)`),
/// leaving 0 parameters. This layer keeps its single name-rejection path for
/// every reserved word, so `return` is asserted with the same 1359 shape as
/// the rows above: one empty-named parameter `[11,17)`. That is a deliberate
/// choice, registered here and in `parameter_binding_name`'s docs, not a
/// claim that the reference agrees.
#[test]
fn parser_reports_reserved_words_in_parameter_name_position() {
    for (source, name_range) in [
        ("function f(return) {}", range(11, 17)),
        ("function f(true) {}", range(11, 15)),
        ("function f(const) {}", range(11, 16)),
        ("function f(void) {}", range(11, 15)),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        let signature = only_signature(&output.module.items[0]);
        assert_eq!(signature.parameters.len(), 1, "{source}");
        let parameter = &signature.parameters[0];
        assert_eq!(parameter.binding.name.as_deref(), None, "{source}");
        assert_eq!(parameter.binding.name_range, None, "{source}");
        assert_eq!(parameter.range, name_range, "{source}");
        assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
        assert_eq!(
            output.errors[0].kind,
            Some(SyntaxErrorKind::IdentifierExpected),
            "{source}"
        );
        assert_eq!(output.errors[0].range, name_range, "{source}");
        let word = &source[usize::from(name_range.start())..usize::from(name_range.end())];
        assert_eq!(
            output.errors[0].message,
            format!("Identifier expected. '{word}' is a reserved word that cannot be used here."),
            "{source}"
        );
    }
}

/// `interface` is a contextual keyword, not a declaration break.
///
/// `parameter_binding_name` is the scanner's `can_start_binding` table, which
/// deliberately omits contextual keywords (`interface`, `namespace`,
/// `module`, `let`, `type`, …), so a word that can be a binding name must not
/// be treated as a sibling-declaration start. The reference agrees — measured
/// with the committed `typescript_syntax_oracle.js` driver (DevEco 26.0.0.851,
/// ETS restricted parse) — and these rows are exactly `1` named parameter
/// with no diagnostic:
///
/// ```text
/// function f(interface) {}         Parameter `interface` [11,20), no diagnostic
/// function f(interface: number) {} Parameter `interface` [11,28), type [22,28)
/// function f(namespace) {}         Parameter `namespace` [11,20)
/// function f(module) {}            Parameter `module` [11,17)
/// ```
#[test]
fn parser_accepts_contextual_declaration_words_as_parameter_names() {
    for (source, name, name_range) in [
        ("function f(interface) {}", "interface", range(11, 20)),
        ("function f(namespace) {}", "namespace", range(11, 20)),
        ("function f(module) {}", "module", range(11, 17)),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_no_errors(&output);
        assert_eq!(output.module.items.len(), 1, "{source}");
        let signature = only_signature(&output.module.items[0]);
        assert_eq!(signature.parameters.len(), 1, "{source}");
        assert_eq!(
            signature.parameters[0].binding.name.as_deref(),
            Some(name),
            "{source}"
        );
        assert_eq!(signature.parameters[0].range, name_range, "{source}");
    }

    let source = "function f(interface: number) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 1);
    let parameter = &signature.parameters[0];
    assert_eq!(parameter.binding.name.as_deref(), Some("interface"));
    assert_eq!(parameter.binding.name_range, Some(range(11, 20)));
    assert_eq!(parameter.type_range, Some(range(22, 28)));
    assert_eq!(parameter.range, range(11, 28));
}

/// The interface relaxation's **reverse** boundary: a declaration body in the
/// parameter position is still not read as a declaration or as one clean
/// parameter. The reference reads `function f(interface I {}) {}` as three
/// junk parameters (`interface` `[11,20)`, `I` `[21,22)`, `{}` `[23,25)`) with
/// `1005 "',' expected."` on `I` and on `{` — not as an `interface I` sibling
/// — and this layer matches that shape. A real `class` declaration still ends
/// the list, keeps its TS 1390-name message, and is reclaimed as a sibling.
#[test]
fn parser_does_not_turn_a_declaration_body_into_a_parameter_or_a_declaration() {
    let source = "function f(interface I {}) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 3, "{:?}", output.errors);
    assert_eq!(
        signature.parameters[0].binding.name.as_deref(),
        Some("interface")
    );
    assert_eq!(signature.parameters[0].range, range(11, 20));
    assert_eq!(signature.parameters[1].binding.name.as_deref(), Some("I"));
    assert_eq!(signature.parameters[1].range, range(21, 22));
    assert_eq!(
        signature.parameters[2].binding.kind,
        BindingKind::ObjectPattern
    );
    assert_eq!(signature.parameters[2].range, range(23, 25));
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(21, 22));
    assert_eq!(output.errors[0].message, "',' expected.");
    assert_eq!(output.errors[1].range, range(23, 24));
    assert_eq!(output.errors[1].message, "',' expected.");
    assert!(
        !output
            .module
            .items
            .iter()
            .any(|item| item.kind == ItemKind::Interface),
        "the relaxed name must not forge an interface declaration"
    );

    let source = "function f(class B {}) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0]);
    assert!(signature.parameters.is_empty(), "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(11, 16));
    assert_eq!(
        output.errors[0].message,
        "'class' is not allowed as a parameter name."
    );
    let sibling = output
        .module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Class && item.name.as_deref() == Some("B"))
        .expect("the real class declaration stays a sibling");
    assert_eq!(sibling.range, range(11, 21));

    // `enum` is the remaining member of the five-shape reverse set (issue
    // Reference (same driver): zero parameters, the same TS 1390 text
    // on `[11,15)`, TS 1128 on the stray `}` `[23,24)`, and a sibling
    // `EnumDeclaration` `[11,23)`.
    let source = "function f(enum E { A }) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0]);
    assert!(signature.parameters.is_empty(), "{:?}", output.errors);
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(11, 15));
    assert_eq!(
        output.errors[0].message,
        "'enum' is not allowed as a parameter name."
    );
    assert_eq!(output.errors[1].range, range(23, 24));
    assert_eq!(
        output.errors[1].message,
        "Declaration or statement expected."
    );
    let sibling = output
        .module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Enum && item.name.as_deref() == Some("E"))
        .expect("the real enum declaration stays a sibling");
    assert_eq!(sibling.range, range(11, 23));
}

/// the reverse shapes `namespace`/`module` that 's word-table
/// relaxation also produced but left unasserted. Both words are contextual
/// keywords, so the parameter list keeps them as names and recovers the rest
/// of the declaration body as junk parameters — no `Namespace`/`Module` item
/// is forged. Measured with the committed
/// `typescript_syntax_oracle.js` driver (DevEco 26.0.0.851, ETS restricted
/// parse), verbatim:
///
/// ```text
/// function f(namespace N {}) {}
///   parameters: namespace [11,20), N [21,22), {} [23,25) ObjectBindingPattern
///   diagnostics: 1005 [21,22) "',' expected.", 1005 [23,24) "',' expected."
///   statements: FunctionDeclaration [0,29) only
/// function f(module M {}) {}
///   parameters: module [11,17), M [18,19), {} [20,22) ObjectBindingPattern
///   diagnostics: 1005 [18,19) "',' expected.", 1005 [20,21) "',' expected."
///   statements: FunctionDeclaration [0,26) only
/// ```
#[test]
fn parser_does_not_turn_contextual_declaration_bodies_into_declarations() {
    for (source, word, word_range, local, local_range, pattern_range) in [
        (
            "function f(namespace N {}) {}",
            "namespace",
            range(11, 20),
            "N",
            range(21, 22),
            range(23, 25),
        ),
        (
            "function f(module M {}) {}",
            "module",
            range(11, 17),
            "M",
            range(18, 19),
            range(20, 22),
        ),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(output.module.items.len(), 1, "{source}");
        let signature = only_signature(&output.module.items[0]);
        assert_eq!(
            signature.parameters.len(),
            3,
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(
            signature.parameters[0].binding.name.as_deref(),
            Some(word),
            "{source}"
        );
        assert_eq!(signature.parameters[0].range, word_range, "{source}");
        assert_eq!(
            signature.parameters[1].binding.name.as_deref(),
            Some(local),
            "{source}"
        );
        assert_eq!(signature.parameters[1].range, local_range, "{source}");
        assert_eq!(
            signature.parameters[2].binding.kind,
            BindingKind::ObjectPattern,
            "{source}"
        );
        assert_eq!(signature.parameters[2].range, pattern_range, "{source}");
        assert_eq!(output.errors.len(), 2, "{source}: {:?}", output.errors);
        assert_eq!(output.errors[0].range, local_range, "{source}");
        assert_eq!(
            output.errors[0].kind,
            Some(SyntaxErrorKind::LexCommaExpected),
            "{source}"
        );
        assert_eq!(output.errors[0].message, "',' expected.", "{source}");
        assert_eq!(
            output.errors[1].range.start(),
            pattern_range.start(),
            "{source}"
        );
        assert_eq!(output.errors[1].message, "',' expected.", "{source}");
        assert!(
            !output
                .module
                .items
                .iter()
                .any(|item| item.kind == ItemKind::Namespace),
            "{source}: the contextual word must not forge a namespace/module item"
        );
    }
}

/// the two extended malformed shapes beyond 's five. Both
/// remain junk recovery — neither forges a declaration nor a name — but the
/// reference skips `extends` in a heritage clause and keeps a zero-width
/// missing-name parameter where a type-start token cannot start a binding.
/// Measured with the committed driver (DevEco 26.0.0.851, ETS restricted
/// parse), verbatim:
///
/// ```text
/// function f(interface I extends J {}) {}
///   parameters: interface [11,20), I [21,22), J [31,32), {} [33,35)
///   diagnostics: 1005 [21,22), 1005 [23,30) (on `extends`), 1005 [33,34)
///   statements: FunctionDeclaration [0,39) only
/// function f(module "m" {}) {}
///   parameters: module [11,17), missing [17,17), {} [22,24) ObjectBindingPattern
///   diagnostics: 1005 [18,21) (on "m")
///   statements: FunctionDeclaration [0,28) only
/// ```
#[test]
fn parser_recovers_extended_parameter_position_bodies() {
    // `extends` is not a parameter head: it is consumed as junk (its missing
    // comma is reported) and the heritage name `J` is the next parameter.
    let source = "function f(interface I extends J {}) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 4, "{:?}", output.errors);
    assert_eq!(
        signature.parameters[0].binding.name.as_deref(),
        Some("interface")
    );
    assert_eq!(signature.parameters[0].range, range(11, 20));
    assert_eq!(signature.parameters[1].binding.name.as_deref(), Some("I"));
    assert_eq!(signature.parameters[1].range, range(21, 22));
    assert_eq!(signature.parameters[2].binding.name.as_deref(), Some("J"));
    assert_eq!(signature.parameters[2].range, range(31, 32));
    assert_eq!(
        signature.parameters[3].binding.kind,
        BindingKind::ObjectPattern
    );
    assert_eq!(signature.parameters[3].range, range(33, 35));
    assert_eq!(output.errors.len(), 3, "{:?}", output.errors);
    for (error, expected) in output
        .errors
        .iter()
        .zip([range(21, 22), range(23, 30), range(33, 34)])
    {
        assert_eq!(error.range, expected);
        assert_eq!(error.kind, Some(SyntaxErrorKind::LexCommaExpected));
        assert_eq!(error.message, "',' expected.");
    }
    assert!(
        !output
            .module
            .items
            .iter()
            .any(|item| item.kind == ItemKind::Interface),
        "the heritage body must not forge an interface declaration"
    );

    // A string module name is a type-start token here, not a module-name
    // test: it keeps the reference's zero-width missing-name parameter and is
    // then consumed without becoming part of the parameter.
    let source = "function f(module \"m\" {}) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 3, "{:?}", output.errors);
    assert_eq!(
        signature.parameters[0].binding.name.as_deref(),
        Some("module")
    );
    assert_eq!(signature.parameters[0].range, range(11, 17));
    assert_eq!(signature.parameters[1].binding.name.as_deref(), None);
    assert_eq!(
        signature.parameters[1].binding.kind,
        BindingKind::Identifier
    );
    assert_eq!(signature.parameters[1].range, range(17, 17));
    assert_eq!(
        signature.parameters[2].binding.kind,
        BindingKind::ObjectPattern
    );
    assert_eq!(signature.parameters[2].range, range(22, 24));
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(18, 21));
    assert_eq!(output.errors[0].message, "',' expected.");
    assert!(
        !output
            .module
            .items
            .iter()
            .any(|item| item.kind == ItemKind::Namespace),
        "the string module name must not forge a namespace/module item"
    );
}

/// The rule behind the `f(module "m" {})` row is the reference's type-start
/// recovery, not a module-name or string-literal test: any token that can
/// start a type but not a binding keeps a zero-width missing-name parameter in
/// that position. Measured with the same driver: `function f(a "m") {}` is
/// `a [11,12)` + `[12,12)` with `1005 [13,16)`, and `function f(a true) {}` is
/// `a [11,12)` + `[12,12)` with `1005 [13,17)`.
#[test]
fn parser_keeps_a_zero_width_parameter_for_type_start_parameter_junk() {
    for (source, junk_range, word_range) in [
        ("function f(a \"m\") {}", range(12, 12), range(13, 16)),
        ("function f(a true) {}", range(12, 12), range(13, 17)),
        ("function f(a `t`) {}", range(12, 12), range(13, 16)),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        let signature = only_signature(&output.module.items[0]);
        assert_eq!(
            signature.parameters.len(),
            2,
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(
            signature.parameters[0].binding.name.as_deref(),
            Some("a"),
            "{source}"
        );
        assert_eq!(signature.parameters[0].range, range(11, 12), "{source}");
        assert_eq!(
            signature.parameters[1].binding.name.as_deref(),
            None,
            "{source}"
        );
        assert_eq!(signature.parameters[1].range, junk_range, "{source}");
        assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
        assert_eq!(output.errors[0].range, word_range, "{source}");
        assert_eq!(output.errors[0].message, "',' expected.", "{source}");
    }
}

///  F1: a reserved word that can open a statement ends the
/// parameter list after a missing comma instead of being consumed in it.
///
/// This is the reference's `abortParsingListOrMoveToNextToken` decision: when
/// the token cannot continue the parameter list but the enclosing statement
/// list can read it, the token is left in place. [`State::starts_statement`]
/// is this layer's existing predicate for exactly that question; the recovery
/// does not name `return`, `super`, or any other word. The head-position
/// `f(return)` shape (one empty-named parameter, 's unified 1359 path) is a
/// different element position and is untouched.
///
/// Measured with the committed driver (DevEco 26.0.0.851, ETS restricted
/// parse), verbatim:
///
/// ```text
/// function f(a return) {}
///   FunctionDeclaration [0,12) with zero-width Block [12,12)
///   ReturnStatement [13,19) with a missing Identifier [19,19)
///   Block [21,23)
///   diagnostics: 1005 [13,19) ',' expected., 1109 [19,20) Expression expected.
/// ```
#[test]
fn parser_ends_the_parameter_list_at_return_after_a_missing_comma() {
    let source = "function f(a return) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 3, "{:?}", output.errors);
    assert_eq!(output.module.items[0].kind, ItemKind::Function);
    assert_eq!(output.module.items[0].range, range(0, 12));
    assert_eq!(output.module.items[0].body_range, Some(range(12, 12)));
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 1, "{:?}", output.errors);
    assert_eq!(signature.parameters[0].binding.name.as_deref(), Some("a"));
    assert_eq!(signature.parameters[0].range, range(11, 12));
    assert_eq!(output.module.items[1].range, range(13, 19));
    assert_eq!(output.module.items[2].kind, ItemKind::Block);
    assert_eq!(output.module.items[2].range, range(21, 23));

    // The reference emits a `ReturnStatement`, not an unclassified
    // expression statement; the outline's `ItemKind::Statement` cannot tell
    // them apart, so pin the CST node and its range as well.
    let nodes = node_ranges(&output.green);
    assert!(
        nodes.contains(&(SyntaxKind::ReturnStatement, range(13, 19))),
        "{nodes:?}"
    );
    assert!(
        nodes.contains(&(SyntaxKind::BlockStatement, range(21, 23))),
        "{nodes:?}"
    );

    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(13, 19));
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::LexCommaExpected)
    );
    assert_eq!(output.errors[0].message, "',' expected.");
    assert_eq!(output.errors[1].range, range(19, 20));
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::ExpressionExpected)
    );
    assert_eq!(output.errors[1].message, "Expression expected.");
}

///  F1, `super` row: the list ends at the same boundary and the
/// following statement keeps the reference's range.
///
/// Measured with the committed driver:
///
/// ```text
/// function f(a super) {}
///   FunctionDeclaration [0,12) with zero-width Block [12,12)
///   ExpressionStatement [13,18) (property access on `super`, missing name [18,18))
///   Block [20,22)
///   diagnostics: 1005 [13,18) ',' expected.,
///                1034 [18,19) 'super' must be followed by an argument list or member access.
/// ```
///
/// **Registered boundary:** the list end and every range above match, but this
/// layer's expression recovery reports the generic `1005 "';' expected."` at
/// `[18,19)` where the reference reports TS 1034. The F1 structural shape is
/// aligned; that one expression diagnostic stays with the pre-existing
/// statement recovery, not with parameter-list junk handling.
#[test]
fn parser_ends_the_parameter_list_at_super_after_a_missing_comma() {
    let source = "function f(a super) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 3, "{:?}", output.errors);
    assert_eq!(output.module.items[0].kind, ItemKind::Function);
    assert_eq!(output.module.items[0].range, range(0, 12));
    assert_eq!(output.module.items[0].body_range, Some(range(12, 12)));
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 1, "{:?}", output.errors);
    assert_eq!(signature.parameters[0].binding.name.as_deref(), Some("a"));
    assert_eq!(output.module.items[1].range, range(13, 18));
    assert_eq!(output.module.items[2].kind, ItemKind::Block);
    assert_eq!(output.module.items[2].range, range(20, 22));
    let nodes = node_ranges(&output.green);
    assert!(
        nodes.contains(&(SyntaxKind::ExpressionStatement, range(13, 18))),
        "{nodes:?}"
    );
    assert!(
        nodes.contains(&(SyntaxKind::BlockStatement, range(20, 22))),
        "{nodes:?}"
    );

    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(13, 18));
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::LexCommaExpected)
    );
    assert_eq!(output.errors[0].message, "',' expected.");
    // Registered boundary (see the doc comment): range matches the
    // reference's 1034, code/message are this layer's existing 1005.
    assert_eq!(output.errors[1].range, range(18, 19));
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::LexTokenExpected)
    );
    assert_eq!(output.errors[1].message, "';' expected.");
}

///  F2, negative literal row — a registered difference, not an
/// alignment.
///
/// The reference's `isStartOfType(inStartOfParameter = true)` rejects the
/// unary minus, so `-` ends the parameter list there: `f(a -1) {}` is a
/// `FunctionDeclaration [0,12)` with a zero-width `Block [12,12)`, an
/// `ExpressionStatement [13,15)` (`PrefixUnaryExpression`), and `Block
/// [17,19)`, with `1005 [13,14)` and `1005 [15,16)`.
///
/// This layer keeps `Minus` out of `at_parameter_type_junk` (adding it would
/// forge a zero-width parameter), but 's list-abort path is the reserved
/// *word* path only. A punctuation token therefore keeps the pre-existing
/// in-list recovery: `-` is consumed, `1` becomes an empty-named parameter,
/// and the function still owns the body. That is exactly the shape pinned
/// below; the reference's statement-level recovery remains a registered
/// boundary, not an accidental one.
#[test]
fn parser_registers_the_negative_literal_boundary() {
    for (source, parameter, word) in [
        ("function f(a -1) {}", range(14, 15), "1"),
        ("function f(a - 1) {}", range(15, 16), "1"),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(
            output.module.items.len(),
            1,
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(output.module.items[0].kind, ItemKind::Function, "{source}");
        assert_eq!(
            output.module.items[0].range,
            range(0, source.len()),
            "{source}"
        );
        let signature = only_signature(&output.module.items[0]);
        assert_eq!(
            signature.parameters.len(),
            2,
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(
            signature.parameters[0].binding.name.as_deref(),
            Some("a"),
            "{source}"
        );
        assert_eq!(signature.parameters[0].range, range(11, 12), "{source}");
        assert_eq!(
            signature.parameters[1].binding.name.as_deref(),
            None,
            "{source}"
        );
        assert_eq!(signature.parameters[1].range, parameter, "{source}");
        assert_eq!(output.errors.len(), 2, "{source}: {:?}", output.errors);
        assert_eq!(output.errors[0].range, range(13, 14), "{source}");
        assert_eq!(
            output.errors[0].kind,
            Some(SyntaxErrorKind::LexCommaExpected),
            "{source}"
        );
        assert_eq!(output.errors[0].message, "',' expected.", "{source}");
        assert_eq!(output.errors[1].range, parameter, "{source}");
        assert_eq!(
            output.errors[1].kind,
            Some(SyntaxErrorKind::UnexpectedToken),
            "{source}"
        );
        assert_eq!(
            output.errors[1].message, "expected parameter name",
            "{source}: the word {word:?}"
        );
        assert_eq!(
            &source[usize::from(parameter.start())..usize::from(parameter.end())],
            word,
            "{source}"
        );
    }
}

///  F2, interpolated-template row — the one registered residue.
///
/// `at_parameter_type_junk` admits `TemplateHead` because it can start a type,
/// and the shared literal-start predicate is the same one `parse_type_atom`
/// reads. The reference then continues that head as a *template literal type*
/// across its spans; this layer's junk step consumes only the head token.
///
/// Measured with the committed driver:
///
/// ```text
/// function f(a `x${y}`) {}
///   FunctionDeclaration [0,24) with four parameters:
///     a [11,12), missing [12,12), y [17,18), missing [19,19)
///   diagnostics: 1005 [13,17), 1005 [18,19), 1160 [24,24),
///                1003 [19,24), 1005 [24,24)
/// ```
///
/// This layer keeps the first zero-width recovery `[12,12)` and the
/// `TemplateHead`'s `1005 [13,17)`, but consumes only the head, so the span
/// text `y` becomes an ordinary parameter `[17,18)` and the reference's
/// second zero-width `[19,19)` plus its template diagnostics are not
/// reproduced (three parameters, two `1005`s, one `Function`). The alternative
/// would be a template-specific branch running the type atom's span loop from
/// the parameter-list junk step, which forbids; this boundary is
/// recorded here instead.
#[test]
fn parser_registers_the_interpolated_template_parameter_boundary() {
    let source = "function f(a `x${y}`) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 1, "{:?}", output.errors);
    assert_eq!(output.module.items[0].kind, ItemKind::Function);
    assert_eq!(output.module.items[0].range, range(0, 24));
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 3, "{:?}", output.errors);
    assert_eq!(signature.parameters[0].binding.name.as_deref(), Some("a"));
    assert_eq!(signature.parameters[0].range, range(11, 12));
    assert_eq!(signature.parameters[1].binding.name.as_deref(), None);
    assert_eq!(signature.parameters[1].range, range(12, 12));
    assert_eq!(signature.parameters[2].binding.name.as_deref(), Some("y"));
    assert_eq!(signature.parameters[2].range, range(17, 18));

    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(13, 17));
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::LexCommaExpected)
    );
    assert_eq!(output.errors[0].message, "',' expected.");
    assert_eq!(output.errors[1].range, range(18, 20));
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::LexCommaExpected)
    );
    assert_eq!(output.errors[1].message, "',' expected.");
}

/// The legal missing-comma rows that the end-list rule must not swallow: a
/// name and a modifier word still re-enter the list as the next parameter.
/// This is the red line the F1 change is measured against.
#[test]
fn parser_keeps_legal_missing_comma_parameters_after_the_list_end_change() {
    let source = "function f(a b) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 1, "{:?}", output.errors);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 2, "{:?}", output.errors);
    assert_eq!(signature.parameters[0].binding.name.as_deref(), Some("a"));
    assert_eq!(signature.parameters[0].range, range(11, 12));
    assert_eq!(signature.parameters[1].binding.name.as_deref(), Some("b"));
    assert_eq!(signature.parameters[1].range, range(13, 14));
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(13, 14));
    assert_eq!(output.errors[0].message, "',' expected.");

    let source = "function f(a public b) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 1, "{:?}", output.errors);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 2, "{:?}", output.errors);
    assert_eq!(signature.parameters[0].binding.name.as_deref(), Some("a"));
    assert_eq!(signature.parameters[1].binding.name.as_deref(), Some("b"));
    assert_eq!(signature.parameters[1].range, range(13, 21));
    assert_eq!(
        signature.parameters[1].visibility,
        Some(ParameterVisibility::Public)
    );
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(13, 19));
    assert_eq!(output.errors[0].message, "',' expected.");
}

///  ①, the `f(a var)` row: a parameter list that ends unclosed at a
/// strong declaration word still gives this declaration the reference's
/// **missing body**.
///
/// Measured with the committed driver (DevEco 26.0.0.851, ETS restricted
/// parse), verbatim:
///
/// ```text
/// function f(a var) {}
///   FunctionDeclaration [0,12) with Block [12,12)
///   FirstStatement [13,20) (VariableDeclarationList)
///   diagnostics: 1005 [13,16) ',' expected., 1134 [16,17) Variable
///                declaration expected.
/// function f(a class) {}
///   FunctionDeclaration [0,12) with Block [12,12)
///   ClassDeclaration [13,18), Block [20,22)
///   diagnostics: 1005 [13,18) ',' expected., 1005 [18,19) '{' expected.
/// function f(a struct) {} / f(a enum) {} / f(a function) {}
///   the same zero-width Block [12,12) on the FunctionDeclaration.
/// ```
///
/// The list end and every parameter/diagnostic row above already matched
/// before; only the missing body was absent. The projection lives on the
/// shared early-return path in `parse_function`, so it follows
/// [`State::has_line_break_before_current`] (a line break is the ASI boundary:
/// the reference leaves `function f(a\nvar x = 1;` bodyless) instead of a word
/// list.
///
/// **Registered green-tree boundary:** `body_range` is
/// `[12,12)` like the reference's `Block`, but the zero-width green
/// `BlockStatement` sits after the separating trivia (`[13,13)`), and the same
/// byte moves the green **`FunctionDeclaration`** itself from the reference's
/// `[0,12)` to `[0,13)`. That one-byte attribution is the difference already
/// registered for `function f(a return) {}`; it is not a
/// second deviation, and features read the item range, so the delta does not
/// reach them.
///
/// `import`/`export` are the frozen list-end deviations: the reference
/// keeps reading parameters and attaches the real `{}` body there, while this
/// layer ends the list at the word and projects the same missing body at the
/// abort point. Their extra diagnostics and the class/struct tail are pinned
/// row by row in
/// [`parser_registers_the_class_struct_and_import_export_early_exit_residuals`].
#[test]
fn parser_projects_the_missing_body_when_a_strong_declaration_ends_the_list() {
    let source = "function f(a var) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 2, "{:?}", output.errors);
    let function = &output.module.items[0];
    assert_eq!(function.kind, ItemKind::Function);
    assert_eq!(function.range, range(0, 12));
    assert_eq!(function.body_range, Some(range(12, 12)));
    let signature = only_signature(function);
    assert_eq!(signature.parameters.len(), 1, "{:?}", output.errors);
    assert_eq!(signature.parameters[0].binding.name.as_deref(), Some("a"));
    assert_eq!(signature.parameters[0].range, range(11, 12));
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(13, 16));
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::LexCommaExpected)
    );
    assert_eq!(output.errors[0].message, "',' expected.");
    assert_eq!(output.errors[1].range, range(16, 17));
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::VariableDeclarationExpected)
    );
    assert_eq!(output.errors[1].message, "Variable declaration expected.");
    let nodes = node_ranges(&output.green);
    assert!(
        nodes.contains(&(SyntaxKind::BlockStatement, range(13, 13))),
        "zero-width missing body after the trivia: {nodes:?}"
    );
    assert!(
        !nodes.contains(&(SyntaxKind::BlockStatement, range(12, 12))),
        "the green node carries the  F2 trivia offset, not the reference offset: {nodes:?}"
    );
    assert!(
        nodes.contains(&(SyntaxKind::FunctionDeclaration, range(0, 13))),
        "the green function node owns the trivia before the word: {nodes:?}"
    );
    assert!(
        !nodes.contains(&(SyntaxKind::FunctionDeclaration, range(0, 12))),
        "the reference's [0,12) is not the green node's range: {nodes:?}"
    );

    // The same missing body for every other declaration word this shared path
    // accepts; the reference reports it for class/struct/enum/function too.
    for source in [
        "function f(a class) {}",
        "function f(a struct) {}",
        "function f(a enum) {}",
        "function f(a function) {}",
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(output.module.items[0].kind, ItemKind::Function, "{source}");
        assert_eq!(
            output.module.items[0].body_range,
            Some(range(12, 12)),
            "{source}: {:?}",
            output.errors
        );
        assert!(
            node_ranges(&output.green).contains(&(SyntaxKind::BlockStatement, range(13, 13))),
            "{source}: missing zero-width body"
        );
    }

    // A line break before the word is the ASI boundary; the reference leaves
    // the declaration bodyless there, so the projection must not fire.
    let source = "function f(a\nvar x = 1;";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items[0].kind, ItemKind::Function);
    assert_eq!(
        output.module.items[0].body_range, None,
        "{:?}",
        output.errors
    );
    assert!(
        !node_ranges(&output.green)
            .iter()
            .any(|(kind, _)| *kind == SyntaxKind::BlockStatement),
        "no missing body across an ASI boundary"
    );

    // Frozen list ends: the word still ends the list (one parameter) and
    // the missing body is projected at the abort point, not the reference's
    // real `{}` body. This is a registration, not a reference alignment.
    for source in ["function f(a import)", "function f(a export)"] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(
            output.module.items[0].body_range,
            Some(range(12, 12)),
            "{source}"
        );
        let signature = only_signature(&output.module.items[0]);
        assert_eq!(signature.parameters.len(), 1, "{source}");
        assert_eq!(signature.parameters[0].range, range(11, 12), "{source}");
    }

    // 's reverse shapes keep *continuing* the list (no early return): the
    // contextual declaration words stay parameters and the real body is
    // attached, so the zero-width projection did not swallow them.
    for (source, parameters, body) in [
        ("function f(a interface I {}) {}", 4, range(29, 31)),
        ("function f(a namespace N {}) {}", 4, range(29, 31)),
        ("function f(a module M {}) {}", 4, range(26, 28)),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        let signature = only_signature(&output.module.items[0]);
        assert_eq!(
            signature.parameters.len(),
            parameters,
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(
            output.module.items[0].body_range,
            Some(body),
            "{source}: the real body, not the missing-body projection"
        );
    }
}

/// the named body declaration's header scan stops at the
/// **enclosing `)`**, so `class`/`struct`/`enum`/`interface`/`namespace`/
/// `module` end at their last header token, the missing body is reported on
/// the `)`, and the following `{…}` is a sibling `Block` — not this
/// declaration's body.
///
/// Reference rows, measured with the committed driver (DevEco 26.0.0.851, ETS
/// restricted parse), verbatim:
///
/// | source | reference |
/// | --- | --- |
/// | `function f(a class) {}` | `ClassDeclaration [13,18)`; `1005 [13,18) ',' expected.`, `1005 [18,19) "'{' expected."`; sibling `Block [20,22)` |
/// | `function f(a struct) {}` | `StructDeclaration [13,19)`; `1005 [13,19) ',' expected.`, `1005 [19,20) "'{' expected."`; sibling `Block [21,23)` |
/// | `class A ) {}` | `ClassDeclaration [0,7)`; `1005 [8,9) "'{' expected."`; sibling `Block [10,12)` |
/// | `struct S ) {}` | `StructDeclaration [0,8)`; `1005 [9,10)`; sibling `Block [11,13)` |
/// | `enum E ) {}` | `EnumDeclaration [0,6)`; `1005 [7,8)`; sibling `Block [9,11)` |
/// | `interface I ) {}` | `InterfaceDeclaration [0,11)`; `1005 [12,13)`; sibling `Block [14,16)` |
/// | `namespace N ) {}` | `ModuleDeclaration [0,11)`; `1005 [12,13)`; sibling `Block [14,16)` |
/// | `module M ) {}` | `ModuleDeclaration [0,8)`; `1005 [9,10)`; sibling `Block [11,13)` |
///
/// The `)` is not consumed by the declaration: it stays for the statement
/// list's junk arm, which skips a token that already carries a report at its
/// own range, so the reference's `1005` does not stack a duplicate `1128` on
/// the same byte (probe `class A ) ) {}` → `1005 [8,9)` + `1128 [10,11)`).
/// The green tree carries an `Error` node on the `)` — this layer's
/// representation of a token no production owns, where the reference's AST
/// covers no token either. The ` F2`/` ③` one-byte trivia
/// attribution on the enclosing `FunctionDeclaration`/`BlockStatement` is the
/// already-registered green boundary, not a deviation of this recovery.
///
/// Two shapes share the arm without a word table: the `enum`/`interface`/
/// `namespace`/`module` body recoveries use the same scan (the reference ends
/// all of them at the `)` too), and a missing-name declaration keeps its
/// same-position suppression (`enum )` reports only the name diagnostic).
#[test]
fn parser_aligns_the_named_body_recovery_at_the_enclosing_paren() {
    let rows = [
        (
            "function f(a class) {}",
            ItemKind::Class,
            range(13, 18),
            range(18, 19),
            range(20, 22),
            range(13, 22),
            Some(range(13, 18)),
        ),
        (
            "function f(a struct) {}",
            ItemKind::Struct,
            range(13, 19),
            range(19, 20),
            range(21, 23),
            range(13, 23),
            Some(range(13, 19)),
        ),
        (
            "class A ) {}",
            ItemKind::Class,
            range(0, 7),
            range(8, 9),
            range(10, 12),
            range(0, 12),
            None,
        ),
        (
            "struct S ) {}",
            ItemKind::Struct,
            range(0, 8),
            range(9, 10),
            range(11, 13),
            range(0, 13),
            None,
        ),
        (
            "enum E ) {}",
            ItemKind::Enum,
            range(0, 6),
            range(7, 8),
            range(9, 11),
            range(0, 11),
            None,
        ),
        (
            "interface I ) {}",
            ItemKind::Interface,
            range(0, 11),
            range(12, 13),
            range(14, 16),
            range(0, 16),
            None,
        ),
        (
            "namespace N ) {}",
            ItemKind::Namespace,
            range(0, 11),
            range(12, 13),
            range(14, 16),
            range(0, 16),
            None,
        ),
        (
            "module M ) {}",
            ItemKind::Namespace,
            range(0, 8),
            range(9, 10),
            range(11, 13),
            range(0, 13),
            None,
        ),
    ];
    for (source, kind, declaration, paren, block, swallowed, leading) in rows {
        let output = parse(source);
        assert_eq!(output.green.text(), source, "lossless: {source}");

        let declaration_item = output
            .module
            .items
            .iter()
            .find(|item| item.kind == kind)
            .unwrap_or_else(|| panic!("{source}: declaration item {:?}", output.module.items));
        assert_eq!(
            declaration_item.range, declaration,
            "{source}: the reference's declaration range: {:?}",
            output.module.items
        );
        assert_eq!(
            declaration_item.body_range, None,
            "{source}: the `{{}}` is not this declaration's body"
        );

        let block_item = output
            .module
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Block)
            .unwrap_or_else(|| panic!("{source}: sibling block {:?}", output.module.items));
        assert_eq!(block_item.range, block, "{source}");
        assert_eq!(
            block_item.body_range,
            Some(block),
            "{source}: the block is a real sibling body"
        );

        let mut expected = Vec::new();
        if let Some(keyword) = leading {
            expected.push((SyntaxErrorKind::LexCommaExpected, keyword, "',' expected."));
        }
        expected.push((SyntaxErrorKind::LexTokenExpected, paren, "'{' expected."));
        assert_eq!(
            output.errors.len(),
            expected.len(),
            "{source}: {:?}",
            output.errors
        );
        for (error, (kind, range, message)) in output.errors.iter().zip(expected) {
            assert_eq!(error.kind, Some(kind), "{source}: {error:?}");
            assert_eq!(error.range, range, "{source}: {error:?}");
            assert_eq!(error.message, message, "{source}: {error:?}");
        }

        let declaration_node = match kind {
            ItemKind::Class => SyntaxKind::ClassDeclaration,
            ItemKind::Struct => SyntaxKind::StructDeclaration,
            ItemKind::Enum => SyntaxKind::EnumDeclaration,
            ItemKind::Interface => SyntaxKind::InterfaceDeclaration,
            ItemKind::Namespace => SyntaxKind::NamespaceDeclaration,
            other => panic!("{source}: unexpected item kind {other:?}"),
        };
        let nodes = node_ranges(&output.green);
        assert!(
            nodes.contains(&(declaration_node, declaration)),
            "{source}: the green declaration ends at the last header token: {nodes:?}"
        );
        assert!(
            !nodes.contains(&(declaration_node, swallowed)),
            "{source}: the `{{}}` must not be inside the declaration: {nodes:?}"
        );
        assert!(
            nodes.contains(&(SyntaxKind::BlockStatement, block)),
            "{source}: the block is a sibling: {nodes:?}"
        );
        assert!(
            nodes.contains(&(SyntaxKind::Error, paren)),
            "{source}: the `)` carries no production: {nodes:?}"
        );
    }

    // The same-position rule is per token: the second `)` of `class A ) ) {}`
    // has no report of its own, so the junk arm reports it (the reference's
    // `1005 [8,9)` + `1128 [10,11)` and its sibling `Block [12,14)`).
    let source = "class A ) ) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 2, "{:?}", output.errors);
    assert_eq!(output.module.items[0].range, range(0, 7));
    assert_eq!(output.module.items[0].body_range, None);
    assert_eq!(output.module.items[1].kind, ItemKind::Block);
    assert_eq!(output.module.items[1].range, range(12, 14));
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::LexTokenExpected)
    );
    assert_eq!(output.errors[0].range, range(8, 9));
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::DeclarationExpected)
    );
    assert_eq!(output.errors[1].range, range(10, 11));
}

///  paired-`)` boundary: the `)` stop is consulted only at
/// `(`/`[` depth zero, so a **paired** `)` stays header syntax — a heritage
/// call, a parenthesised heritage expression, and a function type inside a
/// type-parameter list. The reference (committed driver, DevEco 26.0.0.851,
/// ETS restricted parse) parses every row with **zero diagnostics** and its
/// full body; the body's members are part of this declaration, not siblings:
///
/// | source | reference |
/// | --- | --- |
/// | `class A extends mixin(Base) {}` | `ClassDeclaration [0,30)` |
/// | `class A extends mixin(Base) { m() { return 1; } }` | `ClassDeclaration [0,49)`; `Method [30,47)` |
/// | `class A<T extends (x: number) => void> { x!: T }` | `ClassDeclaration [0,48)` |
/// | `class A implements I<(x: number) => void> { m() {} }` | `ClassDeclaration [0,52)` |
/// | `interface I<T extends (x: number) => void> { value: T }` | `InterfaceDeclaration [0,55)` |
/// | `class A<T = (x: number) => void> { value!: T }` | `ClassDeclaration [0,46)` |
/// | `class A extends B<() => void> { m() {} }` | `ClassDeclaration [0,40)` |
/// | `class A extends (Base) { m() {} }` | `ClassDeclaration [0,33)` |
/// | `function f() { class A extends mixin(Base) { m() {} } }` | `Function [0,55)`; `ClassDeclaration [15,53)` |
///
/// A scan that stops on *any* `)` reads the paired closer as the enclosing
/// construct's: it reports a phantom `1005 "'{' expected."`, ends the
/// declaration before `{`, and turns the body (members included) into a
/// sibling `Block`. This test is the red line for that mutation.
#[test]
fn parser_keeps_paired_parens_inside_the_declaration_header() {
    for (source, kind, declaration, body, members) in [
        (
            "class A extends mixin(Base) {}",
            ItemKind::Class,
            range(0, 30),
            range(28, 30),
            &[][..],
        ),
        (
            "class A extends mixin(Base) { m() { return 1; } }",
            ItemKind::Class,
            range(0, 49),
            range(28, 49),
            &[(ItemKind::Function, range(30, 47))][..],
        ),
        (
            "class A<T extends (x: number) => void> { x!: T }",
            ItemKind::Class,
            range(0, 48),
            range(39, 48),
            &[(ItemKind::Field, range(41, 46))][..],
        ),
        (
            "class A implements I<(x: number) => void> { m() {} }",
            ItemKind::Class,
            range(0, 52),
            range(42, 52),
            &[(ItemKind::Function, range(44, 50))][..],
        ),
        (
            "interface I<T extends (x: number) => void> { value: T }",
            ItemKind::Interface,
            range(0, 55),
            range(43, 55),
            &[(ItemKind::Field, range(45, 53))][..],
        ),
        (
            "class A<T = (x: number) => void> { value!: T }",
            ItemKind::Class,
            range(0, 46),
            range(33, 46),
            &[(ItemKind::Field, range(35, 44))][..],
        ),
        (
            "class A extends B<() => void> { m() {} }",
            ItemKind::Class,
            range(0, 40),
            range(30, 40),
            &[(ItemKind::Function, range(32, 38))][..],
        ),
        (
            "class A extends (Base) { m() {} }",
            ItemKind::Class,
            range(0, 33),
            range(23, 33),
            &[(ItemKind::Function, range(25, 31))][..],
        ),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source, "lossless: {source}");
        assert_eq!(
            output.errors,
            Vec::new(),
            "{source}: the reference is zero-diagnostic: {:?}",
            output.errors
        );
        assert_eq!(
            output.module.items.len(),
            1,
            "{source}: one declaration, no sibling block: {:?}",
            output.module.items
        );
        let declaration_item = &output.module.items[0];
        assert_eq!(declaration_item.kind, kind, "{source}");
        assert_eq!(declaration_item.range, declaration, "{source}");
        assert_eq!(
            declaration_item.body_range,
            Some(body),
            "{source}: the full body, not a sibling block"
        );
        assert_eq!(declaration_item.members.len(), members.len(), "{source}");
        for (member, (member_kind, member_range)) in declaration_item.members.iter().zip(members) {
            assert_eq!(member.kind, *member_kind, "{source}");
            assert_eq!(member.range, *member_range, "{source}");
        }
        let nodes = node_ranges(&output.green);
        let declaration_node = if kind == ItemKind::Class {
            SyntaxKind::ClassDeclaration
        } else {
            SyntaxKind::InterfaceDeclaration
        };
        assert!(
            nodes.contains(&(declaration_node, declaration)),
            "{source}: {nodes:?}"
        );
        for (member_kind, member_range) in members {
            let node_kind = match member_kind {
                ItemKind::Function => SyntaxKind::FunctionDeclaration,
                ItemKind::Field => SyntaxKind::FieldDeclaration,
                other => panic!("{source}: unexpected member kind {other:?}"),
            };
            assert!(
                nodes.contains(&(node_kind, *member_range)),
                "{source}: the member is inside the body: {nodes:?}"
            );
        }
    }

    // Nested: the same paired `)` inside a function body's class declaration.
    let source = "function f() { class A extends mixin(Base) { m() {} } }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.errors, Vec::new(), "{:?}", output.errors);
    assert_eq!(output.module.items.len(), 1, "{:?}", output.module.items);
    let function = &output.module.items[0];
    assert_eq!(function.kind, ItemKind::Function);
    assert_eq!(function.range, range(0, 55));
    assert_eq!(function.body_range, Some(range(13, 55)));
    assert_eq!(function.members.len(), 1, "{:?}", function.members);
    let class = &function.members[0];
    assert_eq!(class.kind, ItemKind::Class);
    assert_eq!(class.range, range(15, 53));
    assert_eq!(class.body_range, Some(range(43, 53)));
    assert_eq!(class.members.len(), 1, "{:?}", class.members);
    assert_eq!(class.members[0].kind, ItemKind::Function);
    assert_eq!(class.members[0].range, range(45, 51));
    let nodes = node_ranges(&output.green);
    assert!(
        nodes.contains(&(SyntaxKind::ClassDeclaration, range(15, 53))),
        "{nodes:?}"
    );
    assert!(
        nodes.contains(&(SyntaxKind::FunctionDeclaration, range(45, 51))),
        "{nodes:?}"
    );
}

/// the `var` row of the same family: the reference ends a
/// **zero-declarator** variable list at a line break (its list element test
/// runs before the terminator's `canParseSemicolon` arm), so the leftover `)`
/// is the statement list's `1128` and the `{}` is a sibling `Block`, not an
/// object binding pattern inside a fabricated declarator.
///
/// Reference, committed driver (DevEco 26.0.0.851, ETS restricted parse):
///
/// ```text
/// function f(a var\n) {}
///   FunctionDeclaration [0,12) with Block [12,12)
///   FirstStatement [13,16) "var" (VariableDeclarationList)
///   Block [19,21)
///   diagnostics: 1005 [13,16) ',' expected., 1128 [17,18) Declaration or statement expected.
/// var\n)      FirstStatement [0,3); 1128 [4,5)
/// var\n+ 1;   FirstStatement [0,3); ExpressionStatement [4,8)
/// var )       FirstStatement [0,5) "var )"; 1134 [4,5)  (same line: no ASI)
/// var\nx = 1; FirstStatement [0,10) (the line break does not end a valid declarator)
/// ```
#[test]
fn parser_aligns_the_zero_declarator_variable_list_across_a_line_break() {
    let source = "function f(a var\n) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 3, "{:?}", output.errors);
    assert_eq!(output.module.items[0].kind, ItemKind::Function);
    assert_eq!(output.module.items[0].body_range, Some(range(12, 12)));
    let variable = &output.module.items[1];
    assert_eq!(variable.kind, ItemKind::Var);
    assert_eq!(
        variable.range,
        range(13, 16),
        "the declaration ends at `var`: {:?}",
        output.module.items
    );
    assert_eq!(variable.body_range, None);
    assert!(
        variable.members.is_empty(),
        "no fabricated declarator: {:?}",
        variable.members
    );
    let block = &output.module.items[2];
    assert_eq!(block.kind, ItemKind::Block);
    assert_eq!(block.range, range(19, 21));
    assert_eq!(block.body_range, Some(range(19, 21)));
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::LexCommaExpected)
    );
    assert_eq!(output.errors[0].range, range(13, 16));
    assert_eq!(output.errors[0].message, "',' expected.");
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::DeclarationExpected),
        "the reference's 1128 on the `)`, not this layer's old 1134: {:?}",
        output.errors
    );
    assert_eq!(output.errors[1].range, range(17, 18));
    assert_eq!(
        output.errors[1].message,
        "Declaration or statement expected."
    );
    let nodes = node_ranges(&output.green);
    assert!(
        nodes.contains(&(SyntaxKind::VariableDeclaration, range(13, 16))),
        "{nodes:?}"
    );
    assert!(
        nodes.contains(&(SyntaxKind::BlockStatement, range(19, 21))),
        "{nodes:?}"
    );
    assert!(
        !nodes
            .iter()
            .any(|(kind, _)| *kind == SyntaxKind::ObjectBindingPattern),
        "the `{{}}` is not a binding pattern here: {nodes:?}"
    );
    assert_eq!(
        count_nodes(&output.green, SyntaxKind::BlockStatement),
        2,
        "the missing body and the sibling block: {nodes:?}"
    );

    // The same rule on its own, and the two boundaries that must not move.
    let source = "var\n)";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 1, "{:?}", output.errors);
    assert_eq!(output.module.items[0].kind, ItemKind::Var);
    assert_eq!(output.module.items[0].range, range(0, 3));
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::DeclarationExpected)
    );
    assert_eq!(output.errors[0].range, range(4, 5));

    let source = "var\n+ 1;";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 2, "{:?}", output.errors);
    assert_eq!(output.module.items[0].range, range(0, 3));
    assert_eq!(output.module.items[1].range, range(4, 8));
    assert_no_errors(&output);

    // A same-line junk token keeps the continue-the-list 1134 recovery ...
    let source = "var )";
    let output = parse(source);
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::VariableDeclarationExpected)
    );
    assert_eq!(output.errors[0].range, range(4, 5));

    // ... and a line break before a token that *can* start a binding keeps the
    // declarator (the ASI arm is for the zero-declarator list only).
    for (source, declaration) in [("var\nx = 1;", range(0, 10)), ("var\n{}", range(0, 6))] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(
            output.module.items.len(),
            1,
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(output.module.items[0].kind, ItemKind::Var, "{source}");
        assert_eq!(output.module.items[0].range, declaration, "{source}");
        assert_eq!(output.module.items[0].members.len(), 1, "{source}");
    }
}

/// a **reserved word** after a line break ends a zero-declarator
/// variable list. The reference's `isListElement` is the scanner's
/// `isIdentifier()`, and the scanner gives every reserved word its own keyword
/// token; this layer spells every word `Ident`, so the old `!at_name()` arm
/// treated `function`/`class`/`enum` as declarator names and kept reading.
///
/// Reference rows (committed driver, ETS restricted parse; the driver reports
/// **no** parse diagnostic for the reserved-word rows, so the issue text's
/// `1128` row is not reproducible on DevEco 26.0.0.851):
///
/// ```text
/// var\nfunction f() {}  FirstStatement [0,3); FunctionDeclaration [4,19)
/// var\nclass A {}       FirstStatement [0,3); ClassDeclaration [4,14)
/// var\nenum E { A }     FirstStatement [0,3); EnumDeclaration [4,16)
/// var\nconst y = 2;     FirstStatement [0,3); FirstStatement [4,16)
/// var\nvar y = 2;       FirstStatement [0,3); FirstStatement [4,14)
/// var\nimport x from 'y'; FirstStatement [0,3); ImportDeclaration [4,22)
/// var\nexport const x = 1; FirstStatement [0,3); FirstStatement [4,23)
/// var\ntrue;            FirstStatement [0,3); ExpressionStatement [4,9)
/// var\nif (x) {}         FirstStatement [0,3); IfStatement [4,13)
/// var\nreturn 1;         FirstStatement [0,3); ReturnStatement [4,13)
/// ```
///
/// The issue's own wording is preserved as the assertion: the following
/// declaration is an **independent** item and CST node with its own range, not
/// a fabricated declarator of the `var`.
#[test]
fn parser_ends_the_zero_declarator_variable_list_at_a_reserved_word() {
    for (source, following_kind, following_range, following_name) in [
        (
            "var\nfunction f() {}",
            ItemKind::Function,
            range(4, 19),
            Some("f"),
        ),
        ("var\nclass A {}", ItemKind::Class, range(4, 14), Some("A")),
        ("var\nenum E { A }", ItemKind::Enum, range(4, 16), Some("E")),
        (
            "var\nconst y = 2;",
            ItemKind::Const,
            range(4, 16),
            Some("y"),
        ),
        ("var\nvar y = 2;", ItemKind::Var, range(4, 14), Some("y")),
        (
            "var\nimport x from 'y';",
            ItemKind::Import,
            range(4, 22),
            Some("x"),
        ),
        (
            "var\nexport const x = 1;",
            ItemKind::Const,
            range(4, 23),
            Some("x"),
        ),
        ("var\ntrue;", ItemKind::Statement, range(4, 9), None),
        ("var\nif (x) {}", ItemKind::Statement, range(4, 13), None),
        ("var\nreturn 1;", ItemKind::Statement, range(4, 13), None),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(
            output.errors,
            Vec::new(),
            "{source}: the reference reports no parse diagnostic: {:?}",
            output.errors
        );
        assert_eq!(
            output.module.items.len(),
            2,
            "{source}: the declaration and an independent statement: {:?}",
            output.module.items
        );
        let declaration = &output.module.items[0];
        assert_eq!(declaration.kind, ItemKind::Var, "{source}");
        assert_eq!(
            declaration.range,
            range(0, 3),
            "{source}: the zero-declarator declaration ends at `var`: {:?}",
            declaration
        );
        assert_eq!(declaration.name, None, "{source}");
        assert!(
            declaration.members.is_empty(),
            "{source}: no fabricated declarator: {:?}",
            declaration.members
        );
        let following = &output.module.items[1];
        assert_eq!(
            following.kind, following_kind,
            "{source}: {:?}",
            output.module.items
        );
        assert_eq!(following.range, following_range, "{source}");
        assert_eq!(
            following.name.as_deref(),
            following_name,
            "{source}: {:?}",
            following
        );
    }

    // The sibling declaration is a real CST node, not only an item outline:
    // the reference keeps `FunctionDeclaration`/`ClassDeclaration`/
    // `EnumDeclaration` with the same range.
    for (source, node_kind, node_range) in [
        (
            "var\nfunction f() {}",
            SyntaxKind::FunctionDeclaration,
            range(4, 19),
        ),
        (
            "var\nclass A {}",
            SyntaxKind::ClassDeclaration,
            range(4, 14),
        ),
        (
            "var\nenum E { A }",
            SyntaxKind::EnumDeclaration,
            range(4, 16),
        ),
    ] {
        let output = parse(source);
        let nodes = node_ranges(&output.green);
        assert!(
            nodes.contains(&(SyntaxKind::VariableDeclaration, range(0, 3))),
            "{source}: the zero-declarator `var` is its own node: {nodes:?}"
        );
        assert!(
            nodes.contains(&(node_kind, node_range)),
            "{source}: the sibling declaration is independent: {nodes:?}"
        );
    }

    // A following declaration does not stop the list after one statement: the
    // statement after the reserved-word declaration stays its own sibling too.
    let output = parse("var\nfunction f() {}\nvar after = 1;");
    assert_eq!(output.errors, Vec::new(), "{:?}", output.errors);
    assert_eq!(
        output
            .module
            .items
            .iter()
            .map(|item| (item.kind, item.range))
            .collect::<Vec<_>>(),
        [
            (ItemKind::Var, range(0, 3)),
            (ItemKind::Function, range(4, 19)),
            (ItemKind::Var, range(20, 34)),
        ]
    );
}

/// The other half of judgement: the words the scanner keeps as
/// **identifiers** stay declarator names after `var`. Replacing `!at_name()`
/// with "not a reserved word" unconditionally would have been the opposite
/// error: the reference parses `var\ninterface I {}` as one declaration whose
/// first declarator is named `interface` (two `1005`s follow), not as a
/// declaration followed by an `InterfaceDeclaration`.
///
/// Reference rows (committed driver, ETS restricted parse):
///
/// ```text
/// var\ninterface I {}  FirstStatement [0,18); 1005 [14,15), 1005 [16,17)
/// var\nnamespace N {}  FirstStatement [0,18); 1005 [14,15), 1005 [16,17)
/// var\nmodule M {}     FirstStatement [0,15); 1005 [11,12), 1005 [13,14)
/// var\nlet x = 1;      FirstStatement [0,14); 1005 [8,9), 1005 [10,11)
/// var\ntype T = number; FirstStatement [0,20); 1005 [9,10)
/// var\ndeclare var z: number; FirstStatement [0,11) + FirstStatement [12,26);
///                      1005 [12,15)
/// ```
///
/// The `let` row's second `1005` (on `=`) is a **pre-existing** divergence of
/// the continue-the-list recovery: this layer reports only the separator at
/// `x`. It is registered here, not introduced by the reserved-word arm (the
/// arm does not fire for an identifier-class word at all).
#[test]
fn parser_keeps_contextual_words_as_declarator_names_after_var() {
    for (source, declaration_range, name, members, error_ranges) in [
        (
            "var\ninterface I {}",
            range(0, 18),
            "interface",
            3,
            &[(14usize, 15usize), (16, 17)][..],
        ),
        (
            "var\nnamespace N {}",
            range(0, 18),
            "namespace",
            3,
            &[(14usize, 15usize), (16, 17)][..],
        ),
        (
            "var\nmodule M {}",
            range(0, 15),
            "module",
            3,
            &[(11usize, 12usize), (13, 14)][..],
        ),
        (
            "var\nlet x = 1;",
            range(0, 14),
            "let",
            2,
            &[(8usize, 9usize)][..],
        ),
        (
            "var\ntype T = number;",
            range(0, 20),
            "type",
            2,
            &[(9usize, 10usize)][..],
        ),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(
            output.module.items.len(),
            1,
            "{source}: the contextual word stays a declarator name: {:?}",
            output.module.items
        );
        let declaration = &output.module.items[0];
        assert_eq!(declaration.kind, ItemKind::Var, "{source}");
        assert_eq!(declaration.range, declaration_range, "{source}");
        assert_eq!(declaration.name.as_deref(), Some(name), "{source}");
        assert_eq!(declaration.members.len(), members, "{source}");
        assert_eq!(
            output
                .errors
                .iter()
                .map(|error| (error.kind, error.range))
                .collect::<Vec<_>>(),
            error_ranges
                .iter()
                .map(|&(start, end)| (Some(SyntaxErrorKind::LexCommaExpected), range(start, end)))
                .collect::<Vec<_>>(),
            "{source}: the missing separators are the reference's: {:?}",
            output.errors
        );
    }

    // A reserved word *inside* the declarator run still ends the run: the
    // reference reads `declare` as a name and `var z: number;` as the next
    // statement, anchored by the same `1005`.
    let output = parse("var\ndeclare var z: number;");
    assert_eq!(output.green.text(), "var\ndeclare var z: number;");
    assert_eq!(
        output
            .module
            .items
            .iter()
            .map(|item| (
                item.kind,
                item.range,
                item.name.as_deref(),
                item.members.len()
            ))
            .collect::<Vec<_>>(),
        [
            (ItemKind::Var, range(0, 11), Some("declare"), 1),
            (ItemKind::Var, range(12, 26), Some("z"), 1),
        ],
        "{:?}",
        output.module.items
    );
    assert_eq!(output.errors.len(), 1, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::LexCommaExpected)
    );
    assert_eq!(output.errors[0].range, range(12, 15));
    assert_eq!(output.errors[0].message, "',' expected.");
}

///  failure-closed boundary: `var` (or `var` plus trailing trivia)
/// at end of file has **zero** declarators in the reference and no report. The
/// list terminator's `canParseSemicolon()` accepts end of file before any
/// element is parsed, so no empty declarator is fabricated.
///
/// Reference (committed driver, ETS restricted parse): `var` and `var\n` both
/// `FirstStatement [0,3)` with an empty `VariableDeclarationList`, no
/// diagnostics.
#[test]
fn parser_fails_closed_when_a_zero_declarator_variable_list_reaches_end_of_file() {
    for source in ["var", "var\n"] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(output.errors, Vec::new(), "{source:?}: {:?}", output.errors);
        assert_eq!(output.module.items.len(), 1, "{source:?}");
        let declaration = &output.module.items[0];
        assert_eq!(declaration.kind, ItemKind::Var, "{source:?}");
        assert_eq!(declaration.range, range(0, 3), "{source:?}");
        assert_eq!(declaration.name, None, "{source:?}");
        assert!(
            declaration.members.is_empty(),
            "{source:?}: no fabricated empty declarator: {:?}",
            declaration.members
        );
    }
}

/// Ordinary declarations and the same-line shape the reserved-word arm must
/// **not** move. The arm requires an empty declarator list (so `var x = 1;`,
/// `var x, y;` and `var x: number = 1;` keep one declaration) and a line break
/// (so `var function = 1;` keeps the current declaration-with-a-name
/// recovery). The reference reports TS 1389 ("`'function' is not allowed as a
/// variable declaration name.`") and re-parses the word as a declaration; that
/// same-line missing-`1389` path is a pre-existing divergence (the issue
/// forbids new diagnostic codes and scopes the fix to the ASI arm), registered
/// here so the line-break narrowing cannot leak into it.
#[test]
fn parser_keeps_ordinary_declarations_and_same_line_reserved_names_unchanged() {
    // The ordinary success paths: the arm only runs for an **empty** declarator
    // list, so single, multi- and annotated declarations keep one declaration
    // and no diagnostics.
    for (source, declaration_range, first_name, members) in [
        ("var x = 1;", range(0, 10), "x", 1),
        ("var x, y;", range(0, 9), "x", 2),
        ("var x: number = 1;", range(0, 18), "x", 1),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(output.errors, Vec::new(), "{source}: {:?}", output.errors);
        assert_eq!(output.module.items.len(), 1, "{source}");
        let declaration = &output.module.items[0];
        assert_eq!(declaration.kind, ItemKind::Var, "{source}");
        assert_eq!(declaration.range, declaration_range, "{source}");
        assert_eq!(declaration.name.as_deref(), Some(first_name), "{source}");
        assert_eq!(declaration.members.len(), members, "{source}");
    }

    for (source, declaration_range, name) in [
        ("var function = 1;", range(0, 17), "function"),
        ("var class = 1;", range(0, 14), "class"),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(output.errors, Vec::new(), "{source}: {:?}", output.errors);
        assert_eq!(output.module.items.len(), 1, "{source}");
        let declaration = &output.module.items[0];
        assert_eq!(declaration.kind, ItemKind::Var, "{source}");
        assert_eq!(declaration.range, declaration_range, "{source}");
        assert_eq!(declaration.name.as_deref(), Some(name), "{source}");
        assert_eq!(declaration.members.len(), 1, "{source}");
    }
}

/// The shared-entry regression for the `var`-declaration parser: a `for` head
/// declaration is parsed by its own path, so the narrowed zero-declarator arm
/// must leave every `for (var ...)`/`for (var ... in ...)` list alone.
///
/// Reference (committed driver, ETS restricted parse): all four are one
/// `ForStatement`/`ForInStatement` with no parse diagnostics; the declaration
/// list keeps its declarator (`i`/`k`), including when the line break sits
/// before the declarator or before `in`.
#[test]
fn parser_keeps_the_for_head_variable_lists_unchanged() {
    for (source, statement_range) in [
        ("for (var i = 0; i < 3; i++) {}", range(0, 30)),
        ("for (var k in o) {}", range(0, 19)),
        ("for (var k\nin o) {}", range(0, 19)),
        ("for (var\nk in o) {}", range(0, 19)),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(output.errors, Vec::new(), "{source}: {:?}", output.errors);
        assert_eq!(output.module.items.len(), 1, "{source}");
        assert_eq!(
            output.module.items[0].kind,
            ItemKind::Statement,
            "{source}: {:?}",
            output.module.items
        );
        assert_eq!(output.module.items[0].range, statement_range, "{source}");
    }
}

///  boundary rows. `enum` is a strong declaration word, so it ends
/// the parameter list; `interface`/`namespace`/`module` are contextual and keep
/// reading parameters ('s frozen conclusion). The reference rows (committed
/// driver, ETS restricted parse):
///
/// ```text
/// function f(a enum) {}      EnumDeclaration [13,17) with a missing Identifier [17,17);
///                            1003 [17,18) Identifier expected.; sibling Block [19,21)
/// function f(a interface) {} one FunctionDeclaration [0,26) with Block [24,26)
/// function f(a namespace) {} one FunctionDeclaration [0,26) with Block [24,26)
/// function f(a module) {}    one FunctionDeclaration [0,23) with Block [21,23)
///                            all three: only 1005 [13,22)/[13,19) ',' expected.
/// ```
///
/// The enum row's item ranges, sibling `Block` and single remaining diagnostic
/// are the reference's; its **code/message** is this layer's shared
/// missing-declaration-name report (`2001 "expected declaration name"`), not
/// the reference's `1003 "Identifier expected."` — a registered code
/// difference of the missing-name path, not of the body recovery. The body
/// report is suppressed at that same offset exactly like the reference's
/// same-position dedupe suppresses its follow-up `1005`.
#[test]
fn parser_keeps_contextual_declaration_words_as_parameters_and_aligns_enum() {
    let source = "function f(a enum) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 3, "{:?}", output.errors);
    assert_eq!(output.module.items[0].body_range, Some(range(12, 12)));
    let enumeration = &output.module.items[1];
    assert_eq!(enumeration.kind, ItemKind::Enum);
    assert_eq!(
        enumeration.range,
        range(13, 17),
        "the reference ends the enum at the keyword: {:?}",
        output.module.items
    );
    assert_eq!(enumeration.body_range, None);
    assert_eq!(output.module.items[2].kind, ItemKind::Block);
    assert_eq!(output.module.items[2].range, range(19, 21));
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::LexCommaExpected)
    );
    assert_eq!(output.errors[0].range, range(13, 17));
    assert_eq!(
        output.errors[1].range,
        range(17, 18),
        "the reference's 1003 offset: {:?}",
        output.errors
    );
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::UnexpectedToken),
        "registered missing-name code difference: {:?}",
        output.errors
    );
    let nodes = node_ranges(&output.green);
    assert!(
        nodes.contains(&(SyntaxKind::EnumDeclaration, range(13, 17))),
        "{nodes:?}"
    );
    assert!(
        nodes.contains(&(SyntaxKind::BlockStatement, range(19, 21))),
        "{nodes:?}"
    );

    //  frozen: the contextual words stay parameters and the real body is
    // attached; the body recovery's `)` stop does not reach these rows.
    for (source, parameters, body, parameter_name) in [
        ("function f(a interface) {}", 2, range(24, 26), "interface"),
        ("function f(a namespace) {}", 2, range(24, 26), "namespace"),
        ("function f(a module) {}", 2, range(21, 23), "module"),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(
            output.module.items.len(),
            1,
            "{source}: one function declaration: {:?}",
            output.module.items
        );
        let signature = only_signature(&output.module.items[0]);
        assert_eq!(
            signature.parameters.len(),
            parameters,
            "{source}: {:?}",
            signature.parameters
        );
        assert_eq!(
            signature.parameters[1].binding.name.as_deref(),
            Some(parameter_name),
            "{source}: the contextual word is the parameter name"
        );
        assert_eq!(
            output.module.items[0].body_range,
            Some(body),
            "{source}: the real body, not the missing-body projection"
        );
        assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
        assert_eq!(
            output.errors[0].kind,
            Some(SyntaxErrorKind::LexCommaExpected),
            "{source}"
        );
    }
}

/// The failure/cleanup red line of: an unclosed header stays
/// fail-closed — no fabricated body, no forged `Block`, and a lossless tree.
///
/// Reference (committed driver, ETS restricted parse): `class A` →
/// `ClassDeclaration [0,7)`, `1005 [7,7) "'{' expected."`; `class A )` →
/// `ClassDeclaration [0,7)`, `1005 [8,9) "'{' expected."`. The `)` row now
/// carries exactly that report and anchor. The bare-EOF row keeps the shared
/// missing-brace kind/message (Rust-specific `2004 "expected '{'"`,
/// zero-width at end of file) — the missing-brace family pinned by
/// `type_postfix_recovery::the_missing_brace_sites_keep_the_rust_specific_code`
/// (`class A b`), so changing it is outside this issue.
#[test]
fn parser_fails_closed_on_an_unclosed_named_body_header() {
    for (source, missing) in [("class A", range(7, 7)), ("struct A", range(8, 8))] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(
            output.module.items.len(),
            1,
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(output.module.items[0].body_range, None, "{source}");
        assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
        assert_eq!(
            output.errors[0].kind,
            Some(SyntaxErrorKind::MissingBrace),
            "{source}: the registered EOF missing-brace report"
        );
        assert_eq!(output.errors[0].range, missing, "{source}");
        assert!(
            !node_ranges(&output.green)
                .iter()
                .any(|(kind, _)| *kind == SyntaxKind::BlockStatement),
            "{source}: no fabricated body"
        );
    }

    // The `)` row: the reference's 1005 on the closer, and the declaration
    // ends at the keyword. Trailing junk is the statement list's, not a body.
    for (source, declaration, paren) in [
        ("class A )", range(0, 7), range(8, 9)),
        ("struct A )", range(0, 8), range(9, 10)),
        ("enum E )", range(0, 6), range(7, 8)),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(
            output.module.items.len(),
            1,
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(output.module.items[0].range, declaration, "{source}");
        assert_eq!(output.module.items[0].body_range, None, "{source}");
        assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
        assert_eq!(
            output.errors[0].kind,
            Some(SyntaxErrorKind::LexTokenExpected),
            "{source}"
        );
        assert_eq!(output.errors[0].range, paren, "{source}");
        assert_eq!(output.errors[0].message, "'{' expected.", "{source}");
        assert!(
            !node_ranges(&output.green)
                .iter()
                .any(|(kind, _)| *kind == SyntaxKind::BlockStatement),
            "{source}: no fabricated body"
        );
    }
}

///  ②, the import/export tails after the shared missing-body early
/// return: these two stay **registered**, not aligned. Each row is measured
/// with the committed driver (DevEco 26.0.0.851, ETS restricted parse).
///
/// | source | reference | this layer |
/// | --- | --- | --- |
/// | `function f(a import) {}` | one `FunctionDeclaration [0,23)` with real `Block [21,23)`; only `1005 [13,19) ',' expected.` | `Function [0,12)` + `Import [13,23)`; `1005 [13,19)` + `2006 malformed import declaration [13,23)` |
/// | `function f(a export) {}` | one `FunctionDeclaration [0,23)` with real `Block [21,23)`; only `1005 [13,19)` | `Function [0,12)` + `1128 [19,20)` + sibling `Block [21,23)`; `1005 [13,19)` |
///
/// Attribution: the frozen list-end deviation. The extra reports are this
/// layer's re-read of the leftover tokens: a malformed `Import` item for
/// `import`, the junk path's `1128` plus a sibling `Block` for `export`. No
/// diagnostic code is added (`2006` and `1128` already exist).
/// deliberately leaves these two alone: their deviation is the parameter
/// list's end decision, which froze, not the body recovery.
#[test]
fn parser_registers_the_import_export_early_exit_residuals() {
    // import: the frozen list end also leaves a malformed Import item and
    // its 2006 report.
    let source = "function f(a import) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 2, "{:?}", output.errors);
    assert_eq!(output.module.items[0].body_range, Some(range(12, 12)));
    let import = &output.module.items[1];
    assert_eq!(import.kind, ItemKind::Import);
    assert_eq!(import.range, range(13, 23));
    assert_eq!(import.body_range, None);
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(13, 19));
    assert_eq!(output.errors[1].range, range(13, 23));
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::MalformedImport)
    );
    assert_eq!(output.errors[1].message, "malformed import declaration");
    assert_eq!(
        count_nodes(&output.green, SyntaxKind::BlockStatement),
        1,
        "only the zero-width missing body, no real body: {:?}",
        node_ranges(&output.green)
    );
    assert!(
        node_ranges(&output.green).contains(&(SyntaxKind::ImportDeclaration, range(13, 23))),
        "{:?}",
        node_ranges(&output.green)
    );

    // export: the frozen list end adds `1128` on the `)` and makes `{}` a
    // sibling Block.
    let source = "function f(a export) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 2, "{:?}", output.errors);
    assert_eq!(output.module.items[0].body_range, Some(range(12, 12)));
    let block = &output.module.items[1];
    assert_eq!(block.kind, ItemKind::Block);
    assert_eq!(block.range, range(21, 23));
    assert_eq!(block.body_range, Some(range(21, 23)));
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(13, 19));
    assert_eq!(output.errors[1].range, range(19, 20));
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::DeclarationExpected)
    );
    assert_eq!(
        output.errors[1].message,
        "Declaration or statement expected."
    );
    let nodes = node_ranges(&output.green);
    assert!(
        nodes.contains(&(SyntaxKind::Error, range(19, 20))),
        "{nodes:?}"
    );
    assert!(
        nodes.contains(&(SyntaxKind::BlockStatement, range(21, 23))),
        "{nodes:?}"
    );
}

///  ②, the statement-start rows after the parameter list ends. Each
/// row is measured with the committed driver (DevEco 26.0.0.851, ETS
/// restricted parse) and against this layer; the table below is the
/// registration surface mirrored in `docs/arkts-lsp.md`.
///
/// | source | reference | this layer | owner |
/// | --- | --- | --- | --- |
/// | `f(a throw)` | `ThrowStatement [13,18)` + missing `Identifier [18,18)`, `Block [20,22)`; `1005 [13,18)`, `1109 [18,19)` | same item/CST ranges and diagnostics | aligned control |
/// | `f(a if)` | `IfStatement [13,19)` nesting `Block [17,19)`; `1005 [13,15)`, `1005 [15,16)` | `IfStatement [13,16)` + sibling `Block [17,19)`; same diagnostics | statement recovery (`parse_control_condition` leaves `)` to the junk path) |
/// | `f(a while)` | `WhileStatement [13,22)` nesting `Block [20,22)`; `1005 [13,18)`, `1005 [18,19)` | `WhileStatement [13,19)` + sibling `Block [20,22)`; same diagnostics | statement recovery, same arm |
/// | `f(a switch)` | `SwitchStatement [13,23)` nesting `CaseBlock [21,23)`; `1005 [13,19)`, `1005 [19,20)` | `SwitchStatement [13,19)` + sibling `Block [21,23)`; same diagnostics | statement recovery, same arm |
/// | `f(a break)` | `1005 [13,18)` + `1003 [18,19) Identifier expected.` + missing `Identifier [18,18)` | `1005 [13,18)` + `1005 "';' expected." [18,19)` | statement recovery (`parse_jump_statement`); `1003` exists, see below |
/// | `f(a continue)` | `1005 [13,21)` + `1003 [21,22)` + missing `Identifier [21,21)` | `1005 [13,21)` + `1005 "';' expected." [21,22)` | statement recovery, same arm |
/// | `f(a do)` | `1005 [13,15)` + `1109 [15,16)`; `DoStatement [13,16)` with a zero-width `ExpressionStatement` body | those two plus `1128 [15,16)` and `1005 "'while' expected." [17,18)` | statement recovery (`parse_do_while_statement` + the junk path) |
/// | `f(a return, b)` | one `ReturnStatement [13,22)` with `BinaryExpression`/`CommaToken`; `1005 [13,19)`, `1109 [19,20)`, `1005 [22,23)` | split `ReturnStatement [13,19)` + `ExpressionStatement [21,22)`; same three diagnostics | expression recovery (comma binary with a missing left operand) |
/// | `(a do) =>` | no arrow at all: `ParenthesizedExpression [10,12)`, then `DoStatement [13,16)`, `ExpressionStatement [20,22)` | one `ArrowFunctionExpression [10,15)` with `1005 [13,15)` + `1005 [15,16)` | expression recovery (arrow abandonment) |
///
/// Attribution:
///
/// * **statement recovery residuals**: the `if`/`while`/`switch` nesting and
///   the `break`/`continue`/`do` secondary reports reproduce *without* any
///   parameter list (`function f() { break ) }` below), so they belong to
///   `statement.rs`, not to the list-end decision. Their fix is outside
///   's file surface and is registered here rather than applied.
/// * **unreachable on the reference side**: the reference's zero-width
///   missing `Identifier` / `ExpressionStatement` children are not
///   representable in this layer's recovery (junk becomes an `Error` node and
///   the outline synthesizes no zero-width statement), and the arrow row never
///   enters arrow-parameter parsing in the reference at all — `(a)` is a
///   parenthesized expression there, so an "arrow parameter position" residual
///   does not exist to align.
/// * **separate issue**: the comma row and the arrow row live in the
///   expression production (`expression.rs`), a different owner from the
///   statement recovery.
///
/// No diagnostic code is added or remapped here: `1003`, `1109` and `1128`
/// already exist in the kind→code table. Turning `break`/`continue`'s `1005`
/// into `1003` or `do`'s `1128` into `1109` would edit `statement.rs`, which
/// 's scope excludes.
#[test]
fn parser_registers_the_statement_word_recovery_residuals() {
    // Aligned control: `throw` already keeps the reference's statement node,
    // block and both diagnostics.
    let source = "function f(a throw) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 3, "{:?}", output.errors);
    assert_eq!(output.module.items[0].body_range, Some(range(12, 12)));
    assert_eq!(output.module.items[1].range, range(13, 18));
    assert_eq!(output.module.items[2].kind, ItemKind::Block);
    assert_eq!(output.module.items[2].range, range(20, 22));
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(output.errors[1].range, range(18, 19));
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::ExpressionExpected)
    );
    let nodes = node_ranges(&output.green);
    assert!(nodes.contains(&(SyntaxKind::ThrowStatement, range(13, 18))));
    assert!(nodes.contains(&(SyntaxKind::BlockStatement, range(20, 22))));

    // The condition-less `if`/`while`/`switch`: the reference nests the
    // following block inside the statement node; this layer's condition
    // recovery leaves `)` to the junk path, so the block is a sibling.
    for (source, statement_kind, statement, block, missing_paren_at) in [
        (
            "function f(a if) {}",
            SyntaxKind::IfStatement,
            range(13, 16),
            range(17, 19),
            range(15, 16),
        ),
        (
            "function f(a while) {}",
            SyntaxKind::WhileStatement,
            range(13, 19),
            range(20, 22),
            range(18, 19),
        ),
        (
            "function f(a switch) {}",
            SyntaxKind::SwitchStatement,
            range(13, 19),
            range(21, 23),
            range(19, 20),
        ),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(
            output.module.items.len(),
            3,
            "{source}: {:?}",
            output.errors
        );
        assert_eq!(
            output.module.items[1].range, statement,
            "{source}: the reference ends the statement at the block"
        );
        assert_eq!(output.module.items[2].kind, ItemKind::Block, "{source}");
        assert_eq!(output.module.items[2].range, block, "{source}");
        assert_eq!(output.errors.len(), 2, "{source}: {:?}", output.errors);
        assert_eq!(
            output.errors[1].kind,
            Some(SyntaxErrorKind::LexTokenExpected),
            "{source}"
        );
        assert_eq!(output.errors[1].range, missing_paren_at, "{source}");
        assert_eq!(output.errors[1].message, "'(' expected.", "{source}");
        let nodes = node_ranges(&output.green);
        assert!(
            nodes.contains(&(statement_kind, statement)),
            "{source}: {nodes:?}"
        );
        assert!(
            nodes.contains(&(SyntaxKind::BlockStatement, block)),
            "{source}: the block is a sibling, not a child of the statement"
        );
    }

    // The block-nesting residual is the condition arm's, not the list end's:
    // it reproduces in an ordinary function body with the same statement kind,
    // the same `'(' expected.` and the same sibling block.
    for (source, statement_kind, statement, block) in [
        (
            "function f() { if ) {} }",
            SyntaxKind::IfStatement,
            range(15, 19),
            range(20, 22),
        ),
        (
            "function f() { while ) {} }",
            SyntaxKind::WhileStatement,
            range(15, 22),
            range(23, 25),
        ),
        (
            "function f() { switch ) {} }",
            SyntaxKind::SwitchStatement,
            range(15, 21),
            range(24, 26),
        ),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
        assert_eq!(output.errors[0].message, "'(' expected.", "{source}");
        let nodes = node_ranges(&output.green);
        assert!(
            nodes.contains(&(statement_kind, statement)),
            "{source}: {nodes:?}"
        );
        assert!(
            nodes.contains(&(SyntaxKind::BlockStatement, block)),
            "{source}: the block stays a sibling outside any parameter list"
        );
    }

    // The same secondary-report difference in an ordinary `do` body: this
    // layer's `1128` where the reference has `1109`, at the same range.
    let source = "function f() { do ) while; }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::DeclarationExpected)
    );
    assert_eq!(output.errors[0].range, range(18, 19));
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::LexTokenExpected)
    );
    assert_eq!(output.errors[1].message, "'(' expected.");

    // `break`/`continue`: this layer's `';' expected.` where the reference
    // reports `1003 Identifier expected.` at the same range. The row also
    // reproduces in ordinary code, without a parameter list, so it is the
    // statement arm's decision (registered boundary, not a list-end one).
    for (source, reported) in [
        ("function f(a break) {}", range(18, 19)),
        ("function f(a continue) {}", range(21, 22)),
        ("function f() { break ) }", range(21, 22)),
        ("function f() { continue ) }", range(24, 25)),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        let error = output
            .errors
            .iter()
            .find(|error| error.range == reported)
            .unwrap_or_else(|| panic!("{source}: report at {reported:?}: {:?}", output.errors));
        assert_eq!(
            error.kind,
            Some(SyntaxErrorKind::LexTokenExpected),
            "{source}"
        );
        assert_eq!(error.message, "';' expected.", "{source}");
    }

    // `do` without a body: this layer adds `1128` and `'while' expected.`
    // where the reference reports one `1109` at the same position.
    let source = "function f(a do) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 3, "{:?}", output.errors);
    assert_eq!(output.module.items[1].range, range(13, 16));
    assert_eq!(output.module.items[2].range, range(17, 19));
    assert_eq!(output.errors.len(), 3, "{:?}", output.errors);
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::DeclarationExpected)
    );
    assert_eq!(
        output.errors[1].message,
        "Declaration or statement expected."
    );
    assert_eq!(output.errors[1].range, range(15, 16));
    assert_eq!(
        output.errors[2].kind,
        Some(SyntaxErrorKind::LexTokenExpected)
    );
    assert_eq!(output.errors[2].message, "'while' expected.");
    assert_eq!(output.errors[2].range, range(17, 18));
    let nodes = node_ranges(&output.green);
    assert!(nodes.contains(&(SyntaxKind::DoWhileStatement, range(13, 16))));
    assert!(nodes.contains(&(SyntaxKind::BlockStatement, range(17, 19))));

    // A legal `do`/`while` pair stays clean, which is the control showing the
    // residual is recovery-only.
    let source = "function f() { do; while (x); }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
}

///  ②, the expression rows: the reference merges `, b` into the
/// `ReturnStatement` and abandons the arrow at the missing `)`, while this
/// layer splits the return and keeps arrow-parameter recovery.
///
/// Measured with the committed driver, verbatim:
///
/// ```text
/// function f(a return, b) {}
///   ReturnStatement [13,22) with BinaryExpression [19,22)
///     (missing Identifier [19,19), CommaToken [19,20), Identifier [21,22))
///   diagnostics: 1005 [13,19) ',' expected., 1109 [19,20) Expression
///                expected., 1005 [22,23) ';' expected.
/// const g = (a do) => a;
///   ParenthesizedExpression [10,12) (there is no ArrowFunction),
///   DoStatement [13,16), ExpressionStatement [20,22)
///   diagnostics: 1005 [13,15) ')' expected., 1109 [15,16), 1128 [17,19)
/// ```
///
/// This layer keeps the same three return diagnostics but splits the statement
/// into `ReturnStatement [13,19)` + `ExpressionStatement [21,22)`; a legal
/// `return a, b;` merges the comma normally, so the split is the recovery
/// context's missing left operand, not a general return rule. The arrow row is
/// the opposite: this layer reads `(a do)` as arrow parameters while the
/// reference has already abandoned the arrow, so the reference-side "arrow
/// parameter position" is unreachable — the owner is the expression
/// production's arrow abandonment, not the parameter-list end. The same
/// registration lives in `statement.rs::parse_value_statement` (comma) and
/// `expression.rs::parenthesized_expression_is_arrow` (arrow).
#[test]
fn parser_registers_the_return_comma_and_arrow_parameter_residuals() {
    let source = "function f(a return, b) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 4, "{:?}", output.errors);
    assert_eq!(output.module.items[1].range, range(13, 19));
    assert_eq!(output.module.items[2].range, range(21, 22));
    assert_eq!(output.module.items[3].range, range(24, 26));
    let nodes = node_ranges(&output.green);
    assert!(nodes.contains(&(SyntaxKind::ReturnStatement, range(13, 19))));
    assert!(nodes.contains(&(SyntaxKind::ExpressionStatement, range(21, 22))));
    assert!(
        !nodes.contains(&(SyntaxKind::ReturnStatement, range(13, 22))),
        "the reference's merged range is not reproduced: {nodes:?}"
    );
    assert_eq!(output.errors.len(), 3, "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(13, 19));
    assert_eq!(output.errors[0].message, "',' expected.");
    assert_eq!(output.errors[1].range, range(19, 20));
    assert_eq!(output.errors[1].message, "Expression expected.");
    assert_eq!(output.errors[2].range, range(22, 23));
    assert_eq!(output.errors[2].message, "';' expected.");

    // The comma itself is not the problem: a legal return merges it.
    let source = "function f() { return a, b; }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    assert!(
        node_ranges(&output.green).contains(&(SyntaxKind::ReturnStatement, range(15, 27))),
        "{:?}",
        node_ranges(&output.green)
    );

    let source = "const g = (a do) => a;";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_eq!(output.module.items.len(), 1, "{:?}", output.errors);
    let arrow_signature = only_signature(&output.module.items[0]);
    assert_eq!(arrow_signature.parameters.len(), 1, "{:?}", output.errors);
    assert_eq!(
        arrow_signature.parameters[0].binding.name.as_deref(),
        Some("a")
    );
    assert_eq!(arrow_signature.parameters[0].range, range(11, 12));
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(output.errors[0].range, range(13, 15));
    assert_eq!(
        output.errors[0].kind,
        Some(SyntaxErrorKind::LexCommaExpected)
    );
    assert_eq!(
        output.errors[0].message, "',' expected.",
        "the reference says \"')' expected.\" at this range"
    );
    assert_eq!(output.errors[1].range, range(15, 16));
    assert_eq!(
        output.errors[1].kind,
        Some(SyntaxErrorKind::LexCommaExpected)
    );
    let nodes = node_ranges(&output.green);
    assert!(
        nodes.contains(&(SyntaxKind::ArrowFunctionExpression, range(10, 15))),
        "{nodes:?}"
    );
    assert!(
        !nodes.contains(&(SyntaxKind::ParenthesizedExpression, range(10, 12))),
        "the reference's parenthesized-expression reading is not reproduced: {nodes:?}"
    );
}

/// The success red line for: adding the missing-body projection must not
/// disturb any legal parameter shape. Each source below is diagnostic-free and
/// keeps its parameters; the zero-width body is only for the malformed
/// early-return path.
#[test]
fn parser_keeps_the_legal_parameter_shapes_after_the_missing_body_projection() {
    let source = "class A { constructor(public x) {} }";
    let output = parse(source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert_eq!(signature.parameters.len(), 1);
    assert_eq!(signature.parameters[0].binding.name.as_deref(), Some("x"));
    assert_eq!(
        signature.parameters[0].visibility,
        Some(ParameterVisibility::Public)
    );

    // `public` is an ordinary parameter name when it is not a modifier.
    let source = "function f(public: number) {}";
    let output = parse(source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 1);
    assert_eq!(
        signature.parameters[0].binding.name.as_deref(),
        Some("public")
    );
    assert_eq!(signature.parameters[0].type_range, Some(range(19, 25)));

    for source in [
        "const g = (a, b) => a;",
        "function f({a}, [b]) {}",
        "const h = (...xs) => xs;",
        "function f(a = 1, b?: number) {}",
        "class A { constructor(export x) {} }",
        "function f(namespace) {}",
        "function f(module) {}",
        "function f(this) {}",
        "function f(a b) {}",
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        // `f(a b)` is the one legal *recovery* row: it keeps two parameters
        // and only the missing-comma report; every other row is clean.
        if source == "function f(a b) {}" {
            let signature = only_signature(&output.module.items[0]);
            assert_eq!(signature.parameters.len(), 2, "{source}");
            assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
            assert_eq!(output.errors[0].range, range(13, 14), "{source}");
        } else {
            assert_no_errors(&output);
        }
    }
}

/// The failure/cleanup red line for: an unclosed parameter list at end of
/// file reports the reference's zero-width `')' expected.` and forges no
/// parameter and no body.
#[test]
fn parser_fails_closed_on_an_unclosed_parameter_list_at_eof() {
    for (source, parameters, expected_range) in [
        ("function f(a", 1, range(12, 12)),
        ("function f(", 0, range(11, 11)),
        ("function f(a,", 1, range(13, 13)),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_eq!(
            output.module.items.len(),
            1,
            "{source}: {:?}",
            output.errors
        );
        let function = &output.module.items[0];
        assert_eq!(function.kind, ItemKind::Function, "{source}");
        assert_eq!(function.body_range, None, "{source}");
        let signature = only_signature(function);
        assert_eq!(
            signature.parameters.len(),
            parameters,
            "{source}: no forged parameter: {:?}",
            signature.parameters
        );
        assert_eq!(output.errors.len(), 1, "{source}: {:?}", output.errors);
        let error = &output.errors[0];
        assert_eq!(
            error.kind,
            Some(SyntaxErrorKind::LexTokenExpected),
            "{source}"
        );
        assert_eq!(error.range, expected_range, "{source}");
        assert_eq!(error.message, "')' expected.", "{source}");
        assert!(
            !node_ranges(&output.green)
                .iter()
                .any(|(kind, _)| *kind == SyntaxKind::BlockStatement),
            "{source}: an unclosed list must not project a body"
        );
    }
}

/// The constructor row of the class report: the break happens inside a member
/// parameter list too, so the word is not silently dropped there either.
/// Reference (same driver): `class A { constructor(class) {} }` reports
/// `1390 [22,27)`; this layer reports the same message/range with the
/// published `IdentifierExpected` code (see the declaration-keyword test's
/// registered code limitation).
#[test]
fn parser_reports_a_class_keyword_inside_a_constructor_parameter_list() {
    let source = "class A { constructor(class) {} }";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0].members[0]);
    assert!(signature.parameters.is_empty(), "{:?}", output.errors);
    let reported = output
        .errors
        .iter()
        .find(|error| error.range == range(22, 27))
        .unwrap_or_else(|| panic!("class report at [22,27): {:?}", output.errors));
    assert_eq!(reported.kind, Some(SyntaxErrorKind::IdentifierExpected));
    assert_eq!(
        reported.message,
        "'class' is not allowed as a parameter name."
    );
}

///  recorded boundary, not an alignment: `f(export\nx)`.
///
/// The reference (committed driver, both parse modes; F4) peels `export`
/// across the line break and reads **one** parameter `x`. This layer's
/// `modifier_survives_line_break` deliberately keeps `export` on its own line
/// (`export` is not in that exception table), so the word reaches the reserved
/// name-rejection path instead: two parameters, the first empty-named
/// `[11,17)`, plus `1359` and `1005`. Changing that is
/// `modifier_survives_line_break`'s own decision, explicitly out of 's
/// scope; this test only records the current shape so the boundary cannot
/// drift silently.
#[test]
fn parser_records_the_export_line_break_boundary() {
    let source = "function f(export\nx) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 2, "{:?}", output.errors);
    assert_eq!(signature.parameters[0].binding.name.as_deref(), None);
    assert_eq!(signature.parameters[0].range, range(11, 17));
    assert_eq!(signature.parameters[1].binding.name.as_deref(), Some("x"));
    assert_eq!(signature.parameters[1].range, range(18, 19));
    assert_eq!(output.errors.len(), 2, "{:?}", output.errors);
    assert_eq!(
        output.errors[0].message,
        "Identifier expected. 'export' is a reserved word that cannot be used here."
    );
    assert_eq!(output.errors[0].range, range(11, 17));
    assert_eq!(output.errors[1].range, range(18, 19));
    assert_eq!(output.errors[1].message, "',' expected.");
}

/// `this` is the shared table's one parameter-name exception: it is the
/// this-parameter production, not a reserved word being smuggled in. The
/// committed positive baseline already carries `function f(this: void) {}`
/// (`fn-this-void` in `tests/reference/types/type_cases.json`), and the
/// reference parses `this` in a function, constructor and arrow parameter list
/// with zero diagnostics.
#[test]
fn parser_keeps_the_this_parameter_as_a_binding_name() {
    for (source, name_range, type_range) in [
        ("function f(this: Window) {}", range(11, 15), range(17, 23)),
        (
            "class A { constructor(this: Window) {} }",
            range(22, 26),
            range(28, 34),
        ),
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert_no_errors(&output);
        let signature = if let Some(signature) = &output.module.items[0].signature {
            signature
        } else {
            only_signature(&output.module.items[0].members[0])
        };
        assert_eq!(signature.parameters.len(), 1, "{source}");
        let parameter = &signature.parameters[0];
        assert_eq!(parameter.binding.name.as_deref(), Some("this"), "{source}");
        assert_eq!(parameter.binding.name_range, Some(name_range), "{source}");
        assert_eq!(parameter.type_range, Some(type_range), "{source}");
    }

    let source = "const f = (this: Window) => {};";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 1);
    assert_eq!(
        signature.parameters[0].binding.name.as_deref(),
        Some("this")
    );
    assert_eq!(
        signature.parameters[0].binding.name_range,
        Some(range(11, 15))
    );
    assert_eq!(signature.parameters[0].type_range, Some(range(17, 23)));
}

/// Requirement 4's red lines stay untouched: destructuring, rest, defaults,
/// optional markers and an ordinary arrow's parameters are unaffected by the
/// reserved-word gate (none of them is a name-position keyword).
#[test]
fn parser_keeps_ordinary_destructuring_rest_default_and_optional_parameters() {
    let source = "function f({a}, [b], ...xs) {}";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 3);
    assert_eq!(
        signature.parameters[0].binding.kind,
        BindingKind::ObjectPattern
    );
    assert_eq!(signature.parameters[0].range, range(11, 14));
    assert_eq!(
        signature.parameters[1].binding.kind,
        BindingKind::ArrayPattern
    );
    assert_eq!(signature.parameters[1].range, range(16, 19));
    assert!(signature.parameters[2].is_rest);
    assert_eq!(signature.parameters[2].binding.name.as_deref(), Some("xs"));
    assert_eq!(signature.parameters[2].range, range(21, 26));

    let source = "const f = (a, b = 1, c?: number) => a;";
    let output = parse(source);
    assert_eq!(output.green.text(), source);
    assert_no_errors(&output);
    let signature = only_signature(&output.module.items[0]);
    assert_eq!(signature.parameters.len(), 3);
    assert_eq!(signature.parameters[0].binding.name.as_deref(), Some("a"));
    assert_eq!(signature.parameters[1].binding.name.as_deref(), Some("b"));
    assert!(signature.parameters[1].initializer_range.is_some());
    assert_eq!(signature.parameters[2].binding.name.as_deref(), Some("c"));
    assert!(signature.parameters[2].is_optional);
}

/// The declaration keywords that are *not* modifiers keep the pre-existing
/// `at_declaration_break` recovery: `class` at an element position ends the
/// list, so no parameter is forged and the class re-parses as a sibling. The
/// word is never a parameter name, and the break is no longer silent (issue
/// it carries the reference's TS 1390 message and range
/// (`'class' is not allowed as a parameter name.` at `[11,16)`).
///
/// The published code stays this layer's [`SyntaxErrorKind::IdentifierExpected`]
/// (`1003`) because `analysis::diagnostics::DiagnosticCode` publishes no 1390
/// entry; that code difference is a registered limitation of the /
/// declaration-break recovery.
///
/// The declaration head then recovers exactly as the reference does: the flat
/// header scan ends at the last consumed grammar slot, so the class node holds
/// only the keyword, the missing body is reported on the first token that
/// cannot continue the header (the `)` or the `:`), and the statement list
/// re-reads the rest:
///
/// ```text
/// function f(class) {}   reference: ClassDeclaration [11,16), 1005 [16,17) "'{' expected.", Block [18,20)
/// function f(class: number) {}
///   reference: ClassDeclaration [11,16), 1005 [16,17) "'{' expected.",
///              ExpressionStatement [18,24) "number", 1005 [24,25) "';' expected.", Block [26,28)
/// ```
#[test]
fn parser_does_not_name_a_parameter_with_a_declaration_keyword() {
    type ExpectedError = (SyntaxErrorKind, TextRange, &'static str);
    struct Case {
        source: &'static str,
        class_range: TextRange,
        diagnostics: Vec<ExpectedError>,
        statement: Option<TextRange>,
        block_range: TextRange,
    }
    let cases = [
        Case {
            source: "function f(class) {}",
            class_range: range(11, 16),
            diagnostics: vec![
                (
                    SyntaxErrorKind::IdentifierExpected,
                    range(11, 16),
                    "'class' is not allowed as a parameter name.",
                ),
                (
                    SyntaxErrorKind::LexTokenExpected,
                    range(16, 17),
                    "'{' expected.",
                ),
            ],
            statement: None,
            block_range: range(18, 20),
        },
        Case {
            source: "function f(class: number) {}",
            class_range: range(11, 16),
            diagnostics: vec![
                (
                    SyntaxErrorKind::IdentifierExpected,
                    range(11, 16),
                    "'class' is not allowed as a parameter name.",
                ),
                (
                    SyntaxErrorKind::LexTokenExpected,
                    range(16, 17),
                    "'{' expected.",
                ),
                (
                    SyntaxErrorKind::LexTokenExpected,
                    range(24, 25),
                    "';' expected.",
                ),
            ],
            statement: Some(range(18, 24)),
            block_range: range(26, 28),
        },
    ];
    for Case {
        source,
        class_range,
        diagnostics,
        statement,
        block_range,
    } in cases
    {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        let signature = only_signature(&output.module.items[0]);
        assert!(signature.parameters.is_empty(), "{source}");
        assert_eq!(
            output.errors.len(),
            diagnostics.len(),
            "{source}: {:?}",
            output.errors
        );
        for (error, (kind, error_range, message)) in output.errors.iter().zip(diagnostics) {
            assert_eq!(error.kind, Some(kind), "{source}: {error:?}");
            assert_eq!(error.range, error_range, "{source}: {error:?}");
            assert_eq!(error.message, message, "{source}: {error:?}");
        }
        let sibling = output
            .module
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Class)
            .unwrap_or_else(|| panic!("{source}: reclaimed class declaration"));
        assert_eq!(sibling.name.as_deref(), None, "{source}");
        assert_eq!(sibling.range, class_range, "{source}");
        assert_eq!(
            sibling.body_range, None,
            "{source}: the braces are not the class body"
        );
        let block = output
            .module
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Block)
            .unwrap_or_else(|| panic!("{source}: sibling block"));
        assert_eq!(block.range, block_range, "{source}");

        // The green tree carries the outline's order and ranges: the class is
        // only the keyword, and the recovered `number` is a sibling
        // expression statement, never part of the class header.
        let mut nodes = node_ranges(&output.green)
            .into_iter()
            .filter(|(kind, range)| {
                !range.is_empty()
                    && matches!(
                        kind,
                        SyntaxKind::ClassDeclaration
                            | SyntaxKind::ExpressionStatement
                            | SyntaxKind::BlockStatement
                    )
            });
        assert_eq!(
            nodes.next(),
            Some((SyntaxKind::ClassDeclaration, class_range)),
            "{source}"
        );
        if let Some(statement) = statement {
            assert_eq!(
                nodes.next(),
                Some((SyntaxKind::ExpressionStatement, statement)),
                "{source}: the header junk is not an expression statement"
            );
        }
        assert_eq!(
            nodes.next(),
            Some((SyntaxKind::BlockStatement, block_range)),
            "{source}"
        );
        assert!(nodes.next().is_none(), "{source}: extra sibling node");
    }
}

/// The failure/cleanup red line: a header truncated at the recovering colon or
/// at end of file stays fail-closed, and parsing the complete input still
/// recovers the following block. Truncation must not fabricate a body, name a
/// parameter `class`, or swallow the tokens after the truncation point.
#[test]
fn parser_fails_closed_when_a_class_header_ends_at_a_colon_or_eof() {
    for (truncated, full_source, block_range) in [
        (
            "function f(class:",
            "function f(class: number) {}",
            range(26, 28),
        ),
        ("function f(class", "function f(class) {}", range(18, 20)),
    ] {
        let output = parse(truncated);
        assert_eq!(output.green.text(), truncated);
        for parameter in &signature_parameters(&output) {
            if let Some(name) = parameter.binding.name.as_deref() {
                assert!(!reserved_word(name), "{truncated}: parameter {name:?}");
            }
        }
        let class = output
            .module
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Class)
            .unwrap_or_else(|| panic!("{truncated}: class declaration"));
        assert_eq!(class.range, range(11, 16), "{truncated}");
        assert_eq!(class.name.as_deref(), None, "{truncated}");
        assert_eq!(class.body_range, None, "{truncated}");
        assert!(
            !node_ranges(&output.green)
                .iter()
                .any(|(kind, range)| *kind == SyntaxKind::BlockStatement && !range.is_empty()),
            "{truncated}: no fabricated body"
        );

        // Cleanup: the complete input parses to the recovered declaration and
        // the sibling block, with no state carried over from the truncated run.
        let full = parse(full_source);
        assert_eq!(full.green.text(), full_source);
        let class = full
            .module
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Class)
            .unwrap_or_else(|| panic!("{full_source}: class declaration"));
        assert_eq!(class.range, range(11, 16), "{full_source}");
        let block = full
            .module
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Block)
            .unwrap_or_else(|| panic!("{full_source}: sibling block"));
        assert_eq!(block.range, block_range, "{full_source}");
    }
}

/// Truncated input at a reserved binding head stays fail-closed: the parse
/// terminates, reports, and never panics or invents a named parameter.
#[test]
fn parser_fails_closed_on_reserved_binding_heads_at_eof() {
    for source in [
        "function f(export class",
        "class A { constructor(export {",
        "function f(export ...",
        "function f(return",
        "function f(class",
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        assert!(!output.errors.is_empty(), "{source}");
        for parameter in &signature_parameters(&output) {
            if let Some(name) = parameter.binding.name.as_deref() {
                assert!(!reserved_word(name), "{source}: parameter {name:?}");
            }
        }
    }
}

/// Invariant over every malformed shape this issue touches: no parameter is
/// ever named with a word from the shared reserved-word table (the
/// this-parameter's `this` is the grammar's exception and does not appear in
/// these sources).
#[test]
fn parser_never_names_a_parameter_with_a_reserved_word() {
    for source in [
        "class A { constructor(export class B {}) }",
        "class A { constructor(export {}) }",
        "class A { constructor(export []) }",
        "class A { constructor(class) {} }",
        "class A { constructor(export {a}: any) {} }",
        "function f(export class B {}) {}",
        "function f(export function) {}",
        "function f(export import b) {}",
        "function f(export {}) {}",
        "function f(export {a}: any) {}",
        "function f(export as) {}",
        "function f(export as x) {}",
        "function f(export ...xs) {}",
        "function f(export [a]) {}",
        "function f(return) {}",
        "function f(true) {}",
        "function f(const) {}",
        "function f(class) {}",
        "function f(class: number) {}",
        "function f(export class",
        "class A { constructor(export {",
        "function f(export ...",
        "function f(return",
    ] {
        let output = parse(source);
        assert_eq!(output.green.text(), source);
        for parameter in &signature_parameters(&output) {
            if let Some(name) = parameter.binding.name.as_deref() {
                assert!(
                    !reserved_word(name),
                    "{source}: parameter named {name:?} must be rejected"
                );
            }
        }
    }
}

/// Every parameter under the module (top-level signatures and members such as
/// constructors), in source order.
fn signature_parameters(output: &ParseOutput) -> Vec<&arkts_lsp::syntax::Parameter> {
    let mut parameters = Vec::new();
    for item in &output.module.items {
        for signature in signatures(item) {
            parameters.extend(signature.parameters.iter());
        }
    }
    parameters
}

/// Empty and comment-only annotation bodies stay inside the declaration and
/// the next declaration remains a sibling. The body span and lossless
/// reconstruction retain the body's comments.
#[test]
fn parser_keeps_empty_and_comment_only_annotation_bodies_and_the_next_declaration() {
    for (source, name, body) in [
        ("@interface Empty {}\nclass After {}\n", "Empty", "{}"),
        (
            "@interface Comment {\n  // kept\n}\nclass After {}\n",
            "Comment",
            "{\n  // kept\n}",
        ),
        (
            "@interface Block {\n  /* kept */\n}\nclass After {}\n",
            "Block",
            "{\n  /* kept */\n}",
        ),
    ] {
        let output = parse(source);
        assert!(output.errors.is_empty(), "{source:?}: {:?}", output.errors);
        assert_eq!(output.green.text(), source, "lossless reconstruction");
        assert_eq!(output.module.items.len(), 2, "{source:?}");
        let annotation = &output.module.items[0];
        assert_eq!(annotation.kind, ItemKind::Annotation, "{source:?}");
        assert_eq!(annotation.name.as_deref(), Some(name), "{source:?}");
        assert!(
            annotation.members.is_empty(),
            "{source:?}: an empty/comment-only body declares no member"
        );
        let body_range = annotation.body_range.expect("annotation body");
        assert_eq!(
            &source[usize::from(body_range.start())..usize::from(body_range.end())],
            body,
            "{source:?}: the body span is the comment-only braces"
        );
        assert_eq!(output.module.items[1].kind, ItemKind::Class);
        assert_eq!(output.module.items[1].name.as_deref(), Some("After"));
        assert!(
            output
                .green
                .contains_node(SyntaxKind::AnnotationDeclaration),
            "{source:?}: the CST records the annotation declaration"
        );
    }
}

/// Both `export @interface Exported {}` and `export declare @interface
/// AmbientAnnotation {}` are exported annotation declarations (the declaration
/// identity the module export table and cross-file references share), and the
/// following declaration stays its sibling. The ArkTS-only feature gate is
/// unchanged.
#[test]
fn parser_accepts_exported_annotation_declarations_and_keeps_the_following_item() {
    let source = "export @interface Exported {\n  value: number\n}\n@Exported({ value: 1 })\nclass After {}\n";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.green.text(), source, "lossless reconstruction");
    assert_eq!(output.module.items.len(), 2);
    let annotation = &output.module.items[0];
    assert_eq!(annotation.kind, ItemKind::Annotation);
    assert_eq!(annotation.name.as_deref(), Some("Exported"));
    assert!(
        annotation.is_export,
        "the export modifier belongs to the item"
    );
    assert_eq!(
        annotation
            .members
            .iter()
            .map(|member| member.name.as_deref())
            .collect::<Vec<_>>(),
        [Some("value")]
    );
    assert_eq!(output.module.items[1].kind, ItemKind::Class);
    assert_eq!(output.module.items[1].name.as_deref(), Some("After"));
    assert!(output.module.items[1].has_decorator("Exported"));

    let source = "export declare @interface AmbientAnnotation {}\nclass Tail {}\n";
    let output = parse(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_eq!(output.green.text(), source, "lossless reconstruction");
    assert_eq!(output.module.items.len(), 2);
    assert_eq!(output.module.items[0].kind, ItemKind::Annotation);
    assert_eq!(
        output.module.items[0].name.as_deref(),
        Some("AmbientAnnotation")
    );
    assert!(output.module.items[0].is_export);
    assert!(output.module.items[0].members.is_empty());
    assert_eq!(output.module.items[1].name.as_deref(), Some("Tail"));

    let gated = parse_with_config("export @interface Gated {}\n", ParseConfig::typescript());
    assert_eq!(
        error_kinds(&gated.errors),
        [SyntaxErrorKind::UnexpectedToken]
    );
}
