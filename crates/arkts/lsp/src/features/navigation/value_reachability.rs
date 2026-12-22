//! Whether a declaration, a member's owning body, or a container member can be
//! **reached from another file** — the export-edge question the fail-closed
//! rename rule asks (`R0-MEMBER-EXPORTED-BODY-NEEDS-TABLE`,
//! `R0-QUALIFIED-MEMBER-CROSS-FILE-USE`).
//!
//! [`Navigation::declaration_reachable_from_another_file`] is the identity
//! question: does an export row of the declaring module **source** the
//! declaration? [`Navigation::member_body_reachable_from_another_file`] asks it
//! of a member's owning type body, and
//! [`Navigation::container_member_reachable_from_another_file`] of a namespace
//! or enum member through the container that publishes it.
//! [`Navigation::type_body_reachable_from_another_file`] is the body-side walk
//! those two share.
//!
//! This is deliberately **not** the value-export *route* of
//! [`value_export`](super::value_export): a route is the shape-level refusal
//! for a value binding the scan can never enumerate, while reachability is the
//! table's question — whether a written import can bind the declaration at all
//! ( keeps the two apart).
//!
//! Depends on: [`model`](super::model), [`declaration_lookup`](super::declaration_lookup),
//! [`value_export`](super::value_export).
use super::{
    AnchorTarget, Navigation,
    containers::module_scope_identity,
    containers::{container_member, containers},
    declaration_lookup::{declaring_name, member_declaration},
};
use crate::analysis::item_tree::ExportSource;
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::symbol::Symbol;
use crate::text::TextRange;
use std::sync::Arc;

impl<'a> Navigation<'a> {
    /// Whether a file other than `path` can bind the declaration the anchor's
    /// identity leads: whether an export row of `path` **sources that
    /// declaration**.
    ///
    /// The edge is identity, not spelling. An export clause names a
    /// declaration, and the item tree records which declaration each row
    /// sources ([`ExportSource::Local`]), so the only spelling-free question is
    /// whether one of those declarations is the anchor's:
    ///
    /// * the row sources the anchor's own item — `export const x`,
    ///   `export { x }`, `export { x as y }`, `export default class x`,
    ///   `export { x as default }`, an overload group's row;
    /// * the row sources a **same-scope declaration of the same binding**,
    ///   which the `var` merge records as a second item while the scope model
    ///   canonicalizes both to one identity: in `var x = 1; export var x = 2;`
    ///   the export row sources the second declarator and the first `x`
    ///   resolves to the same identity (gap plan §9.21 F6: the merge does not
    ///   canonicalize the items).
    ///
    /// A declaration no export row sources is invisible to importers whatever
    /// it is called, so it answers `false` and its rename stays in-file on an
    /// incomplete table: a body-local binding, a parameter and a member (no
    /// top-level item at all), a declaration whose name an export row merely
    /// *spells* while sourcing another declaration (`export { other as x }`
    /// next to a local `x`), and the two expression spellings
    /// `export default <expression>` / `export = <expression>` (a nameless item
    /// or no row at all — renaming `x` in `const x = 1; export default x;`
    /// leaves `import d from './a'` working).
    ///
    /// A declaration file the graph cannot load fails closed (`true`): an
    /// unreadable file is not evidence of anything.
    ///
    /// # A `type`-modified row deliberately counts
    ///
    /// `entry.type_only` is **not** consulted. The
    /// catalog narrows such a row to the declaration's type meaning, but the
    /// *resolver* a written import goes through
    /// ([`ModuleGraph::resolve_export`](crate::analysis::module_graph::ModuleGraph::resolve_export),
    /// reading the same `tree.exports` without the modifier) still follows it: an
    /// importer that spells `import { x } from './lib'` binds the value-only
    /// declaration behind `export type { x }` and keeps its spelling. This
    /// predicate is the refusal that protects that spelling, so honouring the
    /// modifier here would answer `false` for a declaration another file really
    /// does bind and would let a member rename leave that file stale. The
    /// narrowing and the refusal answer different questions — "which clause may
    /// be offered" versus "which declaration does a written clause reach" — and
    /// only the catalog's question consumes the row's modifier.
    ///
    /// The written-binding evidence is pinned by
    /// `tests/resolution/type_only_import.rs::a_written_binding_still_resolves_through_a_type_only_row`,
    /// and the refusal it justifies by the `export type` row of
    /// `tests/analysis/member_value_export_safety.rs`'s value-export table.
    pub(super) fn declaration_reachable_from_another_file(
        &self,
        path: &std::path::Path,
        name_range: TextRange,
    ) -> bool {
        let Some(declaring) = self.graph.load(path) else {
            return true;
        };
        // A **top-level** package member is visible to every other module of
        // its package without an export row; the table may hold a sibling this
        // snapshot never loaded, so a cross-file rename must fail closed on an
        // incomplete table exactly like an exported declaration. A function-
        // or block-local binding in a package module has no such visibility
        // (and an object-literal property has no module-scope item at all), so
        // the exemption is keyed to the file's own top-level item table rather
        // than the mere presence of a header.
        if declaring.tree.package.is_some()
            && declaring
                .tree
                .items
                .iter()
                .any(|item| item.name_range == name_range)
        {
            return true;
        }
        if declaring.tree.exports.iter().any(|entry| {
            // A declaration row and a `export default <identifier>` reference
            // both name this file's declaration. The latter publishes the fixed
            // name `default`, yet a default importer binds the referenced
            // declaration and this layer renames that importer's local spelling
            // with it, so the reference is an export edge for rename exactly
            // like a `Local` row.
            let id = match &entry.source {
                ExportSource::Local(id) | ExportSource::DefaultReference(id) => *id,
                _ => return false,
            };
            let Some(item) = declaring.tree.get(id) else {
                return false;
            };
            if item.name_range == name_range {
                return true;
            }
            // The later declarator of a merged group: resolving its own name
            // token the way a use site would yields the anchor's identity.
            let Some(name) = item.name.as_deref() else {
                return false;
            };
            matches!(
                self.anchor_target(&declaring, name, item.name_range.start()),
                Some(AnchorTarget::Local {
                    name_range: identity,
                    ..
                }) if identity == name_range
            )
        }) {
            return true;
        }
        // Conservative residue, kept fail-closed for one shape the identity
        // edge above cannot release: a **module-scope** declaration whose name
        // an export row publishes as its exported name while sourcing another
        // declaration (`const x = 1; const other = 2; export { other as x };`).
        // The clause's `x` token is an occurrence of any same-named module-scope
        // declaration in the occurrence model, so answering that rename would
        // rewrite the exported name — the `R0-EXPORT-ALIAS-RENAME` family, not
        // a spelling question about *this* declaration. Only module-scope
        // declarations can be named by an export clause at all, which is what
        // keeps a body-local binding, a parameter and a member out of this
        // guard.
        if !module_scope_identity(&declaring, name_range) {
            return false;
        }
        let Some(name) = declaring_name(&declaring, name_range) else {
            return false;
        };
        declaring
            .tree
            .exports
            .iter()
            .any(|entry| entry.exported == name)
    }

