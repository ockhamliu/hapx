//! Static ETS (ArkTS 1.2) lexing and declaration syntax.
//!
//! Every test states both halves of the contract:
//!
//! * the explicit static mode accepts the form with the exact
//!   token/node/diagnostic ranges, and
//! * the same bytes keep their ordinary ArkTS 1.1, TypeScript or JavaScript
//!   reading when the mode is not selected.
//!
//! The sample sources below are HAPX-authored minimal inputs; the assertions
//! are HAPX's observable syntax result.

use arkts_syntax::error::SyntaxErrorKind;
use arkts_syntax::{
    GreenElement, GreenNode, ItemKind, LanguageMode, ParseConfig, SyntaxKind, TextPosition,
    TextRange, lex_with_mode, parse_with_config, tree,
};

fn static_mode() -> ParseConfig {
    ParseConfig::ets_static()
}

fn parse_static(source: &str) -> arkts_syntax::ParseOutput {
    parse_with_config(source, static_mode())
}

fn assert_lossless(source: &str, parsed: &arkts_syntax::ParseOutput) {
    assert_eq!(
        parsed.green.text(),
        source,
        "the lossless CST must reconstruct the input exactly"
    );
}

/// A byte range over the test source.
fn span(start: u32, end: u32) -> TextRange {
    TextRange::new(TextPosition::new(start), TextPosition::new(end))
}

fn text_at(source: &str, range: TextRange) -> &str {
    &source[usize::from(range.start())..usize::from(range.end())]
}

