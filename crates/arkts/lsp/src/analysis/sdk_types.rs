//! The SDK **type environment**: the one adapter that reads the structured
//! public type surface ([`sdk_surface`](crate::analysis::sdk_surface)) into the
//! checker's interned type core ([`super::ty`]) and answers the inference
//! seam's queries with a [`NominalType`].
//!
//! [`SdkSurface`] owns a declaration's *public surface*; this module owns the
//! *type representation* that surface feeds (`TyData`/`TyId` through one
//! [`TyInterner`]). Inference never parses declaration text: it asks a
//! [`NominalEnv`] what a named type looks like and gets back interned members,
//! bases and type parameters — the same shape a project declaration produces,
//! so project and SDK declarations share one inference path.
//!
//! # What it resolves, and through what
//!
//! [`SdkTypeEnv::new`] receives the query's snapshot, its module graph and the
//! module the query runs in. A written path resolves the way the surface
//! resolves every other name: the module's own declaration, then an import
//! binding, then the ambient surface ([`SdkSurface::resolve_group_in`]). The
//! ambient form is a **group** ([`ModuleGraph::resolve_ambient_group`]), so
//! declaration merging (two interfaces, a namespace plus a function) is visible
//! instead of only the first declaration site. A qualified path (`ns.Type`)
//! walks the leading segment's members.
//!
//! # The path a reference carries
//!
//! The path this adapter hands out is always one the query module resolves:
//! every [`TyData::Reference`] it interns for a declaration read from another
//! file is spelled the way *this* module names that declaration, because that
//! spelling is what resolved to it.
//!
//! A declaration that denotes **itself** as a value (a class, struct, enum,
//! interface or namespace) is therefore carried by the written name
//! ([`SdkTypeEnv::build_value`]), and a member of a whole-module binding by
//! `<binding>.<exported>` ([`SdkTypeEnv::build_shape`]). The declaration's own
//! name would be the wrong spelling whenever this module renamed the binding —
//! `import { LibBox as Renamed }` binds `Renamed` — and a consumer resolving
//! the declaration's name there would find nothing. Both spellings
//! come from the resolution the query already performed, so two same-named
//! classes renamed apart keep two distinct, resolvable references.
//!
//! # The alias table
//!
//! A **`type` alias** is the one named declaration whose name is not what it
//! denotes: `type ResourceColor = Color | number | string | Resource`. Interning
//! the name as an opaque [`TyData::Reference`] would leave relations that must
//! decide something about it (`text.fontColor(0)`, ) with no
//! structure, so [`SdkTypeEnv::intern`] reads the alias's **right-hand side**
//! through the surface ([`SdkTypeEnv::alias`], one memoized lookup per written
//! path) and interns that. The alias's name resolves **inside the module whose
//! declaration text wrote it** — the text is the SDK's, so its names mean what
//! that file means: the file's own declaration, then its import
//! bindings, then the ambient surface. A page-level
//! `type ResourceColor = boolean` is invisible to `text.d.ts`, exactly as it is
//! to the TypeScript compiler, while the page's own references keep resolving
//! it.
//!
//! Expansion is **bounded and fail-closed**:
//!
//! * a cyclic chain (`type A = B; type B = A`, `type A = A`) stops at the alias
//!   it would revisit and keeps that reference, which the relation answers
//!   `unknown` for — the same answer the un-expanded name had;
//! * a chain longer than [`MAX_ALIAS_DEPTH`] stops the same way;
//! * an alias whose right-hand side cannot be read — a generic alias (no
//!   per-reference substitution here), an expression the surface keeps verbatim
//!   (`keyof T`, a conditional, a mapped type), a missing declaration — is not
//!   expanded and keeps its honest `unknown`;
//! * only the alias's *type* is expanded: the declaration's member set
//!   ([`NominalType`]) is still its own, so expansion cannot invent a member.
//!
//! Naming a nested type of a declaration read from another file is unchanged: a
//! member whose declared type names a *third* declaration (`class A { b: B }`)
//! keeps that declaration's own name.
//!
//! # Bounds and degradation
//!
//! The surface bounds heritage depth and member count and reports why it could
//! not finish; this adapter maps each reason onto the ty-core [`Degradation`],
//! records [`Degradation::TypeParameter`] for a member type whose parameter the
//! instantiation does not bind, and [`Degradation::UnresolvedType`] for a type
//! the reader could not model (`SurfaceType::Opaque`/`Missing`).
//! `NominalType::complete` is exactly `degraded.is_empty()`, and a proposal is
//! **never fabricated**: an unknown name answers `None`, an unmodelled leaf
//! answers `unknown` plus a reason.
//!
//! No new bound is introduced: reading one declaration cannot recurse (member
//! types intern named leaves as [`TyData::Reference`] and stop), the structured
//! reader is depth-capped (`MAX_TYPE_DEPTH`), and the member list is capped
//! (`MAX_SURFACE_MEMBERS`).
//!
//! # Memoization
//!
//! The environment is per query, keyed by the written path plus the
//! instantiation's argument [`TyId`]s (meaningful only for the one
//! [`TyInterner`] the query built), so it is never shared across interners and
//! never outlives the request. Parsed declaration modules are memoized per
//! request on one [`ModuleCache`], shared by every surface the environment
//! builds.
//!
//! Nothing is read at construction: the environment holds the query module's
//! path and its lowered import bindings and asks the graph only when a name is
//! looked up. A query over names its own file declares costs no declaration
//! read, and an import binding whose specifier resolves to no published file
//! answers `None` without reading anything.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::item_tree::{ImportBinding, ItemTree};
use super::module_graph::{LoadedModule, ModuleEdge, ModuleGraph};
use super::sdk_surface::{
    Degradation as SurfaceDegradation, MAX_ALIAS_DEPTH, MAX_SURFACE_MEMBERS, MAX_TYPE_DEPTH,
    ModuleCache, SdkSurface, SurfaceDecl, SurfaceMember, SurfaceMemberShape, SurfaceSignature,
    SurfaceType, mentions_unbound,
};
use super::snapshot::AnalysisSnapshot;
use super::ty::{
    DeclOrigin, DeclaredSignature, Degradation, FnParam, NominalDeclaration, NominalEnv,
    NominalMember, NominalSignature, NominalType, ObjectProp, TupleField, TyData, TyId, TyInterner,
    TypeReference, Verdict, is_assignable, is_assignable_to_optional_property,
};
use crate::syntax::ast::ItemKind;
use crate::text::TextRange;

/// The shape memo's key: the written type path plus the instantiation's
/// argument [`TyId`]s.
type ShapeKey = (String, Vec<TyId>);

/// One expandable `type` alias: the type expression it aliases, and the
/// declaration site it came from (the identity a cycle is detected by).
#[derive(Clone)]
struct AliasExpansion {
    /// The alias's own right-hand side, read by the surface
    /// ([`SdkSurface::value_type`]). Its type parameters, if it declares any,
    /// are unbound [`SurfaceType::Parameter`] leaves — which is exactly why a
    /// generic alias is not expandable here (see [`SdkTypeEnv::build_alias`]).
    ty: SurfaceType,
    /// The declaration site, as `(declaring module, name token)`: the
    /// [`SurfaceDecl`]'s own identity, the same pair the surface's heritage
    /// walk uses to detect a cycle.
    site: (PathBuf, TextRange),
    /// The module whose declaration text this right-hand side came from: the
    /// scope its own names resolve in, and the scope *its* expansion
    /// continues in — a cross-file chain keeps stepping through the file that
    /// wrote each hop.
    module: Arc<LoadedModule>,
}

/// The alias declarations the current expansion is **inside**, outermost first.
///
/// A name pushed here is on the expansion path, so meeting it again is a cycle
/// (`type A = B; type B = A`, `type A = A`, and an alias that recurses through
/// its own right-hand side such as `type Node = { next: Node }`). The path is
/// popped when its expansion returns, so two *sibling* uses of one alias both
/// expand — a visited set that never popped would refuse the second, turning a
/// plain DAG into a needless `unknown`.
struct AliasWalk {
    open: Vec<(PathBuf, TextRange)>,
    /// The module whose declaration text the expression now being interned
    /// came from. Every name interned under it resolves in *that* file's
    /// scope, not in the query page's — the page's own text is
    /// interned with the page as its scope, so the rule is one rule.
    scope: Arc<LoadedModule>,
}

