//! Class expressions in expression position (ECMAScript/TypeScript
//! `ClassExpression`): their syntax, their navigation and diagnostics
//! behaviour, and their resource bounds.
//!
//! Before this production existed, `class` in expression position degraded
//! into a run of expression statements plus a block: the initializer of
//! `const C = class extends Base implements Iface { m() {} };` became an
//! `IdentifierExpression("class")` and the header and body were re-parsed as
//! further declarators, so the heritage clause's tokens belonged to no
//! class at all (an occurrence query on `Base` or `Iface` answered nothing)
//! and the members were destructuring patterns. The node now carries the
//! declaration's member structure — the same flat header and the same
//! [`ItemContext::Member`] body path — under
//! [`SyntaxKind::ClassExpression`].
//!
//! # Reference evidence
//!
//! Every expectation below was probed against the customized ETS TypeScript
//! language service DevEco ships (`ts.ScriptKind.ETS`) with a read-only
//! one-off driver kept outside the repository. Findings, each matching an
//! assertion here:
//!
//! * every valid shape below parses with **zero** parse diagnostics in the
//!   reference, as a `ClassExpression` node covering `class` through the
//!   closing brace (never the trailing `;`);
//! * the damaged headers report exactly one TS 1005 `'{' expected.` (or, for
//!   `class extends;`, one TS 1109) at the token this crate anchors
//!   `MissingBrace`/`LexTokenExpected` on — `15..15` at end of file for
//!   `const C = class`, `15..16` on the `;` for `const C = class;`, `16..21`
//!   on the following `const` for `const C = class\nconst D = 1;`, `7..8` on
//!   the `)` for `f(class)` and the `,` for `f(class, 1)`, `20..21` on the
//!   `:` for `const t = c ? class : 1;`;
//! * `class extends A extends B {}` and `class extends A, B {}` are
//!   diagnostic-free in both implementations (the header is a flat token run);
//! * the stray-`<`/`>` headers (`class < extends Base {}`,
//!   `class > extends Base {}`, `class extends A < B {}`) are the one
//!   deliberate divergence: the reference parses the header structurally and
//!   reports `'>' expected.`/`'{' expected.` there, while this crate keeps a
//!   class declaration's flat header and accepts them silently. The shapes
//!   are pinned below so the divergence cannot change unnoticed;
//! * a class-expression argument is dropped from the call's argument count,
//!   fabricating a TS 2554-family `Expected N arguments, but got N-1.` report
//!   on legal code that the reference accepts silently. The same fabrication
//!   already appears for `f(function () {})`, so the arity path is the root
//!   cause and a class expression only adds a trigger; the exact fabricated
//!   report is pinned so a fix is visible.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use arkts_lsp::analysis::arkui::ArkUiHir;
use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode};
use arkts_lsp::analysis::scope::{ScopeKind, bind_parsed};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::analysis::symbol::SymbolKind;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::features::folding::folding_ranges;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::rename;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::syntax::config::ParseConfig;
use arkts_lsp::syntax::error::SyntaxErrorKind;
use arkts_lsp::syntax::{GreenElement, GreenNode, SyntaxKind, parse, parse_module};
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;
use arkts_lsp_test_support::snapshot::snapshot_for;

const URI: &str = "file:///workspace/project/entry/src/main/ets/pages/Index.ets";
/// The stack `server::pool::TaskPool` gives every request job.
const WORKER_STACK_BYTES: usize = 2 * 1024 * 1024;

// ------------------------------------------------------------ syntax helpers

/// Parse `source` and require the lossless contract plus zero diagnostics.
fn parse_clean(source: &str) -> GreenNode {
    let parsed = parse(source);
    assert_eq!(
        parsed.green.text(),
        source,
        "the CST must reconstruct the input exactly"
    );
    assert!(
        parsed.errors.is_empty(),
        "expected no diagnostics for {source:?}, got {:?}",
        parsed.errors
    );
    parsed.green
}

/// Byte spans of every node of `kind`, in source order.
fn spans(root: &GreenNode, kind: SyntaxKind) -> Vec<(u32, u32)> {
    let mut found = Vec::new();
    walk(root, &mut 0, &mut |node, start, end| {
        if node.kind() == kind {
            found.push((start, end));
        }
    });
    found
}

/// The first node of `kind`, depth first.
fn first(root: &GreenNode, kind: SyntaxKind) -> Option<GreenNode> {
    if root.kind() == kind {
        return Some(root.clone());
    }
    root.children().iter().find_map(|child| match child {
        GreenElement::Node(child) => first(&child, kind),
        GreenElement::Token(_) => None,
    })
}

/// Direct child node kinds of `node` (tokens excluded).
fn child_kinds(node: &GreenNode) -> Vec<SyntaxKind> {
    node.children()
        .iter()
        .filter_map(|child| match child {
            GreenElement::Node(child) => Some(child.kind()),
            GreenElement::Token(_) => None,
        })
        .collect()
}

/// Walk the tree, reporting every node with its byte span (the green tree
/// carries no offsets, so they are accumulated from token lengths — which is
/// itself the losslessness invariant).
fn walk(node: &GreenNode, offset: &mut u32, visit: &mut impl FnMut(&GreenNode, u32, u32)) {
    let start = *offset;
    for child in node.children() {
        match child {
            GreenElement::Node(child) => walk(&child, offset, visit),
            GreenElement::Token(token) => *offset += u32::from(token.text_len()),
        }
    }
    visit(node, start, *offset);
}

