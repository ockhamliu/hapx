//! Expected-text tests for every layout construct.
//!
//! Each case asserts the exact rendered bytes, so a layout regression shows up
//! as a readable diff rather than as a statistics change. Options are always
//! explicit: a test that silently depended on `FormatOptions::default` would
//! not pin the neutral default that the crate documents.

use hapx_format::{
    Degradation, DegradationKind, Doc, FormatErrorKind, FormatOptions, IndentStyle, LineEnding,
    Renderer,
};

/// Renders with the default (very generous) budget.
fn render(doc: &Doc, options: FormatOptions) -> String {
    Renderer::default()
        .render(doc, &options)
        .expect("document must render")
        .text
}

fn options(line_width: usize) -> FormatOptions {
    FormatOptions {
        line_width,
        final_newline: false,
        ..FormatOptions::default()
    }
}

#[test]
fn flat_group_joins_soft_lines_with_spaces() {
    let document = Doc::concat([
        Doc::text("let"),
        Doc::soft_line(),
        Doc::text("value"),
        Doc::soft_line(),
        Doc::text("= 1;"),
    ])
    .group();

    assert_eq!(render(&document, options(80)), "let value = 1;");
}

#[test]
fn broken_group_breaks_every_soft_line() {
    let document = Doc::concat([
        Doc::text("let"),
        Doc::soft_line(),
        Doc::text("value"),
        Doc::soft_line(),
        Doc::text("= 1;"),
    ])
    .group();

    assert_eq!(render(&document, options(10)), "let\nvalue\n= 1;");
}

#[test]
fn nested_indent_indents_each_break_by_its_own_level() {
    let inner = Doc::concat([Doc::text("alpha"), Doc::soft_line(), Doc::text("beta")]);
    let document = Doc::concat([
        Doc::text("{"),
        Doc::concat([Doc::hard_line(), inner.group()]).indent(),
        Doc::hard_line(),
        Doc::text("}"),
    ]);

    assert_eq!(render(&document, options(80)), "{\n    alpha beta\n}");
    assert_eq!(render(&document, options(6)), "{\n    alpha\n    beta\n}");
}

#[test]
fn hard_line_breaks_and_forces_the_enclosing_group() {
    let document = Doc::concat([Doc::text("a"), Doc::hard_line(), Doc::text("b")]).group();

    assert_eq!(render(&document, options(80)), "a\nb");
}

#[test]
fn soft_line_is_a_space_when_flat_and_a_break_when_broken() {
    let document = Doc::concat([Doc::text("a"), Doc::soft_line(), Doc::text("b")]).group();

    assert_eq!(render(&document, options(3)), "a b");
    assert_eq!(render(&document, options(2)), "a\nb");
}

#[test]
fn identical_sibling_groups_make_the_same_layout_decision() {
    // Two identical entry groups (10 flat columns each) at indent 4 with a
    // line width of 24, so the indented line offers 20 columns. Their layout
    // must be decided by their content and the current line, never by their
    // position in the document. Regression for B1: the fit probe
    // charged the break-mode soft line between them as a space and measured
    // into the following line, so the first entry broke while the second one
    // stayed flat.
    let entry = || Doc::concat([Doc::text("alpha"), Doc::soft_line(), Doc::text("= 1,")]).group();
    let document = Doc::concat([
        Doc::text("["),
        Doc::concat([Doc::hard_line(), entry(), Doc::soft_line(), entry()]).indent(),
        Doc::hard_line(),
        Doc::text("]"),
    ]);

    let rendered = Renderer::default()
        .render(&document, &options(24))
        .expect("render");

    assert_eq!(rendered.text, "[\n    alpha = 1,\n    alpha = 1,\n]");
    // Both sibling groups fit flat, so neither reports a break and no line
    // exceeds the width: every leaf here is breakable and narrower than 24.
    assert_eq!(rendered.statistics.groups, 2);
    assert_eq!(rendered.statistics.groups_broken, 0);
    assert!(rendered.degradations.is_empty());
    for line in rendered.text.lines() {
        assert!(
            line.chars().count() <= 24,
            "line {line:?} exceeds the 24-column width"
        );
    }
}

#[test]
fn group_fit_boundary_is_inclusive_at_the_line_width() {
    // The group's flat projection is exactly five columns and indentation
    // leaves 9 - 4 = 5 columns on the line, so it stays flat. One column less
    // and the same group has to break.
    let document = Doc::concat([
        Doc::text("["),
        Doc::concat([
            Doc::hard_line(),
            Doc::concat([Doc::text("aa"), Doc::soft_line(), Doc::text("bb")]).group(),
        ])
        .indent(),
        Doc::hard_line(),
        Doc::text("]"),
    ]);

    assert_eq!(render(&document, options(9)), "[\n    aa bb\n]");
    assert_eq!(render(&document, options(8)), "[\n    aa\n    bb\n]");
}