impl AliasWalk {
    /// Start a walk over `scope`'s declaration text.
    fn new(scope: Arc<LoadedModule>) -> AliasWalk {
        AliasWalk {
            open: Vec::new(),
            scope,
        }
    }

    /// Whether `site` is already being expanded above this call.
    fn is_open(&self, site: &(PathBuf, TextRange)) -> bool {
        self.open.contains(site)
    }
}

/// The declaration a member's signatures were read from, carried as one so the
/// three facts it contributes stay together: the **rendered** signature the
/// instantiation substituted into (presentation), the declaration's own
/// type-parameter names (text fidelity), and the module whose declaration text
/// the signature's type names belong to.
#[derive(Clone, Copy)]
struct SignatureDeclaration<'a> {
    rendered: Option<&'a SurfaceSignature>,
    parameter_names: &'a HashSet<String>,
    module: &'a Arc<LoadedModule>,
}

/// The **value** half of the nominal seam: what a *value name* (a function, a
/// const, a class used as a value, an imported binding) is, as opposed to what
/// a *type name* looks like ([`NominalEnv`]).
///
/// The two halves are separate traits because [`NominalEnv`] is the frozen
/// ty-core contract — it answers `nominal(&TypeReference)` and nothing else —
/// while a value has no `TypeReference` to hand it: the written name is a
/// binding, not a type expression. Inference consults this one only for a name
/// its own DefMap cannot see (an import or an ambient global name), and keeps
/// its historical `unknown` when the environment answers `None`.
pub trait NominalValueEnv {
    /// The type of the value `path` is bound to in this environment, or `None`
    /// when the environment knows no such value.
    fn value(&self, types: &TyInterner, path: &str) -> Option<TyId>;
}

/// The SDK/project type environment for one query: the surface resolver, the
/// module the query runs in, and the per-query memos.
///
/// # Nothing is read until a name is asked for
///
/// The environment **owns** its module graph and reads nothing at construction:
/// it holds the query module's path and its already-lowered import bindings
/// ([`ImportBinding`], handed in by the caller that lowered the file anyway),
/// and it asks the graph for the module only when a name actually needs the
/// declaration text. A query that never names an imported or ambient value — an
/// expression over its own file's declarations — therefore reads no declaration
/// module at all, exactly as it did before the environment existed.
pub struct SdkTypeEnv<'a> {
    snapshot: &'a AnalysisSnapshot,
    graph: ModuleGraph<'a>,
    /// The query module's path: what the surface resolves names in.
    path: PathBuf,
    /// The query module's lowered import bindings, so an import binding's
    /// specifier can be checked for resolvability before any module is read.
    imports: Vec<ImportBinding>,
    /// The per-request memo of parsed declaration modules, shared by every
    /// surface this environment builds.
    cache: ModuleCache,
    /// `(written path, instantiation arguments) → the resolved shape`.
    shapes: RefCell<HashMap<ShapeKey, Option<NominalType>>>,
    /// `value name → its interned type`.
    values: RefCell<HashMap<String, Option<TyId>>>,
    /// `(declaring module, written alias name) → the type it aliases`,
    /// memoized per query so a member list naming one alias many times resolves
    /// it once. The module is part of the key because two SDK files may each
    /// declare a name of their own: the same spelling in two files
    /// is two different aliases. `None` is a decided answer too: the name is not
    /// an expandable alias, and it keeps its reference.
    aliases: RefCell<HashMap<(PathBuf, String), Option<AliasExpansion>>>,
}

