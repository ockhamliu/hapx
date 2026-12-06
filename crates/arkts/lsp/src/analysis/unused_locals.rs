use std::collections::{BTreeMap, HashMap, HashSet};

use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::item_tree::{ExportSource, ItemTree};
use crate::analysis::namespace::NamespaceIndex;
use crate::analysis::scope::{Scope, ScopeKind, class_expression_bodies, lookup_symbol};
use crate::analysis::symbol::{Namespace, SymbolKind};
use crate::analysis::syntax_role::{for_each_reference, is_write_only_target};
use crate::syntax::{ParseOutput, ast::ItemKind};

pub(super) fn diagnostics(parsed: &ParseOutput, scope: &Scope, tree: &ItemTree) -> Vec<Diagnostic> {
    let green = &parsed.green;
    let is_module = parsed.module.items.iter().any(|item| {
        item.is_export
            || matches!(
                item.kind,
                ItemKind::Import | ItemKind::Export | ItemKind::ExportAssignment
            )
    });
    let mut exported = HashSet::new();
    if is_module {
        let identities: HashMap<_, _> = scope
            .symbols
            .iter()
            .map(|symbol| (symbol.name_range, symbol.identity))
            .collect();
        for entry in &tree.exports {
            if let ExportSource::Local(id) | ExportSource::DefaultReference(id) = entry.source
                && let Some(item) = tree.get(id)
                && let Some(identity) = identities.get(&item.name_range)
            {
                exported.insert(*identity);
            }
        }
        if let Some((name, range)) = &tree.export_assignment
            && let Some(symbol) = lookup_symbol(scope, range.start(), name, Namespace::Value)
        {
            exported.insert(symbol.identity);
        }
    }
    let mut unread = BTreeMap::new();
    let module_identities: HashSet<_> =
        scope.symbols.iter().map(|symbol| symbol.identity).collect();
    let class_expression_names: HashSet<_> = class_expression_bodies(&parsed.module)
        .into_iter()
        .map(|symbol| symbol.identity)
        .collect();
    let mut scopes = vec![scope];
    while let Some(scope) = scopes.pop() {
        scopes.extend(&scope.child_scopes);
        if scope.kind == ScopeKind::Module && !is_module {
            continue;
        }
        for symbol in &scope.symbols {
            if is_local_declaration(symbol.kind)
                && !class_expression_names.contains(&symbol.identity)
                && !symbol.name.starts_with('_')
                && !symbol.decorators.iter().any(|decorator| {
                    matches!(
                        (symbol.kind, decorator.as_str()),
                        (SymbolKind::Struct, "Entry")
                            | (
                                SymbolKind::Function,
                                "Extend" | "Styles" | "AnimatableExtend"
                            )
                    )
                })
                && (scope.kind != ScopeKind::Module || !exported.contains(&symbol.identity))
            {
                unread
                    .entry((symbol.identity.start(), symbol.identity.end()))
                    .or_insert(symbol);
            }
        }
    }
    if unread.is_empty() {
        return Vec::new();
    }
    let namespaces = NamespaceIndex::build(green);
    for_each_reference(green, &namespaces, |name, range| {
        let position = range.start();
        if let Some(symbol) =
            lookup_symbol(scope, position, name, namespaces.namespace_at(position))
            && unread.contains_key(&(symbol.identity.start(), symbol.identity.end()))
            && (module_identities.contains(&symbol.identity) || !is_write_only_target(green, range))
        {
            unread.remove(&(symbol.identity.start(), symbol.identity.end()));
        }
    });
    unread
        .into_values()
        .map(|symbol| {
            Diagnostic::new(
                DiagnosticCode::DeclarationUnusedLocal,
                Severity::Warning,
                symbol.name_range,
                format!("'{}' is declared but its value is never read.", symbol.name),
            )
        })
        .collect()
}

fn is_local_declaration(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Class
            | SymbolKind::Struct
            | SymbolKind::Interface
            | SymbolKind::TypeAlias
            | SymbolKind::Enum
            | SymbolKind::Const
            | SymbolKind::Let
            | SymbolKind::Var
            | SymbolKind::Function
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::scope::bind_parsed;

    fn diagnostics(source: &str) -> Vec<Diagnostic> {
        let parsed = crate::syntax::parse(source);
        let lowering = crate::analysis::query::LoweredFile::lower(&parsed);
        super::diagnostics(&parsed, &bind_parsed(&parsed), lowering.tree())
    }

    #[test]
    fn a_named_class_expression_binding_is_not_an_unused_local() {
        let source = "const C = class Named { m() { return 1; } };";
        assert!(
            diagnostics(source)
                .iter()
                .all(|diagnostic| diagnostic.code != DiagnosticCode::DeclarationUnusedLocal)
        );
    }

    #[test]
    fn reports_unread_and_write_only_locals_but_not_reads() {
        let source = "function run() {
          const unused = 1;
          let writeOnly = 2;
          const read = 3;
          writeOnly = 4;
          print(read);
        }";
        let found = diagnostics(source);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].code, DiagnosticCode::DeclarationUnusedLocal);
        assert!(found[0].message.starts_with("'unused' "));
        assert!(found[1].message.starts_with("'writeOnly' "));
    }

    #[test]
    fn module_scope_and_underscore_locals_are_left_to_their_own_rules() {
        let source = "const exported = 1;
        function run() { const _ignored = 1; }";
        assert!(diagnostics(source).is_empty());
    }

    #[test]
    fn module_exports_preserve_the_identity_of_their_local_targets() {
        let source = "export function direct() {}
            function renamed() {}
            export { renamed as alias };
            function preferred() {}
            export default preferred;
            function hidden() {}";
        let found = diagnostics(source);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].message.starts_with("'hidden' "));
        assert!(diagnostics("function chosen() {} export = chosen;").is_empty());
    }

    #[test]
    fn framework_entries_and_extension_functions_are_implicitly_used() {
        let source = "export {};
            @Entry @Component struct Page {}
            @Component struct Unused {}
            @Extend(Text) function style() {}";
        let found = diagnostics(source);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].message.starts_with("'Unused' "));
    }

    #[test]
    fn shadowed_reads_clear_only_the_binding_they_resolve_to() {
        let source = "function run() {
          const value = 1;
          print(value);
          { const value = 2; }
        }";
        let found = diagnostics(source);
        assert_eq!(found.len(), 1);
        assert!(found[0].message.starts_with("'value' "));
    }
}
