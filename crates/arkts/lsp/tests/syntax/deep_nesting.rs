//! Recursion-budget regression tests for the recursive-descent parser.
//!
//! Background (see the "Recursion budget" section of `syntax::parser`): the
//! parser used to overflow the stack and abort the process on ~135 nested
//! statements when it ran on a 2 MiB thread — the stack `std::thread::spawn`
//! gives, and the one the server's request/task pool uses. Rust test threads
//! already run with a 2 MiB stack, so every plain `#[test]` here parses on
//! the *real* target stack; the boundary cases additionally spawn an
//! explicitly sized 2 MiB thread so the contract is visible in the test.
//!
//! # Two layers, because the parser is not the only walk
//!
//! The budget bounds the *parser*, not the CST. The Pratt expression loop
//! builds `a.b.c…`, `f()()()…` and `x[0][0]…` chains iteratively, so those
//! trees nest once per token with no budget unit spent, and every later walk
//! over them has to be iterative of its own accord. The second half of this
//! file is that contract, and it drives the **query route** rather than a
//! bare parse: `ModuleGraph::load` builds each file's namespace and label
//! indexes, and the feature entry points below run over the loaded module, so
//! a walk that recurses per node aborts *here*. The first half is the
//! parser-budget contract, which a bare parse does cover.
//!
//! The tests are hermetic: generated input only, no DevEco installation, no
//! external tools. The numbers they pin come from `examples/nesting_probe.rs`:
//! the parser-budget half from `nesting_probe <shape> <depth> [stack_kib]`
//! (deepest nesting that parses clean on a 2 MiB stack, and the smallest stack
//! each boundary depth still needs), and the query-route half from
//! `nesting_probe query <shape> <depth> [stack_kib]`, which runs the same
//! module-graph route this file's second half does. Measured on the pre-fix
//! build with that mode and a binary search over the depth: `member` answered
//! at 3000 and died at 3100 in `NamespaceIndex::build`, and at 8300 / 8800 in
//! `LabelIndex::build` once the namespace walk was fixed — both answer at
//! 60 000 now. The caret search inside `document_highlight` is covered by the
//! query-route guard below, but **not** by this probe: the probe's only caret
//! is `Position::new(0, 0)` and the `member` fixture's occurrence is on a
//! later line, so `document_highlight` returns before `classify` at every
//! depth. (An earlier revision of this doc quoted a 5800 / 6000 caret
//! boundary that the shipped probe cannot produce; `W2-review` F4.)

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use arkts_lsp::analysis::check::CheckProfile;
use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::project::manifest::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::error::SyntaxErrorKind;
use arkts_lsp::syntax::{
    GreenNode, Item, ItemKind, ParseConfig, ParseOutput, SyntaxError, SyntaxKind, parse_module,
    parse_with_config,
};
use arkts_lsp::text::{Document, path_to_uri};
use lsp_types::Position;
use text_size::TextSize;

/// The stack the server's worker threads have, and the stack these tests
/// verify the parser against.
const WORKER_STACK_BYTES: usize = 2 * 1024 * 1024;

/// A generated input of `depth` nested constructs of one shape.
///
/// Every shape the parser recurses through is represented; `"decorators"` and
/// `"class"` are the shapes that are deliberately *not* guarded by the budget
/// (see `unbudgeted_shapes_are_bounded_by_iteration`).
fn deep(shape: &str, depth: usize) -> String {
    match shape {
        "block" => format!("{}{}", "{ ".repeat(depth), "} ".repeat(depth)),
        "while" => format!("{}{}", "while (a) { ".repeat(depth), "} ".repeat(depth)),
        "if" => format!("{}{}", "if (a) { ".repeat(depth), "} ".repeat(depth)),
        "elseif" => format!("if (a) {{}} {}", "else if (a) {} ".repeat(depth)),
        "try" => format!(
            "{}x{}",
            "try { ".repeat(depth),
            "} finally { } ".repeat(depth)
        ),
        "switch" => format!(
            "{}x{}",
            "switch (a) { case 1: ".repeat(depth),
            "} ".repeat(depth)
        ),
        "nestedfn" => format!(
            "{}1{}",
            (0..depth)
                .map(|index| format!("function f{index}() {{ "))
                .collect::<String>(),
            "} ".repeat(depth)
        ),
        "ifnobrace" => format!("{}x;", "if (a) ".repeat(depth)),
        "whilenobrace" => format!("{}x;", "while (a) ".repeat(depth)),
        "label" => format!("{}x;", "l: ".repeat(depth)),
        "arrow" => format!("let x = {}1;", "() => ".repeat(depth)),
        // A `new` chain: the callee of a `new` is a prefix expression, not a
        // `parse_expression_bp` operand, so this cycle is charged at
        // `parse_new_expression` itself (measured boundary 125, one refusal at
        // 126 — `nesting_probe new <depth>`).
        "new" => format!("let x = {}A();", "new ".repeat(depth)),
        "arrowblock" => format!(
            "let x = {}1{};",
            "() => { return ".repeat(depth),
            "; } ".repeat(depth)
        ),
        "paren" => format!("let x = {}1{};", "(".repeat(depth), ")".repeat(depth)),
        "array" => format!("let x = {}1{};", "[".repeat(depth), "]".repeat(depth)),
        "call" => format!("f({}1{});", "f(".repeat(depth), ")".repeat(depth)),
        "ternary" => format!("let x = {}1{};", "a ? ".repeat(depth), " : 1".repeat(depth)),
        "template" => format!("let x = `{}a{}`;", "${`".repeat(depth), "`}".repeat(depth)),
        "type" => format!("let x: {}number{};", "(".repeat(depth), ")".repeat(depth)),
        "typeliteral" => format!(
            "let x: {}number{};",
            "{ p: ".repeat(depth),
            " }".repeat(depth)
        ),
        "typearray" => format!(
            "let x: {}number{};",
            "Array<".repeat(depth),
            ">".repeat(depth)
        ),
        // Recursion that does not pass through `parse_items` /
        // `parse_expression_bp` / `parse_type_bp`: type-operator chains and
        // destructuring patterns, which are guarded at their own production.
        "keyof" => format!("let x: {}number;", "keyof ".repeat(depth)),
        "arraypattern" => format!("const {}a{} = x;", "[".repeat(depth), "]".repeat(depth)),
        "objectpattern" => format!(
            "const {}a{} = x;",
            "{ p: ".repeat(depth),
            " }".repeat(depth)
        ),
        "parampattern" => format!(
            "function f({}a{}) {{}}",
            "[".repeat(depth),
            "]".repeat(depth)
        ),
        // A class *expression* nested inside a method body of another class
        // expression: a real recursive-descent surface (see
        // `class_expression_nesting_charges_the_budget_and_recovers`). The
        // flat header of a class expression is a token scan, so
        // `class extends (class extends (… ) {}) {}` — nesting through the
        // *heritage* — is iterative and never reaches the budget, exactly like
        // a class declaration's header.
        "classexpr" => format!(
            "{}0;{}",
            (0..depth)
                .map(|_| "const C = class { m() { ".to_string())
                .collect::<String>(),
            "} }; ".repeat(depth)
        ),
        "classexprheritage" => {
            let mut inner = String::from("Base");
            for _ in 0..depth {
                inner = format!("class extends ({inner}) {{ m() {{}} }}");
            }
            format!("const C = {inner};")
        }
        // A nested object literal is a genuine recursive-descent surface: a
        // member's value is parsed by `parse_expression_bp`, so each level
        // charges the budget (measured boundary 125, one refusal at 126 —
        // `nesting_probe object <depth>`). Decorator chains are consumed by a
        // loop and a class declaration cannot appear in a class body at all, so
        // those two stay uncharted.
        "object" => format!("let x = {}1{};", "{ a: ".repeat(depth), " }".repeat(depth)),
        "decorators" => format!("{}class A {{}}", "@d ".repeat(depth)),
        "class" => format!(
            "{}x{}",
            (0..depth)
                .map(|index| format!("class C{index} {{ "))
                .collect::<String>(),
            "} ".repeat(depth)
        ),
        // Left-nested expression chains: built iteratively by the Pratt loop,
        // so they charge no budget units at all.
        "member" => format!("let x = a{};", ".b".repeat(depth)),
        "binary" => format!("let x = {}1;", "1+".repeat(depth)),
        "callchain" => format!("let x = f(){};", "()".repeat(depth)),
        "elem" => format!("let x = a{};", "[0]".repeat(depth)),
        other => panic!("unknown shape {other}"),
    }
}

/// The shapes whose chain of productions is recursive descent, i.e. the ones
/// the budget must bound.
const GUARDED_SHAPES: &[&str] = &[
    "block",
    "while",
    "if",
    "elseif",
    "try",
    "switch",
    "nestedfn",
    "ifnobrace",
    "whilenobrace",
    "label",
    "arrow",
    "arrowblock",
    "new",
    "paren",
    "array",
    "object",
    "call",
    "ternary",
    "template",
    "type",
    "typeliteral",
    "typearray",
    "keyof",
    "arraypattern",
    "objectpattern",
    "parampattern",
];

fn nesting_errors(output: &ParseOutput) -> Vec<&SyntaxError> {
    output
        .errors
        .iter()
        .filter(|error| error.kind == Some(SyntaxErrorKind::NestingTooDeep))
        .collect()
}

fn parse_on_stack(source: &str, stack_bytes: usize) -> ParseOutput {
    let source = source.to_string();
    thread::Builder::new()
        .stack_size(stack_bytes)
        .spawn(move || parse_module(&source))
        .expect("spawn parser thread")
        .join()
        .expect("parser thread must return, not abort")
}

fn parse_static_on_stack(source: &str, stack_bytes: usize) -> ParseOutput {
    let source = source.to_string();
    thread::Builder::new()
        .stack_size(stack_bytes)
        .spawn(move || parse_with_config(&source, ParseConfig::ets_static()))
        .expect("spawn parser thread")
        .join()
        .expect("parser thread must return, not abort")
}

/// Item names of the module AST, depth-first, used to prove recovery did not
/// truncate the file.
fn item_names(items: &[Item]) -> Vec<String> {
    let mut names = Vec::new();
    for item in items {
        if let Some(name) = &item.name {
            names.push(name.to_string());
        }
        names.extend(item_names(&item.members));
    }
    names
}

fn assert_lossless(source: &str, output: &ParseOutput) {
    assert_eq!(
        output.green.text(),
        source,
        "the CST must reconstruct the input exactly, however deep it is"
    );
}

