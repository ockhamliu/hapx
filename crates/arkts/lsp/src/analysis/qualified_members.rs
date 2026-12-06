//! The module-graph adapter behind the qualified-member rule (TS 2694, issue
//!
//! [`crate::analysis::ty::diagnostics::qualified`] is a pure function of one
//! file's lowering and its bound scope, so it can answer a **local** namespace
//! and nothing else. The container an **import binding** names lives behind the
//! module graph and the snapshot, which this module owns: it implements the
//! rule's [`QualifiedMemberResolver`] port over the declaration-driven surface
//! ([`SdkSurface`]), which is the crate's one resolver from a written name to a
//! declaration and its members — the same one completion, hover and inference
//! read, so the diagnostic and the editor's own member list cannot disagree.
//!
//! # What a container is, and what this adapter refuses
//!
//! The rule asks about a written dotted `container` path and one `member`. This
//! adapter resolves the path through
//! [`SdkSurface::resolve_group_in`], which walks a dotted name segment by
//! segment — an import binding, then the members it names — so a nested
//! container (`window.WindowStage`) is read against the declaration the written
//! path actually names, never a string lookup.
//!
//! Three refusals keep the answer conservative, and every one of them is
//! [`MemberPresence::Unknown`] rather than a guess:
//!
//! * **the container does not resolve** — an unresolved specifier, a missing
//!   SDK, an unloaded file: nothing is known about its members;
//! * **the container is not namespace-like** — a class, an interface, a value
//!   binding. The rule's message is the reference's 2694 ("Namespace 'X' has no
//!   exported member 'Y'"); a member missing off a class is a different code,
//!   so the head's own declaration kind decides whether the question is this
//!   rule's at all;
//! * **the member list is not provably complete** — see
//!   [`name_set_complete`], which separates the degradations that can hide a
//!   member *name* from the ones that only leave a member's *type* unread.
//!
//! # Cost
//!
//! Nothing is built until the rule actually asks: the adapter holds the
//! checked file's path, a lazily created module graph and a module-text memo,
//! and a file whose qualified names all have local heads — or no qualified name
//! at all — never touches the module graph. The declaration modules a real
//! question reads are memoized on the surface's [`ModuleCache`], shared across
//! every question of one request.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;

use crate::analysis::module_graph::{LoadedModule, ModuleGraph};
use crate::analysis::sdk_surface::{
    Degradation, MemberSurface, ModuleCache, SdkSurface, SurfaceDecl,
};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::ty::diagnostics::qualified::{MemberPresence, QualifiedMemberResolver};
use crate::syntax::ast::ItemKind;

/// The [`QualifiedMemberResolver`] over one checked file: the snapshot, the
/// file's path, and the graph/memo the answers are read through.
pub struct ImportedQualifiedMembers<'a> {
    snapshot: &'a AnalysisSnapshot,
    /// The checked file, whose import bindings the head resolves through.
    path: PathBuf,
    /// The module graph, built on the first question rather than at
    /// construction: the graph's package scan is only worth paying for a file
    /// that really names an imported container.
    graph: RefCell<Option<ModuleGraph<'a>>>,
    /// The parsed declaration modules every answer of this request reads
    /// through, so one namespace is read once however many segments ask about
    /// it.
    modules: ModuleCache,
}

