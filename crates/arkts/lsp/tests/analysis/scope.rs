//! Unit tests for the P3 nested-scope binder (gap plan §7.5): function
//! bodies and block statements bind as [`Scope`]s under the module scope,
//! with same-scope `let`/`const` duplicate detection and legal cross-scope
//! shadowing.
//!
//! Every case drives the real pipeline: [`arkts_lsp::syntax::parse`] followed
//! by [`arkts_lsp::analysis::scope::bind_parsed`], asserting concrete
//! scope-tree structure (names, kinds, order, nesting) and diagnostic
//! message/range anchoring.

use arkts_lsp::analysis::diagnostics::{DiagnosticCode, Severity};
use arkts_lsp::analysis::scope::{
    ScopeKind, bind_parsed, find_symbol, lookup_symbol, scope_at, scope_chain,
};
use arkts_lsp::analysis::symbol::{Namespace, SymbolKind};
use arkts_lsp::syntax::parse;
use arkts_lsp::text::{TextPosition, TextRange};

/// Shorthand: parse a source and bind it into the module scope.
fn bind(source: &str) -> arkts_lsp::analysis::scope::Scope {
    bind_parsed(&parse(source))
}

/// Assert a `duplicate binding identifier` diagnostic is anchored exactly on
/// `[start, end)` and that the source slice there is `name` (guards offset
/// arithmetic against silent drift).
fn assert_anchored_on(source: &str, range: TextRange, name: &str, start: u32, end: u32) {
    assert_eq!(
        &source[start as usize..end as usize],
        name,
        "range must point at {name:?}"
    );
    assert_eq!(range, TextRange::new(start.into(), end.into()));
}

#[test]
fn function_body_declarations_bind_in_source_order() {
    let source = concat!(
        "function f() {\n", // 0..15
        "  const a = 1;\n", // name `a` at 23..24
        "  let b = 2;\n",
        "  var c = 3;\n",
        "  function inner() { return a; }\n",
        "  return a + b;\n",
        "}\n",
    );
    let scope = bind(source);

    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    assert_eq!(scope.symbols.len(), 1);
    assert_eq!(scope.symbols[0].name, "f");
    assert_eq!(scope.symbols[0].kind, SymbolKind::Function);
    // The outline stays stable: the function symbol carries no body children;
    // body declarations live in the scope tree.
    assert!(scope.symbols[0].children.is_empty());

    let body = scope
        .child_scopes
        .first()
        .expect("function body becomes a child scope");
    assert_eq!(body.kind, ScopeKind::FunctionBody);
    assert_eq!(body.symbols.len(), 4);
    let bound: Vec<(&str, SymbolKind)> = body
        .symbols
        .iter()
        .map(|symbol| (symbol.name.as_str(), symbol.kind))
        .collect();
    assert_eq!(
        bound,
        [
            ("a", SymbolKind::Const),
            ("b", SymbolKind::Let),
            ("c", SymbolKind::Var),
            ("inner", SymbolKind::Function),
        ]
    );
    assert_anchored_on(source, body.symbols[0].name_range, "a", 23, 24);

    // The nested function opens its own body scope with no bound symbols
    // (`return a;` is an anonymous statement).
    let inner = body
        .child_scopes
        .iter()
        .find(|scope| scope.kind == ScopeKind::FunctionBody)
        .expect("nested function body scope");
    assert!(inner.symbols.is_empty());
    assert!(inner.errors.is_empty());
}

#[test]
fn nested_blocks_bind_as_sub_scopes() {
    let source = concat!(
        "function g() {\n",     // 0..15
        "  let outer = 1;\n",   // name `outer` at 21..26
        "  {\n",                // block range covers `{`
        "    let inner = 2;\n", // name `inner` inside the block
        "  }\n",
        "  return outer;\n",
        "}\n",
    );
    let scope = bind(source);

    let body = &scope.child_scopes[0];
    assert_eq!(body.kind, ScopeKind::FunctionBody);
    assert_eq!(body.symbols.len(), 1);
    assert_eq!(body.symbols[0].name, "outer");

    let block = &body.child_scopes[0];
    assert_eq!(block.kind, ScopeKind::Block);
    assert_eq!(block.symbols.len(), 1);
    assert_eq!(block.symbols[0].name, "inner");
    assert_eq!(block.symbols[0].kind, SymbolKind::Let);
    assert!(scope.errors.is_empty());

    // The block scope range covers the braces: starts at `{`, ends after `}`.
    assert_eq!(&source[u32::from(block.range.start()) as usize..][..1], "{");
    let block_end = u32::from(block.range.end()) as usize;
    assert_eq!(&source[block_end - 1..block_end], "}");
}

#[test]
fn same_block_let_const_duplicate_is_diagnosed_on_later_name_range() {
    let source = concat!(
        "function f() {\n", // 0..15
        "  const a = 1;\n", // first `a` at 23..24
        "  let a = 2;\n",   // later `a` at 36..37
        "}\n",
    );
    let scope = bind(source);

    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    let error = &scope.errors[0];
    assert_eq!(error.code, DiagnosticCode::DeclarationDuplicateName);
    assert_eq!(error.severity, Severity::Error);
    assert_eq!(error.message, "duplicate binding identifier 'a'");
    assert_anchored_on(source, error.range, "a", 36, 37);

    // Both declarations stay in the tree (document symbols are lossless)…
    let body = &scope.child_scopes[0];
    assert_eq!(body.symbols.len(), 2);
    // …and the diagnostic is also carried on the enclosing body scope itself.
    assert_eq!(body.errors.len(), 1);
    assert_eq!(body.errors[0].message, "duplicate binding identifier 'a'");

    // The parser-level check does not fire here (separate statement lists),
    // so the pipeline reports this binder diagnostic exactly once.
    let parsed = parse(source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
}

#[test]
fn const_const_redeclaration_in_one_block_is_diagnosed() {
    let source = "function f() { const a = 1; const a = 2; return a; }";
    let scope = bind(source);

    assert_eq!(scope.errors.len(), 1);
    let error = &scope.errors[0];
    assert_eq!(error.message, "duplicate binding identifier 'a'");
    // The later `a` sits at offset 34 (`function f() { const a = 1; `).
    assert_anchored_on(source, error.range, "a", 34, 35);
}

#[test]
fn var_interactions_follow_typescript_rules() {
    // var/var redeclaration and var/parameter merging are legal (TS merges
    // them); a `var` sharing a scope with a `let`/`const` is TS 2451
    // "Cannot redeclare block-scoped variable" anchored on the later name.
    let source = concat!(
        "function f() {\n", // `v` rows 2-3, `w` rows 4-5
        "  var v = 1;\n",
        "  var v = 2;\n", // legal merge: no diagnostic
        "  var w = 3;\n",
        "  let w = 4;\n", // later `w`: 2451
        "}\n",
        "function g(p: number) {\n", // var/parameter merge is legal
        "  var p = 1;\n",
        "  return p;\n",
        "}\n",
    );
    let scope = bind(source);

    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    let error = &scope.errors[0];
    assert_eq!(error.code, DiagnosticCode::DeclarationDuplicateName);
    assert_eq!(error.severity, Severity::Error);
    assert_eq!(error.message, "Cannot redeclare block-scoped variable 'w'.");
    let later_w = source.rfind('w').expect("later w") as u32;
    assert_anchored_on(source, error.range, "w", later_w, later_w + 1);

    // All declarations stay in the tree (document symbols are lossless).
    let body = &scope.child_scopes[0];
    assert_eq!(body.symbols.len(), 4);
}

#[test]
fn var_before_let_is_also_a_2451_on_the_later_name() {
    let source = "function f() {\n  let w = 1;\n  var w = 2;\n}\n";
    let scope = bind(source);

    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    let error = &scope.errors[0];
    assert_eq!(error.message, "Cannot redeclare block-scoped variable 'w'.");
    // The later `w` is the `var` at the end of `  let w = 1;  var ` + `w`.
    let start = source.rfind('w').unwrap() as u32;
    assert_anchored_on(source, error.range, "w", start, start + 1);
}

#[test]
fn cross_scope_shadowing_is_legal_and_silent() {
    // Module `x` vs function-body `x` vs block `x`: shadowing, not duplicates.
    let source = concat!(
        "let x = 1;\n", // module scope
        "{\n",          // module-level block: shadow
        "  let x = 2;\n",
        "}\n",
        "function h() {\n", // function body: shadow
        "  let x = 3;\n",
        "  {\n", // nested block: shadow again
        "    let x = 4;\n",
        "  }\n",
        "  return x;\n",
        "}\n",
    );
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);

    // Module scope: `x` plus `h` (the bare block itself has no name).
    assert_eq!(scope.symbols.len(), 2);
    assert_eq!(scope.symbols[0].name, "x");
    assert_eq!(scope.symbols[1].kind, SymbolKind::Function);

    // Two module-level statement scopes: the bare block, then h's body.
    assert_eq!(scope.child_scopes.len(), 2);
    let block = &scope.child_scopes[0];
    assert_eq!(block.kind, ScopeKind::Block);
    assert_eq!(block.symbols.len(), 1);
    assert_eq!(block.symbols[0].name, "x");
    assert_eq!(block.errors, Vec::new());

    let body = &scope.child_scopes[1];
    assert_eq!(body.kind, ScopeKind::FunctionBody);
    assert_eq!(body.symbols[0].name, "x");
    let inner = &body.child_scopes[0];
    assert_eq!(inner.kind, ScopeKind::Block);
    assert_eq!(inner.symbols[0].name, "x");
    assert!(inner.errors.is_empty());
}

