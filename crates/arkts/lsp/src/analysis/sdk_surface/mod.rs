//! The SDK's public declaration **surface**: one declaration-driven resolver
//! behind completion, signature help and hover (plan item §10.5-5, "完整 SDK
//! 公共类型面").
//!
//! Before this module the SDK was reachable for `definition`/`references`/
//! rename-refusal only: a caret on `Text`, `wantAbilityName`, `fontSize`
//! resolved to a declaration *location*, but nothing offered the declaration's
//! members, its call signatures, or its rendered type. This module closes that
//! gap by resolving the SDK's declarations structurally — from the parsed
//! declaration files, never from a hard-coded component/attribute/kits list —
//! and exposing one surface for all three features, so the same declaration
//! produces the same kind, member set, signature text and type display whether
//! it was reached by name, by member access, or by call-result chaining.
//!
//! # What is resolved
//!
//! * **Ambient/global names** — the names the SDK makes visible without an
//!   import (`Text`, `Column`, `Resource`), enumerated by
//!   [`ModuleGraph::ambient_names`] and resolved by
//!   [`ModuleGraph::resolve_ambient`].
//! * **Unqualified names in a module** — a top-level declaration of the module
//!   itself, then an import binding (through the module graph's export
//!   resolution: `hilog` through `@kit.PerformanceAnalysisKit` lands on
//!   `declare namespace hilog` in `@ohos.hilog.d.ts`), then the ambient
//!   surface.
//! * **Members** — a namespace's named children, a class/struct/interface's
//!   fields and methods (overload groups merged into one member with all of
//!   their signatures), an enum's members, transitively through `extends`.
//! * **Call-result chaining** — `Text('x').fontSize(…)` is resolved as:
//!   identifier `Text` → `declare const Text: TextInterface` → the interface's
//!   call signature `(content?: string): TextAttribute` → `declare class
//!   TextAttribute` → `fontSize`. The chain reads declarations only.
//! * **`type` aliases** — a receiver whose written type is an alias denotes the
//!   type the alias's right-hand side writes: the expression is
//!   read by the surface's one type reader and adopted wherever a projected
//!   receiver type is built, then folded by the **same**
//!   [`SdkSurface::members_of_surface_type`] entry every written
//!   union/intersection goes through. Expansion is bounded by
//!   [`MAX_ALIAS_DEPTH`] and cycle-guarded; a chain this layer refuses keeps the
//!   historical fail-closed answer ([`Degradation::HeritageCycle`] /
//!   [`Degradation::TraversalBound`] / [`Degradation::UnresolvedType`]).
//! * **Signatures** — parameter names, `?` optional markers, `...` rest
//!   markers, defaults and the declared return type, for a function/method
//!   (every overload of a merged group), the call signatures of an interface a
//!   value is annotated with, and a class's declared constructors.
//!
//! # Degradation, never fabrication
//!
//! Everything the model cannot read degrades to `unknown`/absent with an
//! explicit `complete: bool` marker and a machine-readable [`Degradation`]
//! list: an unresolved `extends` base, a generic `extends Base<Arg>` whose type
//! parameters are not substituted, a member whose type is a bare type
//! parameter, a non-simple type expression that names no declaration, an
//! object-literal `type` alias, a heritage cycle, and the traversal bound
//! ([`MAX_HERITAGE_DEPTH`] heritage edges and [`MAX_SURFACE_MEMBERS`] members).
//! A degraded surface never invents a member name, a parameter or a signature
//! body; it either reports the declared text verbatim or `unknown`.
//!
//! # Identity and cost
//!
//! A [`SurfaceDecl`] carries the SDK file that owns the declaration
//! (`Arc<LoadedModule>`) and the declaration's own name token, so hover can
//! report the same provenance completion and signature help show. Every read
//! goes through the snapshot's parse entry point and the request's module
//! graph over frozen inputs; the resolver never touches `std::fs`, so a
//! preloaded snapshot keeps `provider_reads() == 0`. Output order is source
//! order (ambient names are the sorted set the graph exposes); no
//! `HashMap` iteration order reaches a user-visible list.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use crate::analysis::module_graph::ModuleGraph;
use crate::analysis::query::ParsedFile;
use crate::analysis::snapshot::AnalysisSnapshot;

// The responsibility-aligned submodules. `mod.rs` owns the façade type and the
// public re-exports; the submodules own the declaration model, the declaration
// documentation model, the type reader, the member/heritage resolver and the
// rendering, respectively.
mod annotations;
mod applicability;
mod atomic;
mod docs;
mod members;
mod model;
mod projection;
mod render;
mod type_parser;
pub(super) use type_parser::import_type_alias;

use model::ModuleText;