#[test]
fn if_break_selects_the_alternative_for_the_group_mode() {
    let document = Doc::concat([
        Doc::text("head"),
        Doc::if_break(Doc::text(" broken"), Doc::text(" flat")),
    ])
    .group();

    assert_eq!(render(&document, options(80)), "head flat");
    assert_eq!(render(&document, options(8)), "head broken");
}

#[test]
fn verbatim_is_emitted_byte_for_byte_without_indentation() {
    let document = Doc::concat([
        Doc::text("{"),
        Doc::concat([Doc::hard_line(), Doc::verbatim("raw\n  raw")]).indent(),
        Doc::hard_line(),
        Doc::text("}"),
    ]);

    assert_eq!(render(&document, options(80)), "{\nraw\n  raw\n}");
}

#[test]
fn verbatim_line_breaks_force_the_enclosing_group() {
    let document = Doc::concat([Doc::text("a"), Doc::verbatim("x\ny"), Doc::text("b")]).group();

    assert_eq!(render(&document, options(80)), "ax\nyb");
}

#[test]
fn empty_document_renders_as_the_empty_string() {
    let empty = Doc::empty();

    assert_eq!(render(&empty, options(80)), "");
    let terminated = Renderer::default()
        .render(&empty, &FormatOptions::default())
        .expect("render");
    assert_eq!(terminated.text, "");
    assert!(terminated.degradations.is_empty());
}

#[test]
fn a_long_unbreakable_token_overflows_and_is_reported() {
    let token = "x".repeat(20);
    let document =
        Doc::concat([Doc::text("a"), Doc::soft_line(), Doc::text(token.as_str())]).group();

    let rendered = Renderer::default()
        .render(&document, &options(10))
        .expect("render");
    assert_eq!(rendered.text, format!("a\n{token}"));
    assert_eq!(
        rendered.degradations,
        vec![Degradation {
            kind: DegradationKind::UnbreakableToken,
            line: 2,
            columns: 20,
        }]
    );
}

#[test]
fn width_is_counted_in_characters_not_bytes() {
    let document = Doc::concat([Doc::text("你好"), Doc::soft_line(), Doc::text("世界")]).group();

    // 你好 世界 is five columns; its byte length is thirteen.
    assert_eq!(render(&document, options(5)), "你好 世界");
    assert_eq!(render(&document, options(4)), "你好\n世界");
}

#[test]
fn tabs_are_written_as_one_character_per_indentation_level() {
    let document = Doc::concat([
        Doc::text("a"),
        Doc::concat([Doc::hard_line(), Doc::text("b")]).indent(),
    ]);

    let options = FormatOptions {
        indent_style: IndentStyle::Tabs,
        ..options(80)
    };
    assert_eq!(render(&document, options), "a\n\tb");
}

#[test]
fn a_tab_is_indent_width_layout_columns() {
    // A tab counts as `indent_width` layout columns, both in indentation and
    // inside a text leaf, so the reported degradation width is measured in the
    // same unit `line_width` is.
    let indented = Doc::concat([
        Doc::text("a"),
        Doc::concat([Doc::hard_line(), Doc::text("b")]).indent(),
    ]);
    let tabbed = Doc::text("a\tb");

    let wide_tab = FormatOptions {
        indent_style: IndentStyle::Tabs,
        indent_width: 2,
        ..options(2)
    };
    let narrow_tab = FormatOptions {
        indent_style: IndentStyle::Tabs,
        indent_width: 0,
        ..options(2)
    };

    // The indented "b" is a two-column tab plus one character.
    let rendered = Renderer::default()
        .render(&indented, &wide_tab)
        .expect("render");
    assert_eq!(rendered.text, "a\n\tb");
    assert_eq!(
        rendered.degradations,
        vec![Degradation {
            kind: DegradationKind::UnbreakableToken,
            line: 2,
            columns: 3,
        }]
    );

    // The same tab is zero columns wide with a zero indent width.
    let rendered = Renderer::default()
        .render(&indented, &narrow_tab)
        .expect("render");
    assert_eq!(rendered.text, "a\n\tb");
    assert!(rendered.degradations.is_empty());

    // A tab inside a text leaf follows the same rule.
    let rendered = Renderer::default()
        .render(&tabbed, &wide_tab)
        .expect("render");
    assert_eq!(rendered.text, "a\tb");
    assert_eq!(
        rendered.degradations,
        vec![Degradation {
            kind: DegradationKind::UnbreakableToken,
            line: 1,
            columns: 4,
        }]
    );
}

