//! `import lazy` in the standalone syntax layer.
//!
//! The ArkTS lazy modifier is contextual: `import lazy from './m'` still binds
//! a default named `lazy`, while `import lazy X from './m'` and
//! `import lazy { X } from './m'` consume it as the modifier. The parser marks
//! only the consumed modifier token, so the typed clause view does not have to
//! guess from the spelling and a TypeScript/JavaScript parse keeps its own
//! reading.

use arkts_syntax::ast::ItemKind;
use arkts_syntax::error::SyntaxErrorKind;
use arkts_syntax::text::TextPosition;
use arkts_syntax::typed_ast::declarations::NodeRef;
use arkts_syntax::typed_ast::import_export::{ImportDeclaration, ImportedName};
use arkts_syntax::typed_ast::{AstNode, SourceFile};
use arkts_syntax::{ParseConfig, ParseOutput, SyntaxKind, TokenKind, parse_with_config};

fn import_declaration(parsed: &ParseOutput) -> ImportDeclaration {
    let file = SourceFile::cast(&parsed.green).expect("source file");
    let declaration = file
        .declarations()
        .find(|declaration| declaration.kind() == SyntaxKind::ImportDeclaration)
        .expect("import declaration");
    ImportDeclaration::cast(NodeRef::new(declaration.syntax(), TextPosition::default()))
        .expect("typed import declaration")
}

fn bindings(parsed: &ParseOutput) -> Vec<String> {
    let declaration = import_declaration(parsed);
    declaration
        .bindings()
        .into_iter()
        .map(|binding| {
            let local = binding.binding().text().to_string();
            match binding.imported() {
                ImportedName::Default => format!("{local}:Default"),
                ImportedName::Named(token) => {
                    format!("{local}:Named({})", token.text())
                }
                ImportedName::Namespace => format!("{local}:Namespace"),
            }
        })
        .collect()
}

fn lazy_marker_count(parsed: &ParseOutput) -> usize {
    parsed
        .green
        .tokens()
        .iter()
        .filter(|token| token.kind() == SyntaxKind::Token(TokenKind::LazyKeyword))
        .count()
}

fn has_malformed_import(parsed: &ParseOutput) -> bool {
    parsed
        .errors
        .iter()
        .any(|error| error.kind == Some(SyntaxErrorKind::MalformedImport))
}

#[test]
fn lazy_modifier_named_aliased_and_default_forms_parse_and_bind() {
    for (name, source, expected, expected_name, expected_names) in [
        (
            "named",
            "import lazy { Foo } from './mod';\n",
            vec!["Foo:Named(Foo)"],
            "Foo",
            &["Foo"][..],
        ),
        (
            "aliased named",
            "import lazy { Foo as Bar } from './mod';\n",
            vec!["Bar:Named(Foo)"],
            // The legacy outline names the clause after its first imported
            // spelling; the typed binding is the local alias.
            "Foo",
            &["Foo", "Bar"][..],
        ),
        (
            "default",
            "import lazy Foo from './mod';\n",
            vec!["Foo:Default"],
            "Foo",
            &["Foo"][..],
        ),
        (
            "default and aliased named",
            "import lazy Foo, { Bar as Baz } from './mod';\n",
            vec!["Foo:Default", "Baz:Named(Bar)"],
            "Foo",
            &["Foo", "Bar", "Baz"][..],
        ),
        (
            "default whose own name is lazy",
            "import lazy lazy from './mod';\n",
            vec!["lazy:Default"],
            "lazy",
            &["lazy"][..],
        ),
        (
            "default whose own name is type",
            "import lazy type from './mod';\n",
            vec!["type:Default"],
            "type",
            &["type"][..],
        ),
        (
            "default named type and a named import",
            "import lazy type, { X } from './mod';\n",
            vec!["type:Default", "X:Named(X)"],
            "type",
            &["type", "X"][..],
        ),
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        assert!(
            parsed.errors.is_empty(),
            "{name}: accepted lazy clause reports no error: {:?}",
            parsed.errors
        );
        assert_eq!(parsed.green.text(), source, "{name}: lossless CST");
        assert_eq!(bindings(&parsed), expected, "{name}: bindings");
        assert_eq!(
            lazy_marker_count(&parsed),
            1,
            "{name}: one parser-marked lazy modifier token"
        );
        let declaration = import_declaration(&parsed);
        assert!(declaration.is_lazy(), "{name}: typed clause is lazy");
        assert!(!declaration.is_type_only(), "{name}: not type-only");
        assert_eq!(
            declaration
                .specifier()
                .map(|token| token.text().to_string())
                .as_deref(),
            Some("'./mod'"),
            "{name}: specifier"
        );
        for binding in declaration.bindings() {
            assert!(
                !binding.is_type_only(),
                "{name}: lazy does not narrow a binding's space"
            );
        }

        let outline: Vec<_> = parsed
            .module
            .items
            .iter()
            .filter(|item| item.kind == ItemKind::Import)
            .collect();
        assert_eq!(outline.len(), 1, "{name}: one import item");
        assert_eq!(
            outline[0].name.as_deref(),
            Some(expected_name),
            "{name}: the modifier is not the outline name"
        );
        assert_eq!(
            outline[0].module_specifier.as_deref(),
            Some("./mod"),
            "{name}: the loader still gets the specifier"
        );
        assert_eq!(
            outline[0]
                .import_names
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            *expected_names,
            "{name}: the outline records exactly the clause's spelled names"
        );
    }
}

