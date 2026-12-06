//! Property tests for the algebra's invariants.
//!
//! Generated documents cover text, verbatim, soft/hard lines, groups, nested
//! indentation, concatenation and `if_break`. The properties are the contract
//! the algebra promises its consumers:
//!
//! * no text leaf is dropped or reordered;
//! * a line exceeds `line_width` only because of an unbreakable leaf or a
//!   verbatim region (the generator keeps indentation narrower than the line);
//! * rendering never panics and is deterministic;
//! * budget boundaries are exact and monotone.

use hapx_format::{
    DegradationKind, Doc, FormatBudget, FormatErrorKind, FormatOptions, IndentStyle, LineEnding,
    Renderer,
};
use proptest::prelude::*;

#[derive(Clone, Debug)]
enum Shape {
    Text(String),
    Verbatim(String),
    Soft,
    Hard,
    Group(Box<Shape>),
    Indent(Box<Shape>),
    Concat(Vec<Shape>),
    IfBreak {
        broken: Box<Shape>,
        flat: Box<Shape>,
    },
}

fn text_leaf() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            Just('a'),
            Just('b'),
            Just('c'),
            Just(' '),
            Just('!'),
            Just('\t'),
            Just('é'),
            Just('你'),
        ],
        0..10,
    )
    .prop_map(|characters| characters.into_iter().collect())
}

fn verbatim_leaf() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            Just('a'),
            Just(' '),
            Just('\t'),
            Just('\n'),
            Just('\r'),
            Just('é'),
            Just('你'),
        ],
        0..12,
    )
    .prop_map(|characters| characters.into_iter().collect())
}

/// A document shape with every constructor, including `if_break`.
fn shape(depth: u32) -> BoxedStrategy<Shape> {
    let leaves = || {
        prop_oneof![
            text_leaf().prop_map(Shape::Text),
            verbatim_leaf().prop_map(Shape::Verbatim),
        ]
    };
    if depth == 0 {
        return leaves().boxed();
    }
    prop_oneof![
        5 => text_leaf().prop_map(Shape::Text),
        1 => verbatim_leaf().prop_map(Shape::Verbatim),
        1 => Just(Shape::Soft),
        1 => Just(Shape::Hard),
        2 => shape(depth - 1).prop_map(|inner| Shape::Group(Box::new(inner))),
        2 => shape(depth - 1).prop_map(|inner| Shape::Indent(Box::new(inner))),
        2 => prop::collection::vec(shape(depth - 1), 0..4).prop_map(Shape::Concat),
        2 => (shape(depth - 1), shape(depth - 1)).prop_map(|(broken, flat)| {
            Shape::IfBreak { broken: Box::new(broken), flat: Box::new(flat) }
        }),
    ]
    .boxed()
}

/// A document shape without `if_break`, so every text leaf is rendered.
fn ordered_shape(depth: u32) -> BoxedStrategy<Shape> {
    if depth == 0 {
        return prop_oneof![
            text_leaf().prop_map(Shape::Text),
            verbatim_leaf().prop_map(Shape::Verbatim),
        ]
        .boxed();
    }
    prop_oneof![
        5 => text_leaf().prop_map(Shape::Text),
        1 => verbatim_leaf().prop_map(Shape::Verbatim),
        1 => Just(Shape::Soft),
        1 => Just(Shape::Hard),
        2 => ordered_shape(depth - 1).prop_map(|inner| Shape::Group(Box::new(inner))),
        2 => ordered_shape(depth - 1).prop_map(|inner| Shape::Indent(Box::new(inner))),
        2 => prop::collection::vec(ordered_shape(depth - 1), 0..4).prop_map(Shape::Concat),
    ]
    .boxed()
}

fn build(shape: &Shape) -> Doc {
    match shape {
        Shape::Text(text) => Doc::text(text.as_str()),
        Shape::Verbatim(text) => Doc::verbatim(text.as_str()),
        Shape::Soft => Doc::soft_line(),
        Shape::Hard => Doc::hard_line(),
        Shape::Group(inner) => build(inner).group(),
        Shape::Indent(inner) => build(inner).indent(),
        Shape::Concat(children) => Doc::concat(children.iter().map(build)),
        Shape::IfBreak { broken, flat } => Doc::if_break(build(broken), build(flat)),
    }
}

fn text_leaves(shape: &Shape, leaves: &mut Vec<String>) {
    match shape {
        Shape::Text(text) => leaves.push(text.clone()),
        Shape::Verbatim(_) | Shape::Soft | Shape::Hard => {}
        Shape::Group(inner) | Shape::Indent(inner) => text_leaves(inner, leaves),
        Shape::Concat(children) => {
            for child in children {
                text_leaves(child, leaves);
            }
        }
        Shape::IfBreak { .. } => unreachable!("ordered shapes never contain if_break"),
    }
}

fn options() -> impl Strategy<Value = FormatOptions> {
    (
        prop_oneof![Just(IndentStyle::Spaces), Just(IndentStyle::Tabs)],
        0usize..=2,
        8usize..=40,
        prop_oneof![Just(LineEnding::Lf), Just(LineEnding::Crlf)],
        any::<bool>(),
    )
        .prop_map(
            |(indent_style, indent_width, line_width, line_ending, final_newline)| FormatOptions {
                indent_style,
                indent_width,
                line_width,
                line_ending,
                final_newline,
            },
        )
}