/// Maximum CST depth (iteratively: a damaged deep input must not recurse here).
fn cst_depth(root: &GreenNode) -> usize {
    let mut stack = vec![(GreenNode::clone(root), 0usize)];
    let mut max = 0usize;
    while let Some((node, depth)) = stack.pop() {
        max = max.max(depth);
        for child in node.children() {
            if let GreenElement::Node(child) = child {
                stack.push((GreenNode::clone(&child), depth + 1));
            }
        }
    }
    max
}

/// Every parse diagnostic as `(kind, start, end)` in source order.
fn errors(source: &str) -> Vec<(Option<SyntaxErrorKind>, u32, u32)> {
    parse(source)
        .errors
        .iter()
        .map(|error| {
            (
                error.kind,
                u32::from(error.range.start()),
                u32::from(error.range.end()),
            )
        })
        .collect()
}

// --------------------------------------------------------- analysis helpers

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: arkts_lsp::project::SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "class-expression".to_string(),
    })
}

fn on_two_mib<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    thread::Builder::new()
        .stack_size(WORKER_STACK_BYTES)
        .spawn(f)
        .expect("spawn 2 MiB thread")
        .join()
        .expect("the 2 MiB thread must return, not abort")
}

fn location(source: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: URI.parse().expect("valid URI"),
        range: range_of(source, needle, occurrence),
    }
}

fn definition_at(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Option<lsp_types::Location> {
    definition(snapshot, URI, position_of(source, needle, occurrence))
}

fn reference_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    references(snapshot, URI, position_of(source, needle, occurrence), true)
        .into_iter()
        .map(|found| found.range)
        .collect()
}

/// The ranges a rename from the caret on `needle` rewrites, ascending.
fn rename_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    let edit = rename(
        snapshot,
        URI,
        position_of(source, needle, occurrence),
        "renamed",
    )
    .expect("valid new name")
    .expect("renamable symbol");
    let mut ranges: Vec<lsp_types::Range> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flat_map(|edits| edits.into_iter().map(|edit| edit.range))
        .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

fn highlight_kinds(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<(lsp_types::Range, lsp_types::DocumentHighlightKind)> {
    document_highlight(snapshot, URI, position_of(source, needle, occurrence))
        .into_iter()
        .map(|highlight| (highlight.range, highlight.kind.expect("kind")))
        .collect()
}

/// Internal pipeline diagnostics as `(code, start, end, message)`.
fn diagnostics(source: &str) -> Vec<(DiagnosticCode, u32, u32, String)> {
    let snapshot = snapshot_for(project(), URI, source);
    let mut found: Vec<(DiagnosticCode, u32, u32, String)> = internal_diagnostics(&snapshot, URI)
        .into_iter()
        .map(|diagnostic: Diagnostic| {
            (
                diagnostic.code,
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end()),
                diagnostic.message,
            )
        })
        .collect();
    found.sort_by_key(|entry| (entry.1, entry.2));
    found
}

// ---------------------------------------------------------- nesting helpers

