//! Degradation column accounting at CR/LF boundaries.
//!
//! Regression for the proptest counterexample from (seed
//! `8658d1a098f32adce0b82bd9d94e40eed957ae7f8e5af4faf909fc119fd7338c`):
//! a verbatim region ending in `\r` followed by the renderer's `\n` forms one
//! CRLF terminator, so the `\r` is a line-ending column and must not be
//! counted as content. The same distinction has to hold for CRLF options,
//! verbatim-internal newlines, lone CRs and `final_newline = false`.
//!
//! Every case asserts the exact output bytes as well as the degradation, so
//! the metadata fix cannot silently change formatting.

use hapx_format::{
    Degradation, DegradationKind, Doc, FormatBudget, FormatErrorKind, FormatOptions, IndentStyle,
    LineEnding, Rendered, Renderer,
};

fn options(
    indent_style: IndentStyle,
    indent_width: usize,
    line_width: usize,
    line_ending: LineEnding,
    final_newline: bool,
) -> FormatOptions {
    FormatOptions {
        indent_style,
        indent_width,
        line_width,
        line_ending,
        final_newline,
    }
}

fn render(doc: &Doc, options: FormatOptions) -> Rendered {
    Renderer::default()
        .render(doc, &options)
        .expect("document must render")
}

fn logical_columns(line: &str, indent_width: usize) -> usize {
    line.chars().fold(0usize, |width, character| {
        width + if character == '\t' { indent_width } else { 1 }
    })
}

/// The reported seed: the line before the final `\r\n` is 9 logical columns
/// (six ASCII letters, one tab at width 2 and one letter), not 10.
#[test]
fn the_reported_seed_measures_the_logical_line() {
    let document = Doc::concat([
        Doc::concat([Doc::text("aa")]),
        Doc::if_break(
            Doc::concat([Doc::concat([Doc::text("aaaa"), Doc::verbatim("\ta\r")])]),
            Doc::text(""),
        ),
    ]);
    let options = options(IndentStyle::Spaces, 2, 8, LineEnding::Lf, true);
    let rendered = render(&document, options);

    assert_eq!(rendered.text, "aaaaaa\ta\r\n");
    assert_eq!(rendered.text.lines().collect::<Vec<_>>(), ["aaaaaa\ta"]);
    assert_eq!(
        rendered.degradations,
        [Degradation {
            kind: DegradationKind::Verbatim,
            line: 1,
            columns: 9,
        }]
    );
    assert_eq!(
        rendered.degradations[0].columns,
        logical_columns(rendered.text.lines().next().expect("one line"), 2)
    );
    assert_eq!(rendered.statistics.degradations, 1);
}

#[test]
fn a_cr_absorbed_by_a_written_lf_is_not_a_content_column() {
    let document = Doc::concat([Doc::text("x"), Doc::verbatim("\r")]);
    let rendered = render(
        &document,
        options(IndentStyle::Spaces, 2, 1, LineEnding::Lf, true),
    );

    assert_eq!(rendered.text, "x\r\n");
    assert!(
        rendered.degradations.is_empty(),
        "x\\r\\n is one logical 1-column line: {:?}",
        rendered.degradations
    );
    assert_eq!(rendered.statistics.degradations, 0);
}

#[test]
fn a_cr_before_a_written_crlf_remains_content() {
    let document = Doc::concat([Doc::text("x"), Doc::verbatim("\r")]);
    let rendered = render(
        &document,
        options(IndentStyle::Spaces, 2, 1, LineEnding::Crlf, true),
    );

    assert_eq!(rendered.text, "x\r\r\n");
    assert_eq!(rendered.text.lines().collect::<Vec<_>>(), ["x\r"]);
    assert_eq!(
        rendered.degradations,
        [Degradation {
            kind: DegradationKind::Verbatim,
            line: 1,
            columns: 2,
        }]
    );

    let at_limit = render(
        &document,
        options(IndentStyle::Spaces, 2, 2, LineEnding::Crlf, true),
    );
    assert_eq!(at_limit.text, rendered.text);
    assert!(
        at_limit.degradations.is_empty(),
        "the logical line is exactly 2 columns: {:?}",
        at_limit.degradations
    );
}

#[test]
fn a_lone_cr_without_a_line_ending_is_content() {
    let document = Doc::concat([Doc::text("x"), Doc::verbatim("\r")]);
    let rendered = render(
        &document,
        options(IndentStyle::Spaces, 2, 1, LineEnding::Lf, false),
    );

    assert_eq!(rendered.text, "x\r");
    assert_eq!(rendered.text.lines().collect::<Vec<_>>(), ["x\r"]);
    assert_eq!(rendered.degradations[0].columns, 2);
}

