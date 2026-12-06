//! Failure, budget and adversarial-input contracts.
//!
//! These tests are intentionally black-box: they call the public formatter and
//! assert that a refusal yields no candidate, that budgets are structured, and
//! that deep or large inputs complete (or fail closed) without a stack
//! overflow.

use std::time::{Duration, Instant};

use arkts_format::{
    ArktsDocument, ArktsFormatError, FormatBudget, FormatErrorKind, default_options,
};
use arkts_syntax::ParseConfig;

fn format(source: &str, budget: FormatBudget) -> Result<String, ArktsFormatError> {
    arkts_format::format(source, ParseConfig::arkts(), &default_options(), budget)
        .map(|rendered| rendered.text)
}

#[test]
fn unterminated_literals_and_comments_are_lexical_refusals() {
    for source in [
        "const s = 'unterminated\n",
        "const t = `also unterminated\n",
        "/* comment without close\n",
    ] {
        let error = format(source, FormatBudget::default())
            .expect_err("unterminated trivia must be refused");
        assert!(
            matches!(error, ArktsFormatError::Lexical { .. }),
            "{source:?} produced {error:?}"
        );
        assert!(!error.to_string().is_empty());
    }
}

#[test]
fn unrecoverable_syntax_errors_and_error_nodes_are_refused() {
    for source in [
        "let x: = ;\n",
        "function {}\n",
        "export const = ;\n",
        "const s = 'x'\nconst t = `y\n",
    ] {
        let error =
            format(source, FormatBudget::default()).expect_err("invalid source must be refused");
        assert!(
            matches!(
                error,
                ArktsFormatError::Syntax { .. } | ArktsFormatError::Lexical { .. }
            ),
            "{source:?} produced {error:?}"
        );
    }
}

#[test]
fn mixed_line_endings_and_lone_carriage_returns_are_refused() {
    for source in ["const a=1\r\nconst b=2\n", "const a=1\rconst b=2"] {
        let error = format(source, FormatBudget::default())
            .expect_err("ambiguous line endings must be refused");
        assert!(matches!(error, ArktsFormatError::LineEndings { .. }));
    }
}

#[test]
fn crlf_bom_and_missing_final_newlines_are_preserved() {
    let rendered = format("const a=1\r\nconst b=2\r\n", FormatBudget::default()).expect("CRLF");
    assert_eq!(rendered, "const a = 1\r\nconst b = 2\r\n");

    let rendered = format("\u{feff}const a=1\n", FormatBudget::default()).expect("BOM");
    assert_eq!(rendered, "\u{feff}const a = 1\n");

    let rendered = format("const a=1", FormatBudget::default()).expect("no final newline");
    assert_eq!(rendered, "const a = 1");
}

#[test]
fn the_input_budget_is_structured_and_returns_no_text() {
    let error = format(
        "const a = 1\n",
        FormatBudget {
            max_input_bytes: 1,
            ..FormatBudget::default()
        },
    )
    .expect_err("input budget");
    match error {
        ArktsFormatError::Render(error) => match error.kind() {
            FormatErrorKind::InputBytes { limit, observed } => {
                assert_eq!(limit, 1);
                assert!(observed > limit);
            }
            kind => panic!("expected InputBytes, got {kind:?}"),
        },
        other => panic!("expected Render(InputBytes), got {other:?}"),
    }
}

#[test]
fn the_output_node_depth_and_probe_budgets_are_structured() {
    let source = "const a = { b: [1, 2, 3] }\n";
    for (budget, expected) in [
        (
            FormatBudget {
                max_output_bytes: 2,
                ..FormatBudget::default()
            },
            FormatErrorKind::OutputBytes {
                limit: 2,
                observed: 0,
            },
        ),
        (
            FormatBudget {
                max_doc_nodes: 1,
                ..FormatBudget::default()
            },
            FormatErrorKind::DocNodes {
                limit: 1,
                observed: 0,
            },
        ),
        (
            FormatBudget {
                max_nesting_depth: 1,
                ..FormatBudget::default()
            },
            FormatErrorKind::NestingDepth {
                limit: 1,
                observed: 0,
            },
        ),
        (
            FormatBudget {
                max_layout_probe_steps: 0,
                ..FormatBudget::default()
            },
            FormatErrorKind::LayoutProbeSteps {
                limit: 0,
                observed: 0,
            },
        ),
    ] {
        let error = format(source, budget).expect_err("budget must fail");
        let ArktsFormatError::Render(error) = error else {
            panic!("expected a render budget error");
        };
        match (error.kind(), expected) {
            (
                FormatErrorKind::OutputBytes { limit, observed },
                FormatErrorKind::OutputBytes {
                    limit: expected_limit,
                    ..
                },
            )
            | (
                FormatErrorKind::DocNodes { limit, observed },
                FormatErrorKind::DocNodes {
                    limit: expected_limit,
                    ..
                },
            )
            | (
                FormatErrorKind::NestingDepth { limit, observed },
                FormatErrorKind::NestingDepth {
                    limit: expected_limit,
                    ..
                },
            )
            | (
                FormatErrorKind::LayoutProbeSteps { limit, observed },
                FormatErrorKind::LayoutProbeSteps {
                    limit: expected_limit,
                    ..
                },
            ) => {
                assert_eq!(limit, expected_limit);
                assert!(observed > limit, "observed must exceed the inclusive limit");
            }
            (kind, expected) => panic!("expected {expected:?}, got {kind:?}"),
        }
    }
}