impl<'a> ImportedQualifiedMembers<'a> {
    /// The adapter over the file `path` of `snapshot`.
    pub fn new(snapshot: &'a AnalysisSnapshot, path: PathBuf) -> ImportedQualifiedMembers<'a> {
        ImportedQualifiedMembers {
            snapshot,
            path,
            graph: RefCell::new(None),
            modules: ModuleCache::default(),
        }
    }

    /// One answer, read through the surface of the (lazily built) graph.
    fn answer(
        &self,
        question: impl FnOnce(&SdkSurface<'_, '_>, &Arc<LoadedModule>) -> MemberPresence,
    ) -> MemberPresence {
        let mut slot = self.graph.borrow_mut();
        let graph = slot.get_or_insert_with(|| ModuleGraph::new(self.snapshot));
        let surface = SdkSurface::with_cache(self.snapshot, graph, self.modules.clone());
        let Some(module) = graph.load(&self.path) else {
            return MemberPresence::Unknown;
        };
        question(&surface, &module)
    }
}

impl QualifiedMemberResolver for ImportedQualifiedMembers<'_> {
    fn member(&self, container: &str, member: &str) -> MemberPresence {
        self.answer(|surface, module| {
            let declarations = surface.resolve_group_in(module, container);
            if declarations.is_empty() || !namespace_like(&declarations) {
                return MemberPresence::Unknown;
            }
            let module_surface = declarations
                .iter()
                .any(|declaration| declaration.module_surface);
            let members = surface.members_of_group(&declarations);
            match members.member(member) {
                Some(found) => match found.declaration.kind {
                    // The member is itself a container the rule may read the
                    // next segment against: a nested namespace, an enum, or the
                    // whole module a `import * as ns` binding names.
                    ItemKind::Namespace | ItemKind::Enum => MemberPresence::Container,
                    _ => MemberPresence::Opaque,
                },
                None if name_set_complete(&members, module_surface) => MemberPresence::Absent,
                None => MemberPresence::Unknown,
            }
        })
    }
}

/// Whether every declaration the written path resolved to is a container this
/// rule's message can be about: a namespace, an enum, or the whole module of an
/// `import * as ns` binding.
///
/// A name that resolves to a class, an interface or a value is *not* answered:
/// a member missing off one of those is the reference's 2713/2702 family, and
/// reporting the namespace message there would be a wrong code rather than a
/// missing one. Declaration merging (a namespace beside a function, say) keeps
/// the namespace's meaning, so any namespace-like site admits the question.
fn namespace_like(declarations: &[SurfaceDecl]) -> bool {
    declarations
        .iter()
        .any(|declaration| declaration.module_surface || is_container_kind(declaration.kind))
}

/// The declaration kinds whose members a qualified name may name.
fn is_container_kind(kind: ItemKind) -> bool {
    matches!(kind, ItemKind::Namespace | ItemKind::Enum)
}

/// Whether a resolved member list is complete **as a set of names**, which is
/// all [`MemberPresence::Absent`] claims.
///
/// A [`MemberSurface`] is `complete` only when every member's *type* was also
/// modelled; a name question does not need that, and demanding it would silence
/// every real namespace whose members mention a type the reader does not model.
/// The degradations are therefore split by what they can hide:
///
/// * [`Degradation::TypeParameter`] and [`Degradation::WrappedResult`] leave
///   the declaration's own member list untouched — the member is there, only
///   its type is unbound or wrapped — so a name question is still answered;
/// * [`Degradation::UnresolvedType`] is the ambiguity, and it is why the
///   caller passes `module_surface`: an unreadable *member type* hides no name,
///   while an export row of a **whole module** that failed to resolve hides an
///   export, so only the module-surface reading is refused;
/// * every other degradation ([`Degradation::UnresolvedBase`],
///   [`Degradation::HeritageCycle`], [`Degradation::TraversalBound`],
///   [`Degradation::MemberBound`], [`Degradation::GenericInstantiation`]) can
///   leave an inherited or bounded member out of the list, so each refuses the
///   answer.
fn name_set_complete(members: &MemberSurface, module_surface: bool) -> bool {
    members
        .degraded
        .iter()
        .all(|degradation| match degradation {
            Degradation::TypeParameter | Degradation::WrappedResult => true,
            Degradation::UnresolvedType => !module_surface,
            Degradation::UnresolvedBase
            | Degradation::HeritageCycle
            | Degradation::TraversalBound
            | Degradation::MemberBound
            | Degradation::GenericInstantiation => false,
        })
}
