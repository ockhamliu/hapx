//! Completion (`textDocument/completion`) over the in-file model (design
//! §10.1, gap plan §P5 third batch + task N6 first and second slice).
//!
//! Six completion sources, all structural or inference-backed:
//!
//! * **Scope** — every symbol visible from the caret: the declarations of
//!   the cursor's lexical scope and of its enclosing scopes, from the
//!   shared resolver ([`visible_symbols`], source order, import bindings
//!   included, inner bindings shadowing outer ones). Declaration children
//!   are the document-symbol projection, not lexical bindings: class/
//!   struct/interface members and namespace children are offered only
//!   through the member sources below, while an enum's members complete
//!   unqualified (the TypeScript baseline). A curated keyword list rounds
//!   out the default context. Only the identifier text before the caret
//!   filters the candidates.
//! * **`this.` members** — the fields and methods of the innermost
//!   class/struct containing the caret. A `this.<member>.` chain continues
//!   through the declared type of that member, resolved by the same shared
//!   surface a written `<Type>.<member>.` would use.
//! * **`<Type>.` members** — when the token before the `.` names a same-file
//!   class/struct/interface (fields and methods), enum (its members), or
//!   namespace (its named children), that declaration's direct members.
//! * **Inferred receiver members** — when the receiver of a `.`/`?.` request
//!   has an inferred type (task N4 body inference) shaped as an object
//!   literal, that type's property set is offered: properties and methods
//!   by label (a method's parameter list display is deferred). This is the
//!   merge contract with the structural sources above: **inference first,
//!   structural second** — every other inferred type (`unknown` for import
//!   bindings, `error` for unresolvable names, references for class/enum
//!   names) and every receiver outside the lowered bodies falls back to the
//!   `<Type>.` lookup, keeping first-slice behavior byte-identical there.
//! * **Cross-file exports** — while a prefix is typed that no scope symbol
//!   already bears, the export tables of a bounded candidate set are
//!   searched: the other open documents plus the files reachable from the
//!   caret's file through the module graph (its dependency closure). No
//!   import statement is inserted — that is a code action, not completion —
//!   and each item notes the module specifier it would be imported from in
//!   its `documentation` (a standard field), carries the resolve envelope
//!   described below in its `data`, and defers the declaration's signature
//!   to [`resolve`].
//! * **SDK type surface** — the public declaration surface of the loaded SDK
//!   and of the caret's own file, through the shared resolver in
//!   [`crate::analysis::sdk_surface`]: while a prefix is typed, the ambient
//!   names the SDK publishes (bounded by
//!   [`MAX_AMBIENT_COMPLETIONS`]) are offered when no scope symbol already
//!   bears the label; after a `.`/`?.` the members of the receiver's
//!   *declared* type are offered, including transitive `extends` members and
//!   — when the receiver is a call — the members of the callee's declared
//!   *return* type, so `Text('x').` lists `TextAttribute`'s members. Every
//!   label and detail is rendered from a declaration
//!   ([`crate::analysis::sdk_surface::SurfaceDecl`]); nothing is listed from
//!   a curated table, and a surface that could not be fully traversed is
//!   flagged in [`crate::analysis::sdk_surface::MemberSurface::complete`].
//!
//! Matching is fuzzy: a case-insensitive prefix match ranks first, a
//! contiguous substring second, a scattered subsequence third; ties among
//! fuzzy matches sort by label, prefix matches keep their source order, and
//! an empty prefix keeps the pure source order.
//!
//! A member request inside a **parameter's type annotation** is ordered by the
//! caret's own declaration before that fuzzy match ([`super::member_context`],
//! the receiver's declared types come first, the ones whose declaration
//! carries a member the parameter is observed to be read with come before the
//! other declared types, and every value member follows them. The fuzzy contract
//! above holds *inside* one of those relevance tiers, so the type order always
//! dominates; a caret that is not in a parameter's type annotation keeps the
//! plain source order its own surface produced.
//!
//! A scope or import candidate's `label` is the declaration's rendered head
//! (`total: number`, `run(value: string): void`, `Box<T>`, `build(): void`)
//! through [`crate::analysis::completion_label`]; `filter_text`, `insertText`
//! and the replacement range keep the plain name, so rendering never changes
//! matching or the applied text. The head is syntactic: an initializer or
//! return type that only inference could spell keeps the bare name.
//!
//! Items are deduplicated by label (getter/setter pairs, same-named exports
//! of different files) and the keyword fallback by match spelling, filtered by
//! the prefix under the caret, and returned in deterministic order. The answer
//! is a [`CompletionOutcome`], not a bare
//! list: [`CompletionOutcome::complete`] is `true` exactly when no contributing
//! surface was truncated or degraded — for a typed prefix the published project
//! input table and the SDK ambient surface, plus the ambient completion cap, the
//! published SDK surface's own completeness,
//! [`MemberSurface::complete`]/`degraded`, and the bounded cross-file candidate
//! walk — so the server can project `CompletionList::is_incomplete` honestly.
//! `completionItem/resolve` is advertised and implemented for the one field
//! pair that is genuinely lazy: a cross-file candidate's `documentation` note
//! and `detail` signature come from *other* files, so they are re-derived
//! from the current snapshot on resolve (see the data contract below). Every
//! other item is computed eagerly from the caret's own document and carries
//! no `data`.
//!
//! # `CompletionItem.data` contract
//!
//! Schema `arkts-lsp/completion-item`, version `1`. Cross-file candidates
//! attach a JSON object; every other item attaches nothing. The object is
//! POD only — no snapshot, no query handle, no pointer, no documentation —
//! so a client may cache, persist, and echo it back verbatim:
//!
//! ```json
//! {
//!   "schema": "arkts-lsp/completion-item",
//!   "version": 1,
//!   "uri": "file:///project/entry/src/main/ets/pages/main.ets",
//!   "file": "file:///project/entry/src/main/ets/pages/helpers.ets",
//!   "name": "helper",
//!   "origin": "cross-file",
//!   "specifier": "./helpers"
//! }
//! ```
//!
//! * `schema` / `version` — the envelope identity. Anything else (another
//!   schema, another version, a non-object, a missing field, a wrong type) is
//!   ignored by [`resolve`] and the item is returned unchanged, so the
//!   envelope stays forward compatible.
//! * `uri` — the document the completion ran for. Resolve re-queries *this*
//!   document's candidate set, so an envelope can never document a name the
//!   current snapshot would not offer here; a document that is no longer open
//!   is not resolved.
//! * `file` — the candidate file the name comes from.
//! * `name` — the label; the exported name to locate in `file`.
//! * `origin` — the candidate category. Version 1 emits `cross-file` only
//!   (the only category that defers work to resolve); any other value is
//!   ignored.
//! * `specifier` — the module specifier the completion note spelled, present
//!   when the candidate was reached through an import. Informational: resolve
//!   recomputes the note from the current snapshot and never trusts it.
//!
//! [`resolve`] answers the standard way: the request's params *are* the item,
//! and the answer is the item with `documentation` and `detail` filled in;
//! every client-owned field, `label` and `kind` included, is returned
//! untouched. Missing, malformed, unknown-schema, and stale envelopes return
//! the item unchanged — never an error response, never stale data, never a
//! panic.
//!
//! Precision limits (inherent to the M2 model): a member request on any
//! other receiver (`(f()).`, `arr[0].`, a non-`this` reserved word) has no
//! structural or inferred target and returns nothing. A caret inside a
//! comment, string, or template text returns nothing. The candidate file set
//! is bounded (open documents plus the dependency closure), never a
//! whole-project scan.
//!
//! Inside an import statement the caret edits a clause, not a name use:
//! cross-file candidates are suppressed there, and the partially typed
//! binding completes as the import binding it already is.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::caret::Caret;
use super::lsp_projection::to_lsp_range;
use super::member_context::MemberContext;
use super::navigation::{import_binding_is_hidden, symbol_answers_at};
use super::request::RequestContext;
use super::resolver::{bound_scope, is_reserved_word, visible_symbols};
use crate::analysis::applicability::{
    ApplicabilitySession, CandidateFacts, CandidateVerdict, DeclSite,
};
use crate::analysis::completion_label;
use crate::analysis::imports::candidates::match_tier;
use crate::analysis::imports::catalog::find_export;
use crate::analysis::imports::surface::SurfaceCounters;
use crate::analysis::imports::{
    CandidateQuery, CandidateVisibility, FormFilter, ImportCandidate, ImportCompletionContext,
    ImportContextInput, ImportEditContext, ImportEditResult, ImportForm, ImportOutcome,
    ImportRequest, ImportTier, ModuleTier, NamedClausePosition, PlannedEdit,
    classify_import_context, declaration_name_at, in_clause_declaration, sdk_package_is_importable,
    select_candidates,
};
use crate::analysis::infer::{TypeMember, TypeMemberKind, expr_type_in_file};
use crate::analysis::inference_memo::InferenceMemoStats;
use crate::analysis::item_tree::ImportedName;
use crate::analysis::member_candidates::MemberCandidateStats;
use crate::analysis::module_graph::{
    LoadedModule, ModuleGraph, ModuleLoadCacheStats, query_trace_enabled,
};
use crate::analysis::query::{ParseCacheStats, QueryKind, QueryStat};
use crate::analysis::sdk_surface::{MAX_AMBIENT_COMPLETIONS, ProtectionFacts, SurfaceDecl};
use crate::analysis::semantic_cache::SemanticCacheStats;
use crate::analysis::semantics::{Members, Semantics};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::symbol::{Namespace, Symbol, SymbolKind};
use crate::resolution::packages::split_package_subpath;
use crate::resolution::sdk::SdkArea;
use crate::syntax::ast::{Item, ItemKind};
use crate::syntax::{Token, TokenKind};
use crate::text::document::Document;
use crate::text::{TextPosition, TextRange};
use text_size::TextSize;

/// The `CompletionItem.data` schema identifier [`resolve`] understands.
const DATA_SCHEMA: &str = "arkts-lsp/completion-item";

/// The `CompletionItem.data` schema version [`resolve`] understands.
const DATA_VERSION: u32 = 3;

/// The `CompletionItem.data` origin of an SDK applicability item.
const ORIGIN_SDK: &str = "sdk";

/// The declaration identity and context an applicability-annotated item
/// carries to `completionItem/resolve`.
///
/// The envelope is POD only: a declaration site list (path plus byte range),
/// the context id it was computed under, and the unannotated detail/
/// documentation. Resolve re-reads exactly those sites under the **current**
/// context, so a stale envelope can never reproduce an old answer.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct SdkItemData {
    schema: String,
    version: u32,
    origin: String,
    uri: String,
    module: String,
    context: String,
    sites: Vec<SiteData>,
    base_detail: String,
    #[serde(default)]
    base_documentation: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct SiteData {
    path: String,
    start: u32,
    end: u32,
}

impl SiteData {
    fn of(site: &DeclSite) -> SiteData {
        SiteData {
            path: native_path_display(&site.path),
            start: u32::from(site.name_range.start()),
            end: u32::from(site.name_range.end()),
        }
    }

    fn into_site(self) -> Option<DeclSite> {
        // Client-echoed data is untrusted: a reversed or empty range must not
        // reach `TextRange::new` (which panics on start > end), and a path the
        // snapshot never published is not a declaration site this request can
        // re-read.
        if self.start >= self.end {
            return None;
        }
        Some(DeclSite {
            path: crate::text::normalize_path_spelling(PathBuf::from(self.path)),
            name_range: TextRange::new(self.start.into(), self.end.into()),
        })
    }
}

/// Keywords offered in scope completion: the reserved words plus the
/// contextual and primitive-type words that are useful while writing ArkTS.
/// Kept sorted for a deterministic item order.
const KEYWORDS: &[&str] = &[
    "abstract",
    "any",
    "as",
    "async",
    "await",
    "boolean",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "constructor",
    "continue",
    "debugger",
    "declare",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "from",
    "function",
    "get",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "is",
    "let",
    "namespace",
    "new",
    "null",
    "number",
    "of",
    "private",
    "protected",
    "public",
    "readonly",
    "return",
    "satisfies",
    "set",
    "static",
    "string",
    "struct",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "type",
    "typeof",
    "undefined",
    "var",
    "void",
    "while",
    "with",
    "yield",
];

/// Decorators published by the ArkTS toolchain surface. These are completion
/// syntax, like [`KEYWORDS`], rather than declarations from a particular SDK
/// tree, so they remain available before a project has published its import
/// catalog. Local custom decorators are appended from the visible scope.
const TYPE_DECORATORS: &[&str] = &[
    "Component",
    "ComponentV2",
    "CustomDialog",
    "CustomEnv",
    "Entry",
    "Env",
    "Observed",
    "ObservedV2",
    "Preview",
    "Reusable",
    "ReusableV2",
    "Sendable",
    "SyncMonitor",
    "interface",
];

/// Decorators the ArkTS UI compiler accepts on a struct declaration. Class-only
/// observation and environment decorators are not valid suggestions here.
const STRUCT_DECORATORS: &[&str] = &[
    "Component",
    "ComponentV2",
    "Entry",
    "CustomDialog",
    "Preview",
    "Reusable",
    "ReusableV2",
];

const MEMBER_DECORATORS: &[&str] = &[
    "Builder",
    "BuilderParam",
    "Consume",
    "CustomEnv",
    "Env",
    "Link",
    "LocalBuilder",
    "LocalStorageLink",
    "LocalStorageProp",
    "ObjectLink",
    "Prop",
    "Provide",
    "Require",
    "State",
    "StorageLink",
    "StorageProp",
    "Styles",
    "SyncMonitor",
    "Watch",
    "interface",
];

const CALLABLE_DECORATORS: &[&str] = &[
    "AnimatableExtend",
    "Builder",
    "Concurrent",
    "Extend",
    "LocalBuilder",
    "Sendable",
    "Styles",
];

const DECORATOR_IMPORT_KINDS: &[ItemKind] = &[ItemKind::Function, ItemKind::Annotation];

const ALL_DECORATORS: &[&str] = &[
    "AnimatableExtend",
    "Builder",
    "BuilderParam",
    "Component",
    "ComponentV2",
    "Concurrent",
    "Consume",
    "CustomDialog",
    "CustomEnv",
    "Entry",
    "Env",
    "Extend",
    "Link",
    "LocalBuilder",
    "LocalStorageLink",
    "LocalStorageProp",
    "ObjectLink",
    "Observed",
    "ObservedV2",
    "Preview",
    "Prop",
    "Provide",
    "Require",
    "Reusable",
    "ReusableV2",
    "Sendable",
    "State",
    "StorageLink",
    "StorageProp",
    "Styles",
    "SyncMonitor",
    "Watch",
    "interface",
];

/// The completion context at the caret.
enum Context {
    /// Scope and keyword completion for the typed prefix.
    Scope,
    /// Member completion after `.`/`?.`; `None` when the receiver is not a
    /// usable identifier (`(f()).`, `arr[0].`, a reserved word).
    Member(Option<MemberTarget>),
}

/// The structural receiver of a member completion.
enum MemberTarget {
    /// `this.` — members of the enclosing class/struct.
    This,
    /// `this.sampleItem.` — a member read of the enclosing class/struct: the
    /// receiver's type is the declared type of that member, so the member list
    /// is the one a written `Owner.sampleItem.` would answer.
    ThisMember { chain: String },
    /// An identifier receiver: member candidates come from the receiver's
    /// inferred type when body inference knows an object literal there, and
    /// from the first same-file declaration spelling `name` otherwise (the
    /// merge contract: inference first, structural second). `name` is the whole
    /// dotted chain (`ohos.ability`), so the declaration-driven SDK surface can
    /// resolve a nested namespace; `range` is the chain's last identifier — the
    /// expression body inference reads.
    ///
    /// A receiver named in a **type annotation** is a different question, and
    /// the candidates of this arm are ordered for it (see the module doc and
    /// [`super::member_context`]).
    Name { name: String, range: TextRange },
    /// A **call-result** receiver (`Text('x').`, `Text('x').id('a').`): the
    /// receiver expression's projected type supplies the members, through the
    /// shared expression projection. `receiver_end` is the token index of the
    /// expression's last token (the `)` of the call, or the `}` of an ArkUI
    /// trailing body), which is what
    /// [`SdkSurface::project_expression`](crate::analysis::sdk_surface::SdkSurface::project_expression)
    /// walks from. `new X().` resolves the class `X` the same way.
    Call { receiver_end: usize },
}

/// A completion answer plus whether it is the whole one.
///
/// [`complete`](Self::complete) is `true` exactly when no contributing surface
/// reported a truncation or degradation: the published project input table
/// ([`AnalysisSnapshot::project_inputs_complete`]), the SDK ambient surface
/// ([`AnalysisSnapshot::sdk_ambient_complete`]), the ambient completion cap
/// ([`MAX_AMBIENT_COMPLETIONS`]), a [`MemberSurface`] whose `complete` is
/// `false` or whose `degraded` list is non-empty (including the
/// [`MAX_HERITAGE_DEPTH`]/[`MAX_SURFACE_MEMBERS`] bounds), and the bounded
/// cross-file candidate walk. One
/// incomplete contributor makes the whole answer incomplete.
///
/// A **fail-closed empty** member answer is complete only when both published
/// tables were fully observed, because a declaration the truncated table never
/// published could still declare the member. An answer whose contributing
/// surfaces are all local — an empty prefix over the caret file's own binder, an
/// in-file object literal's members — is complete without consulting the project
/// table. The server layer owns the `CompletionList { is_incomplete: !complete }`
/// projection.
///
/// [`MAX_HERITAGE_DEPTH`]: crate::analysis::sdk_surface::MAX_HERITAGE_DEPTH
/// [`MAX_SURFACE_MEMBERS`]: crate::analysis::sdk_surface::MAX_SURFACE_MEMBERS
#[derive(Clone, Debug, Default)]
pub struct CompletionOutcome {
    pub items: Vec<lsp_types::CompletionItem>,
    pub complete: bool,
}

impl CompletionOutcome {
    /// The empty complete answer (no contributing surface).
    fn none() -> CompletionOutcome {
        CompletionOutcome {
            items: Vec::new(),
            complete: true,
        }
    }
}

struct CompletionTraceStart {
    queries: [QueryStat; QueryKind::COUNT],
    catalog_builds: usize,
    path_index_builds: usize,
    surface: SurfaceCounters,
    parse: ParseCacheStats,
    member_candidates: MemberCandidateStats,
    module_loads: ModuleLoadCacheStats,
    semantic: SemanticCacheStats,
    inference: InferenceMemoStats,
}

fn completion_trace_enabled() -> bool {
    query_trace_enabled()
}

fn completion_trace_start(snapshot: &AnalysisSnapshot) -> CompletionTraceStart {
    CompletionTraceStart {
        queries: std::array::from_fn(|index| snapshot.query_stat(QueryKind::ALL[index])),
        catalog_builds: snapshot.import_catalog_builds(),
        path_index_builds: snapshot.import_path_index_builds(),
        surface: snapshot.surface_counters(),
        parse: snapshot.parse_cache().stats(),
        member_candidates: snapshot.member_candidate_stats(),
        module_loads: snapshot.module_load_cache_stats(),
        semantic: snapshot.semantic_cache().stats(),
        inference: snapshot.inference_memo().stats(),
    }
}

fn count_delta(end: usize, start: usize) -> usize {
    end.saturating_sub(start)
}

fn u64_delta(end: u64, start: u64) -> u64 {
    end.saturating_sub(start)
}

