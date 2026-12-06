//! Budget-boundary, failure and release tests.
//!
//! Every budget is exercised twice: exactly at the observed measurement the
//! render succeeds, and one byte/node/step below it the render fails with a
//! structured error that names the limit and the observation. The renderer
//! never returns partial output, so the failure cases assert on the error.

use hapx_format::{
    Doc, FormatBudget, FormatError, FormatErrorKind, FormatOptions, RenderStatistics, Renderer,
};

fn options() -> FormatOptions {
    FormatOptions {
        final_newline: false,
        ..FormatOptions::default()
    }
}

fn with(change: impl FnOnce(&mut FormatBudget)) -> FormatBudget {
    let mut budget = FormatBudget::default();
    change(&mut budget);
    budget
}

fn render_with(
    budget: FormatBudget,
    document: &Doc,
    options: &FormatOptions,
) -> Result<String, FormatError> {
    Renderer::new(budget)
        .render(document, options)
        .map(|rendered| rendered.text)
}

#[test]
fn input_bytes_budget_accepts_the_limit_and_rejects_one_less() {
    let document = Doc::text("hello").with_source("hello world");
    let options = options();

    assert_eq!(
        render_with(
            with(|budget| budget.max_input_bytes = 11),
            &document,
            &options
        ),
        Ok("hello".to_owned())
    );
    let error = render_with(
        with(|budget| budget.max_input_bytes = 10),
        &document,
        &options,
    )
    .expect_err("one byte below the source image must fail");
    assert_eq!(
        error.kind(),
        FormatErrorKind::InputBytes {
            limit: 10,
            observed: 11,
        }
    );
    assert_eq!(error.statistics().input_bytes, 11);
}

#[test]
fn input_bytes_fall_back_to_the_document_literals() {
    let document = Doc::concat([Doc::text("abc"), Doc::verbatim("de")]);
    let options = options();

    assert_eq!(
        render_with(
            with(|budget| budget.max_input_bytes = 5),
            &document,
            &options
        ),
        Ok("abcde".to_owned())
    );
    let error = render_with(
        with(|budget| budget.max_input_bytes = 4),
        &document,
        &options,
    )
    .expect_err("five literal bytes must not fit in four");
    assert_eq!(
        error.kind(),
        FormatErrorKind::InputBytes {
            limit: 4,
            observed: 5,
        }
    );
}

#[test]
fn output_bytes_budget_accepts_the_limit_and_rejects_one_less() {
    let document = Doc::text("hello");
    let options = options();

    assert_eq!(
        render_with(
            with(|budget| budget.max_output_bytes = 5),
            &document,
            &options
        ),
        Ok("hello".to_owned())
    );
    let error = render_with(
        with(|budget| budget.max_output_bytes = 4),
        &document,
        &options,
    )
    .expect_err("five output bytes must not fit in four");
    assert_eq!(
        error.kind(),
        FormatErrorKind::OutputBytes {
            limit: 4,
            observed: 5,
        }
    );
}

#[test]
fn output_budget_includes_the_final_newline() {
    let document = Doc::text("hello");
    let terminated = FormatOptions {
        final_newline: true,
        ..FormatOptions::default()
    };

    assert_eq!(
        render_with(
            with(|budget| budget.max_output_bytes = 6),
            &document,
            &terminated
        ),
        Ok("hello\n".to_owned())
    );
    let error = render_with(
        with(|budget| budget.max_output_bytes = 5),
        &document,
        &terminated,
    )
    .expect_err("the final newline is part of the output");
    assert_eq!(
        error.kind(),
        FormatErrorKind::OutputBytes {
            limit: 5,
            observed: 6,
        }
    );
}

#[test]
fn doc_nodes_budget_counts_the_whole_arena() {
    let single = Doc::text("x");
    assert_eq!(single.node_count(), 1);
    assert_eq!(
        render_with(with(|budget| budget.max_doc_nodes = 1), &single, &options()),
        Ok("x".to_owned())
    );
    let error = render_with(with(|budget| budget.max_doc_nodes = 0), &single, &options())
        .expect_err("an empty node budget cannot hold a leaf");
    assert_eq!(
        error.kind(),
        FormatErrorKind::DocNodes {
            limit: 0,
            observed: 1,
        }
    );

    let concatenated = Doc::concat([Doc::text("a"), Doc::text("b"), Doc::text("c")]);
    assert_eq!(
        concatenated.node_count(),
        4,
        "one concat node and three leaves"
    );
    assert_eq!(
        render_with(
            with(|budget| budget.max_doc_nodes = 4),
            &concatenated,
            &options()
        ),
        Ok("abc".to_owned())
    );
    let error = render_with(
        with(|budget| budget.max_doc_nodes = 3),
        &concatenated,
        &options(),
    )
    .expect_err("one node below the arena size must fail");
    assert_eq!(
        error.kind(),
        FormatErrorKind::DocNodes {
            limit: 3,
            observed: 4,
        }
    );
}

#[test]
fn nesting_depth_budget_is_check_before_layout() {
    let document = Doc::text("x").group();
    assert_eq!(
        render_with(
            with(|budget| budget.max_nesting_depth = 2),
            &document,
            &options()
        ),
        Ok("x".to_owned())
    );
    let error = render_with(
        with(|budget| budget.max_nesting_depth = 1),
        &document,
        &options(),
    )
    .expect_err("the leaf sits one level below the group");
    assert_eq!(
        error.kind(),
        FormatErrorKind::NestingDepth {
            limit: 1,
            observed: 2,
        }
    );
}

