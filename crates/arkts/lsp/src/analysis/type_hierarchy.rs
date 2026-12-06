//! Type hierarchy facts: the nominal heritage edges behind
//! `textDocument/prepareTypeHierarchy`, `typeHierarchy/supertypes` and
//! `typeHierarchy/subtypes`.
//!
//! The query reuses the one heritage model the semantic-navigation work
//! already reads: a [`SurfaceDecl`] is the declaration identity, and
//! [`SdkSurface::heritage_of`] is the declaration's `extends`/`implements`
//! reading. No second parser, alias resolver or structural-similarity
//! heuristic exists here.
//!
//! # What counts as a hierarchy edge
//!
//! * **Supertypes** are the written heritage entries of the declaration's own
//!   clause. A base must be a [`SurfaceType::Name`] that resolves through the
//!   module graph (import aliases and re-exports included) to exactly one
//!   type-body declaration. A union, intersection, function, object, parameter
//!   or opaque base is not a nominal heritage edge, and a name that resolves to
//!   more than one distinct body is ambiguous: the query refuses either instead
//!   of guessing a shape or picking a candidate.
//! * **Subtypes** are the direct reverse edges of the snapshot's
//!   [`ImplementationIndex`]. That index is built once per revision and records
//!   only edges the project surface proves; an incomplete project table makes
//!   the whole answer unavailable rather than a shorter, successful-looking
//!   set.
//!
//! Both answers are one level deep. LSP defines supertypes/subtypes as the
//! immediate neighbours and the client walks the chain with its own visited
//! set, so a cyclic declaration graph is bounded by that walk and the server
//! never recurses. Every list is deduplicated and sorted by declaration
//! identity.
//!
//! SDK declaration files are read-only inputs: their declarations participate
//! as bases and as roots (the project's implementors are the reverse edges),
//! but the reverse index enumerates project source owners only, exactly like
//! `textDocument/implementation`.

use std::collections::HashSet;

use crate::analysis::navigation::{self, DeclId};
use crate::analysis::sdk_surface::{SurfaceDecl, SurfaceType};
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::syntax::ast::ItemKind;

/// Whether `kind` can be the root of a type hierarchy: a nominal class,
/// struct, interface or annotation body.
///
/// A type alias, enum, namespace or value declaration is not a nominal type
/// body; `prepareTypeHierarchy` answers nothing for it instead of resolving a
/// structural shape.
pub fn is_type_hierarchy_type(kind: ItemKind) -> bool {
    navigation::is_type_body(kind)
}

/// The answer of one type-hierarchy edge query.
#[derive(Debug, Clone)]
pub enum TypeHierarchyOutcome {
    /// The direct neighbours, stable and deduplicated.
    Items(Vec<SurfaceDecl>),
    /// The edges could not be proven complete. The handler maps this to the
    /// protocol's `RequestFailed`; a silently short list would be a false
    /// success.
    Unavailable(String),
}

