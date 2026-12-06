//! Behavioural contract for the lossless XML backend.
//!
//! Every case here is hermetic: no DevEco, no SDK, no network and no IO. The
//! committed oracle coverage lives in `xml_corpus.rs`; this file pins the
//! individual layout, preservation, failure and budget rules.

use hapx_format::xml::{
    XmlDocument, XmlFormatError, XmlParseErrorKind, XmlTokenKind, default_options, format,
};
use hapx_format::{FormatBudget, FormatOptions, IndentStyle, LineEnding};

fn budget() -> FormatBudget {
    FormatBudget::default()
}

fn render(input: &str) -> String {
    let rendered = format(input.as_bytes(), &default_options(), budget())
        .unwrap_or_else(|error| panic!("format failed: {error}\ninput: {input:?}"));
    rendered.text
}

fn assert_format(input: &str, expected: &str) {
    let output = render(input);
    assert_eq!(output, expected, "input: {input:?}");

    let second = render(&output);
    assert_eq!(second, output, "format is not idempotent: {input:?}");
    assert!(
        !format(output.as_bytes(), &default_options(), budget())
            .expect("second render")
            .changed,
        "formatted output should compare equal to itself: {input:?}"
    );

    let first = XmlDocument::parse(input).expect("input parses");
    let parsed_again = XmlDocument::parse(&output).expect("candidate parses");
    assert_eq!(
        first.fingerprint(),
        parsed_again.fingerprint(),
        "fingerprint changed for {input:?}"
    );
}

#[test]
fn element_only_children_are_indented_with_four_spaces() {
    assert_format(
        "<resources><string name=\"a\">Hello</string><color name=\"c\">#fff</color></resources>\n",
        "<resources>\n    <string name=\"a\">Hello</string>\n    <color name=\"c\">#fff</color>\n</resources>\n",
    );
}

#[test]
fn nested_element_only_content_nests_indentation() {
    assert_format(
        "<a><b><c/></b></a>\n",
        "<a>\n    <b>\n        <c/>\n    </b>\n</a>\n",
    );
}

#[test]
fn empty_document_stays_empty() {
    assert_format("", "");
}

#[test]
fn empty_elements_and_self_closing_spelling_are_preserved() {
    assert_format("<a></a>\n", "<a></a>\n");
    assert_format(
        "<resources><item name=\"a\"/><item name=\"b\" /></resources>\n",
        "<resources>\n    <item name=\"a\"/>\n    <item name=\"b\" />\n</resources>\n",
    );
}

#[test]
fn namespace_prefixes_and_attributes_are_untouched() {
    assert_format(
        "<root xmlns:h=\"http://example.com/h\"><h:item h:attr=\"v\">text</h:item></root>\n",
        "<root xmlns:h=\"http://example.com/h\">\n    <h:item h:attr=\"v\">text</h:item>\n</root>\n",
    );
}