fn completion_cache_trace_line(
    snapshot: &AnalysisSnapshot,
    start: &CompletionTraceStart,
) -> String {
    let surface = snapshot.surface_counters();
    let parse = snapshot.parse_cache().stats();
    let member = snapshot.member_candidate_stats();
    let module_loads = snapshot.module_load_cache_stats();
    let semantic = snapshot.semantic_cache().stats();
    let inference = snapshot.inference_memo().stats();
    format!(
        "hapx-completion-cache path_builds={} surface_candidate_queries={} \
         surface_cache_hits={} surface_cache_misses={} surface_exact_rebuilds={} \
         surface_fallback_rebuilds={} surface_targeted_rebuilds={} \
         surface_resident_bytes={} parse_entries={}->{} parse_hits={} \
         parse_evictions={} parse_bytes={}->{} parse_budget_bytes={} \
         member_first_preparations={} member_maintenances={} member_lookups={} \
         member_misses={} member_fallbacks={} member_candidate_entries={} \
         member_query_text_bytes={} member_query_lex_files={} member_query_lex_bytes={} \
         member_spelling_hits={} member_spelling_misses={} member_reference_hits={} \
         member_reference_misses={} member_resident_bytes={} member_in_flight_bytes={} \
         member_budget_bytes={} jsdoc_type_hits={} jsdoc_type_misses={} \
         jsdoc_type_evictions={} jsdoc_type_resident_bytes={} module_cache_hits={} \
         module_cache_misses={} module_cache_evictions={} module_rejected_admissions={} \
         module_entries={}->{} module_bytes={}->{} module_budget_bytes={} \
         semantic_lowering_hits={} semantic_lowering_builds={} semantic_lowering_joined={} \
         semantic_binder_hits={} semantic_binder_builds={} semantic_body_hits={} \
         semantic_body_builds={} semantic_type_hits={} semantic_type_builds={} \
         semantic_private_builds={} semantic_evictions={} semantic_entries={}->{} \
         semantic_bytes={}->{} semantic_budget_bytes={} inference_hits={} \
         inference_misses={} inference_recomputes={} inference_evictions={} \
         inference_entries={}->{} inference_bytes={}->{}",
        count_delta(snapshot.import_path_index_builds(), start.path_index_builds),
        count_delta(surface.candidate_queries, start.surface.candidate_queries),
        count_delta(surface.cache_hits, start.surface.cache_hits),
        count_delta(surface.cache_misses, start.surface.cache_misses),
        count_delta(surface.exact_rebuilds, start.surface.exact_rebuilds),
        count_delta(surface.fallback_rebuilds, start.surface.fallback_rebuilds),
        count_delta(surface.targeted_rebuilds, start.surface.targeted_rebuilds),
        surface.resident_bytes,
        start.parse.entries,
        parse.entries,
        count_delta(parse.hits, start.parse.hits),
        count_delta(parse.evictions, start.parse.evictions),
        start.parse.accounted_bytes,
        parse.accounted_bytes,
        parse.budget_bytes,
        count_delta(
            member.first_preparations,
            start.member_candidates.first_preparations
        ),
        count_delta(
            member.incremental_maintenances,
            start.member_candidates.incremental_maintenances
        ),
        count_delta(member.lookups, start.member_candidates.lookups),
        count_delta(member.cache_misses, start.member_candidates.cache_misses),
        count_delta(
            member.conservative_fallbacks,
            start.member_candidates.conservative_fallbacks
        ),
        count_delta(
            member.candidate_entries_visited,
            start.member_candidates.candidate_entries_visited
        ),
        count_delta(
            member.query_text_bytes,
            start.member_candidates.query_text_bytes
        ),
        count_delta(
            member.query_lex_files,
            start.member_candidates.query_lex_files
        ),
        count_delta(
            member.query_lex_bytes,
            start.member_candidates.query_lex_bytes
        ),
        count_delta(
            member.spelling_cache_hits,
            start.member_candidates.spelling_cache_hits
        ),
        count_delta(
            member.spelling_cache_misses,
            start.member_candidates.spelling_cache_misses
        ),
        count_delta(
            member.member_reference_cache_hits,
            start.member_candidates.member_reference_cache_hits
        ),
        count_delta(
            member.member_reference_cache_misses,
            start.member_candidates.member_reference_cache_misses
        ),
        member.resident_bytes,
        member.in_flight_bytes,
        member.budget_bytes,
        count_delta(
            member.jsdoc_type_parse_cache_hits,
            start.member_candidates.jsdoc_type_parse_cache_hits
        ),
        count_delta(
            member.jsdoc_type_parse_cache_misses,
            start.member_candidates.jsdoc_type_parse_cache_misses
        ),
        count_delta(
            member.jsdoc_type_parse_cache_evictions,
            start.member_candidates.jsdoc_type_parse_cache_evictions
        ),
        member.jsdoc_type_resident_bytes,
        u64_delta(module_loads.hits, start.module_loads.hits),
        u64_delta(module_loads.misses, start.module_loads.misses),
        u64_delta(module_loads.evictions, start.module_loads.evictions),
        u64_delta(
            module_loads.rejected_admissions,
            start.module_loads.rejected_admissions
        ),
        start.module_loads.entries,
        module_loads.entries,
        start.module_loads.resident_bytes,
        module_loads.resident_bytes,
        module_loads.budget_bytes,
        count_delta(semantic.lowering_hits, start.semantic.lowering_hits),
        count_delta(semantic.lowering_builds, start.semantic.lowering_builds),
        count_delta(semantic.lowering_joined, start.semantic.lowering_joined),
        count_delta(semantic.binder_hits, start.semantic.binder_hits),
        count_delta(semantic.binder_builds, start.semantic.binder_builds),
        count_delta(semantic.body_hits, start.semantic.body_hits),
        count_delta(semantic.body_builds, start.semantic.body_builds),
        count_delta(
            semantic.type_diagnostics_hits,
            start.semantic.type_diagnostics_hits
        ),
        count_delta(
            semantic.type_diagnostics_builds,
            start.semantic.type_diagnostics_builds
        ),
        count_delta(semantic.private_builds, start.semantic.private_builds),
        count_delta(semantic.evictions, start.semantic.evictions),
        start.semantic.entries,
        semantic.entries,
        start.semantic.resident_bytes,
        semantic.resident_bytes,
        semantic.budget_bytes,
        count_delta(inference.hits, start.inference.hits),
        count_delta(inference.misses, start.inference.misses),
        count_delta(inference.recomputes, start.inference.recomputes),
        count_delta(inference.evictions, start.inference.evictions),
        start.inference.entries,
        inference.entries,
        start.inference.retained_bytes,
        inference.retained_bytes
    )
}

fn completion_trace_finish(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    outcome: &CompletionOutcome,
    start: &CompletionTraceStart,
) {
    let mut executions = Vec::new();
    let mut hits = Vec::new();
    for kind in QueryKind::ALL {
        let end = snapshot.query_stat(kind);
        let before = start.queries[kind.index()];
        if end.executions != before.executions {
            executions.push(format!(
                "{}={}",
                kind.name(),
                end.executions - before.executions
            ));
        }
        if end.hits != before.hits {
            hits.push(format!("{}={}", kind.name(), end.hits - before.hits));
        }
    }
    eprintln!(
        "hapx-completion uri={uri} line={} character={} items={} complete={} \
         catalog_builds={} query_executions=[{}] query_hits=[{}]",
        position.line,
        position.character,
        outcome.items.len(),
        outcome.complete,
        snapshot
            .import_catalog_builds()
            .saturating_sub(start.catalog_builds),
        executions.join(","),
        hits.join(",")
    );
    eprintln!("{}", completion_cache_trace_line(snapshot, start));
}

/// `textDocument/completion` for `uri` answered as a [`CompletionOutcome`]:
/// the completion items at `position` plus whether they are the whole list.
///
/// This is the entry the pipeline uses; [`completion`] is the thin item-only
/// wrapper, so the two can never disagree about the list. Empty (and complete)
/// when the document is missing, the caret is inside trivia, or a member request
/// has no structural or inferred target.
pub fn completion_outcome(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> CompletionOutcome {
    let trace_enabled = completion_trace_enabled();
    let trace_start = trace_enabled.then(|| completion_trace_start(snapshot));
    let outcome = completion_outcome_inner(snapshot, uri, position, trace_enabled);
    if let Some(start) = trace_start {
        completion_trace_finish(snapshot, uri, position, &outcome, &start);
    }
    outcome
}

fn completion_outcome_inner(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    trace_enabled: bool,
) -> CompletionOutcome {
    let Some(doc) = snapshot.document(uri) else {
        return CompletionOutcome::none();
    };
    // One request context: the caret is the request's only lex of this
    // document, and the cross-file candidate query below reads the navigation
    // core's single module graph instead of building one of its own.
    let context = RequestContext::new(snapshot);
    let caret = context.caret(doc, position);
    // The import contexts come first: a caret inside a static specifier or a
    // named clause is a different question from a name use, and a caret on an
    // ordinary identifier is the one that also gets auto-import candidates.
    let auto_import = classify_caret_import_context(&context, uri, &caret);
    if let Some(decorator) = decorator_context(&caret) {
        let auto_import = match &auto_import {
            CaretImport::UnboundName { auto, .. } => Some(auto),
            _ => None,
        };
        return decorator_items(&context, uri, &caret, decorator, auto_import);
    }
    match auto_import {
        CaretImport::ModuleSpecifier {
            typed,
            suffix,
            replace,
        } => {
            return match context.graph().load_uri(uri) {
                Some(main) => {
                    module_specifier_items(&context, doc, &main, &typed, &suffix, replace)
                }
                None => CompletionOutcome::none(),
            };
        }
        CaretImport::NamedBinding(position) | CaretImport::NamedExportBinding(position) => {
            return match context.graph().load_uri(uri) {
                Some(main) => named_clause_items(&context, doc, &main, &position),
                None => CompletionOutcome::none(),
            };
        }
        CaretImport::UnboundName { typed, auto } => {
            if caret_is_leading_edge(&caret) {
                return scope_items(&context, uri, &caret, "", None, trace_enabled);
            }
            return scope_items(&context, uri, &caret, &typed, Some(auto), trace_enabled);
        }
        CaretImport::Silent => return CompletionOutcome::none(),
        CaretImport::None => {}
    }
    let Some((prefix, at)) = completion_context(&caret) else {
        return CompletionOutcome::none();
    };
    let outcome = match at {
        Context::Scope => {
            return scope_items(&context, uri, &caret, prefix, None, trace_enabled);
        }
        Context::Member(None) => return CompletionOutcome::none(),
        Context::Member(Some(target)) => match target {
            MemberTarget::This => {
                let parsed = parsed_items(snapshot, uri, caret.text());
                let enclosing = enclosing_type(&parsed, u32::from(caret.offset()) as usize);
                if let Some(name) = enclosing
                    .as_ref()
                    .and_then(|declaration| declaration.name.as_deref())
                {
                    let annotation = MemberContext::at(
                        &parsed,
                        caret.tokens(),
                        caret.text(),
                        u32::from(caret.offset()) as usize,
                    );
                    let (items, complete) =
                        sdk_member_items(&context, uri, name, &annotation, prefix);
                    return member_replacement(CompletionOutcome { items, complete });
                }
                // An anonymous enclosing type declares no name to traverse
                // through the shared surface. Its direct members remain the
                // only locally provable list.
                CompletionOutcome {
                    items: enclosing
                        .map(member_items)
                        .map(rendered_members)
                        .unwrap_or_default(),
                    complete: true,
                }
            }
            MemberTarget::ThisMember { chain } => {
                // The chain after `this` names a member of the enclosing type,
                // so its members are the declared type of that member. Asking
                // the shared surface for `Owner.sampleItem` reads the same
                // declaration a written access would and keeps the member
                // model single-sourced.
                let parsed = parsed_items(snapshot, uri, caret.text());
                let offset = u32::from(caret.offset()) as usize;
                let Some(owner) =
                    enclosing_type(&parsed, offset).and_then(|item| item.name.as_deref())
                else {
                    // An anonymous enclosing type declares no name to resolve
                    // the member read through, and an unresolved member list is
                    // not provably the whole surface.
                    return member_replacement(CompletionOutcome {
                        items: Vec::new(),
                        complete: false,
                    });
                };
                let annotation = MemberContext::at(&parsed, caret.tokens(), caret.text(), offset);
                let name = format!("{owner}.{chain}");
                let (items, complete) = sdk_member_items(&context, uri, &name, &annotation, prefix);
                return member_replacement(CompletionOutcome { items, complete });
            }
            MemberTarget::Name { name, range } => {
                // A receiver the file binds by a **type-only** import binding
                // is no value receiver: `ns.Widget` at a value position
                // names no member of a value, so the member list fails closed
                // exactly as the bare-name scope list does. The question is the
                // shared gate's, asked by the receiver chain's **head** name —
                // the name the projection would have to resolve as a value — at
                // the chain's own token, which is one occurrence space for every
                // identifier of a single chain.
                if let Some(main) = context.graph().load_uri(uri)
                    && let Some(head) = name.split('.').next()
                    && import_binding_is_hidden(
                        &main,
                        head,
                        TextPosition::from(u32::from(range.start())),
                    )
                {
                    return CompletionOutcome::none();
                }
                if let Some(items) = inferred_member_items(snapshot, uri, range)
                    && !items.is_empty()
                {
                    // An in-file object literal's own property set (also a
                    // chained read like `outer.inner`): a local proof, with
                    // nothing the project table could add. An empty inferred
                    // set is not such a proof: callable declaration merging
                    // (`function Util` + `namespace Util`) carries members on
                    // the declaration group rather than the function type, so
                    // let the shared surface answer it below.
                    CompletionOutcome {
                        items: rank_matches(items, prefix),
                        complete: true,
                    }
                } else {
                    let parsed = parsed_items(snapshot, uri, caret.text());
                    // What the caret's own declaration knows about the request:
                    // a parameter's type annotation is a type position, and its
                    // body's reads of that parameter are the request's usage
                    // evidence.
                    let annotation = MemberContext::at(
                        &parsed,
                        caret.tokens(),
                        caret.text(),
                        u32::from(caret.offset()) as usize,
                    );
                    let (items, complete) =
                        sdk_member_items(&context, uri, &name, &annotation, prefix);
                    CompletionOutcome { items, complete }
                }
            }
            MemberTarget::Call { receiver_end } => {
                let (items, complete) =
                    sdk_expression_items(&context, uri, caret.tokens(), caret.text(), receiver_end);
                CompletionOutcome {
                    items: rank_matches(items, prefix),
                    complete,
                }
            }
        },
    };
    member_replacement(outcome)
}

fn member_replacement(mut outcome: CompletionOutcome) -> CompletionOutcome {
    for item in &mut outcome.items {
        if item.text_edit.is_none() && item.insert_text.is_none() {
            item.insert_text = Some(member_insert_text(item));
        }
    }
    outcome
}

fn member_insert_text(item: &lsp_types::CompletionItem) -> String {
    let name = completion_match_text(item);
    if item.kind == Some(lsp_types::CompletionItemKind::METHOD) {
        format!("{name}()")
    } else {
        name.to_owned()
    }
}

fn set_completion_replacement(items: &mut [lsp_types::CompletionItem], range: lsp_types::Range) {
    for item in items {
        if item.text_edit.is_none() {
            item.text_edit = Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                range,
                new_text: item
                    .insert_text
                    .as_deref()
                    .unwrap_or_else(|| completion_match_text(item))
                    .to_owned(),
            }));
        }
    }
}

fn completion_match_text(item: &lsp_types::CompletionItem) -> &str {
    item.filter_text.as_deref().unwrap_or(&item.label)
}

/// Whether the caret is exactly at the start of the identifier token on its
/// right. The import classifier still reports that token's full spelling, so
/// this check must precede its use as a typed completion prefix.
fn caret_is_leading_edge(caret: &Caret<'_>) -> bool {
    caret
        .tokens()
        .iter()
        .any(|token| token.kind == TokenKind::Ident && token.range.start() == caret.offset())
}

/// The import context of one caret, in the shape [`completion_outcome`]
/// dispatches on.
enum CaretImport {
    ModuleSpecifier {
        typed: String,
        suffix: String,
        replace: TextRange,
    },
    NamedBinding(NamedClausePosition),
    NamedExportBinding(NamedClausePosition),
    UnboundName {
        typed: String,
        auto: AutoImport,
    },
    Silent,
    None,
}

/// Classify the caret through the import context classifier, or [`CaretImport::None`]
/// when the caret is not a position the import features answer.
fn classify_caret_import_context(
    context: &RequestContext<'_>,
    uri: &str,
    caret: &Caret<'_>,
) -> CaretImport {
    let Some(main) = context.graph().load_uri(uri) else {
        return CaretImport::None;
    };
    let input = ImportContextInput {
        file: &main,
        text: caret.text(),
        tokens: caret.tokens(),
        offset: caret.offset(),
    };
    if !in_clause_declaration(&main, caret.offset())
        && declaration_name_at(&input, u32::from(caret.offset()) as usize)
    {
        return CaretImport::Silent;
    }
    match classify_import_context(&input) {
        Some(ImportCompletionContext::ModuleSpecifier {
            typed,
            suffix,
            replace,
        }) => CaretImport::ModuleSpecifier {
            typed,
            suffix,
            replace,
        },
        Some(ImportCompletionContext::NamedBinding(position)) => {
            CaretImport::NamedBinding(position)
        }
        Some(ImportCompletionContext::NamedExportBinding(position)) => {
            CaretImport::NamedExportBinding(position)
        }
        Some(ImportCompletionContext::UnboundName {
            typed,
            replace,
            namespace,
        }) => {
            // A caret on a clause name that is neither a specifier nor a named
            // position (the default binding, an alias, a clause the parser
            // recovered) is still **inside** an import/export declaration: no
            // import may be inserted for it. The ordinary scope list keeps
            // working there, which is what completes the binding the caret
            // already spells.
            if in_clause_declaration(&main, caret.offset()) {
                return CaretImport::Silent;
            }
            CaretImport::UnboundName {
                typed,
                auto: AutoImport {
                    replace,
                    namespace,
                    name_context: crate::analysis::imports::context::ImportNameContext::at(
                        input.tokens,
                        replace,
                    ),
                },
            }
        }
        None => CaretImport::None,
    }
}

