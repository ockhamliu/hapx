//! DefMap (ra-architecture §3.3, gap plan task N3): the per-module symbol
//! table over one file's [`ItemTree`].
//!
//! A [`DefMap`] partitions the ItemTree's top-level declarations into the
//! value/type/namespace meaning spaces ([`Space`]) and resolves same-name
//! coexistence with the verified TypeScript-style merging subset. Every
//! rule below was probed against the real DevEco `26.0.0.821` customized
//! TypeScript `4.9.5-h1.AllScenario.devecostudio.r578` (ETS script kind,
//! ESNext module) with `ts.createProgram` + `getSemanticDiagnostics`; a
//! duplicate/redeclare/merge-specific error counts as a conflict, a clean
//! result as a merge:
//!
//! * **value space** — `function` overloads merge; `var` merges only with
//!   `var`; a namespace merges with another namespace, with an enum, with a
//!   struct, and with a `function`/`class` declared **before** it; enums
//!   merge with enums;
//! * **type space** — interfaces merge; an interface merges with a class or
//!   a struct; enums merge with enums. A type alias never merges with an
//!   interface/class/struct (TS 2300), and an enum only merges with a
//!   namespace or another enum (TS 2567);
//! * **namespace space** — namespaces merge with namespaces and enums, and
//!   enums merge with enums.
//!
//! The conflicts the probe confirmed and that stay flagged:
//!
//! * `namespace` declared **before** a `function`/`class` (TS 2434, "A
//!   namespace declaration cannot be located prior to a class or function
//!   with which it is merged") — the reverse order is silent, so the pair
//!   is order-sensitive;
//! * `function` + `var` in either order (TS 2300; unlike standard
//!   TypeScript, DevEco does not merge them);
//! * `namespace` + `var`/`let`/`const` in either order (TS 2300/2451);
//! * `struct` + `struct`, `struct` + `class`, `struct` + `type`, `struct` +
//!   `const`, `enum` + `class`/`interface`/`struct`/`var`, `class` + `type`.
//!
//! Any other same-name pair in one space is a [`MergeConflict`]: the first
//! declaration stays the canonical group and the later one is flagged.
//! Conflicts only affect resolution; binder diagnostics are the binder's own
//! layer and stay untouched.
//!
//! `export = <expr>` is a reference-parser-valid `ExportAssignment` (probe:
//! no parse diagnostics) that the ESNext checker rejects with TS 1203. It
//! declares no name, so it takes no part in merging; the Rust outline parser
//! still reports `ExpressionExpected` at the `=` — a syntax follow-up
//! recorded in the N3 handoff, not a merging rule.
//!
//! Cross-file use-site binding:
//! [`ModuleGraph::resolve_binding_def`](crate::analysis::module_graph::ModuleGraph::resolve_binding_def)
//! resolves import bindings through export chains with a visited guard, so
//! circular imports terminate, and surfaces the target as a
//! (file, [`LocalId`]) pair via the ItemTree source map.
//!
//! Binder bridge (task N3): [`link_scopes`] annotates every function-body
//! [`Scope`] with the [`LocalId`] of the ItemTree declaration that owns it
//! (the `DefWithBodyId` precursor the N4 body queries key on). The module
//! top level is driven by the DefMap tables themselves; member scopes (the
//! document-symbol projection on [`crate::analysis::symbol::Symbol`]) are
//! not yet linked — the remaining migration headroom.

use std::collections::HashMap;

use crate::analysis::item_tree::{ItemTree, LocalId, SymbolSpaces};
use crate::analysis::query::{QueryCounters, QueryKind};
use crate::analysis::scope::{Scope, ScopeKind};
use crate::syntax::ast::ItemKind;

/// A meaning space of the module's symbol table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Space {
    /// Values: functions, variables, classes, enums, namespaces.
    Value,
    /// Types: interfaces, type aliases, annotations, classes, structs, enums.
    Type,
    /// Namespaces: qualified-name containers.
    Namespace,
}