#[test]
fn class_members_keep_their_outline_shape_and_method_bodies_open_scopes() {
    let source = concat!(
        "class C {\n",
        "  count: number = 0;\n",
        "  bump(): void { this.count += 1; }\n",
        "}\n",
    );
    let scope = bind(source);

    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    // Class bodies are type-member scopes: the symbol children are unchanged…
    assert_eq!(scope.symbols.len(), 1);
    let class_symbol = &scope.symbols[0];
    assert_eq!(class_symbol.kind, SymbolKind::Class);
    assert_eq!(
        class_symbol
            .children
            .iter()
            .map(|child| (child.name.as_str(), child.kind))
            .collect::<Vec<_>>(),
        [("count", SymbolKind::Field), ("bump", SymbolKind::Function),]
    );
    // …and the class body itself opens no lexical scope. The method *body*
    // does (N1 follow-up): `bump` hangs a function-body scope off the module
    // scope, covering its signature through its body so the parameters'
    // declaration tokens resolve, and its owner link keys on the body span.
    assert_eq!(scope.child_scopes.len(), 1);
    let body = &scope.child_scopes[0];
    assert_eq!(body.kind, ScopeKind::FunctionBody);
    assert_eq!(body.range, TextRange::new(37u32.into(), 66u32.into()));
    assert_eq!(
        body.body_range,
        Some(TextRange::new(46u32.into(), 66u32.into()))
    );
    assert!(body.symbols.is_empty(), "{:?}", body.symbols);
    assert!(body.child_scopes.is_empty());
    // The method body's own lookups reach its members: `this.count` stays a
    // member access, and the member name is not a lexical binding of the body.
    assert!(
        lookup_symbol(&scope, TextPosition::new(56), "count", Namespace::Value).is_none(),
        "a member name is not lexically bound in the method body"
    );
}

#[test]
fn namespace_members_keep_their_outline_shape() {
    let source = concat!(
        "namespace N {\n",
        "  export function helper(): void {}\n",
        "  const limit = 3;\n",
        "}\n",
    );
    let scope = bind(source);

    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    assert_eq!(scope.symbols.len(), 1);
    let namespace = &scope.symbols[0];
    assert_eq!(namespace.kind, SymbolKind::Namespace);
    assert_eq!(
        namespace
            .children
            .iter()
            .map(|child| child.name.as_str())
            .collect::<Vec<_>>(),
        ["helper", "limit"]
    );
    // Namespace bodies are not statement scopes yet (deferral documented in
    // the binder docs), so the module scope gains no child scopes.
    assert!(scope.child_scopes.is_empty());
}

#[test]
fn for_head_declarations_bind_in_a_for_scope() {
    // C-style for heads (gap plan §7 item 3): `i` binds in a For scope that
    // wraps the loop body, so two loops in one function can both declare
    // `i`, and the body may legally shadow the head.
    let source = concat!(
        "function f() {\n",                  // 0..15
        "  for (let i = 0; i < 3; i++) {\n", // head `i` at 25..26
        "    use(i);\n",                     // lookup position inside the body
        "  }\n",
        "  for (let i of items) {\n", // second head: own scope, no conflict
        "    use(i);\n",
        "  }\n",
        "  for (let j = 0; j < 1; j++) {\n", // body shadows the head legally
        "    let j = 2;\n",
        "    use(j);\n",
        "  }\n",
        "  return 1;\n",
        "}\n",
    );
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);

    let body = &scope.child_scopes[0];
    assert_eq!(body.kind, ScopeKind::FunctionBody);
    // The loops contribute no symbols to the enclosing body…
    assert!(body.symbols.is_empty());
    // …but each opens a For scope holding its head declaration.
    assert_eq!(body.child_scopes.len(), 3);
    for head in &body.child_scopes {
        assert_eq!(head.kind, ScopeKind::For);
        assert_eq!(head.symbols.len(), 1);
        assert_eq!(head.symbols[0].kind, SymbolKind::Let);
    }
    assert_eq!(body.child_scopes[0].symbols[0].name, "i");
    assert_eq!(body.child_scopes[1].symbols[0].name, "i");
    assert_eq!(body.child_scopes[2].symbols[0].name, "j");
    // Loop-body blocks nest inside their head scope.
    let first_loop = &body.child_scopes[0];
    assert_eq!(first_loop.child_scopes.len(), 1);
    assert_eq!(first_loop.child_scopes[0].kind, ScopeKind::Block);

    // The head binding resolves from inside the loop body (innermost-first
    // lookup passes through the block into the For scope).
    let use_arg = source.find("use(i)").expect("first use") as u32;
    let found = lookup_symbol(&scope, TextPosition::new(use_arg), "i", Namespace::Value)
        .expect("head binding resolves inside the loop");
    assert_eq!(found.kind, SymbolKind::Let);
    let head_i = source.find("let i = 0").expect("head decl") as u32 + 4;
    assert_anchored_on(source, found.name_range, "i", head_i, head_i + 1);
}

#[test]
fn for_of_and_for_in_lhs_bindings_bind_in_the_loop_scope() {
    let source = concat!(
        "for (const item of items) { use(item); }\n",
        "for (const key in map) { use(key); }\n",
        "for (let value = 0; value < 1; value++) {}\n",
    );
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);

    let heads: Vec<(SymbolKind, &str)> = scope
        .child_scopes
        .iter()
        .map(|head| (head.symbols[0].kind, head.symbols[0].name.as_str()))
        .collect();
    assert_eq!(
        heads,
        [
            (SymbolKind::Const, "item"),
            (SymbolKind::Const, "key"),
            (SymbolKind::Let, "value"),
        ]
    );

    // Assignment-target heads (`for (x of items)`) bind nothing: the loop
    // still opens its (empty) For scope around the body.
    let source = "for (entry of entries) { use(entry); }\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    assert_eq!(scope.child_scopes.len(), 1);
    assert_eq!(scope.child_scopes[0].kind, ScopeKind::For);
    assert!(scope.child_scopes[0].symbols.is_empty());
}

#[test]
fn catch_parameter_binds_in_the_catch_scope() {
    let source = concat!(
        "function f() {\n",
        "  try {\n",
        "    work();\n",
        "  } catch (error) {\n",
        "    recover(error);\n",
        "  }\n",
        "  return 1;\n",
        "}\n",
    );
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);

    let body = &scope.child_scopes[0];
    // The try statement opens one control scope containing the try block,
    // the catch scope, and nothing else.
    let try_scope = &body.child_scopes[0];
    assert_eq!(try_scope.kind, ScopeKind::Block);
    assert!(try_scope.symbols.is_empty());
    assert_eq!(try_scope.child_scopes.len(), 2);
    let try_block = &try_scope.child_scopes[0];
    assert_eq!(try_block.kind, ScopeKind::Block);
    let catch = &try_scope.child_scopes[1];
    assert_eq!(catch.kind, ScopeKind::Catch);
    assert_eq!(catch.symbols.len(), 1);
    assert_eq!(catch.symbols[0].name, "error");
    assert_eq!(catch.symbols[0].kind, SymbolKind::Parameter);
    // The handler block nests inside the catch scope.
    assert_eq!(catch.child_scopes.len(), 1);
    assert_eq!(catch.child_scopes[0].kind, ScopeKind::Block);

    // The parameter resolves from inside the handler.
    let recover_arg = source.find("recover(error)").expect("handler call") + 8;
    let found = lookup_symbol(
        &scope,
        TextPosition::new(recover_arg as u32),
        "error",
        Namespace::Value,
    )
    .expect("catch parameter resolves inside the handler");
    assert_eq!(found.kind, SymbolKind::Parameter);
}

#[test]
fn control_flow_bodies_own_their_nested_scopes() {
    // Blocks under if/else/while and switch case bodies attach to their own
    // scopes, so same-named declarations in sibling bodies never conflict.
    let source = concat!(
        "function f() {\n",
        "  if (ready) { let a = 1; }\n",
        "  else { let a = 2; }\n",
        "  while (pending) { let a = 3; }\n",
        "  switch (kind) {\n",
        "    case 1:\n",
        "      let s = 1;\n",
        "      break;\n",
        "    case 2:\n",
        "      let s = 2;\n",
        "      break;\n",
        "  }\n",
        "  return 1;\n",
        "}\n",
    );
    let scope = bind(source);
    // The two case rows share the switch scope, so the second `s` is a
    // same-scope duplicate (TS 2451 behavior), while the branch blocks and
    // the while body are separate scopes and stay silent.
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "duplicate binding identifier 's'");
    let later_s = source.rfind("s = 2").expect("later s") as u32;
    assert_anchored_on(source, scope.errors[0].range, "s", later_s, later_s + 1);

    let body = &scope.child_scopes[0];
    // if, while, and switch each open their own control scope; the if/else
    // branches nest as block scopes inside the if scope.
    let kinds: Vec<ScopeKind> = body.child_scopes.iter().map(|child| child.kind).collect();
    assert_eq!(
        kinds,
        [ScopeKind::Block, ScopeKind::Block, ScopeKind::Block]
    );
    let if_scope = &body.child_scopes[0];
    assert_eq!(if_scope.child_scopes.len(), 2);
    let branch_names: Vec<&str> = if_scope
        .child_scopes
        .iter()
        .map(|branch| branch.symbols[0].name.as_str())
        .collect();
    assert_eq!(branch_names, ["a", "a"]);

    // Switch case bodies share the switch scope: both `s` rows are symbols
    // of one scope.
    let switch_scope = &body.child_scopes[2];
    assert_eq!(switch_scope.symbols.len(), 2);
    assert_eq!(switch_scope.symbols[0].name, "s");
    assert_eq!(switch_scope.symbols[1].name, "s");
}