/// `textDocument/completion` for `uri`: the completion items at `position`,
/// filtered by the prefix under the caret. Empty under the same conditions as
/// [`completion_outcome`], whose item-only view this is; callers that project
/// `CompletionList::is_incomplete` should call that entry instead.
pub fn completion(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Vec<lsp_types::CompletionItem> {
    completion_outcome(snapshot, uri, position).items
}

/// The parsed module items for `uri`; empty when the parse inputs are missing
/// (member completion then finds no target). Shared with the automatic-import
/// code action, which reads the same clause and insertion spans.
///
/// The parse is the snapshot's, through its parse entry point, which resolves
/// exactly the open document's own text for `uri` — including a non-canonical
/// client URI, found by path. A text the snapshot does not hold is **not**
/// parsed here (fail closed, reported in debug builds): an uncached parse beside
/// the snapshot's entries would contradict the `analysis::query` contract.
pub(crate) fn parsed_items(snapshot: &AnalysisSnapshot, uri: &str, text: &str) -> Vec<Item> {
    let Some(parsed) = snapshot.parse_uri(uri) else {
        return Vec::new();
    };
    debug_assert_eq!(
        &*parsed.text, text,
        "parsed_items called with a text the snapshot does not hold for {uri}"
    );
    if &*parsed.text != text {
        return Vec::new();
    }
    parsed.output.module.items.clone()
}

/// The versioned `CompletionItem.data` envelope of an import item (module doc:
/// schema [`DATA_SCHEMA`], version [`DATA_VERSION`], origin [`ORIGIN_IMPORT`]).
///
/// Unknown extra fields are ignored, so a newer client may carry more; every
/// field below must be present with these types for [`resolve`] to trust the
/// envelope at all.
#[derive(serde::Deserialize)]
struct ItemData {
    schema: String,
    version: u32,
    origin: String,
    /// The document the completion ran for.
    uri: String,
    /// The verified specifier the item's edit spells.
    specifier: String,
    /// The module target the specifier resolved to (the file the import binds).
    target: String,
    /// The importing module the answer belongs to; empty for a file outside
    /// every module (a detached/test-tree file, whose context is unknown).
    module: String,
    /// The importing module's served [`ModuleConfigId`] (which includes the
    /// dependency-fact generation); empty when no configuration is claimed.
    config: String,
    /// The exported name the item imports.
    exported: String,
    /// The local name the item binds.
    #[serde(default)]
    local: Option<String>,
    /// The clause form the item's edit used.
    #[serde(default)]
    form: Option<String>,
    /// The declaration site the candidate resolved to.
    declaration: DeclarationData,
    /// API-applicability identity when the item was annotated or filtered
    /// against the project's context. Resolve re-reads it under
    /// the **current** context, never under the stamped one.
    #[serde(default)]
    applicability: Option<SdkItemData>,
}

/// The declaration identity inside [`ItemData`].
#[derive(serde::Deserialize, PartialEq, Eq)]
struct DeclarationData {
    path: String,
    start: u32,
    end: u32,
}

/// `completionItem/resolve` for one item [`completion`] returned: re-derive the
/// import item's `documentation` (the source module) and `detail` (the
/// declaration's signature) from the current snapshot.
///
/// The answer *is* the item, with the envelope only *locating* the candidate.
/// Every field is verified against the current snapshot first: a document no
/// longer open, an unknown schema, another version, another origin and a
/// malformed envelope return the item **unchanged**; so does a specifier that no
/// longer resolves to the envelope's target, or a target whose surface no longer
/// publishes the exported name at the same declaration site. Resolve only fills
/// `detail`/`documentation`; the item's edits are never touched.
pub fn resolve(
    snapshot: &AnalysisSnapshot,
    item: lsp_types::CompletionItem,
) -> lsp_types::CompletionItem {
    if let Some(data) = item
        .data
        .as_ref()
        .and_then(|value| serde_json::from_value::<SdkItemData>(value.clone()).ok())
        .filter(|data| {
            data.schema == DATA_SCHEMA && data.version == DATA_VERSION && data.origin == ORIGIN_SDK
        })
    {
        return resolve_sdk_item(snapshot, item, data);
    }
    let Some(data) = item
        .data
        .as_ref()
        .and_then(|value| serde_json::from_value::<ItemData>(value.clone()).ok())
        .filter(|data| {
            data.schema == DATA_SCHEMA
                && data.version == DATA_VERSION
                && data.origin == ORIGIN_IMPORT
        })
    else {
        return item;
    };
    // The envelope is anchored to the document completion ran for: a document
    // that is no longer open cannot be re-queried.
    if snapshot.document(&data.uri).is_none() {
        return item;
    }
    // The configuration the item was built under must still be the served one
    // `ModuleConfigId` includes the dependency-fact generation, so
    // one comparison covers "a declaration, a lock, an install layout or the
    // selection moved": a stale item is returned unchanged (fail closed).
    let plan = snapshot.dependency_plan();
    if data.module.is_empty() {
        if !data.config.is_empty() {
            return item;
        }
    } else {
        let current = plan
            .active_config(&data.module)
            .map(|config| config.id.as_str())
            .unwrap_or("");
        if current != data.config {
            return item;
        }
        // A **package** specifier must still be a declared spelling for that
        // module: a package dropped from the manifest stops describing even
        // when the declaration site itself did not move. An SDK specifier or a
        // workspace-relative target is not declaration-gated, so it is not
        // re-checked here.
        if !data.specifier.starts_with('.')
            && snapshot
                .resolution_packages()
                .package_for_file(Path::new(&data.target))
                .is_some()
        {
            let root = crate::resolution::packages::split_package_subpath(&data.specifier)
                .map(|(name, _)| name)
                .unwrap_or(data.specifier.as_str());
            if !plan
                .surface_for(&data.module)
                .is_some_and(|surface| surface.contains(root))
            {
                return item;
            }
        }
    }
    let context = RequestContext::new(snapshot);
    let graph = context.graph();
    let Some(main) = graph.load_uri(&data.uri) else {
        return item;
    };
    let specifier_target =
        graph.resolve_specifier(&main, &data.specifier, TextRange::empty(0u32.into()));
    let target = crate::text::normalize_path_spelling(Path::new(&data.target));
    if specifier_target
        .as_deref()
        .map(crate::text::normalize_path_spelling)
        != Some(target.clone())
    {
        return item;
    }
    let Some(target_file) = graph.load(&target) else {
        return item;
    };
    let Some(export) =
        crate::analysis::imports::catalog::find_export(graph, &target_file, &data.exported)
    else {
        return item;
    };
    let current = DeclarationData {
        path: native_path_display(&export.declaration.path),
        start: u32::from(export.declaration.name_range.start()),
        end: u32::from(export.declaration.name_range.end()),
    };
    if current != data.declaration {
        return item;
    }
    let note = format!("from '{}'", data.specifier);
    // The envelope's local name and clause form are read so a malformed
    // envelope is rejected as a whole (they are part of its shape) and so the
    // documentation can name the alias a collision produced.
    let local = data.local.as_deref().unwrap_or(&data.exported);
    let alias_note = if local == data.exported {
        String::new()
    } else {
        format!(" (imported as `{local}`)")
    };
    let form_note = match data.form.as_deref() {
        Some("type-only-named") | Some("type-only-default") => " (type-only)",
        _ => "",
    };
    let mut resolved = item;
    resolved.detail = Some(export.signature.clone().unwrap_or_else(|| note.clone()));
    resolved.documentation = Some(lsp_types::Documentation::String(format!(
        "{note}{alias_note}{form_note}\n\nDeclared in {}",
        native_path_display(&export.declaration.path)
    )));
    apply_resolved_applicability(snapshot, &mut resolved, data.applicability.as_ref());
    resolved
}

/// Re-evaluate one SDK-origin item under the current project context.
///
/// The envelope's `base_detail`/`base_documentation` are the unannotated
/// fields, so the answer never stacks an old requirement note. A document that
/// is no longer open, a context that can no longer decide, or a declaration
/// site that has moved all fall back to the base item: a stale envelope cannot
/// reproduce the old context's claim.
fn resolve_sdk_item(
    snapshot: &AnalysisSnapshot,
    mut item: lsp_types::CompletionItem,
    data: SdkItemData,
) -> lsp_types::CompletionItem {
    item.detail = Some(data.base_detail.clone());
    item.documentation = data
        .base_documentation
        .clone()
        .map(lsp_types::Documentation::String);
    if snapshot.document(&data.uri).is_none() {
        return item;
    }
    let context = RequestContext::new(snapshot);
    apply_current_applicability(snapshot, &context, &mut item, &data, true);
    item
}

/// Append the current context's requirement note to an import item's
/// re-derived detail.
fn apply_resolved_applicability(
    snapshot: &AnalysisSnapshot,
    item: &mut lsp_types::CompletionItem,
    data: Option<&SdkItemData>,
) {
    let Some(data) = data else {
        return;
    };
    if snapshot.document(&data.uri).is_none() {
        return;
    }
    let context = RequestContext::new(snapshot);
    apply_current_applicability(snapshot, &context, item, data, false);
}

fn apply_current_applicability(
    _snapshot: &AnalysisSnapshot,
    context: &RequestContext<'_>,
    item: &mut lsp_types::CompletionItem,
    data: &SdkItemData,
    strip_base: bool,
) {
    let Some(session) = context.applicability(&data.uri) else {
        return;
    };
    // All-or-nothing: a group envelope is one declaration identity. If any
    // site is malformed or no longer published, the whole annotation is
    // dropped rather than re-evaluating a subset that would answer a different
    // group.
    let mut declarations = Vec::with_capacity(data.sites.len());
    for site in &data.sites {
        let Some(site) = site.clone().into_site() else {
            return;
        };
        let Some(declaration) = session.declaration_for_site(&site) else {
            return;
        };
        declarations.push(declaration);
    }
    if declarations.is_empty() {
        return;
    }
    let facts = session.evaluate_group(&declarations, &ProtectionFacts::default());
    let base = if strip_base {
        data.base_detail.clone()
    } else {
        item.detail.clone().unwrap_or_default()
    };
    match facts.verdict {
        CandidateVerdict::Excluded => {
            item.detail = Some(format!(
                "{base} — not available in the current configuration"
            ));
        }
        CandidateVerdict::Conditional => {
            item.detail = Some(annotate_detail(&base, &facts));
        }
        CandidateVerdict::Available | CandidateVerdict::Unknown => {
            if strip_base {
                item.detail = Some(base);
            }
        }
    }
}

/// Scope, cross-file, and keyword items for `prefix` at `position`: the
/// binder's symbols visible from the caret (shared resolver, no duplicated
/// DFS), then — for a typed prefix — the cross-file export candidates, then
/// matching keywords as a deduplicated fallback. A leading-edge caret with
/// semantic candidates receives no keyword filler, and an empty prefix never
/// builds the cross-file import catalog. `complete` is the conjunction of the
/// contributing bounded surfaces.
fn scope_items(
    context: &RequestContext<'_>,
    uri: &str,
    caret: &Caret<'_>,
    prefix: &str,
    auto_import: Option<AutoImport>,
    trace_enabled: bool,
) -> CompletionOutcome {
    let trace_started = trace_enabled.then(Instant::now);
    let Some(doc) = context.snapshot().document(uri) else {
        return CompletionOutcome::none();
    };
    let position = caret.offset();
    let mut items = Vec::new();
    let mut bound = HashSet::new();
    let mut complete = true;
    let semantics_started = trace_enabled.then(Instant::now);
    let semantics = context.semantics();
    let semantics_elapsed = semantics_started.map(|start| start.elapsed());
    let symbols_started = trace_enabled.then(Instant::now);
    let mut visible_count = 0usize;
    if let Some(scope) = bound_scope(&semantics, uri) {
        // The caret's own file, for the one value/type-position gate the scope
        // list shares with the navigation core: a `type`-only import
        // binding introduces no value, so it is not offered in a **value**
        // position. Without the file the list keeps the historical answer — the
        // gate cannot be asked, and dropping a candidate on a failed read would
        // be the guess this read avoids.
        let main = context.graph().load_uri(uri);
        let mut symbols = Vec::new();
        for symbol in visible_symbols(&scope, position) {
            visible_count += 1;
            // The name stays **bound** even when the binding is not offered: the
            // file still binds it, so an auto-import candidate must not plan a
            // second declaration of the same name beside it, and the collision
            // rule reads this set.
            bound.insert(symbol.name.clone());
            // Naming a local binding does not use the binding being declared.
            if matches!(
                symbol.kind,
                SymbolKind::Const | SymbolKind::Let | SymbolKind::Var | SymbolKind::Parameter
            ) && symbol.identity.start() <= position
                && position <= symbol.identity.end()
            {
                continue;
            }
            if main
                .as_deref()
                .is_some_and(|main| !symbol_answers_at(main, symbol, position))
            {
                continue;
            }
            let label = scope_label(context, main.as_deref(), caret.text(), position, symbol);
            symbols.push(scope_item(symbol, label));
        }
        items.extend(rank_matches(symbols, prefix));
    }
    let symbols_elapsed = symbols_started.map(|start| start.elapsed());
    // A typed prefix enumerates the SDK ambient surface and the import catalog.
    // At an empty prefix the project and SDK tables contribute context before
    // keywords; the ArkUI editor offers those globals and enclosing members
    // when editing a blank site. Truncated tables still contribute the rows
    // they observed, and `complete=false` prevents the partial answer from
    // being represented as authoritative.
    let contextual_empty = prefix.is_empty();
    if !prefix.is_empty() || contextual_empty {
        complete &= context.snapshot().project_inputs_complete();
        complete &= context.snapshot().sdk_ambient_complete();
        let applicable = context.applicability(uri);
        let (mut ambient, ambient_complete) = ambient_surface_items(
            context,
            uri,
            prefix,
            &bound,
            applicable.as_ref(),
            trace_enabled,
        );
        complete &= ambient_complete;
        if let Some(auto) = &auto_import
            && auto.name_context.is_decorator()
        {
            ambient.retain(|item| {
                !auto.name_context.allows(
                    context.snapshot().sdk.ambient_index(),
                    context.graph(),
                    &item.label,
                )
            });
        }
        for item in &ambient {
            bound.insert(item.label.clone());
        }

        let enclosing = if contextual_empty {
            let parsed = parsed_items(context.snapshot(), uri, caret.text());
            enclosing_type(&parsed, u32::from(position) as usize)
                .and_then(|declaration| declaration.name.as_deref())
                .map(|name| {
                    let annotation = MemberContext::at(
                        &parsed,
                        caret.tokens(),
                        caret.text(),
                        u32::from(position) as usize,
                    );
                    sdk_member_items(context, uri, name, &annotation, "")
                })
        } else {
            None
        };
        let members_first = matches!(
            caret.token_before().map(|at| caret.tokens()[at.index].kind),
            Some(TokenKind::LBrace | TokenKind::RBrace)
        );
        if members_first && let Some((members, members_complete)) = enclosing {
            complete &= members_complete;
            extend_unique(&mut items, members);
            extend_unique(&mut items, ambient);
        } else {
            extend_unique(&mut items, ambient);
            if let Some((members, members_complete)) = enclosing {
                complete &= members_complete;
                extend_unique(&mut items, members);
            }
        }
        if !prefix.is_empty()
            && let Some(auto) = &auto_import
            && let Some(main) = context.graph().load_uri(uri)
        {
            let imported = auto_import_items(context, doc, &main, prefix, &bound, auto, None);
            complete &= imported.complete;
            items.extend(imported.items);
        }
    }
    if !caret_is_leading_edge(caret) || items.is_empty() {
        extend_unique(&mut items, rank_matches(keyword_items(), prefix));
    }
    if let Some(at) = caret.prefix_token() {
        let token = &caret.tokens()[at.index];
        if token.kind == TokenKind::Ident {
            set_completion_replacement(&mut items, to_lsp_range(doc, token.range));
        }
    }
    if let (Some(start), Some(semantics_elapsed), Some(symbols_elapsed)) =
        (trace_started, semantics_elapsed, symbols_elapsed)
    {
        eprintln!(
            "hapx-completion-scope visible_symbols={visible_count} items={} semantic_us={} \
             symbols_us={} elapsed_us={}",
            items.len(),
            semantics_elapsed.as_micros(),
            symbols_elapsed.as_micros(),
            start.elapsed().as_micros()
        );
    }
    CompletionOutcome { items, complete }
}

/// Append the items whose spelling no earlier item already carries. The
/// spelling is [`completion_match_text`], not `label`: a rendered label
/// (`type: 1`) still makes the bare spelling (`type`) taken, so the keyword
/// fallback cannot repeat a visible declaration.
fn extend_unique(
    items: &mut Vec<lsp_types::CompletionItem>,
    extra: Vec<lsp_types::CompletionItem>,
) {
    let mut seen: HashSet<String> = items
        .iter()
        .map(|item| completion_match_text(item).to_owned())
        .collect();
    items.extend(
        extra
            .into_iter()
            .filter(|item| seen.insert(completion_match_text(item).to_owned())),
    );
}

#[derive(Debug, Default, PartialEq, Eq)]
struct AmbientScanStats {
    name_scans: usize,
    candidates: usize,
    tier0_matches: usize,
    tier1_candidates: usize,
    tier2_candidates: usize,
    declarations_resolved: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum AmbientCandidateOutcome {
    Emitted,
    Skipped,
    MissingSurface,
}

#[derive(Debug)]
struct AmbientScanResult<'a> {
    candidates: [Vec<&'a str>; 3],
    stats: AmbientScanStats,
    complete: bool,
}

/// The published ambient/global names (`Text`, `Column`, `Resource`, …) that
/// match `prefix` and the caret's scope does not already bind, as completion
/// items carrying the declaration's kind and rendered signature
/// ([`SdkSurface::ambient_completion`]), with whether the list is the whole one.
///
/// Gated on a typed prefix and bounded by [`MAX_AMBIENT_COMPLETIONS`] over the
/// graph's sorted names, so the list is deterministic. Only a name that **spells
/// a bare identifier** is a candidate: the index also holds qualified nested
/// members (`Hilog.info`), which are reached by asking for the head's members,
/// so skipping them is not a truncation.
///
/// The answer is incomplete when the cap **dropped** a matching candidate, when
/// the ambient surface was not fully observed, or when a published candidate has
/// no declaration to render.
fn ambient_surface_items(
    context: &RequestContext<'_>,
    uri: &str,
    prefix: &str,
    bound: &HashSet<String>,
    session: Option<&ApplicabilitySession<'_, '_>>,
    trace_enabled: bool,
) -> (Vec<lsp_types::CompletionItem>, bool) {
    let (items, complete, stats) =
        ambient_surface_items_measured(context, uri, prefix, bound, session);
    if trace_enabled {
        eprintln!(
            "hapx-completion ambient name_scans={} candidates={} tier0_matches={} \
             tier1_candidates={} tier2_candidates={} declarations_resolved={} items={} \
             complete={complete}",
            stats.name_scans,
            stats.candidates,
            stats.tier0_matches,
            stats.tier1_candidates,
            stats.tier2_candidates,
            stats.declarations_resolved,
            items.len()
        );
    }
    (items, complete)
}

fn ambient_surface_items_measured(
    context: &RequestContext<'_>,
    uri: &str,
    prefix: &str,
    bound: &HashSet<String>,
    session: Option<&ApplicabilitySession<'_, '_>>,
) -> (Vec<lsp_types::CompletionItem>, bool, AmbientScanStats) {
    if context.snapshot().cancelled() {
        return (Vec::new(), false, AmbientScanStats::default());
    }
    let semantics = context.semantics();
    let surface = semantics.surface();
    let index = context.snapshot().sdk.ambient_index();
    let mut items = Vec::new();
    let mut declarations_resolved = 0usize;
    let Some(mut scan) = scan_ambient_names(
        index.iter_names(),
        prefix,
        bound,
        index.is_complete(),
        || context.snapshot().cancelled(),
        |name, emitted| {
            let outcome = ambient_item(
                context,
                uri,
                &surface,
                session,
                name,
                emitted < MAX_AMBIENT_COMPLETIONS,
                &mut items,
            );
            match outcome {
                AmbientItemOutcome::Emitted => {
                    declarations_resolved += 1;
                    AmbientCandidateOutcome::Emitted
                }
                AmbientItemOutcome::MissingSurface => {
                    declarations_resolved += 1;
                    AmbientCandidateOutcome::MissingSurface
                }
                AmbientItemOutcome::ResolvedSkipped => {
                    declarations_resolved += 1;
                    AmbientCandidateOutcome::Skipped
                }
                AmbientItemOutcome::Unresolved => AmbientCandidateOutcome::Skipped,
            }
        },
    ) else {
        return (Vec::new(), false, AmbientScanStats::default());
    };
    scan.stats.declarations_resolved = declarations_resolved;

    'tiers: for names in scan.candidates.iter().skip(1) {
        for name in names {
            if context.snapshot().cancelled() {
                return (Vec::new(), false, scan.stats);
            }
            let can_emit = items.len() < MAX_AMBIENT_COMPLETIONS;
            match ambient_item(context, uri, &surface, session, name, can_emit, &mut items) {
                AmbientItemOutcome::Emitted => {
                    scan.stats.declarations_resolved += 1;
                    if !can_emit {
                        scan.complete = false;
                        break 'tiers;
                    }
                }
                AmbientItemOutcome::MissingSurface => {
                    scan.stats.declarations_resolved += 1;
                    scan.complete = false;
                }
                AmbientItemOutcome::ResolvedSkipped => {
                    scan.stats.declarations_resolved += 1;
                }
                AmbientItemOutcome::Unresolved => {}
            }
        }
    }
    if context.snapshot().cancelled() {
        return (Vec::new(), false, scan.stats);
    }
    (rank_matches(items, prefix), scan.complete, scan.stats)
}

fn scan_ambient_names<'a>(
    names: impl Iterator<Item = &'a str>,
    prefix: &str,
    bound: &HashSet<String>,
    mut complete: bool,
    mut cancelled: impl FnMut() -> bool,
    mut emit_tier0: impl FnMut(&'a str, usize) -> AmbientCandidateOutcome,
) -> Option<AmbientScanResult<'a>> {
    let mut candidates: [Vec<&str>; 3] = std::array::from_fn(|_| Vec::new());
    let mut stats = AmbientScanStats::default();
    let mut emitted = 0usize;
    for name in names {
        if cancelled() {
            return None;
        }
        stats.name_scans += 1;
        if name.contains('.') || bound.contains(name) {
            continue;
        }
        let Some(tier) = match_tier(name, prefix) else {
            continue;
        };
        stats.candidates += 1;
        match tier {
            0 => {
                stats.tier0_matches += 1;
                match emit_tier0(name, emitted) {
                    AmbientCandidateOutcome::Emitted => {
                        if emitted >= MAX_AMBIENT_COMPLETIONS {
                            complete = false;
                            break;
                        }
                        emitted += 1;
                    }
                    AmbientCandidateOutcome::MissingSurface => complete = false,
                    AmbientCandidateOutcome::Skipped => {}
                }
            }
            1 => {
                stats.tier1_candidates += 1;
                candidates[1].push(name);
            }
            2 => {
                stats.tier2_candidates += 1;
                candidates[2].push(name);
            }
            _ => unreachable!("match_tier returns 0, 1 or 2"),
        }
    }
    Some(AmbientScanResult {
        candidates,
        stats,
        complete,
    })
}

