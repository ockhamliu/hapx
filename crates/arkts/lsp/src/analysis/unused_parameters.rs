// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, HashSet};

use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::namespace::NamespaceIndex;
use crate::analysis::scope::{Scope, lookup_symbol};
use crate::analysis::symbol::SymbolKind;
use crate::analysis::syntax_role::{for_each_reference, is_simple_assignment_target};
use crate::syntax::ast::Module;
use crate::syntax::green::GreenNode;

pub(super) fn diagnostics(green: &GreenNode, module: &Module, scope: &Scope) -> Vec<Diagnostic> {
    let mut eligible = HashSet::new();
    let mut items: Vec<_> = module.items.iter().collect();
    while let Some(item) = items.pop() {
        items.extend(&item.members);
        if item.body_range.is_none() {
            // Signature parameters describe a callable shape. Only a concrete
            // body can leave one unread, so bodyless overloads, interface
            // signatures and ambient methods never produce TS 6133.
            continue;
        }
        if let Some(signature) = &item.signature {
            for parameter in &signature.parameters {
                if parameter.visibility.is_some()
                    || parameter.is_readonly
                    || parameter.is_override
                    || !parameter.decorators.is_empty()
                {
                    continue;
                }
                eligible.extend(parameter.binding.name_range);
                eligible.extend(parameter.binding_targets.iter().map(|(_, range)| *range));
            }
        }
    }

    let mut unread = BTreeMap::new();
    let mut scopes = vec![scope];
    while let Some(scope) = scopes.pop() {
        scopes.extend(&scope.child_scopes);
        for symbol in &scope.symbols {
            if symbol.kind == SymbolKind::Parameter
                && eligible.contains(&symbol.name_range)
                && !symbol.name.starts_with('_')
            {
                unread.insert((symbol.identity.start(), symbol.identity.end()), symbol);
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
            && symbol.kind == SymbolKind::Parameter
            && unread.contains_key(&(symbol.identity.start(), symbol.identity.end()))
            && !is_simple_assignment_target(green, range)
        {
            unread.remove(&(symbol.identity.start(), symbol.identity.end()));
        }
    });
    unread
        .into_values()
        .map(|symbol| {
            Diagnostic::new(
                DiagnosticCode::DeclarationUnusedParameter,
                Severity::Warning,
                symbol.name_range,
                format!("'{}' is declared but its value is never read.", symbol.name),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::scope::bind_parsed;

    #[test]
    fn reports_unused_and_write_only_parameters_by_binding() {
        let source = "function run(unused: number, writeOnly: number, read: number,
             obj: { value: number }, _ignored: number, shadowed: number) {
            writeOnly = 1;
            read += 1;
            obj.value = 2;
            { let shadowed = 1; print(shadowed); }
        }";
        let parsed = crate::syntax::parse(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let found = diagnostics(&parsed.green, &parsed.module, &bind_parsed(&parsed));
        let names: Vec<_> = found
            .iter()
            .map(|d| {
                &source[u32::from(d.range.start()) as usize..u32::from(d.range.end()) as usize]
            })
            .collect();
        assert_eq!(names, ["unused", "writeOnly", "shadowed"]);
    }

    #[test]
    fn checks_callback_slots_and_default_value_reads() {
        let source = "function run(input: number, value: number = input) {
            const callback = (unused: number, used: number) => { print(used); };
            callback(value, 1);
        }";
        let parsed = crate::syntax::parse(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let found = diagnostics(&parsed.green, &parsed.module, &bind_parsed(&parsed));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].message.starts_with("'unused' "));
    }
    #[test]
    fn reports_unused_callback_arguments_in_an_arkui_component_call() {
        let source = "@Component struct Page { build() {
            Column() { ForEach([], (item: string, used: number) => { Text(used.toString()); }) }
        } }";
        let parsed = crate::syntax::parse(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let found = diagnostics(&parsed.green, &parsed.module, &bind_parsed(&parsed));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].message.starts_with("'item' "));
    }

    #[test]
    fn a_capture_in_an_extend_callback_is_a_read() {
        let source = "@Extend(Text) function onTextClick(func: Function) {
            .onClick(() => { func(); })
        }";
        let parsed = crate::syntax::parse(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let found = diagnostics(&parsed.green, &parsed.module, &bind_parsed(&parsed));
        assert!(found.is_empty(), "{found:?}");
    }
    #[test]
    fn after_body_attributes_keep_nested_callback_bindings() {
        let source = "@Component struct Page { build() {
            Column() { Text('x') }.onClick(() => {
                showDialog({onChange: (unused: string) => {}});
            })
        } }";
        let parsed = crate::syntax::parse(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let found = diagnostics(&parsed.green, &parsed.module, &bind_parsed(&parsed));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].message.starts_with("'unused' "));
    }

    #[test]
    fn bodyless_signature_parameters_are_never_unused() {
        let source = "\
function run(unused: number): void;
function run(value: number) { print(value); }
interface Handler {
  (unused: number): void;
  handle(value: number): void;
}
declare class Service {
  method(unused: number): void;
}
";
        let parsed = crate::syntax::parse(source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let found = diagnostics(&parsed.green, &parsed.module, &bind_parsed(&parsed));
        assert!(found.is_empty(), "{found:?}");
    }
}