/// The byte spans of every node with `kind`, in document order.
fn node_spans(root: &GreenNode, kind: SyntaxKind) -> Vec<TextRange> {
    fn walk(root: &GreenNode, kind: SyntaxKind, start: TextPosition, out: &mut Vec<TextRange>) {
        for (child, range) in tree::children_with_ranges(root, start) {
            if let GreenElement::Node(node) = child {
                if node.kind() == kind {
                    out.push(range);
                }
                walk(&node, kind, range.start(), out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, kind, TextPosition::default(), &mut out);
    out
}

/// Ordered token stream with absolute byte ranges, counted from offset 0.
fn ranged_tokens(
    source: &str,
    config: ParseConfig,
) -> Vec<(arkts_syntax::TokenKind, TextRange, String)> {
    let parsed = parse_with_config(source, config);
    tree::tokens_with_ranges(&parsed.green, TextPosition::default())
        .into_iter()
        .filter(|(token, _)| !token.kind().is_trivia())
        .map(|(token, range)| {
            let SyntaxKind::Token(kind) = token.kind() else {
                panic!("a token's kind is a token kind");
            };
            (kind, range, token.text().to_string())
        })
        .collect()
}

fn only_error(parsed: &arkts_syntax::ParseOutput, kind: SyntaxErrorKind) -> TextRange {
    assert_eq!(
        parsed.errors.len(),
        1,
        "expected exactly one diagnostic: {:#?}",
        parsed.errors
    );
    let error = &parsed.errors[0];
    assert_eq!(error.kind, Some(kind), "unexpected diagnostic: {error:#?}");
    error.range
}

fn nested_package_items(items: &[arkts_syntax::Item]) -> Vec<&arkts_syntax::Item> {
    let mut out = Vec::new();
    for item in items {
        if item.kind == ItemKind::Package {
            out.push(item);
        }
        out.extend(nested_package_items(&item.members));
    }
    out
}

// ---------------------------------------------------------------------------
// Character literals
// ---------------------------------------------------------------------------

#[test]
fn static_mode_lexes_a_character_literal_as_one_token() {
    let source = r"c'a' c'\n' c'\x41' c'\u0041' c'\''";
    let tokens = ranged_tokens(source, static_mode());
    let spellings: Vec<&str> = tokens
        .iter()
        .filter(|(kind, _, _)| *kind == arkts_syntax::TokenKind::Char)
        .map(|(_, _, text)| text.as_str())
        .collect();
    assert_eq!(
        spellings,
        [r"c'a'", r"c'\n'", r"c'\x41'", r"c'\u0041'", r"c'\''"],
        "each character literal is one token with its `c'…'` spelling"
    );
    assert_eq!(tokens[0].1, span(0, 4));
    assert!(
        tokens
            .iter()
            .all(|(kind, _, _)| *kind != arkts_syntax::TokenKind::Ident),
        "the `c` prefix is part of the token, not an identifier"
    );
}

#[test]
fn ordinary_modes_keep_c_quote_as_an_identifier_and_a_string() {
    let source = r"c'a'";
    for config in [
        ParseConfig::arkts(),
        ParseConfig::typescript(),
        ParseConfig::javascript(),
    ] {
        let tokens = ranged_tokens(source, config);
        let kinds: Vec<_> = tokens.iter().map(|(kind, _, _)| *kind).collect();
        assert_eq!(
            kinds,
            [
                arkts_syntax::TokenKind::Ident,
                arkts_syntax::TokenKind::String
            ],
            "{config:?} keeps the ArkTS 1.1/TS/JS reading"
        );
        assert_eq!(tokens[0].2, "c");
        assert_eq!(tokens[1].2, "'a'");
        assert!(
            tokens
                .iter()
                .all(|(kind, _, _)| *kind != arkts_syntax::TokenKind::Char)
        );
    }
}

#[test]
fn a_character_literal_must_hold_exactly_one_utf16_code_unit() {
    for (source, range) in [
        ("c''", span(0, 3)),
        ("c'AB'", span(0, 5)),
        ("c'\\x0000'", span(0, 9)),
        ("c'😀'", span(0, 7)),
        ("c'\\u{1F600}'", span(0, 12)),
    ] {
        let lexed = lex_with_mode(source, static_mode().language_mode);
        assert_eq!(
            lexed
                .tokens
                .iter()
                .filter(|token| token.kind == arkts_syntax::TokenKind::Char)
                .count(),
            1,
            "{source:?} is one character token"
        );
        assert_eq!(lexed.errors.len(), 1, "{source:?}: {:#?}", lexed.errors);
        assert_eq!(
            lexed.errors[0].kind,
            Some(SyntaxErrorKind::EtsCharLiteralLength)
        );
        assert_eq!(lexed.errors[0].range, range, "{source:?}");
        assert_eq!(
            lexed.errors[0].message,
            "A static ETS character literal must contain exactly one UTF-16 code unit"
        );
    }
}

#[test]
fn valid_character_escapes_keep_one_code_unit() {
    for source in [r"c'\u0041'", r"c'\x41'", r"c'\''", r"c'\\'", r"c'\0'"] {
        let lexed = lex_with_mode(source, static_mode().language_mode);
        assert!(lexed.errors.is_empty(), "{source:?}: {:#?}", lexed.errors);
    }
}

#[test]
fn an_unterminated_or_malformed_character_literal_keeps_the_string_diagnostics() {
    let lexed = lex_with_mode("c'", static_mode().language_mode);
    assert_eq!(lexed.errors.len(), 1, "{:#?}", lexed.errors);
    assert_eq!(
        lexed.errors[0].kind,
        Some(SyntaxErrorKind::LexUnterminatedString)
    );
    // TS 1002 anchors zero-width where the scan stopped (end of file).
    assert_eq!(lexed.errors[0].range, span(2, 2));

    let lexed = lex_with_mode(r"c'\u0'", static_mode().language_mode);
    assert!(
        lexed
            .errors
            .iter()
            .any(|error| error.kind == Some(SyntaxErrorKind::LexHexDigitExpected)),
        "{:#?}",
        lexed.errors
    );
    assert!(
        lexed
            .errors
            .iter()
            .all(|error| error.kind != Some(SyntaxErrorKind::EtsCharLiteralLength)),
        "a malformed escape is not also reported as a length error: {:#?}",
        lexed.errors
    );
}

#[test]
fn character_literals_are_not_member_or_property_names() {
    for (source, kind, range) in [
        (
            "class A { c'a' }\n",
            SyntaxErrorKind::ClassMemberExpected,
            span(10, 14),
        ),
        (
            "interface I { c'a': number }\n",
            SyntaxErrorKind::PropertyOrSignatureExpected,
            span(14, 18),
        ),
        (
            "const x = { c'a': 1 };\n",
            SyntaxErrorKind::IdentifierExpected,
            span(12, 16),
        ),
        (
            "enum E { c'a' }\n",
            SyntaxErrorKind::IdentifierExpected,
            span(9, 13),
        ),
    ] {
        let parsed = parse_static(source);
        assert!(
            parsed
                .errors
                .iter()
                .any(|error| error.kind == Some(kind) && error.range == range),
            "{source:?} must report {kind:?} at {range:?}: {:#?}",
            parsed.errors
        );
        assert_lossless(source, &parsed);
    }
}

#[test]
fn character_literals_stay_expressions_in_value_positions() {
    let source = "let a = c'a';\nlet b = [c'a', c'b'];\nlet c = f(c'a');\nlet d = { k: c'a' };\nlet e = c'a' / 2;\n";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    let tokens = ranged_tokens(source, static_mode());
    assert_eq!(
        tokens
            .iter()
            .filter(|(kind, _, _)| *kind == arkts_syntax::TokenKind::Char)
            .count(),
        6
    );
    assert!(
        tokens
            .iter()
            .all(|(kind, _, _)| *kind != arkts_syntax::TokenKind::Regex),
        "a slash after a character literal is division, not a regex"
    );
}

// ---------------------------------------------------------------------------
// Suffixed numeric literals
// ---------------------------------------------------------------------------

#[test]
fn static_mode_keeps_the_f_suffix_in_the_numeric_token() {
    for (literal, expected_end) in [
        ("1.25f", 5),
        ("1f", 2),
        ("1e3f", 4),
        ("1F", 1),
        ("1.25F", 4),
    ] {
        let tokens = ranged_tokens(literal, static_mode());
        let numbers: Vec<_> = tokens
            .iter()
            .filter(|(kind, _, _)| *kind == arkts_syntax::TokenKind::Number)
            .collect();
        assert_eq!(numbers.len(), 1, "{literal:?}");
        assert_eq!(numbers[0].2, &literal[..expected_end], "{literal:?}");
        assert_eq!(numbers[0].1, span(0, expected_end as u32), "{literal:?}");
    }
    // `0x1f`'s `f` is a hex digit, not a suffix: the token is unchanged.
    let tokens = ranged_tokens("0x1f", static_mode());
    assert_eq!(tokens[0].0, arkts_syntax::TokenKind::Number);
    assert_eq!(tokens[0].2, "0x1f");
}

#[test]
fn the_f_suffix_on_an_invalid_numeric_form_is_an_invalid_number() {
    for (source, end) in [("0b1f", 4), ("0o1f", 4), ("1e999f", 6)] {
        let lexed = lex_with_mode(source, static_mode().language_mode);
        assert_eq!(
            lexed
                .tokens
                .iter()
                .filter(|token| token.kind == arkts_syntax::TokenKind::Number)
                .count(),
            1,
            "{source:?}: the suffix-bearing literal is one token"
        );
        assert_eq!(lexed.errors.len(), 1, "{source:?}: {:#?}", lexed.errors);
        assert_eq!(
            lexed.errors[0].kind,
            Some(SyntaxErrorKind::LexInvalidNumber),
            "{source:?}"
        );
        assert_eq!(lexed.errors[0].range, span(0, end), "{source:?}");
        assert_eq!(lexed.errors[0].message, format!("Invalid Number {source}"));
    }
    for source in ["1f", "1.25f", "1e3f", "0x1f"] {
        let lexed = lex_with_mode(source, static_mode().language_mode);
        assert!(lexed.errors.is_empty(), "{source:?}: {:#?}", lexed.errors);
    }
}

#[test]
fn ordinary_modes_keep_the_f_suffix_as_a_separate_identifier() {
    let tokens = ranged_tokens("1.25f", ParseConfig::arkts());
    assert_eq!(
        tokens
            .iter()
            .map(|(kind, range, text)| (*kind, *range, text.as_str()))
            .collect::<Vec<_>>(),
        [
            (arkts_syntax::TokenKind::Number, span(0, 4), "1.25"),
            (arkts_syntax::TokenKind::Ident, span(4, 5), "f"),
        ]
    );
}

// ---------------------------------------------------------------------------
// Package declarations
// ---------------------------------------------------------------------------

#[test]
fn a_static_package_declaration_records_its_dotted_name_and_span() {
    let source = "package example.parser;\nlet x = 1;\n";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(source, &parsed);

    let package = &parsed.module.items[0];
    assert_eq!(package.kind, ItemKind::Package);
    assert_eq!(package.name.as_deref(), Some("example.parser"));
    assert_eq!(package.name_range, Some(span(8, 22)));
    assert_eq!(package.range, span(0, 23));

    let spans = node_spans(&parsed.green, SyntaxKind::PackageDeclaration);
    assert_eq!(spans, [span(0, 23)]);
    assert_eq!(
        &source[0..23],
        "package example.parser;",
        "the node covers the keyword, dotted name and semicolon"
    );
}

#[test]
fn a_package_declaration_is_also_accepted_inside_a_namespace() {
    // A package in a namespace is accepted as a package-level declaration;
    // see `parse_package_declaration`'s documentation.
    let source = "namespace N { package a.b; }\n";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    let namespace = &parsed.module.items[0];
    assert_eq!(namespace.kind, ItemKind::Namespace);
    assert_eq!(
        namespace.members[0].kind,
        ItemKind::Package,
        "the package is a declaration of the namespace body"
    );
    assert_eq!(namespace.members[0].name.as_deref(), Some("a.b"));
    assert_eq!(
        node_spans(&parsed.green, SyntaxKind::PackageDeclaration),
        [span(14, 26)]
    );
}

#[test]
fn a_nested_package_declaration_is_reported_on_the_keyword() {
    let source = "function f() { package a; }\n";
    let parsed = parse_static(source);
    let range = only_error(&parsed, SyntaxErrorKind::EtsPackageNotTopLevel);
    assert_eq!(range, span(15, 22));
    assert_eq!(
        parsed.errors[0].message,
        "Package declarations are only allowed at the top level or in a namespace in static ETS"
    );
    assert_eq!(
        nested_package_items(&parsed.module.items)
            .first()
            .and_then(|item| item.name.as_deref()),
        Some("a"),
        "the nested declaration is still recorded for recovery"
    );
    assert_lossless(source, &parsed);
}

#[test]
fn an_unbraced_statement_body_still_reports_the_package_keyword() {
    let source = "if (x) package a;\n";
    let parsed = parse_static(source);
    let range = only_error(&parsed, SyntaxErrorKind::EtsPackageNotTopLevel);
    assert_eq!(range, span(7, 14));
    assert!(
        !node_spans(&parsed.green, SyntaxKind::PackageDeclaration).is_empty(),
        "the declaration is still parsed inside the statement body"
    );
    assert_lossless(source, &parsed);
}

#[test]
fn a_package_inside_a_member_body_stays_a_member_name() {
    for (source, error_range) in [
        ("class C { package h; }\n", span(18, 19)),
        ("interface I { package h; }\n", span(22, 23)),
        ("namespace N { class C { package h; } }\n", span(32, 33)),
    ] {
        let parsed = parse_static(source);
        let range = only_error(&parsed, SyntaxErrorKind::LexTokenExpected);
        assert_eq!(range, error_range, "{source:?}");
        assert!(
            node_spans(&parsed.green, SyntaxKind::PackageDeclaration).is_empty(),
            "a member body must not emit a package declaration: {source:?}"
        );
        assert!(
            nested_package_items(&parsed.module.items).is_empty(),
            "no package item may escape the member body: {source:?}"
        );
        assert_lossless(source, &parsed);
    }

    let source = "class C { package: number }\n";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_eq!(
        parsed.module.items[0].members[0].name.as_deref(),
        Some("package")
    );
}

#[test]
fn a_package_inside_a_type_literal_stays_inside_the_literal() {
    let source = "type T = { package h; };\n";
    let parsed = parse_static(source);
    assert!(
        !parsed.errors.is_empty(),
        "the malformed member is reported"
    );
    assert!(
        node_spans(&parsed.green, SyntaxKind::PackageDeclaration).is_empty(),
        "a type literal must not emit a package declaration"
    );
    assert!(
        nested_package_items(&parsed.module.items).is_empty(),
        "no package item may escape the type literal"
    );
    assert!(
        parsed
            .errors
            .iter()
            .any(|error| error.range == span(19, 20)),
        "the member tail is reported at h: {:#?}",
        parsed.errors
    );
    assert_lossless(source, &parsed);
}

#[test]
fn a_prefixed_package_declaration_is_rejected_and_never_exported() {
    for (source, package_start) in [
        ("export package x;\n", 7),
        ("@A package y;\n", 3),
        ("declare package z;\n", 8),
    ] {
        let parsed = parse_static(source);
        let range = only_error(&parsed, SyntaxErrorKind::EtsPackagePrefixed);
        assert_eq!(range, span(package_start, package_start + 7), "{source:?}");
        assert_eq!(
            parsed.errors[0].message,
            "A package declaration cannot have decorators, export or modifiers in static ETS"
        );
        let package = nested_package_items(&parsed.module.items)
            .into_iter()
            .next()
            .expect("the malformed declaration is still recorded for recovery");
        assert_eq!(package.kind, ItemKind::Package);
        assert!(
            !package.is_export,
            "a package declaration is never exported: {source:?}"
        );
        assert!(
            package.decorators.is_empty(),
            "a package declaration carries no decorators: {source:?}"
        );
        assert_lossless(source, &parsed);
    }
}

#[test]
fn a_private_package_name_is_rejected() {
    let source = "package #x;\n";
    let parsed = parse_static(source);
    let range = only_error(&parsed, SyntaxErrorKind::IdentifierExpected);
    assert_eq!(range, span(8, 10));
    let package = nested_package_items(&parsed.module.items)
        .into_iter()
        .next()
        .expect("the malformed declaration is recorded");
    assert_eq!(package.kind, ItemKind::Package);
    assert_eq!(package.name, None);
    assert_eq!(package.range, span(0, 11));
    assert_lossless(source, &parsed);
}

#[test]
fn ordinary_arkts_does_not_treat_package_as_a_declaration() {
    let source = "package a.b;\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert!(
        parsed
            .module
            .items
            .iter()
            .all(|item| item.kind != ItemKind::Package),
        "the static declaration kind must not appear"
    );
    assert!(
        node_spans(&parsed.green, SyntaxKind::PackageDeclaration).is_empty(),
        "the static declaration node must not appear"
    );
    assert!(
        !parsed.errors.is_empty(),
        "ArkTS 1.1 reads `package` as an ordinary identifier expression"
    );
    assert_lossless(source, &parsed);
}

// ---------------------------------------------------------------------------
// native / final modifiers
// ---------------------------------------------------------------------------

#[test]
fn static_mode_reads_native_and_final_as_modifiers() {
    let source = "final class A {}\nnative function f(): void;\nclass B { final m(): void {} native x: int = 1 }\n";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(source, &parsed);
    let kinds: Vec<_> = parsed.module.items.iter().map(|item| item.kind).collect();
    assert_eq!(
        kinds,
        [ItemKind::Class, ItemKind::Function, ItemKind::Class]
    );
    assert_eq!(parsed.module.items[2].members[0].name.as_deref(), Some("m"));
    assert_eq!(parsed.module.items[2].members[1].name.as_deref(), Some("x"));
}

#[test]
fn native_and_final_remain_identifiers_when_no_member_head_follows() {
    let source = "let final = 1;\nlet native = 2;\nnative = 3;\nfinal = 4;\n";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_eq!(parsed.module.items[0].kind, ItemKind::Let);
    assert_eq!(parsed.module.items[0].name.as_deref(), Some("final"));
    assert_eq!(parsed.module.items[1].kind, ItemKind::Let);
    assert_eq!(parsed.module.items[1].name.as_deref(), Some("native"));
    assert_eq!(parsed.module.items[2].kind, ItemKind::Statement);
    assert_eq!(parsed.module.items[3].kind, ItemKind::Statement);
}

#[test]
fn a_native_class_modifier_is_reported_on_the_modifier_token() {
    for (source, range, message) in [
        (
            "native class A {}\n",
            span(0, 6),
            "The 'native' modifier is not allowed on a class in static ETS",
        ),
        (
            "static class A {}\n",
            span(0, 6),
            "The 'static' modifier is not allowed on a class in static ETS",
        ),
    ] {
        let parsed = parse_static(source);
        let reported = only_error(&parsed, SyntaxErrorKind::EtsModifierNotAllowed);
        assert_eq!(reported, range, "{source:?}");
        assert_eq!(parsed.errors[0].message, message);
        assert_eq!(parsed.module.items[0].kind, ItemKind::Class);
        assert_lossless(source, &parsed);
    }
}

#[test]
fn a_native_method_declaration_without_a_body_is_accepted() {
    let source = "class C { native m(): void; }\n";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_eq!(parsed.module.items[0].members[0].name.as_deref(), Some("m"));
}

#[test]
fn ordinary_modes_keep_native_and_final_as_expression_identifiers() {
    for source in ["final class A {}\n", "native class A {}\n"] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        assert!(
            !parsed.errors.is_empty(),
            "ArkTS 1.1 does not read the leading word as a modifier: {source:?}"
        );
        assert!(
            parsed
                .errors
                .iter()
                .all(|error| error.kind != Some(SyntaxErrorKind::EtsModifierNotAllowed)),
            "the static-only diagnostic must not appear"
        );
        let first = &parsed.module.items[0];
        assert_eq!(
            first.kind,
            ItemKind::Statement,
            "the word stays an expression statement"
        );
    }
}

// ---------------------------------------------------------------------------
// Enum underlying types
// ---------------------------------------------------------------------------

#[test]
fn a_static_enum_reads_its_underlying_type_annotation() {
    let source = "enum E: byte { A, B }\nenum F: string { A = \"x\", B = \"y\" }\n";
    let parsed = parse_static(source);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(source, &parsed);
    let spans = node_spans(&parsed.green, SyntaxKind::EnumUnderlyingType);
    assert_eq!(spans.len(), 2, "{spans:?}");
    assert_eq!(spans[0], span(6, 12));
    assert_eq!(&source[6..12], ": byte");
    let second_start = source.find("enum F").unwrap();
    assert_eq!(
        spans[1],
        span((second_start + 6) as u32, (second_start + 14) as u32)
    );
    assert_eq!(&source[second_start + 6..second_start + 14], ": string");
}

#[test]
fn an_unsupported_enum_underlying_type_is_reported_on_the_annotation() {
    for (source, expected) in [
        ("enum E: Float { A }\n", (6, 13)),
        ("enum E: Array<int> { A }\n", (6, 18)),
    ] {
        let parsed = parse_static(source);
        let range = only_error(&parsed, SyntaxErrorKind::EtsEnumUnderlyingType);
        assert_eq!(range, span(expected.0, expected.1), "{source:?}");
        assert_eq!(
            parsed.errors[0].message,
            "This enum underlying type is not supported in static ETS"
        );
    }
}

#[test]
fn enum_underlying_types_ignore_comments_and_whitespace() {
    for ty in ["byte", "char", "short", "int", "long"] {
        for source in [
            format!("enum E: /* c */ {ty} {{ A }}\n"),
            format!("enum E:\n// c\n{ty} {{ A }}\n"),
            format!("enum E:\n  {ty} {{ A }}\n"),
        ] {
            let parsed = parse_static(&source);
            assert!(
                parsed.errors.is_empty(),
                "{source:?} must read {ty} through trivia: {:#?}",
                parsed.errors
            );
            let spans = node_spans(&parsed.green, SyntaxKind::EnumUnderlyingType);
            assert_eq!(spans.len(), 1);
            assert!(
                text_at(&source, spans[0]).contains(ty),
                "{source:?}: the annotation span covers the type name"
            );
        }
    }
    for ty in ["float", "double", "string", "number"] {
        for source in [
            format!("enum E: /* c */ {ty} {{ A = 1 }}\n"),
            format!("enum E:\n// c\n{ty} {{ A = 1 }}\n"),
            format!("enum E:\n  {ty} {{ A = 1 }}\n"),
        ] {
            let parsed = parse_static(&source);
            assert!(parsed.errors.is_empty(), "{source:?}: {:#?}", parsed.errors);
        }
        for missing in [
            format!("enum E: /* c */ {ty} {{ A }}\n"),
            format!("enum E:\n// c\n{ty} {{ A }}\n"),
            format!("enum E:\n  {ty} {{ A }}\n"),
        ] {
            let parsed = parse_static(&missing);
            let range = only_error(&parsed, SyntaxErrorKind::EtsEnumMemberInitializerRequired);
            assert_eq!(text_at(&missing, range), "A", "{missing:?}");
        }
    }
}

#[test]
fn non_integer_enum_members_need_initializers() {
    let source = "enum E: double { A, B = 1.0 }\n";
    let parsed = parse_static(source);
    let range = only_error(&parsed, SyntaxErrorKind::EtsEnumMemberInitializerRequired);
    assert_eq!(range, span(17, 18), "member A");

    let source = "enum E { A = \"x\", B }\n";
    let parsed = parse_static(source);
    let range = only_error(&parsed, SyntaxErrorKind::EtsEnumMemberInitializerRequired);
    assert_eq!(range, span(18, 19), "member B");

    let source = "enum E: long { A, B }\n";
    let parsed = parse_static(source);
    assert!(
        parsed.errors.is_empty(),
        "an integer enum needs no initializers: {:#?}",
        parsed.errors
    );
}

#[test]
fn ordinary_enum_syntax_is_unchanged_in_arkts() {
    let source = "enum E: int { A }\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert!(
        !parsed.errors.is_empty(),
        "ArkTS 1.1 has no enum underlying type"
    );
    assert!(
        node_spans(&parsed.green, SyntaxKind::EnumUnderlyingType).is_empty(),
        "the static-only node must not appear"
    );
    assert_eq!(
        parsed.module.items[0].kind,
        ItemKind::Enum,
        "the enum still parses up to the name"
    );
    assert_eq!(parsed.module.items[0].range, span(0, 6));
}

