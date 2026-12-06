//! The request-scoped context (`R2-REQUEST-CONTEXT`).
//!
//! One feature entry point opens one [`RequestContext`]: the snapshot it
//! answers from, **one** [`Navigation`] — and therefore one
//! [`ModuleGraph`] — built lazily on the first question that needs it, and the
//! caret's per-request [`Lexer`] memo. A feature that asks twice gets the same
//! core, and a feature that never asks for navigation builds no graph at all.
//!
//! Before this module four feature entries each built their own graph
//! (`completion`, `completionItem/resolve`, `codeAction`, and `Navigation`
//! itself) from four call sites, and `code_action` lexed its document twice —
//! once through the resolver's caret lookup and once for its member check. The
//! construction site count is pinned in `tests/architecture/layer_guard.rs`.
//!
//! The context also owns the request's semantic session state
//! ([`RequestContext::semantics`]): the facade borrows this context's navigation
//! graph and shares one `ModuleCache`, so hover and signature help read the
//! same generation and the same declaration modules without a second graph.
//!
//! The context is opened per feature entry, not by the server dispatcher:
//! `src/server/dispatch.rs` is outside this batch's write boundary, so one
//! *LSP request* still reaches exactly one context (each request is one feature
//! call), while a future dispatcher-owned context — the shape that would let
//! `rename` and `highlight` share one core — is registered as
//! `R2-REQUEST-CONTEXT-DISPATCH`.

use std::cell::OnceCell;
use std::sync::Arc;

use super::caret::{Caret, Lexer};
use super::navigation::{Navigation, Occurrence};
use crate::analysis::applicability::ApplicabilitySession;
use crate::analysis::module_graph::{LoadedModule, ModuleGraph};
use crate::analysis::sdk_surface::ModuleCache;
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::index::posting::OccurrencePosting;
use crate::text::document::Document;

/// One request's shared infrastructure: the snapshot, the lazily built
/// navigation core, and the caret lexer memo.
///
/// The type and its constructor are `pub` because the rename gate takes one as
/// its argument (`features::rename::index_first_path`) and the request layer
/// builds one over the *published* inputs
/// ([`AnalysisHost::published_inputs_for`](crate::analysis::host::AnalysisHost::published_inputs_for));
/// the accessors stay crate-internal. That is the whole exposed surface.
pub struct RequestContext<'a> {
    snapshot: &'a AnalysisSnapshot,
    navigation: OnceCell<Navigation<'a>>,
    lexer: Lexer,
    /// The persistent generation's occurrence posting, when the request layer
    /// proved it belongs to this snapshot.
    posting: Option<&'a OccurrencePosting>,
    /// The one module memo this request's facade sessions share. A
    /// [`Semantics`] value is cheap and stateless; the memo is what makes the
    /// declaration a request reads once.
    modules: ModuleCache,
}

impl<'a> RequestContext<'a> {
    pub fn new(snapshot: &'a AnalysisSnapshot) -> RequestContext<'a> {
        RequestContext::with_posting(snapshot, None)
    }

    /// [`new`](Self::new) with the generation's occurrence posting.
    ///
    /// The caller owns the revision check that proves the posting and the
    /// snapshot describe the same generation; the navigation core only reads the
    /// posting it is handed.
    pub fn with_posting(
        snapshot: &'a AnalysisSnapshot,
        posting: Option<&'a OccurrencePosting>,
    ) -> RequestContext<'a> {
        RequestContext {
            snapshot,
            navigation: OnceCell::new(),
            lexer: Lexer::new(),
            posting,
            modules: ModuleCache::default(),
        }
    }

    /// The request's navigation core, built on first use.
    pub(crate) fn navigation(&self) -> &Navigation<'a> {
        self.navigation
            .get_or_init(|| Navigation::with_posting(self.snapshot, self.posting))
    }

    /// The snapshot the request answers from.
    pub(crate) fn snapshot(&self) -> &'a AnalysisSnapshot {
        self.snapshot
    }

    /// The request's module graph: the navigation core's own, so the cross-file
    /// candidate query ([`super::completion::import_candidate_groups`]) and the
    /// navigation answers are read from one graph.
    pub(crate) fn graph(&self) -> &ModuleGraph<'a> {
        self.navigation().graph()
    }

    /// The request's semantic facade session.
    ///
    /// The session borrows the navigation core's graph and the request's module
    /// memo, so a feature that asks two semantic questions reads the same
    /// generation, the same graph and the same declaration modules — and a
    /// feature never constructs a `ModuleGraph` or a bare `SdkSurface` of its
    /// own. The value is stateless; the memo is the request state.
    pub(crate) fn semantics(&self) -> Semantics<'a, '_> {
        Semantics::with_graph_and_cache(
            self.snapshot,
            self.navigation().graph(),
            self.modules.clone(),
        )
    }

    /// The API-applicability session for `uri`, when the file belongs to a
    /// project module and the project's facts can decide.
    ///
    /// The session borrows this request's semantic facade, so the declaration
    /// modules a completion/hover/diagnostic answer reads are the request's
    /// one set, and the snapshot's project-owned cache is reused.
    pub(crate) fn applicability(&self, uri: &str) -> Option<ApplicabilitySession<'a, '_>> {
        ApplicabilitySession::for_uri(
            self.snapshot,
            self.semantics(),
            uri,
            &hapx_project::config::SelectionRequest::default(),
        )
    }

    /// The caret at `position` in `doc`, lexed through the request's memo.
    pub(crate) fn caret<'d>(&self, doc: &'d Document, position: lsp_types::Position) -> Caret<'d> {
        self.lexer.caret(doc, position)
    }

    /// The declaration the position binds, through the request's navigation
    /// core, together with the anchor file it was resolved in.
    ///
    /// The declaration is the first entry of [`Navigation::declarations`] — the
    /// declaration-**set** query whose answer is exactly the declaration role of
    /// the complete reverse query, and the very set
    /// [`Navigation::definition_locations`] projects, so every consumer of this
    /// answer agrees with `definition` about which declaration a position names.
    /// Asking for the set instead of enumerating every occurrence and filtering
    /// keeps a read-only feature from paying for a project-wide scan whose use
    /// sites it then drops. `None` when the position has no identity (the
    /// fail-closed answer an unresolvable position gets everywhere) or when the
    /// declaration set names no declaration this layer can hand back.
    ///
    /// Hover uses it for the name-keyed paths it replaced (/) and, like
    /// signature help for a member callee, to answer the **member's** own
    /// declaration rather than the first same-named symbol.
    ///
    /// [`Navigation::declarations`]: super::navigation::Navigation::declarations
    /// [`Navigation::definition_locations`]:
    ///     super::navigation::Navigation::definition_locations
    pub(crate) fn declaration_at(
        &self,
        uri: &str,
        position: lsp_types::Position,
    ) -> Option<(Occurrence, Arc<LoadedModule>)> {
        let navigation = self.navigation();
        let anchor = navigation.anchor(uri, position)?;
        let declaration = navigation.declarations(&anchor).into_iter().next()?;
        Some((declaration, anchor.file.clone()))
    }

    /// The request's lexer, for a query that reads a whole token stream (the
    /// document-symbol outline) instead of one caret.
    pub(crate) fn lexer(&self) -> &Lexer {
        &self.lexer
    }
}