#[test]
fn plausible_nesting_of_every_shape_parses_clean() {
    // 32 levels is far past anything hand-written; the budget allows at least
    // 41 of even the most expensive shape (measured in `syntax::parser`).
    for shape in GUARDED_SHAPES {
        let source = deep(shape, 32);
        let output = parse_module(&source);
        assert!(
            output.errors.is_empty(),
            "{shape} at depth 32 must be accepted, got {:?}",
            output.errors
        );
        assert_lossless(&source, &output);
    }
}

#[test]
fn hand_written_nesting_is_far_below_the_budget() {
    // A realistic ArkTS file: nested classes/methods/control flow, ~10 levels
    // of constructs at the deepest point, none of them generated.
    let source = r#"
@Entry
@Component
struct Index {
  build() {
    Column() {
      ForEach(this.items, (item: Item) => {
        if (item.visible) {
          Row() {
            ForEach(item.children, (child: Child) => {
              if (child.valid) {
                Text(child.label)
              }
            })
          }
        }
      })
    }
  }
}
"#;
    let output = parse_module(source);
    assert!(output.errors.is_empty(), "{:?}", output.errors);
    assert_lossless(source, &output);
}

/// The deepest generated input of `shape` that still parses without a
/// diagnostic, found by binary search over the depth. Never exceeds the
/// budget, so the search itself runs far below the stack limit.
fn deepest_clean_depth(shape: &str) -> usize {
    let clean = |depth: usize| parse_module(&deep(shape, depth)).errors.is_empty();
    let mut low = 1;
    // The budget allows at most 128 source levels of any shape; 512 is a
    // safe upper bound for a "not clean any more" depth.
    let mut high = 512;
    assert!(!clean(high), "{shape} at 512 must exceed the budget");
    while high - low > 1 {
        let middle = (low + high) / 2;
        if clean(middle) {
            low = middle;
        } else {
            high = middle;
        }
    }
    low
}

#[test]
fn boundary_parses_clean_and_the_next_level_recovers_deterministically() {
    // Representatives of each production family: a statement chain, an
    // expression chain, a type chain, and an arrow body.
    for shape in ["paren", "call", "switch", "type", "typeliteral", "arrow"] {
        let boundary = deepest_clean_depth(shape);
        assert!(
            boundary >= 32,
            "{shape} must allow plausible nesting, got {boundary}"
        );
        let clean = parse_module(&deep(shape, boundary));
        assert!(
            clean.errors.is_empty(),
            "{shape} at its boundary {boundary} must be clean, got {:?}",
            clean.errors
        );
        let over = parse_module(&deep(shape, boundary + 1));
        assert_eq!(
            over.errors.len(),
            1,
            "{shape} one level past the boundary must report exactly one \
             recovery diagnostic, got {:?}",
            over.errors
        );
        assert_eq!(
            over.errors[0].kind,
            Some(SyntaxErrorKind::NestingTooDeep),
            "{shape} past the boundary must report the depth diagnostic"
        );
    }
}

/// The `new` chain is a genuine recursive-descent surface, and the one the
/// budget originally missed: `parse_new_expression` reads its callee with
/// `parse_prefix_expression`, so `new new … A()` reaches none of the
/// productions charged inside a `parse_expression_bp` operand and used to
/// recurse once per `new` with the counter untouched — the pre-charge parser
/// aborted the process on the 2 MiB worker stack (the audit measured 5038
/// repetitions; on a later tree `new 6000` survives and `new 8000` aborts, so
/// the boundary is frame-layout dependent — what is stable is that **6000
/// does not abort**).
///
/// The numbers below are measured with `examples/nesting_probe.rs`
/// (`nesting_probe new <depth> [stack_kib]`), not derived:
/// `nesting_probe new 125` → `ok errors=0`, `nesting_probe new 126` →
/// `ok errors=1` with the one `NestingTooDeep` report anchored on the 126th
/// `new`, and `nesting_probe new 5000` / `new 20000` → `ok errors=1`.
#[test]
fn new_chain_nesting_charges_the_budget_and_recovers() {
    let boundary = deepest_clean_depth("new");
    assert_eq!(
        boundary, 125,
        "the measured boundary of a `new` chain: 125 levels clean, the 126th \
         refused"
    );
    let clean = parse_module(&deep("new", boundary));
    assert!(
        clean.errors.is_empty(),
        "`new` at its boundary {boundary} must be clean, got {:?}",
        clean.errors
    );
    assert_lossless(&deep("new", boundary), &clean);

    // One level past the boundary: exactly one refusal, anchored on the
    // refused `new` itself — the token the production would have opened at.
    let over = deep("new", boundary + 1);
    let output = parse_module(&over);
    assert_eq!(
        nesting_errors(&output).len(),
        1,
        "one level past the boundary reports one refusal, got {:?}",
        output.errors
    );
    let anchor = output.errors[0].range;
    let start = u32::from(anchor.start()) as usize;
    let end = u32::from(anchor.end()) as usize;
    assert_eq!(
        &over[start..end],
        "new",
        "the refusal must be anchored on the refused `new` token"
    );
    assert_eq!(
        over[..start].matches("new ").count(),
        boundary,
        "the anchor must be the first `new` past the boundary"
    );
    assert!(output.errors.len() <= 3, "the refusal must not cascade");
    assert_lossless(&over, &output);
    assert!(
        parse_module(&deep("new", 1))
            .green
            .contains_node(SyntaxKind::NewExpression),
        "the shape must build `new` expressions in the first place"
    );

    // Far past the budget: reported, never aborted, never a report per level.
    let far = deep("new", 20_000);
    let parse = parse_module(&far);
    assert_eq!(
        nesting_errors(&parse).len(),
        1,
        "20 000 `new`s must report exactly one depth diagnostic, got {:?}",
        parse.errors
    );
    assert!(
        parse.errors.len() <= 4,
        "and must not cascade, got {}: {:?}",
        parse.errors.len(),
        parse.errors
    );
    assert_lossless(&far, &parse);
    assert!(
        depth_of(&parse.green) < boundary + 8,
        "recovery must cap the CST at the budget, got {}",
        depth_of(&parse.green)
    );

    // The contract is stated against the 2 MiB stack the server's workers
    // get, so the deepest allowed input and an over-deep input are parsed on
    // exactly that. Before the charge existed this call aborted the process.
    let on_target = parse_on_stack(&deep("new", boundary), WORKER_STACK_BYTES);
    assert!(
        on_target.errors.is_empty(),
        "`new` at its boundary must fit the 2 MiB worker stack"
    );
    let over = parse_on_stack(&far, WORKER_STACK_BYTES);
    assert_eq!(
        nesting_errors(&over).len(),
        1,
        "`new` far past the budget must be reported, not aborted"
    );
    assert_lossless(&far, &over);
}

#[test]
fn every_guarded_shape_recovers_one_level_past_its_boundary() {
    for shape in GUARDED_SHAPES {
        let boundary = deepest_clean_depth(shape);
        assert!(boundary >= 32, "{shape} allows only {boundary} levels");
        let over = deep(shape, boundary + 1);
        let output = parse_module(&over);
        let depth_errors = nesting_errors(&output).len();
        assert!(
            (1..=2).contains(&depth_errors),
            "{shape} past the boundary must report one depth diagnostic per \
             refused production, got {depth_errors}: {:?}",
            output.errors
        );
        // Recovery must not cascade: at most one follow-up report from the
        // enclosing production that resumed after the refused construct.
        assert!(
            output.errors.len() <= depth_errors + 2,
            "{shape} recovery cascaded into {} diagnostics: {:?}",
            output.errors.len(),
            output.errors
        );
        assert_lossless(&over, &output);
    }
}

#[test]
fn far_past_the_budget_never_aborts_and_never_cascades() {
    // Plain `#[test]`: the 2 MiB test-thread stack is the real one — before
    // the budget existed, 140 nested `while`/`if` statements aborted here.
    for shape in GUARDED_SHAPES {
        for depth in [500, 5000] {
            let source = deep(shape, depth);
            let output = parse_module(&source);
            assert!(
                !nesting_errors(&output).is_empty(),
                "{shape} at depth {depth} must report the depth diagnostic"
            );
            assert!(
                output.errors.len() <= 4,
                "{shape} at depth {depth} must not cascade, got {}: {:?}",
                output.errors.len(),
                output.errors
            );
            assert_lossless(&source, &output);
        }
    }
}

#[test]
fn recovery_keeps_later_code_parsing_and_reporting() {
    // The over-deep construct sits inside a function body; the declarations
    // after that function must still parse, still reach the AST, and still
    // report their own syntax error.
    let bodies = format!("{}{}", "{ ".repeat(5000), "} ".repeat(5000));
    let source =
        format!("function deep() {{ {bodies} }}\nlet after: number = ;\nconst later = 1;\n");
    let output = parse_module(&source);
    assert_eq!(
        nesting_errors(&output).len(),
        1,
        "one depth report for the over-deep construct: {:?}",
        output.errors
    );
    let later_errors: Vec<&SyntaxError> = output
        .errors
        .iter()
        .filter(|error| error.kind != Some(SyntaxErrorKind::NestingTooDeep))
        .collect();
    assert_eq!(
        later_errors.len(),
        1,
        "the later `= ;` must still be reported: {:?}",
        output.errors
    );
    assert_eq!(
        later_errors[0].kind,
        Some(SyntaxErrorKind::ExpressionExpected),
        "later diagnostics keep their own kind"
    );
    let names = item_names(&output.module.items);
    assert!(
        names.iter().any(|name| name == "deep"),
        "the function before the deep construct must survive: {names:?}"
    );
    assert!(
        names.iter().any(|name| name == "after") && names.iter().any(|name| name == "later"),
        "declarations after the deep construct must still parse: {names:?}"
    );
    assert_lossless(&source, &output);
}

#[test]
fn over_deep_input_recovers_inside_an_argument_list() {
    // Recovery must also keep a *closed* enclosing construct intact: the call
    // still closes, the argument after the over-deep one still parses, and
    // the module keeps its following declaration.
    let deep = format!("{}1{}", "(".repeat(5000), ")".repeat(5000));
    let source = format!("f({deep}, tail);\nlet after = 1;\n");
    let output = parse_module(&source);
    assert!(!nesting_errors(&output).is_empty());
    let names = item_names(&output.module.items);
    assert!(
        names.iter().any(|name| name == "after"),
        "the declaration after the call must survive: {names:?}"
    );
    assert_lossless(&source, &output);
}