#[derive(Debug)]
enum AmbientItemOutcome {
    Emitted,
    ResolvedSkipped,
    MissingSurface,
    Unresolved,
}

fn ambient_item(
    context: &RequestContext<'_>,
    uri: &str,
    surface: &crate::analysis::sdk_surface::SdkSurface<'_, '_>,
    session: Option<&ApplicabilitySession<'_, '_>>,
    name: &str,
    can_emit: bool,
    items: &mut Vec<lsp_types::CompletionItem>,
) -> AmbientItemOutcome {
    // An indexed spelling is not a publication proof.
    if context.graph().resolve_ambient(name).is_none() {
        return AmbientItemOutcome::Unresolved;
    }
    let Some((kind, headline)) = surface.ambient_completion(name) else {
        return AmbientItemOutcome::MissingSurface;
    };
    let base_headline = headline.clone();
    let mut detail = headline;
    let mut data = None;
    if let Some(session) = session {
        let declarations = session.declarations_for_ambient(name);
        if !declarations.is_empty() {
            let group = session.overload_groups(&declarations);
            let facts = session.evaluate_group(&group, &ProtectionFacts::default());
            match facts.verdict {
                CandidateVerdict::Excluded => return AmbientItemOutcome::ResolvedSkipped,
                CandidateVerdict::Conditional => {
                    detail = annotate_detail(&detail, &facts);
                    data = Some(sdk_item_data(session, uri, &group, &base_headline, None));
                }
                CandidateVerdict::Available | CandidateVerdict::Unknown => {}
            }
        }
    }
    if can_emit {
        items.push(lsp_types::CompletionItem {
            label: name.to_owned(),
            kind: Some(export_kind(kind)),
            detail: Some(detail),
            data: data.map(|data| serde_json::to_value(data).unwrap_or_default()),
            ..lsp_types::CompletionItem::default()
        });
    }
    AmbientItemOutcome::Emitted
}

/// The members of the type the receiver identifier names, resolved through the
/// shared SDK surface (an ambient/global or imported SDK name, a value whose
/// declared type is an ambient type, or a same-file declaration whose member
/// summary the structural lookup above did not reach), with whether the
/// member surface was traversed completely (`MemberSurface::complete` and an
/// empty `degraded` list).
///
/// The list is ordered for the caret's own context before it is returned
/// ([`type_context_buckets`]) and prefixed-ranked inside each relevance tier
/// ([`rank_buckets`]), so a type-annotation request answers its declared types
/// first.
fn sdk_member_items(
    context: &RequestContext<'_>,
    uri: &str,
    name: &str,
    annotation: &MemberContext,
    prefix: &str,
) -> (Vec<lsp_types::CompletionItem>, bool) {
    let session = context.applicability(uri);
    let semantics = context.semantics();
    let Some(main) = context.graph().load_uri(uri) else {
        return (Vec::new(), published_tables_complete(context));
    };
    let members = semantics.members_of_name(&main, name);
    if matches!(members, Members::Absent(_)) {
        // The receiver resolves to no declaration. That is only positively
        // "memberless" when both published tables were fully observed: with a
        // truncated project or an incompletely observed ambient surface a
        // declaration this request never saw could still declare a member.
        return (Vec::new(), published_tables_complete(context));
    }
    let (candidates, complete) = facade_member_candidates(session.as_ref(), uri, members);
    (
        rank_buckets(
            type_context_buckets(context, uri, name, annotation, candidates),
            prefix,
        ),
        complete,
    )
}

/// The members of the type the **receiver expression** ending at
/// `tokens[receiver_end]` has, resolved through the shared expression
/// projection (`Text('x').` continues into `TextAttribute`, and
/// `Text('x').id('a').` continues through the inherited `id` back into
/// `TextAttribute`), with the surface's own completeness.
fn sdk_expression_items(
    context: &RequestContext<'_>,
    uri: &str,
    tokens: &[Token],
    text: &str,
    receiver_end: usize,
) -> (Vec<lsp_types::CompletionItem>, bool) {
    let session = context.applicability(uri);
    let semantics = context.semantics();
    let Some(main) = context.graph().load_uri(uri) else {
        return (Vec::new(), published_tables_complete(context));
    };
    let members = semantics.members_of_expression(&main, text, tokens, receiver_end);
    if matches!(members, Members::Absent(_)) {
        return (Vec::new(), published_tables_complete(context));
    }
    let (candidates, complete) = facade_member_candidates(session.as_ref(), uri, members);
    (rendered_members(candidates), complete)
}

/// One member candidate: the declaration's own kind beside the item it renders
/// as.
///
/// The two travel together because the rendered kind is lossy: an interface
/// member and a field both render as `PROPERTY`, and the type-position
/// ordering reads the declaration's own kind ([`MemberContext::tier`], ).
type MemberCandidate = (ItemKind, lsp_types::CompletionItem);

/// The rendered items of a candidate list, discarding the declared kinds the
/// type-position ordering reads: the answer of every request that does not
/// order by type context — a `this.` member list, a call-result member list, or
/// any member request whose caret is outside a type annotation.
fn rendered_members(candidates: Vec<MemberCandidate>) -> Vec<lsp_types::CompletionItem> {
    candidates.into_iter().map(|(_, item)| item).collect()
}

/// The member candidates of one request as relevance buckets, best first
/// the declared types the caret's parameter is observed to be read with
/// a member of, then the other declared types, then every value member.
///
/// A caret outside a parameter's type annotation answers **one** bucket in the
/// caller's own order, so nothing about those answers changes. Inside an
/// annotation the ordering reads the request's usage evidence from the **shared**
/// surface ([`candidate_declares_usage`]) and only when there is evidence.
fn type_context_buckets(
    context: &RequestContext<'_>,
    uri: &str,
    receiver: &str,
    annotation: &MemberContext,
    candidates: Vec<MemberCandidate>,
) -> Vec<Vec<lsp_types::CompletionItem>> {
    if !annotation.in_type_annotation() {
        return vec![rendered_members(candidates)];
    }
    let used = annotation.used_members();
    let evidence = if used.is_empty() {
        None
    } else {
        context
            .graph()
            .load_uri(uri)
            .map(|main| (context.semantics(), main))
    };
    let mut buckets: [Vec<lsp_types::CompletionItem>; 3] = Default::default();
    for (kind, item) in candidates {
        let supported = evidence.as_ref().is_some_and(|(semantics, main)| {
            candidate_declares_usage(
                semantics,
                main,
                receiver,
                completion_match_text(&item),
                used,
            )
        });
        buckets[usize::from(annotation.tier(kind, supported))].push(item);
    }
    buckets.into_iter().collect()
}

/// Whether the declaration `candidate` names under `receiver` in this file
/// declares any member the caret's parameter is observed to be read with.
///
/// One answer per candidate, read from the **shared** surface: the same
/// resolver that produced the candidate list answers it, so the ordering never
/// grows a member model of its own. `false` for a candidate the resolver cannot
/// read — no proof, and the caller then keeps it among the other legal declared
/// types instead of dropping it.
fn candidate_declares_usage(
    semantics: &Semantics<'_, '_>,
    main: &Arc<LoadedModule>,
    receiver: &str,
    candidate: &str,
    used: &[String],
) -> bool {
    let path = format!("{receiver}.{candidate}");
    match semantics.members_of_name(main, &path) {
        Members::Set(set) => set
            .members()
            .iter()
            .any(|member| used.iter().any(|used| used == member.name())),
        Members::Absent(_) => false,
    }
}

/// Rank every relevance bucket with the fuzzy `prefix` and concatenate: the
/// relevance order dominates, and inside one bucket [`rank_matches`]' own
/// contract (prefix matches keep their input order, lower tiers sort by label)
/// holds.
fn rank_buckets(
    buckets: Vec<Vec<lsp_types::CompletionItem>>,
    prefix: &str,
) -> Vec<lsp_types::CompletionItem> {
    buckets
        .into_iter()
        .flat_map(|bucket| rank_matches(bucket, prefix))
        .collect()
}

/// Whether the published tables a fail-closed `no member found` answer rests
/// on were both fully observed: the project input table
/// ([`AnalysisSnapshot::project_inputs_complete`]) and the SDK ambient surface
/// ([`AnalysisSnapshot::sdk_ambient_complete`]).
fn published_tables_complete(context: &RequestContext<'_>) -> bool {
    context.snapshot().project_inputs_complete() && context.snapshot().sdk_ambient_complete()
}

/// A resolved member surface as completion candidates: label, kind and the
/// declaration's rendered detail, each beside the declaration's own kind, plus
/// whether the surface is the whole one. A surface that hit
/// [`MAX_SURFACE_MEMBERS`] or any heritage/type bound reports `complete ==
/// false` and a non-empty `degraded` list; a degraded member list is never
/// presented as the whole one.
fn facade_member_candidates(
    session: Option<&ApplicabilitySession<'_, '_>>,
    uri: &str,
    members: Members,
) -> (Vec<MemberCandidate>, bool) {
    match members {
        Members::Set(set) => {
            let complete = set.complete() && set.degraded().is_empty();
            let mut items = Vec::with_capacity(set.members().len());
            for member in set.members() {
                let base_detail = member.detail().to_owned();
                let mut detail = base_detail.clone();
                let mut data = None;
                if let Some(session) = session
                    && let Some(declaration) = session.declaration_for_def_site(member.site())
                    && session.is_sdk_declaration(&declaration)
                {
                    let group = session.overload_group(&declaration);
                    let facts = session.evaluate_group(&group, &ProtectionFacts::default());
                    match facts.verdict {
                        CandidateVerdict::Excluded => continue,
                        CandidateVerdict::Conditional => {
                            detail = annotate_detail(&base_detail, &facts);
                            data = Some(sdk_item_data(session, uri, &group, &base_detail, None));
                        }
                        CandidateVerdict::Available | CandidateVerdict::Unknown => {}
                    }
                }
                items.push((
                    member.kind(),
                    lsp_types::CompletionItem {
                        label: member.completion_label(),
                        kind: Some(surface_member_kind(member)),
                        detail: Some(detail),
                        filter_text: Some(member.name().to_owned()),
                        insert_text: Some(member.completion_insert_text()),
                        data: data.map(|data| serde_json::to_value(data).unwrap_or_default()),
                        ..lsp_types::CompletionItem::default()
                    },
                ));
            }
            (items, complete)
        }
        Members::Absent(_) => (Vec::new(), false),
    }
}

/// Append the conditional requirements to a declaration's rendered detail.
fn annotate_detail(base: &str, facts: &CandidateFacts) -> String {
    if facts.notes.is_empty() {
        base.to_owned()
    } else {
        format!("{base} — {}", facts.notes.join("; "))
    }
}

/// The POD envelope resolve re-reads under the current context.
fn sdk_item_data(
    session: &ApplicabilitySession<'_, '_>,
    uri: &str,
    declarations: &[SurfaceDecl],
    base_detail: &str,
    base_documentation: Option<&str>,
) -> SdkItemData {
    SdkItemData {
        schema: DATA_SCHEMA.to_owned(),
        version: DATA_VERSION,
        origin: ORIGIN_SDK.to_owned(),
        uri: uri.to_owned(),
        module: session.module().to_owned(),
        context: session.context().id().to_string(),
        sites: declarations
            .iter()
            .map(|decl| SiteData::of(&DeclSite::of(decl)))
            .collect(),
        base_detail: base_detail.to_owned(),
        base_documentation: base_documentation.map(str::to_owned),
    }
}

/// The completion kind of a resolved member declaration.
fn surface_member_kind(
    member: &crate::analysis::semantics::Member,
) -> lsp_types::CompletionItemKind {
    if member.is_accessor() {
        return lsp_types::CompletionItemKind::PROPERTY;
    }
    match member.kind() {
        ItemKind::Function | ItemKind::ArrowFunction => lsp_types::CompletionItemKind::METHOD,
        ItemKind::Field => lsp_types::CompletionItemKind::FIELD,
        ItemKind::EnumMember => lsp_types::CompletionItemKind::ENUM_MEMBER,
        ItemKind::Namespace => lsp_types::CompletionItemKind::MODULE,
        ItemKind::Class => lsp_types::CompletionItemKind::CLASS,
        ItemKind::Struct => lsp_types::CompletionItemKind::STRUCT,
        ItemKind::Interface | ItemKind::Annotation => lsp_types::CompletionItemKind::INTERFACE,
        ItemKind::Enum => lsp_types::CompletionItemKind::ENUM,
        ItemKind::TypeAlias => lsp_types::CompletionItemKind::TYPE_PARAMETER,
        _ => lsp_types::CompletionItemKind::PROPERTY,
    }
}

/// The keyword list as completion items (unfiltered; [`rank_matches`]
/// applies the prefix).
fn keyword_items() -> Vec<lsp_types::CompletionItem> {
    KEYWORDS
        .iter()
        .map(|keyword| lsp_types::CompletionItem {
            label: (*keyword).to_string(),
            kind: Some(lsp_types::CompletionItemKind::KEYWORD),
            detail: Some("keyword".to_string()),
            ..lsp_types::CompletionItem::default()
        })
        .collect()
}

/// The `@` and typed name a decorator completion replaces.
#[derive(Clone, Copy)]
struct DecoratorCaret<'a> {
    at: TextRange,
    prefix: &'a str,
    replace: TextRange,
}

/// Classify a caret at an `@`-decorated identifier.
///
/// The lexer keeps `@` and the following identifier as separate tokens, while
/// comments and trivia are absent from the token stream. The caret may sit
/// between them (`@|Name`), inside the name, or at its right boundary. Only
/// the text before the caret filters the answer; the replacement covers the
/// whole decorator so accepting an item cannot leave the previous spelling.
fn decorator_context<'a>(caret: &'a Caret<'_>) -> Option<DecoratorCaret<'a>> {
    let tokens = caret.tokens();
    let text = caret.text();
    let caret_offset = u32::from(caret.offset()) as usize;
    if cursor_in_comment(text, tokens, caret_offset) {
        return None;
    }
    for (at_index, at) in tokens.iter().enumerate() {
        if at.kind != TokenKind::At {
            continue;
        }
        let at_start = u32::from(at.range.start()) as usize;
        let at_end = u32::from(at.range.end()) as usize;
        if caret_offset < at_start || caret_offset < at_end {
            continue;
        }
        let name = tokens
            .get(at_index + 1)
            .filter(|next| next.kind == TokenKind::Ident);
        let name_end = name.map_or(at_end, |name| u32::from(name.range.end()) as usize);
        if caret_offset > name_end {
            continue;
        }
        let prefix = match name {
            Some(name) => {
                let name_start = u32::from(name.range.start()) as usize;
                if caret_offset <= name_start {
                    ""
                } else {
                    text.get(name_start..caret_offset)?
                }
            }
            None => "",
        };
        return Some(DecoratorCaret {
            at: at.range,
            prefix,
            replace: TextRange::new(
                at.range.start(),
                name.map_or(at.range.end(), |name| name.range.end()),
            ),
        });
    }
    None
}

/// Complete decorators after `@`, including locally declared annotations and
/// visible callable values. The ordinary scope is deliberately not offered
/// here: a name after `@` is a decorator position, even while the source still
/// holds the unedited right-hand spelling.
fn decorator_items(
    context: &RequestContext<'_>,
    uri: &str,
    caret: &Caret<'_>,
    decorator: DecoratorCaret<'_>,
    auto_import: Option<&AutoImport>,
) -> CompletionOutcome {
    let Some(doc) = context.snapshot().document(uri) else {
        return CompletionOutcome::none();
    };
    let replace = to_lsp_range(doc, decorator.replace);
    let parsed = parsed_items(context.snapshot(), uri, caret.text());
    let (decorators, applied) = match decorator_site(&parsed, decorator.at) {
        Some((DecoratorSite::Type, applied)) => (TYPE_DECORATORS, applied),
        Some((DecoratorSite::Struct, applied)) => (STRUCT_DECORATORS, applied),
        Some((DecoratorSite::Member, _)) => (MEMBER_DECORATORS, &[][..]),
        Some((DecoratorSite::Callable, _)) => (CALLABLE_DECORATORS, &[][..]),
        // An incomplete edit may not parse as an item yet. Keep all
        // syntax-level decorators available rather than guessing a scope.
        None => (ALL_DECORATORS, &[][..]),
    };
    let applied: HashSet<&str> = applied
        .iter()
        .map(|decorator| decorator.name.as_str())
        .collect();
    let mut names: Vec<String> = decorators
        .iter()
        .filter(|name| !applied.contains(**name))
        .map(|name| (*name).to_owned())
        .collect();
    let mut bound = HashSet::new();
    if let Some(scope) = bound_scope(&context.semantics(), uri) {
        for symbol in visible_symbols(&scope, caret.offset()) {
            bound.insert(symbol.name.clone());
            if matches!(
                symbol.kind,
                SymbolKind::Function | SymbolKind::Class | SymbolKind::Annotation
            ) && !names.contains(&symbol.name)
            {
                names.push(symbol.name.clone());
            }
        }
    }
    let mut items: Vec<_> = names
        .iter()
        .map(|name| decorator_item(name, replace))
        .collect();
    let mut complete = true;
    if !decorator.prefix.is_empty()
        && let Some(auto) = auto_import
        && let Some(main) = context.graph().load_uri(uri)
    {
        let imported = auto_import_items(
            context,
            doc,
            &main,
            decorator.prefix,
            &bound,
            auto,
            Some(DECORATOR_IMPORT_KINDS),
        );
        complete &= imported.complete;
        for mut item in imported.items {
            let name = item
                .filter_text
                .clone()
                .unwrap_or_else(|| item.label.clone());
            if names.contains(&name) {
                continue;
            }
            names.push(name.clone());
            item.label = format!("@{name}");
            item.kind = Some(lsp_types::CompletionItemKind::KEYWORD);
            item.text_edit = Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                range: replace,
                new_text: decorator_new_text(&name),
            }));
            item.filter_text = Some(name);
            items.push(item);
        }
    }
    items = rank_matches(items, decorator.prefix);
    CompletionOutcome { items, complete }
}