#[test]
fn declaration_doctype_and_processing_instructions_keep_the_prolog() {
    assert_format(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<!DOCTYPE resources [<!ELEMENT resources (string)*><!ELEMENT string (#PCDATA)>]>\n<?xml-stylesheet type=\"text/xsl\" href=\"style.xsl\"?>\n<resources><string name=\"a\">Hello</string></resources>\n",
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<!DOCTYPE resources [<!ELEMENT resources (string)*><!ELEMENT string (#PCDATA)>]>\n<?xml-stylesheet type=\"text/xsl\" href=\"style.xsl\"?>\n<resources>\n    <string name=\"a\">Hello</string>\n</resources>\n",
    );
}

#[test]
fn comments_attach_to_the_preceding_line_like_the_deveco_corpus() {
    assert_format(
        "<resources><!-- top --><string name=\"a\">Hello</string><!-- inner --></resources>\n",
        "<resources><!-- top -->\n    <string name=\"a\">Hello</string><!-- inner -->\n</resources>\n",
    );
}

#[test]
fn cdata_and_entity_spelling_are_preserved() {
    assert_format(
        "<resources><string name=\"a\"><![CDATA[<b>raw & text</b>]]></string><string name=\"b\">&lt;tag&gt; &amp; &#169; &quot;</string></resources>\n",
        "<resources>\n    <string name=\"a\"><![CDATA[<b>raw & text</b>]]></string>\n    <string name=\"b\">&lt;tag&gt; &amp; &#169; &quot;</string>\n</resources>\n",
    );
}

#[test]
fn mixed_content_text_bytes_are_byte_identical() {
    let input = "<resources><string name=\"a\">Hello <b>bold</b> world</string></resources>\n";
    let expected =
        "<resources>\n    <string name=\"a\">Hello <b>bold</b> world</string>\n</resources>\n";
    assert_format(input, expected);
    assert!(
        render(input).contains("<string name=\"a\">Hello <b>bold</b> world</string>"),
        "the mixed-content element must be emitted verbatim"
    );
}

#[test]
fn nested_mixed_content_keeps_the_tail_text() {
    assert_format(
        "<resources><string name=\"a\"><b>bold</b>tail</string></resources>\n",
        "<resources>\n    <string name=\"a\"><b>bold</b>tail</string>\n</resources>\n",
    );
}

#[test]
fn xml_space_preserve_keeps_the_subtree_verbatim() {
    assert_format(
        "<resources><string name=\"a\" xml:space=\"preserve\">  keep   this  </string></resources>\n",
        "<resources>\n    <string name=\"a\" xml:space=\"preserve\">  keep   this  </string>\n</resources>\n",
    );
    assert_format(
        "<a xml:space=\"preserve\"><b>  x  </b><c/></a>\n",
        "<a xml:space=\"preserve\"><b>  x  </b><c/></a>\n",
    );
    assert_format(
        "<a xml:space=\"default\"><b>  x  </b></a>\n",
        "<a xml:space=\"default\">\n    <b>  x  </b>\n</a>\n",
    );
}

#[test]
fn crlf_is_preserved_in_generated_layout() {
    assert_format(
        "<resources>\r\n<string name=\"a\">Hello</string>\r\n</resources>\r\n",
        "<resources>\r\n    <string name=\"a\">Hello</string>\r\n</resources>\r\n",
    );
}

#[test]
fn utf8_bom_is_preserved() {
    assert_format(
        "\u{feff}<resources><string name=\"a\">Hello</string></resources>\n",
        "\u{feff}<resources>\n    <string name=\"a\">Hello</string>\n</resources>\n",
    );
    assert_format(
        "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?><a/>\n",
        "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<a/>\n",
    );
}

#[test]
fn unicode_text_and_names_are_preserved() {
    assert_format(
        "<resources><string name=\"你好\">世界 😀</string></resources>\n",
        "<resources>\n    <string name=\"你好\">世界 😀</string>\n</resources>\n",
    );
}

#[test]
fn a_missing_final_newline_is_preserved() {
    assert_format(
        "<resources><string name=\"a\">x</string></resources>",
        "<resources>\n    <string name=\"a\">x</string>\n</resources>",
    );
}

#[test]
fn final_newline_presence_comes_from_the_input_not_the_option() {
    let options = FormatOptions {
        final_newline: false,
        ..default_options()
    };
    let with = format(b"<a><b/></a>\n", &options, budget())
        .expect("format")
        .text;
    assert_eq!(with, "<a>\n    <b/>\n</a>\n");

    let without = format(b"<a><b/></a>", &options, budget())
        .expect("format")
        .text;
    assert_eq!(without, "<a>\n    <b/>\n</a>");
}

#[test]
fn indentation_style_options_are_honoured() {
    let tabs = FormatOptions {
        indent_style: IndentStyle::Tabs,
        ..default_options()
    };
    let output = format(b"<a><b/></a>\n", &tabs, budget())
        .expect("format")
        .text;
    assert_eq!(output, "<a>\n\t<b/>\n</a>\n");
}

#[test]
fn a_document_without_newlines_uses_the_configured_line_ending() {
    let options = FormatOptions {
        line_ending: LineEnding::Crlf,
        ..default_options()
    };
    let output = format(b"<a><b/></a>", &options, budget())
        .expect("format")
        .text;
    assert_eq!(output, "<a>\r\n    <b/>\r\n</a>");
}

#[test]
fn a_text_only_element_that_would_exceed_the_line_width_breaks_its_text() {
    // The committed `xml/boundary_deep` sample fixes this rule: at 29 levels
    // of four-space indentation the flat `<a>x</a>` would be 124 columns, so
    // the text moves to its own line and the closing tag follows.
    let mut input = String::new();
    for _ in 0..30 {
        input.push_str("<a>");
    }
    input.push('x');
    for _ in 0..30 {
        input.push_str("</a>");
    }
    input.push('\n');

    let mut expected = String::new();
    for depth in 0..30 {
        expected.push_str(&" ".repeat(depth * 4));
        expected.push_str("<a>\n");
    }
    expected.push_str(&" ".repeat(120));
    expected.push_str("x\n");
    for depth in (0..30).rev() {
        expected.push_str(&" ".repeat(depth * 4));
        expected.push_str("</a>\n");
    }
    assert_format(&input, &expected);
}

#[test]
fn long_mixed_content_is_never_reflowed() {
    let text = "x".repeat(200);
    let input =
        format!("<resources><string name=\"a\">before <b>{text}</b> after</string></resources>\n");
    let expected = format!(
        "<resources>\n    <string name=\"a\">before <b>{text}</b> after</string>\n</resources>\n"
    );
    assert_format(&input, &expected);
}

#[test]
fn the_token_model_is_lossless() {
    let source =
        "<?xml version=\"1.0\"?><!--c--><!DOCTYPE a><a x='1'>t&amp;u<![CDATA[c]]><?pi?></a>\n";
    let document = XmlDocument::parse(source).expect("parse");
    let kinds: Vec<XmlTokenKind> = document.tokens().iter().map(|token| token.kind()).collect();
    assert_eq!(
        kinds,
        vec![
            XmlTokenKind::Declaration,
            XmlTokenKind::Comment,
            XmlTokenKind::Doctype,
            XmlTokenKind::StartTag,
            XmlTokenKind::Text,
            XmlTokenKind::Entity,
            XmlTokenKind::Text,
            XmlTokenKind::Cdata,
            XmlTokenKind::ProcessingInstruction,
            XmlTokenKind::EndTag,
            XmlTokenKind::Text,
        ]
    );
    for token in document.tokens() {
        assert!(
            source.contains(token.raw(&document)),
            "every token must expose its exact source spelling"
        );
    }
    assert_eq!(document.tokens()[3].raw(&document), "<a x='1'>");
    assert_eq!(document.tokens()[5].raw(&document), "&amp;");
    assert!(!document.has_bom());
    assert_eq!(document.element_count(), 1);
    assert_eq!(document.max_depth(), 1);
}

#[test]
fn fingerprints_ignore_only_element_only_whitespace() {
    let compact = XmlDocument::parse("<a><b/></a>").expect("parse");
    let pretty = XmlDocument::parse("<a>\n    <b/>\n</a>\n").expect("parse");
    assert_eq!(compact.fingerprint(), pretty.fingerprint());

    let changed_text = XmlDocument::parse("<a><b>x</b></a>").expect("parse");
    let changed_text_again = XmlDocument::parse("<a><b>y</b></a>").expect("parse");
    assert_ne!(changed_text.fingerprint(), changed_text_again.fingerprint());

    let changed_attribute = XmlDocument::parse("<a x='1'/>").expect("parse");
    let reordered_attribute = XmlDocument::parse("<a y='1'/>").expect("parse");
    assert_ne!(
        changed_attribute.fingerprint(),
        reordered_attribute.fingerprint()
    );

    let mixed_spaces = XmlDocument::parse("<a> x </a>").expect("parse");
    let mixed_spaces_again = XmlDocument::parse("<a>  x  </a>").expect("parse");
    assert_ne!(mixed_spaces.fingerprint(), mixed_spaces_again.fingerprint());
}

#[test]
fn numeric_character_references_are_strict() {
    for input in [
        "<a>&#+65;</a>",
        "<a>&#x+41;</a>",
        "<a>&#X41;</a>",
        "<a>&#;</a>",
        "<a>&#x;</a>",
        "<a>&#xZZ;</a>",
        "<a>&#0;</a>",
        "<a>&#x110000;</a>",
        "<a>&#999999999999999999999;</a>",
        "<a x=\"&#+65;\"/>",
    ] {
        let error = format(input.as_bytes(), &default_options(), budget())
            .expect_err("a malformed character reference must not format");
        assert!(
            matches!(
                error,
                XmlFormatError::Parse(error) if error.kind() == XmlParseErrorKind::MalformedEntity
            ),
            "unexpected error for {input:?}: {error:?}"
        );
    }
    for input in [
        "<a>&#65;&#x41;&#x1F600;&#9;</a>\n",
        "<a x=\"&#65;\"/>\n",
        "<a x=\"&#x41;\"/>\n",
    ] {
        format(input.as_bytes(), &default_options(), budget())
            .unwrap_or_else(|error| panic!("valid reference {input:?}: {error}"));
    }
}

#[test]
fn xml_declaration_pseudo_attributes_are_strict() {
    let malformed = [
        "<?xml version=\"1.0\" encoding=ISO-8859-1?><a/>",
        "<?xml version=\"1.0\" ENCODING=\"utf-16\"?><a/>",
        "<?xml encoding=\"utf-8\"?><a/>",
        "<?xml version=\"1.0\" standalone=\"maybe\"?><a/>",
        "<?xml version=\"1.0\" bogus=\"x\"?><a/>",
        "<?xml version=\"1.1\"?><a/>",
        "<?xml version=\"1.0\" encoding=\"utf-8\" encoding=\"utf-8\"?><a/>",
        "<?xml version=\"1.0\" standalone=\"yes\" encoding=\"utf-8\"?><a/>",
        "<?xml version=\"1.0\"version=\"1.0\"?><a/>",
        "<?xml?><a/>",
    ];
    for input in malformed {
        let error = format(input.as_bytes(), &default_options(), budget())
            .expect_err("a malformed declaration must not format");
        assert!(
            matches!(
                error,
                XmlFormatError::Parse(error)
                    if error.kind() == XmlParseErrorKind::MalformedDeclaration
            ),
            "unexpected error for {input:?}: {error:?}"
        );
    }

    for input in [
        "<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?><a/>",
        "<?xml version=\"1.0\" encoding=\"utf8\"?><a/>",
    ] {
        let error = format(input.as_bytes(), &default_options(), budget())
            .expect_err("a non-UTF-8 declaration must not format");
        assert!(
            matches!(
                error,
                XmlFormatError::Parse(error)
                    if error.kind() == XmlParseErrorKind::UnsupportedEncoding
            ),
            "unexpected error for {input:?}: {error:?}"
        );
    }

    for input in [
        "<?xml version=\"1.0\"?><a/>\n",
        "<?xml version='1.0' encoding='UTF-8' standalone='yes'?><a/>\n",
        "<?xml version=\"1.0\" standalone=\"no\"?><a/>\n",
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><a/>\n",
    ] {
        format(input.as_bytes(), &default_options(), budget())
            .unwrap_or_else(|error| panic!("valid declaration {input:?}: {error}"));
    }
}

#[test]
fn shallow_long_text_is_not_reflowed() {
    // The only corpus-backed text reflow is the one-column `boundary_deep`
    // shape. A real long string value must keep its text bytes.
    let text = "z".repeat(91);
    let input = format!("<resources><string name=\"a\">{text}</string></resources>\n");
    let expected = format!("<resources>\n    <string name=\"a\">{text}</string>\n</resources>\n");
    assert_format(&input, &expected);
}

#[test]
fn deep_long_text_is_not_reflowed() {
    let text = "z".repeat(91);
    let mut input = String::new();
    for _ in 0..5 {
        input.push_str("<a>");
    }
    input.push_str(&format!("<string name=\"a\">{text}</string>"));
    for _ in 0..5 {
        input.push_str("</a>");
    }
    input.push('\n');

    let mut expected = String::new();
    for depth in 0..5 {
        expected.push_str(&" ".repeat(depth * 4));
        expected.push_str("<a>\n");
    }
    expected.push_str(&" ".repeat(20));
    expected.push_str(&format!("<string name=\"a\">{text}</string>\n"));
    for depth in (0..5).rev() {
        expected.push_str(&" ".repeat(depth * 4));
        expected.push_str("</a>\n");
    }
    assert_format(&input, &expected);
}

#[test]
fn malformed_input_fails_closed_without_a_candidate() {
    let malformed = [
        "<resources><string name=\"a\" broken>Hello</string></resources>",
        "<resources><string name=\"a\">Hello</resources>",
        "<resources><string name=\"a\">&undefined;</string></resources>",
        "<!DOCTYPE resources [<!ENTITY xxe SYSTEM \"file:///dev/null\">]><resources><string name=\"a\">&xxe;</string></resources>",
        "<a x=\"1\" x=\"2\"/>",
        "<a><!-- unterminated</a>",
        "<a><![CDATA[unterminated</a>",
        "<a></b>",
        "<a/>trailing",
        "<a/><b/>",
        "   ",
        "<a x=1/>",
        "<?xml version=\"1.0\" encoding=\"utf-16\"?><a/>",
        "<a>\u{0}</a>",
    ];
    for input in malformed {
        let error = format(input.as_bytes(), &default_options(), budget())
            .expect_err("malformed XML must not produce a candidate");
        assert!(
            !error.to_string().is_empty(),
            "the failure must be locatable for {input:?}"
        );
    }
}

#[test]
fn invalid_utf8_fails_closed() {
    let error = format(
        &[b'<', b'a', b'>', 0xFF, b'<', b'/', b'a', b'>'],
        &default_options(),
        budget(),
    )
    .expect_err("invalid UTF-8 must be rejected");
    assert!(matches!(error, XmlFormatError::InvalidUtf8 { .. }));
}

#[test]
fn lone_carriage_returns_and_mixed_line_endings_fail_closed() {
    let lone = format(b"<a>\r</a>", &default_options(), budget()).expect_err("lone CR");
    assert!(matches!(
        lone,
        XmlFormatError::Parse(error) if error.kind() == XmlParseErrorKind::LoneCarriageReturn
    ));

    let mixed = format(b"<a>\r\n</a>\n", &default_options(), budget()).expect_err("mixed");
    assert!(matches!(
        mixed,
        XmlFormatError::Parse(error) if error.kind() == XmlParseErrorKind::MixedLineEndings
    ));
}

#[test]
fn budget_failures_produce_no_candidate() {
    let source = b"<resources><string name=\"a\">Hello</string></resources>";
    let cases = [
        FormatBudget {
            max_input_bytes: 4,
            ..FormatBudget::default()
        },
        FormatBudget {
            max_output_bytes: 4,
            ..FormatBudget::default()
        },
        FormatBudget {
            max_doc_nodes: 1,
            ..FormatBudget::default()
        },
        FormatBudget {
            max_nesting_depth: 1,
            ..FormatBudget::default()
        },
    ];
    for budget in cases {
        let error = format(source, &default_options(), budget)
            .expect_err("a budget must produce no candidate");
        assert!(matches!(error, XmlFormatError::Render(_)));
    }
}

#[test]
fn the_xml_backend_has_no_io_or_external_parser_dependency() {
    let sources = [
        include_str!("../src/xml/mod.rs"),
        include_str!("../src/xml/syntax.rs"),
        include_str!("../src/xml/render.rs"),
        include_str!("../src/xml/fingerprint.rs"),
    ];
    for source in sources {
        for forbidden in [
            "std::fs",
            "std::net",
            "std::process",
            "File::",
            "Command::",
            "TcpStream",
            "quick_xml",
        ] {
            assert!(
                !source.contains(forbidden),
                "the XML backend must stay IO-free and dependency-free: found {forbidden}"
            );
        }
    }
    let manifest = include_str!("../Cargo.toml");
    assert!(
        !manifest.lines().any(|line| line.trim() == "[dependencies]"),
        "hapx-format has no runtime dependencies"
    );
}
