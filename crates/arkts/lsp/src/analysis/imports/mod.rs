//! Import discovery: the shared model behind path completion, named
//! import/export completion, auto-import and the automatic-import quickfix.
//!
//! Four features that used to answer different questions with different code
//! now read two indexes:
//!
//! * [`catalog`] — a snapshot-level index of *what each module publishes*:
//!   every project file's exported surface, every installed `oh_modules`
//!   package entry's, and every SDK package target's (`@kit.*`/`@ohos.*`),
//!   with default/named/namespace/type-only form, declaration kind, symbol
//!   spaces, a short signature and a stable declaration identity, plus the
//!   reverse mapping from a target to a specifier a user can write.
//! * [`path_index`] — the *path/package entry inventory*: the same
//!   modules, with their identity, tier and entry specifier, and **no**
//!   published surface. A module path completion asks where a module lives and
//!   how its specifier is spelled, so it reads this index and never builds the
//!   catalog — which would load every module into an `ItemTree`/`DefMap`/binder
//!   and expand every export surface for an answer that reads none of it. Both
//!   indexes enumerate their modules through one derivation
//!   ([`path_index::enumerate_module_list`]), so they can never disagree about
//!   which modules exist.
//! * [`context`] — where the caret is: inside a module specifier string, inside
//!   a named import clause, inside a named re-export clause, or on an ordinary
//!   (possibly unbound) name.
//! * [`candidates`] — the shared filter/rank/dedup pass over catalog exports.
//! * [`edit`] — the pure import edit planner (new declaration, named-import
//!   merge, alias, type-only, quote/semicolon/newline style).
//!
//! # Ownership
//!
//! The loader and the host own every read: the catalog is built from a
//! **frozen snapshot**, over the parsed modules the snapshot's published inputs
//! and open documents already answer for, through the query-phase
//! [`ModuleGraph`](crate::analysis::module_graph::ModuleGraph), which cannot
//! read. A catalog therefore performs zero provider reads; publishing the
//! inputs it needs (the SDK package entries and their re-export closure) is the
//! host's bounded preparation step
//! ([`AnalysisHost::prepare_import_surface`](crate::analysis::host::AnalysisHost::prepare_import_surface)).
//! Features call the catalog and project LSP types; they do not discover
//! candidates themselves, and they do not call each other.
//!
//! # Why a separate index rather than an extension of `WorkspaceIndex`
//!
//! [`WorkspaceIndex`](crate::analysis::workspace_index::WorkspaceIndex) is a
//! *reverse-dependency* index: target path → importing files. An import
//! catalog is the opposite direction (module → published names → writable
//! specifier) and needs a different load set (SDK package entries and their
//! re-export closure, which no project file need import). Folding the two into
//! one structure would make every rename consumer pay for the SDK surface and
//! every completion pay for the reverse edges. The two share the *pattern* —
//! per-revision memoization on the host, an explicit coverage ledger, a
//! retained-bytes estimate — not one struct.

pub mod candidates;
pub mod catalog;
pub mod context;
pub mod edit;
pub mod path_index;
pub mod surface;

pub use candidates::{
    CandidateOutcome, CandidateQuery, CandidateVisibility, FormFilter, ImportCandidate, ImportTier,
    select_candidates,
};
pub use catalog::{
    CatalogExport, CatalogModule, CoverageGap, DeclarationSite, ImportCatalog, ImportCatalogStats,
    ImportCoverage, ImportForm, ModuleIdentity, ModuleTier, sdk_package_is_importable,
};
pub use context::{
    ImportCompletionContext, ImportContextInput, NamedClausePosition, classify_import_context,
    declaration_name_at, in_clause_declaration,
};
pub use edit::{
    ImportEditContext, ImportEditPlan, ImportEditResult, ImportOutcome, ImportRequest, ImportStyle,
    PlannedEdit, edit_plan, import_edit, import_line, insertion_text,
};
pub use path_index::{ImportPathIndex, PathInventoryKey, PathModule};
pub use surface::{LiveSurfaceCell, SurfaceCounters, SurfaceLimits};