/// One nesting shape: a name and a wrapper that puts the inner source into
/// a fresh class-expression method body.
type NestingShape = (&'static str, fn(&str) -> String);

/// The class-expression shape used by the parser's budget table: one class
/// expression nested inside the previous one's method body.
fn nested_class_expressions(depth: usize) -> String {
    format!(
        "{}0;{}",
        "const C = class { m() { ".repeat(depth),
        "} }; ".repeat(depth)
    )
}

fn nesting_reports(output: &arkts_lsp::syntax::ParseOutput) -> usize {
    output
        .errors
        .iter()
        .filter(|error| error.kind == Some(SyntaxErrorKind::NestingTooDeep))
        .count()
}

// ---------------------------------------------------------------------------
// The four headline shapes.
// ---------------------------------------------------------------------------

#[test]
fn an_anonymous_class_expression_is_one_node_with_its_members() {
    let source = "const C = class { m() {} };";
    let tree = parse_clean(source);
    assert_eq!(
        spans(&tree, SyntaxKind::ClassExpression),
        [(10, 26)],
        "`class {{ m() {{}} }}` is one ClassExpression, the `;` stays outside"
    );
    let class = first(&tree, SyntaxKind::ClassExpression).expect("class expression node");
    assert_eq!(
        child_kinds(&class),
        [SyntaxKind::FunctionDeclaration],
        "the member list reuses the declaration's member path"
    );
    assert_eq!(
        class.text(),
        "class { m() {} }",
        "the node covers the keyword through the closing brace"
    );
}

#[test]
fn a_named_class_expression_keeps_its_name_in_the_cst() {
    // The name binds inside the class body only (see
    // `nested_scope_navigation::a_named_class_expression_binds_its_name_inside_its_body_only`);
    // the CST keeps it either way.
    let source = "const C = class Named { m() {} };";
    let tree = parse_clean(source);
    assert_eq!(spans(&tree, SyntaxKind::ClassExpression), [(10, 32)]);
    let class = first(&tree, SyntaxKind::ClassExpression).expect("class expression node");
    assert_eq!(class.text(), "class Named { m() {} }");
}

#[test]
fn a_class_expression_header_is_the_declaration_header_verbatim() {
    let source = "const C = class extends Base implements Iface { m() {} };";
    let tree = parse_clean(source);
    assert_eq!(spans(&tree, SyntaxKind::ClassExpression), [(10, 56)]);
    let class = first(&tree, SyntaxKind::ClassExpression).expect("class expression node");
    assert_eq!(
        class.text(),
        "class extends Base implements Iface { m() {} }",
        "heritage and member tokens all belong to the class expression"
    );
}

#[test]
fn a_class_expression_matches_a_class_declarations_shape() {
    // The reuse contract: the expression's node children are the
    // declaration's, token for token, once the leading `const C = ` and the
    // trailing `;` are removed. A future change that duplicates the member
    // path instead of sharing it fails here.
    let declaration = parse_clean("class D extends Base implements Iface { m() {} }");
    let expression = parse_clean("const C = class D extends Base implements Iface { m() {} };");
    let declaration = first(&declaration, SyntaxKind::ClassDeclaration).expect("declaration");
    let expression = first(&expression, SyntaxKind::ClassExpression).expect("expression");
    let kinds = |node: &GreenNode| {
        node.children()
            .iter()
            .map(|child| match child {
                GreenElement::Node(child) => format!("{:?}", child.kind()),
                GreenElement::Token(token) => format!("{:?}", token.kind()),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        kinds(&declaration),
        kinds(&expression),
        "a class expression's member structure is a class declaration's"
    );
    assert_eq!(
        declaration.text(),
        expression.text(),
        "token for token, including the name and the heritage clause"
    );
}

// ---------------------------------------------------------------------------
// Heritage shapes.
// ---------------------------------------------------------------------------

#[test]
fn heritage_expressions_type_arguments_and_multiple_bases_parse_clean() {
    for (source, span) in [
        ("const C = class extends Base {};", (10, 31)),
        ("const C = class implements Iface {};", (10, 35)),
        ("const C = class extends Array<T> {};", (10, 35)),
        ("let C = class extends mixin(Base) {};", (8, 36)),
        ("const C = class extends A, B {};", (10, 31)),
        ("const C = class extends A extends B {};", (10, 38)),
        (
            "class G<U> {}\nconst C = class<V> extends G<V> { v!: V; };",
            (24, 56),
        ),
        (
            "class Base {}\ninterface Iface { x: number; }\nconst C = class extends Base implements Iface { m() {} };",
            (55, 101),
        ),
    ] {
        let tree = parse_clean(source);
        assert_eq!(
            spans(&tree, SyntaxKind::ClassExpression),
            [span],
            "shape: {source:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Container positions.
// ---------------------------------------------------------------------------

#[test]
fn class_expressions_parse_in_every_expression_position() {
    for (source, expected) in [
        ("f(class { m() {} });", vec![(2, 18)]),
        ("f(1, class {}, 2);", vec![(5, 13)]),
        ("function f() { return class { m() {} }; }", vec![(22, 38)]),
        ("const f = () => class { m() {} };", vec![(16, 32)]),
        (
            "const a = [class {}, class Named {}];",
            vec![(11, 19), (21, 35)],
        ),
        (
            "const t = c ? class {} : class {};",
            vec![(14, 22), (25, 33)],
        ),
        ("const s = `${class {}}`;", vec![(13, 21)]),
        ("C = class { m() {} };", vec![(4, 20)]),
        ("const C = class {}\nconst D = 1;", vec![(10, 18)]),
        ("const n = new (class { m() {} })();", vec![(15, 31)]),
    ] {
        let tree = parse_clean(source);
        assert_eq!(
            spans(&tree, SyntaxKind::ClassExpression),
            expected,
            "shape: {source:?}"
        );
    }
}

#[test]
fn class_expressions_in_object_literals_and_computed_keys_build_expression_nodes() {
    //  structured the object-literal member parser: a `key: value`
    // value and a computed key are read by `parse_expression_bp`, so a class
    // expression written there now builds a real node instead of staying in a
    // flat token run. Decorator argument lists are still read as tokens on
    // their owning declaration. Both shapes stay lossless.
    let object_literal = parse_clean("const o = { k: class { m() {} } };");
    assert_eq!(
        spans(&object_literal, SyntaxKind::ClassExpression),
        [(15, 31)],
        "a member value is a structured expression"
    );
    assert_eq!(
        spans(&object_literal, SyntaxKind::ObjectExpression),
        [(10, 33)],
        "the literal still covers its whole text"
    );
    let computed = parse_clean("const o = { [class { m() {} }.name]: 1 };");
    assert_eq!(
        spans(&computed, SyntaxKind::ClassExpression),
        [(13, 29)],
        "a computed key is a structured expression"
    );
    let decorator = "function dec(v: unknown): ClassDecorator { return () => {}; }\n@dec(class { m() {} })\nclass D {}\n";
    let parsed = parse(decorator);
    assert_eq!(parsed.green.text(), decorator, "lossless: {decorator:?}");
    assert!(
        spans(&parsed.green, SyntaxKind::ClassExpression).is_empty(),
        "the decorator path stays on the token run"
    );
}

#[test]
fn nested_class_expressions_and_their_containers_parse_clean() {
    let source = concat!(
        "const C = class {\n",
        "  m() {\n",
        "    const inner = class Named extends Base {\n",
        "      n() { return () => class {}; }\n",
        "    };\n",
        "    return inner;\n",
        "  }\n",
        "};\n",
    );
    let tree = parse_clean(source);
    assert_eq!(
        spans(&tree, SyntaxKind::ClassExpression).len(),
        3,
        "the outer, the method's initializer, and the arrow body's"
    );
    let inner = first(&tree, SyntaxKind::ClassExpression).expect("class expression");
    assert_eq!(
        child_kinds(&inner),
        [SyntaxKind::FunctionDeclaration],
        "the outermost class expression owns its method"
    );
}

// ---------------------------------------------------------------------------
// Damaged headers.
// ---------------------------------------------------------------------------

#[test]
fn a_missing_body_brace_anchors_on_the_token_that_cannot_open_it() {
    // Reference TS 1005 `'{' expected.` ranges, matched exactly; the class
    // expression ends at its last header token and the current token stays
    // with the enclosing construct.
    for (source, span, start, end) in [
        ("const C = class", (10, 15), 15, 15),
        ("const C = class;", (10, 15), 15, 16),
        ("const C = class\nconst D = 1;", (10, 15), 16, 21),
        ("const C = class extends", (10, 23), 23, 23),
        ("const C = class extends;", (10, 23), 23, 24),
        ("const C = class implements", (10, 26), 26, 26),
        ("const C = class implements;", (10, 26), 26, 27),
        ("const C = class extends Base", (10, 28), 28, 28),
        (
            "const C = class extends Base const D = 1;",
            (10, 28),
            29,
            34,
        ),
        ("const C = class extends Base implements", (10, 39), 39, 39),
        (
            "const C = class extends Base implements Iface",
            (10, 45),
            45,
            45,
        ),
        ("const C = class<T>", (10, 18), 18, 18),
        ("const C = class extends (Base", (10, 29), 29, 29),
        ("const C = class Named", (10, 21), 21, 21),
        ("f(class)", (2, 7), 7, 8),
        ("f(class, 1)", (2, 7), 7, 8),
        ("f(class extends)", (2, 15), 15, 16),
        ("const a = [class, 1];", (11, 16), 16, 17),
        ("const t = c ? class : 1;", (14, 19), 20, 21),
        ("function f() { const C = class }", (25, 30), 31, 32),
        ("function f() { return class; }", (22, 27), 27, 28),
    ] {
        let parsed = parse(source);
        assert_eq!(
            parsed.green.text(),
            source,
            "lossless on damaged input: {source:?}"
        );
        assert_eq!(
            spans(&parsed.green, SyntaxKind::ClassExpression),
            [span],
            "shape: {source:?}"
        );
        assert_eq!(
            errors(source),
            [(Some(SyntaxErrorKind::MissingBrace), start, end)],
            "shape: {source:?}"
        );
    }
}

#[test]
fn an_unclosed_class_expression_body_reports_the_missing_token_once() {
    for (source, span, at) in [
        ("const C = class { m() {}", (10, 24), 24),
        ("const C = class { m() {", (10, 23), 23),
        ("const C = class {", (10, 17), 17),
        (
            "const C = class extends Base implements Iface {",
            (10, 47),
            47,
        ),
    ] {
        let parsed = parse(source);
        assert_eq!(parsed.green.text(), source, "lossless: {source:?}");
        assert_eq!(spans(&parsed.green, SyntaxKind::ClassExpression), [span]);
        assert_eq!(
            errors(source),
            [(Some(SyntaxErrorKind::LexTokenExpected), at, at)],
            "shape: {source:?}"
        );
    }
}

#[test]
fn a_stray_angle_bracket_header_is_accepted_silently() {
    // Deliberate divergence, pinned: the reference parses these headers
    // structurally (a type-parameter list, an expression heritage) and
    // reports `'>' expected.` / `'{' expected.`; this crate keeps a class
    // declaration's flat header (`class A<T extends B> {}` is the same token
    // run) and reports nothing. What must hold is the structural contract:
    // one class expression, no cascade, and an exact reconstruction.
    for (source, span) in [
        ("const C = class < extends Base {};", (10, 33)),
        ("const C = class > extends Base {};", (10, 33)),
        ("const C = class extends A < B {};", (10, 32)),
        ("const C = class extends A > B {};", (10, 32)),
        // A reserved word that cannot name the class stays header syntax:
        // the reference ends the expression at `class` and re-parses `if {}`
        // as a statement, this crate keeps the flat header. Same divergence
        // family; the node is still exactly one class expression.
        ("const C = class if {};", (10, 21)),
    ] {
        let parsed = parse(source);
        assert_eq!(parsed.green.text(), source, "lossless: {source:?}");
        assert_eq!(
            spans(&parsed.green, SyntaxKind::ClassExpression),
            [span],
            "shape: {source:?}"
        );
        assert!(
            parsed.errors.is_empty(),
            "the flat header accepts this header silently: {source:?} -> {:?}",
            parsed.errors
        );
    }
}

// ---------------------------------------------------------------------------
// Determinism and losslessness over the whole shape set.
// ---------------------------------------------------------------------------

#[test]
fn class_expression_parsing_is_deterministic_and_lossless() {
    let sources = [
        "const C = class {};",
        "const C = class Named { m() {} };",
        "const C = class extends Base implements Iface { m() {} };",
        "let C = class extends mixin(Base) {};",
        "const C = class<T> extends Base<T> implements I<T> { v: T; }",
        "const C = class { m() { return class { n() {} }; } };",
        "const C = class",
        "const C = class extends",
        "const C = class implements",
        "const C = class { m() {}",
        "const C = class {",
        "const C = class < extends Base {};",
        "const C = class > extends Base {};",
        "f(class)",
        "const a = [class, 1];",
    ];
    for source in sources {
        let first = parse(source);
        let second = parse(source);
        assert_eq!(
            first.green.text(),
            source,
            "lossless on every shape: {source:?}"
        );
        assert_eq!(
            first.green.text(),
            second.green.text(),
            "byte-identical CST on a repeated parse: {source:?}"
        );
        assert_eq!(
            format!("{:?}", first.errors),
            format!("{:?}", second.errors),
            "byte-identical diagnostics on a repeated parse: {source:?}"
        );
        assert_eq!(
            spans(&first.green, SyntaxKind::ClassExpression),
            spans(&second.green, SyntaxKind::ClassExpression),
            "stable spans: {source:?}"
        );
    }
}

#[test]
fn class_expression_parsing_is_lossless_and_deterministic_at_every_truncation() {
    // Truncating a class-expression source at **every** character boundary
    // must stay total: the CST reconstructs the prefix exactly, two parses
    // agree byte for byte on tree and diagnostics, no error range escapes the
    // source, and the report count stays bounded (one header or body anchor,
    // never a per-character cascade). A plain and a non-BMP fixture are swept.
    let sources = [
        concat!(
            "const C = class Named extends Base implements Iface { m(a: number) { const x = a; return x; } };\n",
            "class Base { b() {} }\n",
            "interface Iface { m(a: number): void; }\n",
        ),
        "const pad = \"\u{1F600}\";\nconst C = class extends Base { m() { return (\u{1F600}); } };\nclass Base {}\n",
    ];
    for source in sources {
        let boundaries: Vec<usize> = source
            .char_indices()
            .map(|(at, _)| at)
            .chain(std::iter::once(source.len()))
            .collect();
        assert!(boundaries.len() > 60, "the sweep must be dense");
        for end in boundaries {
            let prefix = &source[..end];
            let first = parse(prefix);
            let second = parse(prefix);
            assert_eq!(
                first.green.text(),
                prefix,
                "lossless at byte {end} of {source:?}"
            );
            assert_eq!(
                first.green.text(),
                second.green.text(),
                "byte-identical CST at byte {end}"
            );
            assert_eq!(
                format!("{:?}", first.errors),
                format!("{:?}", second.errors),
                "byte-identical diagnostics at byte {end}"
            );
            assert!(
                first.errors.len() <= 4,
                "bounded recovery at byte {end}: {:?}",
                first.errors
            );
            for error in &first.errors {
                assert!(
                    u32::from(error.range.end()) as usize <= prefix.len(),
                    "error range escapes the source at byte {end}: {error:?}"
                );
            }
            assert_eq!(
                spans(&first.green, SyntaxKind::ClassExpression),
                spans(&second.green, SyntaxKind::ClassExpression),
                "stable class-expression spans at byte {end}"
            );
        }
    }
}

#[test]
fn class_declaration_parsing_is_unchanged_by_the_expression_production() {
    // The declaration path shares the header and member code, so its shape is
    // pinned here beside the expression's.
    let tree = parse_clean("class A extends Base implements Iface { m() {} }");
    assert_eq!(spans(&tree, SyntaxKind::ClassDeclaration), [(0, 48)]);
    assert_eq!(spans(&tree, SyntaxKind::ClassExpression), []);
    let declaration = first(&tree, SyntaxKind::ClassDeclaration).expect("declaration");
    assert_eq!(
        child_kinds(&declaration),
        [SyntaxKind::FunctionDeclaration],
        "the member list is unchanged"
    );

    // An anonymous class *declaration* keeps its own (nameless) shape: it is
    // not a class expression.
    let tree = parse_clean("class {}");
    assert_eq!(spans(&tree, SyntaxKind::ClassDeclaration), [(0, 8)]);
    assert_eq!(spans(&tree, SyntaxKind::ClassExpression), []);
}

// ---------------------------------------------------------------------------
// Navigation, scopes and diagnostics.
// ---------------------------------------------------------------------------

#[test]
fn a_named_class_expression_binds_only_its_own_name_in_its_scope() {
    // The expression's own name binds inside its body and nowhere else,
    // asserted on the binder's scope tree (not through a feature): the
    // expression opens one block scope holding a single `Class` symbol whose
    // name range is the name token, its method body hangs off that scope, and
    // the module scope never learns the name. The navigation half is asserted
    // below and, at the occurrence-set level, in
    // `nested_scope_navigation::a_named_class_expression_binds_its_name_inside_its_body_only`.
    let source = concat!(
        "const C = class Named { m() { return Named; } };\n",
        "const D = Named;\n",
    );
    let parsed = parse(source);
    let scope = bind_parsed(&parsed);
    assert_eq!(
        scope
            .symbols
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>(),
        ["C", "D"],
        "the expression declares nothing in the module scope"
    );
    let class_scope = scope
        .child_scopes
        .iter()
        .find(|scope| scope.kind == ScopeKind::Block)
        .expect("the class expression opens a block scope");
    assert_eq!(
        class_scope
            .symbols
            .iter()
            .map(|symbol| (symbol.name.as_str(), symbol.kind))
            .collect::<Vec<_>>(),
        [("Named", SymbolKind::Class)]
    );
    assert_eq!(
        u32::from(class_scope.symbols[0].name_range.start()),
        offset_of(source, "Named", 0) as u32,
        "the symbol points at the expression's own name token"
    );
    assert_eq!(
        class_scope.child_scopes.len(),
        1,
        "the method body hangs off the expression's scope"
    );

    // The navigation half of the same contract: the body's read resolves the
    // expression's own name, and a read after the expression does not.
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        definition_at(&snapshot, source, "Named", 1),
        Some(location(source, "Named", 0)),
        "the body read navigates to the expression's own name"
    );
    assert_eq!(
        definition_at(&snapshot, source, "Named", 2),
        None,
        "the read after the expression navigates nowhere"
    );
}

#[test]
fn a_keyword_shaped_anonymous_class_name_stays_fail_closed() {
    // The parser records the anonymous expression's contextual keyword as its
    // name (a pre-existing binder behaviour the heritage classification does
    // not change), so `class implements Iface {}` opens a block scope whose
    // only symbol is named `implements`. The mis-read name is fail-closed
    // downstream: a read of it resolves to nothing and joins no occurrence
    // set, so it cannot be navigated to or renamed from. The clause-less
    // `class implements {}` residual is pinned in
    // `occurrence_scope::the_clause_less_implements_residual_is_unchanged`.
    let source = concat!(
        "interface Iface { x: number; }\n",
        "const C = class implements Iface { m() {} };\n",
    );
    let parsed = parse(source);
    let scope = bind_parsed(&parsed);
    let class_scope = scope
        .child_scopes
        .iter()
        .find(|scope| scope.kind == ScopeKind::Block)
        .expect("the class expression opens a block scope");
    assert_eq!(
        class_scope
            .symbols
            .iter()
            .map(|symbol| (symbol.name.as_str(), symbol.kind))
            .collect::<Vec<_>>(),
        [("implements", SymbolKind::Class)],
        "the parser named the anonymous class expression `implements`"
    );

    let read = concat!(
        "interface Iface { x: number; }\n",
        "const C = class implements Iface { m() { return implements; } };\n",
    );
    let read_snapshot = snapshot_for(project(), URI, read);
    assert_eq!(definition_at(&read_snapshot, read, "implements", 1), None);
    assert!(reference_ranges(&read_snapshot, read, "implements", 1).is_empty());
}

#[test]
fn legal_class_expression_shapes_stay_diagnostic_free() {
    // A cross-section of legal class-expression placements must stay
    // diagnostic-free through the whole internal pipeline (parse, bind, type).
    // The reference parses and checks every one of these without a diagnostic;
    // a fabricated report on any of them fails here.
    let shapes = [
        "const C = class { m() {} };\n",
        "const C = class Named { m() { return 1; } };\n",
        "function f() { return class { m() {} }; }\n",
        "const a = [class {}, class Named {}];\n",
        "interface O { k: object; }\nconst o: O = { k: class { m() {} } };\n",
        "(class { m() {} })();\n",
        "class Base { b() {} }\nconst C = class extends Base { m() {} };\n",
        "namespace ns { export class Base { b() {} } }\nconst C = class extends ns.Base { m() {} };\n",
        "class Box<T> { v!: T; }\nclass T2 {}\nconst C = class extends Box<T2> { m() {} };\n",
        "interface Iface { m(): void; }\nconst C = class implements Iface { m() {} };\n",
        "class Base { b() {} }\ninterface Iface { m(): void; }\nconst C = class extends Base implements Iface { m() {} };\n",
        "class Base { b() {} }\nconst C = class { m() { const inner = class Named extends Base { n() { return () => class {}; } }; return inner; } };\n",
        "class K { m() { const C = class {}; return C; } }\n",
        "@Component\nstruct S { build() { const C = class { m() {} }; C; } }\n",
        "function f(x = class { m() {} }) { return x; }\n",
        "const C = class Named { m() { return Named; } };\n",
        "const C = class { x = class { m() {} }; };\n",
        "const C = class { [class { m() {} }.name]() {} };\n",
        "const s = `${class { m() {} }}`;\n",
        "const t = c ? class {} : class {};\n",
        "interface ClassLike { m(): void; }\nconst x = (class { m() {} }) as ClassLike;\n",
        "const pad = \"\u{1F600}\";\nconst C = class { m() { return pad; } };\n",
        "const C = class { get g() { return 1; } };\n",
        "const C = class { static x = class { m() {} }; };\n",
        "class Base { b() {} }\nconst C = class extends (Base) { m() {} };\n",
    ];
    for source in shapes {
        assert!(
            diagnostics(source).is_empty(),
            "legal shape reported diagnostics: {source:?} -> {:?}",
            diagnostics(source)
        );
    }
}

#[test]
fn a_member_name_collision_fabricates_no_duplicate_declaration() {
    // `const m = 1; const C = class { m() { return m; } };` used to read the
    // member name as a second declaration of `m` in the enclosing scope and
    // fabricate `DeclarationDuplicateName` (`duplicate declaration of 'm'` at
    // 31..32). The reference reports nothing here; this pins that the false
    // positive stays gone, and the occurrence sets behind the same shape (the
    // outer binding versus the member's own token), which
    // `nested_scope_navigation::a_class_expression_declares_no_member_name_in_the_enclosing_scope`
    // also pins.
    let source = concat!("const m = 1;\n", "const C = class { m() { return m; } };\n",);
    assert!(
        diagnostics(source).is_empty(),
        "the reference reports nothing here; the parser used to fabricate a duplicate"
    );

    // The occurrence sets behind the same shape: the outer binding keeps its
    // declaration and the method body's read, and the member name is its own
    // set — it never joins the outer binding.
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        reference_ranges(&snapshot, source, "m", 2),
        vec![range_of(source, "m", 0), range_of(source, "m", 2)],
        "the body's read is the outer binding's, without the member name"
    );
    assert_eq!(
        reference_ranges(&snapshot, source, "m", 1),
        vec![range_of(source, "m", 1)],
        "the member answers its own token alone"
    );
}

#[test]
fn a_class_expression_argument_is_dropped_from_the_arity_check() {
    // `f(1, class {})` is legal and the reference reports 2345 on the class
    // expression's type, but the class-expression item is attached as a body
    // item and never counts as an argument, so this crate reports
    // `TypeArgumentCount Expected 2 arguments, but got 1.` (TS 2554 family).
    // The exact fabricated report is pinned so a fix is visible.
    let source = concat!(
        "function f(_a: number, _b: number): void {}\n",
        "f(1, class {});\n",
    );
    assert_eq!(
        diagnostics(source),
        [(
            DiagnosticCode::TypeArgumentCount,
            44,
            58,
            "Expected 2 arguments, but got 1.".to_string()
        )],
        "a fabricated arity report on legal code (the reference reports 2345)"
    );

    // The **function-expression** control used to fabricate the same arity
    // report: a `function` expression was not a value expression, so the
    // argument was dropped. It is lowered as a callable now, so
    // the call has its one argument and the reference's own 2345 is reported
    // instead — the fabrication is gone from this shape while the
    // class-expression one above stays open.
    let control = concat!("function f(_v: number): void {}\n", "f(function () {});\n",);
    assert_eq!(
        diagnostics(control)
            .into_iter()
            .map(|entry| (entry.0, entry.3))
            .collect::<Vec<_>>(),
        [(
            DiagnosticCode::TypeArgumentNotAssignable,
            "Argument of type '() => void' is not assignable to parameter of type 'number'."
                .to_string()
        )],
        "the reference's own argument relation, not a fabricated count"
    );
}

// ---------------------------------------------------------------------------
// Folding and ArkUI lowering.
// ---------------------------------------------------------------------------

#[test]
fn folding_ranges_agree_between_a_declaration_and_an_expression() {
    // A class expression's braces fold exactly like a class declaration's: the
    // same fold set for the same multi-line shape, so no brace group is lost or
    // invented.
    let declaration = "class D {\n  m() {\n    const x = 1;\n  }\n}\n";
    let expression = "const C = class {\n  m() {\n    const y = 1;\n  }\n};\n";
    let folds = |source: &str| {
        let snapshot = snapshot_for(project(), URI, source);
        let mut ranges: Vec<(u32, u32)> = folding_ranges(&snapshot, URI)
            .into_iter()
            .map(|range| (range.start_line, range.end_line))
            .collect();
        ranges.sort();
        ranges
    };
    let expected = [(0, 4), (1, 3)];
    assert_eq!(folds(declaration), expected);
    assert_eq!(
        folds(expression),
        expected,
        "a class expression folds like a declaration"
    );
}

#[test]
fn a_class_expression_inside_a_component_body_adds_no_component() {
    // ArkUI HIR lowering walks the whole CST; a class expression inside a
    // component's `build` must lower without panicking and must not change the
    // component list or the struct metadata — its braces are not a component
    // expression. The three sources differ only by the class expression's
    // presence and position, so the HIR they produce must agree.
    let head = "@Entry\n@Component\nstruct Index {\n  build() {\n";
    let control = format!("{head}    Column() {{\n      Text('hi')\n    }}\n  }}\n}}\n");
    let before = format!(
        "{head}    const helper = class {{ m() {{ return 1; }} }};\n    Column() {{\n      Text('hi')\n    }}\n  }}\n}}\n"
    );
    let after = format!(
        "{head}    Column() {{\n      Text('hi')\n    }}\n    const helper = class {{ m() {{ return 1; }} }};\n  }}\n}}\n"
    );
    let components = |source: &str| {
        let parsed = parse_module(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let hir = ArkUiHir::lower(&parsed, ParseConfig::arkts());
        assert_eq!(hir.metadata.len(), 1, "the struct keeps its metadata");
        hir.components
            .iter()
            .map(|component| component.name.clone())
            .collect::<Vec<_>>()
    };
    let expected = components(&control);
    assert!(!expected.is_empty(), "the control must find a component");
    assert_eq!(components(&before), expected, "before the component call");
    assert_eq!(components(&after), expected, "after the component call");
}

// ---------------------------------------------------------------------------
// UTF-16 coordinates.
// ---------------------------------------------------------------------------

#[test]
fn heritage_ranges_are_utf16_behind_a_non_bmp_prefix() {
    // Ranges behind and inside a class expression are UTF-16, matching the
    // reference. The reference answers `Base`'s declaration at line 1,
    // characters 6..10 and the heritage token at line 0, 44..48, so a
    // byte-column regression behind the two non-BMP code points fails here.
    let source = concat!(
        "const pad = \"\u{1F600}\u{1F600}\"; const C = class extends Base implements Iface { m() {} };\n",
        "class Base { b() {} }\n",
        "interface Iface { x: number; }\n",
    );
    let snapshot = snapshot_for(project(), URI, source);
    // In this fixture the heritage token precedes the declaration, so
    // occurrence is the token on line 0 and the declaration below it.
    assert_eq!(
        definition_at(&snapshot, source, "Base", 0),
        Some(location(source, "Base", 1))
    );
    assert_eq!(
        highlight_kinds(&snapshot, source, "Base", 0)
            .into_iter()
            .map(|(range, _)| range)
            .collect::<Vec<_>>(),
        vec![range_of(source, "Base", 0), range_of(source, "Base", 1)],
    );
    assert_eq!(
        rename_ranges(&snapshot, source, "Base", 0),
        vec![range_of(source, "Base", 0), range_of(source, "Base", 1)],
        "the client edit carries UTF-16 columns"
    );
    assert_eq!(
        rename_ranges(&snapshot, source, "Iface", 0),
        vec![range_of(source, "Iface", 0), range_of(source, "Iface", 1)]
    );
    // The fixture itself must place the tokens where the reference did.
    assert_eq!(range_of(source, "Base", 0).start.character, 44);
    assert_eq!(range_of(source, "Iface", 0).start.character, 60);
}

// ---------------------------------------------------------------------------
// Recursion budget, stack and recovery.
// ---------------------------------------------------------------------------

#[test]
fn a_class_expression_nesting_allowance_is_twenty() {
    // The class-expression production spends more budget units per source
    // level than any other shape (a statement, an expression, the class
    // expression itself, the member list, the item and the method body), so
    // the parser's budget table allows exactly 20 clean levels and refuses the
    // 21st. The recovery and 2 MiB-stack contract is pinned in
    // `deep_nesting::class_expression_nesting_charges_the_budget_and_recovers`;
    // this pins the allowance itself.
    let boundary = on_two_mib(|| {
        let mut deepest = 0usize;
        for depth in 1..=32 {
            if parse_module(&nested_class_expressions(depth))
                .errors
                .is_empty()
            {
                deepest = depth;
            } else {
                break;
            }
        }
        deepest
    });
    assert_eq!(
        boundary, 20,
        "the class-expression allowance changed (parser.rs budget table)"
    );

    let at = nested_class_expressions(boundary);
    let clean = on_two_mib({
        let source = at.clone();
        move || parse_module(&source)
    });
    assert!(clean.errors.is_empty(), "{:?}", clean.errors);
    assert_eq!(clean.green.text(), at);

    let over_source = nested_class_expressions(boundary + 1);
    let over = on_two_mib({
        let source = over_source.clone();
        move || parse_module(&source)
    });
    assert_eq!(
        nesting_reports(&over),
        1,
        "one level past the boundary reports one refusal: {:?}",
        over.errors
    );
    assert!(
        over.errors.len() <= 3,
        "the refusal must not cascade: {:?}",
        over.errors
    );
    assert_eq!(over.green.text(), over_source, "lossless past the boundary");
}

/// Every container position that reaches the class-expression production stays
/// bounded on a 2 MiB stack: a 2 000-level nesting through an array, a call
/// argument, a generic call, a return, a ternary, a template, a default
/// parameter, `new (…)()`, an arrow body, an IIFE, a field initializer, a
/// computed key, a spread, an `as` expression, a getter or a static field
/// reports at least one refusal, never more than a few dozen reports, and keeps
/// the CST shallow and the text lossless. This is the sweep that would catch an
/// uncharged recursive path: such a path aborts the 2 MiB thread here.
#[test]
fn every_container_position_bounds_a_deep_class_expression() {
    let shapes: [NestingShape; 16] = [
        ("array", |s| {
            format!("const a = [class {{ m() {{ {s} }} }}];")
        }),
        ("call-arg", |s| format!("f(class {{ m() {{ {s} }} }});")),
        ("generic-call", |s| {
            format!("f<T>(class {{ m() {{ {s} }} }});")
        }),
        ("return", |s| {
            format!("function f() {{ return class {{ m() {{ {s} }} }}; }}")
        }),
        ("ternary", |s| {
            format!("const t = c ? class {{ m() {{ {s} }} }} : 0;")
        }),
        ("template", |s| {
            format!("const t = `${{class {{ m() {{ {s} }} }}}}`;")
        }),
        ("default-param", |s| {
            format!("function f(x = class {{ m() {{ {s} }} }}) {{}}")
        }),
        ("new-paren", |s| {
            format!("const n = new (class {{ m() {{ {s} }} }})();")
        }),
        ("arrow-body", |s| {
            format!("const g = () => class {{ m() {{ {s} }} }};")
        }),
        ("iife", |s| format!("(class {{ m() {{ {s} }} }})();")),
        ("field-initializer", |s| {
            format!("const C = class {{ x = class {{ m() {{ {s} }} }}; }};")
        }),
        ("computed-key", |s| {
            format!("const C = class {{ [class {{ m() {{ {s} }} }}.name]() {{}} }};")
        }),
        ("spread", |s| format!("f(...[class {{ m() {{ {s} }} }}]);")),
        ("as-expression", |s| {
            format!("(class {{ m() {{ {s} }} }}) as any;")
        }),
        ("getter", |s| {
            format!("class {{ get g() {{ return class {{ m() {{ {s} }} }} }} }}")
        }),
        ("static-field", |s| {
            format!("class {{ static x = class {{ m() {{ {s} }} }}; }}")
        }),
    ];
    for (name, shape) in shapes {
        let mut source = String::from("0;");
        for _ in 0..2_000 {
            source = shape(&source);
        }
        let (reports, error_count, depth) = on_two_mib({
            let source = source.clone();
            move || {
                let output = parse_module(&source);
                (
                    nesting_reports(&output),
                    output.errors.len(),
                    cst_depth(&output.green),
                )
            }
        });
        assert!(
            reports >= 1,
            "{name}: the budget must refuse a 2 000-level nesting"
        );
        // The count must not grow with depth: the computed-key shape reports
        // the same count at 2 000 and at 20 000 levels.
        assert!(
            error_count <= 64,
            "{name}: bounded recovery, got {error_count} diagnostics"
        );
        assert!(depth < 400, "{name}: recovered CST depth {depth}");
        assert_eq!(
            parse_module(&source).green.text(),
            source,
            "{name} lossless"
        );
    }
}