#[test]
fn line_endings_are_selected_by_the_options() {
    let document = Doc::concat([Doc::text("a"), Doc::hard_line(), Doc::text("b")]);

    let lf = FormatOptions {
        line_ending: LineEnding::Lf,
        ..options(80)
    };
    let crlf = FormatOptions {
        line_ending: LineEnding::Crlf,
        ..options(80)
    };
    assert_eq!(render(&document, lf), "a\nb");
    assert_eq!(render(&document, crlf), "a\r\nb");
}

#[test]
fn final_newline_is_applied_and_normalised() {
    let plain = Doc::text("x");
    let with_break = Doc::concat([Doc::text("x"), Doc::hard_line()]);

    let terminated = FormatOptions {
        final_newline: true,
        ..options(80)
    };
    let unterminated = options(80);
    assert_eq!(render(&plain, terminated), "x\n");
    assert_eq!(render(&plain, unterminated), "x");
    // A trailing hard line is normalised to exactly one final newline (or to
    // none when the option is off); it never produces a blank last line.
    assert_eq!(render(&with_break, terminated), "x\n");
    assert_eq!(render(&with_break, unterminated), "x");
}

#[test]
fn crlf_final_newline_is_one_crlf() {
    let document = Doc::text("x");
    let options = FormatOptions {
        line_ending: LineEnding::Crlf,
        final_newline: true,
        ..FormatOptions::default()
    };

    assert_eq!(render(&document, options), "x\r\n");
}

#[test]
fn crlf_final_newline_is_not_doubled_after_a_verbatim_tail() {
    // `final_newline` adds an ending only when the text does not already end
    // with one. A verbatim tail owns its line endings and is kept
    // byte-for-byte, so nothing is appended after its `\n`: the configured
    // CRLF appears exactly once, for the hard line before it, and the result
    // has no doubled ending and no blank last line.
    let document = Doc::concat([Doc::text("x"), Doc::hard_line(), Doc::verbatim("y\n")]);
    let options = FormatOptions {
        line_ending: LineEnding::Crlf,
        final_newline: true,
        ..FormatOptions::default()
    };

    let rendered = render(&document, options);
    assert_eq!(rendered, "x\r\ny\n");
    assert_eq!(rendered.matches("\r\n").count(), 1);
    assert!(!rendered.contains("\n\n"));

    // A verbatim tail without an ending is terminated by exactly one CRLF.
    let unterminated = Doc::concat([Doc::text("x"), Doc::hard_line(), Doc::verbatim("y")]);
    assert_eq!(render(&unterminated, options), "x\r\ny\r\n");
}

#[test]
fn changed_compares_against_the_attached_source_image() {
    let options = options(80);

    let changed = Doc::text("let x = 1;").with_source("let  x=1;");
    assert!(
        Renderer::default()
            .render(&changed, &options)
            .expect("render")
            .changed
    );

    let unchanged = Doc::text("let x = 1;").with_source("let x = 1;");
    assert!(
        !Renderer::default()
            .render(&unchanged, &options)
            .expect("render")
            .changed
    );

    // Without a source image there is nothing to compare against.
    let unknown = Doc::text("let x = 1;");
    assert!(
        !Renderer::default()
            .render(&unknown, &options)
            .expect("render")
            .changed
    );
}

#[test]
fn a_text_leaf_with_a_line_break_is_a_structured_error() {
    let document = Doc::text("a\nb");
    let error = Renderer::default()
        .render(&document, &FormatOptions::default())
        .expect_err("a multi-line text leaf must not be rendered");

    match error.kind() {
        FormatErrorKind::TextContainsLineBreak { .. } => {}
        other => panic!("unexpected error kind: {other:?}"),
    }
    assert!(error.to_string().contains("verbatim"));
}

#[test]
fn indentation_wider_than_the_line_width_is_reported_separately() {
    let document = Doc::concat([
        Doc::text("a"),
        Doc::concat([Doc::hard_line(), Doc::text("b")]).indent(),
    ]);

    let rendered = Renderer::default()
        .render(&document, &options(2))
        .expect("render");
    assert_eq!(rendered.text, "a\n    b");
    assert_eq!(
        rendered.degradations,
        vec![Degradation {
            kind: DegradationKind::Indentation,
            line: 2,
            columns: 5,
        }]
    );
}