// ---------------------------------------------------------------------------
// Mode isolation
// ---------------------------------------------------------------------------

#[test]
fn static_only_forms_do_not_leak_into_typescript_or_javascript() {
    for config in [ParseConfig::typescript(), ParseConfig::javascript()] {
        for source in [
            "package a.b;\n",
            "final class A {}\n",
            "native function f(): void;\n",
            "enum E: int { A }\n",
            "let ch: char = c'a';\n",
            "let value: float = 1.25f;\n",
        ] {
            let parsed = parse_with_config(source, config);
            assert!(
                !parsed.errors.is_empty(),
                "{config:?} must not accept {source:?}"
            );
            assert!(
                !parsed.green.contains_node(SyntaxKind::PackageDeclaration)
                    && !parsed.green.contains_node(SyntaxKind::EnumUnderlyingType),
                "{config:?} must not produce a static-only node for {source:?}"
            );
            assert!(
                !parsed.green.tokens().iter().any(|token| {
                    token.kind() == SyntaxKind::Token(arkts_syntax::TokenKind::Char)
                }),
                "{config:?} must not produce a character token for {source:?}"
            );
            assert_lossless(source, &parsed);
        }
    }
}

#[test]
fn the_two_modes_are_distinct_parses_of_the_same_text() {
    let source = "enum E: byte { A }\nlet ch: char = c'a';\nlet value: float = 1.25f;\n";
    let static_parsed = parse_static(source);
    let arkts_parsed = parse_with_config(source, ParseConfig::arkts());
    assert!(
        static_parsed.errors.is_empty(),
        "{:#?}",
        static_parsed.errors
    );
    assert!(!arkts_parsed.errors.is_empty());
    assert_ne!(
        static_parsed.green, arkts_parsed.green,
        "the same text has two different trees, one per explicit mode"
    );
}