#[test]
fn parameters_bind_into_the_function_body_scope() {
    let source = "function f(a, b: number, rest?: string[]) { return a + b; }\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);

    let body = &scope.child_scopes[0];
    assert_eq!(body.kind, ScopeKind::FunctionBody);
    let bound: Vec<(&str, SymbolKind)> = body
        .symbols
        .iter()
        .map(|symbol| (symbol.name.as_str(), symbol.kind))
        .collect();
    assert_eq!(
        bound,
        [
            ("a", SymbolKind::Parameter),
            ("b", SymbolKind::Parameter),
            ("rest", SymbolKind::Parameter),
        ]
    );
    // The `a` usage inside the body resolves to the parameter.
    let usage = source.rfind("a + b").expect("body usage") as u32;
    let found = lookup_symbol(&scope, TextPosition::new(usage), "a", Namespace::Value)
        .expect("parameter resolves inside its body");
    assert_eq!(found.kind, SymbolKind::Parameter);
    assert_anchored_on(source, found.name_range, "a", 11, 12);

    // A duplicate within one parameter list stays the parser's check; the
    // binder keeps both symbols.
    let source = "function g(a, a) { return a; }\n";
    let parsed = parse(source);
    assert!(
        parsed
            .errors
            .iter()
            .any(|error| error.message == "duplicate binding identifier 'a'"),
        "{:?}",
        parsed.errors
    );
    let scope = bind_parsed(&parsed);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    assert_eq!(scope.child_scopes[0].symbols.len(), 2);
}

#[test]
fn parameter_vs_body_let_conflict_is_ts_2451() {
    let source = "function f(x: number) {\n  let x = 1;\n  return x;\n}\n";
    let scope = bind(source);

    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    let error = &scope.errors[0];
    assert_eq!(error.code, DiagnosticCode::DeclarationDuplicateName);
    assert_eq!(error.message, "Cannot redeclare block-scoped variable 'x'.");
    // The `let x` is the later declaration (the parameter comes first).
    let body_x = source.find("let x").expect("body decl") as u32 + 4;
    assert_anchored_on(source, error.range, "x", body_x, body_x + 1);
    // Both stay in the tree: the parameter and the body declaration.
    let body = &scope.child_scopes[0];
    assert_eq!(body.symbols.len(), 2);
}

#[test]
fn signature_region_lookups_hide_body_symbols_but_keep_the_duplicate() {
    // The parameter and the body declaration still share one scope for
    // redeclaration reporting: `function f(a) { let a; }` stays TS 2451.
    let source = "function f(a) {\n  let a = 1;\n  return a;\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(
        scope.errors[0].message,
        "Cannot redeclare block-scoped variable 'a'."
    );
    let body = &scope.child_scopes[0];
    assert_eq!(body.kind, ScopeKind::FunctionBody);
    // The signature region offers the parameter only; the body position sees
    // both declarations.
    let parameter_position =
        TextPosition::new(source.find("(a)").expect("parameter list") as u32 + 1);
    let body_position = TextPosition::new(source.find("let a").expect("body decl") as u32);
    assert_eq!(
        body.symbols_at(parameter_position).count(),
        1,
        "a signature position sees the signature's bindings only"
    );
    assert_eq!(body.symbols_at(body_position).count(), 2);

    // The split is what keeps a default value on the enclosing binding.
    let source = "const x = 1;\nfunction f(y = x) {\n  let x = 2;\n  return y + x;\n}\n";
    let scope = bind(source);
    let default_use = TextPosition::new(source.find("y = x").expect("default") as u32 + 4);
    let found = lookup_symbol(&scope, default_use, "x", Namespace::Value)
        .expect("the default resolves the enclosing const");
    assert_anchored_on(source, found.name_range, "x", 6, 7);
    let body_use = TextPosition::new(source.rfind("y + x").expect("body read") as u32 + 4);
    let found = lookup_symbol(&scope, body_use, "x", Namespace::Value)
        .expect("the body read resolves the body declaration");
    let body_declaration = source.find("let x").expect("body decl") as u32 + 4;
    assert_anchored_on(
        source,
        found.name_range,
        "x",
        body_declaration,
        body_declaration + 1,
    );
}

#[test]
fn lookup_symbol_keeps_the_type_and_value_namespaces_apart() {
    let source = "function f<T>(x: T) {\n  let T = 1;\n  return x;\n}\n";
    let scope = bind(source);
    // The annotation's `T` is a type occurrence: only the type parameter
    // answers it.
    let annotation = TextPosition::new(source.find("x: T").expect("annotation") as u32 + 3);
    let found = lookup_symbol(&scope, annotation, "T", Namespace::Type)
        .expect("the annotation binds the type parameter");
    assert_eq!(found.kind, SymbolKind::TypeParameter);
    assert!(
        lookup_symbol(&scope, annotation, "T", Namespace::Value).is_none(),
        "a type parameter is not visible in the value space"
    );
    // The body declaration's own token binds the value local in either
    // namespace query: the caret sits on the declaration.
    let declaration = TextPosition::new(source.find("let T").expect("value decl") as u32 + 4);
    let found = lookup_symbol(&scope, declaration, "T", Namespace::Value)
        .expect("the body declaration binds the value local");
    assert_eq!(found.kind, SymbolKind::Let);
    let found = lookup_symbol(&scope, declaration, "T", Namespace::Type)
        .expect("the declaration token binds its own declaration");
    assert_eq!(found.kind, SymbolKind::Let);
}

#[test]
fn var_declarations_hoist_into_the_enclosing_function_scope() {
    // The block keeps its declaration token, and the function body gains the
    // hoisted copy that the outer read resolves.
    let source = "function f() {\n  { var v = 1; }\n  return v;\n}\n";
    let scope = bind(source);
    let body = &scope.child_scopes[0];
    assert_eq!(body.kind, ScopeKind::FunctionBody);
    let hoisted: Vec<&arkts_lsp::analysis::symbol::Symbol> = body
        .symbols
        .iter()
        .filter(|symbol| symbol.name == "v")
        .collect();
    assert_eq!(hoisted.len(), 1, "{:?}", body.symbols);
    assert_eq!(hoisted[0].kind, SymbolKind::Var);
    let declaration = source.find("var v").expect("block declaration") as u32 + 4;
    assert_anchored_on(
        source,
        hoisted[0].name_range,
        "v",
        declaration,
        declaration + 1,
    );
    let outer_read = TextPosition::new(source.rfind("v;").expect("outer read") as u32);
    let found = lookup_symbol(&scope, outer_read, "v", Namespace::Value)
        .expect("the outer read resolves the hoisted var");
    assert_eq!(found.kind, SymbolKind::Var);
    assert_anchored_on(source, found.name_range, "v", declaration, declaration + 1);

    // A nested function's `var` belongs to that function and is not hoisted
    // into the outer body.
    let source =
        "function outer() {\n  function inner() { var w = 1; return w; }\n  return 1;\n}\n";
    let scope = bind(source);
    let outer_body = &scope.child_scopes[0];
    assert!(
        outer_body.symbols.iter().all(|symbol| symbol.name != "w"),
        "a nested function's var stays in that function"
    );
    let inner_body = outer_body
        .child_scopes
        .iter()
        .find(|scope| scope.kind == ScopeKind::FunctionBody)
        .expect("inner body scope");
    assert_eq!(
        inner_body
            .symbols
            .iter()
            .filter(|symbol| symbol.name == "w")
            .count(),
        1
    );

    // `let`/`const` are block-scoped and never hoist.
    let source = "function f() {\n  { let v = 1; }\n  return v;\n}\n";
    let scope = bind(source);
    let outer_read = TextPosition::new(source.rfind("v;").expect("outer read") as u32);
    assert!(
        lookup_symbol(&scope, outer_read, "v", Namespace::Value).is_none(),
        "a block-scoped let does not escape its block"
    );

    // A module-level block's `var` is the module scope's binding.
    let source = "{ var v = 1; }\nlet w = v;\n";
    let scope = bind(source);
    assert!(
        scope
            .symbols
            .iter()
            .any(|symbol| symbol.name == "v" && symbol.kind == SymbolKind::Var),
        "{:?}",
        scope.symbols
    );
    let module_read = TextPosition::new(source.rfind("v;").expect("module read") as u32);
    let found = lookup_symbol(&scope, module_read, "v", Namespace::Value)
        .expect("the module read resolves the hoisted var");
    assert_eq!(found.kind, SymbolKind::Var);
}

#[test]
fn anonymous_and_unresolved_statements_produce_no_symbols_or_errors() {
    let source = concat!(
        "function f() {\n",
        "  someCall();\n",
        "  return 1;\n",
        "}\n",
        ";\n",
        "{}\n",
    );
    let scope = bind(source);

    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    // Only `f` is a symbol; the empty statements and the trailing empty block
    // contribute nothing.
    assert_eq!(scope.symbols.len(), 1);
    assert_eq!(scope.symbols[0].name, "f");

    let body = &scope.child_scopes[0];
    assert!(body.symbols.is_empty());
    assert!(body.errors.is_empty());
    assert!(body.child_scopes.is_empty());
}

#[test]
fn scope_at_finds_deepest_scope_for_a_position() {
    let source = concat!(
        "function f() {\n",
        "  let outer = 1;\n",
        "  {\n",
        "    let inner = 2;\n",
        "  }\n",
        "  return outer;\n",
        "}\n",
    );
    let scope = bind(source);

    // Inside the nested block: the Block scope.
    let inner_name_start = source.find("let inner").expect("inner decl") + 4;
    let at_block = scope_at(&scope, TextPosition::new(inner_name_start as u32));
    assert_eq!(at_block.kind, ScopeKind::Block);
    assert_eq!(at_block.symbols[0].name, "inner");

    // In the function body outside the block: the FunctionBody scope.
    let outer_name_start = source.find("let outer").expect("outer decl") + 4;
    let at_body = scope_at(&scope, TextPosition::new(outer_name_start as u32));
    assert_eq!(at_body.kind, ScopeKind::FunctionBody);
    assert_eq!(at_body.symbols[0].name, "outer");

    // Trailing text outside any item falls back to the module scope.
    let at_end = scope_at(&scope, TextPosition::new(source.len() as u32));
    assert_eq!(at_end.kind, ScopeKind::Module);
}