pub use annotations::{
    AnnotationBlock, AnnotationEntry, AnnotationFacts, AnnotationFactsWeak, AnnotationKind,
    ApiVersion, AppModel, DeclAnnotations, DeclIdentity, DeviceFacts, FactsBudget,
    MalformedAnnotation, MalformedReason, Support, SupportQuery, Supported, SysCapClaim,
    TagSupport, Unknown, Unsupported, VersionRange,
};
pub(crate) use applicability::partially_supported_syscap;
pub use applicability::{
    API_COMPATIBILITY_CHECK_FIELD, ApplicabilityCache, ApplicabilityContext,
    ApplicabilityContextId, ApplicabilityProblem, ApplicabilityProblemKind, ApplicabilityReason,
    ApplicabilityUnknown, ApplicabilityVerdict, CapabilityGuard, CompatibilityCheck,
    CompatibilityRisk, CompatibilitySeverity, CompileBoundary, DEFAULT_API_COMPATIBILITY_CHECK,
    DeclarationApplicability, DeviceAggregate, DeviceApplicability, DeviceOutcome, DeviceSupport,
    GuardReach, ProtectionFacts, ProtectionKind, ProtectionOutcome, Suppression, TargetBehavior,
    VersionGuard,
};
pub use atomic::{
    ATOMIC_SERVICE_RULE_EPOCH, AtomicServiceAssessment, AtomicServiceBundle,
    AtomicServiceEligibility, AtomicServiceProject, AtomicServiceRefusal, AtomicServiceRuntime,
    AtomicServiceSubject, AtomicServiceUnknown,
};
pub use docs::{
    Doc, DocMarkup, DocParam, extract_doc, leading_block_ranges, render_docs, render_docs_as,
};
pub(crate) use model::canonical_member_name;
pub use model::{
    Degradation, MAX_ALIAS_DEPTH, MAX_AMBIENT_COMPLETIONS, MAX_HERITAGE_DEPTH, MAX_SURFACE_MEMBERS,
    MAX_TYPE_DEPTH, MemberSurface, OverloadAnnotations, SignatureSurface, SurfaceDecl,
    SurfaceMember, SurfaceMemberShape, SurfaceParameter, SurfaceSignature, SurfaceType,
};

pub(crate) fn is_intrinsic_type_name(name: &str) -> bool {
    model::INTRINSIC_TYPES.contains(&name)
}

pub(crate) use projection::initializer_is_callable;
pub use projection::{ExpressionType, MAX_PROJECTION_DEPTH};
pub(crate) use render::{enclosing_type_member, render_type_member_headline};
pub use type_parser::mentions_unbound;

/// The declaration-driven SDK surface for one request: the snapshot, the
/// request's module graph, and a per-path memo of the parsed declaration
/// modules.
///
/// Constructing one is cheap; the memo is per request and never outlives it.
pub struct SdkSurface<'a, 'g> {
    snapshot: &'a AnalysisSnapshot,
    graph: &'g ModuleGraph<'a>,
    modules: ModuleCache,
    // Header-only completion must not re-enter the parse cache once per name
    // when hundreds of names share the same declaration file.
    ambient_parses: RefCell<HashMap<PathBuf, Option<Arc<ParsedFile>>>>,
    /// The request's memo of parsed annotation facts, keyed by declaration
    /// identity plus the digest of its leading blocks. Cloning a
    /// surface handle shares them; a surface built with
    /// [`SdkSurface::with_facts`] can be handed a holder another surface — or a
    /// process-wide owner — already fills.
    facts: AnnotationFacts,
}

/// The per-request memo of parsed declaration modules, shareable between
/// surfaces built over the same graph.
///
/// A surface is cheap to construct; the memo is what makes a *second* reader of
/// one declaration inside one request free. A caller that builds more than one
/// surface over one graph (the inference adapter builds one per call, and a
/// call may read several modules) hands the same cache to each, so a
/// declaration is still read once per request — [`SdkSurface::with_cache`].
/// Root type/member queries also share their completed result; recursive
/// alias walks retain their own cycle/depth state and are never memoized.
#[derive(Clone, Default)]
pub struct ModuleCache {
    modules: Rc<RefCell<HashMap<PathBuf, Option<Rc<ModuleText>>>>>,
    /// Only root type queries are reusable: recursive alias/heritage walks
    /// carry a path and budget whose failures must never enter this memo.
    types: Rc<RefCell<RootTypeCache>>,
}

/// Request-local limits; exhaustion changes work only, never the answer.
const MAX_CACHED_ROOT_TYPES: usize = 128;
const MAX_CACHED_TYPE_MEMBERS: usize = 8192;
/// Bound declaration-identity bookkeeping separately from retained members.
const MAX_SHARED_ROOT_DECLARATIONS: usize = 64;

/// A named root with no caller-supplied arguments depends on its resolved
/// declaration group, not on which file asked for it. Other roots retain the
/// caller's context (notably generic arguments and operator constituents).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum RootTypeScope {
    Context(PathBuf),
    Declarations(Vec<(PathBuf, Vec<usize>)>),
}

#[derive(Default)]
struct RootTypeCache {
    entries: HashMap<RootTypeScope, HashMap<SurfaceType, Option<Rc<MemberSurface>>>>,
    roots: usize,
    members: usize,
    order: VecDeque<(RootTypeScope, SurfaceType)>,
}

impl RootTypeCache {
    /// Retain the current working set instead of pinning the first files of
    /// a project scan. FIFO eviction bounds bookkeeping as well as retention;
    /// an oversized single result still computes without entering the memo.
    fn insert(
        &mut self,
        module: RootTypeScope,
        ty: SurfaceType,
        surface: Option<Rc<MemberSurface>>,
    ) {
        let members = surface.as_ref().map_or(0, |surface| surface.members.len());
        if members > MAX_CACHED_TYPE_MEMBERS {
            return;
        }
        while self.roots >= MAX_CACHED_ROOT_TYPES
            || members > MAX_CACHED_TYPE_MEMBERS.saturating_sub(self.members)
        {
            let Some((module, ty)) = self.order.pop_front() else {
                return;
            };
            if let Some(entries) = self.entries.get_mut(&module) {
                if let Some(surface) = entries.remove(&ty) {
                    self.roots -= 1;
                    self.members -= surface.as_ref().map_or(0, |surface| surface.members.len());
                }
                if entries.is_empty() {
                    self.entries.remove(&module);
                }
            }
        }
        self.order.push_back((module.clone(), ty.clone()));
        self.entries.entry(module).or_default().insert(ty, surface);
        self.roots += 1;
        self.members += members;
    }
}