impl<'a> SdkTypeEnv<'a> {
    /// Build the environment over one module of one snapshot.
    pub fn new(
        snapshot: &'a AnalysisSnapshot,
        path: PathBuf,
        imports: Vec<ImportBinding>,
    ) -> SdkTypeEnv<'a> {
        SdkTypeEnv {
            snapshot,
            graph: ModuleGraph::new(snapshot),
            path,
            imports,
            cache: ModuleCache::default(),
            shapes: RefCell::new(HashMap::new()),
            values: RefCell::new(HashMap::new()),
            aliases: RefCell::new(HashMap::new()),
        }
    }

    /// [`new`](Self::new) for a file id the snapshot knows a path for.
    pub fn for_file(
        snapshot: &'a AnalysisSnapshot,
        file: crate::base_db::FileId,
        imports: Vec<ImportBinding>,
    ) -> Option<SdkTypeEnv<'a>> {
        Some(SdkTypeEnv::new(snapshot, snapshot.path(file)?, imports))
    }

    /// The shared type-core relation between two structured surface types,
    /// each interned in the module whose declaration text spells its names.
    ///
    /// `None` means at least one expression was not fully modelled. The caller
    /// must keep its consumer unresolved instead of treating degradation as an
    /// assignability answer.
    pub(super) fn surface_type_relation(
        snapshot: &'a AnalysisSnapshot,
        source_module: &Arc<LoadedModule>,
        source: &SurfaceType,
        target_module: &Arc<LoadedModule>,
        target: &SurfaceType,
        target_optional: bool,
    ) -> Option<Verdict> {
        let source_is_any = matches!(
            source,
            SurfaceType::Name { path, args }
                if args.is_empty() && path.len() == 1 && path[0] == "any"
        );
        let target_is_never = matches!(
            target,
            SurfaceType::Name { path, args }
                if args.is_empty() && path.len() == 1 && path[0] == "never"
        );
        if source_is_any && !target_is_never {
            return Some(Verdict::Assignable);
        }
        let source_env = SdkTypeEnv::new(
            snapshot,
            source_module.path.clone(),
            source_module.tree.imports.clone(),
        );
        let target_env = SdkTypeEnv::new(
            snapshot,
            target_module.path.clone(),
            target_module.tree.imports.clone(),
        );
        let source = structural_surface(&source_env, source_module, source, &mut Vec::new(), 0);
        let target = structural_surface(&target_env, target_module, target, &mut Vec::new(), 0);
        let types = TyInterner::new();
        let bindings = HashMap::new();
        let mut source_degraded = Vec::new();
        let mut target_degraded = Vec::new();
        let source = source_env.intern_root(
            &types,
            &source,
            &bindings,
            &mut source_degraded,
            source_module,
        );
        let target = target_env.intern_root(
            &types,
            &target,
            &bindings,
            &mut target_degraded,
            target_module,
        );
        if !source_degraded.is_empty() || !target_degraded.is_empty() {
            return None;
        }
        Some(if target_optional {
            is_assignable_to_optional_property(&types, source, target)
        } else {
            is_assignable(&types, source, target)
        })
    }

    /// A surface over this environment's graph, sharing the declaration-module
    /// memo, so a module read for one member lookup is not read again for the
    /// next.
    fn surface(&self) -> SdkSurface<'a, '_> {
        SdkSurface::with_cache(self.snapshot, &self.graph, self.cache.clone())
    }

    /// The **declaration surfaces** this environment read, in path order, as
    /// `(module path, surface digest)`.
    ///
    /// This is the dependency set of one inference that ran through this
    /// environment: every module whose `ItemTree` a nominal or value lookup
    /// loaded. The query module itself is excluded — its own text is part of
    /// the memo key, so recording it here would only duplicate the check.
    ///
    /// An inference that read no module answers an empty list, which is the
    /// common case for a caret on the file's own declarations.
    pub fn read_surfaces(&self) -> Vec<(PathBuf, u64)> {
        self.graph
            .read_surfaces()
            .into_iter()
            .filter(|(path, _)| *path != self.path)
            .collect()
    }

    /// The **current** declaration-surface digest of `path`, or `None` when the
    /// snapshot publishes no text for it.
    pub fn surface_digest(&self, path: &Path) -> Option<u64> {
        self.graph.surface_digest(path)
    }

    /// Every module edge this environment could have followed, with each
    /// edge's resolved target — `None` when any of them cannot be resolved to a
    /// readable module, or when the queried module itself is unreadable (see
    /// [`ModuleGraph::resolved_module_edges`]).
    ///
    /// `tree` is the query module's own `ItemTree`, which the caller already
    /// holds: an inference can follow its edges even when no module was loaded
    /// (the target did not exist), and that is exactly the case a read set
    /// cannot express.
    pub fn module_edges(&self, tree: &ItemTree) -> Option<Vec<ModuleEdge>> {
        let mut edges = self.graph.resolved_module_edges(&self.path, tree)?;
        edges.extend(self.graph.resolved_edges_of_loaded()?);
        edges.sort_by(|a, b| {
            a.from
                .cmp(&b.from)
                .then_with(|| a.specifier.cmp(&b.specifier))
                .then_with(|| a.target.cmp(&b.target))
        });
        edges.dedup();
        Some(edges)
    }

    /// The entry file `edge`'s specifier resolves to now, when it is readable:
    /// the lookup half of the edge identity proof.
    pub fn module_edge_target(&self, edge: &ModuleEdge) -> Option<PathBuf> {
        self.graph.module_edge_target(edge)
    }

    /// The query module, loaded on demand. `None` when the snapshot publishes
    /// no text for it.
    fn module(&self) -> Option<Arc<LoadedModule>> {
        self.graph.load(&self.path)
    }

    /// The import binding `name`'s head segment introduces in the query module.
    fn import_binding(&self, name: &str) -> Option<&ImportBinding> {
        let head = name.split('.').next().unwrap_or(name);
        self.imports.iter().find(|binding| binding.binding == head)
    }

    /// The declarations `path` names in this environment's module, in
    /// resolution order: one for the module's own declaration or import
    /// binding, every published ambient site for an ambient name (declaration
    /// merging), and their members for a qualified path.
    fn resolve(&self, path: &str) -> Vec<SurfaceDecl> {
        let mut segments = path.split('.');
        let Some(head) = segments.next() else {
            return Vec::new();
        };
        let surface = self.surface();
        let module = self.module();
        let mut decls = match &module {
            Some(module) => surface.resolve_group_in(module, head),
            None => surface.ambient_group(head),
        };
        for segment in segments {
            let mut next = Vec::new();
            for decl in &decls {
                if let Some(member) = surface.member_of(decl, segment) {
                    next.push(member.declaration);
                }
            }
            decls = next;
            if decls.is_empty() {
                break;
            }
        }
        decls
    }

    /// The alias `path` names **in `scope`'s declaration text**, when it names
    /// exactly one readable, **non-generic** `type` alias. Memoized per query
    /// and per declaring module: a member list that names the same alias twenty
    /// times resolves it once, while the same spelling in two SDK files stays
    /// two aliases.
    fn alias(&self, scope: &Arc<LoadedModule>, path: &str) -> Option<AliasExpansion> {
        let key = (scope.path.clone(), path.to_string());
        if let Some(cached) = self.aliases.borrow().get(&key) {
            return cached.clone();
        }
        let built = self.build_alias(scope, path);
        self.aliases.borrow_mut().insert(key, built.clone());
        built
    }

    /// [`alias`](Self::alias) for a name not yet memoized: resolve it **the way
    /// `scope` itself would** — that file's own declaration, one of *its* import
    /// bindings, then the ambient surface ([`SdkSurface::resolve_name_in`]) —
    /// then read the aliased expression the surface answers for that
    /// declaration.
    ///
    /// The scope is the file that **wrote** the name, never the query page: an
    /// alias name written in `text.d.ts` means what `text.d.ts` means by it, so
    /// a page-level `type ResourceColor = boolean` cannot replace the SDK's
    /// declaration. A page declaration read through this adapter
    /// passes the page as its scope, so the same rule leaves the page's own
    /// references untouched.
    ///
    /// A single declaration, not a group: two `type` aliases never merge (the
    /// language rejects the duplicate), and the *local* declaration of an
    /// ambient file must win over the same name in another ambient file — the
    /// group would otherwise hide it ([`ModuleGraph::resolve_ambient_group`]).
    ///
    /// The answer is `None` — the name keeps its reference, which every relation
    /// treats as `unknown` — for each shape this adapter must not invent:
    ///
    /// * a name that resolves to no declaration at all, or to anything other
    ///   than a `type` alias (a class, an interface);
    /// * a **generic** alias (`type Box<T> = T | undefined`): its right-hand
    ///   side spells `T`, and substituting a reference's arguments into it is a
    ///   per-instantiation read this environment does not have (the surface
    ///   answers one declaration, not one instantiation). Expanding it with `T`
    ///   left unbound would hand the relation a parameter leaf where a concrete
    ///   type belongs, so the alias stays an opaque reference instead;
    /// * a right-hand side the surface reader keeps verbatim
    ///   ([`SurfaceType::Opaque`]: `keyof T`, a conditional or mapped type) or
    ///   did not record ([`SurfaceType::Missing`]).
    fn build_alias(&self, scope: &Arc<LoadedModule>, path: &str) -> Option<AliasExpansion> {
        let surface = self.surface();
        let decl = surface.resolve_name_in(scope, path)?;
        if decl.kind != ItemKind::TypeAlias {
            return None;
        }
        if !surface.decl_type_parameters(&decl).is_empty() {
            return None;
        }
        let (ty, module) = surface.scoped_alias_type(&decl);
        if matches!(ty, SurfaceType::Missing | SurfaceType::Opaque(_)) {
            return None;
        }
        Some(AliasExpansion {
            ty,
            site: (decl.module.path.clone(), decl.name_range),
            module,
        })
    }

    /// The resolved shape of `reference`: the members of every merged site
    /// with `reference.args` substituted for the declaration's type parameters,
    /// plus its bases and its declared type-parameter names.
    ///
    /// The substitution reaches the members through **two** reads of the same
    /// declaration, because the two layers speak different types: `bindings` is
    /// the interned spelling this adapter builds every member *type* from, and
    /// `surface_bindings` is the same instantiation in the surface's own
    /// structured types, which is what the surface can render a member's
    /// declaration *text* with. The structured read keeps the exact
    /// pre- path — a member's [`TyId`]s are interned from the declaration as
    /// written, with the reference's interned arguments applied in this layer —
    /// and the surface-typed read is presentation only, paired with it by member
    /// and signature position. Doing both in one read is not available: the
    /// surface substitutes *into* a member's types, so re-interning its
    /// substituted result would apply the arguments twice (`Wrap<Array<U>>`
    /// would read `Array<Array<U>>`). A reference with no argument reads the
    /// declaration once, exactly as before.
    fn build_shape(&self, types: &TyInterner, reference: &TypeReference) -> Option<NominalType> {
        let decls = self.resolve(&reference.path);
        if decls.is_empty() {
            return None;
        }
        let surface = self.surface();
        let mut degraded: Vec<Degradation> = Vec::new();
        let parameters = decls
            .iter()
            .map(|decl| surface.decl_type_parameters(decl))
            .find(|parameters| !parameters.is_empty())
            .unwrap_or_default();
        let mut bindings: HashMap<Box<str>, TyId> = HashMap::new();
        let mut surface_bindings: HashMap<String, SurfaceType> = HashMap::new();
        for (index, parameter) in parameters.iter().enumerate() {
            let Some(argument) = reference.args.get(index) else {
                continue;
            };
            bindings.insert(parameter.clone(), *argument);
            // The same argument as the **surface** spells it. Only a
            // surface-typed binding can substitute a type parameter inside a
            // rendered declaration text, so this is what makes a directly
            // referenced generic instantiation (`Box<number>`) present
            // `m(x: number)` instead of the declaration's `m(x: T)` (issue
            // An argument this adapter cannot spell is left out, exactly
            // like a missing one: the text then degrades the way
            // [`Self::declared_signature`] decides.
            if let Some(argument) = surface_type_of(types, *argument, 0) {
                surface_bindings.insert(parameter.to_string(), argument);
            }
        }
        // The declaration's own type-parameter names, as the identifier set
        // [`mentions_unbound`] consumes: a rendered declaration text that spells
        // one of them was not substituted — either because this reference
        // supplies no argument for it, or because the type expression it sits in
        // is one the surface reader keeps verbatim
        // ([`SurfaceType::Opaque`]: `keyof T`, a conditional type, an indexed
        // access) — so it is not a faithful surface for this reference (see
        // [`Self::declared_signature`]). A member the surface *did* substitute
        // spells its argument instead and keeps its text.
        let parameter_names: HashSet<String> =
            parameters.iter().map(|name| name.to_string()).collect();

        // The binding whose **members** this shape is about, when the reference
        // names a whole imported module (`import * as ns`): a member is named
        // `ns.<exported>` in this module, so that is the path its own type
        // reference carries. `None` for every other reference, whose members are
        // reached through a declaration this module may resolve by name.
        let module_binding = decls
            .iter()
            .any(|decl| decl.module_surface)
            .then(|| reference.path.to_string());

        let mut members: Vec<NominalMember> = Vec::new();
        let mut bases: Vec<TypeReference> = Vec::new();
        for decl in &decls {
            for base in surface.bases_of(decl) {
                match self.base_reference(types, &base, &bindings, &mut degraded, &decl.module) {
                    Some(base) => {
                        if !bases.contains(&base) {
                            bases.push(base);
                        }
                    }
                    None => push_degradation(&mut degraded, Degradation::UnresolvedBase),
                }
            }
            let members_surface = surface.members_of(decl);
            // The same members with this instantiation's arguments substituted
            // into their declared text. `bindings` never changes which members
            // or signatures a declaration has, only what they render as, so the
            // two reads are positionally parallel.
            let instantiated = (!surface_bindings.is_empty())
                .then(|| surface.members_of_with(decl, &surface_bindings));
            if members_surface.members.len() >= MAX_SURFACE_MEMBERS {
                push_degradation(&mut degraded, Degradation::MemberBound);
            }
            for reason in members_surface.degraded {
                if let Some(reason) = degradation(reason) {
                    push_degradation(&mut degraded, reason);
                }
            }
            for (index, member) in members_surface.members.into_iter().enumerate() {
                if members
                    .iter()
                    .any(|existing| existing.name.as_ref() == member.name.as_str())
                {
                    continue;
                }
                let ty = self.member_ty(
                    types,
                    &member,
                    &bindings,
                    &mut degraded,
                    module_binding.as_deref(),
                );
                let callable = !member.signatures.is_empty()
                    || types.with_data(ty, |data| matches!(data, TyData::Function(_)));
                // The caller-visible overload group: every **bodyless**
                // declaration of the member, in source order. An implementation
                // (a declaration with a brace body) is never a candidate, the
                // same rule the module-level `function` group applies
                let overloads = member
                    .signatures
                    .iter()
                    .enumerate()
                    .filter(|(_, signature)| !signature.has_body)
                    .map(|(position, signature)| {
                        let declared = instantiated
                            .as_ref()
                            .and_then(|surface| surface.members.get(index))
                            .and_then(|member| member.signatures.get(position));
                        self.intern_nominal_signature(
                            types,
                            signature,
                            SignatureDeclaration {
                                rendered: declared,
                                parameter_names: &parameter_names,
                                module: &member.declaration.module,
                            },
                            &bindings,
                            &mut degraded,
                        )
                    })
                    .collect();
                members.push(NominalMember {
                    name: member.name.into_boxed_str(),
                    ty,
                    optional: member.optional,
                    callable,
                    inherited: member.inherited,
                    // The declaration site's own file decides whether this
                    // member is a project declaration or the SDK's (issue
                    // Read here, where the surface has already resolved
                    // the declaring module, so no consumer re-derives it from
                    // the querying document.
                    //
                    // The predicate is **ownership**, not ambientness:
                    // `is_ambient_declaration` describes the three ambient/
                    // global areas only and answers `false` for the `api/**`
                    // module tree (`@ohos.*`/`@hms.*`) and the kit barrels,
                    // which are the SDK's declarations reached through an
                    // import. Asking it here read an SDK module class as a
                    // project declaration and bypassed the surface path.
                    origin: if self
                        .snapshot
                        .sdk
                        .owns_declaration_file(&member.declaration.module.path)
                    {
                        DeclOrigin::Sdk
                    } else {
                        DeclOrigin::Project
                    },
                    overloads,
                });
            }
        }

        let complete = degraded.is_empty();
        Some(NominalType {
            members,
            bases,
            type_parameters: parameters,
            complete,
            degraded,
        })
    }

    /// `base` as a written type reference, with `bindings` applied to its
    /// generic arguments. `None` for a base the tree does not name (an
    /// intersection or a literal, which no `extends` clause may mean).
    ///
    /// `scope` is the module whose declaration wrote the base, so the base's
    /// arguments resolve in that file's scope.
    fn base_reference(
        &self,
        types: &TyInterner,
        base: &SurfaceType,
        bindings: &HashMap<Box<str>, TyId>,
        degraded: &mut Vec<Degradation>,
        scope: &Arc<LoadedModule>,
    ) -> Option<TypeReference> {
        let SurfaceType::Name { path, args } = base else {
            return None;
        };
        if path.is_empty() {
            return None;
        }
        let mut walk = AliasWalk::new(scope.clone());
        let args = args
            .iter()
            .map(|argument| self.intern(types, argument, bindings, degraded, &mut walk))
            .collect();
        Some(TypeReference {
            path: path.join(".").into(),
            args,
        })
    }

    /// The interned type of one `member` of the declaration a shape is being
    /// built for, with `binding` naming that declaration when it is a whole
    /// imported module (`import * as ns`).
    ///
    /// A module binding's member is reached as `ns.<exported>` in this module, so
    /// a member that denotes **itself** — a class, struct, enum, interface or
    /// namespace, the shapes [`SdkSurface::value_type`] answers with the
    /// declaration's own name — carries that page path rather than the
    /// declaration's bare name, which this module does not bind (:
    /// `new ns.LibBox(` lost the class's constructor group entirely, and the
    /// signature help with it). The exported name is the member's, not the
    /// declaration's: a module publishing `export { LibBox as Shelf }` is reached
    /// as `ns.Shelf`, which is the row this module resolves. Every other member
    /// type is interned exactly as before: an annotation or a signature names its
    /// types the way the declaring module writes them, which this adapter cannot
    /// re-spell.
    fn member_ty(
        &self,
        types: &TyInterner,
        member: &SurfaceMember,
        bindings: &HashMap<Box<str>, TyId>,
        degraded: &mut Vec<Degradation>,
        binding: Option<&str>,
    ) -> TyId {
        if let Some(binding) = binding
            && denotes_itself(&member.declaration, &member.ty).is_some()
        {
            return types.reference(&format!("{binding}.{}", member.name), Vec::new());
        }
        self.intern_root(
            types,
            &member.ty,
            bindings,
            degraded,
            &member.declaration.module,
        )
    }

    /// [`intern`](Self::intern) for one whole type expression: the alias walk
    /// starts empty here, so a chain that recurses through its own right-hand
    /// side is bounded by the expression it was entered from, not by whatever
    /// the caller happened to intern before.
    ///
    /// `scope` is the module whose declaration text `ty` was read from: every
    /// bare name in it resolves there.
    fn intern_root(
        &self,
        types: &TyInterner,
        ty: &SurfaceType,
        bindings: &HashMap<Box<str>, TyId>,
        degraded: &mut Vec<Degradation>,
        scope: &Arc<LoadedModule>,
    ) -> TyId {
        let mut walk = AliasWalk::new(scope.clone());
        self.intern(types, ty, bindings, degraded, &mut walk)
    }

    /// Intern one structured type, substituting `bindings`, expanding the
    /// aliases it names ([`Self::alias`]) and recording every reason the result
    /// is not known in full.
    ///
    /// `walk` is the alias path this expression is being interned inside: a name
    /// already on it is a cycle and keeps its reference, and a path at
    /// [`MAX_ALIAS_DEPTH`] stops expanding for the same fail-closed reason.
    fn intern(
        &self,
        types: &TyInterner,
        ty: &SurfaceType,
        bindings: &HashMap<Box<str>, TyId>,
        degraded: &mut Vec<Degradation>,
        walk: &mut AliasWalk,
    ) -> TyId {
        match ty {
            SurfaceType::Missing | SurfaceType::Opaque(_) => {
                push_degradation(degraded, Degradation::UnresolvedType);
                types.unknown()
            }
            SurfaceType::Parameter(name) => match bindings.get(name.as_str()) {
                Some(bound) => *bound,
                None => {
                    push_degradation(degraded, Degradation::TypeParameter);
                    types.type_parameter(name, None)
                }
            },
            SurfaceType::Name { path, args } => {
                if path.len() == 1 {
                    if let Some(bound) = bindings.get(path[0].as_str()) {
                        return *bound;
                    }
                    if args.is_empty()
                        && let Some(primitive) = primitive_ty(types, &path[0])
                    {
                        return primitive;
                    }
                }
                let written = path.join(".");
                // A bare `type` alias denotes the type it aliases, so the
                // relation is asked about that type and not about a name it has
                // no declaration for. The written name is
                // resolved in the scope of the text that wrote it
                // (`walk.scope`), so a cross-file alias (`ResourceColor`
                // declared in `units.d.ts`, written in `text.d.ts`) expands,
                // and a page-level declaration of the same name cannot replace
                // it.
                //
                // An alias already on the walk is a cycle, and one at the depth
                // bound exhausts the chain: both keep the reference, so the
                // answer stays the `unknown` fail-closed reading instead of a
                // fabricated expansion.
                if args.is_empty()
                    && let Some(expansion) = self.alias(&walk.scope, &written)
                    && !walk.is_open(&expansion.site)
                    && walk.open.len() < MAX_ALIAS_DEPTH
                {
                    walk.open.push(expansion.site);
                    // The right-hand side is that declaration's text, so it is
                    // interned in that declaration's scope — the hop that keeps
                    // a cross-file chain stepping through the file that wrote
                    // each name.
                    let parent = std::mem::replace(&mut walk.scope, expansion.module);
                    let expanded = self.intern(types, &expansion.ty, bindings, degraded, walk);
                    walk.scope = parent;
                    walk.open.pop();
                    return expanded;
                }
                let args = args
                    .iter()
                    .map(|argument| self.intern(types, argument, bindings, degraded, walk))
                    .collect();
                types.reference(&written, args)
            }
            SurfaceType::Array(element) => {
                let element = self.intern(types, element, bindings, degraded, walk);
                types.array(element)
            }
            SurfaceType::Tuple(elements) => {
                let fields = elements
                    .iter()
                    .map(|element| TupleField {
                        ty: self.intern(types, element, bindings, degraded, walk),
                        optional: false,
                    })
                    .collect();
                types.tuple(fields)
            }
            SurfaceType::Union(members) => {
                let members = members
                    .iter()
                    .map(|member| self.intern(types, member, bindings, degraded, walk))
                    .collect();
                types.union(members)
            }
            SurfaceType::Intersection(members) => {
                let members = members
                    .iter()
                    .map(|member| self.intern(types, member, bindings, degraded, walk))
                    .collect();
                types.intersection(members)
            }
            SurfaceType::Function { parameters, ret } => {
                let params = parameters
                    .iter()
                    .map(|parameter| FnParam {
                        ty: self.intern(types, parameter, bindings, degraded, walk),
                        optional: false,
                        rest: false,
                    })
                    .collect();
                let ret = self.intern(types, ret, bindings, degraded, walk);
                types.function(params, ret)
            }
            SurfaceType::Literal(text) => literal_ty(types, text),
            SurfaceType::Object(members) => {
                let props = members
                    .iter()
                    .map(|member| ObjectProp {
                        name: member.name.clone().into_boxed_str(),
                        ty: self.intern(types, &member.ty, bindings, degraded, walk),
                        optional: member.optional,
                    })
                    .collect();
                types.type_literal(props)
            }
        }
    }

    /// The declared type of one signature: its parameters and return type, read
    /// through the same interner. A function's own type parameters are not
    /// bound at the declaration, so a type parameter in its signature is
    /// recorded as [`Degradation::TypeParameter`].
    fn intern_signature(
        &self,
        types: &TyInterner,
        signature: &SurfaceSignature,
        degraded: &mut Vec<Degradation>,
        scope: &Arc<LoadedModule>,
    ) -> TyId {
        let bindings = HashMap::new();
        let mut walk = AliasWalk::new(scope.clone());
        let params = signature
            .parameters
            .iter()
            .map(|parameter| FnParam {
                ty: self.intern(types, &parameter.ty, &bindings, degraded, &mut walk),
                optional: parameter.optional,
                rest: parameter.rest,
            })
            .collect();
        let ret = self.intern(types, &signature.ret, &bindings, degraded, &mut walk);
        types.function(params, ret)
    }

    /// One declared overload signature as the ty-core
    /// [`NominalSignature`] the shared selection consumes: the
    /// parameters, the return type, the callable's own declared type-parameter
    /// names, and — when it is faithful — the declaration's own text (issue
    ///
    /// `bindings` substitutes the **class's** type parameters into `signature`,
    /// the declaration read as written (a member of `Box<number>` reads
    /// `number`); the callable's own type parameters stay
    /// [`TyData::TypeParameter`] leaves, which a call site binds per candidate
    /// before assignability runs. A name the callable declares itself therefore
    /// shadows the class's and is read out of `bindings` first — `class Box<T> {
    /// m<T>(x: T): T }` keeps the method's own `T` for both the text and the
    /// selection, exactly as the surface renders it.
    ///
    /// `declaration` carries the three facts the declaration contributes
    /// ([`SignatureDeclaration`]): its *rendered* signature — the same one read
    /// through the instantiation's surface bindings, whose text spells the
    /// reference's arguments where the surface could substitute them (issue
    /// — falls back to `signature` when this reference has no surface
    /// binding to apply, and only its text is read, so presentation cannot move
    /// a candidate's shape; its declared type-parameter names, which
    /// [`Self::declared_signature`] uses to decide whether the rendered text may
    /// be presented as this candidate's declaration; and its module, whose scope
    /// the signature's type names resolve in.
    fn intern_nominal_signature(
        &self,
        types: &TyInterner,
        signature: &SurfaceSignature,
        declaration: SignatureDeclaration<'_>,
        bindings: &HashMap<Box<str>, TyId>,
        degraded: &mut Vec<Degradation>,
    ) -> NominalSignature {
        let SignatureDeclaration {
            rendered,
            parameter_names,
            module,
        } = declaration;
        let shadowed: HashSet<&str> = signature
            .type_parameters
            .iter()
            .map(String::as_str)
            .collect();
        let own_bindings;
        let bindings = if bindings.is_empty() || shadowed.is_empty() {
            bindings
        } else {
            own_bindings = bindings
                .iter()
                .filter(|(name, _)| {
                    let name: &str = name;
                    !shadowed.contains(name)
                })
                .map(|(name, ty)| (name.clone(), *ty))
                .collect::<HashMap<Box<str>, TyId>>();
            &own_bindings
        };
        let mut walk = AliasWalk::new(module.clone());
        let params = signature
            .parameters
            .iter()
            .map(|parameter| FnParam {
                ty: self.intern(types, &parameter.ty, bindings, degraded, &mut walk),
                optional: parameter.optional,
                rest: parameter.rest,
            })
            .collect();
        let ret = self.intern(types, &signature.ret, bindings, degraded, &mut walk);
        let type_params = pair_type_parameters(
            &signature.type_parameters,
            &signature.type_parameter_constraints,
        )
        .into_iter()
        .map(|(name, constraint)| {
            let constraint_ty =
                constraint.map(|c| self.intern(types, c, bindings, degraded, &mut walk));
            (name.clone().into_boxed_str(), constraint_ty)
        })
        .collect();
        NominalSignature {
            params,
            ret,
            type_params,
            declared: Self::declared_signature(rendered.unwrap_or(signature), parameter_names),
        }
    }

    /// The declaration's own rendered text for `signature`, when it is a
    /// faithful declaration surface for the instantiation this shape was built
    /// for.
    ///
    /// The text is carried as **data** rather than as a source span because the
    /// declaration may live in another module, where a span into the query
    /// document would name the wrong bytes. It is `None` — the candidate then
    /// renders from its instantiated display, the pre- rendering — exactly
    /// when it spells one of the referenced declaration's type parameters: the
    /// surface substitutes the parameters it can reach and renders everything
    /// else as written, so a remaining name means the substitution did not
    /// happen there — no argument was supplied for it, or the type expression is
    /// one the reader keeps verbatim (`keyof T`, a conditional type, an indexed
    /// access). Presenting it anyway would show a bare `m(x: T)` where the SDK
    /// surface shows `m(x: number)`. A member the surface *did* substitute —
    /// inherited through `Sub extends Base<number>`, or a direct `Box<number>`
    /// since — spells the argument instead and keeps its text.
    fn declared_signature(
        signature: &SurfaceSignature,
        parameter_names: &HashSet<String>,
    ) -> Option<DeclaredSignature> {
        // A callable's own type parameters are legitimately spelled in its own
        // text — `m<T>(x: T)` says `T` because it declares `T` — so only the
        // referenced declaration's own parameters can make the text unfaithful.
        let parameter_names: HashSet<String> = parameter_names
            .iter()
            .filter(|name| !signature.type_parameters.contains(name))
            .cloned()
            .collect();
        if !parameter_names.is_empty()
            && mentions_unbound(&signature.declaration_label, &parameter_names)
        {
            return None;
        }
        Some(DeclaredSignature {
            label: signature.declaration_label.clone().into_boxed_str(),
            params: signature
                .parameters
                .iter()
                .map(|parameter| parameter.label.clone().into_boxed_str())
                .collect(),
        })
    }

    /// The type of the value `path` is bound to: the function type of its first
    /// declared call signature, else its annotated value type, else — for a
    /// declaration that denotes itself, such as a class — the path the query
    /// wrote ([`denotes_itself`]).
    ///
    /// An **import binding** is checked first, in two steps: a **type-only**
    /// binding (a `type`-modified clause or an inline-`type` element,
    /// [`ImportBinding::introduces_value`]) introduces no value at all, so it
    /// answers `None` before any declaration is read — the reference rejects a
    /// value use of such a name (TS 2693/TS 1361) and answering the
    /// declaration's value type would be exactly the leak this seam must not
    /// have; then a specifier that resolves to no published file introduces no
    /// declaration either, so the binding has no value and the query pays for
    /// no declaration read (the module graph's specifier resolution answers
    /// from the published inputs and parses nothing).
    fn build_value(&self, types: &TyInterner, path: &str) -> Option<TyId> {
        if let Some(binding) = self.import_binding(path) {
            if !binding.introduces_value() {
                return None;
            }
            self.graph.resolve_specifier_from(
                &self.path,
                &binding.specifier,
                TextRange::empty(0u32.into()),
            )?;
        }
        let decls = self.resolve(path);
        if decls.is_empty() {
            return None;
        }
        let surface = self.surface();
        let mut degraded: Vec<Degradation> = Vec::new();
        for decl in &decls {
            if let Some(signatures) = surface.call_signatures_of_decl(decl)
                && let Some(signature) = signatures.signatures.first()
            {
                return Some(self.intern_signature(types, signature, &mut degraded, &decl.module));
            }
        }
        // A whole-module binding (`import * as ns`) is named by the path that
        // bound it, not by a declaration name; its members resolve through the
        // path's head.
        let head = path.split('.').next().unwrap_or(path);
        for decl in &decls {
            if decl.module_surface {
                return Some(types.reference(head, Vec::new()));
            }
            // A `type` alias introduces **no value** (the name lives in the
            // type space only), so a value use of one is not typed by the type
            // it aliases. It keeps the self reference this half has always
            // answered — a reference the relation treats as `unknown` — instead
            // of leaking the alias's type through the value seam (
            // alias table is the *type* half's, and expanding here would be a
            // value the declaration does not declare).
            if decl.kind == ItemKind::TypeAlias {
                return Some(types.reference(path, Vec::new()));
            }
            let ty = surface.value_type(decl);
            if matches!(ty, SurfaceType::Missing) {
                continue;
            }
            // A declaration that denotes **itself** as a value is carried by the
            // path the query wrote, not by the declaration's own name: `path` is
            // what resolved to this declaration in this module, so a later read
            // of that same reference reaches the same declaration, while the
            // declaration's own name may be one this module does not bind at all
            // The two spellings
            // differ only when the module renamed the binding — exactly the case
            // where the declaration's name is not resolvable here — so nothing
            // changes for a name the module declares or imports as itself.
            if denotes_itself(decl, &ty).is_some() {
                return Some(types.reference(path, Vec::new()));
            }
            return Some(self.intern_root(
                types,
                &ty,
                &HashMap::new(),
                &mut degraded,
                &decl.module,
            ));
        }
        None
    }
}