#[test]
fn scope_chain_walks_from_the_deepest_scope_to_the_module() {
    let source = concat!(
        "let outer = 1;\n",
        "function f() {\n",
        "  let mid = 2;\n",
        "  {\n",
        "    let inner = 3;\n",
        "  }\n",
        "}\n",
    );
    let scope = bind(source);

    // Inside the nested block the chain runs Block -> FunctionBody -> Module,
    // innermost first — the lookup path for shadowing.
    let block_pos = source.find("let inner").expect("inner decl") + 4;
    let chain = scope_chain(&scope, TextPosition::new(block_pos as u32));
    assert_eq!(
        chain.iter().map(|scope| scope.kind).collect::<Vec<_>>(),
        [ScopeKind::Block, ScopeKind::FunctionBody, ScopeKind::Module]
    );

    // Outside every nested scope the chain is just the enclosing scopes.
    let body_pos = source.find("let mid").expect("mid decl") + 4;
    let chain = scope_chain(&scope, TextPosition::new(body_pos as u32));
    assert_eq!(
        chain.iter().map(|scope| scope.kind).collect::<Vec<_>>(),
        [ScopeKind::FunctionBody, ScopeKind::Module]
    );

    // Trailing text outside any item: the module scope alone.
    let chain = scope_chain(&scope, TextPosition::new(source.len() as u32));
    assert_eq!(
        chain.iter().map(|scope| scope.kind).collect::<Vec<_>>(),
        [ScopeKind::Module]
    );
}

#[test]
fn lookup_symbol_resolves_shadowing_innermost_first() {
    let source = concat!(
        "let value = 1;\n",
        "function f() {\n",
        "  let value = 2;\n",
        "  {\n",
        "    let value = 3;\n",
        "  }\n",
        "  return value;\n",
        "}\n",
        "const other = 9;\n",
    );
    let scope = bind(source);

    // Inside the block: the innermost `value` shadows everything.
    let block_pos = source.find("let value = 3").expect("innermost") + 4;
    let found = lookup_symbol(
        &scope,
        TextPosition::new(block_pos as u32),
        "value",
        Namespace::Value,
    )
    .expect("value resolves inside the block");
    assert_eq!(u32::from(found.name_range.start()), block_pos as u32);

    // In the function body: the body's own `value` (range covering
    // `let value = 2;`).
    let body_pos = source.find("let value = 2").expect("body decl") + 4;
    let at_body = lookup_symbol(
        &scope,
        TextPosition::new(body_pos as u32),
        "value",
        Namespace::Value,
    )
    .expect("value resolves in the body");
    assert_eq!(
        at_body.name_range,
        TextRange::new((body_pos as u32).into(), (body_pos as u32 + 5).into())
    );

    // At module level (before the function): the module `value`.
    let module_pos = source.find("let value = 1").expect("module decl") + 4;
    let at_module = lookup_symbol(
        &scope,
        TextPosition::new(module_pos as u32),
        "value",
        Namespace::Value,
    )
    .expect("value resolves at module level");
    assert_eq!(at_module.kind, SymbolKind::Let);
    assert_eq!(u32::from(at_module.name_range.start()), module_pos as u32);

    // find_symbol still only sees the module scope.
    assert_eq!(
        find_symbol(&scope, "other").map(|s| s.kind),
        Some(SymbolKind::Const)
    );
    assert!(find_symbol(&scope, "value").is_some());
    assert!(find_symbol(&scope, "missing").is_none());
    assert!(lookup_symbol(&scope, TextPosition::new(0), "missing", Namespace::Value).is_none());
}

#[test]
fn nested_function_shadowing_outer_name_is_legal() {
    let source = concat!(
        "let log = 1;\n",
        "function outer() {\n",
        "  function log() { return 0; }\n",
        "  return log;\n",
        "}\n",
    );
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);

    let body = &scope.child_scopes[0];
    assert_eq!(body.symbols.len(), 1);
    assert_eq!(body.symbols[0].name, "log");
    assert_eq!(body.symbols[0].kind, SymbolKind::Function);
    // The nested `log` also opens its (empty) body scope.
    assert_eq!(body.child_scopes.len(), 1);
    assert_eq!(body.child_scopes[0].kind, ScopeKind::FunctionBody);
}

#[test]
fn module_duplicates_keep_their_historical_message_and_shape() {
    // Guards the pre-existing module-scope behavior while the nested-scope
    // checks land: module duplicates still use `duplicate declaration of …`.
    let source = "const x = 1;\nconst x = 2;\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1);
    assert_eq!(scope.errors[0].message, "duplicate declaration of 'x'");
    assert_eq!(
        scope.errors[0].code,
        DiagnosticCode::DeclarationDuplicateName
    );
    assert_eq!(
        scope.errors[0].range,
        TextRange::new(19u32.into(), 20u32.into())
    );
    assert_eq!(scope.symbols.len(), 2);
    assert!(scope.child_scopes.is_empty());
}

#[test]
fn module_scope_covers_its_items_and_reports_kind_and_range() {
    let source = "const a = 1;\nfunction f() { return a; }\n";
    let scope = bind(source);
    assert_eq!(scope.kind, ScopeKind::Module);
    assert_eq!(
        scope.range,
        TextRange::new(
            0u32.into(),
            (u32::try_from(source.len() - 1).unwrap()).into()
        )
    );
}

#[test]
fn empty_module_binds_an_empty_module_scope() {
    let scope = bind("");
    assert_eq!(scope.kind, ScopeKind::Module);
    assert!(scope.symbols.is_empty());
    assert!(scope.errors.is_empty());
    assert!(scope.child_scopes.is_empty());
}

#[test]
fn multi_declarator_statements_bind_every_name() {
    // Module level (gap plan §7 item 3): both `a` and `b` become symbols and
    // outline entries.
    let source = "let a = 1, b = 2;\nconst c = a + b;\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    let bound: Vec<(&str, SymbolKind)> = scope
        .symbols
        .iter()
        .map(|symbol| (symbol.name.as_str(), symbol.kind))
        .collect();
    assert_eq!(
        bound,
        [
            ("a", SymbolKind::Let),
            ("b", SymbolKind::Let),
            ("c", SymbolKind::Const),
        ]
    );

    // Inside a body as well, with per-declarator name ranges.
    let source = "function f() {\n  let x = 1, y = 2;\n  return x + y;\n}\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    let body = &scope.child_scopes[0];
    let bound: Vec<(&str, SymbolKind)> = body
        .symbols
        .iter()
        .map(|symbol| (symbol.name.as_str(), symbol.kind))
        .collect();
    assert_eq!(bound, [("x", SymbolKind::Let), ("y", SymbolKind::Let)]);
    let y_start = source.find("y = 2").expect("y declarator") as u32;
    assert_anchored_on(
        source,
        body.symbols[1].name_range,
        "y",
        y_start,
        y_start + 1,
    );

    // Duplicates *within* one list stay the parser's check (one diagnostic,
    // anchored on the later name); the binder adds no second report.
    let source = "const a = 1, a = 2;\n";
    let parsed = parse(source);
    assert_eq!(parsed.errors.len(), 1);
    assert_eq!(parsed.errors[0].message, "duplicate binding identifier 'a'");
    let scope = bind_parsed(&parsed);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    assert_eq!(scope.symbols.len(), 2);

    // A later statement redeclaring a declarator name is still the binder's
    // cross-statement check.
    let source = "let a = 1, b = 2;\nlet a = 3;\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1);
    assert_eq!(scope.errors[0].message, "duplicate declaration of 'a'");
}

#[test]
fn class_and_struct_duplicate_members_are_ts_2300() {
    // Two fields with one name: TS 2300 "Duplicate identifier", anchored on
    // the later member.
    let source = "class C {\n  x: number = 0;\n  x: string = '';\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    let error = &scope.errors[0];
    assert_eq!(error.code, DiagnosticCode::DeclarationDuplicateName);
    assert_eq!(error.severity, Severity::Error);
    assert_eq!(error.message, "Duplicate identifier 'x'.");
    let later_x = source.rfind('x').expect("later x") as u32;
    assert_anchored_on(source, error.range, "x", later_x, later_x + 1);
    // The outline stays lossless: both members remain children.
    assert_eq!(scope.symbols[0].children.len(), 2);

    // Structs follow the same rule.
    let source = "struct S {\n  a: number = 0;\n  a: number = 1;\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'a'.");

    // A `get`/`set` accessor pair is legal and must not report: the parser
    // records the accessor keyword on the signature, so the pair reads as
    // ONE property (see `accessor_get_set_pair_is_one_property_and_stays_silent`).
    let source = "class Pair {\n  get value() { return 1; }\n  set value(v) {}\n}\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);

    // Interface members are excluded (method overloads merge legally).
    let source = "interface I {\n  m(): void;\n  m(v: number): void;\n}\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
}

#[test]
fn same_name_class_methods_with_equal_arity_are_ts_2300() {
    let source = "class C {\n  run(): void {}\n  run(): void {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'run'.");
    let later_run = source.rfind("run").expect("later run") as u32;
    assert_anchored_on(
        source,
        scope.errors[0].range,
        "run",
        later_run,
        later_run + 3,
    );
}

#[test]
fn for_head_duplicate_declarators_are_diagnosed_on_the_later_name() {
    // One for-head declaration list is one lexical scope for the parser's
    // duplicate check, exactly like a plain declaration statement.
    let source = "for (let i = 0, i = 1; i < 2; i++) {}\n";
    let parsed = parse(source);
    assert_eq!(parsed.errors.len(), 1, "{:?}", parsed.errors);
    assert_eq!(parsed.errors[0].message, "duplicate binding identifier 'i'");
    let later_i = source.find(", i = 1").expect("later i") as u32 + 2;
    assert_anchored_on(source, parsed.errors[0].range, "i", later_i, later_i + 1);
}