fn decorator_item(name: &str, replace: lsp_types::Range) -> lsp_types::CompletionItem {
    lsp_types::CompletionItem {
        label: format!("@{name}"),
        kind: Some(lsp_types::CompletionItemKind::KEYWORD),
        detail: Some("decorator".to_owned()),
        filter_text: Some(name.to_owned()),
        text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
            range: replace,
            new_text: decorator_new_text(name),
        })),
        ..lsp_types::CompletionItem::default()
    }
}

fn decorator_new_text(name: &str) -> String {
    if name == "AnimatableExtend" || name == "Extend" {
        format!("@{name}()")
    } else {
        format!("@{name}")
    }
}

#[derive(Clone, Copy)]
enum DecoratorSite {
    Type,
    Struct,
    Member,
    Callable,
}

fn decorator_site(
    items: &[Item],
    at: TextRange,
) -> Option<(DecoratorSite, &[crate::syntax::ast::Decorator])> {
    fn visit(
        items: &[Item],
        at: TextRange,
        inside_type: bool,
    ) -> Option<(DecoratorSite, &[crate::syntax::ast::Decorator])> {
        for item in items {
            if item
                .decorators
                .iter()
                .any(|decorator| decorator.range.start() == at.start())
            {
                let site = match item.kind {
                    ItemKind::Struct => DecoratorSite::Struct,
                    ItemKind::Class
                    | ItemKind::Interface
                    | ItemKind::Enum
                    | ItemKind::Annotation => DecoratorSite::Type,
                    ItemKind::Function | ItemKind::ArrowFunction if !inside_type => {
                        DecoratorSite::Callable
                    }
                    _ => DecoratorSite::Member,
                };
                return Some((site, item.decorators.as_slice()));
            }
            let child_inside_type = inside_type
                || matches!(
                    item.kind,
                    ItemKind::Class
                        | ItemKind::Struct
                        | ItemKind::Interface
                        | ItemKind::Enum
                        | ItemKind::Annotation
                );
            if item.range.start() <= at.start()
                && at.end() <= item.range.end()
                && let Some(site) = visit(&item.members, at, child_inside_type)
            {
                return Some(site);
            }
        }
        None
    }
    visit(items, at, false)
}

/// Filter `items` by the fuzzy `prefix` and order the matches: an empty
/// prefix keeps every item in input order; otherwise case-insensitive
/// prefix matches (tier 0) keep their input order, lower tiers (contiguous
/// substring, scattered subsequence) sort by label. Deterministic in every
/// case.
fn rank_matches(
    items: Vec<lsp_types::CompletionItem>,
    prefix: &str,
) -> Vec<lsp_types::CompletionItem> {
    if prefix.is_empty() {
        return items;
    }
    let mut ranked: Vec<(u8, usize, lsp_types::CompletionItem)> = items
        .into_iter()
        .enumerate()
        .filter_map(|(index, item)| {
            match_tier(completion_match_text(&item), prefix).map(|tier| (tier, index, item))
        })
        .collect();
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            if a.0 == 0 && b.0 == 0 {
                a.1.cmp(&b.1)
            } else {
                completion_match_text(&a.2).cmp(completion_match_text(&b.2))
            }
        })
    });
    ranked.into_iter().map(|(_, _, item)| item).collect()
}

// ------------------------------------------------------- import contexts

/// Upper bound on the module-path candidates one request returns. Reaching it
/// makes the answer incomplete.
///
/// The bound is applied to the entry that produced the answer: a relative path
/// is capped over the typed directory's matching children only, so the
/// project's other modules can never push a direct child out of the first
/// screen.
pub const MAX_MODULE_PATH_COMPLETIONS: usize = 256;

/// Upper bound on the auto-import candidates one request returns. Reaching it
/// makes the answer incomplete.
pub const MAX_AUTO_IMPORT_COMPLETIONS: usize = 128;

/// The `CompletionItem.data` origin of an import item (schema
/// [`DATA_SCHEMA`], version [`DATA_VERSION`]).
const ORIGIN_IMPORT: &str = "import";

/// The auto-import context an ordinary unbound name produces: the identifier
/// token span a client must replace, and the symbol space the CST says the
/// caret occupies.
struct AutoImport {
    replace: TextRange,
    namespace: Namespace,
    name_context: crate::analysis::imports::context::ImportNameContext,
}

/// The dotted namespace around the caret in an SDK package specifier.
struct PackageSegment {
    /// The package-name prefix whose direct children are being completed.
    selection_prefix: String,
    /// The portion of that prefix omitted from item labels. The vendor keeps
    /// `@kit.` and `@ohos.…​.` in labels only when the caret precedes the
    /// namespace. Once the namespace is typed, its children are labelled by
    /// their direct names.
    display_prefix: String,
    /// The child prefix typed after `selection_prefix`.
    typed: String,
}

/// The project API level module package visibility is evaluated against.
fn configured_api_level(versions: &crate::project::SdkVersions) -> Option<u32> {
    versions
        .target
        .as_deref()
        .or(versions.compatible.as_deref())
        .or(versions.compile.as_deref())
        .and_then(api_level_from_version)
}

fn api_level_from_version(version: &str) -> Option<u32> {
    let digits = version
        .rsplit_once('(')
        .map_or(version, |(_, level)| level)
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    digits.parse().ok()
}

fn package_segment(typed: &str, full: &str) -> Option<PackageSegment> {
    if !full.starts_with('@') {
        return None;
    }
    let (parent, _) = full.rsplit_once('.')?;
    let selection_prefix = format!("{parent}.");
    let typed_after_namespace = typed.strip_prefix(&selection_prefix).unwrap_or("");
    let display_prefix = if typed.starts_with(&selection_prefix) {
        selection_prefix.clone()
    } else {
        String::new()
    };
    Some(PackageSegment {
        selection_prefix,
        display_prefix,
        typed: typed_after_namespace.to_string(),
    })
}

fn package_segment_match(name: &str, segment: &PackageSegment) -> Option<(u8, String)> {
    let child = name.strip_prefix(&segment.selection_prefix)?;
    let typed = segment.typed.to_lowercase();
    let child_lower = child.to_lowercase();
    let quality = if child_lower.starts_with(&typed) {
        0
    } else if child_lower.contains(&typed) {
        1
    } else {
        return None;
    };
    let label = if segment.display_prefix.is_empty() {
        name.to_string()
    } else {
        name.strip_prefix(&segment.display_prefix)?.to_string()
    };
    Some((quality, label))
}

/// Module-path completion: the specifiers an import from this file could spell,
/// filtered by the typed path.
///
/// A **relative** typed path (`./…`, `../…`) is a different question from a
/// package name and is answered by
/// [`relative_module_specifier_items`]: its candidates are the typed
/// directory's direct children, never the project's module list.
///
/// A bare or `@`-prefixed prefix keeps its historical answer: the SDK package
/// names the SDK model indexes (listing them reads no file), the installed
/// `oh_modules` package entries, and the project files reachable from the
/// caret file. Candidates are pre-filtered on the unverified specifier ladder
/// and each survivor is verified through the shared resolver, so a specifier
/// that does not resolve back to its target never reaches the user.
fn module_specifier_items(
    context: &RequestContext<'_>,
    doc: &Document,
    main: &LoadedModule,
    typed: &str,
    suffix: &str,
    replace: TextRange,
) -> CompletionOutcome {
    let full = format!("{typed}{suffix}");
    // Nothing in the specifier: listing every module of the project and the SDK
    // is noise, and a client re-requests as the user types (the `/` and `@`
    // trigger characters).
    if full.is_empty() {
        return CompletionOutcome::none();
    }
    if full.starts_with("./") || full.starts_with("../") {
        return relative_module_specifier_items(context, doc, main, typed, &full, replace);
    }
    let snapshot = context.snapshot();
    let graph = context.graph();
    let plan = snapshot.dependency_plan();
    // The importing module's **declared** surface is the offer gate (issue
    // `None` means the module's manifest was not published in this load
    // (an incomplete load, or a fixture with no manifest): the historical
    // installed-name answer is kept rather than diagnosing an absence the load
    // cannot prove.
    let module = snapshot.project.module_for_file(&main.path);
    let surface = module
        .and_then(|module| plan.surface_for(&module.name))
        .filter(|surface| surface.manifest_published)
        .or_else(|| {
            (module.is_none()
                && main.path.starts_with(&snapshot.project.root)
                && plan.package_for_file(&main.path).is_none()
                && plan.root_surface().manifest_published)
                .then_some(plan.root_surface())
        });
    let api_level = module
        .and_then(|module| module.sdk.as_ref())
        .and_then(configured_api_level)
        .or_else(|| {
            plan.selection()
                .selected()
                .and_then(|product| snapshot.project.effective.products.get(product))
                .and_then(|product| configured_api_level(&product.sdk))
        })
        .or_else(|| configured_api_level(&snapshot.project.sdk));
    // A path completion reads the **path/package entry index**, never the
    // export catalog: it needs where a module lives and how a
    // specifier is spelled, so building every module's surface (and loading
    // every module to do it) would be work this answer never reads.
    let index = snapshot.import_path_index();
    // An ambiguous configuration has no single effective context: the answer
    // stays a hint, never a complete list.
    let ambiguous = module.is_some_and(|module| {
        plan.active_config(&module.name).is_none() && plan.configs_of(&module.name).next().is_some()
    });
    let mut complete = index.module_list_complete() && !ambiguous;
    complete &= snapshot.sdk.package_metadata_complete();
    let mut seen: HashSet<String> = HashSet::new();
    let package_segment = package_segment(typed, &full);
    let mut ranked: Vec<(u8, ImportTier, usize, String, String)> = Vec::new();
    // The SDK half comes straight from the SDK model's package index: listing a
    // package *name* reads no file, so `@kit.*` and `@ohos.*` are offered even
    // before any surface preparation has run. `SdkArea` — the resolution
    // layer's own classification of the SDK layout — decides the tier, so
    // nothing here hardcodes a package prefix.
    for name in snapshot.sdk.packages() {
        let Some(target) = snapshot.sdk.resolve_target(name) else {
            continue;
        };
        // Only an importable module area is a specifier: `component/**` and
        // `api/global/**` declare ambient globals, not modules.
        if !sdk_package_is_importable(&snapshot.sdk, target.path()) {
            continue;
        }
        if api_level.is_some_and(|level| !snapshot.sdk.package_is_available(name, level)) {
            continue;
        }
        let (quality, label) = match package_segment
            .as_ref()
            .map(|segment| package_segment_match(name, segment))
        {
            Some(Some(candidate)) => candidate,
            Some(None) => continue,
            None => {
                let Some(quality) = path_match_tier(name, typed) else {
                    continue;
                };
                (quality, name.to_string())
            }
        };
        if !seen.insert(name.to_string()) {
            continue;
        }
        let tier = match snapshot.sdk.area_of(target.path()) {
            SdkArea::Kits => ImportTier::SdkKit,
            _ => ImportTier::SdkOhos,
        };
        let root_rank = snapshot
            .sdk
            .declaration_root_rank(target.path())
            .unwrap_or(usize::MAX);
        ranked.push((quality, tier, root_rank, label, name.to_string()));
    }
    // The project's package half: with a published declared surface, exactly
    // the declared names (declared-but-uninstalled stays offered, marked), and
    // never the installed-union. Without one, the module's own installed entries
    // keep the historical answer.
    let mut missing: Vec<(u8, String, String)> = Vec::new();
    if let Some(surface) = surface {
        let installed: BTreeMap<String, PathBuf> = match module {
            Some(module) => graph
                .package_entries_in(Some(&module.name))
                .into_iter()
                .collect(),
            // The union inventory may contain module-private installations.
            // Root sources use their own resolver to prove each declared name.
            None => surface
                .names
                .iter()
                .filter_map(|name| {
                    graph
                        .resolve_specifier(main, name, TextRange::empty(0u32.into()))
                        .map(|target| (name.clone(), target))
                })
                .collect(),
        };
        for name in &surface.names {
            let (quality, label) = match package_segment
                .as_ref()
                .map(|segment| package_segment_match(name, segment))
            {
                Some(Some(candidate)) => candidate,
                Some(None) => continue,
                None => {
                    let Some(quality) = path_match_tier(name, typed) else {
                        continue;
                    };
                    (quality, name.clone())
                }
            };
            if !seen.insert(name.clone()) {
                continue;
            }
            if installed.contains_key(name) {
                ranked.push((
                    quality,
                    ImportTier::Package,
                    usize::MAX,
                    label,
                    name.clone(),
                ));
            } else if surface.is_unresolved(name) {
                // Declared but not installed is offered **marked** (the
                // reference does this for a module declaration, and the
                // acceptance harness expects it for a project-root declaration
                // too): the name is the spelling the user would write, and the
                // label detail states why it cannot resolve. The import itself
                // is 4005, never a fabricated symbol.
                missing.push((quality, label, name.clone()));
            }
        }
    } else {
        let entries = match module {
            Some(module) => graph.package_entries_in(Some(&module.name)),
            None => graph.package_entries(),
        };
        for (name, _) in entries {
            let (quality, label) = match package_segment
                .as_ref()
                .map(|segment| package_segment_match(&name, segment))
            {
                Some(Some(candidate)) => candidate,
                Some(None) => continue,
                None => {
                    let Some(quality) = path_match_tier(&name, typed) else {
                        continue;
                    };
                    (quality, name.clone())
                }
            };
            if !seen.insert(name.clone()) {
                continue;
            }
            ranked.push((quality, ImportTier::Package, usize::MAX, label, name));
        }
    }
    // The project, package and already-published target half comes from the
    // path/package index: a directory entry folds to its directory, a package
    // entry is spelled by its installed name, and every surviving specifier is
    // verified through the shared resolver before it is offered. A package-tier
    // path is filtered by the same declared surface, so a transitive package
    // (or one installed only for another module) is never offered as a
    // specifier.
    for path_module in index.modules() {
        if path_module.target == main.path
            || is_hidden_or_generated(&path_module.target, &snapshot.project.root)
        {
            continue;
        }
        if path_module.tier == ModuleTier::Package
            && let Some(surface) = surface
        {
            let declared = path_module
                .candidate_specifiers(main)
                .into_iter()
                .any(|specifier| {
                    let root = split_package_subpath(&specifier)
                        .map(|(name, _)| name)
                        .unwrap_or(specifier.as_str());
                    surface.contains(root)
                });
            if !declared {
                continue;
            }
        }
        for specifier in path_module.candidate_specifiers(main) {
            if !seen.insert(specifier.clone()) {
                continue;
            }
            if let Some(level) = api_level {
                let package = split_package_subpath(&specifier)
                    .map(|(name, _)| name)
                    .unwrap_or(specifier.as_str());
                if snapshot.sdk.resolve_target(package).is_some()
                    && !snapshot.sdk.package_is_available(package, level)
                {
                    continue;
                }
            }
            let (quality, label) = match package_segment
                .as_ref()
                .map(|segment| package_segment_match(&specifier, segment))
            {
                Some(Some(candidate)) => candidate,
                Some(None) => continue,
                None => {
                    let Some(quality) = path_match_tier(&specifier, typed) else {
                        continue;
                    };
                    (quality, specifier.clone())
                }
            };
            let verified = graph
                .resolve_specifier(main, &specifier, TextRange::empty(0u32.into()))
                .is_some_and(|resolved| resolved == path_module.target);
            if !verified {
                continue;
            }
            ranked.push((
                quality,
                path_tier(path_module.tier),
                usize::MAX,
                label,
                specifier.clone(),
            ));
        }
    }
    ranked.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.cmp(&right.2))
            .then_with(|| {
                if package_segment.is_some() && left.1 == ImportTier::SdkKit {
                    right.3.cmp(&left.3)
                } else {
                    left.3.cmp(&right.3)
                }
            })
            .then_with(|| left.4.cmp(&right.4))
    });
    missing.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.cmp(&right.2))
    });
    if ranked.len() + missing.len() > MAX_MODULE_PATH_COMPLETIONS {
        ranked.truncate(MAX_MODULE_PATH_COMPLETIONS);
        missing.clear();
        complete = false;
    }
    let child_edit_start = package_segment.as_ref().and_then(|segment| {
        (!segment.display_prefix.is_empty()).then(|| {
            u32::from(replace.start())
                .saturating_add(u32::try_from(segment.selection_prefix.len()).unwrap_or(u32::MAX))
                .min(u32::from(replace.end()))
        })
    });
    let edit_range = child_edit_start.map_or_else(
        || to_lsp_range(doc, replace),
        |start| to_lsp_range(doc, TextRange::new(start.into(), replace.end())),
    );
    let mut items: Vec<lsp_types::CompletionItem> = ranked
        .into_iter()
        .map(|(_, _, _, label, specifier)| {
            let new_text = if child_edit_start.is_some() {
                label.clone()
            } else {
                specifier
            };
            lsp_types::CompletionItem {
                insert_text: Some(label.clone()),
                label,
                kind: Some(lsp_types::CompletionItemKind::MODULE),
                detail: Some("module".to_string()),
                text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                    range: edit_range,
                    new_text,
                })),
                ..lsp_types::CompletionItem::default()
            }
        })
        .collect();
    // Declared but not installed: an explicit miss, never a fabricated symbol.
    // The name is still the spelling the user would write; the label detail
    // states why it cannot resolve.
    items.extend(missing.into_iter().map(|(_, label, specifier)| {
        let new_text = if child_edit_start.is_some() {
            label.clone()
        } else {
            specifier
        };
        lsp_types::CompletionItem {
            insert_text: Some(label.clone()),
            label,
            kind: Some(lsp_types::CompletionItemKind::MODULE),
            detail: Some("module".to_string()),
            label_details: Some(lsp_types::CompletionItemLabelDetails {
                detail: None,
                description: Some("declared, not installed".to_string()),
            }),
            text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                range: edit_range,
                new_text,
            })),
            ..lsp_types::CompletionItem::default()
        }
    }));
    CompletionOutcome { items, complete }
}

/// One direct child of the typed directory, as a relative module-path
/// candidate.
struct RelativeChild {
    /// The child's own name: the label and the replacement text. A file keeps
    /// its source suffix dropped (`DemoItem.ets` spells `DemoItem`); a
    /// directory keeps its name.
    name: String,
    /// Whether the child is a directory (the client draws a folder).
    directory: bool,
}