    /// Whether the anchor is a **type-body member whose owning type body is
    /// itself reachable from another file** — the member case of the export
    /// edge above (`R0-MEMBER-EXPORTED-BODY-NEEDS-TABLE`).
    ///
    /// A member has no module-scope item, so
    /// [`Self::declaration_reachable_from_another_file`] answers `false` for it
    /// whatever body it belongs to: the *body* is what an importer binds
    /// (`import { Box } from './lib'`), and the member is reached through that
    /// binding's receiver (`new Box().run()` in the importer). The question is
    /// therefore about the owning body — can another file form a binding to
    /// it? — and a body no export path publishes leaves the member local along
    /// this edge (a module exporting a **value** of the body's type is the
    /// other route, read by [`Self::member_value_export_route`] as a refusal).
    ///
    /// That question is exactly the occurrence scan's precondition, not an
    /// approximation of it: [`Self::member_uses_in_other_files`] skips every
    /// candidate file whose [`Self::class_bindings`] is empty, and a non-empty
    /// binding set needs an import of the declaring module that resolves —
    /// directly, through a re-export chain, or as a namespace alias — to this
    /// very body. So "{a closed file} can bind this type body" and "{a closed
    /// file} can contribute a stale spelling of this member" are one condition,
    /// and answering `true` here is what keeps the enumeration from rewriting
    /// the declaring body while a closed importer keeps the old spelling (the
    /// defect r551 then reports as TS2339 on that importer).
    ///
    /// One condition **for the type-side routes**: the scan follows an importer
    /// that names the body, and an importer can reach a member without naming
    /// it when the declaring module exports a **value** of the body's type
    /// (`export const box = new Box()` then `box.run()`). That route is not a
    /// publication path of the body, so it is read by
    /// [`Self::member_value_export_route`] instead — a refusal in every table
    /// state, because the scan cannot enumerate what it cannot name
    /// (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`).
    ///
    /// `true` when the declaring file cannot be loaded, for the reason
    /// [`Self::declaration_reachable_from_another_file`] states: an unreadable
    /// file is not evidence of anything. `false` for every anchor that is not a
    /// member, which leaves the module-scope shapes on the first disjunct.
    pub(super) fn member_body_reachable_from_another_file(
        &self,
        path: &std::path::Path,
        name_range: TextRange,
    ) -> bool {
        let Some(declaring) = self.graph.load(path) else {
            return true;
        };
        let Some((member, body)) = member_declaration(&declaring, name_range) else {
            return false;
        };
        self.type_body_reachable_from_another_file(&declaring, body)
            || !self
                .exported_value_of_type_body(&declaring, member, body)
                .is_empty()
            || self
                .export_assignment_of_type_body(&declaring, member, body)
                .is_some()
    }