#[test]
fn asi_sensitive_returns_and_postfix_updates_keep_their_boundaries() {
    let source = "function f(){const value=1;return\nvalue}\n";
    let rendered = format(source, FormatBudget::default()).expect("ASI source");
    assert_eq!(
        rendered,
        "function f() {\n  const value = 1;\n  return\n  value\n}\n"
    );

    let postfix = "let i=0\ni++\n";
    assert_eq!(
        format(postfix, FormatBudget::default()).expect("postfix"),
        "let i = 0\ni++\n"
    );

    let errored = format("function f(){throw\n1}\n", FormatBudget::default())
        .expect_err("throw followed by a newline is a syntax error");
    assert!(matches!(errored, ArktsFormatError::Syntax { .. }));
}

#[test]
fn a_deep_call_chain_is_iterative_on_a_small_stack() {
    let mut source = String::from("const deep = a");
    for _ in 0..4000 {
        source.push_str(".b()");
    }
    source.push('\n');
    let result = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || format(&source, FormatBudget::default()))
        .expect("spawn formatter thread")
        .join()
        .expect("formatter must not panic or overflow the stack");
    let rendered = result.expect("a 4000-term chain is within the document budget");
    assert!(rendered.lines().count() >= 4000);
    assert!(rendered.starts_with("const deep = a.b()\n"));
    assert!(rendered.ends_with("  .b()\n"));
}

#[test]
fn a_deep_literal_fails_closed_instead_of_overflowing() {
    let depth = 2_000;
    let source = format!("const deep = {}{}\n", "[".repeat(depth), "]".repeat(depth));
    // The parser's own recovery is documented for the server's 2 MiB worker
    // stack; this test is about the formatter failing closed, not about
    // shrinking that stack.
    let result = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || format(&source, FormatBudget::default()))
        .expect("spawn formatter thread")
        .join()
        .expect("formatter must not panic or overflow the stack");
    let error = result.expect_err("the parser's recursion budget refuses this literal");
    assert!(matches!(error, ArktsFormatError::Syntax { .. }));
}

#[test]
fn a_large_file_has_a_time_and_document_node_baseline() {
    let mut source = String::with_capacity(256 * 1024);
    for index in 0..4_000 {
        source.push_str(&format!("const v{index}= {index}\n"));
    }
    for index in 0..400 {
        source.push_str(&format!(
            "function f{index}(a:number,b:number):number{{return a+b+{index}}}\n"
        ));
    }
    let input_bytes = source.len();
    let started = Instant::now();
    let rendered = arkts_format::format(
        &source,
        ParseConfig::arkts(),
        &default_options(),
        FormatBudget::default(),
    )
    .expect("large source formats");
    let elapsed = started.elapsed();
    println!(
        "large-file baseline: input {} bytes, output {} bytes, {} doc nodes, {} lines, {} ms",
        input_bytes,
        rendered.text.len(),
        rendered.statistics.doc_nodes,
        rendered.statistics.lines,
        elapsed.as_millis()
    );
    assert!(
        elapsed < Duration::from_secs(30),
        "large-file formatting took {elapsed:?}"
    );
    assert!(rendered.statistics.doc_nodes < FormatBudget::DEFAULT_MAX_DOC_NODES);
    assert!(
        rendered
            .text
            .contains("function f399(a: number, b: number): number {")
    );
}

#[test]
fn a_document_reuses_its_parse_for_repeated_renders() {
    let source = "const a=1\nfunction f(){return a}\n";
    let document = ArktsDocument::parse(source, ParseConfig::arkts()).expect("parse");
    let first = document
        .format(&default_options(), FormatBudget::default())
        .expect("first");
    let second = document
        .format(&default_options(), FormatBudget::default())
        .expect("second");
    assert_eq!(first.text, second.text);
}