impl NominalEnv for SdkTypeEnv<'_> {
    fn nominal(&self, types: &TyInterner, reference: &TypeReference) -> Option<NominalType> {
        let key = (reference.path.to_string(), reference.args.clone());
        if let Some(cached) = self.shapes.borrow().get(&key) {
            return cached.clone();
        }
        let built = self.build_shape(types, reference);
        self.shapes.borrow_mut().insert(key, built.clone());
        built
    }

    /// The declarations `reference` names, resolved in the query module.
    ///
    /// This is `resolve` — the same declaration ladder [`nominal`](Self::nominal)
    /// uses — projected to the identity navigation needs. A mere reference
    /// (no member segments) answers every merged declaration site; a qualified
    /// path answers the nested member's declaration. A whole-module surface is
    /// not a declaration site and is omitted; an empty answer is `None`, so the
    /// caller fails closed instead of inventing a location.
    fn declarations(&self, reference: &TypeReference) -> Option<Vec<NominalDeclaration>> {
        let declarations: Vec<NominalDeclaration> = self
            .resolve(&reference.path)
            .into_iter()
            .filter(|decl| !decl.module_surface)
            .map(|decl| NominalDeclaration {
                path: decl.module.path.clone(),
                name_range: decl.name_range,
                name: decl.name.map(String::into_boxed_str),
            })
            .collect();
        (!declarations.is_empty()).then_some(declarations)
    }
}