// ---------------------------------------------------------------------------
// Sample sources
// ---------------------------------------------------------------------------

const CHARACTERS: &str = "\
let chars: char[] = [c'a', c'\\n', c'\\x41', c'\\u0041'];\n\
";
const CHARACTER_ESCAPES: &str = "\
let tab: char = c'\\t';\n\
let quote: char = c'\\'';\n\
";
const PACKAGE_LEVEL: &str = "\
package example.sample;\n\
\n\
export class Sample {\n\
  value: int = 1;\n\
}\n\
\n\
function main(): void {\n\
  let sample = new Sample();\n\
}\n\
";
const NATIVE_FUNCTION_BODY: &str = "\
native function foo(): void {\n\
}\n\
";
const LITERALS: &str = "\
let character: char = c'a';\n\
let value: float = 1.25f;\n\
";
const DECLARATIONS: &str = "\
package example.sample;\n\
\n\
final class A {}\n\
\n\
native function f(): void;\n\
\n\
enum Color: int { Red, Green }\n\
";

#[test]
fn character_literal_samples_parse_cleanly() {
    for (name, source) in [("characters", CHARACTERS), ("escapes", CHARACTER_ESCAPES)] {
        let parsed = parse_static(source);
        assert!(
            parsed.errors.is_empty(),
            "{name} must parse cleanly in static ETS: {:#?}",
            parsed.errors
        );
        assert_lossless(source, &parsed);
    }
}