#[test]
fn deep_input_is_deterministic() {
    for shape in ["while", "paren", "switch", "arrow", "type"] {
        let source = deep(shape, 500);
        let first = parse_module(&source);
        let second = parse_module(&source);
        let fingerprint = |output: &ParseOutput| {
            output
                .errors
                .iter()
                .map(|error| {
                    (
                        error.range,
                        error.kind.map(|kind| format!("{kind:?}")),
                        error.message.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            fingerprint(&first),
            fingerprint(&second),
            "{shape} must report the same diagnostics twice"
        );
        assert_eq!(first.green.text(), second.green.text());
    }
}

#[test]
fn boundary_and_over_deep_inputs_survive_an_explicit_two_mib_thread() {
    // The budget's contract is stated against an explicitly sized 2 MiB
    // thread (see the module documentation's arithmetic), so the deepest
    // allowed input and a far-over-budget input are parsed on exactly that.
    for shape in ["while", "try", "paren", "switch", "arrow", "type"] {
        let boundary = deepest_clean_depth(shape);
        let on_target = parse_on_stack(&deep(shape, boundary), WORKER_STACK_BYTES);
        assert!(
            on_target.errors.is_empty(),
            "{shape} at its boundary must fit the 2 MiB worker stack"
        );
        let over = parse_on_stack(&deep(shape, 5000), WORKER_STACK_BYTES);
        assert!(
            !nesting_errors(&over).is_empty(),
            "{shape} far past the budget must be reported, not aborted"
        );
    }
}

/// A class expression is a genuine recursive-descent surface: it reaches
/// itself through the initializer's expression, the class item, the member
/// list and the method body it contains. It is deliberately **not** in
/// [`GUARDED_SHAPES`], whose
/// [`plausible_nesting_of_every_shape_parses_clean`] floor is 32 levels: this
/// shape spends more budget units per source level than any other in the
/// table (a statement, an expression, the class expression itself, the member
/// list, the member item and the method body), so its measured allowance is
/// 20 clean levels with the 21st reporting. That is still far past anything
/// hand-written, and the shape is safe by the same argument as every other
/// guarded one: the budget, not the input, decides the depth.
#[test]
fn class_expression_nesting_charges_the_budget_and_recovers() {
    let boundary = deepest_clean_depth("classexpr");
    assert!(
        boundary >= 16,
        "a class expression must allow plausible nesting, got {boundary}"
    );
    let clean = parse_module(&deep("classexpr", boundary));
    assert!(
        clean.errors.is_empty(),
        "classexpr at its boundary {boundary} must be clean, got {:?}",
        clean.errors
    );
    assert_lossless(&deep("classexpr", boundary), &clean);

    let over = deep("classexpr", boundary + 1);
    let output = parse_module(&over);
    assert_eq!(
        nesting_errors(&output).len(),
        1,
        "one level past the boundary reports one refusal, got {:?}",
        output.errors
    );
    assert!(
        output.errors.len() <= 3,
        "the refusal must not cascade: {:?}",
        output.errors
    );
    assert_lossless(&over, &output);

    // Far past the budget: reported, never aborted, never a report per level.
    let far = deep("classexpr", 20000);
    let output = parse_module(&far);
    assert!(
        !nesting_errors(&output).is_empty(),
        "20 000 nested class expressions must report the depth diagnostic"
    );
    assert!(
        output.errors.len() <= 4,
        "and must not cascade, got {}: {:?}",
        output.errors.len(),
        output.errors
    );
    assert_lossless(&far, &output);

    // The contract is stated against the 2 MiB stack the server's workers
    // get, so the deepest allowed input and an over-deep input are parsed on
    // exactly that.
    let on_target = parse_on_stack(&deep("classexpr", boundary), WORKER_STACK_BYTES);
    assert!(
        on_target.errors.is_empty(),
        "classexpr at its boundary must fit the 2 MiB worker stack"
    );
    let over = parse_on_stack(&deep("classexpr", 20000), WORKER_STACK_BYTES);
    assert!(
        !nesting_errors(&over).is_empty(),
        "classexpr far past the budget must be reported, not aborted"
    );
    assert_lossless(&deep("classexpr", 20000), &over);

    assert!(
        parse_module(&deep("classexpr", 1))
            .green
            .contains_node(SyntaxKind::ClassExpression),
        "the shape must build class expressions in the first place"
    );
}

/// Nesting through a class expression's *heritage* is a flat token scan, not
/// a recursive production (the header of a class expression is a class
/// declaration's header), so it is bounded by iteration like the other
/// unbudgeted shapes — and the CST stays shallow.
#[test]
fn class_expression_heritage_nesting_is_flat_in_the_cst() {
    let source = deep("classexprheritage", 5000);
    let output = parse_module(&source);
    assert!(
        nesting_errors(&output).is_empty(),
        "a heritage clause is a flat header, got {:?}",
        output.errors
    );
    assert_lossless(&source, &output);
    assert!(
        output.green.contains_node(SyntaxKind::ClassExpression),
        "the outermost heritage still parses as a class expression"
    );
    assert!(depth_of(&output.green) < 64, "the CST must stay shallow");
}

#[test]
fn unbudgeted_shapes_are_bounded_by_iteration() {
    // These shapes never reach the budget, and that is by design, not by
    // accident: decorator chains are consumed by a loop, and a `class`
    // declaration inside a class body is member junk (TS 1068) rather than a
    // recursive production. A depth far past the budget is therefore accepted
    // with no depth diagnostic at all. (A nested object literal used to be on
    // this list while its body was a flat token run with an explicit depth
    // counter; structured member values now make it a budgeted surface, see
    // [`nested_object_literals_are_a_budgeted_recursion_surface`].)
    for shape in ["decorators", "class"] {
        let source = deep(shape, 5000);
        let output = parse_module(&source);
        assert!(
            nesting_errors(&output).is_empty(),
            "{shape} is not a recursion-budget surface, got {:?}",
            output.errors
        );
        assert_lossless(&source, &output);
    }
    assert!(parse_module(&deep("decorators", 5000)).errors.is_empty());
}

#[test]
fn nested_object_literals_are_a_budgeted_recursion_surface() {
    // The structured member parser reads a `key: value` value with
    // `parse_expression_bp`, so nested literals now nest through the same
    // production every other expression form does. The budget bounds them, and
    // the CST carries one member node and one nested literal per level.
    let boundary = deepest_clean_depth("object");
    assert!(
        boundary >= 32,
        "object nesting must allow plausible nesting, got {boundary}"
    );
    assert!(
        parse_module(&deep("object", boundary)).errors.is_empty(),
        "object at its boundary {boundary} must be clean"
    );
    let over = deep("object", boundary + 1);
    let output = parse_module(&over);
    assert_eq!(
        nesting_errors(&output).len(),
        1,
        "one level past the boundary reports one refusal, got {:?}",
        output.errors
    );
    assert_lossless(&over, &output);

    // The structure is real: 5000 levels are refused, not flattened, and every
    // member is a node rather than a token run.
    let source = deep("object", 5000);
    let output = parse_module(&source);
    assert!(
        !nesting_errors(&output).is_empty(),
        "5000 nested literals must report the depth diagnostic"
    );
    assert_lossless(&source, &output);
    assert!(
        output.green.contains_node(SyntaxKind::PropertyAssignment),
        "an object-literal member is a structured node"
    );
    assert!(
        output.green.contains_node(SyntaxKind::ObjectExpression),
        "the value of a member is a nested object expression"
    );
}

/// The height of a green tree, computed iteratively (a recursive helper here
/// would measure the very thing these tests protect).
fn depth_of(root: &GreenNode) -> usize {
    let mut deepest = 0usize;
    let mut stack: Vec<(GreenNode, usize)> = vec![(root.clone(), 1usize)];
    while let Some((node, depth)) = stack.pop() {
        deepest = deepest.max(depth);
        for child in node.children() {
            if let arkts_lsp::syntax::GreenElement::Node(child) = child {
                stack.push((child, depth + 1));
            }
        }
    }
    deepest
}

#[test]
fn iterative_chains_are_parsed_and_torn_down_without_recursion() {
    // `a.b.c…`, `f()()()…` and `1+1+…` are legal TypeScript, built by a loop
    // in the Pratt parser, and unbounded by the recursion budget — so no
    // depth diagnostic may appear, and the deep green tree they build must
    // still be droppable, walkable and re-readable on a 2 MiB stack (before
    // the iterative `GreenNode` drop/walk, a 5000-term chain aborted here
    // *after* a successful parse).
    for shape in ["member", "binary", "callchain", "elem"] {
        let source = deep(shape, 5000);
        let output = parse_module(&source);
        assert!(
            output.errors.is_empty(),
            "{shape} chains are legal code and must stay silent: {:?}",
            output.errors
        );
        assert_lossless(&source, &output);
        assert!(
            output.green.tokens().len() > 5000,
            "{shape} tokens must be walkable"
        );
        assert!(depth_of(&output.green) > 1000, "{shape} builds a deep tree");
        // `contains_node` walks the same tree iteratively.
        assert!(
            output
                .green
                .contains_node(arkts_lsp::syntax::SyntaxKind::SourceFile)
        );
        // `output` (green tree, module AST, errors) drops here, on the 2 MiB
        // test-thread stack.
    }
}

#[test]
fn deep_chains_survive_an_explicit_two_mib_thread() {
    for shape in ["member", "binary", "callchain", "elem"] {
        let source = deep(shape, 20_000);
        let output = parse_on_stack(&source, WORKER_STACK_BYTES);
        assert!(output.errors.is_empty(), "{shape} must stay silent");
        assert_eq!(output.green.text(), source);
        assert!(output.green.tokens().len() > 20_000);
    }
}

#[test]
fn static_annotation_validation_walks_deep_chains_without_recursion() {
    // The static post-parse annotation walk runs on every parse, including a
    // file with no annotation at all. A recursive walk aborted here after a
    // successful 20k-term chain parse; the iterative walk must return on the
    // server's 2 MiB worker stack.
    for shape in ["member", "binary"] {
        let source = deep(shape, 20_000);
        let output = parse_static_on_stack(&source, WORKER_STACK_BYTES);
        assert!(
            output.errors.is_empty(),
            "{shape} chains are legal static ETS and must stay silent: {:?}",
            output.errors
        );
        assert_eq!(output.green.text(), source);
        assert!(output.green.tokens().len() > 20_000);
    }
}

#[test]
fn item_kinds_of_a_recovered_deep_file_stay_structural() {
    // Recovery replaces the refused construct with an error node, so the
    // enclosing file keeps its ordinary item structure.
    let nested = deep("while", 5000);
    let source = format!("let before = 1;\n{nested}\nlet after = 2;\n");
    let output = parse_module(&source);
    let declarations: Vec<&Item> = output
        .module
        .items
        .iter()
        .filter(|item| item.kind == ItemKind::Let)
        .collect();
    assert_eq!(
        declarations.len(),
        2,
        "both declarations must survive the recovered construct: {:?}",
        item_names(&output.module.items)
    );
    assert_lossless(&source, &output);
}

/// The whole server pipeline for one in-memory document: parse, item tree,
/// lowering, inference, diagnostics — the path a `didOpen` request takes.
fn pipeline_diagnostics(source: &str, stack_bytes: usize) -> Vec<Diagnostic> {
    let uri = "file:///workspace/project/pages/Index.ets";
    let source = source.to_string();
    thread::Builder::new()
        .stack_size(stack_bytes)
        .spawn(move || {
            let mut host = AnalysisHost::new(
                Arc::new(ProjectModel {
                    effective: Default::default(),
                    root: PathBuf::from("/workspace/project"),
                    workspace_uri: "file:///workspace/project".to_string(),
                    modules: Vec::new(),
                    products: Vec::new(),
                    sdk: SdkVersions::default(),
                    issues: Vec::new(),
                    config_digest: "deep-nesting".to_string(),
                }),
                Arc::new(SdkModel::empty()),
            );
            host.open(Document::from_lsp(uri, "ets", 1, &source));
            internal_diagnostics(&host.snapshot(), uri)
        })
        .expect("spawn pipeline thread")
        .join()
        .expect("pipeline thread must return, not abort")
}

#[test]
fn server_pipeline_survives_deep_input_on_a_two_mib_thread() {
    // The parser was not the only stage that could abort the process on a
    // 2 MiB worker thread. These inputs used to die *after* a successful
    // parse: iteratively built chains are dropped, tokenised, lowered,
    // walked and inferred recursively, and the type-operator / binding
    // pattern productions were not charged to the parser budget at all
    // (measured crash depths before the fix: 5043 nested `keyof`, 1181
    // nested array/object patterns, 1180 nested parameter patterns, ~496
    // lowering frames for a chain). Chains are legal TypeScript, so they must
    // stay silent; the guarded shapes must report their depth diagnostic
    // rather than abort.
    for shape in ["member", "binary", "callchain", "elem"] {
        let source = deep(shape, 5000);
        let diagnostics = pipeline_diagnostics(&source, WORKER_STACK_BYTES);
        assert!(
            diagnostics.is_empty(),
            "{shape} chains are legal and must stay silent, got {:?}",
            diagnostics
                .iter()
                .map(|diagnostic| (&diagnostic.message, diagnostic.code))
                .collect::<Vec<_>>()
        );
    }
    for shape in ["keyof", "arraypattern", "objectpattern", "parampattern"] {
        let source = deep(shape, 5000);
        let diagnostics = pipeline_diagnostics(&source, WORKER_STACK_BYTES);
        assert_eq!(
            diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code
                    == arkts_lsp::analysis::diagnostics::DiagnosticCode::SyntaxNestingTooDeep)
                .count(),
            1,
            "{shape} must report one depth diagnostic through the whole              pipeline, got {:?}",
            diagnostics
                .iter()
                .map(|diagnostic| (&diagnostic.message, diagnostic.code))
                .collect::<Vec<_>>()
        );
    }
    for shape in ["block", "while", "paren", "template", "ifnobrace"] {
        let source = deep(shape, 5000);
        let diagnostics = pipeline_diagnostics(&source, WORKER_STACK_BYTES);
        assert!(
            diagnostics.iter().any(|diagnostic| diagnostic.code
                == arkts_lsp::analysis::diagnostics::DiagnosticCode::SyntaxNestingTooDeep),
            "{shape} must report the depth diagnostic, got {diagnostics:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// The query route: the module graph and every feature entry point over it
// ---------------------------------------------------------------------------

/// The project root the query-route fixture builds its module graph under.
const QUERY_ROOT: &str = "/workspace/project";

/// Every **public entry point of `src/features/*.rs`**, in the order
/// [`query_answers`] drives them: the analysis query surface a client can
/// reach on one open document.
///
/// The list is a pin, not a sample.
/// [`the_guarded_entry_points_are_every_feature_entry_point`] scans
/// `src/features/*.rs` and asserts the two sets are equal, so a newly added
/// entry point is a *test failure* until it is listed here — and once it is
/// listed, [`query_answers`] runs it over the deep inputs below, so it cannot
/// arrive as an unguarded new surface.
const QUERY_ENTRY_POINTS: &[&str] = &[
    "code_actions",
    "code_for_kind",
    "cold_gate",
    "completion",
    "completion_outcome",
    // The configuration (`config.rs`) and resource (`resource.rs`) pipelines,
    // added by the config-schema channel. Alphabetical like the rest: the
    // route tests compare a sorted run against this list.
    "config_completion",
    "config_definitions",
    "config_document_diagnostics",
    "config_hover",
    "config_options",
    "config_pull_diagnostics",
    "definition",
    "definitions",
    // The capability routing owner: the route of a document, the
    // Definition/Hover source-resource precedence, the completion merge, and
    // the report its capability policy owes it. They all drive the deep
    // document, so a per-node walk behind the routing decision aborts here.
    "document_code_actions",
    "document_completion",
    // The shared semantic-navigation entries: declaration,
    // typeDefinition and implementation run over the deep document too, so a
    // per-node walk behind any of them aborts here.
    "document_declaration",
    "document_definition",
    // The profile-aware form of `document_diagnostics`, added by the detached
    // file service: a session without a project manifest pulls
    // diagnostics under [`CheckProfile::SyntaxOnly`], so that arm is the one
    // driven below. Its sibling `document_diagnostics` above still runs the
    // full pipeline over the same input, so the deeper walk stays guarded.
    "document_diagnostics",
    "document_diagnostics_with_profile",
    "document_folding_ranges",
    "document_formatting",
    "document_highlight",
    "document_highlights",
    "document_hover",
    "document_implementation",
    // The call-hierarchy route: prepare resolves the caret's
    // callable and the two item-based requests run over the same deep input,
    // so a per-node walk behind any of them aborts here too.
    "document_incoming_calls",
    // The inlay-hint pair: the range scan walks the deep
    // document's bodies and expressions, and the resolve re-walks them for its
    // one anchor, so both run over the same inputs as the rest of this ledger.
    "document_inlay_hints",
    "document_kind",
    // The caret-local CST queries: selection expansion and the
    // provable label pairs, each routed through its own policy. Both walks are
    // iterative (the parser builds chains thousands of nodes deep), so they
    // must return over the deep inputs like the rest of this ledger.
    "document_linked_editing_ranges",
    // The document-link route consumes the same deep document's
    // specifiers and resolved references, so it is driven below too.
    "document_links",
    "document_outgoing_calls",
    "document_outline",
    "document_prepare_call_hierarchy",
    "document_prepare_rename",
    "document_prepare_type_hierarchy",
    "document_range_formatting",
    "document_references",
    "document_rename",
    "document_report",
    "document_route",
    "document_selection_ranges",
    // The semantic-token route and the workspace pull's whole answer (issue
    // slice 3): both run over the deep document, so a per-node walk
    // behind either routing decision aborts here.
    "document_semantic_tokens",
    // The range form classifies over the same document and filters
    // by the strict byte window; it is driven over the deep input so the
    // classification walk behind it is guarded too.
    "document_semantic_tokens_range",
    "document_signature_help",
    "document_symbols",
    "document_type_definition",
    // The type-hierarchy route: prepare resolves the caret's
    // nominal type and the two item-based requests run over the same deep
    // input, so a per-node walk behind any of them aborts here too.
    "document_type_hierarchy_subtypes",
    "document_type_hierarchy_supertypes",
    "folding_ranges",
    "format_document",
    "format_range",
    "hover",
    // The plain-text form of `hover`, added by the inline-link round (issue
    // the negotiated markup kind is the second entry point of the same
    // answer, so it is driven over the deep inputs too.
    "hover_as",
    "index_first_is_warranted",
    "index_first_path",
    "internal_diagnostics",
    "is_resource_caret",
    "is_sdk_owned_document",
    "legend",
    "linked_editing_ranges",
    "prepare_rename",
    // The protocol pull's whole answer: routing, policy and report
    // assembly in one call — the entry point the dispatcher's compute reaches.
    "pull_document_diagnostics",
    "references",
    // The posting-aware forms are the same scan with an
    // optional generation; the guard drives the `None` arm, which must return
    // over the same deep inputs as the posting-less entry point.
    "references_with_posting",
    "rename",
    "rename_requires_complete_project",
    "rename_with_posting",
    "resolve",
    "resolve_completion_item",
    "resolve_inlay_hint",
    "resolve_workspace_symbol",
    "resource_completion",
    "resource_definitions",
    "resource_diagnostics",
    "resource_hover",
    // The references/rename projection walks the same green tree
    // through `r_calls_in` and the frozen index, so its four entries run over
    // the deep input like the rest of this ledger.
    "resource_prepare_rename",
    "resource_references",
    "resource_rename",
    "result_id_for",
    // The profile-aware form of `result_id_for`, also from: the
    // profile is part of the result id, so the detached arm computes it
    // through this entry point.
    "result_id_for_profile",
    "selection_ranges",
    "semantic_tokens",
    "signature_help",
    "source_options",
    "to_lsp_diagnostic",
    "to_lsp_range",
    "workspace_diagnostic_report",
    "workspace_report_once",
    // The workspace-symbol entries: the compact catalog,
    // its prepared request entry and its stale-safe resolve are public feature
    // entry points, so the deep input is walked through them too.
    "workspace_symbol_answer_from_catalog",
    "workspace_symbol_answer_prepared",
    "workspace_symbol_answer_prepared_with",
    "workspace_symbols",
    "workspace_symbols_from_catalog",
];

/// The LSP position of byte `offset` in `source`, computed on the test's own
/// line index rather than through the host.
fn query_position(source: &str, offset: usize) -> Position {
    let mut line = 0u32;
    let mut line_start = 0usize;
    for (index, byte) in source.bytes().enumerate().take(offset) {
        if byte == b'\n' {
            line += 1;
            line_start = index + 1;
        }
    }
    Position::new(line, (offset - line_start) as u32)
}

/// Every query entry point of [`QUERY_ENTRY_POINTS`], run against `snapshot`
/// at `position` in `uri`, in that order.
///
/// Each call is the real one — the same function the LSP dispatch calls, with
/// the same arguments a request would carry — and each answer is rendered to
/// a string so the caller can assert the *answer* too, not only that the call
/// returned. A walk that recurses per CST node aborts inside this function on
/// a deep input, which is what the guard is for.
fn query_answers(
    snapshot: &arkts_lsp::analysis::snapshot::AnalysisSnapshot,
    uri: &str,
    position: Position,
) -> Vec<(&'static str, String)> {
    use arkts_lsp::features;
    let range = lsp_types::Range::new(position, position);
    let mut answers: Vec<(&'static str, String)> = Vec::new();
    let mut run = |name: &'static str, answer: String| answers.push((name, answer));

    run(
        "code_actions",
        format!(
            "{:?}",
            features::code_action::code_actions(snapshot, uri, range, None)
        ),
    );
    run(
        "code_for_kind",
        format!("{:?}", features::diagnostic_codes::code_for_kind(None)),
    );
    let items = features::completion::completion(snapshot, uri, position);
    run("completion", format!("{} items", items.len()));
    let outcome = features::completion::completion_outcome(snapshot, uri, position);
    run(
        "completion_outcome",
        format!(
            "{} items, complete={}",
            outcome.items.len(),
            outcome.complete
        ),
    );
    run(
        "cold_gate",
        format!(
            "{:?}",
            features::references::cold_gate(snapshot, uri, position)
        ),
    );
    run(
        "definition",
        format!(
            "{:?}",
            features::definition::definition(snapshot, uri, position).is_some()
        ),
    );
    run(
        "definitions",
        format!(
            "{} locations",
            features::definition::definitions(snapshot, uri, position).len()
        ),
    );
    let (result_id, lsp_diagnostics) =
        features::diagnostics::document_diagnostics(snapshot, uri, None);
    run(
        "document_diagnostics",
        format!("{} diagnostics, id={result_id:?}", lsp_diagnostics.len()),
    );
    // The detached arm: `SyntaxOnly` is the profile a session
    // without a project manifest answers with, so the walk this entry point
    // guards is the shallower one the issue adds.
    let (profile_id, profile_diagnostics) =
        features::diagnostics::document_diagnostics_with_profile(
            snapshot,
            uri,
            None,
            CheckProfile::SyntaxOnly,
        );
    run(
        "document_diagnostics_with_profile",
        format!(
            "{} diagnostics, id={profile_id:?}",
            profile_diagnostics.len()
        ),
    );
    run(
        "document_route",
        format!("{:?}", features::routing::document_route(uri)),
    );
    // The capability's report under its own policy, then the entry
    // the dispatcher's compute calls: routing, policy and assembly plus the
    // result-id comparison against the client's previous id.
    let policy = features::routing::PULL_DIAGNOSTICS;
    run(
        "document_report",
        format!(
            "{:?}",
            features::routing::document_report(snapshot, uri, None, CheckProfile::Full, policy)
        ),
    );
    let params = lsp_types::DocumentDiagnosticParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: uri.parse().expect("a document uri"),
        },
        identifier: None,
        previous_result_id: None,
        work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
        partial_result_params: lsp_types::PartialResultParams::default(),
    };
    run(
        "pull_document_diagnostics",
        format!(
            "{:?}",
            features::routing::pull_document_diagnostics(snapshot, &params, CheckProfile::Full)
        ),
    );
    // The three navigation entries of the routing owner:
    // each routes through the same document kind, Definition and Hover prefer
    // a nonempty symbol answer before resource fallback, and Completion merges
    // the source and resource candidates.
    let text_document_position = lsp_types::TextDocumentPositionParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: uri.parse().expect("a document uri"),
        },
        position,
    };
    run(
        "document_definition",
        format!(
            "{:?}",
            features::routing::document_definition(
                snapshot,
                &lsp_types::GotoDefinitionParams {
                    text_document_position_params: text_document_position.clone(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )
        ),
    );
    run(
        "document_declaration",
        format!(
            "{:?}",
            features::routing::document_declaration(
                snapshot,
                &lsp_types::GotoDefinitionParams {
                    text_document_position_params: text_document_position.clone(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )
        ),
    );
    run(
        "document_type_definition",
        format!(
            "{:?}",
            features::routing::document_type_definition(
                snapshot,
                &lsp_types::GotoDefinitionParams {
                    text_document_position_params: text_document_position.clone(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )
        ),
    );
    run(
        "document_implementation",
        format!(
            "{:?}",
            features::routing::document_implementation(
                snapshot,
                &lsp_types::GotoDefinitionParams {
                    text_document_position_params: text_document_position.clone(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )
        ),
    );
    // The call-hierarchy route. Prepare answers `None` for the
    // deep shapes (they name no callable); the two item requests still run,
    // over the prepared item when one exists and over the itemless refusal
    // otherwise, so the entry points are driven and cannot recurse per node.
    let call_hierarchy_item = features::routing::document_prepare_call_hierarchy(
        snapshot,
        &lsp_types::CallHierarchyPrepareParams {
            text_document_position_params: text_document_position.clone(),
            work_done_progress_params: Default::default(),
        },
    )
    .and_then(|mut items| items.pop());
    run(
        "document_prepare_call_hierarchy",
        format!("{}", call_hierarchy_item.is_some()),
    );
    match &call_hierarchy_item {
        Some(item) => {
            run(
                "document_incoming_calls",
                format!(
                    "{:?}",
                    features::routing::document_incoming_calls(
                        snapshot,
                        &lsp_types::CallHierarchyIncomingCallsParams {
                            item: item.clone(),
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        },
                    )
                ),
            );
            run(
                "document_outgoing_calls",
                format!(
                    "{:?}",
                    features::routing::document_outgoing_calls(
                        snapshot,
                        &lsp_types::CallHierarchyOutgoingCallsParams {
                            item: item.clone(),
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        },
                    )
                ),
            );
        }
        None => {
            // The deep shapes name no callable, so the real routing entry still
            // runs and refuses the itemless request. The `callchain` shape's
            // receiver does name its function, so its prepared item drives the
            // body path above.
            let uri: lsp_types::Uri = uri.parse().expect("document URI");
            let itemless = lsp_types::CallHierarchyItem {
                name: String::new(),
                kind: lsp_types::SymbolKind::FUNCTION,
                tags: None,
                detail: None,
                uri,
                range,
                selection_range: range,
                data: None,
            };
            run(
                "document_incoming_calls",
                format!(
                    "{:?}",
                    features::routing::document_incoming_calls(
                        snapshot,
                        &lsp_types::CallHierarchyIncomingCallsParams {
                            item: itemless.clone(),
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        },
                    )
                ),
            );
            run(
                "document_outgoing_calls",
                format!(
                    "{:?}",
                    features::routing::document_outgoing_calls(
                        snapshot,
                        &lsp_types::CallHierarchyOutgoingCallsParams {
                            item: itemless,
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        },
                    )
                ),
            );
        }
    }
    // The type-hierarchy route. The deep shapes name no nominal
    // type, so prepare answers `None`; the itemless edge requests still run
    // through the real routing entry and fail closed without walking per node.
    let type_hierarchy_item = features::routing::document_prepare_type_hierarchy(
        snapshot,
        &lsp_types::TypeHierarchyPrepareParams {
            text_document_position_params: text_document_position.clone(),
            work_done_progress_params: Default::default(),
        },
    )
    .and_then(|mut items| items.pop());
    run(
        "document_prepare_type_hierarchy",
        format!("{}", type_hierarchy_item.is_some()),
    );
    let type_hierarchy_item = type_hierarchy_item.unwrap_or_else(|| {
        let uri: lsp_types::Uri = uri.parse().expect("document URI");
        lsp_types::TypeHierarchyItem {
            name: String::new(),
            kind: lsp_types::SymbolKind::CLASS,
            tags: None,
            detail: None,
            uri,
            range,
            selection_range: range,
            data: None,
        }
    });
    run(
        "document_type_hierarchy_supertypes",
        format!(
            "{:?}",
            features::routing::document_type_hierarchy_supertypes(
                snapshot,
                &lsp_types::TypeHierarchySupertypesParams {
                    item: type_hierarchy_item.clone(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )
        ),
    );
    run(
        "document_type_hierarchy_subtypes",
        format!(
            "{:?}",
            features::routing::document_type_hierarchy_subtypes(
                snapshot,
                &lsp_types::TypeHierarchySubtypesParams {
                    item: type_hierarchy_item,
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )
        ),
    );
    run(
        "document_inlay_hints",
        format!(
            "{} hints",
            features::routing::document_inlay_hints(
                snapshot,
                &lsp_types::InlayHintParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri.parse().expect("query URI"),
                    },
                    range,
                    work_done_progress_params: Default::default(),
                },
            )
            .hints
            .len()
        ),
    );
    run(
        "document_hover",
        format!(
            "{:?}",
            features::routing::document_hover(
                snapshot,
                &lsp_types::HoverParams {
                    text_document_position_params: text_document_position.clone(),
                    work_done_progress_params: Default::default(),
                },
                lsp_types::MarkupKind::Markdown,
            )
        ),
    );
    run(
        "document_completion",
        format!(
            "{:?}",
            features::routing::document_completion(
                snapshot,
                &lsp_types::CompletionParams {
                    text_document_position,
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                    context: None,
                },
            )
        ),
    );
    run(
        "document_highlight",
        format!(
            "{} highlights",
            features::highlight::document_highlight(snapshot, uri, position).len()
        ),
    );
    // The three document-local routing entries: each
    // routes the same deep document and then asks its owner.
    let document_uri: lsp_types::Uri = uri.parse().expect("document URI");
    run(
        "document_code_actions",
        format!(
            "{} actions",
            features::routing::document_code_actions(
                snapshot,
                &lsp_types::CodeActionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: document_uri.clone(),
                    },
                    range,
                    context: lsp_types::CodeActionContext::default(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )
            .len()
        ),
    );
    run(
        "document_highlights",
        format!(
            "{} highlights",
            features::routing::document_highlights(
                snapshot,
                &lsp_types::DocumentHighlightParams {
                    text_document_position_params: lsp_types::TextDocumentPositionParams {
                        text_document: lsp_types::TextDocumentIdentifier {
                            uri: document_uri.clone(),
                        },
                        position,
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )
            .len()
        ),
    );
    run(
        "document_outline",
        format!(
            "{:?}",
            features::routing::document_outline(
                snapshot,
                &lsp_types::DocumentSymbolParams {
                    text_document: lsp_types::TextDocumentIdentifier { uri: document_uri },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )
            .map(|symbols| match symbols {
                lsp_types::DocumentSymbolResponse::Nested(symbols) => symbols.len(),
                lsp_types::DocumentSymbolResponse::Flat(symbols) => symbols.len(),
            })
        ),
    );
    run(
        "document_links",
        format!(
            "{} links",
            features::routing::document_links(
                snapshot,
                &lsp_types::DocumentLinkParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri.parse().expect("document URI"),
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )
            .len()
        ),
    );
    // The remaining position capabilities: each routes
    // the same deep document through a named policy before asking its owner.
    let routed_uri: lsp_types::Uri = uri.parse().expect("document URI");
    let routed_position = lsp_types::TextDocumentPositionParams {
        text_document: lsp_types::TextDocumentIdentifier { uri: routed_uri },
        position,
    };
    run(
        "document_references",
        format!(
            "{} locations",
            features::routing::document_references(
                snapshot,
                &lsp_types::ReferenceParams {
                    text_document_position: routed_position.clone(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                    context: lsp_types::ReferenceContext {
                        include_declaration: true,
                    },
                },
                None,
            )
            .len()
        ),
    );
    run(
        "document_prepare_rename",
        format!(
            "{:?}",
            features::routing::document_prepare_rename(snapshot, &routed_position).is_some()
        ),
    );
    let routed_rename = match features::routing::document_rename(
        snapshot,
        &lsp_types::RenameParams {
            text_document_position: routed_position.clone(),
            new_name: "renamed".to_string(),
            work_done_progress_params: Default::default(),
        },
        None,
    ) {
        Ok(edit) => format!("ok, edit={}", edit.is_some()),
        Err(_) => "refused".to_string(),
    };
    run("document_rename", routed_rename);
    run(
        "document_signature_help",
        format!(
            "{:?}",
            features::routing::document_signature_help(
                snapshot,
                &lsp_types::SignatureHelpParams {
                    text_document_position_params: routed_position,
                    work_done_progress_params: Default::default(),
                    context: None,
                },
            )
            .is_some()
        ),
    );
    let routed_item = items.first().cloned().unwrap_or_default();
    run(
        "resolve_completion_item",
        format!(
            "{:?}",
            features::routing::resolve_completion_item(snapshot, &routed_item)
                .detail
                .is_some()
        ),
    );
    run(
        "resolve_inlay_hint",
        format!(
            "{:?}",
            features::routing::resolve_inlay_hint(
                snapshot,
                &lsp_types::InlayHint {
                    position,
                    label: lsp_types::InlayHintLabel::String(String::new()),
                    kind: None,
                    text_edits: None,
                    tooltip: None,
                    padding_left: None,
                    padding_right: None,
                    data: Some(serde_json::json!({
                        "v": 1,
                        "uri": uri,
                        "revision": snapshot.revision,
                        "kind": "type",
                    })),
                },
            )
            .position
        ),
    );
    run(
        "document_symbols",
        format!(
            "{:?}",
            features::document_symbol::document_symbols(snapshot, uri).map(|symbols| symbols.len())
        ),
    );
    run(
        "folding_ranges",
        format!(
            "{} ranges",
            features::folding::folding_ranges(snapshot, uri).len()
        ),
    );
    run(
        "document_folding_ranges",
        format!(
            "{} ranges",
            features::routing::document_folding_ranges(
                snapshot,
                &lsp_types::FoldingRangeParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri.parse().expect("document URI"),
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )
            .len()
        ),
    );
    // The caret-local CST queries: the owners and the routing
    // entries the dispatcher calls. Selection expansion walks the buffer's CST
    // from the caret to the document, so the deep chains above must not abort
    // it, and the label query walks the same tree looking for a pair.
    run(
        "selection_ranges",
        format!(
            "{} chains",
            features::selection::selection_ranges(snapshot, uri, &[position])
                .map(|chains| chains.len())
                .unwrap_or(0)
        ),
    );
    run(
        "document_selection_ranges",
        format!(
            "{:?}",
            features::routing::document_selection_ranges(
                snapshot,
                &lsp_types::SelectionRangeParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri.parse().expect("document URI"),
                    },
                    positions: vec![position],
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )
            .map(|chains| chains.len())
        ),
    );
    run(
        "linked_editing_ranges",
        format!(
            "{:?}",
            features::selection::linked_editing_ranges(snapshot, uri, position)
                .map(|ranges| ranges.ranges.len())
        ),
    );
    run(
        "document_linked_editing_ranges",
        format!(
            "{:?}",
            features::routing::document_linked_editing_ranges(
                snapshot,
                &lsp_types::LinkedEditingRangeParams {
                    text_document_position_params: lsp_types::TextDocumentPositionParams {
                        text_document: lsp_types::TextDocumentIdentifier {
                            uri: uri.parse().expect("document URI"),
                        },
                        position,
                    },
                    work_done_progress_params: Default::default(),
                },
            )
            .map(|ranges| ranges.ranges.len())
        ),
    );
    let format_options = lsp_types::FormattingOptions {
        tab_size: 2,
        insert_spaces: true,
        ..lsp_types::FormattingOptions::default()
    };
    run(
        "source_options",
        format!("{:?}", features::format::source_options(&format_options)),
    );
    run(
        "config_options",
        format!("{:?}", features::format::config_options(&format_options)),
    );
    let formatting = features::format::format_document(
        snapshot,
        &lsp_types::DocumentFormattingParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri.parse().expect("document URI"),
            },
            options: format_options.clone(),
            work_done_progress_params: Default::default(),
        },
    );
    run(
        "format_document",
        format!(
            "{} edits, notice={:?}",
            formatting.edits.len(),
            formatting.notice
        ),
    );
    let range_formatting = features::format::format_range(
        snapshot,
        &lsp_types::DocumentRangeFormattingParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri.parse().expect("document URI"),
            },
            range,
            options: format_options,
            work_done_progress_params: Default::default(),
        },
    );
    run(
        "format_range",
        format!(
            "{} edits, notice={:?}",
            range_formatting.edits.len(),
            range_formatting.notice
        ),
    );
    let routed_format_options = lsp_types::FormattingOptions {
        tab_size: 2,
        insert_spaces: true,
        ..lsp_types::FormattingOptions::default()
    };
    let routed_formatting = features::routing::document_formatting(
        snapshot,
        &lsp_types::DocumentFormattingParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri.parse().expect("document URI"),
            },
            options: routed_format_options.clone(),
            work_done_progress_params: Default::default(),
        },
    );
    run(
        "document_formatting",
        format!(
            "{} edits, notice={:?}",
            routed_formatting.edits.len(),
            routed_formatting.notice
        ),
    );
    let routed_range_formatting = features::routing::document_range_formatting(
        snapshot,
        &lsp_types::DocumentRangeFormattingParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri.parse().expect("document URI"),
            },
            range,
            options: routed_format_options,
            work_done_progress_params: Default::default(),
        },
    );
    run(
        "document_range_formatting",
        format!(
            "{} edits, notice={:?}",
            routed_range_formatting.edits.len(),
            routed_range_formatting.notice
        ),
    );
    run(
        "hover",
        format!(
            "{:?}",
            features::hover::hover(snapshot, uri, position).is_some()
        ),
    );
    // The negotiated-markup form over the same deep inputs, in the kind
    // `hover` above does not exercise: the plain-text path renders the same
    // declaration and documentation without the Markdown arm.
    run(
        "hover_as",
        format!(
            "{:?}",
            features::hover::hover_as(snapshot, uri, position, lsp_types::MarkupKind::PlainText)
                .is_some()
        ),
    );
    run(
        "index_first_is_warranted",
        format!("{}", features::rename::index_first_is_warranted(snapshot)),
    );
    let published = arkts_lsp::features::RequestContext::new(snapshot);
    run(
        "index_first_path",
        format!(
            "{:?}",
            features::rename::index_first_path(snapshot, &published, uri, position)
        ),
    );
    let internal = features::diagnostics::internal_diagnostics(snapshot, uri);
    run(
        "internal_diagnostics",
        format!("{} diagnostics", internal.len()),
    );
    run(
        "is_resource_caret",
        format!(
            "{}",
            features::resource::is_resource_caret(snapshot, uri, position)
        ),
    );
    run(
        "is_sdk_owned_document",
        format!(
            "{}",
            features::diagnostics::is_sdk_owned_document(snapshot, uri)
        ),
    );
    // The semantic-token legend is static, but it is a public feature entry
    // point like every other, so the ledger runs it; the classifier itself is
    // driven over the same deep input just below.
    run(
        "legend",
        format!(
            "{} types",
            features::semantic_tokens::legend().token_types.len()
        ),
    );
    run(
        "prepare_rename",
        format!(
            "{:?}",
            features::rename::prepare_rename(snapshot, uri, position).is_some()
        ),
    );
    run(
        "references",
        format!(
            "{} locations",
            features::references::references(snapshot, uri, position, true).len()
        ),
    );
    run(
        "references_with_posting",
        format!(
            "{} locations",
            features::references::references_with_posting(snapshot, None, uri, position, true)
                .len()
        ),
    );
    // A caret on a keyword is a legitimate refusal (`InvalidRename`), not a
    // failure: both arms are answers.
    let renamed = match features::rename::rename(snapshot, uri, position, "renamed") {
        Ok(edit) => format!("ok, edit={}", edit.is_some()),
        Err(_) => "refused".to_string(),
    };
    run("rename", renamed);
    // The posting-aware form with no generation is the same refusal/edit
    // answer; it is a public entry point, so the ledger drives it too.
    let renamed_with_posting =
        match features::rename::rename_with_posting(snapshot, None, uri, position, "renamed") {
            Ok(edit) => format!("ok, edit={}", edit.is_some()),
            Err(_) => "refused".to_string(),
        };
    run("rename_with_posting", renamed_with_posting);
    run(
        "rename_requires_complete_project",
        format!(
            "{}",
            features::rename::rename_requires_complete_project(snapshot, uri, position)
        ),
    );
    // `resolve` is a completion *round trip*: give it the first item the same
    // snapshot produced, which is what a client would send back.
    let resolved = match items.first() {
        Some(item) => format!(
            "{:?}",
            features::completion::resolve(snapshot, item.clone())
                .detail
                .is_some()
        ),
        None => "no item".to_string(),
    };
    run("resolve", resolved);
    run(
        "result_id_for",
        format!(
            "{:?}",
            features::diagnostics::result_id_for(snapshot, uri).is_some()
        ),
    );
    // The same digest under the detached profile: the profile is
    // folded into the id, so this arm computes the digest too.
    run(
        "result_id_for_profile",
        format!(
            "{:?}",
            features::diagnostics::result_id_for_profile(snapshot, uri, CheckProfile::SyntaxOnly)
                .is_some()
        ),
    );
    // A full semantic-token answer over the same deep input: the classifier
    // lexes, lowers and binds the whole document, so a per-node recursion
    // would abort inside this call.
    let semantic = match features::semantic_tokens::semantic_tokens(snapshot, uri) {
        Some(lsp_types::SemanticTokensResult::Tokens(tokens)) => tokens.data.len(),
        _ => 0,
    };
    run("semantic_tokens", format!("{semantic} tokens"));
    // The routing owner's semantic-token entry: the same
    // classifier behind the document-ownership policy the dispatcher now calls.
    let semantic_params = lsp_types::SemanticTokensParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: uri.parse().expect("document URI"),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let routed_semantic =
        match features::routing::document_semantic_tokens(snapshot, &semantic_params) {
            Some(lsp_types::SemanticTokensResult::Tokens(tokens)) => tokens.data.len(),
            _ => 0,
        };
    run(
        "document_semantic_tokens",
        format!("{routed_semantic} tokens"),
    );
    let routed_range = match features::routing::document_semantic_tokens_range(
        snapshot,
        &lsp_types::SemanticTokensRangeParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri.parse().expect("document URI"),
            },
            range: lsp_types::Range::new(Position::new(0, 0), position),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    ) {
        Some(lsp_types::SemanticTokensRangeResult::Tokens(tokens)) => tokens.data.len(),
        _ => 0,
    };
    run(
        "document_semantic_tokens_range",
        format!("{routed_range} tokens"),
    );
    run(
        "signature_help",
        format!(
            "{:?}",
            features::signature_help::signature_help(snapshot, uri, position).is_some()
        ),
    );
    let doc = snapshot.document(uri).expect("open document");
    let diagnostic = internal.first().cloned().unwrap_or_else(|| {
        Diagnostic::new(
            arkts_lsp::analysis::diagnostics::DiagnosticCode::SyntaxNestingTooDeep,
            arkts_lsp::analysis::diagnostics::Severity::Error,
            arkts_lsp::text::TextRange::empty(TextSize::new(0)),
            "synthetic",
        )
    });
    run(
        "to_lsp_diagnostic",
        format!(
            "{:?}",
            features::diagnostics::to_lsp_diagnostic(doc, &diagnostic).code
        ),
    );
    run(
        "to_lsp_range",
        format!(
            "{:?}",
            features::lsp_projection::to_lsp_range(
                doc,
                arkts_lsp::text::TextRange::empty(TextSize::new(0))
            )
        ),
    );
    // The routing owner's whole workspace answer: the plan
    // adds the deep open buffer as its one target, so the check walk runs here.
    let workspace_params = lsp_types::WorkspaceDiagnosticParams {
        identifier: None,
        previous_result_ids: Vec::new(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    run(
        "workspace_diagnostic_report",
        format!(
            "{} entries",
            features::routing::workspace_diagnostic_report(
                snapshot,
                &[],
                &workspace_params,
                CheckProfile::Full
            )
            .reports
            .len()
        ),
    );
    run(
        "workspace_report_once",
        format!(
            "{} entries",
            features::diagnostics::workspace_report_once(snapshot, &[], &[])
                .reports
                .len()
        ),
    );
    // The workspace-symbol entries: a query over the catalog, the
    // same query through an explicitly held catalog, and a resolve with no
    // envelope (the safe no-op). All three must return over the deep input.
    let catalog = snapshot.symbol_catalog();
    run(
        "workspace_symbols",
        match features::workspace_symbol::workspace_symbols(snapshot, "", false) {
            Ok(symbols) => format!("{} symbols", symbols.len()),
            Err(refusal) => format!("refused: {}", refusal.message),
        },
    );
    run(
        "workspace_symbols_from_catalog",
        match features::workspace_symbol::workspace_symbols_from_catalog(
            snapshot, &catalog, "", false,
        ) {
            Ok(symbols) => format!("{} symbols", symbols.len()),
            Err(refusal) => format!("refused: {}", refusal.message),
        },
    );
    // The prepared request entries: the catalog above is already
    // installed for this snapshot, so both read it instead of building.
    run(
        "workspace_symbol_answer_from_catalog",
        match features::workspace_symbol::workspace_symbol_answer_from_catalog(
            snapshot, &catalog, "", false,
        ) {
            Ok(answer) => format!("{} symbols of {}", answer.symbols.len(), answer.matched),
            Err(refusal) => format!("refused: {}", refusal.message),
        },
    );
    run(
        "workspace_symbol_answer_prepared",
        match features::workspace_symbol::workspace_symbol_answer_prepared(snapshot, "", false) {
            Ok(prepared) => format!(
                "{} symbols of {} ({:?})",
                prepared.answer.symbols.len(),
                prepared.answer.matched,
                prepared.source
            ),
            Err(refusal) => format!("refused: {}", refusal.message),
        },
    );
    run(
        "workspace_symbol_answer_prepared_with",
        match features::workspace_symbol::workspace_symbol_answer_prepared_with(
            snapshot,
            "",
            false,
            std::time::Duration::from_millis(0),
        ) {
            Ok(prepared) => format!(
                "{} symbols of {} ({:?})",
                prepared.answer.symbols.len(),
                prepared.answer.matched,
                prepared.source
            ),
            Err(refusal) => format!("refused: {}", refusal.message),
        },
    );
    run(
        "resolve_workspace_symbol",
        format!(
            "{:?}",
            features::workspace_symbol::resolve_workspace_symbol(
                snapshot,
                lsp_types::WorkspaceSymbol {
                    name: "none".to_string(),
                    kind: lsp_types::SymbolKind::FUNCTION,
                    tags: None,
                    container_name: None,
                    location: lsp_types::OneOf::Right(lsp_types::WorkspaceLocation {
                        uri: uri.parse().expect("document URI"),
                    }),
                    data: None,
                },
            )
            .data
            .is_some()
        ),
    );
    run(
        "config_completion",
        format!(
            "{:?}",
            features::config::config_completion(snapshot, uri, position)
                .map(|list| list.items.len())
        ),
    );
    run(
        "config_definitions",
        format!(
            "{} locations",
            features::config::config_definitions(snapshot, uri, position).len()
        ),
    );
    run(
        "config_hover",
        format!(
            "{:?}",
            features::config::config_hover(snapshot, uri, position).is_some()
        ),
    );
    run(
        "config_pull_diagnostics",
        format!(
            "{:?}",
            features::config::config_pull_diagnostics(snapshot, uri)
                .map(|report| report.items.len())
        ),
    );
    run(
        "config_document_diagnostics",
        format!(
            "{:?}",
            features::config::config_document_diagnostics(snapshot, uri)
                .map(|diagnostics| diagnostics.len())
        ),
    );
    run(
        "document_kind",
        format!("{:?}", features::config::document_kind(uri)),
    );
    run(
        "resource_completion",
        format!(
            "{:?}",
            features::resource::resource_completion(snapshot, uri, position)
                .map(|list| list.items.len())
        ),
    );
    run(
        "resource_definitions",
        format!(
            "{} locations",
            features::resource::resource_definitions(snapshot, uri, position).len()
        ),
    );
    run(
        "resource_diagnostics",
        format!(
            "{} diagnostics",
            features::resource::resource_diagnostics(snapshot, uri)
                .0
                .len()
        ),
    );
    run(
        "resource_hover",
        format!(
            "{:?}",
            features::resource::resource_hover(snapshot, uri, position).is_some()
        ),
    );
    run(
        "resource_prepare_rename",
        format!(
            "{:?}",
            features::resource::resource_prepare_rename(snapshot, uri, position).is_some()
        ),
    );
    run(
        "resource_references",
        format!(
            "{:?}",
            features::resource::resource_references(snapshot, uri, position, true)
                .map(|locations| locations.len())
        ),
    );
    run(
        "resource_rename",
        format!(
            "{:?}",
            features::resource::resource_rename(snapshot, uri, position, "renamed")
                .map(|edit| edit.is_some())
        ),
    );

    answers
}

/// The **query route** for one in-memory document on an explicitly sized
/// thread: open it, load its closure, build the [`ModuleGraph`] — which is
/// where `ModuleGraph::load` builds the file's namespace and label indexes —
/// and then run every entry point of [`QUERY_ENTRY_POINTS`].
///
/// The returned list is the answers, so a caller can assert both that the
/// route returned and that it answered the same thing it answers on the same
/// source at a plausible depth.
fn query_answers_for(
    source: &str,
    stack_bytes: usize,
    offsets: &[usize],
) -> Vec<(&'static str, String)> {
    let path = format!("{QUERY_ROOT}/pages/Index.ets");
    let uri = path_to_uri(Path::new(&path));
    let source = source.to_string();
    let offsets = offsets.to_vec();
    thread::Builder::new()
        .stack_size(stack_bytes)
        .spawn(move || {
            let io = Arc::new(MemLoaderIo::new());
            io.add_file(&path, &source);
            let mut host = AnalysisHost::with_loader_io(
                Arc::new(ProjectModel {
                    effective: Default::default(),
                    root: PathBuf::from(QUERY_ROOT),
                    workspace_uri: path_to_uri(Path::new(QUERY_ROOT)),
                    modules: Vec::new(),
                    products: Vec::new(),
                    sdk: SdkVersions::default(),
                    issues: Vec::new(),
                    config_digest: "deep-nesting-query".to_string(),
                }),
                Arc::new(SdkModel::empty()),
                io,
            );
            host.open(Document::from_lsp(&uri, "ets", 1, &source));
            let report = host.load_reachable(&[PathBuf::from(&path)]);
            assert_eq!(report.failures.len(), 0, "the load must not fail");
            let snapshot = host.snapshot();
            // The load is the point: it is `LoadedModule::build` that indexes
            // the file's namespaces and labels, and it is `load` that runs it.
            let graph = ModuleGraph::new(&snapshot);
            assert!(
                graph.load(Path::new(&path)).is_some(),
                "the module graph must load the deep file"
            );
            let mut answers = Vec::new();
            for offset in offsets {
                let position = query_position(&source, offset);
                answers.extend(query_answers(&snapshot, &uri, position));
            }
            answers
        })
        .expect("spawn query thread")
        .join()
        .expect("query thread must return, not abort")
}

/// The entry point names [`query_answers`] ran, in order, deduplicated.
fn ran(answers: &[(&'static str, String)]) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = answers.iter().map(|(name, _)| *name).collect();
    names.sort();
    names.dedup();
    names
}

#[test]
fn the_module_graph_query_route_survives_deep_input() {
    // Every shape here is legal TypeScript whose CST nests once per token, so
    // the parser's budget refuses none of it and no lowering cap applies. The
    // chains are the ones that reach the walks a `ModuleGraph::load` runs
    // (`NamespaceIndex::build` and `LabelIndex::build`) and then every feature
    // entry point over the loaded module.
    //
    // Two fixtures per shape, because they reach different walks: `deep` is
    // the bare chain (the caret searches descend it and resolve nothing),
    // `query_source` declares the chain's head, so navigation resolves it and
    // `document_highlight` reaches `classify`'s caret search too — the walk
    // that aborted on this feature before it was iterative.
    for shape in ["member", "callchain", "binary", "elem"] {
        let bare = deep(shape, 20_000);
        let depth = depth_of(&parse_module(&bare).green);
        assert!(depth > 10_000, "{shape} must build a deep CST, got {depth}");
        // The chain's tail (the deepest identifier), its middle, and its
        // first token: the caret search descends the whole chain for all three.
        let bare_offsets = [0, bare.len() / 2, bare.len() - 2];
        let answers = query_answers_for(&bare, WORKER_STACK_BYTES, &bare_offsets);
        assert_eq!(
            ran(&answers),
            QUERY_ENTRY_POINTS,
            "{shape}: every pinned entry point must run"
        );

        let (declared, receiver, tail) = query_source(shape, 20_000);
        let answers = query_answers_for(&declared, WORKER_STACK_BYTES, &[receiver, tail]);
        assert_eq!(
            ran(&answers),
            QUERY_ENTRY_POINTS,
            "{shape}: every pinned entry point must run with the head resolved"
        );
    }
}

#[test]
fn the_module_graph_query_route_survives_deep_labels() {
    // The label shape cannot nest past the parser's budget (a labelled
    // statement is a recursive production), so its deep *CST* is the member
    // chain above; this entry keeps the label declarations, their jump
    // targets and the label scopes in the input the entry points run over, so
    // `LabelIndex::build` has labels to record rather than only tokens to
    // walk past.
    let labels = format!("{}x;", "l: ".repeat(16));
    let source = format!("{labels}\nlet a = 1;\nlet x = a{};\n", ".b".repeat(20_000));
    let answers = query_answers_for(&source, WORKER_STACK_BYTES, &[0, source.len() - 2]);
    assert_eq!(ran(&answers), QUERY_ENTRY_POINTS);
}

/// The `new` chain through the same route. This one is refused by the budget
/// rather than accepted, so it is the *recovery's* CST — a bounded tower of
/// `NewExpression` nodes with the whole skipped remainder inside one `Error`
/// node — that every entry point walks here. Its source is the one
/// `nesting_probe query new <depth>` measures
/// (`examples/nesting_probe.rs`), so the depth at which this route survives
/// is measurable from a shell.
///
/// The fixture is 5000 repetitions, not the 20 000 the legal chains above use:
/// the two walks that had to be made iterative (`ModuleGraph::load` and
/// `document_highlight`'s caret search) are linear in the tokens of a legal
/// chain but grow with depth × skipped tokens over a refused one, so
/// `nesting_probe query new 20000` costs 6.98 s + 6.97 s where
/// `query labels 20000` costs 0.03 s + 0.19 s. 5000 is 40× the measured
/// boundary (125) — squarely "far past the budget" — at 0.85 s for the same
/// route, and the contract under test (the route returns, the depth
/// diagnostic reaches it exactly once) is unchanged by the depth.
#[test]
fn the_module_graph_query_route_survives_an_over_deep_new_chain() {
    let source = format!("let x = {}A();\n", "new ".repeat(5_000));
    assert_eq!(
        nesting_errors(&parse_module(&source)).len(),
        1,
        "the fixture must be the refused shape, not a legal one"
    );
    let answers = query_answers_for(&source, WORKER_STACK_BYTES, &[0, source.len() - 2]);
    assert_eq!(
        ran(&answers),
        QUERY_ENTRY_POINTS,
        "every pinned entry point must run over the recovered `new` chain"
    );
    let internal = answers
        .iter()
        .find(|(entry, _)| *entry == "internal_diagnostics")
        .map(|(_, answer)| answer.clone())
        .expect("the entry point ran");
    assert_eq!(
        internal, "1 diagnostics",
        "the depth diagnostic must reach the query route exactly once"
    );
}

/// A query-route source of `depth` repetitions of one chain shape, with the
/// declarations the entry points need to have something to answer about, and
/// the two byte offsets worth querying: the chain's resolvable receiver (or
/// its head) and its innermost token.
fn query_source(shape: &str, depth: usize) -> (String, usize, usize) {
    match shape {
        "member" => {
            let source = format!("let a = 1;\nlet x = a{};\n", ".b".repeat(depth));
            let receiver = source.find("a.b").expect("the chain's receiver");
            (source.clone(), receiver, source.len() - 3)
        }
        "callchain" => {
            let source = format!(
                "function f() {{ return 1; }}\nlet x = f(){};\n",
                "()".repeat(depth)
            );
            let callee = source.find("f()").expect("the chain's callee");
            (source.clone(), callee, source.len() - 3)
        }
        "binary" => {
            let source = format!("let x = {}1;\n", "1+".repeat(depth));
            let head = source.find("1+").expect("the chain's head");
            (source.clone(), head, source.len() - 3)
        }
        "elem" => {
            let source = format!("let a: number[] = [];\nlet x = a{};\n", "[0]".repeat(depth));
            let receiver = source.find("a[").expect("the chain's receiver");
            (source.clone(), receiver, source.len() - 3)
        }
        other => panic!("unknown query shape {other}"),
    }
}

#[test]
fn the_deep_query_route_answers_what_the_shape_means() {
    // The guard above proves the route *returns*; this one proves it is not
    // vacuous: on the deep chain the entry points answer what the same source
    // answers at a plausible depth. `hover` and `document_highlight` resolve
    // the chain's receiver, `internal_diagnostics` stays silent on legal
    // source, and the shapes without an identifier under the innermost token
    // say so instead of guessing.
    for shape in ["member", "callchain", "elem", "binary"] {
        let (source, receiver, tail) = query_source(shape, 20_000);
        let answers = query_answers_for(&source, WORKER_STACK_BYTES, &[receiver, tail]);
        // The offset pair is queried in order, so the first half is the
        // receiver's answers and the second the tail's.
        let half = answers.len() / 2;
        let (at_receiver, at_tail) = answers.split_at(half);
        let answer = |answers: &[(&'static str, String)], name: &str| {
            answers
                .iter()
                .find(|(entry, _)| *entry == name)
                .map(|(_, answer)| answer.clone())
                .expect("the entry point ran")
        };
        assert_eq!(
            answer(at_receiver, "internal_diagnostics"),
            "0 diagnostics",
            "{shape}: legal chains stay silent"
        );
        match shape {
            // These shapes name the chain's head, so the declaration-only
            // hover answers it and the occurrence scan finds the declaration
            // and the use.
            "member" | "callchain" | "elem" => {
                assert_eq!(
                    answer(at_receiver, "hover"),
                    "true",
                    "{shape}: the chain's head resolves"
                );
                assert_ne!(
                    answer(at_receiver, "document_highlight"),
                    "0 highlights",
                    "{shape}: the chain's head is an occurrence"
                );
            }
            // A `1+1+…` chain names nothing, so there is no symbol to answer
            // with — and none may be fabricated.
            "binary" => {
                assert_eq!(
                    answer(at_receiver, "hover"),
                    "false",
                    "{shape}: nothing to resolve"
                );
            }
            other => panic!("unknown query shape {other}"),
        }
        assert_eq!(
            answer(at_tail, "internal_diagnostics"),
            "0 diagnostics",
            "{shape}: the tail of a legal chain is silent too"
        );
        assert_eq!(
            answer(at_tail, "folding_ranges"),
            answer(at_receiver, "folding_ranges"),
            "{shape}: a folding range does not depend on the caret"
        );
    }
}

/// Every `pub fn` defined at the top level of a `src/features/*.rs` module,
/// name and file, read from the source text.
fn feature_entry_points() -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/features");
    let mut found = Vec::new();
    let mut files: Vec<PathBuf> = std::fs::read_dir(&root)
        .expect("read src/features")
        .map(|entry| entry.expect("dir entry").path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "rs"))
        .collect();
    files.sort();
    for path in files {
        let text = std::fs::read_to_string(&path).expect("read feature module");
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("pub fn ")
                && let Some(name) = rest.split(['(', '<']).next()
            {
                found.push(name.to_string());
            }
        }
    }
    found.sort();
    found
}

#[test]
fn the_guarded_entry_points_are_every_feature_entry_point() {
    // The pin behind [`QUERY_ENTRY_POINTS`]: a `pub fn` added to a feature
    // module reddens this until it is listed, and being listed means
    // [`query_answers`] drives it over the deep inputs above. A *removed* entry
    // point reddens it too, so the ledger cannot go stale in either
    // direction.
    let mut expected: Vec<String> = QUERY_ENTRY_POINTS
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    expected.sort();
    expected.dedup();
    assert_eq!(
        feature_entry_points(),
        expected,
        "the deep-shape guard's entry-point ledger must name every public \
         entry point of src/features/*.rs exactly once"
    );
    assert_eq!(
        QUERY_ENTRY_POINTS.len(),
        93,
        "the ledger's size is a literal, so growing it is an explicit edit"
    );
}