/// Relative module-path completion: the **direct children** of the directory
/// the typed path names, filtered by the partial child name under the caret.
///
/// `../viewmodel/Zo` asks what can be written after `../viewmodel/`, so the
/// answer is that directory's entries whose name starts with `Zo` — never the
/// project's whole module list. Splitting this entry from the package/SDK one
/// keeps a sibling directory's modules out of the first screen and bounds the
/// request to the typed directory's children instead of one resolver call per
/// indexed module.
///
/// # Authorization
///
/// The candidate set is not a filesystem listing: it is the published project
/// files, grouped by directory ([`ImportPathIndex::children`]), so the answer
/// can never name a path the snapshot does not hold, and a directory is offered
/// only because a project module sits below it. A **file** is offered only when
/// the specifier the edit would spell resolves back to exactly that file
/// through the shared resolver — the same resolution policy (project-root
/// containment, package bounds) a specifier the user types obeys, rather than a
/// second visibility rule invented here.
///
/// # Edit
///
/// The `textEdit` replaces the **typed child prefix** — the text between the
/// last `/` and the caret — with the candidate's name. Accepting `DemoItem` at
/// `../viewmodel/Zo` therefore yields `../viewmodel/DemoItem` and leaves the
/// characters before the prefix and after the caret (the quote, the rest of the
/// line) untouched. The vendor item is an `insertText` at that same caret, so
/// applying either item to the frozen document produces the same text; the
/// frozen-document rule in `docs/verification.md` then judges the answer on its
/// labels rather than on an edit form the client's word-range policy decides.
///
/// [`ImportPathIndex::children`]: crate::analysis::imports::ImportPathIndex::children
fn relative_module_specifier_items(
    context: &RequestContext<'_>,
    doc: &Document,
    main: &LoadedModule,
    typed: &str,
    full: &str,
    replace: TextRange,
) -> CompletionOutcome {
    let Some(slash) = full.rfind('/') else {
        return CompletionOutcome::none();
    };
    let directory = &full[..=slash];
    let prefix = typed.strip_prefix(directory).unwrap_or("");
    let snapshot = context.snapshot();
    let graph = context.graph();
    let root = &snapshot.project.root;
    let base = main.path.parent().unwrap_or_else(|| Path::new(""));
    // `..`/`.` are resolved lexically: both sides of the comparison are
    // absolute and normalized, which is what the resolver does too.
    let target = crate::base_db::normalize_lexically(&base.join(directory));
    let index = snapshot.import_path_index();
    let mut complete = index.module_list_complete();
    // A typed path that escapes the project root or names a hidden/generated
    // directory holds no module: the empty answer is the authoritative one.
    if !target.starts_with(root) || is_hidden_or_generated(&target, root) {
        return CompletionOutcome {
            items: Vec::new(),
            complete,
        };
    }
    let prefix = prefix.to_lowercase();
    let mut children: Vec<RelativeChild> = Vec::new();
    for child in index.children(&target) {
        let Some(name) = child.path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if child.directory {
            if name.starts_with('.') || !name.to_lowercase().starts_with(&prefix) {
                continue;
            }
            // The witness file below the directory spells one full specifier
            // through it; when that resolves, the directory itself is on a path
            // the resolver accepts rather than a directory-looking entry.
            let Some(witness) = child.witness.as_deref() else {
                continue;
            };
            let Ok(relative) = witness.strip_prefix(&target) else {
                continue;
            };
            let Some(segments) = relative
                .components()
                .map(|component| component.as_os_str().to_str())
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            let spelled = crate::analysis::imports::catalog::strip_source_suffix(&format!(
                "{directory}{}",
                segments.join("/")
            ));
            let resolved = graph.resolve_specifier(main, &spelled, TextRange::empty(0u32.into()));
            if resolved.as_deref() != Some(witness) {
                continue;
            }
            children.push(RelativeChild {
                name: name.to_string(),
                directory: true,
            });
            continue;
        }
        if child.path == main.path || is_hidden_or_generated(&child.path, root) {
            continue;
        }
        // The name a specifier spells: the source suffix is dropped, exactly as
        // the historical answer spelled it.
        let name = crate::analysis::imports::catalog::strip_source_suffix(name);
        if !name.to_lowercase().starts_with(&prefix) {
            continue;
        }
        // Verify the specifier the edit spells against the child itself: a
        // candidate that does not resolve back to its own file is not offered.
        let specifier = format!("{directory}{name}");
        let resolved = graph.resolve_specifier(main, &specifier, TextRange::empty(0u32.into()));
        if resolved.as_deref() != Some(child.path.as_path()) {
            continue;
        }
        children.push(RelativeChild {
            name,
            directory: false,
        });
    }
    children.sort_by_cached_key(|child| {
        (
            child.name.to_lowercase(),
            child.name.clone(),
            child.directory,
        )
    });
    if children.len() > MAX_MODULE_PATH_COMPLETIONS {
        children.truncate(MAX_MODULE_PATH_COMPLETIONS);
        complete = false;
    }
    // When the right-hand suffix names directories after the caret, accepting a
    // child must replace the whole specifier and restore the directory prefix.
    // When the caret is already inside/after that directory, replace the child
    // segment through the closing quote so an existing suffix is not duplicated.
    let content_start = u32::from(replace.start());
    let content_end = u32::from(replace.end());
    let replace_whole = typed.len() < directory.len();
    let edit_range = if replace_whole {
        to_lsp_range(doc, replace)
    } else {
        let child_start = content_start
            .saturating_add(u32::try_from(directory.len()).unwrap_or(content_end))
            .min(content_end);
        to_lsp_range(doc, TextRange::new(child_start.into(), content_end.into()))
    };
    let insertion_prefix = replace_whole.then(|| directory.to_string());
    let items = children
        .into_iter()
        .map(|child| {
            let (kind, detail) = if child.directory {
                (lsp_types::CompletionItemKind::FOLDER, "directory")
            } else {
                (lsp_types::CompletionItemKind::FILE, "module")
            };
            lsp_types::CompletionItem {
                label: child.name.clone(),
                kind: Some(kind),
                detail: Some(detail.to_string()),
                // The `textEdit` is authoritative; the `insertText` mirrors the
                // vendor item's spelling for a client that reads it before the
                // edit form, so the two never disagree about the inserted name.
                insert_text: Some(child.name.clone()),
                text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                    range: edit_range,
                    new_text: format!(
                        "{}{}",
                        insertion_prefix.as_deref().unwrap_or(""),
                        child.name
                    ),
                })),
                ..lsp_types::CompletionItem::default()
            }
        })
        .collect();
    CompletionOutcome { items, complete }
}

/// The tier a module ranks at in a path list: the file's own dependency
/// preference is not known here — a path completion is about where the module
/// lives.
fn path_tier(tier: ModuleTier) -> ImportTier {
    match tier {
        ModuleTier::Package => ImportTier::Package,
        ModuleTier::SdkKit => ImportTier::SdkKit,
        ModuleTier::SdkOhos => ImportTier::SdkOhos,
        ModuleTier::Project => ImportTier::Project,
    }
}

/// The match tier of a **package** specifier for a typed path: 0
/// case-insensitive prefix, 1 contiguous substring, `None` when it does not
/// match.
///
/// A path is matched by **contiguity only**: a scattered-subsequence match
/// would offer a specifier the user did not begin to spell, and a path's
/// characters are not interchangeable the way an identifier's are. A relative
/// typed path never reaches this filter: [`relative_module_specifier_items`]
/// answers it from the typed directory's children.
fn path_match_tier(specifier: &str, typed: &str) -> Option<u8> {
    let specifier = specifier.to_lowercase();
    let typed = typed.to_lowercase();
    if specifier.starts_with(&typed) {
        return Some(0);
    }
    specifier.contains(&typed).then_some(1)
}

/// Whether a path sits in a hidden or generated directory: any component
/// **below the project root** that starts with `.` (`.git`, `.hvigor`, a build
/// cache). Such a target is never offered as a module path.
///
/// The check is relative to the project root on purpose: a project that lives
/// under a dot-directory (`~/.cache/…`, a temporary directory) is not itself
/// hidden, and testing absolute components would silently drop every module of
/// it.
fn is_hidden_or_generated(path: &Path, project_root: &Path) -> bool {
    path.strip_prefix(project_root)
        .unwrap_or(path)
        .components()
        .any(|component| {
            component
                .as_os_str()
                .to_str()
                .is_some_and(|name| name.starts_with('.') && name.len() > 1)
        })
}

/// Whether the file's module has configurations but no served one: a
/// product/target ambiguity that must not be projected as a complete list.
fn configuration_is_ambiguous(snapshot: &AnalysisSnapshot, file: &Path) -> bool {
    let plan = snapshot.dependency_plan();
    snapshot
        .project
        .module_for_file(file)
        .is_some_and(|module| {
            plan.active_config(&module.name).is_none()
                && plan.configs_of(&module.name).next().is_some()
        })
}

/// The declared visibility of a completion request for `file`.
///
/// `None` when the file has no observed declared context: the caller then keeps
/// the historical installed-set answer, so an incomplete load never filters
/// candidates it cannot prove undeclared.
pub(crate) fn candidate_visibility<'a>(
    plan: &'a crate::analysis::dependency_plan::DependencyPlan,
    project: &'a crate::project::model::ProjectModel,
    file: &Path,
) -> Option<CandidateVisibility<'a>> {
    if let Some(module) = project.module_for_file(file) {
        let surface = plan.surface_for(&module.name)?;
        return surface.manifest_published.then_some(CandidateVisibility {
            names: &surface.names,
        });
    }
    if let Some(entity) = plan.packages().package_for_file(file) {
        return plan
            .package_declared(entity)
            .map(|names| CandidateVisibility { names });
    }
    let root = plan.root_surface();
    (file.starts_with(&project.root) && root.manifest_published)
        .then_some(CandidateVisibility { names: &root.names })
}

/// The module + served configuration an import item's envelope records
/// Empty strings for a file outside every module.
fn import_envelope_context(snapshot: &AnalysisSnapshot, main: &LoadedModule) -> (String, String) {
    match snapshot.project.module_for_file(&main.path) {
        Some(module) => (
            snapshot
                .dependency_plan()
                .active_config(&module.name)
                .map(|config| config.id.as_str().to_string())
                .unwrap_or_default(),
            module.name.clone(),
        ),
        None => (String::new(), String::new()),
    }
}

/// One import candidate's applicability outcome.
struct ImportApplicability {
    /// `false` drops the candidate: an explicitly unavailable API is not
    /// offered by default.
    keep: bool,
    /// The requirement note appended to `detail` for a conditional candidate.
    note: Option<String>,
    /// The POD envelope `resolve` re-reads under the current context.
    data: Option<SdkItemData>,
}

impl ImportApplicability {
    fn keep_all(count: usize) -> Vec<ImportApplicability> {
        (0..count)
            .map(|_| ImportApplicability {
                keep: true,
                note: None,
                data: None,
            })
            .collect()
    }
}

/// Evaluate every import candidate against the current project context.
///
/// The declaration site is the catalog's own verified target, so this is the
/// same declaration the import edit inserts; no name is re-resolved.
fn import_candidate_applicability(
    session: Option<&ApplicabilitySession<'_, '_>>,
    uri: &str,
    candidates: &[ImportCandidate],
) -> Vec<ImportApplicability> {
    let Some(session) = session else {
        return ImportApplicability::keep_all(candidates.len());
    };
    candidates
        .iter()
        .map(|candidate| {
            let site = DeclSite {
                path: candidate.declaration.path.clone(),
                name_range: candidate.declaration.name_range,
            };
            let Some(declaration) = session.declaration_for_site(&site) else {
                return ImportApplicability {
                    keep: true,
                    note: None,
                    data: None,
                };
            };
            if !session.is_sdk_declaration(&declaration) {
                return ImportApplicability {
                    keep: true,
                    note: None,
                    data: None,
                };
            }
            let group = session.overload_group(&declaration);
            let facts = session.evaluate_group(&group, &ProtectionFacts::default());
            if facts.verdict.is_excluded() {
                return ImportApplicability {
                    keep: false,
                    note: None,
                    data: None,
                };
            }
            match facts.verdict {
                CandidateVerdict::Conditional => ImportApplicability {
                    keep: true,
                    note: Some(facts.notes.join("; ")),
                    data: Some(sdk_item_data(session, uri, &group, "", None)),
                },
                _ => ImportApplicability {
                    keep: true,
                    note: None,
                    data: None,
                },
            }
        })
        .collect()
}

/// Named import/export completion: the public names of the module the clause's
/// own specifier resolves to.
fn named_clause_items(
    context: &RequestContext<'_>,
    doc: &Document,
    main: &LoadedModule,
    position: &NamedClausePosition,
) -> CompletionOutcome {
    let snapshot = context.snapshot();
    let graph = context.graph();
    let catalog = snapshot.import_catalog();
    if position.specifier.is_empty() {
        return CompletionOutcome::none();
    }
    let Some(target) =
        graph.resolve_specifier(main, &position.specifier, TextRange::empty(0u32.into()))
    else {
        // An unresolvable specifier names no surface; the answer is empty and
        // only as complete as the catalog itself.
        return CompletionOutcome {
            items: Vec::new(),
            complete: catalog.is_complete(),
        };
    };
    let mut taken = file_bound_names(main);
    if let Some(editing) = &position.editing {
        taken.remove(editing);
    }
    let mut exclude = taken.clone();
    for name in &position.already {
        exclude.insert(name.clone());
    }
    // The clause names its target explicitly: the user already wrote the
    // specifier, so its exports stay available for navigation even when the
    // package is undeclared (the dependency diagnostic reports that
    // separately). The declared gate filters **offers**, not an explicit
    // clause.
    let query = CandidateQuery {
        prefix: &position.typed,
        namespace: position.type_only.then_some(Namespace::Type),
        exclude: &exclude,
        targets: Some(std::slice::from_ref(&target)),
        forms: FormFilter::Named,
        cap: MAX_AUTO_IMPORT_COMPLETIONS,
        visibility: None,
    };
    let mut outcome = select_candidates(&catalog, graph, main, &query);
    if configuration_is_ambiguous(snapshot, &main.path) {
        outcome.complete = false;
    }
    // The clause already names the module. Completing its imported token is
    // one replacement, not an auto-import beside a replacement: running the
    // import planner here would append a second copy of the chosen name.
    let edit_range = to_lsp_range(doc, position.replace);
    let session = context.applicability(&main.uri);
    let applicability = import_candidate_applicability(session.as_ref(), &main.uri, &outcome.items);
    let mut items = Vec::with_capacity(outcome.items.len());
    for (candidate, applicable) in outcome.items.iter().zip(&applicability) {
        if !applicable.keep {
            continue;
        }
        let base_detail = candidate.detail();
        let detail = match &applicable.note {
            Some(note) if !note.is_empty() => format!("{base_detail} — {note}"),
            _ => base_detail.clone(),
        };
        let body = declaration_body(
            graph,
            &candidate.declaration.path,
            candidate.declaration.name_range,
        );
        items.push(lsp_types::CompletionItem {
            label: import_candidate_label(candidate, &candidate.exported_name, body.as_ref()),
            kind: Some(export_kind(candidate.kind)),
            detail: Some(detail.clone()),
            documentation: Some(lsp_types::Documentation::String(format!(
                "from '{}'",
                position.specifier
            ))),
            text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                range: edit_range,
                new_text: candidate.exported_name.clone(),
            })),
            additional_text_edits: Some(Vec::new()),
            sort_text: Some(import_sort_text(candidate)),
            filter_text: Some(candidate.exported_name.clone()),
            data: applicable.data.clone().map(|mut data| {
                data.base_detail = base_detail.clone();
                data.base_documentation = Some(format!("from '{}'", position.specifier));
                serde_json::to_value(data).unwrap_or_default()
            }),
            ..lsp_types::CompletionItem::default()
        });
    }
    CompletionOutcome {
        items,
        complete: outcome.complete,
    }
}

/// Auto-import: every catalog export whose local name matches the prefix and is
/// not already bound, each carrying the import edit beside the identifier edit.
fn auto_import_items(
    context: &RequestContext<'_>,
    doc: &Document,
    main: &LoadedModule,
    prefix: &str,
    bound: &HashSet<String>,
    auto: &AutoImport,
    kinds: Option<&[ItemKind]>,
) -> CompletionOutcome {
    let uri = doc.uri();
    let text = doc.text();
    let snapshot = context.snapshot();
    let graph = context.graph();
    let catalog = snapshot.import_catalog();
    let plan = snapshot.dependency_plan();
    let visibility = candidate_visibility(plan, &snapshot.project, &main.path);
    let query = CandidateQuery {
        prefix,
        namespace: Some(auto.namespace),
        exclude: bound,
        targets: None,
        forms: FormFilter::Any,
        cap: MAX_AUTO_IMPORT_COMPLETIONS,
        visibility,
    };
    let mut outcome = select_candidates(&catalog, graph, main, &query);
    outcome.items.retain(|candidate| {
        auto.name_context
            .allows(snapshot.sdk.ambient_index(), graph, &candidate.local_name)
            && kinds.is_none_or(|kinds| kinds.contains(&candidate.kind))
    });
    if configuration_is_ambiguous(snapshot, &main.path) {
        outcome.complete = false;
    }
    let session = context.applicability(uri);
    let applicability = import_candidate_applicability(session.as_ref(), uri, &outcome.items);
    let mut candidates = Vec::with_capacity(outcome.items.len());
    let mut kept = Vec::with_capacity(outcome.items.len());
    for (candidate, applicable) in outcome.items.iter().zip(applicability) {
        if !applicable.keep {
            continue;
        }
        candidates.push(candidate.clone());
        kept.push(applicable);
    }
    build_import_items(ImportItemRequest {
        doc,
        uri,
        main,
        graph,
        text,
        items: &parsed_items(snapshot, uri, text),
        candidates: &candidates,
        applicability: &kept,
        replace: auto.replace,
        form: ImportForm::Named,
        taken: bound,
        label_details: true,
        complete: outcome.complete,
        config: import_envelope_context(snapshot, main).0,
        module: import_envelope_context(snapshot, main).1,
    })
}

/// Everything one import-item projection reads.
struct ImportItemRequest<'a> {
    doc: &'a Document,
    uri: &'a str,
    main: &'a LoadedModule,
    graph: &'a ModuleGraph<'a>,
    text: &'a str,
    items: &'a [Item],
    candidates: &'a [ImportCandidate],
    /// One entry per candidate: exclusion is already applied, `note`/`data`
    /// carry the conditional requirements and the resolve envelope.
    applicability: &'a [ImportApplicability],
    replace: TextRange,
    /// The clause form a named-clause completion must use; an auto-import
    /// candidate uses the form its own catalog entry publishes.
    form: ImportForm,
    taken: &'a HashSet<String>,
    /// Whether to spell the source module in `labelDetails.description` (the
    /// auto-import projection) instead of leaving the source to `detail`.
    label_details: bool,
    complete: bool,
    /// The importing module's served configuration id.
    config: String,
    /// The importing module; empty for a file outside every module.
    module: String,
}