proptest! {
    #[test]
    fn every_text_leaf_appears_in_order(
        shape in ordered_shape(4),
        options in options(),
    ) {
        let document = build(&shape);
        let Ok(rendered) = Renderer::default().render(&document, &options) else {
            return Ok(());
        };
        let mut leaves = Vec::new();
        text_leaves(&shape, &mut leaves);

        let mut cursor = 0usize;
        for leaf in leaves {
            if leaf.is_empty() {
                continue;
            }
            let Some(position) = rendered.text[cursor..].find(&leaf) else {
                prop_assert!(
                    false,
                    "text leaf {:?} is missing after byte {} of {:?}",
                    leaf,
                    cursor,
                    rendered.text
                );
                return Ok(());
            };
            cursor += position + leaf.len();
        }
    }

    #[test]
    fn a_line_exceeds_the_width_only_for_unbreakable_or_verbatim_text(
        shape in shape(4),
        options in options(),
    ) {
        let document = build(&shape);
        let Ok(rendered) = Renderer::default().render(&document, &options) else {
            return Ok(());
        };
        for (index, line) in rendered.text.lines().enumerate() {
            let line_number = index + 1;
            // Measure the logical line the consumer sees. `str::lines()` treats
            // CRLF as one terminator, so a verbatim trailing CR absorbed by
            // the line ending is not a content column.
            // Measure in the documented layout unit: one column per Unicode
            // scalar value, with a tab as wide as one indentation level.
            let columns = line.chars().fold(0usize, |width, character| {
                width
                    + if character == '\t' {
                        options.indent_width
                    } else {
                        1
                    }
            });
            if columns <= options.line_width {
                continue;
            }
            let degradation = rendered
                .degradations
                .iter()
                .find(|degradation| degradation.line == line_number);
            prop_assert!(
                degradation.is_some(),
                "line {} is {} columns wide but carries no degradation: {:?}",
                line_number,
                columns,
                rendered.text
            );
            let degradation = degradation.expect("checked above");
            prop_assert!(
                matches!(
                    degradation.kind,
                    DegradationKind::UnbreakableToken | DegradationKind::Verbatim
                ),
                "unexpected degradation kind {:?} on line {}",
                degradation.kind,
                line_number
            );
            prop_assert_eq!(degradation.columns, columns);
        }
    }

    #[test]
    fn rendering_never_panics(shape in shape(4), options in options()) {
        let document = build(&shape);
        let _ = Renderer::default().render(&document, &options);
    }

    #[test]
    fn rendering_is_deterministic(shape in shape(4), options in options()) {
        let document = build(&shape);
        let first = Renderer::default().render(&document, &options);
        let second = Renderer::default().render(&document, &options);
        prop_assert_eq!(first, second);
    }

    #[test]
    fn budget_boundaries_are_exact_and_monotone(
        shape in shape(4),
        options in options(),
    ) {
        let document = build(&shape);
        let Ok(rendered) = Renderer::default().render(&document, &options) else {
            return Ok(());
        };
        let statistics = rendered.statistics;
        let exact = FormatBudget {
            max_input_bytes: statistics.input_bytes,
            max_output_bytes: statistics.output_bytes,
            max_doc_nodes: statistics.doc_nodes,
            max_nesting_depth: statistics.max_depth,
            max_layout_probe_steps: statistics.probe_steps,
        };

        let repeated = Renderer::new(exact)
            .render(&document, &options)
            .expect("a budget equal to the observation must succeed");
        prop_assert_eq!(repeated.text, rendered.text.clone());

        if statistics.input_bytes > 0 {
            let error = Renderer::new(FormatBudget {
                max_input_bytes: statistics.input_bytes - 1,
                ..exact
            })
            .render(&document, &options)
            .expect_err("one input byte below the observation must fail");
            prop_assert_eq!(
                error.kind(),
                FormatErrorKind::InputBytes {
                    limit: statistics.input_bytes - 1,
                    observed: statistics.input_bytes,
                }
            );
        }

        if statistics.output_bytes > 0 {
            let error = Renderer::new(FormatBudget {
                max_output_bytes: statistics.output_bytes - 1,
                ..exact
            })
            .render(&document, &options)
            .expect_err("one output byte below the observation must fail");
            prop_assert_eq!(
                error.kind(),
                FormatErrorKind::OutputBytes {
                    limit: statistics.output_bytes - 1,
                    observed: statistics.output_bytes,
                }
            );
        }

        if statistics.doc_nodes > 0 {
            let error = Renderer::new(FormatBudget {
                max_doc_nodes: statistics.doc_nodes - 1,
                ..exact
            })
            .render(&document, &options)
            .expect_err("one node below the observation must fail");
            prop_assert_eq!(
                error.kind(),
                FormatErrorKind::DocNodes {
                    limit: statistics.doc_nodes - 1,
                    observed: statistics.doc_nodes,
                }
            );
        }

        if statistics.max_depth > 0 {
            let error = Renderer::new(FormatBudget {
                max_nesting_depth: statistics.max_depth - 1,
                ..exact
            })
            .render(&document, &options)
            .expect_err("one level below the observation must fail");
            prop_assert_eq!(
                error.kind(),
                FormatErrorKind::NestingDepth {
                    limit: statistics.max_depth - 1,
                    observed: statistics.max_depth,
                }
            );
        }

        if statistics.probe_steps > 0 {
            let error = Renderer::new(FormatBudget {
                max_layout_probe_steps: statistics.probe_steps - 1,
                ..exact
            })
            .render(&document, &options)
            .expect_err("one probe step below the observation must fail");
            prop_assert_eq!(
                error.kind(),
                FormatErrorKind::LayoutProbeSteps {
                    limit: statistics.probe_steps - 1,
                    observed: statistics.probe_steps,
                }
            );
        }
    }
}
