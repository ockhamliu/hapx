//! Unit tests for body lowering and inference v1 (gap plan P4.3, task
//! package N4 "body inference v1"): literal/initializer/array/object/member/
//! call/new/operator/conditional/return inference, expected-type
//! propagation and literal widening, nested bodies, shadowing, and the
//! recovery rules (unknown identifiers, self-referential initializers,
//! missing expressions) — all through the pure IDE façade, no LSP layer.
//!
//! Every case is hermetic: parse a string, query an offset, assert the POD
//! [`TypeAt`] result (display string + [`TyId`] + range). No filesystem, no
//! environment, no snapshot wiring except the one `expr_type_in_file` test,
//! which uses a tempdir project opened in an [`AnalysisHost`] like the
//! cross-file navigation tests.

use std::sync::Arc;

use arkts_lsp::analysis::body::{BodyMap, BodyOwner, Expr, Pat};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::infer::{TypeAt, TypeMember, TypeMemberKind, expr_type_at};
use arkts_lsp::analysis::item_tree::ItemTree;
use arkts_lsp::analysis::ty::diagnostics::type_diagnostics;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{ParseConfig, parse, parse_with_config};
use arkts_lsp::text::{TextPosition, path_to_uri};

/// The type the façade reports for the last character of the `n`-th
/// occurrence of `needle` (0-based). The offset lands inside the needle, so
/// it is inside whatever expression spans it.
fn type_on_nth(source: &str, needle: &str, n: usize) -> TypeAt {
    let start = source
        .match_indices(needle)
        .nth(n)
        .expect("needle present")
        .0 as u32;
    let offset = start + needle.len() as u32 - 1;
    expr_type_at(source, TextPosition::new(offset)).expect("type at needle")
}

fn type_on(source: &str, needle: &str) -> TypeAt {
    type_on_nth(source, needle, 0)
}

// ------------------------------------------------------------------ success

#[test]
fn literals_infer_their_types() {
    for (decl, expected) in [
        ("const a = 1;", "1"),
        ("const b = 'x';", "'x'"),
        ("const c = true;", "true"),
        ("const d = 10n;", "10n"),
        ("const e = null;", "null"),
        ("const f = undefined;", "undefined"),
        ("const g = `t${1}`;", "string"),
        ("const h = /re/g;", "unknown"),
    ] {
        let name = &decl[6..7];
        assert_eq!(
            type_on(decl, &format!("const {name}")).display,
            expected,
            "{decl}"
        );
    }
}

#[test]
fn variable_initializers_resolve_references() {
    // A const binding keeps its literal type, so `y` copies it; a `let`
    // binding of the same value widens (asserted in the widening test).
    let source = "const x = 1;\nconst y = x;\n";
    assert_eq!(type_on(source, "y = x").display, "1");
}

#[test]
fn array_literals_widen_elements_and_union_them() {
    assert_eq!(
        type_on("const xs = [1, 2, 3];", "[1, 2, 3]").display,
        "number[]"
    );
    assert_eq!(
        type_on("const ys = [1, 'a'];", "[1, 'a']").display,
        "(number | string)[]"
    );
    assert_eq!(type_on("const es = [];", "[]").display, "never[]");
    // Element access resolves to the element type.
    assert_eq!(
        type_on("const xs = [1, 2];\nconst v = xs[0];", "xs[0]").display,
        "number"
    );
}

#[test]
fn object_literals_infer_widened_property_types() {
    assert_eq!(
        type_on(
            "const p = { x: 1, y: 'a', z: true };",
            "{ x: 1, y: 'a', z: true }"
        )
        .display,
        "{ x: number; y: string; z: boolean }"
    );
    // Nested object literals lower recursively.
    assert_eq!(
        type_on("const q = { p: { x: 1 } };", "{ p: { x: 1 } }").display,
        "{ p: { x: number } }"
    );
    // Shorthand properties take the referenced binding's widened type.
    assert_eq!(
        type_on("const a = 1;\nconst s = { a, b: 'k' };", "{ a, b: 'k' }").display,
        "{ a: number; b: string }"
    );
    // Method members infer a function type from their return statements.
    assert_eq!(
        type_on("const c = { run() { return 1; } };", "run()").display,
        "() => number",
        "the method member's own type"
    );
    assert_eq!(
        type_on("const c = { run() { return 1; } };", "= {").display,
        "{ run: () => number }",
        "the object literal's type"
    );
}