/// The direct supertypes of `declaration`.
///
/// Every written heritage entry must resolve to a nominal type body. A base
/// that cannot be resolved, or that is not a nominal name, refuses the whole
/// answer: the declaration's own clause is then not fully readable, and a
/// shorter list would misdescribe the type.
pub fn direct_supertypes(
    snapshot: &AnalysisSnapshot,
    semantics: &Semantics<'_, '_>,
    declaration: &SurfaceDecl,
) -> TypeHierarchyOutcome {
    if snapshot.cancelled() {
        return TypeHierarchyOutcome::Unavailable("type hierarchy query was cancelled".to_string());
    }
    if !is_type_hierarchy_type(declaration.kind) {
        return TypeHierarchyOutcome::Items(Vec::new());
    }
    let surface = semantics.surface();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for heritage in surface.heritage_of(declaration) {
        let SurfaceType::Name { path, .. } = &heritage.written else {
            return TypeHierarchyOutcome::Unavailable(format!(
                "the heritage base of `{}` is not a nominal type name: {}",
                declaration.name.as_deref().unwrap_or("<anonymous>"),
                heritage.written.display()
            ));
        };
        let name = path.join(".");
        // Resolve this written base to **one** nominal body. More than one
        // distinct declaration is an ambiguity, not a hierarchy edge: returning
        // every candidate would invent a base set the source does not prove.
        let mut candidates = Vec::new();
        let mut candidate_ids = HashSet::new();
        for candidate in surface.resolve_group_in(&declaration.module, &name) {
            if candidate.module_surface || !is_type_hierarchy_type(candidate.kind) {
                continue;
            }
            if candidate_ids.insert(DeclId::of(&candidate)) {
                candidates.push(candidate);
            }
        }
        match candidates.len() {
            0 => {
                return TypeHierarchyOutcome::Unavailable(format!(
                    "the heritage base `{name}` of `{}` does not resolve to a nominal type declaration",
                    declaration.name.as_deref().unwrap_or("<anonymous>")
                ));
            }
            1 => {
                let candidate = candidates.remove(0);
                if seen.insert(DeclId::of(&candidate)) {
                    out.push(candidate);
                }
            }
            count => {
                return TypeHierarchyOutcome::Unavailable(format!(
                    "the heritage base `{name}` of `{}` is ambiguous: it resolves to {count} nominal declarations",
                    declaration.name.as_deref().unwrap_or("<anonymous>")
                ));
            }
        }
    }
    sort_declarations(&mut out);
    TypeHierarchyOutcome::Items(out)
}

/// The direct subtypes of `declaration`, read from the snapshot's reverse
/// heritage index.
///
/// The index must prove the whole project table; otherwise this is
/// [`TypeHierarchyOutcome::Unavailable`] and the handler refuses the request.
/// The index is keyed by declaration identity, so the answer is one level and
/// a cycle in the source cannot make the query recurse.
pub fn direct_subtypes(
    snapshot: &AnalysisSnapshot,
    semantics: &Semantics<'_, '_>,
    declaration: &SurfaceDecl,
) -> TypeHierarchyOutcome {
    if snapshot.cancelled() {
        return TypeHierarchyOutcome::Unavailable("type hierarchy query was cancelled".to_string());
    }
    if !is_type_hierarchy_type(declaration.kind) {
        return TypeHierarchyOutcome::Items(Vec::new());
    }
    let index = snapshot.implementation_index(semantics);
    if !index.is_complete() {
        return TypeHierarchyOutcome::Unavailable(
            index
                .incomplete_reason()
                .unwrap_or_else(|| "type hierarchy index is incomplete".to_string()),
        );
    }
    let mut out: Vec<SurfaceDecl> = index
        .direct_subtypes(&DeclId::of(declaration))
        .into_iter()
        .cloned()
        .collect();
    sort_declarations(&mut out);
    TypeHierarchyOutcome::Items(out)
}

/// Stable declaration order `(module path, name start, name end)`.
fn sort_declarations(declarations: &mut [SurfaceDecl]) {
    declarations.sort_by(|a, b| {
        a.module
            .path
            .cmp(&b.module.path)
            .then_with(|| a.name_range.start().cmp(&b.name_range.start()))
            .then_with(|| a.name_range.end().cmp(&b.name_range.end()))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_nominal_type_bodies_are_hierarchy_roots() {
        assert!(is_type_hierarchy_type(ItemKind::Class));
        assert!(is_type_hierarchy_type(ItemKind::Struct));
        assert!(is_type_hierarchy_type(ItemKind::Interface));
        assert!(is_type_hierarchy_type(ItemKind::Annotation));
        assert!(!is_type_hierarchy_type(ItemKind::TypeAlias));
        assert!(!is_type_hierarchy_type(ItemKind::Enum));
        assert!(!is_type_hierarchy_type(ItemKind::Namespace));
        assert!(!is_type_hierarchy_type(ItemKind::Function));
    }
}