#[test]
fn a_package_level_sample_records_its_package_declaration() {
    let parsed = parse_static(PACKAGE_LEVEL);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(PACKAGE_LEVEL, &parsed);
    let package = &parsed.module.items[0];
    assert_eq!(package.kind, ItemKind::Package);
    assert_eq!(package.name.as_deref(), Some("example.sample"));
    let spans = node_spans(&parsed.green, SyntaxKind::PackageDeclaration);
    assert_eq!(
        spans,
        [span(0, 23)],
        "the first declaration is the package statement"
    );
}

#[test]
fn a_native_function_body_parses_as_syntax() {
    // A native function body is a semantic error. The syntax layer records
    // the body rather than inventing a syntax diagnostic.
    let parsed = parse_static(NATIVE_FUNCTION_BODY);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(NATIVE_FUNCTION_BODY, &parsed);
    let function = parsed
        .module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Function)
        .expect("the sample declares a function");
    assert_eq!(function.name.as_deref(), Some("foo"));
    assert!(
        function.body_range.is_some(),
        "the native declaration's body is part of the parsed syntax"
    );
}

#[test]
fn literal_samples_keep_character_and_float_spellings() {
    let parsed = parse_static(LITERALS);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(LITERALS, &parsed);
    let tokens = ranged_tokens(LITERALS, static_mode());
    assert!(
        tokens
            .iter()
            .any(|(kind, _, text)| *kind == arkts_syntax::TokenKind::Char && text == "c'a'")
    );
    assert!(
        tokens
            .iter()
            .any(|(kind, _, text)| *kind == arkts_syntax::TokenKind::Number && text == "1.25f")
    );
}

