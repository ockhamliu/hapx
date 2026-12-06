//! the scope binder binds an import clause's **local alias**.
//!
//! The clause table ([`crate::analysis::item_tree::ImportBinding`]) already
//! models every import form correctly — `binding` is the local alias,
//! `binding_range` its own token, `imported` the exported name. The binder used
//! to derive its `SymbolKind::Import` symbol from the syntax item instead: the
//! *imported* name (`anchor` for `import { anchor as renamed }`) over the whole
//! statement span, so a lookup for the local alias found nothing.
//!
//! These hermetic regressions pin, for every import form, the symbol's **name**
//! and **token range**, and that a use site of an alias resolves through the
//! binder ([`lookup_symbol`], the lexical lookup the navigation core and the
//! semantic-token classifier share).
//!
//! Coverage:
//! * success — default, unaliased named, aliased named, namespace, and
//!   type-only aliased clauses; a use site of each name;
//! * boundary — two bindings in one clause keep their own tokens; a local
//!   declaration shadows the alias for the uses inside its scope while the
//!   alias token itself still binds the import;
//! * failure — a clause with no binding table binds no name (fail closed);
//! * cleanup — a later clause's binding never lands on an earlier clause.

use arkts_lsp::analysis::scope::{Scope, bind_parsed, find_symbol, lookup_symbol};
use arkts_lsp::analysis::symbol::{Namespace, Symbol, SymbolKind};
use arkts_lsp::syntax::parse;
use arkts_lsp::text::{TextPosition, TextRange};
use arkts_lsp_test_support::coords::offset_of;

/// Parse `source` and bind it through the parsed-file entry point the request
/// pipeline uses.
fn bind(source: &str) -> Scope {
    bind_parsed(&parse(source))
}

/// The exact source text `range` covers.
fn text_of(source: &str, range: TextRange) -> &str {
    &source[usize::from(range.start())..usize::from(range.end())]
}

/// The binder symbol named `name`, with the bound names in the panic message.
fn symbol<'a>(scope: &'a Scope, source: &str, name: &str) -> &'a Symbol {
    find_symbol(scope, name).unwrap_or_else(|| {
        let names: Vec<&str> = scope.symbols.iter().map(|s| s.name.as_str()).collect();
        panic!("no binder symbol named {name:?} in {source:?}; bound: {names:?}")
    })
}

/// Assert that the single import symbol of `source` is named `name` and that
/// its `name_range` covers exactly the `occurrence`-th whole-word `name` token.
fn assert_import_binds(source: &str, name: &str, occurrence: usize) {
    let scope = bind(source);
    let symbol = symbol(&scope, source, name);
    assert_eq!(symbol.kind, SymbolKind::Import);
    let offset = offset_of(source, name, occurrence);
    let expected = TextRange::new(
        u32::try_from(offset).expect("offset fits u32").into(),
        u32::try_from(offset + name.len())
            .expect("offset fits u32")
            .into(),
    );
    assert_eq!(
        symbol.name_range,
        expected,
        "the import symbol's name range must be the {name:?} token, not the clause: {:?}",
        text_of(source, symbol.name_range)
    );
    assert_eq!(symbol.identity, symbol.name_range);
    assert_eq!(
        text_of(source, symbol.name_range),
        name,
        "the name range must spell the bound name"
    );
}

#[test]
fn default_import_binds_its_own_name_token() {
    let source = "import helper from './helpers';\n";
    let scope = bind(source);
    assert_eq!(scope.symbols.len(), 1);
    assert_import_binds(source, "helper", 0);
}

#[test]
fn unaliased_named_import_binds_the_name_token_not_the_clause() {
    let source = "import { anchor } from './helpers';\n";
    let scope = bind(source);
    assert_eq!(scope.symbols.len(), 1);
    assert_import_binds(source, "anchor", 0);
    // The clause item's own span is the whole statement; the symbol's must not
    // be (that was the pre- projection).
    let symbol = symbol(&scope, source, "anchor");
    assert_ne!(symbol.name_range, symbol.range);
}

#[test]
fn aliased_named_import_binds_the_local_alias_token() {
    let source = "import { anchor as renamed } from './helpers';\n";
    let scope = bind(source);
    assert_eq!(scope.symbols.len(), 1);
    assert_import_binds(source, "renamed", 0);
    // The imported name is not a binding of this file.
    assert!(
        find_symbol(&scope, "anchor").is_none(),
        "the imported name must not be bound in the importing file"
    );
}

#[test]
fn namespace_import_binds_the_namespace_alias_token() {
    let source = "import * as helpers from './helpers';\n";
    let scope = bind(source);
    assert_eq!(scope.symbols.len(), 1);
    assert_import_binds(source, "helpers", 0);
}