impl NominalValueEnv for SdkTypeEnv<'_> {
    fn value(&self, types: &TyInterner, path: &str) -> Option<TyId> {
        if let Some(cached) = self.values.borrow().get(path) {
            return *cached;
        }
        let built = self.build_value(types, path);
        self.values.borrow_mut().insert(path.to_string(), built);
        built
    }
}

/// The declaration's own name, when `ty` names the declaration **itself**.
///
/// [`SdkSurface::value_type`] answers a class, struct, enum, interface or
/// namespace with the declaration's own name path, and a function or a value
/// with a type read from its signature or annotation. Only the first shape is
/// the declaration denoting itself, and only it is a reference whose spelling
/// this module owns (see the [module docs](self)): the declaration's name
/// and the path that reached it differ exactly when the module renamed the
/// binding. `None` for every other shape — including a value whose annotation
/// happens to name another declaration, whose spelling the *declaring* module
/// owns.
fn denotes_itself<'a>(decl: &'a SurfaceDecl, ty: &SurfaceType) -> Option<&'a str> {
    let SurfaceType::Name { path, args } = ty else {
        return None;
    };
    if !args.is_empty() || path.len() != 1 {
        return None;
    }
    let name = decl.name.as_deref()?;
    (name == path[0].as_str()).then_some(name)
}

