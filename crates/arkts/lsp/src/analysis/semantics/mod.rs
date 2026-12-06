//! The semantic facade: the one place a "what does this syntax name?" question
//! is answered from a snapshot.
//!
//! A [`Semantics`] borrows an [`AnalysisSnapshot`]; every question is answered
//! by the snapshot's existing owners — the parse entry, the binder rule, the
//! outline declaration tree, the declaration-driven surface and the module
//! graph — so the facade cannot become a parallel model. The value is cheap
//! (one borrow and one [`ModelVersion`]) and a consumer that asks two questions
//! gets its answers from the same generation.
//!
//! # Answers, not errors
//!
//! Queries return what the model can prove. A declaration question answers
//! [`DeclarationSet`], whose third case is [`Absent`] with a closed-set reason;
//! no query invents a "most likely" candidate when the model is incomplete or
//! the position is ambiguous. This is the fail-closed contract architecture §30
//! records, and it is why a consumer maps [`Absent`] to its own surface instead
//! of catching an error.
//!
//! # Generation identity
//!
//! The facade carries the snapshot's [`ModelVersion`]. Every handle it mints
//! records that version, and a handle asked of a facade from another version is
//! [`Absent::Stale`] rather than a range from text it no longer describes
//! ([`Semantics::revalidate`]). A site ([`DefSite`]) has no version of its own:
//! it is only meaningful together with the snapshot that produced it.
//!
//! # Cross-file answers
//!
//! Member, signature and type questions are answered by the declaration-driven
//! surface over the module graph (`analysis::sdk_surface`), which is the crate's
//! one resolver from a written name to a declaration, its members and their
//! signatures. The facade builds that graph on the first cross-file question
//! and shares its per-request module memo with every later question; it never
//! copies a member list or a type into a second store.
//!
//! # Dependency direction
//!
//! The facade lives in `analysis`, above the owners it composes and below
//! `features`. `features::navigation` keeps the **syntax-shape** questions
//! (token chains, caret context, occurrence enumeration) by design; the
//! semantic questions above are asked here (plan §3.1).

mod def;
mod members;
mod resolve;
mod scope;
mod signature;
mod source;

use std::cell::OnceCell;
use std::path::Path;
use std::rc::Rc;

use crate::analysis::item_tree::ImportBinding;
use crate::analysis::module_graph::{LoadedModule, ModuleGraph, ResolvedDeclaration};
use crate::analysis::sdk_surface::{ModuleCache, SdkSurface};
use crate::analysis::sdk_types::SdkTypeEnv;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::ty::Verdict;

pub use crate::analysis::imports::catalog::DeclarationSite;
pub use crate::analysis::sdk_surface::{Degradation, SurfaceType};
pub use crate::analysis::version::ModelVersion;
pub struct ImportBindingAnswer {
    /// The resolved declaration the module graph's binding ladder selected.
    pub resolved: Option<ResolvedDeclaration>,
}

pub use def::{
    Absent, DeclarationSet, Def, DefId, DefPath, DefSite, PARTIAL_IMPORT_BINDING,
    PARTIAL_MEMBER_SURFACE, PARTIAL_PARSE_UNAVAILABLE, PARTIAL_SIGNATURE_SLOT,
    PARTIAL_UNLOCATED_DECLARATION,
};
pub use members::{Member, MemberLookup, MemberOwner, MemberSet, MemberType, Members};
pub use signature::{Signature, SignatureParameter, SignatureSet, Signatures};

/// A semantic query session over one snapshot generation.
///
/// Created per request (or per test) from the snapshot the request already
/// holds; it is not stored on the host and never outlives the snapshot borrow.
/// It owns no answer: the graph and the surface are the existing query owners,
/// built on the first cross-file question and kept for the session so repeated
/// questions share one request's module memo.
#[derive(Clone)]
pub struct Semantics<'a, 'g> {
    pub(crate) snapshot: &'a AnalysisSnapshot,
    pub(crate) version: ModelVersion,
    /// The graph a caller already owns, when [`Semantics::with_graph`] built
    /// this session: one graph then serves both the export ladder and the
    /// member/signature questions instead of each side building its own.
    borrowed_graph: Option<&'g ModuleGraph<'a>>,
    /// The graph a [`Semantics::new`] session builds on its first cross-file
    /// question. Unused (empty) for a borrowed session.
    owned_graph: Rc<OnceCell<ModuleGraph<'a>>>,
    modules: ModuleCache,
}