    /// Whether the **container member** at `name_range` — a namespace's or
    /// enum's child — can be spelled from another file, so that a rename of it
    /// needs the whole file table (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`): the
    /// member itself names no importable binding, but its **container** does
    /// (`export namespace NS { export const v }` is reached as `NS.v` through
    /// `import { NS }`), and a container nested in an exported container is
    /// reached through that parent. The walk ascends [`containers`] exactly as
    /// [`Self::type_body_reachable_from_another_file`] does, so a nested
    /// namespace's member takes the outer namespace's export edge.
    ///
    /// `true` when the declaring file cannot be loaded: the caller then fails
    /// closed. `false` for every declaration no scope container owns, which
    /// leaves the type-body member edge
    /// ([`Self::member_body_reachable_from_another_file`]) to answer for those.
    pub(super) fn container_member_reachable_from_another_file(
        &self,
        path: &std::path::Path,
        name_range: TextRange,
    ) -> bool {
        let Some(declaring) = self.graph.load(path) else {
            return true;
        };
        let Some((container, _)) = container_member(&declaring, name_range) else {
            return false;
        };
        let mut current = container;
        let mut seen = Vec::new();
        loop {
            if self.declaration_reachable_from_another_file(&declaring.path, current.name_range) {
                return true;
            }
            // A container that owns a child of its own identity would be its own
            // parent and spin; no shape produces one today, and no walk should
            // depend on that.
            if seen.contains(&current.identity) {
                return false;
            }
            seen.push(current.identity);
            let Some(parent) = containers(&declaring).into_iter().find(|candidate| {
                candidate
                    .children
                    .iter()
                    .any(|child| child.identity == current.identity)
            }) else {
                return false;
            };
            current = parent;
        }
    }

    /// Whether some export path of `declaring` publishes the type body `body`,
    /// so that a file other than `declaring` could bind it: the three ways an
    /// import can name a type body, each one a row (or a chain of rows) of that
    /// module's export table.
    ///
    /// * the **body's own export row** — `export class Box`, `export { Box }`,
    ///   `export { Box as Widget }`, `export default class Box`, an overload or
    ///   `var` merge ([`Self::declaration_reachable_from_another_file`] is the
    ///   identity question, so every spelling of the same declaration counts);
    /// * a **declarator that holds the body as a class expression** —
    ///   `export const C = class { … }` is bound by `import { C }` even though
    ///   the body has no name of its own
    ///   ([`Self::declaration_holds_class_expression`], the same proof
    ///   [`Self::class_bindings`] uses for the receiver edge);
    /// * an **exported container above it** — a class nested in an exported
    ///   namespace is bound through that namespace (`import { NS }` /
    ///   `import * as ns`, then `new NS.Box()`), and the body need not be
    ///   exported by its own namespace for the module's export table to publish
    ///   the chain: `export namespace NS { class Box { … } }` is reachable
    ///   through `NS` all the same. The walk ascends
    ///   [`containers`], which is parents-before-children source order, until a
    ///   container is export-reachable or the chain ends at a top-level
    ///   declaration no container owns.
    ///
    /// Out of reach, and therefore still answered local by the caller: a body
    /// reached only through a **re-export of the declaring module's namespace
    /// by a third file** (`export * from './lib'` in a barrel that the importer
    /// binds) — the walk reads this file's own export rows, and a barrel's rows
    /// name the barrel. That shape is the same conservative residue the
    /// module-scope edge has always had; the table being incomplete is what
    /// makes it unproven, and the preload is where it is answered.
    fn type_body_reachable_from_another_file(
        &self,
        declaring: &Arc<LoadedModule>,
        body: &Symbol,
    ) -> bool {
        if self.declaration_reachable_from_another_file(&declaring.path, body.name_range) {
            return true;
        }
        if declaring.tree.exports.iter().any(|entry| {
            matches!(
                self.graph.resolve_export(&declaring.path, &entry.exported),
                Some(resolved)
                    if resolved.path == declaring.path
                        && self.declaration_holds_class_expression(declaring, &resolved, body)
            )
        }) {
            return true;
        }
        let mut current = body;
        let mut seen = Vec::new();
        while let Some(container) = containers(declaring).into_iter().find(|candidate| {
            candidate
                .children
                .iter()
                .any(|child| child.identity == current.identity)
        }) {
            // A container's children decide the next step; a symbol that owns a
            // child of its own identity would otherwise be its own parent and
            // spin, which no shape produces today and no walk should depend on.
            if seen.contains(&container.identity) {
                break;
            }
            seen.push(container.identity);
            if self.declaration_reachable_from_another_file(&declaring.path, container.name_range) {
                return true;
            }
            current = container;
        }
        false
    }
}