/// The ty-core spelling of a surface degradation reason.
///
/// Two surface reasons are **declaration-level approximations** that this
/// adapter resolves rather than forwards:
///
/// * `GenericInstantiation` (the surface traversed a generic base without
///   substituting the base's parameters) and
/// * `TypeParameter` (a member's declared type is a bare type parameter)
///
/// are both about a type parameter whose binding depends on the
/// *instantiation*, which the surface does not know. This adapter does know it:
/// it substitutes `reference`'s arguments into the member types, so it records
/// [`Degradation::TypeParameter`] itself, at the exact leaf, only when the
/// parameter is genuinely unbound for this instantiation. Forwarding the
/// surface's approximation would mark `Wrap<number>` incomplete even though
/// every parameter was bound, so those two map to `None` here.
fn degradation(reason: SurfaceDegradation) -> Option<Degradation> {
    Some(match reason {
        SurfaceDegradation::UnresolvedBase => Degradation::UnresolvedBase,
        SurfaceDegradation::HeritageCycle => Degradation::HeritageCycle,
        SurfaceDegradation::TraversalBound => Degradation::TraversalBound,
        SurfaceDegradation::MemberBound => Degradation::MemberBound,
        SurfaceDegradation::UnresolvedType => Degradation::UnresolvedType,
        SurfaceDegradation::GenericInstantiation | SurfaceDegradation::TypeParameter => {
            return None;
        }
        // A wrapped call result is not a type the nominal walk is confused
        // about: the surface declined to project through it, and this adapter
        // reports that as `None` rather than inventing an incompleteness a
        // nominal member list does not have.
        SurfaceDegradation::WrappedResult => {
            return None;
        }
    })
}