#[test]
fn facade_exposes_object_members_without_leaking_the_interner() {
    let at = type_on(
        "const value = { count: 1, reset() { return 0; } };",
        "{ count",
    );
    assert!(!at.is_recovery);
    assert_eq!(
        at.members,
        Some(vec![
            TypeMember {
                name: "count".to_string(),
                kind: TypeMemberKind::Property,
            },
            TypeMember {
                name: "reset".to_string(),
                kind: TypeMemberKind::Method,
            },
        ])
    );

    let recovery = type_on("const value = missing;", "missing");
    assert!(recovery.is_recovery);
    assert_eq!(recovery.members, None);
}

#[test]
fn facade_exposes_callable_parameters_with_declaration_anchors() {
    // A declared function: names come from the lowered parameter patterns and
    // types from the inferred function type.
    let source = "function f(a: number, b: string) {}\nconst r = f(1, 'x');\n";
    let at = type_on(source, "r = f");
    assert!(!at.is_recovery);
    let signature = at.signature.expect("function type signature");
    let params = signature
        .params
        .iter()
        .map(|param| {
            (
                param.name.as_deref().unwrap_or_default(),
                param.display.as_str(),
                param.is_recovery,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(params, vec![("a", "number", false), ("b", "string", false)]);
    // Every parameter carries the declared source span, the only channel for
    // surface syntax the type core erases (`?`, `...`, destructuring).
    assert!(
        signature
            .params
            .iter()
            .all(|param| param.decl_range.is_some())
    );

    // An object-literal method member: the member is a structured callable
    // node, so its parameter annotation is lowered and the façade reports the
    // declared type with its source span attached (; the token-path
    // lowering this replaced reported a recovery `unknown`).
    let literal = "const o = { m(a: number) {} };\nconst r = o.m(1);\n";
    let at = type_on(literal, "o.m");
    let signature = at.signature.expect("member function type signature");
    assert_eq!(signature.params.len(), 1);
    assert_eq!(signature.params[0].name.as_deref(), Some("a"));
    assert_eq!(signature.params[0].display, "number");
    assert!(!signature.params[0].is_recovery);
    assert_eq!(
        signature.params[0]
            .decl_range
            .map(|range| u32::from(range.len())),
        Some("a: number".len() as u32)
    );

    // A non-callable query exposes no signature.
    assert_eq!(type_on("const n = 1;", "= 1").signature, None);
}

#[test]
fn member_access_resolves_object_literal_properties() {
    let source = "const p = { x: 1, y: 'a' };\nconst px = p.x;\nconst py = p.y;\n";
    assert_eq!(type_on(source, "p.x").display, "number");
    assert_eq!(type_on(source, "p.y").display, "string");
    // Element access with a string index resolves the property too.
    let indexed = "const p = { x: 1 };\nconst v = p[\"x\"];\n";
    assert_eq!(type_on(indexed, "p[\"x\"]").display, "number");
}

#[test]
fn calls_use_function_signatures_and_return_summaries() {
    let source = concat!(
        "function add(a: number, b: number): number { return a + b; }\n",
        "const s = add(1, 2);\n",
    );
    assert_eq!(type_on(source, "add(1, 2)").display, "number");

    // Unannotated return types come from the body's return summary.
    let inferred = concat!(
        "function greet() { return 'hi'; }\n",
        "const v = greet();\n",
    );
    assert_eq!(type_on_nth(inferred, "greet()", 1).display, "string");

    // Calls on object-literal methods resolve through the property type.
    let method = "const c = { run() { return 1; } };\nconst r = c.run();\n";
    assert_eq!(type_on(method, "c.run()").display, "number");
}

#[test]
fn new_resolves_top_level_classes_and_enums() {
    let class = "class Point { }\nconst p = new Point();\n";
    assert_eq!(type_on(class, "new Point()").display, "Point");
    let enum_source = "enum Color { Red }\nconst c = Color.Red;\n";
    assert_eq!(type_on(enum_source, "Color.Red").display, "unknown");
}

#[test]
fn operators_follow_the_conservative_rules() {
    assert_eq!(type_on("const n = 1 + 2;", "1 +").display, "number");
    assert_eq!(type_on("const b = 1 < 2;", "1 <").display, "boolean");
    assert_eq!(type_on("const s = 'a' + 1;", "'a' +").display, "string");
    assert_eq!(type_on("const big = 5n - 1n;", "5n -").display, "bigint");
    let flag = "let flag = true;\nconst u = !flag;";
    assert_eq!(type_on(flag, "= !").display, "boolean");
    // Logical operators read their left operand's fact and only union the
    // right one in when it can run, so they are *not* a plain
    // operand union. Both anchors below were measured against the DevEco
    // 26.0.0.851 checker (see `flow_narrowing.rs`'s
    // `the_short_circuit_operator_result_types_match_the_reference`).
    //
    // `1 ?? 2` is `1`: the right operand is unreachable because `1` can never
    // be nullish. The `&&` row is where the reference and this stage still
    // differ: the reference reads `flag`'s *flow* type — the literal `true`
    // its initializer wrote — so the falsy half is empty and `flag && 1` is
    // `1`, while this stage widens `let flag = true` to `boolean` at the read
    // and answers `false | 1`. That gap is the model's declared-literal flow
    // (pre-existing, not operator modelling) and is registered as a boundary
    // beside the operator anchors rather than papered over here.
    assert_eq!(
        type_on("let flag = true;\nconst l = flag && 1;", "flag &&").display,
        "false | 1"
    );
    assert_eq!(type_on("const n = 1 ?? 2;", "1 ??").display, "1");
    // The one shape that *is* a plain union: a left operand that is always
    // truthy keeps only itself, and `number` subsumes the fresh `0`.
    assert_eq!(
        type_on(
            "const v: number | undefined = undefined;\nconst n = v ?? 0;",
            "v ??"
        )
        .display,
        "number"
    );
}

/// A negation of a number literal is the *fresh* negated literal type, like
/// the reference checker's `-1` (and like the BigInt case above). That is what
/// makes a negative literal type annotation assignable: `const n: -1 = -1;` is
/// reference-clean (`lit-negative-number-type`), and typing the operand as
/// plain `number` fabricated a 2322 once the parser learned to read `-1` as a
/// type; `-0` normalizes back to `0` like every other number literal.
#[test]
fn negated_number_literals_keep_their_literal_type() {
    // The offset lands on the `-`, i.e. on the unary node itself rather than
    // on its literal operand (which keeps the un-negated literal type).
    assert_eq!(type_on("const n = -1;", "-").display, "-1");
    assert_eq!(type_on("const n = -1.5;", "-").display, "-1.5");
    assert_eq!(type_on("const n = - 1;", "-").display, "-1");
    assert_eq!(type_on("const n = -0;", "-").display, "0");
    assert_eq!(type_on("const b = -10n;", "-").display, "-10n");
    assert_eq!(type_on("const n = -1;", "1").display, "1");
    // A non-literal operand stays `number`.
    let source = "let x = 1;\nconst n = -x;";
    assert_eq!(type_on(source, "-x").display, "number");
}

/// A negation mints the fresh negated literal only when its operand *is* a
/// literal: the reference's `checkPrefixUnaryExpression` switches on
/// `node.operand.kind`, so `- -1`, `-(-1)` and `-a` (with `const a = 1`) type
/// `number` even though their operands have literal types. Minting from the
/// operand's type instead hid the reference's 2322 on `const n: 1 = - -1;`.
#[test]
fn negated_non_literal_operands_stay_number() {
    for source in ["const n = - -1;", "const n = -(-1);"] {
        let offset = source
            .find("- ")
            .or_else(|| source.find("-("))
            .expect("outer negation") as u32;
        let at = expr_type_at(source, TextPosition::new(offset)).expect("outer unary type");
        assert_eq!(at.display, "number", "{source}");
    }
    let source = "const a = 1;\nconst n = -a;";
    let offset = source.rfind("-a").expect("negation") as u32;
    let at = expr_type_at(source, TextPosition::new(offset)).expect("outer unary type");
    assert_eq!(at.display, "number", "{source}");

    // The type-level consequence: the reference reports the mismatch, so a
    // fresh literal type here would be a false negative.
    let mismatches = type_diagnostics(&parse_with_config(
        "const n: 1 = - -1;",
        ParseConfig::arkts(),
    ));
    assert_eq!(mismatches.len(), 1, "{mismatches:?}");
    assert_eq!(mismatches[0].code.number(), 2322);
    assert_eq!(
        mismatches[0].message,
        "Type 'number' is not assignable to type '1'."
    );
    // ... while the literal operand keeps its literal type (`-1` is `-1`).
    assert!(
        type_diagnostics(&parse_with_config(
            "const n: -1 = -1;",
            ParseConfig::arkts()
        ))
        .is_empty()
    );
}

#[test]
fn conditional_expressions_union_their_branches() {
    // Even with an undeclared condition the branch union stays intact
    // (error containment: the condition's failure must not poison it).
    assert_eq!(
        type_on("const m = cond ? 1 : 'a';", "cond ?").display,
        "1 | 'a'"
    );
    assert_eq!(
        type_on("const m = cond ? 1 : 'a';", "cond").display,
        "error"
    );
    let declared = "let cond = true;\nconst m = cond ? 1 : 2;\n";
    assert_eq!(type_on(declared, "cond ?").display, "1 | 2");
}

#[test]
fn return_summaries_union_widened_returns() {
    let source = "function g() { return 1; return 'a'; }\n";
    let parsed = parse(source);
    let map = BodyMap::lower(&parsed);
    let mut interner = arkts_lsp::analysis::TyInterner::new();
    let result = arkts_lsp::analysis::infer::infer_def(&map, 0, &mut interner);
    let summary = result.return_summary.expect("return summary");
    assert_eq!(interner.display(summary), "number | string");

    // No return statement: void. A bare `return;` contributes undefined.
    let bare = "function e() {}\nfunction b() { return; }\n";
    let parsed = parse(bare);
    let map = BodyMap::lower(&parsed);
    let mut interner = arkts_lsp::analysis::TyInterner::new();
    let empty = arkts_lsp::analysis::infer::infer_def(&map, 0, &mut interner);
    assert_eq!(empty.return_summary, None, "empty body has no returns");
    let bare_result = arkts_lsp::analysis::infer::infer_def(&map, 1, &mut interner);
    let bare_summary = bare_result.return_summary.expect("bare return summary");
    assert_eq!(interner.display(bare_summary), "undefined");
}

// ----------------------------------------------------------------- boundary

#[test]
fn expected_type_propagation_widens_annotated_initializers() {
    // The annotation drives the initializer's context type: the literal
    // widens to the annotated primitive.
    assert_eq!(type_on("const x: number = 1;", "const x").display, "number");
    assert_eq!(type_on("const x: number = 1;", "1").display, "number");
    assert_eq!(type_on("let y: string = 'a';", "let y").display, "string");
    // Annotated parameters carry their declared type into the body.
    let param = "function f(a: number) { return a; }\n";
    assert_eq!(type_on(param, "return a").display, "number");
    // Annotated return types win over the body's summary.
    let ret = "function h(): string { return 'x'; }\nconst v = h();\n";
    assert_eq!(type_on_nth(ret, "h()", 1).display, "string");
}

#[test]
fn literal_widening_follows_const_and_let() {
    // `const` keeps the literal type; `let`/`var` widen to the primitive
    // (TS semantics). The literal *expression* itself stays literal in both.
    assert_eq!(type_on("const a = 1;", "const a").display, "1");
    assert_eq!(type_on("const a = 1;", "1").display, "1");
    assert_eq!(type_on("let b = 1;", "let b").display, "number");
    assert_eq!(type_on("var c = 'x';", "var c").display, "string");
    assert_eq!(type_on("let n = 10n;", "let n").display, "bigint");
    // Null and undefined do not widen (strict-null-checks alignment).
    assert_eq!(type_on("let e = null;", "let e").display, "null");
    assert_eq!(type_on("let u = undefined;", "let u").display, "undefined");
    // `let` widens literal union members too.
    let both = "let cond = true;\nlet m = cond ? 1 : 'a';\n";
    assert_eq!(type_on(both, "let m").display, "number | string");
    assert_eq!(type_on(both, "cond ?").display, "1 | 'a'");
}

#[test]
fn nested_bodies_lower_into_the_parent_def() {
    // Expression-bodied arrows infer their return type from the body.
    let arrow = "const inc = (x: number) => x + 1;\nconst r = inc(2);\n";
    assert_eq!(type_on(arrow, "x +").display, "number");
    assert_eq!(type_on(arrow, "inc(2)").display, "number");
    // A nested function declaration inside a body is callable.
    let nested = "function outer() { function inner() { return 1; } return inner(); }\n";
    assert_eq!(type_on(nested, "return inner()").display, "number");
    assert_eq!(type_on(nested, "function inner").display, "() => number");
}

#[test]
fn shadowing_resolves_the_innermost_binding() {
    let source = "let x = 1;\nfunction f() { let x = 'a'; return x; }\n";
    assert_eq!(type_on(source, "return x").display, "string");
    // Blocks shadow too; a const block binding keeps the literal.
    let block = "let x = 1;\nfunction f() { { const x = 'a'; return x; } }\n";
    assert_eq!(type_on(block, "return x").display, "'a'");
}

#[test]
fn assertions_carry_the_asserted_type() {
    assert_eq!(type_on("const n = 1 as number;", "1 as").display, "number");
    // `as const` keeps the literal.
    assert_eq!(type_on("const c = 'x' as const;", "'x' as").display, "'x'");
}

#[test]
fn optional_chains_add_undefined() {
    let source = "const p = { x: 1 };\nconst v = p?.x;\n";
    assert_eq!(type_on(source, "p?.x").display, "undefined | number");
}

#[test]
fn type_annotations_lower_to_their_tys() {
    let source = "type P = { x: number; run(): void };\nconst p: P = make();\n";
    assert_eq!(type_on(source, "const p").display, "P");
}

#[test]
fn inline_type_literal_annotations_resolve_duplicate_members_first_wins() {
    // A `TypeRef::Object` is a *type literal*: DevEco's TypeScript resolves a
    // duplicated member name there to the first declaration (`type T = { a:
    // number; a: string }` types `t.a` as `number`), unlike an expression
    // object literal, which is last-wins. Both contexts share one canonical
    // `ObjectLiteral` shape.
    let source = "function f(x: { a: number; a: string }) { const y = x; return y; }\n";
    assert_eq!(type_on_nth(source, "x", 1).display, "{ a: number }");

    // The same annotation nested inside another type literal.
    let source = "function g(x: { a: { b: number; b: string } }) { const y = x; return y; }\n";
    assert_eq!(type_on_nth(source, "x", 1).display, "{ a: { b: number } }");

    // An expression object literal keeps the *last* duplicate, so the two
    // contexts stay split through the inference façade.
    let source = "const o = { a: 1, a: 'x' };\nconst y = o;\n";
    assert_eq!(type_on(source, "{ a: 1, a: 'x' }").display, "{ a: string }");
}

// ----------------------------------------------------------------- lowering

#[test]
fn bodies_are_keyed_by_item_tree_owner_ids() {
    let source = "function f() { return 1; }\nconst g = 2;\n";
    let parsed = parse(source);
    let map = BodyMap::lower(&parsed);
    let tree = ItemTree::lower(&parsed);
    assert_eq!(map.defs().len(), 2, "a function body and a declarator body");
    assert_eq!(
        map.defs()[0].owner.declaration(),
        Some(tree.find_by_name("f").expect("f entry").id)
    );
    assert_eq!(
        map.defs()[1].owner.declaration(),
        Some(tree.find_by_name("g").expect("g entry").id)
    );
    // Function params land in the arena.
    let parsed = parse("function f(a: number, b) { return a; }");
    let map = BodyMap::lower(&parsed);
    assert_eq!(map.defs()[0].body.params.len(), 2);
    match &map.defs()[0].body.patterns[0] {
        Pat::Bind { name, .. } => assert_eq!(name.as_deref(), Some("a")),
        other => panic!("expected a bind pattern, got {other:?}"),
    }
}

#[test]
fn function_type_annotations_record_optional_and_rest_markers() {
    // The same `?`/`...` markers, on the *type* side: a function type
    // annotation's parameter list must reach the type core with its shape, or
    // a call through the annotated value misreads the rest parameter as one
    // required array parameter (fabricated 2554).
    let parsed = parse("const f: (a: number, b?: string, ...xs: boolean[]) => void = () => {};\n");
    let map = BodyMap::lower(&parsed);
    let (optional, rest): (Vec<bool>, Vec<bool>) = map.defs()[0]
        .body
        .type_refs
        .iter()
        .find_map(|type_ref| match type_ref {
            arkts_lsp::analysis::body::TypeRef::Function { params, .. } => Some((
                params.iter().map(|param| param.optional).collect(),
                params.iter().map(|param| param.rest).collect(),
            )),
            _ => None,
        })
        .expect("the annotation's function type is lowered");
    assert_eq!(optional, vec![false, true, false], "(?) per parameter");
    assert_eq!(rest, vec![false, false, true], "(...) per parameter");

    // A method signature inside an object type: only the annotations between
    // the parens are parameters — the return annotation is not one.
    let parsed = parse("const o: { m(a: number, ...xs: string[]): void } = { m(a: number) {} };\n");
    let map = BodyMap::lower(&parsed);
    let rest: Vec<bool> = map.defs()[0]
        .body
        .type_refs
        .iter()
        .find_map(|type_ref| match type_ref {
            arkts_lsp::analysis::body::TypeRef::Function { params, .. } => {
                Some(params.iter().map(|param| param.rest).collect())
            }
            _ => None,
        })
        .expect("the method signature's function type is lowered");
    assert_eq!(rest, vec![false, true], "(...) per method parameter");
}

#[test]
fn declared_parameter_shape_is_recorded_per_parameter() {
    // The lowering records `?`, a default initializer and `...` on each
    // parameter (gap plan P4.5-lite): the type core reads them instead of
    // re-deriving them from tokens, so every accepted spelling must land.
    let parsed = parse(
        "function f(a: number, b?: number, c: number = 0, ...rest: string[]) { return a; }\n",
    );
    let map = BodyMap::lower(&parsed);
    let params: Vec<(bool, bool, bool)> = map.defs()[0]
        .body
        .params
        .iter()
        .map(|param| (param.optional, param.default, param.rest))
        .collect();
    assert_eq!(
        params,
        vec![
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ],
        "(?, default, rest) per parameter"
    );

    // An arrow's parameter list, and a default whose value is itself a
    // parenthesized expression, keep the same shape.
    let parsed = parse("const g = (a: number, b = (1 + 2), c?: string): number => a;\n");
    let map = BodyMap::lower(&parsed);
    let callable = map.defs()[0]
        .body
        .exprs
        .iter()
        .find_map(|expr| match expr {
            Expr::Arrow(callable) => Some(callable),
            _ => None,
        })
        .expect("arrow lowered");
    let params: Vec<(bool, bool, bool)> = callable
        .params
        .iter()
        .map(|param| (param.optional, param.default, param.rest))
        .collect();
    assert_eq!(
        params,
        vec![
            (false, false, false),
            (false, true, false),
            (true, false, false)
        ]
    );

    // An object-literal method is a structured `FunctionDeclaration` member
    // node, so its parameters come through the same callable walk as a
    // declaration's; the markers are recorded with the annotations (issue
    let parsed = parse("const o = { m(a: number, b?: number, c = 0, ...rest: string[]) {} };\n");
    let map = BodyMap::lower(&parsed);
    let callable = map.defs()[0]
        .body
        .exprs
        .iter()
        .find_map(|expr| match expr {
            Expr::Function(callable) => Some(callable),
            _ => None,
        })
        .expect("method lowered");
    let params: Vec<(bool, bool, bool)> = callable
        .params
        .iter()
        .map(|param| (param.optional, param.default, param.rest))
        .collect();
    assert_eq!(
        params,
        vec![
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ]
    );
}

/// a `for` head's own `;` separators decide which slot each operand
/// belongs to. Consuming the operands positionally shifted every later operand
/// left as soon as a slot was empty, so `for (; v > 0; )` recorded the
/// condition as the *initializer* and left `cond` empty — which reads as the
/// infinite `for (;;)` and suppressed the reference's TS 2366 for such a loop.
#[test]
fn a_for_head_slot_is_decided_by_its_own_separators() {
    let cases: &[(&str, bool, bool, bool)] = &[
        ("for (;;) { }", false, false, false),
        ("for (; v > 0; ) { }", false, true, false),
        ("for (i = 0; v > 0; i++) { }", true, true, true),
        ("for (i = 0; ; i++) { }", true, false, true),
        ("for (; ; i++) { }", false, false, true),
        ("for (let i = 0; v > 0; i++) { }", true, true, true),
    ];
    for (source, init, cond, update) in cases {
        let parsed = parse(&format!("{source}\n"));
        let map = BodyMap::lower(&parsed);
        let module = map.module_def().expect("the module body");
        let root = module.body.root_expr.expect("a root expression");
        let Expr::Block(statements) = &module.body.exprs[root.index()] else {
            panic!("the module body is a statement list");
        };
        let found = statements
            .iter()
            .find_map(|id| match &module.body.exprs[id.index()] {
                Expr::For {
                    init, cond, update, ..
                } => Some((init.is_some(), cond.is_some(), update.is_some())),
                _ => None,
            });
        assert_eq!(
            found,
            Some((*init, *cond, *update)),
            "{source}: (init, cond, update) slots"
        );
    }
}

#[test]
fn the_module_body_holds_only_the_statements_no_def_owns() {
    let source = "function f(x: number) {}\nlet bad: number = 'a';\nf('x');\nif (true) { const inner: number = 'b'; }\n";
    let parsed = parse(source);
    let map = BodyMap::lower(&parsed);
    let tree = ItemTree::lower(&parsed);
    assert_eq!(
        map.defs().len(),
        2,
        "the function and the top-level declarator keep their defs"
    );
    assert_eq!(
        map.defs()[1].owner.declaration(),
        Some(tree.find_by_name("bad").expect("bad entry").id)
    );
    let module = map.module_def().expect("the module body");
    let root = module.body.root_expr.expect("a root expression");
    let Expr::Block(statements) = &module.body.exprs[root.index()] else {
        panic!("the module body is a statement list");
    };
    // The function and the top-level declarator lower through their own defs,
    // so only the call statement and the `if` reach the module body.
    assert_eq!(statements.len(), 2, "the call and the if: {statements:?}");
    let lowered: Vec<&Expr> = statements
        .iter()
        .map(|id| &module.body.exprs[id.index()])
        .collect();
    assert!(matches!(lowered[0], Expr::Call { .. }), "{lowered:?}");
    assert!(matches!(lowered[1], Expr::If { .. }), "{lowered:?}");
    // A declaration *inside* a module-level statement is an ordinary
    // statement of the module body, while the top-level declarator is never
    // duplicated into it.
    let declares: Vec<&str> = module
        .body
        .exprs
        .iter()
        .filter_map(|expr| match expr {
            Expr::Decl { declarators, .. } => Some(declarators.as_slice()),
            _ => None,
        })
        .flatten()
        .filter_map(
            |declarator| match &module.body.patterns[declarator.pattern.index()] {
                Pat::Bind { name, .. } => name.as_deref(),
                _ => None,
            },
        )
        .collect();
    assert_eq!(
        declares,
        ["inner"],
        "only the nested declaration lowers here"
    );
}

#[test]
fn the_module_body_has_a_slot_outside_the_def_table() {
    let source = "function f() { return 1; }\nconst g = 2;\nf();\n";
    let parsed = parse(source);
    let map = BodyMap::lower(&parsed);
    // The ItemTree-owned def table is untouched: the module body is not a
    // declaration, so nothing that reads `defs` (the offset index, the
    // outline, the protocol layer) can see it.
    assert_eq!(map.defs().len(), 2, "a function body and a declarator body");
    // It still has a slot of its own, keyed by the synthetic module owner and
    // reachable through the extended index (`defs` first, module body last).
    let module = map.module_def().expect("the module body");
    assert_eq!(module.owner, BodyOwner::Module);
    assert_eq!(map.def_count(), map.defs().len() + 1);
    assert_eq!(map.def_at(0), map.defs().first());
    assert_eq!(map.def_at(map.defs().len()), Some(module));
    assert_eq!(map.def_at(map.def_count()), None, "past the extended index");
    assert_eq!(map.def_at(usize::MAX), None, "the sentinel is not an index");
    // The module body is a statement list, like a function body without
    // parameters.
    let root = module.body.root_expr.expect("a root expression");
    assert!(
        matches!(module.body.exprs[root.index()], Expr::Block(_)),
        "the module body lowers to a block"
    );
    assert!(
        module.body.params.is_empty(),
        "the module has no parameters"
    );
    // The façade's offset index keeps to the declared defs, so a module-level
    // expression answers no type — the hover contract is unchanged by the
    // new slot.
    let offset = source.find("f();").expect("needle") as u32;
    assert!(expr_type_at(source, TextPosition::new(offset)).is_none());
}

#[test]
fn expr_source_ranges_reconstruct_the_source() {
    let source = "function f() { return 1 + 2; }";
    let parsed = parse(source);
    let map = BodyMap::lower(&parsed);
    let def = &map.defs()[0];
    let binary = arkts_lsp::analysis::body::ExprId::from_index(
        def.body
            .exprs
            .iter()
            .enumerate()
            .find(|(_, expr)| matches!(expr, arkts_lsp::analysis::body::Expr::Binary { .. }))
            .map(|(id, _)| id)
            .expect("binary expression"),
    );
    let range = def.source_map.expr_range(binary).expect("range");
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    assert_eq!(&source[start..end], "1 + 2");
}

// -------------------------------------------------- failure and recovery

#[test]
fn unknown_identifiers_recover_to_error_without_panicking() {
    assert_eq!(type_on("const v = missing;", "missing").display, "error");
    assert_eq!(
        type_on("const v = missing;", "v = missing").display,
        "error"
    );
    // Operators propagate the recovery type instead of fabricating one.
    assert_eq!(
        type_on("const w = missing + 1;", "missing +").display,
        "error"
    );
    // Member access on an unknown receiver stays an error, not a panic.
    assert_eq!(type_on("const w = ghost.x;", "ghost.x").display, "error");
}

#[test]
fn self_referential_initializers_bounded_not_hanging() {
    // Direct self-reference: the cycle guard answers without hanging.
    assert_eq!(type_on("const a = a;", "a = a").display, "unknown");
    // A mutual cycle resolves the same way.
    let cycle = "const a = b;\nconst b = a;\n";
    assert_eq!(type_on(cycle, "const a = b").display, "unknown");
    // Recursive functions terminate: the return summary answers unknown.
    let recursive = "function f() { return f(); }\n";
    assert_eq!(type_on(recursive, "return f()").display, "unknown");
}

#[test]
fn missing_expressions_stay_total() {
    // No initializer at all: the binding still gets a type (unknown), and
    // the query on the name answers without a panic.
    assert_eq!(type_on("let x;", "let x").display, "unknown");
    // Empty bodies infer void; calling them yields void.
    let empty = "function e() {}\nconst c = e();\n";
    assert_eq!(type_on_nth(empty, "e()", 1).display, "void");
}

// ------------------------------------------------------------- IDE façade

#[test]
fn facade_reports_ranges_and_ty_ids() {
    let source = "function f() { return 1 + 2; }";
    let at = type_on(source, "1 +");
    let start = u32::from(at.range.start()) as usize;
    let end = u32::from(at.range.end()) as usize;
    assert_eq!(&source[start..end], "1 + 2");
    assert_eq!(at.display, "number");
    // The queried id is a POD handle within one query: identical types in
    // one query share it (checked indirectly through the display contract).
    let inner = type_on(source, "return");
    assert_eq!(inner.display, "number");
}

#[test]
fn facade_answers_none_outside_def_bodies() {
    let source = "function f() { return 1; }";
    // The `function` keyword itself belongs to no expression.
    assert!(expr_type_at(source, TextPosition::new(1)).is_none());
    // Past the end of the file too.
    assert!(expr_type_at(source, TextPosition::new(source.len() as u32)).is_none());
}

#[test]
fn facade_reads_files_from_a_snapshot() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let source = "function add(a: number): number { return a + 1; }\nconst s = add(1);\n";
    std::fs::write(root.join("main.ets"), source).expect("write fixture");
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.clone(),
        workspace_uri: path_to_uri(&root),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "unit-infer".to_string(),
    });
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    let path = root.join("main.ets");
    let uri = path_to_uri(&path);
    host.open(arkts_lsp::text::Document::from_path(
        uri.clone(),
        &path,
        1,
        source,
    ));
    let snapshot = host.snapshot();
    let file = snapshot.file_id(&uri).expect("opened file");
    let offset = source.find("add(1)").expect("needle") as u32 + "add(1)".len() as u32 - 1;
    let at =
        arkts_lsp::analysis::infer::expr_type_in_file(&snapshot, file, TextPosition::new(offset))
            .expect("type in file");
    assert_eq!(at.display, "number");
    // A different file with nothing to query answers None (the `function`
    // keyword belongs to no expression).
    let other = "function empty() {}";
    let other_path = root.join("other.ets");
    std::fs::write(&other_path, other).expect("write second fixture");
    let other_uri = path_to_uri(&other_path);
    host.open(arkts_lsp::text::Document::from_path(
        other_uri.clone(),
        &other_path,
        1,
        other,
    ));
    let snapshot = host.snapshot();
    let other_file = snapshot.file_id(&other_uri).expect("second file");
    assert!(
        arkts_lsp::analysis::infer::expr_type_in_file(&snapshot, other_file, TextPosition::new(0))
            .is_none()
    );
}

// ---------------------------------------------------------------------------
// Generic declaration return inference
// ---------------------------------------------------------------------------
//
// `wrap(count)` infers `Envelope<number>` and `envelope.label` infers a union
// of `undefined` and `string`. The declaration's generic member `payload`
// still answers the unsubstituted `T` in HAPX; that is a recorded limitation,
// so this test pins the two answers that are available instead of asserting
// the gap as desired behavior. HAPX canonicalizes the optional union as
// `undefined | string`; the assertion below spells that order explicitly.
//
// Coverage: `a_generic_declaration_return_is_inferred_for_a_written_argument`.

#[test]
fn a_generic_declaration_return_is_inferred_for_a_written_argument() {
    let source = "\
interface Envelope<T> {
  readonly payload: T;
  label?: string;
}
declare function wrap<T>(value: T): Envelope<T>;
const count: number = 7;
const envelope = wrap(count);
const label = envelope.label;
";
    assert_eq!(
        type_on(source, "const envelope").display,
        "Envelope<number>"
    );
    assert_eq!(type_on(source, "wrap(count)").display, "Envelope<number>");
    assert_eq!(type_on(source, "const label").display, "undefined | string");
}