#[test]
fn accessor_get_set_pair_is_one_property_and_stays_silent() {
    // A get/set pair is ONE property (the oracle reports nothing; the pair
    // is silent because the parser records the accessor keyword on the
    // member signature, not because of the old arity-based exception).
    let source = "class Pair {\n  get value() { return 1; }\n  set value(v) {}\n}\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    // Both members stay in the outline, lossless.
    assert_eq!(scope.symbols[0].children.len(), 2);

    // set/get order is the same single property.
    let source = "class Pair2 {\n  set value(v) {}\n  get value() { return 1; }\n}\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);

    // get/get and set/set are duplicate accessors (TS 2300 on the later).
    let source = "class C3 {\n  get v() { return 1; }\n  get v() { return 2; }\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(
        scope.errors[0].code,
        DiagnosticCode::DeclarationDuplicateName
    );
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'v'.");
    let later_v = source.rfind('v').expect("later v") as u32;
    assert_anchored_on(source, scope.errors[0].range, "v", later_v, later_v + 1);

    let source = "class C4 {\n  set v(x) {}\n  set v(x) {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'v'.");
}

#[test]
fn accessor_vs_field_and_method_members_are_ts_2300() {
    // Accessor vs field (probe: TS 2300 "Duplicate identifier").
    let source = "class A {\n  get v() { return 1; }\n  v: number = 0;\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(
        scope.errors[0].code,
        DiagnosticCode::DeclarationDuplicateName
    );
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'v'.");
    let later_v = source.rfind('v').expect("field v") as u32;
    assert_anchored_on(source, scope.errors[0].range, "v", later_v, later_v + 1);

    // Accessor vs method, both directions.
    let source = "class B {\n  get v() { return 1; }\n  v(): void {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'v'.");

    let source = "class B2 {\n  v(): void {}\n  get v() { return 1; }\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'v'.");

    // Setter vs field: same rule.
    let source = "class A2 {\n  set w(x) {}\n  w: number = 0;\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'w'.");
}

#[test]
fn third_accessor_of_a_pair_conflicts_with_its_own_kind() {
    // get + set + set: the first two members form the one-property pair
    // (silent); the second `set` repeats the pair's setter and is TS 2300,
    // anchored on the later name.
    let source =
        "class P1 {\n  get value() { return 1; }\n  set value(v) {}\n  set value(v) {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'value'.");
    let later_value = source.rfind("value").expect("third accessor name") as u32;
    assert_anchored_on(
        source,
        scope.errors[0].range,
        "value",
        later_value,
        later_value + 5,
    );

    // set + get + get: the second `get` repeats the pair's getter.
    let source = "class P2 {\n  set value(v) {}\n  get value() { return 1; }\n  get value() { return 2; }\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'value'.");
    let later_value = source.rfind("value").expect("third accessor name") as u32;
    assert_anchored_on(
        source,
        scope.errors[0].range,
        "value",
        later_value,
        later_value + 5,
    );

    // get + set + get: the second `get` repeats the pair's getter.
    let source = "class P3 {\n  get value() { return 1; }\n  set value(v) {}\n  get value() { return 2; }\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'value'.");

    // A repeated accessor before the pair forms still leaves the opposite
    // accessor free to pair with the first one: get + get + set reports the
    // duplicate get only.
    let source = "class P4 {\n  get value() { return 1; }\n  get value() { return 2; }\n  set value(v) {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'value'.");
    let second_get = source.match_indices("value").nth(1).expect("second get").0 as u32;
    assert_anchored_on(
        source,
        scope.errors[0].range,
        "value",
        second_get,
        second_get + 5,
    );

    // set + set + get: the duplicate set is diagnosed, the get pairs with
    // the first setter.
    let source =
        "class P5 {\n  set value(v) {}\n  set value(v) {}\n  get value() { return 1; }\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'value'.");

    // Four accessors: the two repetitions (after the first pair) conflict.
    let source = "class P6 {\n  get value() { return 1; }\n  set value(v) {}\n  get value() { return 2; }\n  set value(v) {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 2, "{:?}", scope.errors);
    assert!(
        scope
            .errors
            .iter()
            .all(|error| error.message == "Duplicate identifier 'value'.")
    );
}

#[test]
fn field_vs_function_member_conflicts_are_ts_2300() {
    // Field first, method second (probe: TS 2300 "Duplicate identifier 'm'."
    // on both declarations; the binder anchors the later one).
    let source = "class R {\n  m: number = 0;\n  m(): void {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    let error = &scope.errors[0];
    assert_eq!(error.code, DiagnosticCode::DeclarationDuplicateName);
    assert_eq!(error.severity, Severity::Error);
    assert_eq!(error.message, "Duplicate identifier 'm'.");
    let later_m = source.rfind('m').expect("later m") as u32;
    assert_anchored_on(source, error.range, "m", later_m, later_m + 1);
    // The outline stays lossless: both members remain children.
    assert_eq!(scope.symbols[0].children.len(), 2);

    // Method first, field second: same conflict.
    let source = "class R2 {\n  m(): void {}\n  m: number = 0;\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'm'.");

    // Struct bodies follow the same rule.
    let source = "struct S {\n  m: number = 0;\n  m(): void {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'm'.");
}

#[test]
fn unequal_arity_method_pairs_are_ts_2300() {
    // The oracle demands a duplicate diagnostic for same-name method pairs
    // of unequal parameter count too (raw checker: TS 2393, the same code it
    // reports for equal-arity pairs, which the binder family surfaces as
    // TS 2300). The earlier "unequal arity stays silent" exception is
    // retired now that accessors are recorded.
    let source = "class Q {\n  f(): void {}\n  f(x: number): void {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    let error = &scope.errors[0];
    assert_eq!(error.code, DiagnosticCode::DeclarationDuplicateName);
    assert_eq!(error.message, "Duplicate identifier 'f'.");
    let later_f = source.rfind('f').expect("later f") as u32;
    assert_anchored_on(source, error.range, "f", later_f, later_f + 1);

    // ...and the reverse order.
    let source = "class Q2 {\n  f(x: number): void {}\n  f(): void {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'f'.");
}

#[test]
fn destructured_object_parameter_binds_its_targets() {
    // Gap plan §5.9 leftover: `{ x, y: z, [k]: w }` binds x, z, and w as
    // parameters of the body scope; `...rest` binds as before.
    let source = "function f({ x, y: z, [k]: w }, ...rest) { return x + z + w + rest.length; }\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);

    let body = &scope.child_scopes[0];
    assert_eq!(body.kind, ScopeKind::FunctionBody);
    let bound: Vec<(&str, SymbolKind)> = body
        .symbols
        .iter()
        .map(|symbol| (symbol.name.as_str(), symbol.kind))
        .collect();
    assert_eq!(
        bound,
        [
            ("x", SymbolKind::Parameter),
            ("z", SymbolKind::Parameter),
            ("w", SymbolKind::Parameter),
            ("rest", SymbolKind::Parameter),
        ]
    );
    let z_start = source.find("y: z").expect("renamed target") as u32 + 3;
    assert_anchored_on(
        source,
        body.symbols[1].name_range,
        "z",
        z_start,
        z_start + 1,
    );

    // Every target resolves from inside the body.
    let usage = source.find("x + z").unwrap() as u32;
    let found = lookup_symbol(&scope, TextPosition::new(usage), "z", Namespace::Value)
        .expect("renamed target resolves");
    assert_eq!(found.kind, SymbolKind::Parameter);
    let rest_usage = source.find("rest.length").unwrap() as u32;
    let found = lookup_symbol(
        &scope,
        TextPosition::new(rest_usage),
        "rest",
        Namespace::Value,
    )
    .expect("rest target resolves");
    assert_eq!(found.kind, SymbolKind::Parameter);
}

#[test]
fn destructured_array_parameter_binds_its_targets() {
    let source = "function g([a, b], { c }) { return a + b + c; }\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);

    let body = &scope.child_scopes[0];
    let bound: Vec<(&str, SymbolKind)> = body
        .symbols
        .iter()
        .map(|symbol| (symbol.name.as_str(), symbol.kind))
        .collect();
    assert_eq!(
        bound,
        [
            ("a", SymbolKind::Parameter),
            ("b", SymbolKind::Parameter),
            ("c", SymbolKind::Parameter),
        ]
    );
    let usage = source.find("a + b").unwrap() as u32;
    let found = lookup_symbol(&scope, TextPosition::new(usage), "b", Namespace::Value)
        .expect("array pattern target resolves");
    assert_eq!(found.kind, SymbolKind::Parameter);
}

#[test]
fn destructured_parameter_targets_follow_the_var_rules() {
    // A pattern target colliding with a body `let` behaves like a named
    // parameter: TS 2451 on the later declaration.
    let source = "function f({ x }) {\n  let x = 1;\n  return x;\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(
        scope.errors[0].message,
        "Cannot redeclare block-scoped variable 'x'."
    );
    let body_x = source.find("let x").expect("body decl") as u32 + 4;
    assert_anchored_on(source, scope.errors[0].range, "x", body_x, body_x + 1);

    // A `var` merge stays silent, like named parameters.
    let source = "function f({ x }) {\n  var x = 1;\n  return x;\n}\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
}

#[test]
fn function_vs_let_in_function_body_is_ts_2300() {
    // Probe (DevEco TypeScript 4.9.5): `let x` + `function x()` in one
    // function body is TS 2300 "Duplicate identifier" in BOTH orders.
    let source = "function t() {\n  let x = 1;\n  function x() {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    let error = &scope.errors[0];
    assert_eq!(error.code, DiagnosticCode::DeclarationDuplicateName);
    assert_eq!(error.severity, Severity::Error);
    assert_eq!(error.message, "Duplicate identifier 'x'.");
    // The later declaration is the function; anchor on its name.
    let fn_x = source.rfind("function x").unwrap() as u32 + 9;
    assert_anchored_on(source, error.range, "x", fn_x, fn_x + 1);
    // Both symbols stay in the tree.
    let body = &scope.child_scopes[0];
    assert_eq!(body.symbols.len(), 2);

    // Reverse order: the `let` is the later declaration.
    let source = "function t2() {\n  function x() {}\n  let x = 1;\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'x'.");
    let let_x = source.rfind("let x").unwrap() as u32 + 4;
    assert_anchored_on(source, scope.errors[0].range, "x", let_x, let_x + 1);

    // `const` behaves like `let`.
    let source = "function t3() {\n  const x = 1;\n  function x() {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'x'.");
}