#[test]
fn layout_probe_budget_bounds_lookahead_work() {
    let document = Doc::concat([Doc::text("alpha"), Doc::soft_line(), Doc::text("beta")]).group();
    let options = options();

    let rendered = Renderer::default()
        .render(&document, &options)
        .expect("render");
    let probes = rendered.statistics.probe_steps;
    assert!(probes > 0, "a group must probe at least once");

    assert_eq!(
        render_with(
            with(|budget| budget.max_layout_probe_steps = probes),
            &document,
            &options
        ),
        Ok(rendered.text.clone())
    );
    let error = render_with(
        with(|budget| budget.max_layout_probe_steps = probes - 1),
        &document,
        &options,
    )
    .expect_err("one probe step below the observation must fail");
    assert_eq!(
        error.kind(),
        FormatErrorKind::LayoutProbeSteps {
            limit: probes - 1,
            observed: probes,
        }
    );
}

#[test]
fn a_budget_at_every_observed_measurement_reproduces_the_text() {
    let document = Doc::concat([
        Doc::text("["),
        Doc::concat([
            Doc::hard_line(),
            Doc::concat([Doc::text("alpha"), Doc::soft_line(), Doc::text("beta")]).group(),
        ])
        .indent(),
        Doc::hard_line(),
        Doc::text("]"),
    ])
    .with_source("[]");
    let options = options();
    let rendered = Renderer::default()
        .render(&document, &options)
        .expect("render");
    let statistics = rendered.statistics;

    let exact = FormatBudget {
        max_input_bytes: statistics.input_bytes,
        max_output_bytes: statistics.output_bytes,
        max_doc_nodes: statistics.doc_nodes,
        max_nesting_depth: statistics.max_depth,
        max_layout_probe_steps: statistics.probe_steps,
    };
    assert_eq!(
        render_with(exact, &document, &options),
        Ok(rendered.text.clone()),
        "a budget equal to the observation is inclusive"
    );

    // Raising any limit can only keep the same text (monotone accounting).
    let raised = FormatBudget {
        max_input_bytes: statistics.input_bytes + 1_000,
        max_output_bytes: statistics.output_bytes + 1_000,
        max_doc_nodes: statistics.doc_nodes + 1_000,
        max_nesting_depth: statistics.max_depth + 1_000,
        max_layout_probe_steps: statistics.probe_steps + 1_000,
    };
    assert_eq!(render_with(raised, &document, &options), Ok(rendered.text));
}

#[test]
fn budget_accounting_is_monotone_for_growing_documents() {
    let options = options();
    let mut previous = RenderStatistics::default();
    for count in [1usize, 2, 4, 8, 16] {
        let document = Doc::concat((0..count).map(|index| Doc::text(format!("x{index}"))));
        let rendered = Renderer::default()
            .render(&document, &options)
            .expect("render");
        let statistics = rendered.statistics;
        assert!(statistics.input_bytes >= previous.input_bytes);
        assert!(statistics.output_bytes >= previous.output_bytes);
        assert!(statistics.doc_nodes >= previous.doc_nodes);
        assert_eq!(statistics.output_bytes, rendered.text.len());
        assert_eq!(statistics.doc_nodes, document.node_count());
        previous = statistics;
    }
}

#[test]
fn deeply_nested_documents_fail_by_budget_not_by_stack_overflow() {
    // A tree-shaped representation with a recursive destructor would overflow
    // the stack while dropping this value; the arena does not. The renderer
    // must fail at the depth budget, before any deep traversal.
    let mut document = Doc::text("x");
    for _ in 0..50_000 {
        document = document.indent();
    }
    assert_eq!(document.node_count(), 50_001);

    let error = Renderer::default()
        .render(&document, &options())
        .expect_err("the default depth budget must reject this document");
    assert_eq!(
        error.kind(),
        FormatErrorKind::NestingDepth {
            limit: FormatBudget::DEFAULT_MAX_NESTING_DEPTH,
            observed: FormatBudget::DEFAULT_MAX_NESTING_DEPTH + 1,
        }
    );
}

#[test]
fn very_large_documents_fail_by_budget() {
    let leaf = Doc::text("x");
    let document = Doc::concat(std::iter::repeat_n(leaf, 200_000));
    assert_eq!(document.node_count(), 200_001);

    let error = Renderer::default()
        .render(&document, &options())
        .expect_err("the default node budget must reject this document");
    assert_eq!(
        error.kind(),
        FormatErrorKind::DocNodes {
            limit: FormatBudget::DEFAULT_MAX_DOC_NODES,
            observed: 200_001,
        }
    );
}

#[test]
fn failed_renders_do_not_accumulate_state() {
    let document = Doc::concat((0..32).map(|index| Doc::text(format!("t{index}"))));
    let nodes = document.node_count();
    let renderer = Renderer::new(with(|budget| budget.max_output_bytes = 4));
    let options = options();

    for _ in 0..64 {
        let error = renderer
            .render(&document, &options)
            .expect_err("the document is wider than four bytes");
        assert!(matches!(error.kind(), FormatErrorKind::OutputBytes { .. }));
        assert_eq!(error.statistics().doc_nodes, nodes);
        assert_eq!(document.node_count(), nodes);
        // The error owns a snapshot and no reference: it is `'static`.
        fn assert_static<T: 'static>(_: &T) {}
        assert_static(&error);
    }
}

#[test]
fn text_leaves_are_validated_before_any_budget_arithmetic() {
    let document = Doc::text("a\r\nb");
    let error = Renderer::default()
        .render(&document, &FormatOptions::default())
        .expect_err("CRLF inside a text leaf is rejected");
    assert!(matches!(
        error.kind(),
        FormatErrorKind::TextContainsLineBreak { .. }
    ));
}