/// Project catalog candidates into completion items, each with the identifier
/// replacement as its `textEdit` and the planned import edit as its
/// `additionalTextEdits`.
///
/// A candidate whose import is already present or whose local name collides is
/// **dropped**: an item that cannot carry a correct edit is not offered, which
/// is what keeps an accepted completion from producing a duplicate binding.
fn build_import_items(request: ImportItemRequest<'_>) -> CompletionOutcome {
    let ImportItemRequest {
        doc,
        uri,
        main,
        graph,
        text,
        items,
        candidates,
        applicability,
        replace,
        form,
        taken,
        label_details,
        mut complete,
        config,
        module,
    } = request;
    let edit_range = to_lsp_range(doc, replace);
    let mut projected = Vec::new();
    let planner = ImportEditContext::new(text, items, &main.tree, taken);
    for (index, candidate) in candidates.iter().enumerate() {
        let applicable = applicability.get(index);
        let clause_form = if form == ImportForm::Named && !candidate.form.is_namespace() {
            candidate.form
        } else {
            form
        };
        let import_request = ImportRequest {
            specifier: candidate.specifier.clone(),
            exported_name: candidate.exported_name.clone(),
            local_name: candidate.local_name.clone(),
            form: clause_form,
        };
        let plan = planner.plan(&import_request);
        match plan.result {
            ImportEditResult::AlreadyImported { .. } | ImportEditResult::LocalConflict { .. } => {
                continue;
            }
            ImportEditResult::Added | ImportEditResult::Merged => {}
        }
        if plan.edits.is_empty() {
            continue;
        }
        let additional: Vec<lsp_types::TextEdit> = plan
            .edits
            .iter()
            .map(|edit| lsp_types::TextEdit {
                range: to_lsp_range(doc, edit.range),
                new_text: edit.new_text.clone(),
            })
            .collect();
        if overlaps(replace, &plan.edits) {
            // A primary edit and an import edit must not overlap: a plan that
            // would is refused rather than applied twice over one span.
            complete = false;
            continue;
        }
        let note = format!("from '{}'", candidate.specifier);
        let base_detail = candidate.detail();
        let detail = match applicable.and_then(|applicable| applicable.note.as_deref()) {
            Some(note) if !note.is_empty() => format!("{base_detail} — {note}"),
            _ => base_detail,
        };
        let body = declaration_body(
            graph,
            &candidate.declaration.path,
            candidate.declaration.name_range,
        );
        projected.push(lsp_types::CompletionItem {
            label: import_candidate_label(candidate, &plan.local_name, body.as_ref()),
            kind: Some(export_kind(candidate.kind)),
            detail: Some(detail),
            label_details: label_details.then(|| lsp_types::CompletionItemLabelDetails {
                detail: None,
                description: Some(note.clone()),
            }),
            documentation: Some(lsp_types::Documentation::String(note)),
            text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                range: edit_range,
                new_text: plan.local_name.clone(),
            })),
            additional_text_edits: Some(additional),
            sort_text: Some(import_sort_text(candidate)),
            filter_text: Some(candidate.local_name.clone()),
            data: Some(import_item_data(
                uri,
                candidate,
                &plan,
                clause_form,
                &module,
                &config,
                applicable.and_then(|applicable| applicable.data.as_ref()),
            )),
            ..lsp_types::CompletionItem::default()
        });
    }
    CompletionOutcome {
        items: projected,
        complete,
    }
}

/// The label an import candidate shows: the declaration's head under the name
/// the item inserts, or that name alone when its signature does not pin the
/// display down.
fn import_candidate_label(
    candidate: &ImportCandidate,
    name: &str,
    body: Option<&DeclarationBody>,
) -> String {
    candidate
        .signature
        .as_deref()
        .and_then(|signature| {
            completion_label::declaration_label_with_body(
                candidate.kind,
                name,
                signature,
                body.map(DeclarationBody::facts),
            )
        })
        .unwrap_or_else(|| name.to_owned())
}

/// The declaration-body facts a rendered label reads: whether a body exists,
/// its source, and the module's written function returns and enum names.
struct DeclarationBody {
    present: bool,
    text: String,
    returns: Vec<(String, String)>,
    enums: Vec<String>,
}

impl DeclarationBody {
    fn facts(&self) -> completion_label::BodyFacts<'_> {
        completion_label::BodyFacts {
            present: self.present,
            text: self.present.then_some(self.text.as_str()),
            returns: &self.returns,
            enums: &self.enums,
        }
    }
}

/// Read the body facts of a declaration in an already loaded module.
fn declaration_body_of(
    file: &LoadedModule,
    item: &crate::analysis::item_tree::ItemEntry,
) -> DeclarationBody {
    let text = file.document.text();
    let body_text = item
        .body_range
        .and_then(|body| text.get(symbol_slice(body)))
        .unwrap_or_default();
    let mut returns = Vec::new();
    let mut enums = Vec::new();
    for entry in &file.tree.items {
        match entry.kind {
            ItemKind::Function | ItemKind::ArrowFunction => {
                if let Some(name) = entry.name.as_deref()
                    && let Some(annotation) = written_return(text, entry)
                {
                    returns.push((name.to_owned(), annotation.to_owned()));
                }
            }
            ItemKind::Enum => {
                if let Some(name) = entry.name.clone() {
                    enums.push(name);
                }
            }
            _ => {}
        }
    }
    DeclarationBody {
        present: item.body_range.is_some(),
        text: body_text.to_owned(),
        returns,
        enums,
    }
}

/// The declaration a candidate points at, in the module that owns it. `None`
/// when the site cannot be read, which keeps the label on the bare name.
fn declaration_body(
    graph: &ModuleGraph<'_>,
    path: &std::path::Path,
    name: TextRange,
) -> Option<DeclarationBody> {
    let file = graph.load(path)?;
    let item = file.tree.item_at_name(name)?;
    Some(declaration_body_of(&file, item))
}

/// The written return annotation of one function entry, when it has one.
fn written_return<'a>(
    text: &'a str,
    entry: &crate::analysis::item_tree::ItemEntry,
) -> Option<&'a str> {
    let signature = text.get(symbol_slice(entry.signature_range()))?;
    let (_, annotation) = signature.rsplit_once("):")?;
    let annotation = annotation.trim().trim_end_matches(';').trim_end();
    (!annotation.is_empty() && !annotation.contains("=>")).then_some(annotation)
}

/// Whether the primary replacement overlaps any planned import edit.
fn overlaps(replace: TextRange, edits: &[PlannedEdit]) -> bool {
    edits.iter().any(|edit| {
        let start = u32::from(edit.range.start());
        let end = u32::from(edit.range.end());
        let primary_start = u32::from(replace.start());
        let primary_end = u32::from(replace.end());
        if start == end {
            // An insertion conflicts only when it lands strictly inside the
            // replaced span.
            primary_start < start && start < primary_end
        } else {
            primary_start < end && start < primary_end
        }
    })
}

/// The `sortText` of an auto-import item: a fixed-width, **forward** tier rank
/// followed by the lower-cased local name and the specifier.
///
/// The LSP compares `sortText` ascending and lexicographically, so a rank that
/// grows with [`ImportTier`] (`00` Direct … `05` SdkOhos) puts the most local
/// module first — the order [`select_candidates`] returns the candidates in.
///
/// [`ImportTier`]: crate::analysis::imports::ImportTier
/// [`select_candidates`]: crate::analysis::imports::select_candidates
fn import_sort_text(candidate: &ImportCandidate) -> String {
    format!(
        "{:02}{} {}",
        candidate.tier.rank(),
        candidate.local_name.to_lowercase(),
        candidate.specifier
    )
}

/// Rebuild a path in the platform's native spelling.
///
/// Graph paths can arrive with either separator (`join("a/b")` keeps the
/// slash). The envelope carries strings, so target and declaration must use one
/// spelling or the same file appears under two identities to a client.
fn native_path_display(path: &Path) -> String {
    crate::text::normalize_path_spelling(path)
        .display()
        .to_string()
}

/// The versioned [`DATA_SCHEMA`] envelope of an import item.
fn import_item_data(
    uri: &str,
    candidate: &ImportCandidate,
    plan: &ImportOutcome,
    form: ImportForm,
    module: &str,
    config: &str,
    applicability: Option<&SdkItemData>,
) -> serde_json::Value {
    let mut data = serde_json::Map::new();
    data.insert(
        "schema".to_string(),
        serde_json::Value::String(DATA_SCHEMA.to_string()),
    );
    data.insert("version".to_string(), serde_json::Value::from(DATA_VERSION));
    data.insert(
        "origin".to_string(),
        serde_json::Value::String(ORIGIN_IMPORT.to_string()),
    );
    data.insert(
        "uri".to_string(),
        serde_json::Value::String(uri.to_string()),
    );
    data.insert(
        "specifier".to_string(),
        serde_json::Value::String(candidate.specifier.clone()),
    );
    data.insert(
        "target".to_string(),
        serde_json::Value::String(native_path_display(&candidate.target)),
    );
    data.insert(
        "module".to_string(),
        serde_json::Value::String(module.to_string()),
    );
    data.insert(
        "config".to_string(),
        serde_json::Value::String(config.to_string()),
    );
    data.insert(
        "exported".to_string(),
        serde_json::Value::String(candidate.exported_name.clone()),
    );
    data.insert(
        "local".to_string(),
        serde_json::Value::String(plan.local_name.clone()),
    );
    data.insert(
        "form".to_string(),
        serde_json::Value::String(import_form_name(form).to_string()),
    );
    let mut declaration = serde_json::Map::new();
    declaration.insert(
        "path".to_string(),
        serde_json::Value::String(native_path_display(&candidate.declaration.path)),
    );
    declaration.insert(
        "start".to_string(),
        serde_json::Value::from(u32::from(candidate.declaration.name_range.start())),
    );
    declaration.insert(
        "end".to_string(),
        serde_json::Value::from(u32::from(candidate.declaration.name_range.end())),
    );
    data.insert(
        "declaration".to_string(),
        serde_json::Value::Object(declaration),
    );
    if let Some(applicability) = applicability
        && let Ok(value) = serde_json::to_value(applicability)
    {
        data.insert("applicability".to_string(), value);
    }
    serde_json::Value::Object(data)
}

/// The stable spelling of an import form inside the data envelope.
fn import_form_name(form: ImportForm) -> &'static str {
    match form {
        ImportForm::Named => "named",
        ImportForm::Default => "default",
        ImportForm::Namespace => "namespace",
        ImportForm::TypeOnlyNamed => "type-only-named",
        ImportForm::TypeOnlyDefault => "type-only-default",
    }
}

/// Every name the file binds at module scope: imports, top-level declarations
/// and everything visible from the first offset. The planner reads it to decide
/// whether a requested local name needs an alias.
fn file_bound_names(main: &LoadedModule) -> HashSet<String> {
    visible_symbols(&main.scope, TextPosition::default())
        .iter()
        .map(|symbol| symbol.name.clone())
        .collect()
}
fn export_kind(kind: ItemKind) -> lsp_types::CompletionItemKind {
    match kind {
        ItemKind::Function | ItemKind::ArrowFunction => lsp_types::CompletionItemKind::FUNCTION,
        ItemKind::Const => lsp_types::CompletionItemKind::CONSTANT,
        ItemKind::Let | ItemKind::Var => lsp_types::CompletionItemKind::VARIABLE,
        ItemKind::Class => lsp_types::CompletionItemKind::CLASS,
        ItemKind::Struct => lsp_types::CompletionItemKind::STRUCT,
        ItemKind::Interface | ItemKind::Annotation => lsp_types::CompletionItemKind::INTERFACE,
        ItemKind::Enum => lsp_types::CompletionItemKind::ENUM,
        ItemKind::EnumMember => lsp_types::CompletionItemKind::ENUM_MEMBER,
        ItemKind::Field => lsp_types::CompletionItemKind::FIELD,
        ItemKind::TypeAlias => lsp_types::CompletionItemKind::TYPE_PARAMETER,
        ItemKind::Namespace => lsp_types::CompletionItemKind::MODULE,
        _ => lsp_types::CompletionItemKind::PROPERTY,
    }
}

fn scope_item(symbol: &Symbol, label: Option<String>) -> lsp_types::CompletionItem {
    let rendered = label.unwrap_or_else(|| symbol.name.clone());
    let mut item = lsp_types::CompletionItem {
        label: rendered,
        kind: Some(scope_kind(symbol.kind)),
        detail: Some(symbol.kind.detail().to_string()),
        ..lsp_types::CompletionItem::default()
    };
    if item.label != symbol.name {
        // The rendered label is presentation; the spelling the item inserts,
        // matches against and replaces stays the declaration's name.
        item.filter_text = Some(symbol.name.clone());
    }
    item
}

/// The rendered label the reference shows for one visible symbol: a local
/// declaration's own head, or — for an import binding — the head of the
/// declaration it resolves to. `None` keeps the bare name.
fn scope_label(
    context: &RequestContext<'_>,
    main: Option<&LoadedModule>,
    text: &str,
    caret: TextSize,
    symbol: &Symbol,
) -> Option<String> {
    let main = main?;
    // A caret between a decorator and the decorated type's body is still the
    // declaration header: the reference lists later module bindings by name
    // there, unlike the statement positions that render forward declarations.
    if symbol.name_range.start() > caret && type_header_at(main, caret) {
        return None;
    }
    // Inside a type body the reference lists enclosing module bindings by name
    // only, so a member-position caret does not get their annotations either.
    if let Some(body) = type_body_at(main, caret)
        && (symbol.name_range.start() < body.start() || symbol.name_range.start() > body.end())
    {
        return None;
    }
    if symbol.kind == SymbolKind::Import {
        return import_binding_label(context, main, symbol);
    }
    if symbol.kind == SymbolKind::Parameter {
        return completion_label::parameter_label(
            &symbol.name,
            text.get(symbol_slice(symbol.range))?,
        );
    }
    let item = main.tree.item_at_name(symbol.name_range);
    let kind = item
        .map(|item| item.kind)
        .or_else(|| item_kind(symbol.kind))?;
    let body = item.map(|item| declaration_body_of(main, item));
    let slice = match item {
        Some(item) => text.get(symbol_slice(item.signature_range()))?,
        None => text.get(symbol_slice(symbol.range))?,
    };
    completion_label::declaration_label_with_body(
        kind,
        &symbol.name,
        slice,
        body.as_ref().map(DeclarationBody::facts),
    )
}

fn symbol_slice(range: TextRange) -> std::ops::Range<usize> {
    usize::from(range.start())..usize::from(range.end())
}

/// Whether the caret sits between the start of a top-level type declaration
/// (its decorator included) and its body brace.
fn type_header_at(main: &LoadedModule, caret: TextSize) -> bool {
    main.tree.items.iter().any(|item| {
        matches!(
            item.kind,
            ItemKind::Class
                | ItemKind::Struct
                | ItemKind::Interface
                | ItemKind::Annotation
                | ItemKind::Enum
                | ItemKind::Namespace
        ) && item.range.start() < caret
            && item.body_range.is_some_and(|body| caret < body.start())
    })
}

/// The body of the top-level type declaration the caret sits in, if any.
fn type_body_at(main: &LoadedModule, caret: TextSize) -> Option<TextRange> {
    main.tree.items.iter().find_map(|item| {
        let body = item.body_range?;
        (matches!(
            item.kind,
            ItemKind::Class | ItemKind::Struct | ItemKind::Interface | ItemKind::Annotation
        ) && body.start() <= caret
            && caret <= body.end())
        .then_some(body)
    })
}

/// The declaration held by an import binding, rendered under the local name.
fn import_binding_label(
    context: &RequestContext<'_>,
    main: &LoadedModule,
    symbol: &Symbol,
) -> Option<String> {
    let binding = main.tree.import_binding(&symbol.name)?;
    let imported = match &binding.imported {
        ImportedName::Named { name, .. } => name.as_str(),
        ImportedName::Default => "default",
        ImportedName::Namespace => return None,
    };
    let target = context.graph().resolve_specifier(
        main,
        &binding.specifier,
        TextRange::empty(symbol.name_range.start()),
    )?;
    let target = context.graph().load(&target)?;
    let export = find_export(context.graph(), &target, imported)?;
    let body = declaration_body(
        context.graph(),
        &export.declaration.path,
        export.declaration.name_range,
    );
    completion_label::declaration_label_with_body(
        export.kind,
        &symbol.name,
        export.signature.as_deref()?,
        body.as_ref().map(DeclarationBody::facts),
    )
}

fn item_kind(kind: SymbolKind) -> Option<ItemKind> {
    Some(match kind {
        SymbolKind::Function => ItemKind::Function,
        SymbolKind::Class => ItemKind::Class,
        SymbolKind::Struct => ItemKind::Struct,
        SymbolKind::Interface | SymbolKind::Annotation => ItemKind::Interface,
        SymbolKind::Enum => ItemKind::Enum,
        SymbolKind::EnumMember => ItemKind::EnumMember,
        SymbolKind::Field => ItemKind::Field,
        SymbolKind::Const => ItemKind::Const,
        SymbolKind::Let => ItemKind::Let,
        SymbolKind::Var => ItemKind::Var,
        SymbolKind::TypeAlias => ItemKind::TypeAlias,
        SymbolKind::Namespace | SymbolKind::Module => ItemKind::Namespace,
        SymbolKind::Parameter | SymbolKind::TypeParameter | SymbolKind::Import => return None,
    })
}

fn scope_kind(kind: SymbolKind) -> lsp_types::CompletionItemKind {
    match kind {
        SymbolKind::Function => lsp_types::CompletionItemKind::FUNCTION,
        SymbolKind::Class => lsp_types::CompletionItemKind::CLASS,
        SymbolKind::Struct => lsp_types::CompletionItemKind::STRUCT,
        SymbolKind::Interface | SymbolKind::Annotation => lsp_types::CompletionItemKind::INTERFACE,
        SymbolKind::Enum => lsp_types::CompletionItemKind::ENUM,
        SymbolKind::EnumMember => lsp_types::CompletionItemKind::ENUM_MEMBER,
        SymbolKind::Field => lsp_types::CompletionItemKind::FIELD,
        SymbolKind::Const => lsp_types::CompletionItemKind::CONSTANT,
        SymbolKind::Let | SymbolKind::Var => lsp_types::CompletionItemKind::VARIABLE,
        SymbolKind::TypeAlias => lsp_types::CompletionItemKind::TYPE_PARAMETER,
        SymbolKind::Parameter => lsp_types::CompletionItemKind::VARIABLE,
        SymbolKind::TypeParameter => lsp_types::CompletionItemKind::TYPE_PARAMETER,
        SymbolKind::Namespace | SymbolKind::Module | SymbolKind::Import => {
            lsp_types::CompletionItemKind::MODULE
        }
    }
}

/// The direct members of a type declaration as completion candidates,
/// deduplicated by name in declaration order: fields and methods for
/// class/struct/interface bodies, enum members for enums, every named child
/// for namespaces. Each candidate carries the declaration's own kind, which the
/// type-position ordering reads and the rendered completion kind flattens
/// ([`MemberCandidate`]).
fn member_items(declaration: &Item) -> Vec<MemberCandidate> {
    let mut seen = HashSet::new();
    declaration
        .members
        .iter()
        .filter(|member| match declaration.kind {
            ItemKind::Enum => member.kind == ItemKind::EnumMember,
            ItemKind::Namespace => member.name.is_some(),
            _ => {
                matches!(member.kind, ItemKind::Field | ItemKind::Function) && member.name.is_some()
            }
        })
        .filter_map(|member| {
            let name = member.name.as_deref()?;
            seen.insert(name).then(|| {
                (
                    member.kind,
                    lsp_types::CompletionItem {
                        label: name.to_string(),
                        kind: Some(member_kind(member.kind)),
                        detail: Some(member_detail(member.kind).to_string()),
                        ..lsp_types::CompletionItem::default()
                    },
                )
            })
        })
        .collect()
}

fn member_kind(kind: ItemKind) -> lsp_types::CompletionItemKind {
    match kind {
        ItemKind::Field => lsp_types::CompletionItemKind::FIELD,
        ItemKind::Function => lsp_types::CompletionItemKind::METHOD,
        ItemKind::EnumMember => lsp_types::CompletionItemKind::ENUM_MEMBER,
        _ => lsp_types::CompletionItemKind::PROPERTY,
    }
}

fn member_detail(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Field => "field",
        ItemKind::Function => "method",
        ItemKind::EnumMember => "enum member",
        _ => "property",
    }
}