#[test]
fn a_default_binding_named_lazy_is_not_the_modifier() {
    for source in [
        "import lazy from './mod';\n",
        "import lazy, { x } from './mod';\n",
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        assert!(
            parsed.errors.is_empty(),
            "{source:?}: baseline default import: {:?}",
            parsed.errors
        );
        assert_eq!(parsed.green.text(), source, "{source:?}: lossless CST");
        let declaration = import_declaration(&parsed);
        assert!(!declaration.is_lazy(), "{source:?}: not a lazy import");
        assert!(!declaration.is_type_only(), "{source:?}: not type-only");
        assert_eq!(
            bindings(&parsed)[0],
            "lazy:Default",
            "{source:?}: `lazy` is the default binding"
        );
        assert_eq!(
            lazy_marker_count(&parsed),
            0,
            "{source:?}: no token is reclassified"
        );
        let lazy_token = parsed
            .green
            .tokens()
            .into_iter()
            .find(|token| token.text() == "lazy")
            .expect("the lazy token is in the CST");
        assert_eq!(
            lazy_token.kind(),
            SyntaxKind::Token(TokenKind::Ident),
            "{source:?}: the binding keeps its ordinary identifier kind"
        );
    }
    let parsed = parse_with_config("import lazy, { x } from './mod';\n", ParseConfig::arkts());
    assert_eq!(bindings(&parsed), ["lazy:Default", "x:Named(x)"]);
    assert_eq!(
        parsed
            .module
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Import)
            .and_then(|item| item.name.as_deref()),
        Some("lazy")
    );
}

#[test]
fn comments_and_line_breaks_do_not_change_the_lazy_modifier_decision() {
    for (source, expected) in [
        (
            "import /* before */ lazy { Foo } from './mod';\n",
            "Foo:Named(Foo)",
        ),
        (
            "import lazy /* between */ { Foo } from './mod';\n",
            "Foo:Named(Foo)",
        ),
        (
            "import lazy // header\n{ Foo } from './mod';\n",
            "Foo:Named(Foo)",
        ),
        ("import lazy\nFoo from './mod';\n", "Foo:Default"),
        ("import /* before */ lazy from './mod';\n", "lazy:Default"),
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        assert!(parsed.errors.is_empty(), "{source:?}: {:?}", parsed.errors);
        assert_eq!(parsed.green.text(), source);
        assert_eq!(bindings(&parsed), [expected], "{source:?}: bindings");
        assert_eq!(
            import_declaration(&parsed).is_lazy(),
            expected != "lazy:Default",
            "{source:?}: modifier decision"
        );
    }
}

#[test]
fn lazy_namespace_and_lazy_type_modifier_combinations_are_rejected() {
    for (name, source, following) in [
        (
            "namespace",
            "import lazy * as ns from './mod';\nconst use = 1;\n",
            (ItemKind::Const, Some("use")),
        ),
        (
            "default binding and namespace",
            "import lazy Foo, * as ns from './mod';\nconst use = 1;\n",
            (ItemKind::Const, Some("use")),
        ),
        (
            "default binding named type and namespace",
            "import lazy type, * as ns from './mod';\nfunction after() {}\n",
            (ItemKind::Function, Some("after")),
        ),
        (
            "type modifier and named list",
            "import lazy type { X } from './mod';\nconst use = 1;\n",
            (ItemKind::Const, Some("use")),
        ),
        (
            "type modifier and namespace",
            "import lazy type * as ns from './mod';\nfunction after() {}\n",
            (ItemKind::Function, Some("after")),
        ),
        (
            "type modifier and default binding",
            "import lazy type X from './mod';\nconst use = 1;\n",
            (ItemKind::Const, Some("use")),
        ),
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        assert_eq!(parsed.green.text(), source, "{name}: lossless CST");
        assert!(
            has_malformed_import(&parsed),
            "{name}: the rejected shape is diagnosed: {:?}",
            parsed.errors
        );
        assert!(
            bindings(&parsed).is_empty(),
            "{name}: no name in the rejected clause binds: {:?}",
            bindings(&parsed)
        );
        let declaration = import_declaration(&parsed);
        assert!(
            declaration.is_lazy(),
            "{name}: the modifier is still marked"
        );
        assert!(
            declaration.bindings().is_empty(),
            "{name}: the typed clause binds nothing"
        );
        assert!(
            parsed
                .module
                .items
                .iter()
                .any(|item| item.kind == following.0 && item.name.as_deref() == following.1),
            "{name}: the following declaration survives: {:?}",
            parsed
                .module
                .items
                .iter()
                .map(|item| (item.kind, item.name.as_deref()))
                .collect::<Vec<_>>()
        );
        let import = parsed
            .module
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Import)
            .expect("one import item");
        assert_eq!(import.name, None, "{name}: no outline name");
        assert!(
            import.import_names.is_empty(),
            "{name}: no outline import names"
        );
    }
}

