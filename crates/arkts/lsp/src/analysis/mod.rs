//! Analysis state: versioned document store, snapshots, binder, and
//! internal [`diagnostics::Diagnostic`]s.
//!
//! `analysis` owns mutable state ([`host::AnalysisHost`]) and hands out
//! immutable [`snapshot::AnalysisSnapshot`]s to `features` and `check`. Project
//! preload and watcher observations publish filesystem state through the
//! [`crate::base_db::LoaderIo`] seam; snapshot queries consume those frozen
//! inputs and do not perform direct filesystem IO. Open document overlays win
//! over published disk text.
//!
//! One adapter debt remains explicit: [`host::AnalysisHost::change`] still
//! receives an LSP content-change value. It should eventually receive the
//! text layer's protocol-independent edit shape, leaving the conversion in the
//! server/text adapter.

pub mod applicability;
pub mod arkui;
pub mod arkui_decorator_rules;
pub mod arkui_list_init;
pub mod arkui_non_ui_syntax;
pub mod arkui_ui_consistency;
pub mod body;
// The project-wide built-in interface augmentation fact ( review
// 1108): the names global `interface String`/`Object`/… declarations merge
// into the pinned wrapper surface. Public because the snapshot carries it and
// the type-diagnostics entry accepts it; its builders stay crate-internal.
pub mod brace_context;
pub mod build;
mod builtin_augmentations;
pub mod check;
/// Completion label projection for declarations (name, type parameters,
/// parameters and return type), shared by scope and import candidates.
pub(crate) mod completion_label;
pub mod def_map;
pub mod dependencies;
pub mod dependency_plan;
pub mod deprecation;
pub mod diagnostics;
pub mod doc_links;
pub mod flow;
// Protocol-independent inlay-hint facts: inferred local-binding
// types and declared call-parameter names over the shared inference answer.
pub mod hints;
pub mod host;
pub mod imports;
pub mod infer;
pub mod inference_memo;
pub mod inferred_dynamic;
pub mod item_tree;
pub mod labels;
pub mod loader;
// The in-memory member-spelling candidate index: a derived
// accelerator over the snapshot's text table, not a symbol truth. Public
// because `SnapshotInputs` carries the host-owned cell (the same shape
// `snapshot::ImportPathIndexCell` uses); its query methods stay crate-internal.
pub mod member_candidates;
pub mod member_lookup;
pub mod module_graph;
pub mod namespace;
// Shared semantic navigation targets: declaration, type
// definition and implementation over the facade, inference and heritage.
pub mod navigation;
// The nominal heritage queries behind type hierarchy.
mod permissions;
mod project_roots;
pub mod qualified_members;
pub mod query;
pub mod receiver;
/// Retired-generation reclamation for the analysis host.
mod retire;
pub mod scope;
mod sdk_exceptions;
pub mod sdk_surface;
pub mod sdk_types;
// Static ETS package identity and package scope: the cross-file visibility
// rule the explicit `ets-static` grammar adds. Built lazily over the snapshot's
// published table; never consulted for an ordinary mode.
pub mod static_ets;
// Static ETS primitive/literal type checks. A file-local, fail-closed stage
// that runs only for `LanguageMode::EtsStatic`.
pub(crate) mod static_ets_types;
pub mod type_hierarchy;
// The host-owned derived cache of per-parse lowerings and binder bundles. It is
// named `semantic_cache` rather than `semantic` so it is not one letter away
// from the `semantics` facade below: the cache stores work, the facade answers
// questions, and a reader must not have to open the module to tell which it is.
pub mod semantic_cache;
// The semantic facade: declaration identity, scope and source-map
// answers over one snapshot. It owns no cache — every question goes to an
// existing owner (see the module docs).
pub mod semantics;
pub mod shared_inputs;
pub mod shared_models;
pub mod snapshot;
// The load-time half of the trusted SDK system-resource table:
// discovery over `SdkModel`'s declaration roots, bounded reads through the
// state owner's `LoaderIo`, and the fold into the frozen `ResourceInputs::sys`.
// Its rules (the verified plan, the budgets and the parser) live in
// `resources::sys_table`; this module is the read.
pub mod symbol;
// The project-wide declaration index and name search. It owns one
// generation per snapshot revision and is the one index both the standalone
// `hapx code symbol` build and a service snapshot read; see the module docs.
pub mod symbol_search;
// The compact workspace-symbol projection of `SymbolIndex`: stable
// declaration identity, bounded top-K ranking and the completeness account the
// `workspace/symbol` refusal reads.
pub mod symbol_catalog;
pub mod sys_table;
// The crate's one declaration-vs-read syntax-role classifier,
// shared by `analysis::unused_imports`, `analysis::unresolved_names`,
// `features::highlight` and `features::semantic_tokens`. It stays
// `pub(crate)`: the fact is internal, and every consumer is in this crate.
pub(crate) mod syntax_role;
// Missing named export reports: the rule's
// consumer is the shared check pipeline in this crate, so the module stays
// crate-private and its one entry is `pub(crate)`.
mod missing_exports;
pub mod ty;
pub mod type_body;
pub mod type_members;
pub mod unresolved_names;
pub mod untyped_object_literals;
pub mod unused_imports;
mod unused_locals;
mod unused_members;
mod unused_parameters;
// The model-generation identity: the four axes one value, computed only
// by `AnalysisSnapshot::model_version` (`tests/architecture/version_owner.rs`).
pub mod version;
pub mod workspace_index;