#[test]
fn function_vs_var_in_function_body_is_ts_2300() {
    // The oracle reports `var x; function x() {}` (both orders) as TS 2300,
    // so the earlier "function/var merging is legal" silence is corrected.
    let source = "function t() {\n  var x = 1;\n  function x() {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    let error = &scope.errors[0];
    assert_eq!(error.code, DiagnosticCode::DeclarationDuplicateName);
    assert_eq!(error.message, "Duplicate identifier 'x'.");
    let fn_x = source.rfind("function x").unwrap() as u32 + 9;
    assert_anchored_on(source, error.range, "x", fn_x, fn_x + 1);

    // Reverse order.
    let source = "function t2() {\n  function x() {}\n  var x = 1;\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'x'.");
}

#[test]
fn function_vs_parameter_is_ts_2300() {
    let source = "function f(p: number) {\n  function p() {}\n  return p;\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    let error = &scope.errors[0];
    assert_eq!(error.code, DiagnosticCode::DeclarationDuplicateName);
    assert_eq!(error.message, "Duplicate identifier 'p'.");
    let fn_p = source.rfind("function p").unwrap() as u32 + 9;
    assert_anchored_on(source, error.range, "p", fn_p, fn_p + 1);
}

#[test]
fn function_declarations_follow_block_scope_rules() {
    // In a plain block the oracle keeps `let` + function silent, while
    // `var` + `function` is a TS 2300 duplicate in either order.
    let source = "{\n  let y = 1;\n  function y() {}\n}\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    let block = &scope.child_scopes[0];
    assert_eq!(block.kind, ScopeKind::Block);
    let bound: Vec<(&str, SymbolKind)> = block
        .symbols
        .iter()
        .map(|symbol| (symbol.name.as_str(), symbol.kind))
        .collect();
    assert_eq!(bound, [("y", SymbolKind::Let), ("y", SymbolKind::Function)]);

    let source = "{\n  var q = 1;\n  function q() {}\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    assert_eq!(scope.errors[0].message, "Duplicate identifier 'q'.");

    let source = "{\n  function q() {}\n  var q = 1;\n}\n";
    let scope = bind(source);
    assert_eq!(scope.errors.len(), 1, "{:?}", scope.errors);
    let var_q = source.rfind("var q").unwrap() as u32 + 4;
    assert_anchored_on(source, scope.errors[0].range, "q", var_q, var_q + 1);
}

#[test]
fn var_declarations_merge_into_the_first_same_named_var_or_parameter() {
    // F6: a `var` binds the first same-named `var`/parameter of its home
    // function, wherever that earlier declaration sits. Probed against DevEco
    // `26.0.0.821` `standardIndex.js` (`/tmp/hapx-probe-a`, 2026-09-19):
    // both shapes answer refs `[0:11, 1:8, 2:9]` / `[0:11, 1:6, 2:9]` on
    // every caret. The merged declaration keeps its symbol (the tree stays
    // lossless) but adopts the identity of the declaration it merged into.
    let source = "function f(x: number) {\n  { var x = 1; }\n  return x;\n}\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    let body = &scope.child_scopes[0];
    assert_eq!(body.kind, ScopeKind::FunctionBody);
    let names: Vec<&str> = body
        .symbols
        .iter()
        .filter(|symbol| symbol.name == "x")
        .map(|symbol| match symbol.kind {
            SymbolKind::Parameter => "parameter",
            SymbolKind::Var => "var",
            _ => "other",
        })
        .collect();
    assert_eq!(names, ["parameter"], "{:?}", body.symbols);
    let parameter = source.find("x: number").expect("parameter") as u32;
    assert_anchored_on(
        source,
        body.symbols[0].name_range,
        "x",
        parameter,
        parameter + 1,
    );

    // The block keeps its declaration symbol, and it carries the merged
    // identity, so the caret on the `var` token answers the parameter.
    let block = body
        .child_scopes
        .iter()
        .find(|scope| scope.kind == ScopeKind::Block)
        .expect("the block opens a scope");
    let var = block
        .symbols
        .iter()
        .find(|symbol| symbol.name == "x")
        .expect("the block keeps its declaration symbol");
    assert_eq!(var.kind, SymbolKind::Var);
    assert_eq!(var.name_range, body.symbols[0].name_range);
    let read = TextPosition::new(source.rfind("x;").expect("read") as u32);
    let found = lookup_symbol(&scope, read, "x", Namespace::Value).expect("the read resolves");
    assert_eq!(found.kind, SymbolKind::Parameter);
    assert_anchored_on(source, found.name_range, "x", parameter, parameter + 1);

    // The same merge when the `var` sits in the body itself.
    let source = "function f(x: number) {\n  var x = 1;\n  return x;\n}\n";
    let scope = bind(source);
    let body = &scope.child_scopes[0];
    let parameter = source.find("x: number").expect("parameter") as u32;
    assert_eq!(
        body.symbols
            .iter()
            .filter(|symbol| symbol.name == "x")
            .map(|symbol| (symbol.kind, symbol.name_range))
            .collect::<Vec<_>>(),
        vec![
            (
                SymbolKind::Parameter,
                TextRange::new(parameter.into(), (parameter + 1).into())
            ),
            (
                SymbolKind::Var,
                TextRange::new(parameter.into(), (parameter + 1).into())
            ),
        ],
        "{:?}",
        body.symbols
    );

    // Sibling blocks: the second `var` merges into the first.
    let source = "function f() {\n  { var y = 1; }\n  { var y = 2; }\n  return y;\n}\n";
    let scope = bind(source);
    let body = &scope.child_scopes[0];
    let first = source.find("var y").expect("first var") as u32 + 4;
    let vars: Vec<TextRange> = body
        .symbols
        .iter()
        .filter(|symbol| symbol.name == "y")
        .map(|symbol| symbol.name_range)
        .collect();
    assert_eq!(
        vars,
        vec![TextRange::new(first.into(), (first + 1).into())],
        "one hoisted identity: {:?}",
        body.symbols
    );
    let blocks: Vec<&arkts_lsp::analysis::scope::Scope> = body
        .child_scopes
        .iter()
        .filter(|scope| scope.kind == ScopeKind::Block)
        .collect();
    assert_eq!(blocks.len(), 2);
    for block in blocks {
        let symbol = block
            .symbols
            .iter()
            .find(|symbol| symbol.name == "y")
            .expect("each block keeps its declaration symbol");
        assert_eq!(symbol.name_range, body.symbols[0].name_range);
    }

    // A `let` of the same name never merges: the `var` keeps its own
    // identity and the reference keeps the two apart too (probed: the read
    // resolves to the `var`, the `let` answers only itself).
    let source = "function f() {\n  var h = 1;\n  let h = 2;\n  return h;\n}\n";
    let scope = bind(source);
    let body = &scope.child_scopes[0];
    let var_h = source.find("var h").expect("var") as u32 + 4;
    let let_h = source.find("let h").expect("let") as u32 + 4;
    assert_eq!(
        body.symbols
            .iter()
            .filter(|symbol| symbol.name == "h")
            .map(|symbol| (symbol.kind, symbol.name_range))
            .collect::<Vec<_>>(),
        vec![
            (
                SymbolKind::Var,
                TextRange::new(var_h.into(), (var_h + 1).into())
            ),
            (
                SymbolKind::Let,
                TextRange::new(let_h.into(), (let_h + 1).into())
            ),
        ],
        "{:?}",
        body.symbols
    );
}

// ------------------------------- legal member overload groups (TS 2300 rule)