#[test]
fn a_verbatim_lf_absorbs_a_previous_cr() {
    let document = Doc::concat([Doc::text("x"), Doc::verbatim("\r"), Doc::verbatim("\n")]);
    let rendered = render(
        &document,
        options(IndentStyle::Spaces, 2, 1, LineEnding::Lf, true),
    );

    assert_eq!(rendered.text, "x\r\n");
    assert!(
        rendered.degradations.is_empty(),
        "the verbatim newline forms the same CRLF terminator: {:?}",
        rendered.degradations
    );
}

#[test]
fn exactly_one_trailing_cr_is_absorbed_by_lf() {
    let document = Doc::concat([Doc::text("x"), Doc::verbatim("\r\r")]);
    let rendered = render(
        &document,
        options(IndentStyle::Spaces, 2, 1, LineEnding::Lf, true),
    );

    assert_eq!(rendered.text, "x\r\r\n");
    assert_eq!(rendered.text.lines().collect::<Vec<_>>(), ["x\r"]);
    assert_eq!(rendered.degradations[0].columns, 2);

    let crlf = render(
        &document,
        options(IndentStyle::Spaces, 2, 1, LineEnding::Crlf, true),
    );
    assert_eq!(crlf.text, "x\r\r\r\n");
    assert_eq!(crlf.text.lines().collect::<Vec<_>>(), ["x\r\r"]);
    assert_eq!(crlf.degradations[0].columns, 3);
}

#[test]
fn a_cr_between_text_is_content() {
    let document = Doc::concat([Doc::text("x"), Doc::verbatim("\r"), Doc::text("y")]);
    let rendered = render(
        &document,
        options(IndentStyle::Spaces, 2, 1, LineEnding::Lf, true),
    );

    assert_eq!(rendered.text, "x\ry\n");
    assert_eq!(rendered.degradations[0].columns, 3);
}

#[test]
fn a_crlf_inside_a_verbatim_region_is_one_terminator() {
    let document = Doc::verbatim("a\r\nb");
    let rendered = render(
        &document,
        options(IndentStyle::Spaces, 2, 1, LineEnding::Lf, true),
    );

    assert_eq!(rendered.text, "a\r\nb\n");
    assert_eq!(rendered.text.lines().collect::<Vec<_>>(), ["a", "b"]);
    assert!(rendered.degradations.is_empty());
}

#[test]
fn the_line_width_limit_includes_the_logical_width() {
    let document = Doc::concat([Doc::text("aaaaaa"), Doc::verbatim("\ta\r")]);
    let at_limit = render(
        &document,
        options(IndentStyle::Spaces, 2, 9, LineEnding::Lf, true),
    );
    let below = render(
        &document,
        options(IndentStyle::Spaces, 2, 8, LineEnding::Lf, true),
    );

    assert_eq!(at_limit.text, below.text);
    assert!(at_limit.degradations.is_empty());
    assert_eq!(below.degradations[0].columns, 9);
}

#[test]
fn tabs_and_zero_indent_width_use_the_documented_unit() {
    let document = Doc::concat([Doc::text("x"), Doc::verbatim("\t\r")]);
    let rendered = render(
        &document,
        options(IndentStyle::Tabs, 0, 0, LineEnding::Lf, true),
    );

    assert_eq!(rendered.text, "x\t\r\n");
    assert_eq!(rendered.text.lines().collect::<Vec<_>>(), ["x\t"]);
    assert_eq!(rendered.degradations[0].columns, 1);
    assert_eq!(
        rendered.degradations[0].columns,
        logical_columns(rendered.text.lines().next().expect("one line"), 0)
    );
}

#[test]
fn an_output_budget_failure_stays_structured() {
    let document = Doc::concat([Doc::text("x"), Doc::verbatim("\r")]);
    let options = options(IndentStyle::Spaces, 2, 1, LineEnding::Lf, true);
    let budget = FormatBudget {
        max_output_bytes: 2,
        ..FormatBudget::default()
    };
    let error = Renderer::new(budget)
        .render(&document, &options)
        .expect_err("x\\r\\n needs three bytes");

    assert_eq!(
        error.kind(),
        FormatErrorKind::OutputBytes {
            limit: 2,
            observed: 3,
        }
    );
}
