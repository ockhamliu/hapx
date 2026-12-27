//! HarmonyOS resource model: declarations, variants, and the queries that link
//! a `$r('app.type.name')` call or a config `$type:name` reference to them.
//!
//! The module is a pure library: it reads no files, starts no processes and
//! depends on no protocol type. The state owner gathers a
//! [`ResourceInputs`] view from the analysis snapshot and calls
//! [`build_index`]; queries then work on the immutable [`ResourceIndex`].
//!
//! # Shape
//!
//! * [`model`] — identities, declarations, variants, scopes, budgets and query
//!   answers;
//! * [`discover`] — pure path classification and element-file reading;
//! * [`index`] — the revision-keyed, kind-sharded index;
//! * [`visibility`] — the dependency graph, the merge priority order and the
//!   pure visibility query;
//! * [`ets`] — `$r(...)` occurrences over the real ArkTS green tree;
//! * [`config_refs`] — `$type:name` references, their completion and their
//!   diagnostics;
//! * [`query`] — segment-aware completion, definition, hover and diagnostics;
//! * [`preview`] — which media files a hover may embed and the bounded `data:`
//!   URL it renders them as;
//! * [`rename`] — the pure references/rename rules over one identity: the
//!   occurrence table, the resolution rule that decides which uses belong to
//!   it, and the fail-closed rename planner;
//! * [`sys_raw`] — the distinct `sys.*` and `$rawfile` identities, their trusted
//!   inputs and their queries;
//! * [`sys_table`] — the trusted SDK system-resource **table adapter**: the
//!   verified path/digest plan, the budgets, the pure parser and the source
//!   record [`crate::analysis::sys_table`] executes at load time.
//! * [`consistent`] — the SDK value-to-resource table used by the
//!   UI-consistency `etsLint` rules.
//!
//! # Module scope and dependency visibility
//!
//! The index holds **every** declared scope's declarations, but a **query** is
//! scoped, and there are two scoped shapes:
//!
//! * the scoped index accessors (`variants_in`, `resolve_in`, `names_of_in`, …)
//!   answer the pre-dependency question — the referencing document's own module
//!   plus `AppScope` — and never see a sibling module or a dependency;
//! * [`ResourceVisibility`] answers the merged question: the current module, the
//!   HSP/HAR/package dependencies the **declared** dependency graph names, and
//!   `AppScope`, in one explicit priority order, with a completeness that says
//!   whether the answer is the whole truth.
//!
//! Every protocol-facing query — `$r` completion, definition, hover and
//! diagnostics, and the config `$type:name` answers — reads the **merged**
//! shape: [`query`] and [`config_refs`] take a [`ResourceVisibility`] built
//! from the snapshot's published index and dependency map, so shadowing follows
//! the one priority order and no consumer re-walks the graph. The scoped
//! accessors read [`ResourceScope::visible_from`] — the single pre-dependency
//! predicate — while the merged shape walks an explicit scope list whose first
//! tier is that same module and whose last is `AppScope`, so the two agree on
//! which scope owns a declaration and the merge and shadow rules live only in
//! [`visibility`]. The unscoped
//! [`ResourceIndex::resolve`], `variants`, `names_of`, `resolve_media` and
//! `resolve_profile` are the raw, module-agnostic index view and must not be
//! projected as a user-facing location.
//!
//! # Still narrow
//!
//! This slice models element/media/profile declarations under a module's
//! `src/main/resources`, the project's `AppScope/resources`, base and qualifier
//! variants, product source sets, and the **dependency-merged** visibility over
//! the declared HSP/HAR/package dependency graph. `sys.*` and `$rawfile` have
//! their **own** identity families in [`sys_raw`] — never app resource ids —
//! answered from the SDK's published table and the project's rawfile listing
//! with honest degradation when either surface is short. `references` and
//! `rename` answer for **app element identities** in [`rename`]: static `$r`
//! and `$type:name` occurrences only, references degrade honestly and rename
//! fails closed on any unprovable edit set. `sys.*`/`$rawfile`
//! references/rename, dynamic references and resource **file** rename remain
//! out of scope; the shapes they would own fail closed instead of being faked.

pub mod config_refs;
pub mod consistent;
pub mod discover;
pub mod ets;
pub mod index;
pub mod model;
pub mod preview;
pub mod query;
pub mod rename;
pub mod sys_raw;
pub mod sys_table;
pub mod visibility;

pub use config_refs::{
    ConfigResourceRef, carries_references, config_diagnostics, config_duplicate_diagnostics,
    config_reference_completion, config_references,
};
pub use consistent::{
    CONSISTENT_RESOURCE_ADAPTER, CONSISTENT_RESOURCE_RELATIVE, CONSISTENT_RESOURCE_VERIFIED_IDE,
    ConsistentResourceEntry, ConsistentResourceSource, ConsistentResources,
    parse_consistent_resources,
};
pub use discover::{
    ClassifiedFile, ElementOutcome, ResourceGroup, app_scope_resource_root, classify,
    element_declarations, file_declaration, module_resource_root,
};
pub use ets::{
    DecodedLiteral, LiteralSegment, RCall, ResourceRefParse, decode_literal, parse_reference,
    r_calls_in,
};
pub use index::{
    ResourceIndex, ResourceInputs, ScopeCoverage, build_index, build_index_with_previews,
};
pub use model::{
    RCompletionItem, RCompletionOutcome, RDefinitionOutcome, RDefinitionTarget, RHoverOutcome,
    ResourceCompleteness, ResourceDecl, ResourceDependencyKind, ResourceId, ResourceKind,
    ResourceLimits, ResourceRoot, ResourceScope, ResourceValueKind, ResourceVariant,
    parse_config_reference,
};
pub use query::{r_completion, r_definition, r_diagnostics, r_hover};
pub use rename::{
    DynamicRisk, OccurrenceRole, OccurrenceTable, ReferenceOccurrence, RenameTarget,
    ResourceReferenceLocation, ResourceReferencesOutcome, ResourceRenameEdit, ResourceRenamePlan,
    ResourceRenameRefusal, plan_resource_rename, prepare_resource_rename, resource_references,
    validate_resource_name,
};
pub use sys_raw::{
    CallFamily, RawfileEntry, RawfileIndex, RawfileLookup, RawfileRefParse, ResourceLocation,
    SysProvenance, SysResourceDecl, SysResourceId, SysResourceIndex, SysResourceInputs,
    SysResourceKind, SysResourceRefParse, build_rawfile_index, build_sys_index, call_family,
    parse_rawfile_reference, parse_sys_reference, rawfile_completion, rawfile_definition,
    rawfile_diagnostics, rawfile_hover, rawfile_resolve, sys_definition, sys_diagnostics,
    sys_hover,
};
pub use visibility::{
    ResourceDependencies, ResourceDependency, ResourceVisibility, VisibilityCompleteness,
};