/// One name that re-declared a space without a legal merging shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConflict {
    pub name: String,
    pub space: Space,
    /// The later declaration that conflicted with the canonical group.
    pub id: LocalId,
}

/// The per-module DefMap: three-space symbol tables over the ItemTree's
/// top-level declarations, with the legal merging subset applied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefMap {
    value: HashMap<String, Vec<LocalId>>,
    type_space: HashMap<String, Vec<LocalId>>,
    namespace: HashMap<String, Vec<LocalId>>,
    conflicts: Vec<MergeConflict>,
}

impl DefMap {
    /// Lower a module's ItemTree into its DefMap.
    pub fn lower(tree: &ItemTree) -> DefMap {
        DefMap::lower_inner(tree, None)
    }

    /// [`lower`](Self::lower) as one counted execution of
    /// [`QueryKind::DefMap`]: the snapshot-driven paths (the module-graph load
    /// and the body lowering) go through this form, so the counter reports
    /// the lowering that actually ran. Recording cannot change the map (see
    /// [`crate::analysis::query`]).
    pub fn lower_counted(tree: &ItemTree, counters: &QueryCounters) -> DefMap {
        DefMap::lower_inner(tree, Some(counters))
    }

    fn lower_inner(tree: &ItemTree, counters: Option<&QueryCounters>) -> DefMap {
        if let Some(counters) = counters {
            counters.record_execution(QueryKind::DefMap);
        }
        // The kinds of the already-recorded declarations, indexed by id
        // (lowering records them in id order, so the index is the id).
        let kinds: Vec<Option<ItemKind>> = tree.items.iter().map(|item| Some(item.kind)).collect();
        let mut map = DefMap::default();
        for item in &tree.items {
            let Some(name) = item.name.as_deref() else {
                continue;
            };
            if item.spaces.contains(SymbolSpaces::VALUE) {
                map.insert(Space::Value, name, item.id, item.kind, &kinds);
            }
            if item.spaces.contains(SymbolSpaces::TYPE) {
                map.insert(Space::Type, name, item.id, item.kind, &kinds);
            }
            if item.spaces.contains(SymbolSpaces::NAMESPACE) {
                map.insert(Space::Namespace, name, item.id, item.kind, &kinds);
            }
        }
        map
    }

    /// The merged declaration group of `name` in `space` (source order).
    /// `None` when the name has no declaration in that space.
    pub fn lookup(&self, space: Space, name: &str) -> Option<&[LocalId]> {
        let table = match space {
            Space::Value => &self.value,
            Space::Type => &self.type_space,
            Space::Namespace => &self.namespace,
        };
        table.get(name).map(|ids| ids.as_slice())
    }

    /// The spaces a name occupies in this module (union over the tables).
    pub fn spaces_of(&self, name: &str) -> SymbolSpaces {
        let mut spaces = SymbolSpaces::default();
        if self.value.contains_key(name) {
            spaces = spaces | SymbolSpaces::VALUE;
        }
        if self.type_space.contains_key(name) {
            spaces = spaces | SymbolSpaces::TYPE;
        }
        if self.namespace.contains_key(name) {
            spaces = spaces | SymbolSpaces::NAMESPACE;
        }
        spaces
    }

    /// Every redeclaration that had no legal merging shape.
    pub fn conflicts(&self) -> &[MergeConflict] {
        &self.conflicts
    }

    fn insert(
        &mut self,
        space: Space,
        name: &str,
        id: LocalId,
        kind: ItemKind,
        kinds: &[Option<ItemKind>],
    ) {
        let table = match space {
            Space::Value => &mut self.value,
            Space::Type => &mut self.type_space,
            Space::Namespace => &mut self.namespace,
        };
        let group = table.entry(name.to_string()).or_default();
        let merges = group.iter().all(|existing| {
            kinds
                .get(existing.index())
                .copied()
                .flatten()
                .is_some_and(|existing_kind| legal_merge(space, existing_kind, kind))
        });
        if merges {
            group.push(id);
        } else {
            self.conflicts.push(MergeConflict {
                name: name.to_string(),
                space,
                id,
            });
        }
    }
}