/// Two same-named **callable** members are one overload group while either side
/// is a bodyless signature, so they draw no duplicate report — the module-scope
/// rule of [`arkts_lsp::analysis::scope`] applied to a type body.
///
/// Reference evidence (DevEco 26.0.0.821, customized TypeScript
/// `4.9.5-h1.AllScenario.devcostudio.r578`, semantic phase through the
/// committed read-only `tests/reference/types/type_oracle.js`): an ambient declaration
/// has no implementation to be missing, so
/// `declare class A { m(a: number): void; m(a: string): void }`,
/// `declare class A { m(a: number): void; m(b: string): void }`,
/// `declare class CommonMethod<T> { width(value: Length): T;
/// width(widthValue: Length | LayoutPolicy): T }`,
/// `interface I { m(a: number): void; m(a: string): void }` and the
/// three-signature form all report **zero** semantic diagnostics (TS 2393 is
/// the code two *implementations* draw — `class A { m() {} m() {} }` — and the
/// binder keeps reporting that shape). A **field** beside anything of the same
/// name stays a duplicate (`declare class A { x: number; x: string }` and
/// `declare class A { m: number; m(a: number): void }` both report TS 2300).
///
/// This is the false positive the real SDK's `common.d.ts` hit 83 times: every
/// declaration in `CommonMethod`, `ScrollableCommonMethod` and `DynamicNode`
/// overload group is bodyless, so every group was reported once per extra
/// signature.
#[test]
fn legal_member_overload_groups_are_not_duplicate_members() {
    // Ambient (all-bodyless) overload groups: silent, in every body kind and
    // at every arity relation.
    for source in [
        "declare class A { m(a: number): void; m(a: string): void; }\n",
        "declare class A { m(a: number): void; m(b: string): void; }\n",
        "declare class A { m(a: number): void; m(a: string): void; m(a: boolean): void; }\n",
        "interface I { m(a: number): void; m(a: string): void; }\n",
        "interface I { m(a: number): void; m(a: number): void; }\n",
        "declare class A { m?(): void; m?(x: number): void; }\n",
        "declare class A { m(): void; m(a: number): void; m(a: number, b: string): void; }\n",
        // A signature group plus its implementation is one group too.
        "class A { m(a: number): void; m(a: any): void { return; } }\n",
        // And so is an implementation followed by trailing signatures.
        "class A { m(a: any): void { return; } m(a: number): void; }\n",
    ] {
        let scope = bind(source);
        assert!(
            scope.errors.is_empty(),
            "{source:?} is a legal overload group, got {:?}",
            scope.errors
        );
        // The declarations are all still bound: the outline is lossless.
        assert_eq!(
            scope.symbols[0].children.len(),
            source.matches(" m").count().max(1),
            "{source:?}"
        );
    }

    // Genuinely duplicate shapes keep their TS 2300: a field beside a field, a
    // field beside a method, the field/an accessor, and two implementations.
    for (source, count) in [
        ("class A { x: number = 1; x: string = 'a'; }\n", 1),
        ("class A { m: number = 0; m(): void {} }\n", 1),
        ("class A { m(): void {} m: number = 0; }\n", 1),
        (
            "class A { get x(): number { return 1 } x: number = 0; }\n",
            1,
        ),
        ("class A { m(): void {} m(): void {} }\n", 1),
        ("class A { m(): void {} m(x: number): void {} }\n", 1),
    ] {
        let scope = bind(source);
        assert_eq!(
            scope.errors.len(),
            count,
            "{source:?} is a real duplicate, got {:?}",
            scope.errors
        );
        assert_eq!(
            scope.errors[0].code,
            DiagnosticCode::DeclarationDuplicateName,
            "{source:?}"
        );
        assert_eq!(
            scope.errors[0].message,
            format!(
                "Duplicate identifier '{}'.",
                if source.contains(" x") || source.starts_with("class A { x") {
                    "x"
                } else {
                    "m"
                }
            ),
            "{source:?}"
        );
    }

    // A five-signature group of a **generic ambient class** — the exact shape
    // `CommonMethod<T>.width` has in the real SDK — is silent, and the group
    // still projects every declaration as its own outline child.
    let source = "declare class CommonMethod<T> {\n\
                  width(value: Length): T;\n\
                  width(widthValue: Length | LayoutPolicy): T;\n\
                  }\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    assert_eq!(scope.symbols[0].children.len(), 2);
    assert_eq!(scope.symbols[0].children[0].name, "width");
    assert_eq!(scope.symbols[0].children[1].name, "width");
    // The two declarations share one overload identity (they are one group for
    // navigation), while each keeps its own declaration range.
    assert_eq!(
        scope.symbols[0].children[0].identity, scope.symbols[0].children[1].identity,
        "an overload group is one symbol identity"
    );
    assert_ne!(
        scope.symbols[0].children[0].name_range,
        scope.symbols[0].children[1].name_range
    );
}

// ---------------------------------- legal declaration merging (module scope)

/// Same-named module-level declarations that **merge** in TypeScript are one
/// declaration, not a duplicate: the module-scope check must stay silent for
/// them, and must keep reporting the pairs that really are duplicates.
///
/// Reference evidence (DevEco 26.0.0.821, customized TypeScript 4.9.5,
/// semantic phase through the committed `tests/reference/types/type_oracle.js`): every
/// source in the first list below reports **zero** semantic diagnostics, and
/// every source in the second reports an error (TS 2300 `Duplicate identifier`,
/// or a dedicated merge-refusal code the binder reports under its own wording).
#[test]
fn legal_declaration_merging_is_not_a_duplicate() {
    // One declaration after merging: silent.
    let silent = [
        // interface + interface
        "interface I { x: number }\ninterface I { y: string }\n",
        "interface I { a: number }\ninterface I { b: number }\ninterface I { c: number }\n",
        // interface + class, both orders
        "class C { m(): void {} }\ninterface C { extra: number }\n",
        "interface L { x: number }\nclass L {}\n",
        // interface + function, both orders
        "interface U { x: number }\nfunction U(): void {}\n",
        "function I(): void {}\ninterface I { x: number }\n",
        // interface + namespace, both orders
        "interface K { x: number }\nnamespace K { export const a = 1 }\n",
        "namespace I { export const a = 1 }\ninterface I { x: number }\n",
        // interface + `const`/`let`/`var`, both orders
        "interface P { x: number }\nconst P = 1;\n",
        "const Q = 1;\ninterface Q { x: number }\n",
        "interface R { x: number }\nlet R = 1;\n",
        "interface S { x: number }\nvar S = 1;\n",
        // `type` alias + namespace, both orders
        "type T = number;\nnamespace T { export const a = 1 }\n",
        "namespace T { export const a = 1 }\ntype T = number;\n",
        // `type` alias + `const`/`let`/`var`
        "type A = number;\nconst A = 1;\n",
        "type B = number;\nlet B = 1;\n",
        "type C = number;\nvar C = 1;\n",
        // `type` alias + function, both orders
        "type D = number;\nfunction D(): void {}\n",
        "function E(): void {}\ntype E = number;\n",
        // namespace + namespace
        "namespace N { export const a = 1 }\nnamespace N { export const b = 2 }\n",
        // enum + enum
        "enum Z { A }\nenum Z { B = 1 }\n",
        // namespace + enum, both orders
        "enum W { A }\nnamespace W { export const a = 1 }\n",
        "namespace W { export const a = 1 }\nenum W { A }\n",
        // a namespace merging into an already-declared class/function
        "class M {}\nnamespace M { export const a = 1 }\n",
        "function M(): void {}\nnamespace M { export const a = 1 }\n",
        // a class carrying two namespaces and an interface on top
        "class Q {}\nnamespace Q { export const a = 1 }\nnamespace Q { export const b = 2 }\ninterface Q { extra: number }\n",
    ];
    for source in silent {
        let scope = bind(source);
        assert!(
            scope.errors.is_empty(),
            "{source:?} merges into one declaration, got {:?}",
            scope.errors
        );
    }

    // Two declarations: still reported (the reference reports TS 2300, or a
    // dedicated refusal code this binder renders as its own duplicate report).
    let reported = [
        "type T = number;\ntype T = string;\n",
        "interface D { z: number }\ntype D = string;\n",
        "class A {}\nclass A {}\n",
        "class C {}\nconst C = 1;\n",
        "type T = number;\nclass T {}\n",
        "class T {}\ntype T = number;\n",
        "namespace R { export const a = 1 }\nconst R = 1;\n",
        "var V = 1;\nnamespace V { export const a = 1 }\n",
        // A namespace *before* a class/function is the reference's TS 2434,
        // not a merge: the report stays.
        "namespace M { export const a = 1 }\nclass M {}\n",
        "namespace Q { export const a = 1 }\nfunction Q(): void {}\n",
        // An enum beside a non-mergeable declaration is TS 2567 in the
        // reference: the report stays rather than being silenced.
        "enum J { A }\ninterface J { x: number }\n",
        "enum E { A }\nconst E = 1;\n",
    ];
    for source in reported {
        let scope = bind(source);
        assert_eq!(
            scope.errors.len(),
            1,
            "{source:?} is a real duplicate, got {:?}",
            scope.errors
        );
        assert_eq!(
            scope.errors[0].code,
            DiagnosticCode::DeclarationDuplicateName,
            "{source:?}"
        );
    }
}

#[test]
fn a_nested_conditional_group_opens_no_phantom_function_body() {
    // Regression for the parser's arrow classification: the inner
    // `(d ? A : B)` group used to be read as an arrow parameter list because
    // the outer conditional's `:` followed its `)`. The binder then opened a
    // function-body scope over the group and bound a parameter named `A`,
    // which shadowed the real class. The conditional is an expression, so the
    // module scope stays the only scope and `A` stays the class.
    let source = concat!(
        "class A {}\n",
        "class B {}\n",
        "class C {}\n",
        "declare const c: boolean;\n",
        "declare const d: boolean;\n",
        "const x = new (c ? (d ? A : B) : C)();\n",
    );
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    assert!(
        scope.child_scopes.is_empty(),
        "the conditional group must not open a function body: {:?}",
        scope
            .child_scopes
            .iter()
            .map(|child| child.kind)
            .collect::<Vec<_>>()
    );
    assert!(
        scope
            .symbols
            .iter()
            .all(|symbol| symbol.kind != SymbolKind::Parameter),
        "no branch constituent may bind as a parameter"
    );
    let class_a = find_symbol(&scope, "A").expect("the class A stays a module binding");
    assert_eq!(class_a.kind, SymbolKind::Class);
    // The constituent inside the group resolves to that class, not to a
    // parameter that shadows it.
    let inner_a = source.find("A : B").expect("the inner branch") as u32;
    let found = lookup_symbol(&scope, TextPosition::new(inner_a), "A", Namespace::Value)
        .expect("the inner constituent resolves");
    assert_eq!(found.kind, SymbolKind::Class);
}

// ------------------------------------------- object-literal methods

