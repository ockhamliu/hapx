//! Behavioural tests for the configuration formatter.
//!
//! Every test asserts the exact bytes, the fail-closed path, or both. The
//! corpus test (`deveco_corpus.rs`) pins the DevEco defaults; this file covers
//! the language surface the corpus only samples: comments at every position,
//! quote/escape/number spelling, CRLF/BOM/Unicode, budgets and invalid input.

use hapx_config::format::ConfigFormatOptions;
use hapx_config::{ConfigFormatBudget, ConfigFormatError, Cst, FormatDialect, format_config};
use hapx_format::FormatErrorKind;

fn json(text: &str) -> Result<String, ConfigFormatError> {
    format_config(text, FormatDialect::Json, &ConfigFormatOptions::default())
        .map(|output| output.text)
}

fn json5(text: &str) -> Result<String, ConfigFormatError> {
    format_config(text, FormatDialect::Json5, &ConfigFormatOptions::default())
        .map(|output| output.text)
}

fn jsonc(text: &str) -> Result<String, ConfigFormatError> {
    format_config(text, FormatDialect::Jsonc, &ConfigFormatOptions::default())
        .map(|output| output.text)
}

fn format_with(
    text: &str,
    dialect: FormatDialect,
    budget: ConfigFormatBudget,
) -> Result<String, ConfigFormatError> {
    format_config(
        text,
        dialect,
        &ConfigFormatOptions {
            budget,
            ..ConfigFormatOptions::default()
        },
    )
    .map(|output| output.text)
}

#[test]
fn dialect_from_path_maps_the_writable_extensions() {
    use std::path::Path;
    assert_eq!(
        FormatDialect::from_path(Path::new("module.json")),
        Some(FormatDialect::Json)
    );
    assert_eq!(
        FormatDialect::from_path(Path::new("build-profile.json5")),
        Some(FormatDialect::Json5)
    );
    assert_eq!(
        FormatDialect::from_path(Path::new("settings.jsonc")),
        Some(FormatDialect::Jsonc)
    );
    assert_eq!(FormatDialect::from_path(Path::new("module.ets")), None);
}

#[test]
fn changed_reports_whether_the_candidate_moved_the_text() {
    let formatted = "{\n  \"a\": 1\n}";
    let output = format_config(
        formatted,
        FormatDialect::Json,
        &ConfigFormatOptions::default(),
    )
    .expect("already formatted");
    assert!(!output.changed);
    assert_eq!(output.text, formatted);

    let output = format_config(
        "{\"a\":1}",
        FormatDialect::Json,
        &ConfigFormatOptions::default(),
    )
    .expect("unformatted");
    assert!(output.changed);

    let output = format_config("", FormatDialect::Json, &ConfigFormatOptions::default())
        .expect("empty document");
    assert!(!output.changed);
    assert!(output.text.is_empty());
}

#[test]
fn caller_options_control_indentation_and_the_line_ending_fallback() {
    use hapx_format::{FormatOptions, LineEnding};
    let options = ConfigFormatOptions {
        format: FormatOptions {
            indent_width: 4,
            line_ending: LineEnding::Crlf,
            ..FormatOptions::default()
        },
        ..ConfigFormatOptions::default()
    };
    let output = format_config("{\"a\":1}", FormatDialect::Json, &options)
        .expect("valid JSON")
        .text;
    assert_eq!(output, "{\r\n    \"a\": 1\r\n}");
}