#[test]
fn declaration_samples_record_every_static_node() {
    let parsed = parse_static(DECLARATIONS);
    assert!(parsed.errors.is_empty(), "{:#?}", parsed.errors);
    assert_lossless(DECLARATIONS, &parsed);
    assert_eq!(parsed.module.items[0].kind, ItemKind::Package);
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.kind == ItemKind::Class && item.name.as_deref() == Some("A"))
    );
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.kind == ItemKind::Function && item.name.as_deref() == Some("f"))
    );
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.kind == ItemKind::Enum && item.name.as_deref() == Some("Color"))
    );
    let underlying = node_spans(&parsed.green, SyntaxKind::EnumUnderlyingType);
    assert_eq!(underlying.len(), 1);
    assert_eq!(
        &DECLARATIONS[usize::from(underlying[0].start())..usize::from(underlying[0].end())],
        ": int"
    );
}

#[test]
fn the_lexer_mode_entry_matches_the_parser_mode() {
    let source = "let ch: char = c'a';\n";
    let lexed = lex_with_mode(source, LanguageMode::EtsStatic);
    assert!(lexed.errors.is_empty(), "{:#?}", lexed.errors);
    let lexed_chars: Vec<_> = lexed
        .tokens
        .iter()
        .filter(|token| token.kind == arkts_syntax::TokenKind::Char)
        .map(|token| token.range)
        .collect();
    let parsed_chars: Vec<_> = ranged_tokens(source, static_mode())
        .into_iter()
        .filter(|(kind, _, _)| *kind == arkts_syntax::TokenKind::Char)
        .map(|(_, range, _)| range)
        .collect();
    assert_eq!(lexed_chars, parsed_chars);
    assert_eq!(parsed_chars.len(), 1);
    assert_eq!(parsed_chars[0], span(15, 19));
}