impl<'a, 'g> Semantics<'a, 'g> {
    /// The facade over `snapshot`.
    pub fn new(snapshot: &'a AnalysisSnapshot) -> Semantics<'a, 'a> {
        Semantics {
            snapshot,
            version: snapshot.model_version(),
            borrowed_graph: None,
            owned_graph: Rc::new(OnceCell::new()),
            modules: ModuleCache::default(),
        }
    }

    /// A facade that answers cross-file questions through `graph`.
    ///
    /// `graph` must be a module graph over `snapshot`; the caller owns that
    /// invariant (the graph is read-only and carries the same frozen inputs).
    /// The facade borrows the graph and keeps no second one, so a consumer that
    /// already holds a request graph does not pay for another.
    pub fn with_graph(
        snapshot: &'a AnalysisSnapshot,
        graph: &'g ModuleGraph<'a>,
    ) -> Semantics<'a, 'g> {
        Semantics {
            snapshot,
            version: snapshot.model_version(),
            borrowed_graph: Some(graph),
            owned_graph: Rc::new(OnceCell::new()),
            modules: ModuleCache::default(),
        }
    }

    /// [`with_graph`](Self::with_graph) with a caller-owned module memo.
    ///
    /// A request that opens several facade questions hands the same memo to
    /// each session, so the one declaration a request reads is read once even
    /// though a [`Semantics`] value itself is cheap and stateless.
    pub fn with_graph_and_cache(
        snapshot: &'a AnalysisSnapshot,
        graph: &'g ModuleGraph<'a>,
        modules: ModuleCache,
    ) -> Semantics<'a, 'g> {
        Semantics {
            snapshot,
            version: snapshot.model_version(),
            borrowed_graph: Some(graph),
            owned_graph: Rc::new(OnceCell::new()),
            modules,
        }
    }

    /// The generation every answer of this facade is valid for.
    pub fn version(&self) -> ModelVersion {
        self.version
    }

    /// The session's module graph: the caller's in [`with_graph`](Self::with_graph),
    /// otherwise the one built on the first question that needs a declaration
    /// the queried file does not contain.
    pub(crate) fn graph(&self) -> &ModuleGraph<'a> {
        match self.borrowed_graph {
            Some(graph) => graph,
            None => self
                .owned_graph
                .get_or_init(|| ModuleGraph::new(self.snapshot)),
        }
    }

    /// The declaration a module **export** name resolves to, through the module
    /// graph's export ladder (the ladder the import catalog's rows publish).
    ///
    /// This is the facade's one name→cross-file-declaration entry: a consumer
    /// that already asks the facade for members does not need a second graph to
    /// resolve the export that names them.
    pub fn resolve_export(&self, path: &Path, name: &str) -> Option<ResolvedDeclaration> {
        self.graph().resolve_export(path, name)
    }

    /// The resolved declaration an `import` binding names, for navigation's
    /// occurrence shape.
    ///
    /// The module graph remains the one export/binding ladder; the facade
    /// exposes the answer so navigation's import branches do not reach the
    /// graph's resolver directly. `import_binding_def` is the separate
    /// declaration-identity query; it is not computed here because navigation
    /// does not consume it (and eagerly computing it would parse the target
    /// for every import anchor).
    pub fn import_binding_answer(
        &self,
        module: &LoadedModule,
        binding: &ImportBinding,
    ) -> ImportBindingAnswer {
        ImportBindingAnswer {
            resolved: self.graph().resolve_binding(module, binding),
        }
    }

    /// The declaration-driven surface over [`graph`](Self::graph).
    ///
    /// The surface itself is per ask (it is cheap), while the module memo it
    /// reads through is this session's, so one declaration file is read once
    /// however many member/signature questions ask for it.
    pub(crate) fn surface(&self) -> SdkSurface<'a, '_> {
        SdkSurface::with_cache(self.snapshot, self.graph(), self.modules.clone())
    }

    pub(crate) fn surface_type_relation(
        &self,
        source_module: &std::sync::Arc<LoadedModule>,
        source: &SurfaceType,
        target_module: &std::sync::Arc<LoadedModule>,
        target: &SurfaceType,
        target_optional: bool,
    ) -> Option<Verdict> {
        SdkTypeEnv::surface_type_relation(
            self.snapshot,
            source_module,
            source,
            target_module,
            target,
            target_optional,
        )
    }
}