pub use arkui::{
    Argument, ArkUiHir, AttributeCall, ComponentCall, ComponentDeclKind, ComponentMemberKind,
    ComponentMemberMetadata, ComponentMetadata, DecoratorMetadata, UiBody, UiChild, UiChildKind,
    arkui_components, arkui_hir_in_file, component_at, component_metadata,
};
pub use body::{
    Body, BodyMap, BodySourceMap, DefWithBody, Expr, ExprId, Pat, PatId, TypeRef, TypeRefId,
};
pub use brace_context::{BraceContext, BraceContextIndex};
pub(crate) use builtin_augmentations::LocalAugmentations;
pub use builtin_augmentations::{
    BuiltinAugmentationSource, BuiltinAugmentations, MAX_AUGMENTATION_FILES,
};
pub use check::{CheckProfile, Stage};
pub use diagnostics::{Diagnostic, DiagnosticCode, Severity, finalize};
// The pipeline entry under the name design §13 gives it. It shares its
// spelling with the [`diagnostics`] module on purpose: a call resolves through
// the value namespace (`analysis::diagnostics(snapshot, file_id, profile)`),
// the diagnostic *types* through the module (`analysis::diagnostics::Diagnostic`).
pub use build::{BackgroundBuild, BuildInputs, BuildKind, BuildOutcome, BuildPlan, BuildResult};
pub use check::diagnostics;
pub use dependencies::{DependencyEpochs, DependencyLog, DependencyVerdict};
pub use host::{AnalysisHost, DocumentState};
pub use infer::{InferenceResult, TypeAt, expr_type_at, expr_type_in_file, infer_def};
pub use labels::{Label, LabelIndex};
pub use member_candidates::MemberCandidateStats;
pub use module_graph::{LoadedModule, ModuleGraph, ResolvedDeclaration};
pub use namespace::NamespaceIndex;
pub use query::{QueryCounters, QueryKind, QueryStat};
pub use scope::{Scope, bind_module, bind_parsed};
pub use semantic_cache::{BinderBundle, SemanticCache, SemanticSummary};
pub use shared_inputs::SharedInputStats;
pub use shared_models::SharedSdkStats;
pub use snapshot::AnalysisSnapshot;
pub use symbol::{Namespace, Symbol, SymbolKind};
pub use symbol_catalog::{
    CatalogEntry, CatalogFile, DEFAULT_SYMBOL_LIMIT, DeclarationIdentity, SymbolCatalog,
};
pub use symbol_search::{
    CatalogAccess, CatalogBuildReport, CatalogCounters, CatalogPrewarmTicket, CatalogSource,
    CatalogUnready, ResolvedSymbolTarget, SymbolIndex, SymbolIndexCell, SymbolIndexEntry,
    SymbolIndexFile, SymbolIndexGap, SymbolIndexInputs, SymbolIndexLimits, SymbolIndexStop,
    SymbolMatchMode, SymbolQuery, SymbolScalarPosition, SymbolScalarRange, SymbolScope,
    SymbolScopeSet,
};
pub use ty::{TyData, TyId, TyInterner};
pub use type_members::duplicate_member_diagnostics;
pub use unused_imports::unused_import_diagnostics;
pub use workspace_index::{
    CoverageLedger, ImportEdge, PathStatus, SkipReason, SkippedFile, WorkspaceIndex,
    WorkspaceIndexStats,
};
