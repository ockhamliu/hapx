//! UTF-16 correctness at the LSP edge (channel C deliverable 7).
//!
//! Every range the configuration/resource pipeline answers in is a UTF-8 byte
//! range; the LSP edge must project it through the document's line index. The
//! expectations here are computed **by hand**, with an independent scanner that
//! counts UTF-16 code units and treats CRLF as one line terminator — not by
//! calling the production conversion a second time.

#[path = "../../support/configuration.rs"]
mod support;

use arkts_lsp::features::{config, resource};
use arkts_lsp::text::Document;

/// `(line, character)` of a byte offset, in UTF-16 code units, treating `\n`
/// (and the `\n` of a CRLF pair) as the line break. Independent of
/// `LineIndex`.
fn utf16_position(text: &str, byte: usize) -> (u32, u32) {
    let mut line = 0u32;
    let mut character = 0u32;
    for (index, ch) in text.char_indices() {
        if index >= byte {
            break;
        }
        match ch {
            '\n' => {
                line += 1;
                character = 0;
            }
            '\r' => {}
            _ => character += ch.len_utf16() as u32,
        }
    }
    (line, character)
}

/// The four numbers of an LSP range.
fn numbers(range: lsp_types::Range) -> (u32, u32, u32, u32) {
    (
        range.start.line,
        range.start.character,
        range.end.line,
        range.end.character,
    )
}

/// A config document with CJK, an emoji and CRLF: the schema diagnostic's LSP
/// range is the UTF-16-correct one.
#[test]
fn a_config_diagnostic_range_is_utf16_correct_across_cjk_emoji_and_crlf() {
    let io = support::io();
    let mut host = support::host(io);
    let uri = "file:///c/routing/entry/build-profile.json5";
    // Byte offsets: `{`0 CRLF1-2 `"`3 🦀4-7 key8-10 `"`11 `:`12 ` `13 `1`14 CRLF...
    let text = "{\r\n  \"🦀key\": 1\r\n}\r\n";
    host.open_document(Document::from_lsp(uri, "json5", 1, text));
    let snapshot = host.snapshot();

    let report = config::config_pull_diagnostics(&snapshot, uri).expect("a configuration report");
    let diagnostic = report
        .items
        .iter()
        .find(|item| {
            matches!(
                &item.code,
                Some(lsp_types::NumberOrString::String(code)) if code == "schema-additional-property"
            )
        })
        .unwrap_or_else(|| panic!("the unknown-key diagnostic: {:?}", report.items));

    // Hand-computed: the key token `"🦀key"` starts after two spaces on line 1
    // (character 2), and the emoji is one code point but two UTF-16 code units,
    // so the quoted key spans characters 2..9 (bytes would be 5..14).
    let key_start = text.find("\"🦀key\"").expect("the key");
    let key_end = key_start + "\"🦀key\"".len();
    let expected = {
        let (line, start) = utf16_position(text, key_start);
        let (end_line, end) = utf16_position(text, key_end);
        (line, start, end_line, end)
    };
    assert_eq!(expected, (1, 2, 1, 9), "the hand-computed expectation");
    assert_eq!(numbers(diagnostic.range), expected);

    // The same text on a line whose *terminator* is CRLF: the next line's
    // positions do not inherit the `\r`.
    let closing = text.rfind('}').expect("the closing brace");
    let (line, character) = utf16_position(text, closing);
    assert_eq!((line, character), (2, 0));
}

/// An ETS `$r` hover range in a document with CJK and emoji: the LSP range is
/// the literal's own UTF-16 span.
#[test]
fn an_ets_dollar_r_range_is_utf16_correct_across_cjk_emoji_and_crlf() {
    let io = support::io();
    let mut host = support::host(io);
    let uri = "file:///c/routing/entry/src/main/ets/pages/Index.ets";
    let text = "const 名 = \"🦀\";\r\nconst title = $r('app.string.app_name');\r\n";
    host.open_document(Document::from_lsp(uri, "ets", 1, text));
    let snapshot = host.snapshot();

    let literal_start = text.find("'app.string.app_name'").expect("the literal");
    let literal_end = literal_start + "'app.string.app_name'".len();
    let expected = {
        let (line, start) = utf16_position(text, literal_start);
        let (end_line, end) = utf16_position(text, literal_end);
        (line, start, end_line, end)
    };
    // Line 0 holds `名` (1 unit) and `🦀` (2 units); line 1 is pure ASCII, so
    // the literal starts at character 17 and `'app.string.app_name'` is 21 code
    // units long (quotes included).
    assert_eq!(expected, (1, 17, 1, 38), "the hand-computed expectation");

    let hover = resource::resource_hover(
        &snapshot,
        uri,
        lsp_types::Position {
            line: 1,
            character: 19,
        },
    )
    .expect("the $r hover answers");
    let range = hover.range.expect("a hover range");
    assert_eq!(numbers(range), expected);
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(
        markup.value.contains("app.string.app_name"),
        "{}",
        markup.value
    );
}