#[test]
fn typescript_and_javascript_parses_do_not_get_the_arkts_modifier() {
    for config in [ParseConfig::typescript(), ParseConfig::javascript()] {
        for source in [
            "import lazy from './mod';\n",
            "import lazy, { x } from './mod';\n",
        ] {
            let parsed = parse_with_config(source, config);
            assert!(
                parsed.errors.is_empty(),
                "{source:?}: ordinary clause: {:?}",
                parsed.errors
            );
            assert_eq!(parsed.green.text(), source);
            assert_eq!(lazy_marker_count(&parsed), 0);
            assert!(!import_declaration(&parsed).is_lazy());
            assert_eq!(bindings(&parsed)[0], "lazy:Default");
        }

        // The same tokens that are a lazy modifier in ArkTS stay on the
        // baseline TS/JS path: this layer does not turn an invalid TypeScript
        // clause into an ArkTS one. The outline keeps both baseline names.
        let source = "import lazy { x } from './mod';\n";
        let parsed = parse_with_config(source, config);
        assert_eq!(parsed.green.text(), source);
        assert_eq!(lazy_marker_count(&parsed), 0);
        assert!(!import_declaration(&parsed).is_lazy());
        let item = parsed
            .module
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Import)
            .expect("import item");
        assert_eq!(item.import_names, ["lazy", "x"]);
    }
}

#[test]
fn malformed_lazy_imports_report_and_keep_the_following_declaration() {
    for (name, source, expected_bindings, marker) in [
        (
            "lazy at a newline before export",
            "import lazy\nexport const use = 1;\n",
            vec!["lazy:Default"],
            0,
        ),
        (
            "lazy at a newline before function",
            "import lazy\nfunction f() {}\n",
            vec!["lazy:Default"],
            0,
        ),
        (
            "lazy named clause without from",
            "import lazy { Foo }\nconst use = 1;\n",
            vec!["Foo:Named(Foo)"],
            1,
        ),
        (
            "lazy named clause without specifier",
            "import lazy { Foo } from\nconst use = 1;\n",
            vec!["Foo:Named(Foo)"],
            1,
        ),
        (
            "lazy default without specifier",
            "import lazy Foo from\nconst use = 1;\n",
            vec!["Foo:Default"],
            1,
        ),
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        assert_eq!(parsed.green.text(), source, "{name}: lossless CST");
        assert!(
            has_malformed_import(&parsed),
            "{name}: the clause is diagnosed: {:?}",
            parsed.errors
        );
        assert_eq!(bindings(&parsed), expected_bindings, "{name}: bindings");
        assert_eq!(lazy_marker_count(&parsed), marker, "{name}: marker");
        let declaration = import_declaration(&parsed);
        assert_eq!(declaration.is_lazy(), marker == 1, "{name}: lazy marker");
        assert!(
            parsed
                .module
                .items
                .iter()
                .any(|item| item.kind == ItemKind::Const && item.name.as_deref() == Some("use"))
                || parsed.module.items.iter().any(|item| {
                    item.kind == ItemKind::Function && item.name.as_deref() == Some("f")
                }),
            "{name}: the following declaration survives: {:?}",
            parsed
                .module
                .items
                .iter()
                .map(|item| (item.kind, item.name.as_deref()))
                .collect::<Vec<_>>()
        );
    }

    // Truncated input still reconstructs and still reports; no recovery path
    // turns the incomplete clause into a clean import.
    for source in [
        "import lazy {\n",
        "import lazy {\nfoo",
        "import lazy * as\n",
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        assert_eq!(parsed.green.text(), source, "{source:?}: lossless CST");
        assert!(
            !parsed.errors.is_empty(),
            "{source:?}: reports a diagnostic"
        );
    }
}

#[test]
fn a_valid_lazy_import_does_not_consume_the_next_declaration() {
    let source = "import lazy { Foo } from './mod';\nconst use = Foo;\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(parsed.green.text(), source);
    assert_eq!(
        parsed
            .module
            .items
            .iter()
            .map(|item| (item.kind, item.name.as_deref()))
            .collect::<Vec<_>>(),
        [
            (ItemKind::Import, Some("Foo")),
            (ItemKind::Const, Some("use"))
        ]
    );
}