/// ****: an object literal's **method** is a declaration of the
/// declarator that holds the literal, bound on the same
/// `SymbolKind::Function` path a class body's method takes.
///
/// The gap this pins: `bind_parsed` produced no symbol for `make`, so hover's
/// in-file token channel saw an empty candidate set and its name fallback
/// answered `Box.run` for the `async` shape the navigation identity axis
/// refused. The symbol table is where that gap was, so it is asserted directly
/// — the method's own name token, the `Function` kind, and the `FunctionBody`
/// scope a class method's body opens — for the annotated, `async` and inferred
/// method spellings, and for a declarator that is not the first of its list.
#[test]
fn an_object_literal_method_binds_as_a_function_child_of_its_declarator() {
    for (label, source) in [
        (
            "annotated",
            "const f = { make(): Box { return new Box(); } };\n",
        ),
        (
            "async",
            "const f = { async make(): Box { return new Box(); } };\n",
        ),
        ("inferred", "const f = { make() { return new Box(); } };\n"),
        (
            "second declarator",
            "const g = 1, f = { make(): Box { return new Box(); } };\n",
        ),
    ] {
        let scope = bind(source);
        assert!(scope.errors.is_empty(), "{label}: {:?}", scope.errors);
        let f = scope
            .symbols
            .iter()
            .find(|symbol| symbol.name == "f")
            .unwrap_or_else(|| panic!("{label}: the declarator binds"));
        assert_eq!(f.kind, SymbolKind::Const, "{label}");
        assert_eq!(
            f.children
                .iter()
                .map(|child| (child.name.as_str(), child.kind))
                .collect::<Vec<_>>(),
            [("make", SymbolKind::Function)],
            "{label}: the literal's method is the declarator's own child"
        );
        // The child's name token is the **method's**, not the declarator's, so
        // every consumer that reads the symbol's name range reads the
        // declaration the call reaches.
        let make_at = source.find("make").expect("the method's name") as u32;
        assert_anchored_on(
            source,
            f.children[0].name_range,
            "make",
            make_at,
            make_at + 4,
        );
        // The method body opens a `FunctionBody` scope, exactly as a class
        // method's body does — the method is a member, its body is lexical.
        assert_eq!(scope.child_scopes.len(), 1, "{label}");
        assert_eq!(
            scope.child_scopes[0].kind,
            ScopeKind::FunctionBody,
            "{label}"
        );
    }
}

/// ****, the class-method control: `class Factory { make: Box { … }
/// }` keeps the member child it always had, so the object-literal path is the
/// class path rather than a second one.
#[test]
fn a_class_method_keeps_the_same_function_child_path() {
    let source = "class Factory { make(): Box { return new Box(); } }\n";
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    let factory = find_symbol(&scope, "Factory").expect("the class binds");
    assert_eq!(factory.kind, SymbolKind::Class);
    assert_eq!(
        factory
            .children
            .iter()
            .map(|child| (child.name.as_str(), child.kind))
            .collect::<Vec<_>>(),
        [("make", SymbolKind::Function)]
    );
    assert_eq!(scope.child_scopes.len(), 1);
    assert_eq!(scope.child_scopes[0].kind, ScopeKind::FunctionBody);
}

/// ****: the method is a **member**, not a lexical binding — the
/// property that keeps the new child from leaking into completion's ambient
/// list, rename's renameable set or any lexical lookup. Its body is a real
/// `FunctionBody` scope, so the body's own declarations bind there (and shadow
/// an outer name) instead of reaching the module scope.
#[test]
fn an_object_literal_method_is_a_member_whose_body_is_lexical() {
    let source = concat!(
        "const T = 1;\n",
        "const f = { make(): Box { const T = 2; return new Box(); } };\n",
    );
    let scope = bind(source);
    assert!(scope.errors.is_empty(), "{:?}", scope.errors);
    // No module-scope binding is named `make`: the declaration is the
    // declarator's child, and the module lookup cannot reach it.
    assert!(
        scope.symbols.iter().all(|symbol| symbol.name != "make"),
        "the method is not a module binding: {:?}",
        scope
            .symbols
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>()
    );
    let literal_at = source.find("const f").expect("the literal") as u32;
    assert!(
        lookup_symbol(
            &scope,
            TextPosition::new(literal_at),
            "make",
            Namespace::Value
        )
        .is_none(),
        "the method name is not a lexical binding at module level"
    );
    // The method body's own `T` binds in the body scope, shadowing the module
    // `T` — the class method body's rule.
    let body = &scope.child_scopes[0];
    assert_eq!(body.kind, ScopeKind::FunctionBody);
    assert_eq!(
        body.symbols
            .iter()
            .map(|symbol| (symbol.name.as_str(), symbol.kind))
            .collect::<Vec<_>>(),
        [("T", SymbolKind::Const)]
    );
    let inner_t = source.rfind("const T = 2").expect("the body's T") as u32 + 6;
    let found = lookup_symbol(&scope, TextPosition::new(inner_t), "T", Namespace::Value)
        .expect("the body's `T` resolves");
    assert_eq!(
        found.name_range,
        TextRange::new(inner_t.into(), (inner_t + 1).into()),
        "the body's own `T` wins over the module binding"
    );
}

/// ****: because the method body is a real `FunctionBody` scope with
/// its statements bound inside it, the object-literal method reports the same
/// duplicate-local conclusion the class method does — the binder half of issue
/// which asked for exactly that scope. The pin is a comparison rather
/// than a bare message so the two shapes cannot drift apart; 's other half
/// — the unused-import (6133) conclusion through the diagnostics pipeline — is
/// pinned in `unused_import_diagnostic.rs` by
/// `a_shadow_in_an_object_literal_method_body_reports_through_the_pipeline`,
/// `a_read_in_an_object_literal_method_body_clears_through_the_pipeline` and
/// `a_parameter_shadow_in_an_object_literal_method_body_reports_through_the_pipeline`,
/// each comparing the object-literal method body against its class-method
/// equivalent through the LSP projection and both check profiles.
#[test]
fn an_object_literal_method_body_reports_what_the_class_method_body_reports() {
    let object = bind("const o = { m() { let T = 1; let T = 2; } };\n");
    let class = bind("class C { m() { let T = 1; let T = 2; } }\n");
    assert_eq!(
        object
            .errors
            .iter()
            .map(|error| error.message.as_str())
            .collect::<Vec<_>>(),
        class
            .errors
            .iter()
            .map(|error| error.message.as_str())
            .collect::<Vec<_>>(),
        "the object-literal method body's duplicate conclusion is the class method's"
    );
    assert_eq!(
        object.errors.len(),
        1,
        "the second `let T` is the duplicate: {:?}",
        object.errors
    );
    assert_eq!(object.errors[0].message, "duplicate binding identifier 'T'");
}

/// ****, the fail-closed boundary: a **property value** is not a
/// declaration of the literal. An arrow property, a nested literal's methods
/// and a shorthand property bind nothing on the declarator, so `f.make` never
/// names a member of `f.a` (the shape this layer does not model) and no name
/// leaks into the module scope.
#[test]
fn an_object_literal_property_value_binds_no_member_of_its_declarator() {
    for (label, source) in [
        (
            "arrow property",
            "const f = { make: (): Box => new Box() };\n",
        ),
        (
            "nested literal",
            "const f = { a: { make(): Box { return new Box(); } } };\n",
        ),
        ("shorthand", "const make = 1;\nconst f = { make };\n"),
    ] {
        let scope = bind(source);
        assert!(scope.errors.is_empty(), "{label}: {:?}", scope.errors);
        let f = scope
            .symbols
            .iter()
            .find(|symbol| symbol.name == "f")
            .unwrap_or_else(|| panic!("{label}: the declarator binds"));
        assert!(
            f.children.is_empty(),
            "{label}: a property value declares no member: {:?}",
            f.children
                .iter()
                .map(|child| child.name.as_str())
                .collect::<Vec<_>>()
        );
    }
}

/// ** review (P1)**: a literal the declarator's initializer merely
/// **contains** is not the declarator's value, so it binds no member child and
/// no name leaks into the enclosing scope.
///
/// The container is attached only when its span **is** the initializer
/// expression, so a call argument, a parenthesized expression, an array element,
/// a conditional branch and a trailing `as`/`satisfies` assertion all keep the
/// pre-container behavior: the literal is dropped, and `bind_parsed` shows a
/// childless declarator. Attaching any of them would let the surface answer
/// `completion` for a receiver this layer cannot type while every navigation
/// axis refuses — the fail-open disagreement the review measured.
#[test]
fn a_contained_object_literal_binds_no_member_of_its_declarator() {
    for (label, source) in [
        (
            "call argument",
            "const x = foo({ make(): Box { return new Box(); } });\n",
        ),
        (
            "parenthesized",
            "const x = ({ make(): Box { return new Box(); } });\n",
        ),
        (
            "array element",
            "const x = [{ make(): Box { return new Box(); } }];\n",
        ),
        (
            "conditional branch",
            "const x = c ? { make(): Box { return new Box(); } } : { make(): Box { return new Box(); } };\n",
        ),
        (
            "trailing assertion",
            "const x = { make(): Box { return new Box(); } } as Shape;\n",
        ),
    ] {
        let scope = bind(source);
        let x = scope
            .symbols
            .iter()
            .find(|symbol| symbol.name == "x")
            .unwrap_or_else(|| panic!("{label}: the declarator binds"));
        assert!(
            x.children.is_empty(),
            "{label}: a contained literal declares no member: {:?}",
            x.children
                .iter()
                .map(|child| child.name.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            scope.symbols.iter().all(|symbol| symbol.name != "make"),
            "{label}: no method name leaks into the module scope"
        );
    }

    // The direct spelling — the literal **is** the initializer — still binds, so
    // the rule is a containment check and not a blanket refusal.
    let scope = bind("const f = { make(): Box { return new Box(); } };\n");
    let f = scope
        .symbols
        .iter()
        .find(|symbol| symbol.name == "f")
        .expect("the declarator binds");
    assert_eq!(
        f.children
            .iter()
            .map(|child| (child.name.as_str(), child.kind))
            .collect::<Vec<_>>(),
        [("make", SymbolKind::Function)]
    );

    // A `for` head opens the same value frame and obeys the same rule: the
    // declarator lives in the loop scope, and a contained literal adds nothing.
    let scope = bind("for (const x = foo({ make(): Box {} }); false;) {}\n");
    let declarator = scope
        .child_scopes
        .iter()
        .flat_map(|child| child.symbols.iter())
        .find(|symbol| symbol.name == "x")
        .expect("the for-head declarator binds");
    assert!(
        declarator.children.is_empty(),
        "a contained literal in a for head declares no member"
    );
}