/// The innermost class/struct item whose span contains `offset`.
fn enclosing_type(items: &[Item], offset: usize) -> Option<&Item> {
    items.iter().find_map(|item| {
        if !span_contains(item.range, offset) {
            return None;
        }
        enclosing_type(&item.members, offset)
            .or_else(|| matches!(item.kind, ItemKind::Class | ItemKind::Struct).then_some(item))
    })
}

pub(crate) fn span_contains(range: crate::text::TextRange, offset: usize) -> bool {
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    start <= offset && offset < end
}

/// The completion context at the caret: the prefix (the token the caret is
/// extending — [`Caret::prefix_token`]) plus where the caret sits. `None` inside
/// string/template/regex literal text or a comment — no token is offered there.
///
/// A member request is **the `.`/`?.` the caret sits after**: the dot directly
/// before the identifier being extended (`window.Win|`), the dot the caret
/// directly follows (`window.|`), or the last token it follows across trivia
/// (`window. |)`). [`Caret::prefix_token`]'s *extending* boundary rule reads the
/// first, [`Caret::token_before`] the last; everything else completes the whole
/// scope. The prefix is the text strictly before the caret in the extended
/// token: empty at the token's leading edge, a partial spelling inside it, and
/// the complete spelling when the caret follows its final character.
fn completion_context<'a>(caret: &'a Caret<'_>) -> Option<(&'a str, Context)> {
    let text = caret.text();
    let tokens = caret.tokens();
    let Some(at) = caret.prefix_token() else {
        if cursor_in_comment(text, tokens, u32::from(caret.offset()) as usize) {
            return None;
        }
        return Some(("", member_or_scope(text, tokens, caret, None)));
    };
    let token = &tokens[at.index];
    let token_start = u32::from(token.range.start()) as usize;
    let caret_offset = u32::from(caret.offset()) as usize;
    if at.contains
        && matches!(
            token.kind,
            TokenKind::String
                | TokenKind::Regex
                | TokenKind::Template
                | TokenKind::TemplateHead
                | TokenKind::TemplateMiddle
                | TokenKind::TemplateTail
        )
    {
        return None;
    }
    if token.kind == TokenKind::Ident {
        let context = member_or_scope(text, tokens, caret, Some(at.index));
        let prefix = if at.contains {
            text.get(token_start..caret_offset)?
        } else {
            token_text(text, token)?
        };
        return Some((prefix, context));
    }
    Some(("", member_or_scope(text, tokens, caret, None)))
}

/// Where a completion request at this caret sits: the member context of the
/// `.`/`?.` it follows, else the scope.
///
/// `extended` is the identifier token the caret is extending; the dot is the
/// token directly before it, through the token stream, so trivia never separates
/// them. With no extended identifier the dot is the last token the caret follows
/// ([`Caret::token_before`]), which reads `window.|` and `window. |)` alike.
fn member_or_scope(
    text: &str,
    tokens: &[Token],
    caret: &Caret<'_>,
    extended: Option<usize>,
) -> Context {
    let dot = match extended {
        Some(index) => index.checked_sub(1),
        None => caret.token_before().map(|before| before.index),
    };
    match dot.filter(|index| matches!(tokens[*index].kind, TokenKind::Dot | TokenKind::QuestionDot))
    {
        Some(dot) => Context::Member(receiver(text, tokens, dot)),
        None => Context::Scope,
    }
}

/// The receiver before the `.`/`?.` at `dot_index`: a bare `this` targets the
/// enclosing type, a `this`-headed chain targets a member of it, another
/// identifier carries its name and span (the inference query range), and
/// everything else (grouped expressions, element accesses, other reserved
/// words) has no target.
fn receiver(text: &str, tokens: &[Token], dot_index: usize) -> Option<MemberTarget> {
    let object = tokens.get(dot_index.checked_sub(1)?)?;
    match object.kind {
        TokenKind::Ident => {
            // The whole dotted receiver chain ending at the token before the
            // dot: `ohos.ability` in `ohos.ability.` so a nested SDK namespace's
            // members are offered. A single identifier keeps the exact name and
            // span the inference query reads.
            let last = dot_index.checked_sub(1)?;
            let mut start = last;
            while start >= 2
                && matches!(
                    tokens[start - 1].kind,
                    TokenKind::Dot | TokenKind::QuestionDot
                )
                && tokens[start - 2].kind == TokenKind::Ident
            {
                start -= 2;
            }
            if start == last {
                // A single identifier receiver: `this` targets the enclosing
                // type, anything else carries its own name.
                let word = token_text(text, object)?;
                if crate::analysis::arkui::is_this_receiver(word) {
                    return Some(MemberTarget::This);
                }
            }
            let mut name = String::new();
            let mut at = start;
            while at <= last {
                if at > start {
                    name.push('.');
                }
                name.push_str(token_text(text, &tokens[at])?);
                at += 2;
            }
            let head = name.split('.').next().unwrap_or(&name);
            if let Some(chain) = name
                .strip_prefix("this.")
                .or_else(|| name.strip_prefix("$$this."))
            {
                // `this.sampleItem`: the head is a receiver, not a lexical name,
                // so the reserved-word filter below must not refuse it. The
                // chain after `this` names a member of the enclosing type.
                Some(MemberTarget::ThisMember {
                    chain: chain.to_string(),
                })
            } else if is_reserved_word(head) {
                None
            } else {
                Some(MemberTarget::Name {
                    name,
                    range: tokens[last].range,
                })
            }
        }
        TokenKind::RParen | TokenKind::RBrace => {
            // A receiver that ends in a call (`Text('x').`) or in an ArkUI
            // trailing body (`Column() { … }.`): the shared expression
            // projection types it from its own tokens, so a multi-segment
            // chain (`Text('x').id('a').`) continues through every declared
            // step. A grouped expression `(f()).` and an element access
            // `arr[0].` are not this shape and keep the fail-closed `None`.
            if object.kind == TokenKind::RBrace {
                let open = matching_open_paren(tokens, dot_index - 1)?;
                let before = tokens.get(open.checked_sub(1)?)?;
                if before.kind != TokenKind::RParen {
                    return None;
                }
            }
            Some(MemberTarget::Call {
                receiver_end: dot_index - 1,
            })
        }
        _ => None,
    }
}

/// The index of the bracket/brace/paren that opens the group closed at `close`,
/// matching **by kind** so a brace inside a call argument cannot be mistaken for
/// the block that closes an ArkUI trailing body. `None` for an unbalanced
/// stream (recovery).
fn matching_open_paren(tokens: &[Token], close: usize) -> Option<usize> {
    let mut stack: Vec<TokenKind> = Vec::new();
    for index in (0..=close).rev() {
        let expected = match tokens[index].kind {
            TokenKind::RParen => TokenKind::LParen,
            TokenKind::RBracket => TokenKind::LBracket,
            TokenKind::RBrace => TokenKind::LBrace,
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                let expected = stack.pop()?;
                if tokens[index].kind != expected {
                    return None;
                }
                if stack.is_empty() {
                    return Some(index);
                }
                continue;
            }
            _ => continue,
        };
        stack.push(expected);
    }
    None
}

/// Member candidates from the receiver's inferred type (gap plan task N6 over
/// the N4 body-inference API). Only object-literal receivers offer members
/// (methods by label, parameter lists deferred); every other inferred type —
/// `unknown` for import bindings, `error` for unresolvable names, references for
/// class/enum names — is `None`, leaving the structural `<Type>.` lookup in
/// charge. Receivers outside the lowered bodies answer `None` the same way.
fn inferred_member_items(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    receiver: TextRange,
) -> Option<Vec<lsp_types::CompletionItem>> {
    let file = snapshot.file_id(uri)?;
    expr_type_in_file(snapshot, file, receiver.start())?
        .members
        .map(|members| members.iter().map(member_item).collect())
}

/// One object-literal property as a completion item: function-typed
/// properties complete as methods, everything else as properties (the
/// parameter list display is deferred; the label is this slice's contract).
fn member_item(member: &TypeMember) -> lsp_types::CompletionItem {
    let method = member.kind == TypeMemberKind::Method;
    lsp_types::CompletionItem {
        label: member.name.clone(),
        kind: Some(if method {
            lsp_types::CompletionItemKind::METHOD
        } else {
            lsp_types::CompletionItemKind::PROPERTY
        }),
        detail: Some(if method { "method" } else { "property" }.to_string()),
        ..lsp_types::CompletionItem::default()
    }
}

/// Whether `offset` lies inside a `//`, `/* */`, or shebang comment. The
/// lexer drops comments, so comment spans are reconstructed from the gaps
/// between tokens, which contain only trivia.
fn cursor_in_comment(text: &str, tokens: &[Token], offset: usize) -> bool {
    let mut gap_start = 0usize;
    let mut gap_end = text.len();
    for token in tokens {
        let start = u32::from(token.range.start()) as usize;
        let end = u32::from(token.range.end()) as usize;
        if start > offset {
            gap_end = start;
            break;
        }
        gap_start = gap_start.max(end);
    }
    if offset < gap_start || offset >= gap_end {
        return false;
    }
    let bytes = text.as_bytes();
    let mut index = gap_start;
    // A shebang line is lexer trivia at the very start of the file.
    if gap_start == 0 && bytes.starts_with(b"#!") {
        let end = bytes[..gap_end]
            .iter()
            .position(|byte| *byte == b'\n')
            .unwrap_or(gap_end);
        if (index..end).contains(&offset) {
            return true;
        }
        index = end;
    }
    while index + 1 < gap_end {
        let comment_end = match (bytes[index], bytes[index + 1]) {
            (b'/', b'/') => bytes[index..gap_end]
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(gap_end, |at| index + at),
            (b'/', b'*') => {
                let mut cursor = index + 2;
                loop {
                    if cursor + 1 >= gap_end {
                        break gap_end;
                    }
                    if bytes[cursor] == b'*' && bytes[cursor + 1] == b'/' {
                        break cursor + 2;
                    }
                    cursor += 1;
                }
            }
            _ => {
                index += 1;
                continue;
            }
        };
        if (index..comment_end).contains(&offset) {
            return true;
        }
        index = comment_end.max(index + 1);
    }
    false
}

/// The token's source text; `None` when the range is not on a character
/// boundary, which cannot happen for lexer-produced tokens.
fn token_text<'a>(text: &'a str, token: &Token) -> Option<&'a str> {
    let start = u32::from(token.range.start()) as usize;
    let end = u32::from(token.range.end()) as usize;
    text.get(start..end)
}

#[cfg(test)]
mod ambient_stream_tests {
    use super::*;
    /// The declaration name an item's label starts with: a rendered scope
    /// label keeps the plain name first (`value: 1`).
    fn label_head(label: &str) -> &str {
        let end = label.find([':', '(', '<']).unwrap_or(label.len());
        &label[..end]
    }
    use crate::analysis::host::AnalysisHost;
    use crate::base_db::MemLoaderIo;
    use crate::cancel::CancelToken;
    use crate::project::model::{ModuleModel, ProjectModel};
    use crate::resolution::sdk::SdkModel;

    #[test]
    fn cancelled_ambient_stream_does_not_consume_or_poison_the_sdk_index() {
        let root = PathBuf::from("/ambient-stream/project");
        let mut project = ProjectModel::detached(&root);
        project.modules.push(ModuleModel {
            name: "entry".into(),
            root: root.clone(),
            source_root: root.clone(),
            language: crate::text::LanguageKind::ArkTs,
            dependencies: Default::default(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        });
        let io = Arc::new(MemLoaderIo::new());
        io.add_dir("/ambient-stream/sdk/openharmony/ets/api/global");
        let page = root.join("main.ets");
        let text = "const published = Publisher;\nconst result = Name";
        io.add_file(&page, text).add_file(
            "/ambient-stream/sdk/sdk-pkg.json",
            "{\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}",
        );
        let declarations = "declare const Publisher: number;\n".to_owned()
            + &(0..64)
                .map(|index| format!("declare const Name{index:03}: number;\n"))
                .collect::<String>();
        io.add_file(
            "/ambient-stream/sdk/openharmony/ets/component/names.d.ts",
            declarations,
        );
        let sdk = Arc::new(SdkModel::load(
            io.as_ref(),
            PathBuf::from("/ambient-stream/sdk"),
        ));
        assert!(sdk.ambient_index().iter_names().count() >= 64);
        let mut host = AnalysisHost::with_loader_io(Arc::new(project), sdk, io);
        assert!(host.preload_project().report.failures.is_empty());
        let snapshot = host.snapshot();
        let bound = HashSet::new();
        let baseline = ambient_surface_items(
            &RequestContext::new(&snapshot),
            "",
            "Name",
            &bound,
            None,
            false,
        );
        assert_eq!(baseline.0.len(), 64);
        assert!(baseline.1, "{:?}", snapshot.sdk.ambient_index().discovery());
        for checkpoint in [1, 16] {
            let token = CancelToken::after(checkpoint);
            let cancelled = snapshot.clone().with_cancellation(token.clone());
            let context = RequestContext::new(&cancelled);
            if checkpoint > 1 {
                assert!(context.graph().resolve_ambient("Name000").is_some());
                assert!(token.reads() < checkpoint);
            }
            let reads = cancelled.provider_reads();
            let (items, complete) =
                ambient_surface_items(&context, "", "Name", &bound, None, false);
            assert!(items.is_empty());
            assert!(!complete);
            assert!(token.reads() <= checkpoint + 4);
            assert_eq!(cancelled.provider_reads(), reads);
        }
        assert_eq!(
            ambient_surface_items(
                &RequestContext::new(&snapshot),
                "",
                "Name",
                &bound,
                None,
                false,
            ),
            baseline
        );
    }

    #[test]
    fn member_projection_preserves_explicit_text_edits() {
        let range = lsp_types::Range::new(
            lsp_types::Position::new(0, 4),
            lsp_types::Position::new(0, 7),
        );
        let explicit = lsp_types::CompletionItem {
            label: "value: string".to_string(),
            kind: Some(lsp_types::CompletionItemKind::FIELD),
            filter_text: Some("value".to_string()),
            text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                range,
                new_text: "value".to_string(),
            })),
            ..lsp_types::CompletionItem::default()
        };
        let projected = member_replacement(CompletionOutcome {
            items: vec![explicit.clone()],
            complete: true,
        });
        assert_eq!(projected.items, [explicit]);

        let implicit = lsp_types::CompletionItem {
            label: "run(): void".to_string(),
            kind: Some(lsp_types::CompletionItemKind::METHOD),
            filter_text: Some("run".to_string()),
            ..lsp_types::CompletionItem::default()
        };
        let projected = member_replacement(CompletionOutcome {
            items: vec![implicit],
            complete: true,
        });
        assert_eq!(projected.items[0].text_edit, None);
        assert_eq!(projected.items[0].insert_text.as_deref(), Some("run()"));
    }

    #[test]
    fn a_full_tier_zero_bucket_stops_before_the_ambient_name_tail() {
        let names: Vec<_> = (0..600).map(|index| format!("Name{index:03}")).collect();
        let scan = scan_ambient_names(
            names.iter().map(String::as_str),
            "Name",
            &HashSet::new(),
            true,
            || false,
            |_, _| AmbientCandidateOutcome::Emitted,
        )
        .expect("the scan is not cancelled");

        assert!(!scan.complete);
        assert_eq!(scan.stats.name_scans, MAX_AMBIENT_COMPLETIONS + 1);
        assert_eq!(scan.stats.candidates, MAX_AMBIENT_COMPLETIONS + 1);
        assert_eq!(scan.stats.tier0_matches, MAX_AMBIENT_COMPLETIONS + 1);
        assert_eq!(scan.stats.tier1_candidates, 0);
        assert_eq!(scan.stats.tier2_candidates, 0);
        assert!(scan.stats.name_scans < names.len());
    }

    #[test]
    fn the_cap_is_complete_only_when_no_later_candidate_can_be_emitted() {
        let names: Vec<_> = (0..300).map(|index| format!("Name{index:03}")).collect();
        let scan = scan_ambient_names(
            names.iter().map(String::as_str),
            "Name",
            &HashSet::new(),
            true,
            || false,
            |_, emitted| {
                if emitted < MAX_AMBIENT_COMPLETIONS {
                    AmbientCandidateOutcome::Emitted
                } else {
                    AmbientCandidateOutcome::Skipped
                }
            },
        )
        .expect("the scan is not cancelled");

        assert!(scan.complete);
        assert_eq!(scan.stats.name_scans, names.len());
        assert_eq!(scan.stats.candidates, names.len());
    }

    #[test]
    fn cache_trace_reports_reuse_and_every_accounted_budget() {
        let root = PathBuf::from("/completion-cache-trace/project");
        let mut project = ProjectModel::detached(&root);
        project.modules.push(ModuleModel {
            name: "entry".into(),
            root: root.clone(),
            source_root: root.clone(),
            language: crate::text::LanguageKind::ArkTs,
            dependencies: Default::default(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        });
        let io = Arc::new(MemLoaderIo::new());
        io.add_dir("/completion-cache-trace/sdk/openharmony/ets/api/global");
        let page = root.join("main.ets");
        let text = "const value = 1;\nconst result = va";
        io.add_file(&page, text).add_file(
            "/completion-cache-trace/sdk/sdk-pkg.json",
            "{\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}",
        );
        let sdk = Arc::new(SdkModel::load(
            io.as_ref(),
            PathBuf::from("/completion-cache-trace/sdk"),
        ));
        let mut host = AnalysisHost::with_loader_io(Arc::new(project), sdk, io);
        assert!(host.preload_project().report.failures.is_empty());
        let uri = crate::text::path_to_uri(&page);
        host.open_document(Document::new(uri.clone(), 1, text.to_owned()));
        let snapshot = host.snapshot();
        let position = lsp_types::Position::new(
            1,
            u32::try_from(
                text.lines()
                    .nth(1)
                    .expect("one completed line")
                    .encode_utf16()
                    .count(),
            )
            .expect("the fixture line fits an LSP position"),
        );

        let first_start = completion_trace_start(&snapshot);
        let first = completion(&snapshot, &uri, position);
        let first_trace = completion_cache_trace_line(&snapshot, &first_start);

        let second_start = completion_trace_start(&snapshot);
        let second = completion(&snapshot, &uri, position);
        let second_trace = completion_cache_trace_line(&snapshot, &second_start);

        assert_eq!(first, second, "one revision answers the same way");
        assert!(
            first
                .iter()
                .any(|item| matches!(label_head(&item.label), "value" | "va")),
            "the fixture exercises a real Completion query: {first:#?}"
        );
        for field in [
            "path_builds=",
            "surface_candidate_queries=",
            "parse_budget_bytes=",
            "member_budget_bytes=",
            "module_budget_bytes=",
            "semantic_budget_bytes=",
            "inference_hits=",
        ] {
            assert!(
                first_trace.contains(field),
                "missing {field:?}: {first_trace}"
            );
        }
        assert!(
            second_trace.contains("parse_hits="),
            "the repeated request reports cache reuse: {second_trace}"
        );
        assert!(
            second_trace.contains("surface_cache_hits=")
                || second_trace.contains("surface_cache_misses="),
            "the repeated request reports surface cache activity: {second_trace}"
        );

        host.set_parse_cache_budget(0);
        host.set_member_candidate_budget(0);
        host.set_module_load_budget(0);
        let low_retention = host.snapshot();
        let low = completion(&low_retention, &uri, position);
        assert_eq!(
            first, low,
            "removing optional retention changes latency, never the answer"
        );
        assert_eq!(low_retention.parse_cache().stats().budget_bytes, 0);
        assert_eq!(low_retention.member_candidate_stats().budget_bytes, 0);
        assert_eq!(low_retention.module_load_cache_stats().budget_bytes, 0);
    }
}