#[test]
fn objects_array_nesting_and_empty_containers() {
    assert_eq!(
        json(r#"{"name":"demo","items":[1,2,3],"nested":{"enabled":true},"empty":{},"none":[]}"#)
            .expect("valid JSON"),
        "{\n  \"name\": \"demo\",\n  \"items\": [\n    1,\n    2,\n    3\n  ],\n  \"nested\": {\n    \"enabled\": true\n  },\n  \"empty\": {},\n  \"none\": []\n}"
    );
    assert_eq!(json("{}").expect("empty object"), "{}");
    assert_eq!(json("[]").expect("empty array"), "[]");
    assert_eq!(json("  {  }  ").expect("empty object with trivia"), "{}");
}

#[test]
fn key_order_and_string_number_spelling_survive() {
    let source = r#"{"z":"a\nb\t\"c\"\/","a":1.0,"m":1e3,"n":-0,"u":"\u00e9"}"#;
    let output = json(source).expect("valid JSON");
    assert_eq!(
        output,
        "{\n  \"z\": \"a\\nb\\t\\\"c\\\"\\/\",\n  \"a\": 1.0,\n  \"m\": 1e3,\n  \"n\": -0,\n  \"u\": \"\\u00e9\"\n}"
    );
    for spelling in [r#""a\nb\t\"c\"\/""#, "1.0", "1e3", "-0", r#""\u00e9""#] {
        assert!(
            output.contains(spelling),
            "{spelling:?} must be preserved in {output:?}"
        );
    }
}

#[test]
fn comments_at_every_position_are_kept_and_idempotent() {
    let source = "\
// header
{ /* after open */
  // before a
  a: 1, // after a
  /* between key and colon */ b /* mid */: /* after colon */ 2,
  c: 3 /* before comma */,
  d: /* before value */ 4,
  e: 5 // before close
  // closing line
}
// tail
";
    let expected = "\
// header
{
  /* after open */
  // before a
  a: 1, // after a
  /* between key and colon */
  b /* mid */: /* after colon */ 2,
  c: 3 /* before comma */,
  d: /* before value */ 4,
  e: 5 // before close
  // closing line
}
// tail
";
    assert_eq!(json5(source).expect("valid JSON5"), expected);
    assert_eq!(json5(expected).expect("idempotent"), expected);
}

#[test]
fn line_comments_inside_a_member_keep_order_and_are_idempotent() {
    for (source, expected) in [
        ("{a // before\n: 1}", "{\n  a // before\n  : 1\n}"),
        ("{a: // after\n1}", "{\n  a: // after\n  1\n}"),
        ("{a /* c */: /* d */ 1}", "{\n  a /* c */: /* d */ 1\n}"),
    ] {
        assert_eq!(json5(source).expect("valid JSON5"), expected);
        assert_eq!(json5(expected).expect("idempotent"), expected);
        assert_eq!(
            FormatDialect::Json5
                .semantic_value(source)
                .expect("input semantics"),
            FormatDialect::Json5
                .semantic_value(expected)
                .expect("output semantics")
        );
    }
}

#[test]
fn empty_containers_with_comments_break_and_stay_idempotent() {
    let source = "{a:[/* empty */],b:{// nothing\n},}";
    let expected = "{\n  a: [\n    /* empty */\n  ],\n  b: {\n    // nothing\n  },\n}";
    assert_eq!(json5(source).expect("valid JSON5"), expected);
    assert_eq!(json5(expected).expect("idempotent"), expected);
}

#[test]
fn a_line_comment_before_the_comma_moves_only_the_comma() {
    let source = "{a:1 // note\n,b:2}";
    let expected = "{\n  a: 1 // note\n  ,\n  b: 2\n}";
    assert_eq!(json5(source).expect("valid JSON5"), expected);
    assert_eq!(json5(expected).expect("idempotent"), expected);
}

#[test]
fn a_multiline_block_comment_is_verbatim() {
    let source = "{\n  \"a\": 1, /* first\nsecond */\n  \"b\": 2\n}\n";
    // JSON rejects the comment; the JSON5 path keeps the comment's interior
    // bytes exactly and lays the member out normally.
    assert!(matches!(
        json(source),
        Err(ConfigFormatError::Invalid {
            dialect: "json",
            ..
        })
    ));
    assert_eq!(
        json5(source).expect("valid JSON5"),
        "{\n  \"a\": 1, /* first\nsecond */\n  \"b\": 2\n}\n"
    );
}

#[test]
fn trailing_comma_presence_is_preserved() {
    let source = "{a:1,b:[1,2,],c:{d:3,},}";
    let output = json5(source).expect("valid JSON5");
    assert_eq!(
        output,
        "{\n  a: 1,\n  b: [\n    1,\n    2,\n  ],\n  c: {\n    d: 3,\n  },\n}"
    );
    assert!(matches!(
        json(r#"{"a":1,}"#),
        Err(ConfigFormatError::Invalid {
            dialect: "json",
            ..
        })
    ));
    assert_eq!(
        jsonc(
            r#"{"a": 1, // note
}"#
        )
        .expect("JSONC trailing comma"),
        "{\n  \"a\": 1, // note\n}"
    );
}

#[test]
fn single_quotes_are_json5_only() {
    assert_eq!(
        json5("{'a':'single','b':\"double\"}").expect("valid JSON5"),
        "{\n  'a': 'single',\n  'b': \"double\"\n}"
    );
    assert!(matches!(
        json("{'a':1}"),
        Err(ConfigFormatError::Invalid {
            dialect: "json",
            ..
        })
    ));
    assert!(matches!(
        jsonc("{'a':1}"),
        Err(ConfigFormatError::Invalid {
            dialect: "jsonc",
            ..
        })
    ));
}

#[test]
fn escapes_survive_including_json5_hex_and_line_continuation() {
    let source = r#"{"u":"\u00e9","x":"\x41","slash":"a\/b","cont":"a\
b"}"#;
    let output = json5(source).expect("valid JSON5");
    for spelling in [r#""\u00e9""#, r#""\x41""#, r#""a\/b""#] {
        assert!(output.contains(spelling), "{spelling:?} in {output:?}");
    }
    assert!(
        output.contains("a\\\nb"),
        "line continuation kept: {output:?}"
    );
}

#[test]
fn json5_numbers_keep_their_spelling_and_json_rejects_them() {
    let source = "{a:0xFF,b:0X1f,c:+1,d:-2,e:.5,f:1e3,g:Infinity,h:-Infinity,i:NaN}";
    let output = json5(source).expect("valid JSON5");
    for spelling in [
        "0xFF",
        "0X1f",
        "+1",
        "-2",
        ".5",
        "1e3",
        "Infinity",
        "-Infinity",
        "NaN",
    ] {
        assert!(
            output.contains(&format!("{spelling},")) || output.contains(&format!("{spelling}\n")),
            "{spelling} spilling in {output:?}"
        );
    }
    for rejected in [
        r#"{"a":0xFF}"#,
        r#"{"a":Infinity}"#,
        r#"{"a":NaN}"#,
        r#"{"a":+1}"#,
        r#"{"a":.5}"#,
    ] {
        assert!(matches!(
            json(rejected),
            Err(ConfigFormatError::Invalid {
                dialect: "json",
                ..
            })
        ));
    }
}

#[test]
fn jsonc_strings_that_look_like_comments_are_not_masked() {
    let source = "{\"url\": \"https://example.com/a/*b*/\", \"c\": 1} // real comment";
    let output = jsonc(source).expect("valid JSONC");
    assert_eq!(
        output,
        "{\n  \"url\": \"https://example.com/a/*b*/\",\n  \"c\": 1\n} // real comment"
    );
    assert_eq!(
        FormatDialect::Jsonc
            .semantic_value(&output)
            .expect("semantics")["url"],
        FormatDialect::Jsonc
            .semantic_value(source)
            .expect("semantics")["url"]
    );
}

#[test]
fn crlf_bom_and_unicode_are_preserved() {
    let crlf = "{\r\n\"a\": 1,\r\n\"b\": 2\r\n}\r\n";
    assert_eq!(
        json(crlf).expect("valid CRLF JSON"),
        "{\r\n  \"a\": 1,\r\n  \"b\": 2\r\n}\r\n"
    );

    let bom = "\u{feff}{\"a\":1}";
    assert_eq!(
        json(bom).expect("BOM is an encoding prefix"),
        "\u{feff}{\n  \"a\": 1\n}"
    );

    let unicode = "{\"greeting\":\"你好\",\"emoji\":\"😀\"}";
    let output = json(unicode).expect("valid UTF-8 JSON");
    assert!(output.contains("\"你好\""));
    assert!(output.contains("\"😀\""));
}

#[test]
fn final_newline_presence_matches_the_input() {
    assert_eq!(json("{\"a\":1}").expect("no newline"), "{\n  \"a\": 1\n}");
    assert_eq!(json("{\"a\":1}\n").expect("newline"), "{\n  \"a\": 1\n}\n");
    assert_eq!(
        json("{\"a\":1}\n\n").expect("extra newlines"),
        "{\n  \"a\": 1\n}\n"
    );
    assert_eq!(json("").expect("empty document"), "");
    assert_eq!(json5("").expect("empty JSON5 document"), "");
    assert_eq!(jsonc("").expect("empty JSONC document"), "");
}

#[test]
fn invalid_documents_return_no_candidate() {
    let cases = [
        (FormatDialect::Json, "{\"a\":1} // comment"),
        (FormatDialect::Json, "{\"a\":1,}"),
        (FormatDialect::Json, "{a:1}"),
        (FormatDialect::Json, "{\"a\":'x'}"),
        (FormatDialect::Json, "{\"a\":}"),
        (FormatDialect::Json, "{\"a\":1"),
        (FormatDialect::Json5, "{\"a\":1"),
        (FormatDialect::Json5, "{\"a\":\"unterminated}"),
        (FormatDialect::Json5, "{\"a\":1 /* unterminated"),
        (FormatDialect::Json5, "{\"a\":1}}"),
        (FormatDialect::Jsonc, "{\"a\":'x'}"),
        (FormatDialect::Jsonc, "{a:1}"),
        (FormatDialect::Json, "   "),
        (FormatDialect::Json5, " \n\t"),
        (FormatDialect::Jsonc, "// only a comment\n"),
    ];
    for (dialect, document) in cases {
        let result = format_config(document, dialect, &ConfigFormatOptions::default());
        assert!(
            result.is_err(),
            "{document:?} must not produce a {dialect:?} candidate"
        );
    }
}

#[test]
fn budgets_fail_closed() {
    let input = "{\"a\":1,\"b\":[1,2,3]}";

    let error = format_with(
        input,
        FormatDialect::Json,
        ConfigFormatBudget {
            max_input_bytes: 4,
            ..ConfigFormatBudget::default()
        },
    )
    .expect_err("input budget");
    assert_eq!(
        error,
        ConfigFormatError::InputTooLarge {
            limit: 4,
            observed: input.len()
        }
    );

    let error = format_with(
        input,
        FormatDialect::Json,
        ConfigFormatBudget {
            max_cst_nodes: 4,
            ..ConfigFormatBudget::default()
        },
    )
    .expect_err("node budget");
    assert!(matches!(
        error,
        ConfigFormatError::Degraded {
            what: "cst nodes",
            limit: 4
        }
    ));

    let error = format_with(
        "{\"a\":{\"b\":{\"c\":1}}}",
        FormatDialect::Json,
        ConfigFormatBudget {
            max_cst_depth: 1,
            ..ConfigFormatBudget::default()
        },
    )
    .expect_err("depth budget");
    assert!(matches!(
        error,
        ConfigFormatError::Degraded {
            what: "cst depth",
            limit: 1
        }
    ));

    let error = format_with(
        r#""\u00e9\u00e9\u00e9""#,
        FormatDialect::Json,
        ConfigFormatBudget {
            max_cst_string_bytes: 2,
            ..ConfigFormatBudget::default()
        },
    )
    .expect_err("string budget");
    assert!(matches!(
        error,
        ConfigFormatError::Degraded {
            what: "decoded string bytes",
            limit: 2
        }
    ));

    let error = format_with(
        input,
        FormatDialect::Json,
        ConfigFormatBudget {
            max_output_bytes: 8,
            ..ConfigFormatBudget::default()
        },
    )
    .expect_err("output budget");
    assert!(matches!(
        error,
        ConfigFormatError::Render(ref render)
            if matches!(render.kind(), FormatErrorKind::OutputBytes { .. })
    ));

    let error = format_with(
        input,
        FormatDialect::Json,
        ConfigFormatBudget {
            max_doc_nodes: 4,
            ..ConfigFormatBudget::default()
        },
    )
    .expect_err("document node budget");
    assert!(matches!(
        error,
        ConfigFormatError::Render(ref render)
            if matches!(render.kind(), FormatErrorKind::DocNodes { .. })
    ));

    let error = format_with(
        "{\"a\":{\"b\":1}}",
        FormatDialect::Json,
        ConfigFormatBudget {
            max_doc_depth: 1,
            ..ConfigFormatBudget::default()
        },
    )
    .expect_err("document depth budget");
    assert!(matches!(
        error,
        ConfigFormatError::Degraded {
            what: "document depth",
            limit: 1
        }
    ));
}

#[test]
fn budgets_are_inclusive_at_the_measured_boundary() {
    let input = "{\"a\":[1,2,3],\"b\":{\"c\":true}}";
    let statistics = format_config(input, FormatDialect::Json, &ConfigFormatOptions::default())
        .expect("valid JSON")
        .statistics;

    fn at(
        input: &str,
        change: impl FnOnce(&mut ConfigFormatBudget),
    ) -> Result<String, ConfigFormatError> {
        let mut budget = ConfigFormatBudget::default();
        change(&mut budget);
        format_with(input, FormatDialect::Json, budget)
    }

    assert!(at(input, |budget| budget.max_input_bytes = input.len()).is_ok());
    assert!(at(input, |budget| budget.max_input_bytes = input.len() - 1).is_err());
    assert!(
        at(input, |budget| budget.max_output_bytes =
            statistics.output_bytes)
        .is_ok()
    );
    assert!(
        at(input, |budget| budget.max_output_bytes =
            statistics.output_bytes - 1)
        .is_err()
    );
    assert!(at(input, |budget| budget.max_doc_nodes = statistics.doc_nodes).is_ok());
    assert!(
        at(input, |budget| budget.max_doc_nodes =
            statistics.doc_nodes - 1)
        .is_err()
    );
}

#[test]
fn a_long_unbreakable_token_is_reported_and_never_split() {
    let value = "x".repeat(200);
    let source = format!("{{\"a\":\"{value}\"}}");
    let output = format_config(
        &source,
        FormatDialect::Json,
        &ConfigFormatOptions::default(),
    )
    .expect("valid JSON");
    assert!(output.text.contains(&value), "the token must not be split");
    assert!(
        output.statistics.degradations > 0,
        "over-long unbreakable tokens are reported as degradations: {:?}",
        output.statistics
    );
}

#[test]
fn a_comment_on_its_own_line_before_a_comma_keeps_its_order() {
    let source = "{a: 1\n/* own line */\n, b: 2}";
    let expected = "{\n  a: 1\n  /* own line */,\n  b: 2\n}";
    assert_eq!(json5(source).expect("valid JSON5"), expected);
    assert_eq!(json5(expected).expect("idempotent"), expected);
}

#[test]
fn several_comments_before_a_comma_keep_their_source_order() {
    let source = "{a: 1 /* first */ /* second */, b: 2}";
    let expected = "{\n  a: 1 /* first */ /* second */,\n  b: 2\n}";
    assert_eq!(json5(source).expect("valid JSON5"), expected);
    assert_eq!(json5(expected).expect("idempotent"), expected);
}

#[test]
fn comments_after_a_comma_keep_their_source_order() {
    let source = "{a: 1, /* x */ // y\n b: 2}";
    let expected = "{\n  a: 1, /* x */ // y\n  b: 2\n}";
    assert_eq!(json5(source).expect("valid JSON5"), expected);
    assert_eq!(json5(expected).expect("idempotent"), expected);
}

#[test]
fn comment_placement_matrix_is_total_order_preserving_and_idempotent() {
    let sources = [
        "{/* c */}",
        "[/* c */]",
        "{/* c */ a:1}",
        "{a:1 /* c */}",
        "{a:1, /* c */}",
        "{a:1 /* c */, b:2}",
        "{a:1, /* c */ b:2}",
        "{a:1, /* c */ /* d */ b:2}",
        "{a:1 /* c */ /* d */, b:2}",
        "{a:1 /* c */, /* d */ b:2}",
        "[1 /* c */, 2]",
        "[1, /* c */ 2]",
        "[1, /* c */]",
        "[/* c */ 1]",
        "{a /* c */: 1}",
        "{a: /* c */ 1}",
        "{a /* c */ /* d */: 1}",
        "{a: /* c */ /* d */ 1}",
        "{a // c\n: 1}",
        "{a: // c\n1}",
        "{a:1 // c\n, b:2}",
        "{a:1, // c\n b:2}",
        "{a:1, // c\n}",
        "{a:1 // c\n}",
        "// h\n{a:1}",
        "{a:1} // t",
        "{a:1}\n// t",
        "{a: [1,2,], /* c */ b: {c:1,},}",
        "{\r\n a: 1, // c\r\n b: 2\r\n}\r\n",
        "{a:1, /* x\ny */ b:2}",
        "{a:1 /* x\ny */, b:2}",
        "{a /* x\ny */: 1}",
    ];
    for source in sources {
        let output =
            json5(source).unwrap_or_else(|error| panic!("{source:?} must format: {error}"));
        assert_eq!(
            json5(&output).expect("idempotence"),
            output,
            "not idempotent for {source:?}"
        );
        assert_eq!(
            fingerprint(source),
            fingerprint(&output),
            "significant tokens changed for {source:?} -> {output:?}"
        );
        assert_eq!(
            FormatDialect::Json5
                .semantic_value(source)
                .expect("input semantics"),
            FormatDialect::Json5
                .semantic_value(&output)
                .expect("output semantics"),
            "meaning changed for {source:?}"
        );
    }
}

#[test]
fn token_fingerprint_and_semantics_survive_formatting() {
    let cases = [
        (
            FormatDialect::Json,
            r#"{"b":2,"a":[1,{"c":"x"}],"s":"a\nb"}"#,
        ),
        (FormatDialect::Json5, "{a:1,b:[1,2,],/* c */ d:'x',}"),
        (
            FormatDialect::Json5,
            "{a:0xFF,b:+1,c:.5,d:Infinity,e:NaN,f:-Infinity}",
        ),
        (FormatDialect::Jsonc, "{\n  // c\n  \"a\": [1, 2,],\n}"),
    ];
    for (dialect, source) in cases {
        let output = format_config(source, dialect, &ConfigFormatOptions::default())
            .expect("valid document")
            .text;
        assert_eq!(
            fingerprint(source),
            fingerprint(&output),
            "significant tokens changed for {source:?}"
        );
        assert_eq!(
            dialect.semantic_value(source).expect("input semantics"),
            dialect.semantic_value(&output).expect("output semantics"),
            "semantic value changed for {source:?}"
        );
        let again = format_config(&output, dialect, &ConfigFormatOptions::default())
            .expect("idempotent")
            .text;
        assert_eq!(again, output, "not idempotent for {source:?}");
    }
}

/// The same rule the formatter enforces, re-derived from the public CST: every
/// non-trivia token and every comment spelling, with a CRLF line comment's
/// trailing `\r` normalised as line-ending trivia.
fn fingerprint(text: &str) -> Vec<(String, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let cst = Cst::parse(text);
    cst.tokens()
        .iter()
        .filter(|token| {
            !token.kind.is_trivia() || token.kind == hapx_config::syntax::JsonTokenKind::Comment
        })
        .map(|token| {
            let mut spelling = &text[token.range];
            if token.kind == hapx_config::syntax::JsonTokenKind::Comment
                && spelling.starts_with("//")
            {
                spelling = spelling.strip_suffix('\r').unwrap_or(spelling);
            }
            (format!("{:?}", token.kind), spelling.to_owned())
        })
        .collect()
}