/// Whether `existing` and `incoming` legally share `space` (the verified
/// TypeScript-style merging subset; anything else conflicts). The pairs are
/// order-sensitive because the reference rejects a namespace declared before
/// the class/function it merges with (TS 2434).
fn legal_merge(space: Space, existing: ItemKind, incoming: ItemKind) -> bool {
    use ItemKind::*;
    match space {
        Space::Value => matches!(
            (existing, incoming),
            (Function, Function)
                | (Var, Var)
                | (Namespace, Namespace)
                | (Function, Namespace)
                | (Class, Namespace)
                | (Struct, Namespace)
                | (Namespace, Struct)
                | (Namespace, Enum)
                | (Enum, Namespace)
                | (Enum, Enum)
        ),
        Space::Type => matches!(
            (existing, incoming),
            (Interface, Interface)
                | (Interface, Class)
                | (Class, Interface)
                | (Interface, Struct)
                | (Struct, Interface)
                | (Enum, Enum)
        ),
        Space::Namespace => matches!(
            (existing, incoming),
            (Namespace, Namespace) | (Namespace, Enum) | (Enum, Namespace) | (Enum, Enum)
        ),
    }
}

/// Link the bound scope tree to the ItemTree: every function-body scope
/// records the [`LocalId`] of the declaration that owns it (matched by its
/// recorded [body span](Scope::body_range), so a scope whose lookup range
/// covers the signature as well still lands on the right declaration), and
/// body-level queries key on ItemTree identity instead of positions. The
/// module scope itself stays unowned (the DefMap covers it), and so do member
/// body scopes and arrow/function-expression bodies: the ItemTree records
/// top-level declarations only.
pub fn link_scopes(scope: &mut Scope, tree: &ItemTree) {
    if scope.kind == ScopeKind::FunctionBody {
        scope.owner = scope.body_range.and_then(|body| {
            tree.items
                .iter()
                .find(|item| item.body_range == Some(body))
                .map(|item| item.id)
        });
    }
    for child in &mut scope.child_scopes {
        link_scopes(child, tree);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::{ParseConfig, parse_with_config};

    fn map(source: &str) -> DefMap {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        DefMap::lower(&ItemTree::lower(&parsed))
    }

    #[test]
    fn empty_module_has_empty_tables() {
        let map = map("");
        assert_eq!(map.lookup(Space::Value, "x"), None);
        assert!(map.conflicts().is_empty());
    }

    #[test]
    fn struct_declarations_merge_with_interfaces() {
        // DevEco probe: `struct S` + `interface S` is silent, so the pair
        // merges in the type space (the struct stays the only value).
        let parsed = parse_with_config(
            "struct S { value: number }\ninterface S { x: number }",
            ParseConfig::arkts(),
        );
        let tree = ItemTree::lower(&parsed);
        let map = DefMap::lower(&tree);
        assert!(map.conflicts().is_empty(), "{:?}", map.conflicts());
        assert_eq!(map.lookup(Space::Type, "S").expect("type group").len(), 2);
        assert_eq!(map.lookup(Space::Value, "S").expect("value group").len(), 1);
        assert!(
            tree.find_by_name("S")
                .expect("struct entry")
                .spaces
                .contains(SymbolSpaces::VALUE | SymbolSpaces::TYPE)
        );
    }

    #[test]
    fn namespace_before_function_stays_a_conflict() {
        // DevEco probe: `namespace N` then `function N` is TS 2434; the
        // reverse order merges.
        let parse = |source: &str| {
            let parsed = parse_with_config(source, ParseConfig::arkts());
            DefMap::lower(&ItemTree::lower(&parsed))
        };
        let illegal = parse("namespace N { export const a = 1; }\nfunction N(): void {}\n");
        assert_eq!(illegal.conflicts().len(), 1);
        let legal = parse("function N(): void {}\nnamespace N { export const a = 1; }\n");
        assert!(legal.conflicts().is_empty(), "{:?}", legal.conflicts());
    }
}