#[test]
fn type_only_aliased_import_binds_the_local_alias_token() {
    let source = "import type { anchor as renamed } from './helpers';\n";
    let scope = bind(source);
    assert_eq!(scope.symbols.len(), 1);
    assert_import_binds(source, "renamed", 0);
    assert!(find_symbol(&scope, "anchor").is_none());
}

#[test]
fn type_only_unaliased_import_binds_the_name_token() {
    let source = "import type { anchor } from './helpers';\n";
    let scope = bind(source);
    assert_eq!(scope.symbols.len(), 1);
    assert_import_binds(source, "anchor", 0);
}

#[test]
fn one_clause_binds_every_entry_to_its_own_token() {
    let source = "import { first, second as renamed, third } from './helpers';\n";
    let scope = bind(source);
    let names: Vec<&str> = scope.symbols.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["first", "renamed", "third"]);
    assert_import_binds(source, "first", 0);
    assert_import_binds(source, "renamed", 0);
    assert_import_binds(source, "third", 0);
}

#[test]
fn a_later_clause_does_not_borrow_an_earlier_clauses_binding() {
    let source = "import { anchor as renamed } from './a';\nimport { plain } from './b';\n";
    let scope = bind(source);
    let names: Vec<&str> = scope.symbols.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["renamed", "plain"]);
    assert_import_binds(source, "renamed", 0);
    assert_import_binds(source, "plain", 0);
    // The second clause's symbol carries the second clause's span only.
    let plain = symbol(&scope, source, "plain");
    assert_eq!(text_of(source, plain.range), "import { plain } from './b';");
}

#[test]
fn a_use_of_an_alias_resolves_through_the_binder() {
    let source = "import { anchor as renamed } from './helpers';\nconst x = renamed;\n";
    let scope = bind(source);
    let alias = symbol(&scope, source, "renamed");
    let at = offset_of(source, "renamed", 1);
    let found = lookup_symbol(
        &scope,
        TextPosition::from(u32::try_from(at).expect("offset fits u32")),
        "renamed",
        Namespace::Value,
    )
    .expect("the alias use site resolves through the binder");
    assert_eq!(found.kind, SymbolKind::Import);
    assert_eq!(found.name, "renamed");
    assert_eq!(found.name_range, alias.name_range);
    // A name the file does not bind still resolves to nothing.
    assert!(
        lookup_symbol(
            &scope,
            TextPosition::from(u32::try_from(at).expect("offset fits u32")),
            "anchor",
            Namespace::Value,
        )
        .is_none()
    );
}

#[test]
fn a_type_only_alias_use_resolves_in_type_space() {
    let source = "import type { Shape as Renamed } from './shapes';\nlet x: Renamed;\n";
    let scope = bind(source);
    let at = offset_of(source, "Renamed", 1);
    let position = TextPosition::from(u32::try_from(at).expect("offset fits u32"));
    let found = lookup_symbol(&scope, position, "Renamed", Namespace::Type)
        .expect("the type-only alias resolves in type space");
    assert_eq!(
        found.name_range,
        symbol(&scope, source, "Renamed").name_range
    );
}

#[test]
fn a_local_declaration_shadows_the_alias_for_its_own_uses() {
    // The parameter `renamed` owns the uses inside `f`; the module-scope alias
    // token is unaffected.
    let source = concat!(
        "import { anchor as renamed } from './helpers';\n",
        "function f(renamed: number): number { return renamed; }\n",
    );
    let scope = bind(source);
    let at = offset_of(source, "renamed", 2);
    let found = lookup_symbol(
        &scope,
        TextPosition::from(u32::try_from(at).expect("offset fits u32")),
        "renamed",
        Namespace::Value,
    )
    .expect("the parameter binds its own use");
    assert_eq!(found.kind, SymbolKind::Parameter);
}

#[test]
fn an_import_without_a_clause_table_binds_nothing() {
    // Fail closed: `bind_module` without the clause table binds no import name
    // rather than the item's imported-name projection. The fixture also holds
    // an ordinary module declaration, so "nothing bound" cannot be satisfied
    // by a binder that gives up on the whole module: the declaration must
    // still be there, and neither the imported name nor the local alias may be
    // invented.
    use arkts_lsp::analysis::scope::bind_module;
    let source = "import { anchor as renamed } from './helpers';\nconst kept = 1;\n";
    let scope = bind_module(&parse(source), &[]);
    assert_eq!(
        scope.symbols.len(),
        1,
        "the module declaration stays bound; the clause table only decides the import",
    );
    let kept = symbol(&scope, source, "kept");
    assert_eq!(kept.kind, SymbolKind::Const);
    assert_eq!(text_of(source, kept.name_range), "kept");
    for wrong in ["anchor", "renamed"] {
        assert!(
            find_symbol(&scope, wrong).is_none(),
            "the imported-name projection must be refused in both directions: {wrong:?} is not \
             bound; scope symbols: {:?}",
            scope.symbols.iter().map(|s| &s.name).collect::<Vec<_>>()
        );
    }
}