/// Replace a completely modelled named type by the object shape the surface
/// proves for it, so the shared relation can compare object-literal members
/// without treating a resolved interface as opaque.
///
/// Open, indexed, incomplete and cyclic types keep their written reference.
/// The interner then preserves the existing fail-closed `Unknown` result for
/// those shapes instead of presenting a partial member list as complete.
fn structural_surface(
    env: &SdkTypeEnv<'_>,
    module: &Arc<LoadedModule>,
    ty: &SurfaceType,
    seen: &mut Vec<SurfaceType>,
    depth: usize,
) -> SurfaceType {
    if depth > MAX_TYPE_DEPTH || seen.contains(ty) {
        return ty.clone();
    }
    match ty {
        SurfaceType::Name { .. } => {
            let Some(surface) = env.surface().members_of_surface_type(module, ty) else {
                return ty.clone();
            };
            if !surface.complete || surface.allows_unlisted_keys || surface.has_index_signature {
                return ty.clone();
            }
            seen.push(ty.clone());
            let members = surface
                .members
                .iter()
                .map(|member| SurfaceMemberShape {
                    name: member.name.clone(),
                    ty: structural_surface(
                        env,
                        &member.declaration.module,
                        &member.ty,
                        seen,
                        depth + 1,
                    ),
                    optional: member.optional,
                    method: false,
                })
                .collect();
            seen.pop();
            SurfaceType::Object(members)
        }
        SurfaceType::Object(members) => SurfaceType::Object(
            members
                .iter()
                .map(|member| SurfaceMemberShape {
                    name: member.name.clone(),
                    ty: structural_surface(env, module, &member.ty, seen, depth + 1),
                    optional: member.optional,
                    method: member.method,
                })
                .collect(),
        ),
        SurfaceType::Array(element) => SurfaceType::Array(Box::new(structural_surface(
            env,
            module,
            element,
            seen,
            depth + 1,
        ))),
        SurfaceType::Tuple(fields) => SurfaceType::Tuple(
            fields
                .iter()
                .map(|field| structural_surface(env, module, field, seen, depth + 1))
                .collect(),
        ),
        SurfaceType::Union(members) => SurfaceType::Union(
            members
                .iter()
                .map(|member| structural_surface(env, module, member, seen, depth + 1))
                .collect(),
        ),
        SurfaceType::Intersection(members) => SurfaceType::Intersection(
            members
                .iter()
                .map(|member| structural_surface(env, module, member, seen, depth + 1))
                .collect(),
        ),
        SurfaceType::Function { parameters, ret } => SurfaceType::Function {
            parameters: parameters
                .iter()
                .map(|parameter| structural_surface(env, module, parameter, seen, depth + 1))
                .collect(),
            ret: Box::new(structural_surface(env, module, ret, seen, depth + 1)),
        },
        SurfaceType::Literal(_)
        | SurfaceType::Parameter(_)
        | SurfaceType::Opaque(_)
        | SurfaceType::Missing => ty.clone(),
    }
}

/// Record a degradation once, in first-seen order.
fn push_degradation(degraded: &mut Vec<Degradation>, degradation: Degradation) {
    if !degraded.contains(&degradation) {
        degraded.push(degradation);
    }
}

/// The **surface spelling** of one interned type argument: the
/// structured [`SurfaceType`] this surface would have read from the annotation
/// the argument was interned from.
///
/// A generic reference's arguments reach this adapter as [`TyId`]s, while the
/// surface substitutes type parameters inside the declaration **text** it
/// renders from its own structured types. Handing the arguments back as those
/// types is what lets the surface do that substitution itself
/// ([`SdkSurface::members_of_with`]): the text this adapter presents is then the
/// surface's own rendering through the surface's one renderer, not a second one
/// built here, and a declaration's text cannot spell its types two ways.
///
/// The projection is total over the shapes an annotation can intern, and spells
/// each the way the surface *reader* spells the equivalent annotation: an
/// optional tuple element as the `T | undefined` union the reader reads from
/// `[T?]`, and a function type by its parameter types alone (the surface's
/// function type carries no names, `?` or `...`). Those are exactly what an
/// annotation in that position renders as, which is all this seam is for.
///
/// Two written spellings collapse to one type in this layer: `any` and `unknown`
/// both intern to the type core's `Unknown`, so the inverse projection can only
/// answer one of them. `PBox<any>` therefore renders `m(x: unknown)` where the
/// surface projection path (`members_of_surface_type`), which keeps the written
/// spelling, answers `m(x: any)`. The divergence is the type core's merge, not
/// this seam's, and it predates; the label agreement this seam buys
/// is exact for every argument the type core distinguishes.
///
/// `None` — never a guess — for an argument this layer cannot spell faithfully:
/// an error-contaminated type, and a shape nested past the surface reader's own
/// [`MAX_TYPE_DEPTH`]. A caller that gets `None` leaves that type parameter
/// unbound, exactly as a missing argument does.
pub(super) fn surface_type_of(types: &TyInterner, ty: TyId, depth: usize) -> Option<SurfaceType> {
    if depth > MAX_TYPE_DEPTH {
        return None;
    }
    types.with_data(ty, |data| match data {
        // A recovery marker: the argument's own spelling was lost, so no
        // declaration text may be presented as substituted with it.
        TyData::Error => None,
        // `unknown` is what an unmodelled leaf interns to, and the intrinsic
        // name interns back to it — not `SurfaceType::Missing`, which the
        // surface reads as an *unresolved* type and reports as degradation.
        TyData::Unknown => Some(intrinsic_type("unknown")),
        TyData::Never => Some(intrinsic_type("never")),
        TyData::Void => Some(intrinsic_type("void")),
        TyData::Null => Some(intrinsic_type("null")),
        TyData::Undefined => Some(intrinsic_type("undefined")),
        TyData::Boolean => Some(intrinsic_type("boolean")),
        TyData::Number => Some(intrinsic_type("number")),
        TyData::String => Some(intrinsic_type("string")),
        TyData::BigInt => Some(intrinsic_type("bigint")),
        TyData::Symbol => Some(intrinsic_type("symbol")),
        TyData::Object => Some(intrinsic_type("object")),
        // A literal keeps the type core's own canonical spelling (`1`, `'x'`,
        // `10n`, `true`), which is the annotation text the surface reads back
        // to the same literal ([`literal_ty`]).
        TyData::BoolLiteral(_)
        | TyData::NumberLiteral(_)
        | TyData::StringLiteral(_)
        | TyData::BigIntLiteral(_) => Some(SurfaceType::Literal(types.display(ty))),
        TyData::Union(members) => Some(SurfaceType::Union(project_all(types, members, depth)?)),
        TyData::Intersection(members) => Some(SurfaceType::Intersection(project_all(
            types, members, depth,
        )?)),
        TyData::Array(element) => Some(SurfaceType::Array(Box::new(surface_type_of(
            types,
            *element,
            depth + 1,
        )?))),
        TyData::Tuple(fields) => Some(SurfaceType::Tuple(
            fields
                .iter()
                .map(|field| {
                    let element = surface_type_of(types, field.ty, depth + 1)?;
                    Some(if field.optional {
                        SurfaceType::Union(vec![element, intrinsic_type("undefined")])
                    } else {
                        element
                    })
                })
                .collect::<Option<Vec<_>>>()?,
        )),
        TyData::Function(signature) => Some(SurfaceType::Function {
            parameters: signature
                .params
                .iter()
                .map(|parameter| surface_type_of(types, parameter.ty, depth + 1))
                .collect::<Option<Vec<_>>>()?,
            ret: Box::new(surface_type_of(types, signature.ret, depth + 1)?),
        }),
        TyData::ObjectLiteral(members, _, _, _) => Some(SurfaceType::Object(
            members
                .iter()
                .map(|member| {
                    Some(SurfaceMemberShape {
                        name: member.name.to_string(),
                        ty: surface_type_of(types, member.ty, depth + 1)?,
                        optional: member.optional,
                        // The checker type has already erased object-member
                        // syntax; that path cannot distinguish a method from
                        // a function-valued property and must not invent one.
                        method: false,
                    })
                })
                .collect::<Option<Vec<_>>>()?,
        )),
        TyData::Reference(reference) => Some(SurfaceType::Name {
            path: reference.path.split('.').map(str::to_string).collect(),
            args: project_all(types, &reference.args, depth)?,
        }),
        // A type parameter of the enclosing scope: the surface spells it by
        // name, and the surface's own binding map decides whether this
        // instantiation substitutes it.
        TyData::TypeParameter(parameter) => {
            Some(SurfaceType::Parameter(parameter.name.to_string()))
        }
    })
}

/// [`surface_type_of`] for a list of types: every member must project, or the
/// whole argument stays unbound.
fn project_all(types: &TyInterner, types_at: &[TyId], depth: usize) -> Option<Vec<SurfaceType>> {
    types_at
        .iter()
        .map(|ty| surface_type_of(types, *ty, depth + 1))
        .collect()
}

/// A named type the surface reads as an intrinsic (`number`, `unknown`, ...).
fn intrinsic_type(name: &str) -> SurfaceType {
    SurfaceType::Name {
        path: vec![name.to_string()],
        args: Vec::new(),
    }
}

/// The primitive an intrinsic type name denotes, or `None` for a name that is
/// not primitive (a named declaration, `this`, ...). The mapping is the one
/// [`super::infer`]'s annotation path uses, so a member type and an annotation
/// read the same name the same way.
fn primitive_ty(types: &TyInterner, name: &str) -> Option<TyId> {
    Some(match name {
        "number" => types.number(),
        "string" => types.string(),
        "boolean" => types.boolean(),
        "bigint" => types.bigint(),
        "symbol" => types.symbol(),
        "object" => types.object(),
        "any" | "unknown" => types.unknown(),
        "void" => types.void(),
        "never" => types.never(),
        "null" => types.null(),
        "undefined" => types.undefined(),
        _ => return None,
    })
}

/// A literal type as the reader kept it: a bare `true`/`false`, a bigint
/// ending in `n`, a quoted string, or a finite number.
fn literal_ty(types: &TyInterner, text: &str) -> TyId {
    match text {
        "true" => return types.bool_literal(true),
        "false" => return types.bool_literal(false),
        _ => {}
    }
    if let Some(digits) = text.strip_suffix('n') {
        return types.bigint_literal(digits);
    }
    if text.len() >= 2
        && (text.starts_with('\'') && text.ends_with('\'')
            || text.starts_with('"') && text.ends_with('"'))
    {
        return types.string_literal(&text[1..text.len() - 1]);
    }
    if let Ok(value) = text.parse::<f64>() {
        return types.number_literal(value);
    }
    types.unknown()
}

/// Pair a signature's type-parameter names with their declared constraints.
///
/// The two columns come from one reading of the declaration
/// (`analysis::sdk_surface::members`) and are **parallel**: element `i`
/// is parameter `i`'s own `extends` clause. A `zip` over a pair whose lengths
/// differ silently truncates to the shorter column, so a name would bind the
/// neighbouring parameter's constraint or none at all without any signal. This
/// refuses the pairing instead: an empty result leaves every declared parameter
/// **unbound** on the candidate, which the shared selection then refuses as an
/// undecidable relation rather than guessing (the same fail-closed the
/// unprovable instantiation already applies, review).
fn pair_type_parameters<'a>(
    names: &'a [String],
    constraints: &'a [Option<SurfaceType>],
) -> Vec<(&'a String, Option<&'a SurfaceType>)> {
    if names.len() != constraints.len() {
        return Vec::new();
    }
    names
        .iter()
        .zip(constraints)
        .map(|(name, constraint)| (name, constraint.as_ref()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The spellings [`surface_type_of`] must produce for the shapes an
    /// annotation can intern: each row is written the way the surface reader
    /// reads that annotation back, so the surface renders a generic
    /// instantiation's argument exactly as it renders the same annotation
    /// written out — never through a renderer of this adapter's own.
    #[test]
    fn an_interned_argument_projects_to_the_surface_spelling_it_came_from() {
        let types = TyInterner::new();
        let table = [
            (types.number(), intrinsic_type("number")),
            (types.string(), intrinsic_type("string")),
            (types.boolean(), intrinsic_type("boolean")),
            (types.unknown(), intrinsic_type("unknown")),
            (
                types.array(types.number()),
                SurfaceType::Array(Box::new(intrinsic_type("number"))),
            ),
            (
                types.union(vec![types.number(), types.string()]),
                SurfaceType::Union(vec![intrinsic_type("number"), intrinsic_type("string")]),
            ),
            (
                types.reference("Wrap", vec![types.number()]),
                SurfaceType::Name {
                    path: vec!["Wrap".to_string()],
                    args: vec![intrinsic_type("number")],
                },
            ),
            (
                types.type_parameter("T", None),
                SurfaceType::Parameter("T".to_string()),
            ),
            (
                types.number_literal(1.0),
                SurfaceType::Literal("1".to_string()),
            ),
        ];
        for (ty, expected) in table {
            assert_eq!(surface_type_of(&types, ty, 0), Some(expected));
        }
    }

    /// An argument this layer cannot spell is **refused**, never guessed: the
    /// caller leaves that type parameter unbound and the candidate degrades to
    /// its instantiated display.
    #[test]
    fn an_argument_that_cannot_be_spelled_is_refused() {
        let types = TyInterner::new();
        assert_eq!(surface_type_of(&types, types.error(), 0), None);
        assert_eq!(
            surface_type_of(&types, types.array(types.number()), MAX_TYPE_DEPTH + 1),
            None,
            "a shape past the surface reader's own depth bound is not spelled"
        );
    }

    /// Parallel name/constraint columns pair **positionally**: each name gets
    /// its own constraint, `None` stays `None`.
    #[test]
    fn aligned_columns_pair_each_name_with_its_own_constraint() {
        let names = ["T".to_string(), "U".to_string()];
        let constraints = [Some(SurfaceType::Parameter("X".to_string())), None];
        assert_eq!(
            pair_type_parameters(&names, &constraints),
            vec![(&names[0], constraints[0].as_ref()), (&names[1], None),]
        );
    }

    /// A column whose length does not match the names is a broken surface, and
    /// the pairing **fails closed**: no zip-truncated prefix is handed to the
    /// candidate — an empty pairing leaves every parameter unbound, which the
    /// shared selection refuses rather than mis-pairing a name with a
    /// neighbouring constraint.
    #[test]
    fn a_misaligned_constraint_column_refuses_the_pairing_instead_of_truncating() {
        let names = ["T".to_string(), "U".to_string()];
        let too_short = [Some(SurfaceType::Parameter("X".to_string()))];
        assert!(
            pair_type_parameters(&names, &too_short).is_empty(),
            "a shorter constraint column is refused, not zipped to one pair"
        );
        let one_name = ["T".to_string()];
        let too_long = [
            Some(SurfaceType::Parameter("X".to_string())),
            Some(SurfaceType::Parameter("Y".to_string())),
        ];
        assert!(
            pair_type_parameters(&one_name, &too_long).is_empty(),
            "a longer constraint column is refused, not dropped silently"
        );
    }
}
