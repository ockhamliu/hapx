//! The declaration/member resolver: `impl SdkSurface`. May read the module
//! graph and the snapshot through their query entries; never the provider or
//! `std::fs`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use crate::analysis::item_tree::SymbolSpaces;
use crate::analysis::module_graph::{LoadedModule, ModuleGraph, ResolvedDeclaration};
use crate::analysis::receiver::CallResult;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::resolution::sdk::SdkArea;
use crate::syntax::ast::{Item, ItemKind};
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;

use super::annotations::{AnnotationFacts, DeclAnnotations, DeclIdentity, Support, SupportQuery};
use super::atomic::{
    AtomicServiceAssessment, AtomicServiceEligibility, AtomicServiceProject, AtomicServiceSubject,
    AtomicServiceUnknown,
};
use super::docs::Doc;
use super::model::*;
use super::render::*;
use super::type_parser::*;
use super::{ModuleCache, RootTypeScope, SdkSurface};

/// The type-parameter context one member traversal runs under: the names
/// the enclosing declaration leaves unbound, and the concrete types a
/// generic reference bound them to. Bundled so the recursion stays inside
/// clippy's argument bound without a suppression.
#[derive(Clone, Copy)]
struct TypeScope<'a> {
    unbound: &'a HashSet<String>,
    bindings: &'a HashMap<String, SurfaceType>,
}

/// The `type` alias declarations one member-face read is **inside**, outermost
/// first.
///
/// A name pushed here is on the expansion path, so meeting it again is a cycle
/// (`type A = B; type B = A`, `type A = A`, and an alias reached through a
/// union/intersection constituent). The path is popped when the read returns,
/// so two sibling uses of one alias both expand — a never-popped visited set
/// would refuse the second and turn a plain DAG into a needless refusal. The
/// length is the [`MAX_ALIAS_DEPTH`] budget.
#[derive(Default)]
struct AliasWalk {
    open: Vec<(PathBuf, TextRange)>,
}

/// Context carried by one named type-reference edge. Keeping the edge data
/// together makes heritage and value-annotation traversal share one compact
/// implementation without widening the resolver's call signature.
#[derive(Clone, Copy)]
struct ReferenceEdge<'a> {
    written: &'a SurfaceType,
    depth: usize,
    scope: TypeScope<'a>,
    inherited: bool,
    unresolved: Degradation,
}

impl<'a, 'g> SdkSurface<'a, 'g> {
    pub fn new(snapshot: &'a AnalysisSnapshot, graph: &'g ModuleGraph<'a>) -> SdkSurface<'a, 'g> {
        Self::with_cache(snapshot, graph, ModuleCache::default())
    }

    /// [`new`](Self::new) over a memo the caller owns, so several surfaces over
    /// one graph read each declaration module once.
    pub fn with_cache(
        snapshot: &'a AnalysisSnapshot,
        graph: &'g ModuleGraph<'a>,
        modules: ModuleCache,
    ) -> SdkSurface<'a, 'g> {
        SdkSurface {
            snapshot,
            graph,
            modules,
            ambient_parses: Default::default(),
            facts: snapshot
                .shared_inputs()
                .map(|shared| shared.annotation_facts())
                .unwrap_or_default(),
        }
    }

    /// [`with_cache`](Self::with_cache) with an annotation-fact holder the
    /// caller owns.
    ///
    /// The holder is a budgeted, consumer-owned cache of **raw** declaration
    /// facts: it never contains an answer filtered by a project, a device or an
    /// API level. Two surfaces handed the same holder read one parse per
    /// declaration; a process-wide owner can keep one holder per
    /// SDK generation and let every project's surface share it.
    pub fn with_facts(
        snapshot: &'a AnalysisSnapshot,
        graph: &'g ModuleGraph<'a>,
        modules: ModuleCache,
        facts: AnnotationFacts,
    ) -> SdkSurface<'a, 'g> {
        SdkSurface {
            snapshot,
            graph,
            modules,
            ambient_parses: Default::default(),
            facts,
        }
    }

    fn annotation_identity(&self, identity: DeclIdentity) -> DeclIdentity {
        self.snapshot.shared_inputs().map_or_else(
            || identity.clone(),
            |shared| shared.annotation_identity(identity.clone()),
        )
    }

    fn raw_annotations(
        &self,
        identity: &DeclIdentity,
        text: &ModuleText,
        range: TextRange,
    ) -> Arc<DeclAnnotations> {
        if self.snapshot.document_by_path(&identity.module).is_some() {
            // Unsaved buffer facts never enter the process-owned disk cache.
            return AnnotationFacts::default().declarations(identity, text.text(), range);
        }
        self.facts.declarations_for_parse(
            &self.annotation_identity(identity.clone()),
            &text.parsed.text,
            range,
            text.parsed.key.config,
        )
    }

    /// The annotation facts of one resolved declaration: every leading JSDoc
    /// block with its own version, tags, version qualifiers and source ranges
    ///
    /// This is the owning-module read for applicability: a consumer must not
    /// re-scan the declaration's comment text, and must not read the display
    /// projection ([`Doc`], through [`decl_docs`](Self::decl_docs)) as the
    /// semantic truth. `None` for a whole-module surface and for a declaration
    /// whose text the surface cannot read; `Some` with no blocks when the
    /// declaration simply has no leading JSDoc.
    pub fn decl_annotations(&self, decl: &SurfaceDecl) -> Option<Arc<DeclAnnotations>> {
        if decl.module_surface {
            return None;
        }
        if decl.kind == ItemKind::Function {
            // A function is one of its group's overloads; reading the group and
            // selecting the declaration by its own range keeps this answer
            // identical to the matching
            // [`overload_annotations`](Self::overload_annotations) entry.
            if let Some(facts) = self
                .overload_annotations(decl)
                .into_iter()
                .find(|entry| entry.declaration.range == decl.range)
                .map(|entry| entry.facts)
            {
                return Some(facts);
            }
            // Anonymous object type methods have no ItemTree function group.
            // Their synthesized identity still owns the leading JSDoc at its
            // source range, so fall through to the normal range read.
        }
        let text = self.module_text_of(decl.module.clone())?;
        Some(self.raw_annotations(&DeclIdentity::of(decl), &text, decl.range))
    }

    /// The annotation facts of **each overload** of a function group, with the
    /// overload's own declaration and identity.
    ///
    /// A `.d.ts` repeats a function's JSDoc once per overload, and a group's
    /// later overloads may carry different `@since`/`@syscap` blocks. Reading
    /// only the declaration the surface resolved would let one overload's
    /// markers stand for the whole group, so the group is enumerated and each
    /// overload keeps its own blocks. A non-function declaration answers its
    /// own single entry.
    pub fn overload_annotations(&self, decl: &SurfaceDecl) -> Vec<OverloadAnnotations> {
        if decl.module_surface {
            return Vec::new();
        }
        let Some(text) = self.module_text_of(decl.module.clone()) else {
            return Vec::new();
        };
        if decl.kind != ItemKind::Function {
            return match self.decl_annotations(decl) {
                Some(facts) => vec![OverloadAnnotations {
                    declaration: decl.clone(),
                    identity: DeclIdentity::of(decl),
                    facts,
                }],
                None => Vec::new(),
            };
        }
        let container: &[Item] = if decl.parent.is_empty() {
            text.items()
        } else {
            match text.item_at(&decl.parent) {
                Some(parent) => parent.members.as_slice(),
                None => return Vec::new(),
            }
        };
        let mut annotations = Vec::new();
        for (index, sibling) in container.iter().enumerate() {
            if sibling.kind != ItemKind::Function || sibling.name != decl.name {
                continue;
            }
            let mut path = decl.parent.clone();
            path.push(index);
            let declaration = self.decl_of_item(&text, &path, sibling);
            // One declaration has exactly one identity: the same
            // `DeclIdentity::of` every other reader (and a shared fact holder)
            // computes, because the item path already separates the overloads.
            let identity = DeclIdentity::of(&declaration);
            let facts = self.raw_annotations(&identity, &text, declaration.range);
            annotations.push(OverloadAnnotations {
                declaration,
                identity,
                facts,
            });
        }
        annotations
    }

    /// Whether one declaration applies at the queried API level, application
    /// model and target device, from its own annotation facts.
    ///
    /// The projection is pure: it reads [`DeclAnnotations`] and the
    /// [`SupportQuery`] only, so its answer is shareable and the same facts can
    /// serve every project. The project-context half (which SDK level, product,
    /// device set a project selects) belongs to, which builds the
    /// query. `None` when the declaration has no readable annotation facts.
    pub fn decl_support(&self, decl: &SurfaceDecl, query: &SupportQuery<'_>) -> Option<Support> {
        let facts = self.decl_annotations(decl)?;
        (!facts.is_empty()).then(|| facts.support(query))
    }

    /// Whether one declaration is in the atomic-service API set for `project`
    ///
    /// The SDK-root half of the rule is answered here with the model's one
    /// layout authority ([`SdkModel::area_of`](crate::resolution::sdk::SdkModel::area_of)):
    /// a declaration outside every SDK root is a project/third-party
    /// declaration and is [`AtomicServiceSubject::NonSdkDeclaration`], so the
    /// missing-marker rule never disables user code. The annotation half is
    /// [`DeclAnnotations::atomic_service_eligibility`], so this entry point adds
    /// only the classification, not a second set of version rules.
    pub fn decl_atomic_service_eligibility(
        &self,
        decl: &SurfaceDecl,
        project: &AtomicServiceProject,
    ) -> AtomicServiceAssessment {
        let subject = if self.snapshot.sdk.area_of(&decl.module.path) == SdkArea::Other {
            AtomicServiceSubject::NonSdkDeclaration
        } else {
            AtomicServiceSubject::SdkDeclaration
        };
        let Some(facts) = self.decl_annotations(decl) else {
            return AtomicServiceAssessment {
                compile: AtomicServiceEligibility::Unknown(AtomicServiceUnknown::FactsIncomplete),
                compatible: None,
            };
        };
        facts.atomic_service_eligibility(subject, project)
    }

    /// Every name the published ambient surface declares, sorted and
    /// deduplicated (the graph's own set).
    pub fn ambient_names(&self) -> Vec<String> {
        self.graph.ambient_names()
    }

    /// The completion headline needs only the declaration header. Lexing the
    /// whole SDK file here repeats unrelated member bodies for every request.
    /// Resolution and rendering remain the same as the full surface query.
    pub fn ambient_completion(&self, name: &str) -> Option<(ItemKind, String)> {
        let resolved = self.graph.resolve_ambient(name)?;
        let cached = self.ambient_parses.borrow().get(&resolved.path).cloned();
        let parsed = match cached {
            Some(parsed) => parsed?,
            None => {
                let file_id = self.snapshot.file_id_for_path(&resolved.path)?;
                let parsed = self.snapshot.parse_id(file_id);
                self.ambient_parses
                    .borrow_mut()
                    .insert(resolved.path.clone(), parsed.clone());
                parsed?
            }
        };
        let mut text = ModuleText {
            module: resolved.file,
            parsed,
            tokens: Arc::from([]),
        };
        let path = find_path_by_name_range(&text, resolved.name_range)?;
        let item = text.item_at(&path)?;
        let range = header_range(item);
        let kind = item.kind;
        let start = u32::from(range.start()) as usize;
        let end = u32::from(range.end()) as usize;
        let mut tokens = type_tokens(text.text().get(start..end)?);
        for token in &mut tokens {
            token.range = TextRange::new(
                (u32::from(token.range.start()) + start as u32).into(),
                (u32::from(token.range.end()) + start as u32).into(),
            );
        }
        text.tokens = tokens.into();
        let item = text.item_at(&path)?;
        Some((kind, render_headline(&text, item)))
    }

    /// Every published ambient declaration site of `name` (declaration
    /// merging), ignoring the module a name would resolve in first.
    ///
    /// This is [`resolve_group_in`](Self::resolve_group_in)'s ambient half on
    /// its own, for a caller that has no module to resolve in — a name read
    /// from a file whose own text the snapshot no longer publishes still
    /// resolves through the ambient surface.
    pub fn ambient_group(&self, name: &str) -> Vec<SurfaceDecl> {
        self.graph
            .resolve_ambient_group(name)
            .iter()
            .filter_map(|resolved| self.decl_of_resolved(resolved))
            .collect()
    }

    /// Resolve the `name` visible in `module`: a module-level declaration, one
    /// of its import bindings, or the ambient surface. A **dotted** `name`
    /// (`Hilog.info`, `ohos.ability.start`) resolves segment by segment: the
    /// head through that same rule, every further segment through the
    /// declaration's own members, so a nested namespace member answers the
    /// declaration it actually names rather than a string lookup.
    pub fn resolve_name_in(&self, module: &Arc<LoadedModule>, name: &str) -> Option<SurfaceDecl> {
        let mut segments = name.split('.');
        let head = segments.next()?;
        let mut decl = self.resolve_head_in(module, head)?;
        for segment in segments {
            decl = self.member_of(&decl, segment)?.declaration;
        }
        Some(decl)
    }

    /// The declaration one **identity** names in `module`: the item whose name
    /// token is exactly `name_range`.
    ///
    /// Identity rather than a name search: a nested declaration that happens to
    /// share a name with a later top-level one must not shadow it, and a caller
    /// that already holds a declaration site (a candidate's `name_range`) gets
    /// exactly that declaration. [`members_of`](Self::members_of) on the result
    /// is the projection's own member walk, so the caller shares every branch of
    /// it instead of re-implementing one.
    pub fn declaration_at(
        &self,
        module: &Arc<LoadedModule>,
        name_range: TextRange,
    ) -> Option<SurfaceDecl> {
        let text = self.module_text_of(module.clone())?;
        let path = find_path_by_name_range(&text, name_range)?;
        let item = text.item_at(&path)?;
        Some(self.decl_of_item(&text, &path, item))
    }

    /// The declaration a **single-segment** `name` binds in `module`: a
    /// declaration of the module itself, then one of its import bindings, then
    /// the ambient surface.
    fn resolve_head_in(&self, module: &Arc<LoadedModule>, name: &str) -> Option<SurfaceDecl> {
        if let Some(decl) = self.module_decl_or_import(module, name) {
            return Some(decl);
        }
        let resolved = self.graph.resolve_ambient(name)?;
        self.decl_of_resolved(&resolved)
    }

    /// [`resolve_name_in`](Self::resolve_name_in) as a **group**: a name the
    /// module itself declares, or one of its import bindings, is one
    /// declaration; an ambient name is *every* published declaration site of
    /// it, in the resolution layer's order. A dotted name walks every site at
    /// each segment, so merged namespaces remain merged below their head.
    /// ([`ModuleGraph::resolve_ambient_group`]), so declaration merging (two
    /// interfaces, a namespace plus a function, a class plus an interface) is
    /// visible instead of only the first site.
    ///
    /// An ambient name with no published site answers an empty list, exactly
    /// as [`resolve_name_in`](Self::resolve_name_in)'s `None` does.
    pub fn resolve_group_in(&self, module: &Arc<LoadedModule>, name: &str) -> Vec<SurfaceDecl> {
        let mut segments = name.split('.');
        let Some(head) = segments.next() else {
            return Vec::new();
        };
        let mut declarations = if let Some(decl) = self.module_decl_or_import(module, head) {
            // A declaration inside an ambient file participates in the global
            // declaration group; finding its local site first must not hide
            // the same name's sites in other ambient files. Project-local
            // declarations and imports still shadow the ambient group.
            if decl.module.path == module.path && self.graph.is_ambient_declaration(&module.path) {
                let group = self.ambient_group(head);
                if group.is_empty() { vec![decl] } else { group }
            } else {
                vec![decl]
            }
        } else {
            self.ambient_group(head)
        };
        for segment in segments {
            declarations = self.member_declarations(&declarations, segment);
            if declarations.is_empty() {
                break;
            }
        }
        declarations
    }

    /// Resolve one member of a structural type in the module where the type's
    /// written names have meaning. This continues a chain after the preceding
    /// member has already supplied its declared type.
    pub fn member_of_type(
        &self,
        written_in: &Arc<LoadedModule>,
        ty: &super::SurfaceType,
        member: &str,
    ) -> Option<super::SurfaceMember> {
        self.members_of_surface_type(written_in, ty)?
            .member(member)
            .cloned()
    }

    /// The declaration `name` binds in `module` itself, or the one its import
    /// binding resolves to. `None` leaves the ambient surface to the caller.
    ///
    /// The module's own search accepts only a **declaration** item: an `import`
    /// statement records the bound name too, and returning that statement would
    /// shadow the very binding it introduces.
    fn module_decl_or_import(&self, module: &Arc<LoadedModule>, name: &str) -> Option<SurfaceDecl> {
        let text = self.module_text_of(module.clone())?;
        if let Some(path) = find_path(&text, &|item| {
            item.name.as_deref() == Some(name) && declares_name(item.kind)
        }) {
            let item = text.item_at(&path)?;
            return Some(self.decl_of_item(&text, &path, item));
        }
        let binding = text
            .module
            .tree
            .imports
            .iter()
            .find(|binding| binding.binding == name)?;
        let resolved = self.graph.resolve_binding(&text.module, binding)?;
        self.decl_of_resolved(&resolved)
    }

    /// The members of `decl`'s type: a namespace's children, a
    /// class/struct/interface's own members plus its `extends` bases, an
    /// enum's members, or — for a value declaration — the members of the type
    /// its annotation names.
    pub fn members_of(&self, decl: &SurfaceDecl) -> MemberSurface {
        self.members_of_with_walk(decl, &HashMap::new(), &mut AliasWalk::default())
    }

    /// The union of every declaration site's members, preserving resolution
    /// order and merging same-named callable overloads. This is the public
    /// member surface of a declaration-merged name; [`members_of`](Self::members_of)
    /// deliberately remains the surface of one physical declaration.
    pub fn members_of_group(&self, declarations: &[SurfaceDecl]) -> MemberSurface {
        self.members_of_group_with_walk(declarations, &HashMap::new(), &mut AliasWalk::default())
    }

    /// The members a whole imported module publishes (`import * as ns`): every
    /// name its export table publishes, resolved through the same export ladder
    /// [`Self::members_of`] walks for a namespace declaration.
    ///
    /// A module is not a declaration, so this entry takes the loaded module
    /// instead of a [`SurfaceDecl`]. It is the read behind the semantic facade's
    /// [`module_members`](crate::analysis::semantics::Semantics::module_members).
    pub fn module_members(&self, module: &Arc<LoadedModule>) -> MemberSurface {
        let mut collector = MemberCollector::default();
        self.collect_module_members(module, &mut collector);
        collector.finish()
    }

    /// The members of the type `ty` denotes in `module`, with `ty`'s written
    /// type arguments substituted for the declaration's type parameters.
    ///
    /// This is the projection half of the expression walk
    /// ([`super::projection`]): after a call projects its declared return type
    /// (`TextAttribute`), this answers *that type's* members — its own and the
    /// ones it inherits — so the next `.member` is resolved semantically.
    ///
    /// The two **operator** types are folded here rather than at a caller, so
    /// every consumer of a projected type — the member completion list, the
    /// hover of a member, the next step of a chain — reads one member face:
    ///
    /// * a **union** (`function makeHolder(): Holder | OtherHolder`) answers the
    ///   members **every** constituent declares, each carrying the union of the
    ///   types its constituents declare for the name (the reference's
    ///   `box: Box | Other`). A name a constituent does not declare is no
    ///   member of the union at all (the reference reports `TS2339`), so it is
    ///   dropped instead of being answered from the constituents that do carry
    ///   it;
    /// * an **intersection** (`Holder & OtherHolder`) answers the union of its
    ///   constituents' members, exactly as a declaration-merged name does
    ///   ([`Self::members_of_group`]).
    ///
    /// Both read their constituents through this same entry, and a constituent
    /// this surface cannot resolve to a declaration makes the whole answer
    /// `None`: the readable constituents alone would be a partial list
    /// presented as the complete one. `None` for every other type that is no
    /// named type the module resolves, and for an empty operator type, which
    /// names no type at all.
    /// Internal expression steps borrow a completed immutable face instead of
    /// deep-cloning every unrelated member for each link of a chain.
    pub(crate) fn members_of_surface_type(
        &self,
        module: &Arc<LoadedModule>,
        ty: &SurfaceType,
    ) -> Option<Rc<MemberSurface>> {
        if let Some(ambient) = ambient_member_surface_type(ty) {
            return self.members_of_surface_type(module, &ambient);
        }
        let scope = self.root_type_scope(module, ty);
        if let Some(surface) = self
            .modules
            .types
            .borrow()
            .entries
            .get(&scope)
            .and_then(|entries| entries.get(ty))
        {
            return surface.clone();
        }
        let surface = self
            .members_of_surface_type_walk(module, ty, &mut AliasWalk::default())
            .map(Rc::new);
        self.modules
            .types
            .borrow_mut()
            .insert(scope, ty.clone(), surface.clone());
        surface
    }

    /// Reuse a completed named face only after the existing resolver proves
    /// the whole declaration group. No recursive walk or caller-dependent type
    /// argument is canonicalized. Limit identity bookkeeping independently of
    /// the retained member/root budgets; a larger group keeps the old context.
    fn root_type_scope(&self, module: &Arc<LoadedModule>, ty: &SurfaceType) -> RootTypeScope {
        let context = || RootTypeScope::Context(module.path.clone());
        let SurfaceType::Name { path, args } = ty else {
            return context();
        };
        if !args.is_empty()
            || path.is_empty()
            || (path.len() == 1 && INTRINSIC_TYPES.contains(&path[0].as_str()))
        {
            return context();
        }
        let Some(text) = self.module_text_of(module.clone()) else {
            return context();
        };
        let reference = TypeRef::Named {
            text: path.join("."),
            path: path.clone(),
        };
        let ResolvedType::Decls(declarations) = self.resolve_type_ref(&text, &reference) else {
            return context();
        };
        if declarations.is_empty() || declarations.len() > super::MAX_SHARED_ROOT_DECLARATIONS {
            return context();
        }
        RootTypeScope::Declarations(
            declarations
                .into_iter()
                .map(|decl| (decl.module.path.clone(), decl.path))
                .collect(),
        )
    }

    /// [`Self::members_of_surface_type`] with the alias path in hand: an alias
    /// constituent folds its right-hand side, and a name already on the path is
    /// a cycle rather than another hop.
    fn members_of_surface_type_walk(
        &self,
        module: &Arc<LoadedModule>,
        ty: &SurfaceType,
        walk: &mut AliasWalk,
    ) -> Option<MemberSurface> {
        match ty {
            SurfaceType::Union(constituents) => self.members_of_union(module, constituents, walk),
            SurfaceType::Intersection(constituents) => {
                self.members_of_intersection(module, constituents, walk)
            }
            _ => self.members_of_named_type(module, ty, walk),
        }
    }

    /// The members of one **named** type `ty` denotes in `module` — the
    /// single-constituent half of [`Self::members_of_surface_type`].
    ///
    /// `None` when `ty` is not a named type the module resolves: an intrinsic
    /// (`string`, `undefined`), an unmodelled type, an empty path.
    fn members_of_named_type(
        &self,
        module: &Arc<LoadedModule>,
        ty: &SurfaceType,
        walk: &mut AliasWalk,
    ) -> Option<MemberSurface> {
        let SurfaceType::Name { path, .. } = ty else {
            return None;
        };
        if path.is_empty() {
            return None;
        }
        let text = self.module_text_of(module.clone())?;
        let type_ref = TypeRef::Named {
            text: path.join("."),
            path: path.clone(),
        };
        let ResolvedType::Decls(declarations) = self.resolve_type_ref(&text, &type_ref) else {
            return None;
        };
        let parameters: Vec<String> = declarations
            .iter()
            .map(|declaration| self.decl_type_parameters(declaration))
            .find(|parameters| !parameters.is_empty())
            .unwrap_or_default()
            .into_iter()
            .map(String::from)
            .collect();
        let bindings = base_bindings(ty, &parameters, &HashMap::new());
        let mut surface = self.members_of_group_with_walk(&declarations, &bindings, walk);
        surface.allows_unlisted_keys |= matches!(path.as_slice(), [name] if name == "Object");
        Some(surface)
    }

    /// The member surface of a **union** type: one member per name **every**
    /// constituent declares, in the first constituent's declaration order, with
    /// the union of the types its constituents declare for the name — the
    /// reference's `box: Box | Other`, and its `(property) shared: string` when
    /// every constituent declares the same one.
    ///
    /// A member is **optional** when any constituent marks it optional (the
    /// reference's `box?: Option | undefined`), and **inherited** only when
    /// every constituent inherits it. A name a constituent does not declare is
    /// dropped — the union has no such property (the reference's `TS2339`), so
    /// answering it from the constituents that do declare it would present a
    /// partial face as the whole one.
    fn members_of_union(
        &self,
        module: &Arc<LoadedModule>,
        constituents: &[SurfaceType],
        walk: &mut AliasWalk,
    ) -> Option<MemberSurface> {
        let surfaces = self.constituent_members(module, constituents, walk)?;
        let mut merged = MemberCollector::default();
        for surface in &surfaces {
            merged.degrade_all(&surface.degraded);
            merged.has_index_signature |= surface.has_index_signature;
            merged.allows_unlisted_keys |= surface.allows_unlisted_keys;
        }
        let first = surfaces.first()?;
        for member in &first.members {
            let mut types: Vec<SurfaceType> = Vec::new();
            let mut signatures: Vec<SurfaceSignature> = Vec::new();
            let mut optional = false;
            let mut inherited = true;
            let mut every = true;
            // Whether **any** constituent declares this name as a value member:
            // the reference then states the member as a type (`member: number |
            // (() => number)`), in which order the constituents were written.
            let mut any_value = false;
            for surface in &surfaces {
                let Some(other) = surface
                    .members
                    .iter()
                    .find(|candidate| candidate.name == member.name)
                else {
                    every = false;
                    break;
                };
                push_type_once(&mut types, &other.ty);
                for signature in &other.signatures {
                    if !signatures.contains(signature) {
                        signatures.push(signature.clone());
                    }
                }
                optional |= other.optional;
                inherited &= other.inherited;
                any_value |= is_value_member(other.kind);
            }
            if !every {
                continue;
            }
            if merged.members.len() >= MAX_SURFACE_MEMBERS {
                merged.member_bound = true;
                break;
            }
            let mut unioned = member.clone();
            unioned.ty = match types.len() {
                0 => member.ty.clone(),
                1 => types.pop().expect("one constituent type"),
                _ => SurfaceType::Union(types),
            };
            // The reference states a member as a **type** (`name: Type`) when it
            // is a value on any constituent — `member: number | (() =>
            // number)` for a field on one and a method on the other, in either
            // declaration order — and keeps the **declaration spelling** when
            // every constituent declares it callable (`run(): number`). The
            // union's own answer therefore replaces the first constituent's
            // `name: Type` line in the folded case, while a uniformly callable
            // member keeps its signature label (the merged type still travels in
            // `ty`).
            if any_value || is_value_member(member.kind) {
                let written = render_operator_type(&unioned.ty);
                unioned.detail = if optional {
                    optional_value_detail(&member.name, &unioned.ty, &written)
                } else {
                    format!("{}: {}", member.name, written)
                };
            }
            // A name that is a **value** on any constituent is a property of the
            // union, not a method: the reference renders it `(property) …` in
            // either declaration order, and the folded member's kind is what the
            // hover headline and the completion kind read.
            if any_value {
                unioned.kind = ItemKind::Field;
            }
            unioned.signatures = signatures;
            unioned.optional = optional;
            unioned.inherited = inherited;
            merged.seen.insert(member.name.clone());
            merged.members.push(unioned);
        }
        Some(merged.finish())
    }

    /// The member surface of an **intersection** type: the union of its
    /// constituents' members, in written order, the first side's own declaration
    /// of a name winning — an intersection declares every member either side
    /// declares, and a same-named member on both sides is one member.
    ///
    /// A constituent that is no named type this surface resolves takes the whole
    /// answer to `None`, which keeps the function-type intersections this layer
    /// builds for an overload group ([`function_type`]) at their historical
    /// silence.
    fn members_of_intersection(
        &self,
        module: &Arc<LoadedModule>,
        constituents: &[SurfaceType],
        walk: &mut AliasWalk,
    ) -> Option<MemberSurface> {
        let surfaces = self.constituent_members(module, constituents, walk)?;
        let mut merged = MemberCollector::default();
        for surface in &surfaces {
            merged.degrade_all(&surface.degraded);
            merged.has_index_signature |= surface.has_index_signature;
            merged.allows_unlisted_keys |= surface.allows_unlisted_keys;
            for member in &surface.members {
                if merged.seen.contains(&member.name) {
                    continue;
                }
                if merged.members.len() >= MAX_SURFACE_MEMBERS {
                    merged.member_bound = true;
                    break;
                }
                merged.seen.insert(member.name.clone());
                merged.members.push(member.clone());
            }
        }
        Some(merged.finish())
    }

    /// The member surfaces of every constituent of a written `A | B` / `A & B`,
    /// in written order, or `None` when one of them is not a named type this
    /// module resolves — the all-or-nothing read both operators need, so a
    /// partial list is never handed back as the whole one.
    fn constituent_members(
        &self,
        module: &Arc<LoadedModule>,
        constituents: &[SurfaceType],
        walk: &mut AliasWalk,
    ) -> Option<Vec<MemberSurface>> {
        if constituents.is_empty() {
            return None;
        }
        constituents
            .iter()
            .map(|constituent| self.members_of_surface_type_walk(module, constituent, walk))
            .collect()
    }

    fn members_of_group_with(
        &self,
        declarations: &[SurfaceDecl],
        bindings: &HashMap<String, SurfaceType>,
    ) -> MemberSurface {
        self.members_of_group_with_walk(declarations, bindings, &mut AliasWalk::default())
    }

    /// [`Self::members_of_group_with`] with the alias path in hand, so a
    /// declaration-merged group that reaches an alias folds the aliased type
    /// rather than degrading.
    fn members_of_group_with_walk(
        &self,
        declarations: &[SurfaceDecl],
        bindings: &HashMap<String, SurfaceType>,
        walk: &mut AliasWalk,
    ) -> MemberSurface {
        let mut merged = MemberCollector::default();
        for declaration in declarations {
            let surface = self.members_of_with_walk(declaration, bindings, walk);
            merge_degraded(&mut merged.degraded, &surface.degraded);
            merged.has_index_signature |= surface.has_index_signature;
            merged.allows_unlisted_keys |= surface.allows_unlisted_keys;
            for member in surface.members {
                if let Some(existing) = merged
                    .members
                    .iter_mut()
                    .find(|existing| existing.name == member.name)
                {
                    for signature in member.signatures {
                        if !existing.signatures.contains(&signature) {
                            existing.signatures.push(signature);
                        }
                    }
                    existing.inherited &= member.inherited;
                    existing.optional &= member.optional;
                    continue;
                }
                if merged.members.len() >= MAX_SURFACE_MEMBERS {
                    merged.member_bound = true;
                    break;
                }
                merged.seen.insert(member.name.clone());
                merged.members.push(member);
            }
            if merged.member_bound {
                break;
            }
        }
        merged.finish()
    }

    /// [`members_of`](Self::members_of) with an initial type-parameter
    /// substitution: the members the declaration's own type parameters are bound
    /// to when the caller reached it through a generic reference
    /// (`TextAttribute extends CommonMethod<TextAttribute>`). A caller that
    /// resolves a plain declaration passes the empty map and every parameter
    /// stays unbound, exactly as before.
    ///
    /// Visible to the crate because the inference adapter
    /// ([`crate::analysis::sdk_types`]) reaches the same declaration through the
    /// **interned** reference: it holds the instantiation's arguments as
    /// [`TyId`](crate::analysis::ty::TyId)s, translates them into this layer's
    /// structured types, and reads the members here, so a directly referenced
    /// generic instantiation substitutes exactly as the heritage and annotation
    /// edges already did.
    pub(crate) fn members_of_with(
        &self,
        decl: &SurfaceDecl,
        bindings: &HashMap<String, SurfaceType>,
    ) -> MemberSurface {
        self.members_of_with_walk(decl, bindings, &mut AliasWalk::default())
    }

    /// [`Self::members_of_with`] with the alias path in hand.
    ///
    /// A `type` alias denotes the type its right-hand side writes, not a member
    /// owner of its own: its face is the **expanded** type's face, folded by the
    /// same [`Self::members_of_surface_type_walk`] every written union,
    /// intersection and named type goes through. A cycle or a chain past
    /// [`MAX_ALIAS_DEPTH`] keeps the historical fail-closed answer (an empty,
    /// degraded face), and a right-hand side that names no type this stage folds
    /// degrades as [`Degradation::UnresolvedType`].
    fn members_of_with_walk(
        &self,
        decl: &SurfaceDecl,
        bindings: &HashMap<String, SurfaceType>,
        walk: &mut AliasWalk,
    ) -> MemberSurface {
        if decl.kind == ItemKind::TypeAlias && !decl.module_surface {
            return self.members_of_alias(decl, bindings, walk);
        }
        let mut collector = MemberCollector::default();
        if decl.module_surface {
            self.collect_module_members(&decl.module, &mut collector);
            return collector.finish();
        }
        let Some(text) = self.module_text_of(decl.module.clone()) else {
            collector.degrade(Degradation::UnresolvedType);
            return collector.finish();
        };
        let Some(item) = text.item_at(&decl.path) else {
            collector.degrade(Degradation::UnresolvedType);
            return collector.finish();
        };
        let head = (decl.module.path.clone(), decl.name_range);
        collector.traversed.insert(head.clone());
        collector.visiting.push(head);
        let unbound = type_parameter_set(&text, item);
        self.collect(
            &text,
            item,
            &mut collector,
            0,
            TypeScope {
                unbound: &unbound,
                bindings,
            },
            false,
        );
        collector.visiting.pop();
        collector.finish()
    }

    /// The member face of one `type` alias: the aliased type's face, read
    /// through the same operator fold every written union/intersection uses.
    ///
    /// The alias's own declaration site is pushed on `walk` for the duration of
    /// the read, so an alias reached again before it returns is a cycle
    /// ([`Degradation::HeritageCycle`]) and a chain longer than
    /// [`MAX_ALIAS_DEPTH`] is [`Degradation::TraversalBound`]; both keep the
    /// face empty and incomplete instead of guessing a subset. A right-hand side
    /// this stage cannot fold (an intrinsic union, an object type literal, a
    /// generic alias's unbound parameter) is [`Degradation::UnresolvedType`].
    fn members_of_alias(
        &self,
        decl: &SurfaceDecl,
        bindings: &HashMap<String, SurfaceType>,
        walk: &mut AliasWalk,
    ) -> MemberSurface {
        let mut collector = MemberCollector::default();
        let site = (decl.module.path.clone(), decl.name_range);
        if walk.open.contains(&site) {
            collector.degrade(Degradation::HeritageCycle);
            return collector.finish();
        }
        if walk.open.len() >= MAX_ALIAS_DEPTH {
            collector.degrade(Degradation::TraversalBound);
            return collector.finish();
        }
        walk.open.push(site);
        let (ty, scope) = self.scoped_alias_type(decl);
        if let SurfaceType::Object(members) = &ty {
            let surface = self.members_of_object_type(decl, members, bindings);
            walk.open.pop();
            return surface;
        }
        let expanded =
            self.members_of_surface_type_walk(&scope, &substitute_type(&ty, bindings), walk);
        walk.open.pop();
        expanded.unwrap_or_else(|| {
            collector.degrade(Degradation::UnresolvedType);
            collector.finish()
        })
    }

    /// The member face of an anonymous object type written by a type alias.
    ///
    /// `type Padding = { left?: Length; … }` is a common SDK shape. Its field
    /// declarations have source ranges and JSDoc even though they are not item
    /// tree entries, so synthesize only the member identity from the alias's
    /// own source tokens and let the normal annotation store read the field's
    /// leading documentation.
    fn members_of_object_type(
        &self,
        decl: &SurfaceDecl,
        members: &[SurfaceMemberShape],
        bindings: &HashMap<String, SurfaceType>,
    ) -> MemberSurface {
        let Some(text) = self.module_text_of(decl.module.clone()) else {
            return MemberSurface {
                members: Vec::new(),
                has_index_signature: false,
                allows_unlisted_keys: false,
                complete: false,
                degraded: vec![Degradation::UnresolvedType],
            };
        };
        let ranges = object_type_member_ranges(&text, decl);
        let mut out = MemberCollector::default();
        for (index, shape) in members.iter().enumerate() {
            let Some(range) = ranges.get(index).copied() else {
                out.degrade(Degradation::UnresolvedType);
                continue;
            };
            let signature = if shape.method {
                let Some(signature) =
                    object_type_method_signature(&text, decl, range, shape.optional, bindings)
                else {
                    out.degrade(Degradation::UnresolvedType);
                    continue;
                };
                Some(signature)
            } else {
                None
            };
            let (kind, detail, signatures, ty) = signature.map_or_else(
                || {
                    let ty = substitute_type(&shape.ty, bindings);
                    let display = render_surface_type(&ty);
                    let detail = if shape.optional {
                        optional_value_detail(&shape.name, &ty, &display)
                    } else {
                        format!("{}: {display}", shape.name)
                    };
                    (ItemKind::Field, detail, Vec::new(), ty)
                },
                |signature| {
                    let ty = function_type(std::slice::from_ref(&signature));
                    (
                        ItemKind::Function,
                        signature.label.clone(),
                        vec![signature],
                        ty,
                    )
                },
            );
            let member_decl = SurfaceDecl {
                module: decl.module.clone(),
                name: Some(shape.name.clone()),
                kind,
                name_range: range,
                range,
                body_range: None,
                is_abstract: false,
                headline: detail.clone(),
                module_surface: false,
                parent_name_range: Some(decl.name_range),
                path: decl.path.clone(),
                parent: decl.path.clone(),
            };
            out.seen.insert(shape.name.clone());
            out.members.push(SurfaceMember {
                name: shape.name.clone(),
                kind,
                owner: None,
                detail: detail.clone(),
                completion_detail: detail,
                signatures,
                declaration: member_decl,
                inherited: false,
                optional: shape.optional,
                ty,
            });
        }
        out.finish()
    }

    /// Expand a **top-level alias chain** in `ty`, returning the expanded
    /// expression and the module its names resolve in.
    ///
    /// This is the projection half of the alias rule: the member face answers
    /// the expanded type ([`Self::members_of_alias`]), and the projected type a
    /// consumer holds — the hover operator gate's input, the next chain step —
    /// must be that same expanded expression, or the two would disagree about
    /// what the receiver denotes.
    ///
    /// `None` when nothing was expanded, and for every chain this layer refuses
    /// to finish: a declaration site already on the path (a cycle), a chain past
    /// [`MAX_ALIAS_DEPTH`], a generic alias (its parameters would need a
    /// substitution this reader does not build, the same refusal
    /// `analysis::sdk_types` makes), an alias group that is not exactly one
    /// declaration, and a right-hand side that still names an alias when a
    /// visitor refuses. The caller then keeps the **written** type, which is the
    /// pre-expansion answer, and the member fold reports the refusal through its
    /// own degradation.
    pub(super) fn expand_alias_type(
        &self,
        module: &Arc<LoadedModule>,
        ty: &SurfaceType,
    ) -> Option<(SurfaceType, Arc<LoadedModule>)> {
        let mut current = ty.clone();
        let mut scope = module.clone();
        let mut open: Vec<(PathBuf, TextRange)> = Vec::new();
        let mut expanded = false;
        while let SurfaceType::Name { path, args } = &current {
            if path.is_empty() || !args.is_empty() {
                break;
            }
            let declarations = self.resolve_group_in(&scope, &path.join("."));
            let [declaration] = declarations.as_slice() else {
                break;
            };
            if declaration.kind != ItemKind::TypeAlias {
                break;
            }
            if !self.decl_type_parameters(declaration).is_empty() {
                return None;
            }
            let site = (declaration.module.path.clone(), declaration.name_range);
            if open.contains(&site) || open.len() >= MAX_ALIAS_DEPTH {
                return None;
            }
            open.push(site);
            (current, scope) = self.scoped_alias_type(declaration);
            expanded = true;
        }
        expanded.then_some((current, scope))
    }

    /// The member of `decl` spelling `name`, if the type declares one.
    pub fn member_of(&self, decl: &SurfaceDecl, name: &str) -> Option<SurfaceMember> {
        self.members_of(decl).member(name).cloned()
    }

    /// The merged member `name` from every declaration site. Its identity is
    /// the first site in resolution order (the deterministic definition/hover
    /// target), while callable signatures are the union of every site.
    pub fn member_of_group(
        &self,
        declarations: &[SurfaceDecl],
        name: &str,
    ) -> Option<SurfaceMember> {
        self.members_of_group(declarations).member(name).cloned()
    }

    /// The base types `decl` names in its `extends` clause, in source order,
    /// read structurally: `Name` for a resolvable (possibly qualified or
    /// generic) base, and any other shape verbatim. Empty for a declaration
    /// that extends nothing and for a whole-module surface.
    pub fn bases_of(&self, decl: &SurfaceDecl) -> Vec<SurfaceType> {
        if decl.module_surface {
            return Vec::new();
        }
        let Some(text) = self.module_text_of(decl.module.clone()) else {
            return Vec::new();
        };
        let Some(item) = text.item_at(&decl.path) else {
            return Vec::new();
        };
        let unbound = type_parameter_set(&text, item);
        heritage_slices(&text, item)
            .iter()
            .map(|base| read_surface_type(base, &unbound))
            .collect()
    }

    /// Every heritage entry `decl` names, `extends` and `implements` alike, in
    /// source order, read structurally like [`bases_of`](Self::bases_of).
    ///
    /// The implementation query follows both relations; member inheritance
    /// reads only the `extends` half. Empty for a declaration with no heritage
    /// clause and for a whole-module surface.
    pub fn heritage_of(&self, decl: &SurfaceDecl) -> Vec<HeritageBase> {
        if decl.module_surface {
            return Vec::new();
        }
        let Some(text) = self.module_text_of(decl.module.clone()) else {
            return Vec::new();
        };
        let Some(item) = text.item_at(&decl.path) else {
            return Vec::new();
        };
        let unbound = type_parameter_set(&text, item);
        heritage_slices_with_relation(&text, item)
            .iter()
            .map(|(implements, base)| HeritageBase {
                implements: *implements,
                written: read_surface_type(base, &unbound),
            })
            .collect()
    }

    /// The type-parameter names `decl` declares, in source order
    /// (`class C<T, U>` → `["T", "U"]`). Empty for a declaration that declares
    /// none and for a whole-module surface.
    pub fn decl_type_parameters(&self, decl: &SurfaceDecl) -> Vec<Box<str>> {
        if decl.module_surface {
            return Vec::new();
        }
        let Some(text) = self.module_text_of(decl.module.clone()) else {
            return Vec::new();
        };
        let Some(item) = text.item_at(&decl.path) else {
            return Vec::new();
        };
        type_parameters_of(&text, item)
            .into_iter()
            .map(String::into_boxed_str)
            .collect()
    }

    /// The structured type a resolved declaration **denotes**: a `type` alias's
    /// aliased type, or — for a value declaration — the function type its call
    /// signatures denote, the type its annotation names, or its own declared
    /// name. The one reading of a declaration's denoted type, used by the
    /// inference adapter.
    ///
    /// A `type` alias is read through the surface's one type reader
    /// ([`read_surface_type`]) from its own right-hand side
    /// ([`alias_rhs_slice`]), with the alias's type-parameter names left unbound
    /// (`SurfaceType::Parameter`) exactly as a member annotation of the same
    /// expression reads. The alias's declared **name** never stands in for its
    /// right-hand side: a caller that teaches a relation about aliases needs the
    /// aliased type, while a caller that must not guess still gets
    /// [`SurfaceType::Missing`] for a declaration the module cannot locate — not
    /// a name that resolves straight back to the same declaration.
    pub fn value_type(&self, decl: &SurfaceDecl) -> SurfaceType {
        if decl.kind == ItemKind::TypeAlias {
            return self.alias_type(decl);
        }
        let signatures = self
            .call_signatures_of_decl(decl)
            .map_or_else(Vec::new, |surface| surface.signatures);
        self.decl_surface_type(decl, &signatures)
    }

    /// Read one annotation's source text through the same structural type
    /// reader the declaration surface uses.
    pub(crate) fn type_from_text(&self, text: &str) -> SurfaceType {
        read_surface_type(text, &HashSet::new())
    }

    /// The type a `type` alias denotes, with a module-qualified
    /// `import('...').Name` right-hand side resolved into the **declaring**
    /// module: the returned [`SurfaceType::Name`] names the real export and the
    /// module is the one that declares it, so members are looked up on the
    /// declaration rather than on the local alias name.
    ///
    /// Every other alias — including one whose import-type hop is unreadable —
    /// keeps [`Self::alias_type`]'s answer in the alias's own module; the
    /// caller sees [`SurfaceType::Opaque`] instead of a fabricated name.
    pub(crate) fn scoped_alias_type(&self, decl: &SurfaceDecl) -> (SurfaceType, Arc<LoadedModule>) {
        let ty = self.alias_type(decl);
        if let SurfaceType::Opaque(rhs) = &ty
            && let Some((specifier, export, args)) =
                super::type_parser::import_type_alias_application(rhs).or_else(|| {
                    import_type_alias(rhs)
                        .map(|(specifier, export)| (specifier, export, Vec::new()))
                })
            && let Some((name, module)) = self.imported_alias_target(decl, specifier, export)
        {
            return (
                SurfaceType::Name {
                    path: vec![name],
                    args,
                },
                module,
            );
        }
        (ty, decl.module.clone())
    }

    /// Resolve an `import('specifier').export` alias from `alias`'s module to
    /// the declaring name and module. `None` unless the specifier resolves, the
    /// export resolves to a **type-space** declaration, and re-resolving that
    /// name in its own module finds the same declaration — a hop that lands on
    /// a different (re-exported) binding is not an identity this layer may
    /// claim.
    fn imported_alias_target(
        &self,
        alias: &SurfaceDecl,
        specifier: &str,
        export: &str,
    ) -> Option<(String, Arc<LoadedModule>)> {
        let path = self
            .graph
            .resolve_specifier(&alias.module, specifier, alias.range)
            .or_else(|| {
                relative_declaration_target_candidates(&alias.module.path, specifier)
                    .into_iter()
                    .find(|candidate| self.graph.load(candidate).is_some())
            })?;
        let resolved = self.graph.resolve_export(&path, export)?;
        let target = self.decl_of_resolved(&resolved)?;
        if !SymbolSpaces::for_kind(target.kind).contains(SymbolSpaces::TYPE) {
            return None;
        }
        let local = target.name.as_deref()?;
        let first = self
            .resolve_group_in(&target.module, local)
            .into_iter()
            .next()?;
        (first.module.path == target.module.path && first.name_range == target.name_range)
            .then(|| (local.to_owned(), target.module.clone()))
    }

    /// The type expression a `type` alias declaration aliases, read through the
    /// surface's one reader. [`SurfaceType::Missing`] — never a fabricated
    /// name — for a declaration the module cannot locate, one whose
    /// right-hand side the parser did not record, and an empty expression.
    fn alias_type(&self, decl: &SurfaceDecl) -> SurfaceType {
        if decl.module_surface {
            return SurfaceType::Missing;
        }
        let Some(text) = self.module_text_of(decl.module.clone()) else {
            return SurfaceType::Missing;
        };
        let Some(item) = text.item_at(&decl.path) else {
            return SurfaceType::Missing;
        };
        let Some(rhs) = alias_rhs_slice(&text, item) else {
            return SurfaceType::Missing;
        };
        read_surface_type(&rhs, &type_parameter_set(&text, item))
    }

    /// The leading documentation bound to a resolved declaration, extracted
    /// from the declaration file's own text at the declaration's own span.
    ///
    /// This is the declaration-bound documentation model
    /// ([`super::docs`]): a caller that holds a [`SurfaceDecl`] — or a
    /// [`SurfaceMember`]'s own `declaration` — reads the same [`Doc`] whatever
    /// feature asked (hover, completion resolve, signature help). `None` for a
    /// declaration with no leading JSDoc, for a whole-module surface, and for
    /// a declaration whose text the surface cannot read.
    pub fn decl_docs(&self, decl: &SurfaceDecl) -> Option<Doc> {
        if decl.module_surface {
            return None;
        }
        let facts = self.decl_annotations(decl)?;
        Doc::from_blocks(&facts.blocks)
    }

    /// The first declaration a **value** declaration's own annotation names:
    /// `declare const Text: TextInterface` answers the `TextInterface`
    /// declaration, whose leading documentation and call shape are the value's
    /// public surface. `None` for a non-value declaration, an unannotated one,
    /// an intrinsic annotation (`number`), and an annotation the module cannot
    /// resolve.
    pub fn value_type_decl(&self, decl: &SurfaceDecl) -> Option<SurfaceDecl> {
        if decl.module_surface
            || !matches!(
                decl.kind,
                ItemKind::Field | ItemKind::Const | ItemKind::Let | ItemKind::Var
            )
        {
            return None;
        }
        let text = self.module_text_of(decl.module.clone())?;
        let item = text.item_at(&decl.path)?;
        let annotation = annotation_slice(&text, item)?;
        let type_ref = classify_type(&annotation, &HashSet::new());
        match self.resolve_type_ref(&text, &type_ref) {
            ResolvedType::Decls(declarations) => declarations.into_iter().next(),
            ResolvedType::Intrinsic | ResolvedType::Unresolved => None,
        }
    }

    /// The declarations a value declaration's own **initializer call** returns,
    /// when it has no annotation to read.
    ///
    /// `const value = make()` is a common shape inference resolves through its
    /// nominal value environment; this reader is the surface half for the
    /// positions that environment cannot reach (a call target from another
    /// module whose result type the query file never named). Only a plain
    /// `callee(...)` initializer is read: the callee must resolve in the
    /// **declaring** module, and its first function declaration must carry a
    /// return annotation that resolves there. Every other shape answers empty
    /// or unresolved rather than guessing.
    pub fn initializer_call_return_declarations(&self, decl: &SurfaceDecl) -> Vec<SurfaceDecl> {
        if decl.module_surface
            || !matches!(
                decl.kind,
                ItemKind::Field | ItemKind::Const | ItemKind::Let | ItemKind::Var
            )
        {
            return Vec::new();
        }
        let Some(text) = self.module_text_of(decl.module.clone()) else {
            return Vec::new();
        };
        let Some(item) = text.item_at(&decl.path) else {
            return Vec::new();
        };
        let Some(slice) = text
            .text()
            .get(usize::from(item.range.start())..usize::from(item.range.end()))
        else {
            return Vec::new();
        };
        let Some(callee) = initializer_callee(slice) else {
            return Vec::new();
        };
        for function in self.resolve_group_in(&decl.module, callee) {
            if function.kind != ItemKind::Function {
                continue;
            }
            let SurfaceType::Function { ret, .. } = self.value_type(&function) else {
                continue;
            };
            let SurfaceType::Name { path, .. } = *ret else {
                continue;
            };
            let resolved: Vec<SurfaceDecl> = self
                .resolve_group_in(&function.module, &path.join("."))
                .into_iter()
                .filter(|resolved| {
                    !resolved.module_surface && is_type_declaration_kind(resolved.kind)
                })
                .collect();
            if !resolved.is_empty() {
                return resolved;
            }
        }
        Vec::new()
    }

    /// The member `member` of the receiver `receiver` names, both resolved in
    /// `module`.
    pub fn member_of_receiver(
        &self,
        module: &Arc<LoadedModule>,
        receiver: &str,
        member: &str,
    ) -> Option<SurfaceMember> {
        let declarations = self.resolve_group_in(module, receiver);
        self.member_of_group(&declarations, member)
    }

    /// Every call signature of the callable `callee` names in `module`: a
    /// function/method overload group, or the call signatures of the interface
    /// a value is annotated with.
    pub fn call_signatures(
        &self,
        module: &Arc<LoadedModule>,
        callee: &str,
    ) -> Option<SignatureSurface> {
        let declarations = self.resolve_group_in(module, callee);
        self.call_signatures_of_group(&declarations)
    }

    /// Every call signature of the member `member` of `receiver`, both
    /// resolved in `module` (`hilog.info(`).
    pub fn member_call_signatures(
        &self,
        module: &Arc<LoadedModule>,
        receiver: &str,
        member: &str,
    ) -> Option<SignatureSurface> {
        let declarations = self.resolve_group_in(module, receiver);
        let surface = self.members_of_group(&declarations);
        let resolved = surface.member(member)?;
        if resolved.signatures.is_empty() {
            return None;
        }
        Some(SignatureSurface {
            signatures: resolved.signatures.clone(),
            complete: surface.complete,
            degraded: surface.degraded,
        })
    }

    /// The declaration of each call signature
    /// [`call_signatures_of_decl`](Self::call_signatures_of_decl) renders, in
    /// the same order.
    ///
    /// The surface's signature list drops the per-overload declaration once it
    /// is rendered, but a consumer that decides **per overload** (signature
    /// help's availability marks, a call-site diagnostic) needs the declaration
    /// that produced each entry. This method follows the same traversal and
    /// returns the aligned declarations; a length mismatch is the caller's
    /// fail-closed signal, not something to guess around.
    pub fn call_signature_declarations(&self, decl: &SurfaceDecl) -> Vec<SurfaceDecl> {
        let Some(text) = self.module_text_of(decl.module.clone()) else {
            return Vec::new();
        };
        let Some(item) = text.item_at(&decl.path) else {
            return Vec::new();
        };
        match decl.kind {
            ItemKind::Function => {
                let container: &[Item] = if decl.parent.is_empty() {
                    text.items()
                } else {
                    text.item_at(&decl.parent)
                        .map_or(&[], |parent| parent.members.as_slice())
                };
                let unbound = type_parameter_set(&text, item);
                container
                    .iter()
                    .enumerate()
                    .filter(|(_, sibling)| {
                        sibling.kind == ItemKind::Function && sibling.name == decl.name
                    })
                    .filter_map(|(index, sibling)| {
                        self.render_callable(&text, sibling, &unbound, &HashMap::new())?;
                        let mut path = decl.parent.clone();
                        path.push(index);
                        Some(self.decl_of_item(&text, &path, sibling))
                    })
                    .collect()
            }
            ItemKind::Const | ItemKind::Let | ItemKind::Var | ItemKind::Field => {
                let Some(annotation) = annotation_slice(&text, item) else {
                    return Vec::new();
                };
                let type_ref = classify_type(&annotation, &HashSet::new());
                match self.resolve_type_ref(&text, &type_ref) {
                    ResolvedType::Decls(types) => types
                        .iter()
                        .flat_map(|typed| self.call_signature_declarations(typed))
                        .collect(),
                    _ => Vec::new(),
                }
            }
            ItemKind::Interface | ItemKind::Class | ItemKind::Struct => {
                let unbound = type_parameter_set(&text, item);
                item.members
                    .iter()
                    .enumerate()
                    .filter(|(_, member)| {
                        member.kind == ItemKind::Function && member.name.is_none()
                    })
                    .filter_map(|(index, member)| {
                        self.render_callable(&text, member, &unbound, &HashMap::new())?;
                        let mut path = decl.path.clone();
                        path.push(index);
                        Some(self.decl_of_item(&text, &path, member))
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// The declaration of each constructor signature
    /// [`constructor_signatures`](Self::constructor_signatures) renders.
    pub fn constructor_signature_declarations(
        &self,
        module: &Arc<LoadedModule>,
        name: &str,
    ) -> Vec<SurfaceDecl> {
        let mut declarations = Vec::new();
        for decl in self.resolve_group_in(module, name) {
            if !matches!(decl.kind, ItemKind::Class | ItemKind::Struct) {
                continue;
            }
            let Some(text) = self.module_text_of(decl.module.clone()) else {
                continue;
            };
            let Some(item) = text.item_at(&decl.path) else {
                continue;
            };
            let unbound = type_parameter_set(&text, item);
            for (index, member) in item.members.iter().enumerate() {
                if member.kind != ItemKind::Function
                    || member.name.as_deref() != Some("constructor")
                {
                    continue;
                }
                if self
                    .render_callable(&text, member, &unbound, &HashMap::new())
                    .is_none()
                {
                    continue;
                }
                let mut path = decl.path.clone();
                path.push(index);
                declarations.push(self.decl_of_item(&text, &path, member));
            }
        }
        declarations
    }

    /// The declared constructors of the class/struct `name` in `module`.
    /// `None` when the name resolves to no class or the class declares no
    /// constructor (no implicit constructor is invented).
    pub fn constructor_signatures(
        &self,
        module: &Arc<LoadedModule>,
        name: &str,
    ) -> Option<SignatureSurface> {
        let mut signatures = Vec::new();
        for decl in self.resolve_group_in(module, name) {
            if !matches!(decl.kind, ItemKind::Class | ItemKind::Struct) {
                continue;
            }
            let text = self.module_text_of(decl.module.clone())?;
            let item = text.item_at(&decl.path)?;
            for member in &item.members {
                if member.kind == ItemKind::Function
                    && member.name.as_deref() == Some("constructor")
                {
                    let unbound = type_parameter_set(&text, item);
                    if let Some(signature) =
                        self.render_callable(&text, member, &unbound, &HashMap::new())
                        && !signatures.contains(&signature)
                    {
                        signatures.push(signature);
                    }
                }
            }
        }
        (!signatures.is_empty()).then(|| SignatureSurface {
            signatures,
            complete: true,
            degraded: Vec::new(),
        })
    }

    /// The members of the type the **call result** of `callee` has:
    /// `Text('x').` resolves `Text` to its annotated interface, that
    /// interface's call signature's return type to `TextAttribute`, and
    /// answers `TextAttribute`'s members. Also handles `new X().` for a class
    /// `X`. `None` when nothing on the chain resolves — the honest "no
    /// members" answer.
    pub fn call_result_members(
        &self,
        module: &Arc<LoadedModule>,
        callee: &str,
    ) -> Option<MemberSurface> {
        let declarations = self.resolve_group_in(module, callee);
        let decl = declarations.first()?;
        let text = self.module_text_of(decl.module.clone())?;
        let mut degraded = Vec::new();
        if let Some(signatures) = self.call_signatures_of_group(&declarations) {
            merge_degraded(&mut degraded, &signatures.degraded);
            for signature in &signatures.signatures {
                let Some(return_text) = &signature.return_type else {
                    continue;
                };
                let type_ref = classify_type(return_text, &HashSet::new());
                if let ResolvedType::Decls(returned) = self.resolve_type_ref(&text, &type_ref) {
                    // A generic return type (`unwrap(): Promise<T>`) supplies its
                    // own arguments: substitute them before walking the
                    // declaration's members, so the surface shows `Promise<string>`
                    // rather than a bare parameter.
                    let written = read_surface_type(return_text, &HashSet::new());
                    let parameters: Vec<String> = returned
                        .iter()
                        .map(|declaration| self.decl_type_parameters(declaration))
                        .find(|parameters| !parameters.is_empty())
                        .unwrap_or_default()
                        .into_iter()
                        .map(String::from)
                        .collect();
                    let return_bindings = base_bindings(&written, &parameters, &HashMap::new());
                    let mut surface = self.members_of_group_with(&returned, &return_bindings);
                    merge_degraded(&mut degraded, &surface.degraded);
                    surface.degraded = degraded;
                    surface.complete = surface.degraded.is_empty();
                    return Some(surface);
                }
                if matches!(type_ref, TypeRef::Parameter) {
                    push_degraded(&mut degraded, Degradation::TypeParameter);
                }
            }
        }
        if declarations
            .iter()
            .any(|decl| matches!(decl.kind, ItemKind::Class | ItemKind::Struct))
        {
            let mut surface = self.members_of_group(&declarations);
            merge_degraded(&mut degraded, &surface.degraded);
            surface.degraded = degraded;
            surface.complete = surface.degraded.is_empty();
            return Some(surface);
        }
        None
    }

    /// Every physical declaration reached through a member of a merged group,
    /// deduplicated by source identity while preserving resolution order.
    fn member_declarations(&self, declarations: &[SurfaceDecl], name: &str) -> Vec<SurfaceDecl> {
        let mut resolved = Vec::new();
        let mut seen = HashSet::new();
        for declaration in declarations {
            for member in self
                .members_of(declaration)
                .members
                .into_iter()
                .filter(|member| member.name == name)
            {
                let identity = (
                    member.declaration.module.path.clone(),
                    member.declaration.name_range,
                );
                if seen.insert(identity) {
                    resolved.push(member.declaration);
                }
            }
        }
        resolved
    }

    // ------------------------------------------------------------ internals

    /// The parsed module for `module`, memoized per request.
    ///
    /// This is a query-side read: the module's text is already published (the
    /// graph loaded it), so it goes through the query parse entries
    /// ([`file_id_for_path`](AnalysisSnapshot::file_id_for_path) +
    /// [`parse_id`](AnalysisSnapshot::parse_id)) and never through the loading
    /// entry's provider fallback.
    fn module_text_of(&self, module: Arc<LoadedModule>) -> Option<Rc<ModuleText>> {
        let key = module.path.clone();
        if let Some(cached) = self.modules.modules.borrow().get(&key) {
            return cached.clone();
        }
        let built = self
            .snapshot
            .file_id_for_path(&module.path)
            .and_then(|file_id| self.snapshot.parse_id(file_id))
            .map(|parsed| {
                // The split token stream ([`type_tokens`]): `>>`/`>>>` become
                // one `>` each, so every depth-tracking reader below (the
                // annotation/return/parameter slices, the heritage and
                // type-parameter recorders) closes a nested type-argument list
                // correctly instead of running past its `;`.
                let tokens = self.snapshot.semantic_cache().surface_tokens(
                    &parsed,
                    self.snapshot.cancelled(),
                    || type_tokens(module.document.text()).into(),
                );
                Rc::new(ModuleText {
                    module,
                    parsed,
                    tokens,
                })
            });
        self.modules.modules.borrow_mut().insert(key, built.clone());
        built
    }

    /// The surface declaration a **resolved** declaration names.
    ///
    /// It is the conversion the projection itself uses once a name has been
    /// resolved through the graph's ladder, so a caller that resolved a name
    /// outside this module — the persistent index does, through
    /// [`ModuleGraph::resolve_export`](crate::analysis::ModuleGraph::resolve_export)
    /// — reads the same members the live path reads. It carries the
    /// module-surface shape for a target module (`export * as ns from '…'`,
    /// whose resolved declaration is the module object) and the declaring item
    /// otherwise.
    pub fn declaration_of(&self, resolved: &ResolvedDeclaration) -> Option<SurfaceDecl> {
        self.decl_of_resolved(resolved)
    }

    fn decl_of_resolved(&self, resolved: &ResolvedDeclaration) -> Option<SurfaceDecl> {
        let text = self.module_text_of(resolved.file.clone())?;
        if resolved.module_target {
            return Some(SurfaceDecl {
                module: text.module.clone(),
                name: None,
                kind: ItemKind::Namespace,
                name_range: TextRange::empty(resolved.name_range.start()),
                range: TextRange::empty(resolved.name_range.start()),
                body_range: None,
                is_abstract: true,
                headline: "module".to_string(),
                module_surface: true,
                parent_name_range: None,
                path: Vec::new(),
                parent: Vec::new(),
            });
        }
        let path = find_path_by_name_range(&text, resolved.name_range).or_else(|| {
            find_path(&text, &|item| {
                item.name.is_none() && item.range.start() == resolved.name_range.start()
            })
        })?;
        let item = text.item_at(&path)?;
        Some(self.decl_of_item(&text, &path, item))
    }

    fn decl_of_item(&self, text: &Rc<ModuleText>, path: &[usize], item: &Item) -> SurfaceDecl {
        let parent = path.split_last().and_then(|(_, rest)| text.item_at(rest));
        SurfaceDecl {
            module: text.module.clone(),
            name: item.name.clone(),
            kind: item.kind,
            name_range: item
                .name_range
                .unwrap_or_else(|| TextRange::empty(item.range.start())),
            range: item.range,
            body_range: item.body_range,
            is_abstract: declaration_is_abstract(text.text(), item),
            headline: render_headline(text, item),
            module_surface: false,
            parent_name_range: parent.and_then(|parent| parent.name_range),
            path: path.to_vec(),
            parent: path[..path.len().saturating_sub(1)].to_vec(),
        }
    }

    /// One member surface, in source order: the declaration's own members,
    /// then its `extends` bases breadth-first, deduplicated by name.
    ///
    /// `bindings` maps the declaration's own unbound type-parameter names to the
    /// concrete types a generic reference supplied, so an inherited member's
    /// declared type renders with its arguments substituted
    /// (`Child extends Base<string>` gives `value: string`, `run(input: string):
    /// Promise<string>`). Both callers that reach a declaration through a
    /// reference — the heritage walk and a value annotation — build the map from
    /// the written arguments; every other entry point passes it empty and the
    /// parameter keeps its `unknown`/verbatim display.
    fn collect(
        &self,
        text: &Rc<ModuleText>,
        item: &Item,
        out: &mut MemberCollector,
        depth: usize,
        scope: TypeScope<'_>,
        inherited: bool,
    ) {
        match item.kind {
            ItemKind::Class | ItemKind::Struct | ItemKind::Interface => {
                self.own_members(text, item, out, scope, inherited);
                let mut bases = heritage_slices(text, item);
                if bases.is_empty()
                    && item.kind == ItemKind::Struct
                    && let Some(base) = Self::component_base(item)
                {
                    bases.push(base.to_string());
                }
                if bases.is_empty() {
                    return;
                }
                if depth >= MAX_HERITAGE_DEPTH {
                    out.depth_bound = true;
                    return;
                }
                for base in bases {
                    let written = read_surface_type(&base, scope.unbound);
                    let type_ref = classify_type(&base, scope.unbound);
                    match self.resolve_type_ref(text, &type_ref) {
                        ResolvedType::Decls(base_declarations) => {
                            for base_decl in base_declarations {
                                self.collect_reference(
                                    &base_decl,
                                    out,
                                    ReferenceEdge {
                                        written: &written,
                                        depth,
                                        scope,
                                        inherited: true,
                                        unresolved: Degradation::UnresolvedBase,
                                    },
                                );
                                if out.member_bound {
                                    return;
                                }
                            }
                        }
                        ResolvedType::Intrinsic | ResolvedType::Unresolved => {
                            out.degrade(Degradation::UnresolvedBase)
                        }
                    }
                }
            }
            ItemKind::Namespace | ItemKind::Enum => {
                self.own_members(text, item, out, scope, inherited)
            }
            ItemKind::Const | ItemKind::Let | ItemKind::Var | ItemKind::Field => {
                let literal = object_literal_of(item);
                match annotation_slice(text, item) {
                    Some(annotation) => {
                        let written = read_surface_type(&annotation, scope.unbound);
                        let type_ref = classify_type(&annotation, scope.unbound);
                        match self.resolve_type_ref(text, &type_ref) {
                            ResolvedType::Decls(typed_declarations) => {
                                for typed in typed_declarations {
                                    self.collect_reference(
                                        &typed,
                                        out,
                                        ReferenceEdge {
                                            written: &written,
                                            depth,
                                            scope,
                                            inherited,
                                            unresolved: Degradation::UnresolvedType,
                                        },
                                    );
                                    if out.member_bound {
                                        return;
                                    }
                                }
                            }
                            ResolvedType::Intrinsic => {}
                            ResolvedType::Unresolved => match type_ref {
                                TypeRef::Parameter => out.degrade(Degradation::TypeParameter),
                                _ => out.degrade(Degradation::UnresolvedType),
                            },
                        }
                    }
                    // A declarator whose initializer is an object literal is
                    // not an unresolved type: its methods are the value's
                    // declared members (below).
                    None if literal.is_none() => out.degrade(Degradation::UnresolvedType),
                    None => {}
                }
                // The value's own **object-literal initializer**
                // (`const f = { make(): Box { … } }`): its named methods are
                // members of the value, read on the same `ItemKind::Function`
                // path a class body's methods take, so the
                // expression projection reaches `f.make` for an object-literal
                // receiver exactly as it reaches a class method's receiver.
                // The literal's *property values* stay unread — this layer
                // models no structural type for them, and answering one would
                // be a guess rather than a declaration.
                if let Some(literal) = literal {
                    self.own_members(text, literal, out, scope, inherited);
                }
            }
            // A type alias has no outline members: this walk enumerates
            // *members*, and an alias declares none. Its aliased **type** is a
            // separate question, answered by [`SdkSurface::value_type`] from the
            // alias's own right-hand side; expanding that type here would mix
            // the member face with the type face.
            ItemKind::TypeAlias => out.degrade(Degradation::UnresolvedType),
            _ => {}
        }
    }

    /// The SDK base an ArkUI component struct receives from its language
    /// decorator. ArkTS source structs do not spell this inheritance, but the
    /// SDK publishes both component bases as ordinary declaration-driven
    /// classes.
    fn component_base(item: &Item) -> Option<&'static str> {
        if item.has_decorator("ComponentV2") {
            Some("CustomComponentV2")
        } else if item.has_decorator("Component") {
            Some("CustomComponent")
        } else {
            None
        }
    }

    /// Traverse one declaration reached through a named type reference. The
    /// caller supplies the degradation appropriate to the edge (heritage or
    /// value annotation); cycle, generic and bound handling is shared.
    fn collect_reference(
        &self,
        declaration: &SurfaceDecl,
        out: &mut MemberCollector,
        edge: ReferenceEdge<'_>,
    ) {
        if matches!(
            edge.written,
            SurfaceType::Name { path, args }
                if args.is_empty() && matches!(path.as_slice(), [name] if name == "Object")
        ) {
            out.allows_unlisted_keys = true;
        }
        let Some(text) = self.module_text_of(declaration.module.clone()) else {
            out.degrade(edge.unresolved);
            return;
        };
        let Some(item) = text.item_at(&declaration.path) else {
            out.degrade(edge.unresolved);
            return;
        };
        let key = (declaration.module.path.clone(), declaration.name_range);
        if out.visiting.contains(&key) {
            out.degrade(Degradation::HeritageCycle);
            return;
        }
        if !out.traversed.insert(key.clone()) {
            return;
        }
        if out.members.len() >= MAX_SURFACE_MEMBERS {
            out.member_bound = true;
            return;
        }
        let parameters = type_parameters_of(&text, item);
        if !parameters.is_empty() && written_arguments(edge.written).len() < parameters.len() {
            out.degrade(Degradation::GenericInstantiation);
        }
        let unbound: HashSet<String> = parameters.iter().cloned().collect();
        let bindings = base_bindings(edge.written, &parameters, edge.scope.bindings);
        out.visiting.push(key);
        self.collect(
            &text,
            item,
            out,
            edge.depth + 1,
            TypeScope {
                unbound: &unbound,
                bindings: &bindings,
            },
            edge.inherited,
        );
        out.visiting.pop();
    }

    /// The declaration's direct members, deduplicated by name in source order;
    /// same-named overloads merge into one member with all their signatures.
    ///
    /// `bindings` is [`collect`](Self::collect)'s substitution map, applied to
    /// every member's declared type and every signature's parameter/return
    /// types, so a member inherited from `Base<string>` renders `string` rather
    /// than the bare parameter `T`.
    fn own_members(
        &self,
        text: &Rc<ModuleText>,
        item: &Item,
        out: &mut MemberCollector,
        scope: TypeScope<'_>,
        inherited: bool,
    ) {
        let container_path = self.path_of(text, item);
        let container_names = qualified_names(text, &container_path);
        // The names the declaration declares **itself**. A namespace body's
        // `export { … }` row may name one of them as well, and the declaration
        // is the better answer, so the row is skipped for such a name. Only a
        // body that actually holds a row needs the set: a namespace without one
        // — and every class, struct, interface and literal, which cannot hold
        // one — keeps the empty set and allocates nothing.
        let has_rows = item.kind == ItemKind::Namespace
            && item
                .members
                .iter()
                .any(|member| member.kind == ItemKind::Export);
        let declared_names: HashSet<&str> = if has_rows {
            item.members
                .iter()
                .filter(|member| member.name.is_some() && include_member(item.kind, member.kind))
                .filter_map(|member| member.name.as_deref())
                .collect()
        } else {
            HashSet::new()
        };
        let mut generic_owner = None;
        for (index, member) in item.members.iter().enumerate() {
            if out.members.len() >= MAX_SURFACE_MEMBERS {
                out.member_bound = true;
                return;
            }
            if member.kind == ItemKind::Field && field_is_index_signature(text, member) {
                out.has_index_signature = true;
                continue;
            }
            // A namespace body's `export { … }` row declares nothing itself: it
            // makes the **enclosing file scope's** declarations members of the
            // namespace, which is how the SDK publishes `@ohos.file.fs` —
            // `declare namespace fileIo { export { File }; }` beside a top-level
            // `declare interface File`, reached as `fs.File` through the
            // module's `export default`. [`include_member`] offers no member for
            // the row (an `Export` row names no declaration), so its entries are
            // read off the row here and resolved by the entry's own local name
            // (the namespace body first, then the module's declarations and
            // import bindings).
            //
            // A row's entry has a **local** name and a possibly aliased
            // **published** name; the member the row contributes is the local
            // declaration under the published name, so the member keeps the
            // target declaration's kind and name token (`export { Local as
            // Alias }` answers `Alias` with `Local`'s identity). Only a local
            // name neither the namespace body nor the module resolves falls
            // back to the row itself, whose empty name token the semantic
            // facade refuses to publish as a member.
            if item.kind == ItemKind::Namespace && member.kind == ItemKind::Export {
                for (local, name) in export_row_entries(text, member) {
                    if declared_names.contains(name.as_str()) || out.seen.contains(&name) {
                        continue;
                    }
                    if out.members.len() >= MAX_SURFACE_MEMBERS {
                        out.member_bound = true;
                        return;
                    }
                    let declaration = self
                        .export_row_target(text, &container_path, &local)
                        .unwrap_or_else(|| {
                            self.decl_of_item(
                                text,
                                &{
                                    let mut path = container_path.clone();
                                    path.push(index);
                                    path
                                },
                                member,
                            )
                        });
                    let (detail, signatures) = self
                        .exported_callable_rendering(&declaration)
                        .unwrap_or_else(|| {
                            let detail = if declaration.kind == ItemKind::Function {
                                // A callable's detail is its signature label
                                // alone (hover prefixes `function `); its
                                // headline is not.
                                declaration.name.clone().unwrap_or_default()
                            } else {
                                declaration.headline.clone()
                            };
                            (detail, Vec::new())
                        });
                    let mut path = container_names.clone();
                    path.push(name.clone());
                    let ty = if signatures.is_empty() {
                        SurfaceType::Name {
                            path,
                            args: Vec::new(),
                        }
                    } else {
                        function_type(&signatures)
                    };
                    out.seen.insert(name.clone());
                    out.members.push(SurfaceMember {
                        name,
                        kind: declaration.kind,
                        owner: None,
                        detail: detail.clone(),
                        completion_detail: detail,
                        signatures,
                        declaration,
                        inherited,
                        optional: false,
                        ty,
                    });
                }
                continue;
            }
            let Some(name) = member.name.clone() else {
                continue;
            };
            if !include_member(item.kind, member.kind) || out.seen.contains(&name) {
                continue;
            }
            let mut signatures = Vec::new();
            if member.kind == ItemKind::Function {
                let own_unbound = type_parameter_set(text, member);
                let effective = if own_unbound.is_empty() {
                    scope.unbound
                } else {
                    &own_unbound
                };
                for sibling in &item.members[index..] {
                    if sibling.kind == ItemKind::Function
                        && sibling.name.as_deref() == Some(&name)
                        && let Some(signature) =
                            self.render_callable(text, sibling, effective, scope.bindings)
                    {
                        signatures.push(signature);
                    }
                }
            }
            let declared = match member.kind {
                ItemKind::Field | ItemKind::Const | ItemKind::Let | ItemKind::Var => {
                    let written = annotation_slice(text, member);
                    let raw = read_surface_type(written.as_deref().unwrap_or(""), scope.unbound);
                    Some((raw.clone(), substitute_type(&raw, scope.bindings)))
                }
                _ => None,
            };
            let optional = member_optional(text, member);
            let detail = match member.kind {
                ItemKind::Function => signatures.first().map_or_else(
                    || name.clone(),
                    |signature| {
                        if optional {
                            optional_callable_detail(&name, &signature.label)
                        } else {
                            signature.label.clone()
                        }
                    },
                ),
                ItemKind::Field | ItemKind::Const | ItemKind::Let | ItemKind::Var => {
                    let display = match &declared {
                        Some((raw, substituted)) if substituted != raw => {
                            render_surface_type(substituted)
                        }
                        _ => self.annotation_display(
                            text,
                            member,
                            scope.unbound,
                            out,
                            &container_path,
                        ),
                    };
                    match declared.as_ref() {
                        Some((_, substituted)) if optional => {
                            optional_value_detail(&name, substituted, &display)
                        }
                        None if optional => format!("{name}?: {display} | undefined"),
                        _ => format!("{name}: {display}"),
                    }
                }
                ItemKind::Namespace => format!("namespace {name}"),
                ItemKind::Class => format!("class {name}"),
                ItemKind::Struct => format!("struct {name}"),
                ItemKind::Interface => format!("interface {name}"),
                ItemKind::Enum => format!("enum {name}"),
                ItemKind::TypeAlias => format!("type {name}"),
                _ => name.clone(),
            };
            let completion_detail = match member.kind {
                ItemKind::Field | ItemKind::Const | ItemKind::Let | ItemKind::Var => {
                    let written =
                        annotation_slice(text, member).unwrap_or_else(|| "unknown".to_string());
                    let rendered = match &declared {
                        Some((raw, substituted)) if substituted != raw => {
                            render_surface_type(substituted)
                        }
                        _ => written,
                    };
                    if optional && !rendered.split('|').any(|part| part.trim() == "undefined") {
                        format!("{name}?: {rendered} | undefined")
                    } else if optional {
                        format!("{name}?: {rendered}")
                    } else {
                        format!("{name}: {rendered}")
                    }
                }
                _ => detail.clone(),
            };
            let ty = match member.kind {
                ItemKind::Function => function_type(&signatures),
                ItemKind::Field | ItemKind::Const | ItemKind::Let | ItemKind::Var => match declared
                {
                    Some((_, substituted)) => substituted,
                    None => SurfaceType::Missing,
                },
                ItemKind::EnumMember => SurfaceType::Name {
                    path: container_names.clone(),
                    args: Vec::new(),
                },
                _ => {
                    let mut path = container_names.clone();
                    path.push(name.clone());
                    SurfaceType::Name {
                        path,
                        args: Vec::new(),
                    }
                }
            };
            out.seen.insert(name.clone());
            let owns_generic_members = matches!(
                member.kind,
                ItemKind::Function
                    | ItemKind::Field
                    | ItemKind::Const
                    | ItemKind::Let
                    | ItemKind::Var
            );
            out.members.push(SurfaceMember {
                name,
                kind: member.kind,
                owner: (owns_generic_members && !scope.bindings.is_empty()).then(|| {
                    generic_owner
                        .get_or_insert_with(|| Arc::new(member_owner(text, item, scope)))
                        .clone()
                }),
                detail,
                completion_detail,
                signatures,
                declaration: self.decl_of_item(
                    text,
                    &{
                        let mut path = container_path.clone();
                        path.push(index);
                        path
                    },
                    member,
                ),
                inherited,
                optional,
                ty,
            });
        }
    }

    /// The declaration a namespace `export { … }` entry names, looked up by its
    /// **local** name through the lexical scope chain.
    ///
    /// TypeScript resolves the row in the namespace's own scope first, then in
    /// each **enclosing namespace** (nearest first) — a nested
    /// `export { Local as Alias }` must see the innermost visible `Local`, not a
    /// same-named declaration in an unrelated namespace — and only then in the
    /// module's top-level declarations and import bindings (the SDK's
    /// `declare namespace fileIo { export { File }; }` beside a top-level
    /// `declare interface File`).
    ///
    /// The module fallback deliberately searches **top-level** items and the
    /// import table only; [`Self::module_decl_or_import`]'s `find_path` walks
    /// every nested declaration in pre-order, which would let an unrelated
    /// namespace be reached before the enclosing one. `None` when no scope
    /// declares the local name; the caller then keeps the row itself, and the
    /// semantic facade refuses to publish that row as a member (it has no
    /// declaration identity).
    fn export_row_target(
        &self,
        text: &Rc<ModuleText>,
        container_path: &[usize],
        local: &str,
    ) -> Option<SurfaceDecl> {
        for depth in (1..=container_path.len()).rev() {
            let ancestor = &container_path[..depth];
            let Some(item) = text.item_at(ancestor) else {
                continue;
            };
            let Some(index) = item.members.iter().position(|member| {
                member.kind != ItemKind::Export
                    && member.name_range.is_some()
                    && member.name.as_deref() == Some(local)
                    && include_member(item.kind, member.kind)
            }) else {
                continue;
            };
            let member = &item.members[index];
            let mut path = ancestor.to_vec();
            path.push(index);
            return Some(self.decl_of_item(text, &path, member));
        }
        self.module_top_level_decl_or_import(text, local)
    }

    /// The module-scope declaration or import binding named `name`.
    ///
    /// Top-level declarations and the import table are the only module-scope
    /// bindings: a nested declaration is reached through its container, never
    /// from here, so a same-named declaration inside an unrelated namespace can
    /// never stand in for a module-level name (and a namespace chain is walked by
    /// [`Self::export_row_target`] itself).
    fn module_top_level_decl_or_import(
        &self,
        text: &Rc<ModuleText>,
        name: &str,
    ) -> Option<SurfaceDecl> {
        if let Some((index, item)) = text
            .items()
            .iter()
            .enumerate()
            .find(|(_, item)| item.name.as_deref() == Some(name) && declares_name(item.kind))
        {
            return Some(self.decl_of_item(text, &[index], item));
        }
        let binding = text
            .module
            .tree
            .imports
            .iter()
            .find(|binding| binding.binding == name)?;
        let resolved = self.graph.resolve_binding(&text.module, binding)?;
        self.decl_of_resolved(&resolved)
    }

    /// The `(detail, signatures)` a **re-exported callable** member carries:
    /// the same rendering a member declared by the namespace itself would get,
    /// read from the declaration's own module. `None` for a declaration that
    /// is not a callable this layer renders, whose detail is its headline.
    fn exported_callable_rendering(
        &self,
        declaration: &SurfaceDecl,
    ) -> Option<(String, Vec<SurfaceSignature>)> {
        if declaration.kind != ItemKind::Function {
            return None;
        }
        let text = self.module_text_of(declaration.module.clone())?;
        let item = text.item_at(&declaration.path)?;
        let unbound = type_parameter_set(&text, item);
        let signature = self.render_callable(&text, item, &unbound, &HashMap::new())?;
        let detail = signature.label.clone();
        Some((detail, vec![signature]))
    }

    /// The index path of `item` inside `text`, by span. Used only when a
    /// declaration's own path is not already known (`own_members`).
    fn path_of(&self, text: &ModuleText, item: &Item) -> Vec<usize> {
        find_path(text, &|candidate| candidate.range == item.range).unwrap_or_default()
    }

    /// The displayed type of a member's annotation: the declared text when it
    /// names a declaration or an intrinsic, `unknown` with the matching
    /// degradation otherwise.
    fn annotation_display(
        &self,
        text: &Rc<ModuleText>,
        item: &Item,
        unbound: &HashSet<String>,
        out: &mut MemberCollector,
        container_path: &[usize],
    ) -> String {
        let Some(annotation) = annotation_slice(text, item) else {
            out.degrade(Degradation::UnresolvedType);
            return "unknown".to_string();
        };
        let type_ref = classify_type(&annotation, unbound);
        match &type_ref {
            TypeRef::Named { text: written, .. } => {
                match self.resolve_annotation_type_ref(text, &type_ref, container_path) {
                    ResolvedType::Decls(declarations) => declarations
                        .first()
                        .filter(|declaration| declaration.kind == ItemKind::TypeAlias)
                        .map(|declaration| self.scoped_alias_type(declaration).0)
                        .filter(|aliased| {
                            !matches!(aliased, SurfaceType::Missing | SurfaceType::Opaque(_))
                        })
                        .map_or_else(|| written.clone(), |aliased| render_surface_type(&aliased)),
                    ResolvedType::Intrinsic => written.clone(),
                    ResolvedType::Unresolved => {
                        out.degrade(Degradation::UnresolvedType);
                        "unknown".to_string()
                    }
                }
            }
            TypeRef::Parameter => {
                out.degrade(Degradation::TypeParameter);
                "unknown".to_string()
            }
            TypeRef::Opaque {
                text: written,
                unbound: mentions,
            } => {
                if *mentions {
                    out.degrade(Degradation::TypeParameter);
                    "unknown".to_string()
                } else {
                    written.clone()
                }
            }
            TypeRef::Missing => {
                out.degrade(Degradation::UnresolvedType);
                "unknown".to_string()
            }
        }
    }

    /// Resolve a member annotation in the type-declaration scopes enclosing it.
    ///
    /// The innermost namespace or interface wins, then each enclosing namespace,
    /// and only then the module's top-level lookup. This is the context the SDK
    /// uses for aliases such as `type ProfileConnectionState =
    /// constant.ProfileConnectionState` beside the interface that reads it.
    fn resolve_annotation_type_ref(
        &self,
        text: &Rc<ModuleText>,
        type_ref: &TypeRef,
        container_path: &[usize],
    ) -> ResolvedType {
        let TypeRef::Named { path, .. } = type_ref else {
            return ResolvedType::Unresolved;
        };
        let [name] = path.as_slice() else {
            return self.resolve_type_ref(text, type_ref);
        };
        for depth in (1..=container_path.len()).rev() {
            let Some(container) = text.item_at(&container_path[..depth]) else {
                continue;
            };
            let Some(index) = container.members.iter().position(|member| {
                member.name.as_deref() == Some(name)
                    && SymbolSpaces::for_kind(member.kind).contains(SymbolSpaces::TYPE)
            }) else {
                continue;
            };
            let mut member_path = container_path[..depth].to_vec();
            member_path.push(index);
            let member = &container.members[index];
            return ResolvedType::Decls(vec![self.decl_of_item(text, &member_path, member)]);
        }
        self.resolve_type_ref(text, type_ref)
    }

    /// Resolve a classified type reference to the declaration it names.
    /// Dotted paths resolve segment by segment through member lookup.
    fn resolve_type_ref(&self, text: &Rc<ModuleText>, type_ref: &TypeRef) -> ResolvedType {
        let TypeRef::Named { path, .. } = type_ref else {
            return ResolvedType::Unresolved;
        };
        let Some(head) = path.first() else {
            return ResolvedType::Unresolved;
        };
        if path.len() == 1 && INTRINSIC_TYPES.contains(&head.as_str()) {
            return ResolvedType::Intrinsic;
        }
        let mut declarations = self.resolve_group_in(&text.module, &path.join("."));
        // A declaration-merged ambient group can pair a type with a same-named
        // value (`interface JSON` and `declare var JSON: JSON`). A type
        // reference names type or namespace declarations only; including the
        // value would project its annotation back to this same type
        // recursively.
        declarations.retain(|declaration| {
            let spaces = SymbolSpaces::for_kind(declaration.kind);
            spaces.contains(SymbolSpaces::TYPE) || spaces.contains(SymbolSpaces::NAMESPACE)
        });
        if declarations.is_empty() {
            return ResolvedType::Unresolved;
        }
        ResolvedType::Decls(declarations)
    }

    /// The call signatures a resolved declaration offers, if it is callable.
    ///
    /// Public because the inference adapter
    /// ([`crate::analysis::sdk_types`]) resolves a declaration itself (it may
    /// hold several merged declaration sites) and then needs this shared
    /// answer, rather than re-deriving one.
    pub fn call_signatures_of_decl(&self, decl: &SurfaceDecl) -> Option<SignatureSurface> {
        let text = self.module_text_of(decl.module.clone())?;
        let item = text.item_at(&decl.path)?;
        let mut degraded = Vec::new();
        let signatures = match decl.kind {
            ItemKind::Function => self.overload_signatures(&text, decl, item),
            ItemKind::Const | ItemKind::Let | ItemKind::Var | ItemKind::Field => {
                let annotation = annotation_slice(&text, item)?;
                let type_ref = classify_type(&annotation, &HashSet::new());
                match self.resolve_type_ref(&text, &type_ref) {
                    ResolvedType::Decls(typed) => {
                        self.call_signatures_of_group(&typed).map(|surface| {
                            merge_degraded(&mut degraded, &surface.degraded);
                            surface.signatures
                        })?
                    }
                    ResolvedType::Intrinsic => return None,
                    ResolvedType::Unresolved => {
                        degraded.push(Degradation::UnresolvedType);
                        return None;
                    }
                }
            }
            ItemKind::Interface | ItemKind::Class | ItemKind::Struct => {
                self.call_signatures_of_type(decl, &mut degraded)?
            }
            _ => return None,
        };
        if signatures.is_empty() {
            return None;
        }
        Some(SignatureSurface {
            signatures,
            complete: degraded.is_empty(),
            degraded,
        })
    }

    /// Every callable signature contributed by a declaration-merged group.
    /// Duplicate signatures are emitted once in resolution order; degradation
    /// from any contributing site makes the combined answer incomplete.
    pub fn call_signatures_of_group(
        &self,
        declarations: &[SurfaceDecl],
    ) -> Option<SignatureSurface> {
        let mut signatures = Vec::new();
        let mut degraded = Vec::new();
        for declaration in declarations {
            let Some(surface) = self.call_signatures_of_decl(declaration) else {
                continue;
            };
            merge_degraded(&mut degraded, &surface.degraded);
            for signature in surface.signatures {
                if !signatures.contains(&signature) {
                    signatures.push(signature);
                }
            }
        }
        (!signatures.is_empty()).then_some(SignatureSurface {
            signatures,
            complete: degraded.is_empty(),
            degraded,
        })
    }

    /// Every overload of a function/method group: the same-named `Function`
    /// siblings of `decl` in its container, in source order.
    fn overload_signatures(
        &self,
        text: &Rc<ModuleText>,
        decl: &SurfaceDecl,
        item: &Item,
    ) -> Vec<SurfaceSignature> {
        let container: &[Item] = if decl.parent.is_empty() {
            text.items()
        } else {
            text.item_at(&decl.parent)
                .map_or(&[], |container| container.members.as_slice())
        };
        let unbound = type_parameter_set(text, item);
        container
            .iter()
            .filter(|sibling| sibling.kind == ItemKind::Function && sibling.name == decl.name)
            .filter_map(|sibling| self.render_callable(text, sibling, &unbound, &HashMap::new()))
            .collect()
    }

    /// The call signatures an interface/class body declares directly: its
    /// nameless `Function` members (`(content?: string): TextAttribute`).
    fn call_signatures_of_type(
        &self,
        decl: &SurfaceDecl,
        degraded: &mut Vec<Degradation>,
    ) -> Option<Vec<SurfaceSignature>> {
        let text = self.module_text_of(decl.module.clone())?;
        let item = text.item_at(&decl.path)?;
        let unbound = type_parameter_set(&text, item);
        if !unbound.is_empty() {
            push_degraded(degraded, Degradation::GenericInstantiation);
        }
        let signatures: Vec<SurfaceSignature> = item
            .members
            .iter()
            .filter(|member| member.kind == ItemKind::Function && member.name.is_none())
            .filter_map(|member| self.render_callable(&text, member, &unbound, &HashMap::new()))
            .collect();
        (!signatures.is_empty()).then_some(signatures)
    }

    /// One callable member's rendered signature: parameter labels, optional
    /// and rest markers, defaults, the type-parameter list and the declared
    /// return type.
    ///
    /// `bindings` substitutes the enclosing declaration's type parameters; a
    /// name the callable declares itself shadows them and is left as written.
    ///
    /// The signature also carries the **shared call-result conclusion**
    /// ([`call_result`]): whether a direct call hands out `ret` itself or a
    /// wrapper around it. Reading it here — in the module that spells the
    /// declaration, with that module's tokens — is what lets a consumer in
    /// another file read the same answer instead of re-deciding it from a
    /// signature it only sees the rendered form of.
    fn render_callable(
        &self,
        text: &ModuleText,
        item: &Item,
        unbound: &HashSet<String>,
        bindings: &HashMap<String, SurfaceType>,
    ) -> Option<SurfaceSignature> {
        let tokens = text.tokens_in(header_range(item));
        let open = tokens
            .iter()
            .position(|token| token.kind == TokenKind::LParen)?;
        let close = matching_close(tokens, open, TokenKind::LParen, TokenKind::RParen)?;
        let parameters = parse_parameters(text, &tokens[open + 1..close], unbound);
        let return_type = parse_return_type(text, &tokens[close + 1..]);
        let type_params_with_constraints = type_parameters_with_constraints_of(text, item);
        let type_parameters: Vec<String> = type_params_with_constraints
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        let type_parameter_constraints: Vec<Option<SurfaceType>> = type_params_with_constraints
            .iter()
            .map(|(_, constraint_text)| {
                constraint_text
                    .as_ref()
                    .map(|text| read_surface_type(text, unbound))
            })
            .collect();
        let generics = if type_parameters.is_empty() {
            String::new()
        } else {
            let parameters = type_params_with_constraints
                .iter()
                .map(|(name, constraint)| {
                    constraint.as_ref().map_or_else(
                        || name.clone(),
                        |constraint| format!("{name} extends {}", constraint.trim()),
                    )
                })
                .collect::<Vec<_>>();
            format!("<{}>", parameters.join(", "))
        };
        let name = item.name.clone().unwrap_or_default();
        let ret = read_surface_type(return_type.as_deref().unwrap_or(""), unbound);
        // A callable's own type parameters **shadow** the enclosing
        // declaration's: `class Box<T> { m<T>(x: T): T }` writes the method's
        // `T`, so the class's binding for that name must not reach this
        // signature's types or its rendered text.
        let own_bindings;
        let bindings = if bindings.is_empty() || type_parameters.is_empty() {
            bindings
        } else {
            own_bindings = bindings
                .iter()
                .filter(|(name, _)| {
                    !type_parameters
                        .iter()
                        .any(|own| own.as_str() == name.as_str())
                })
                .map(|(name, ty)| (name.clone(), ty.clone()))
                .collect::<HashMap<String, SurfaceType>>();
            &own_bindings
        };
        let (parameters, return_type, ret) = if bindings.is_empty() {
            (parameters, return_type, ret)
        } else {
            apply_signature_bindings(parameters, return_type, ret, bindings)
        };
        let parameters_text = parameters
            .iter()
            .map(|parameter| parameter.label.clone())
            .collect::<Vec<_>>()
            .join(", ");
        let returns = return_type
            .as_ref()
            .map_or_else(String::new, |returns| format!(": {returns}"));
        let result = call_result_of(text, item, tokens);
        // The declaration's own header — its name, type parameters and
        // parameter list — built once, because `label` is exactly this plus the
        // declared return type.
        let header = format!("{name}{generics}({parameters_text})");
        let label = format!("{header}{returns}");
        Some(SurfaceSignature {
            label,
            declaration_label: header,
            parameters,
            return_type,
            ret,
            has_body: item.body_range.is_some(),
            accessor: item
                .signature
                .as_ref()
                .and_then(|signature| signature.accessor),
            type_parameters,
            type_parameter_constraints,
            result,
        })
    }

    /// The structured type of a resolved declaration on a whole-module surface:
    /// the function type its signatures denote, its own annotation when it is a
    /// value declaration, else its declared name.
    fn decl_surface_type(
        &self,
        decl: &SurfaceDecl,
        signatures: &[SurfaceSignature],
    ) -> SurfaceType {
        match decl.kind {
            ItemKind::Function => function_type(signatures),
            ItemKind::Field | ItemKind::Const | ItemKind::Let | ItemKind::Var => {
                let Some(text) = self.module_text_of(decl.module.clone()) else {
                    return SurfaceType::Missing;
                };
                let Some(path) = find_path_by_name_range(&text, decl.name_range) else {
                    return SurfaceType::Missing;
                };
                let Some(item) = text.item_at(&path) else {
                    return SurfaceType::Missing;
                };
                match annotation_slice(&text, item)
                    .filter(|annotation| !annotation.trim().is_empty())
                {
                    Some(annotation) => read_surface_type(&annotation, &HashSet::new()),
                    None => self
                        .initializer_construction_type(decl)
                        .unwrap_or(SurfaceType::Missing),
                }
            }
            _ if decl.name.is_none() => self
                .initializer_construction_type(decl)
                .unwrap_or(SurfaceType::Missing),
            _ => SurfaceType::Name {
                path: decl.name.clone().into_iter().collect(),
                args: Vec::new(),
            },
        }
    }

    /// The instance type a value initializer constructs.
    ///
    /// ArkTS commonly writes `let service = new Service()` and publishes
    /// `export default new Service()`. A written annotation wins; this reader
    /// supplies the instance type when the value has none.
    fn initializer_construction_type(&self, decl: &SurfaceDecl) -> Option<SurfaceType> {
        let text = self.module_text_of(decl.module.clone())?;
        let item = text.item_at(&decl.path)?;
        let tokens = text.tokens_in(item.range);
        let construction = if let Some(name_range) = item.name_range {
            let name = tokens.iter().position(|token| token.range == name_range)?;
            let mut equal = name + 1;
            if matches!(
                tokens.get(equal)?.kind,
                TokenKind::Exclamation | TokenKind::Question
            ) {
                equal += 1;
            }
            if tokens.get(equal)?.kind != TokenKind::Eq {
                return None;
            }
            equal + 1
        } else if tokens
            .first()
            .is_some_and(|token| token_text(text.text(), token) == "export")
            && tokens
                .get(1)
                .is_some_and(|token| token_text(text.text(), token) == "default")
        {
            2
        } else {
            0
        };
        if token_text(text.text(), tokens.get(construction)?) != "new" {
            return None;
        }
        let mut path = Vec::new();
        let mut index = construction + 1;
        loop {
            let token = tokens.get(index)?;
            if token.kind != TokenKind::Ident {
                return None;
            }
            path.push(token_text(text.text(), token).to_owned());
            match tokens.get(index + 1).map(|token| token.kind) {
                Some(TokenKind::Dot) => index += 2,
                Some(TokenKind::LParen | TokenKind::Lt | TokenKind::Semi | TokenKind::Eof)
                | None => break,
                Some(_) => return None,
            }
        }
        Some(SurfaceType::Name {
            path,
            args: Vec::new(),
        })
    }

    /// The named children of a whole imported module (`import * as ns`).
    ///
    /// Every keyed export row the module publishes at all contributes one
    /// member: this surface is the namespace-import resolver's own, so a name it
    /// lists is a name `ns.<member>` answers for. The `type` modifier of a row
    /// ([`crate::analysis::item_tree::published_spaces`]) is therefore consumed
    /// here — a row that leaves the declaration **no meaning at all** (a
    /// `const` behind `export type { const }`, which the import catalog does not
    /// publish either) contributes nothing, while a row that leaves the
    /// declaration its **type** meaning still contributes, because a
    /// namespace-import member may be read in a type position (`ns.Shape`).
    ///
    /// The surface stays **space-agnostic** beyond that: a member carries the
    /// declaration's kind, not its spaces, so a `type`-modified class member is
    /// offered for a value position too. Carrying the published spaces on
    /// [`SurfaceMember`] is the architectural change that would close that half
    /// (`R1-TYPE-ONLY-IMPORT-EDGE`), and no consumer filters by it today.
    fn collect_module_members(&self, module: &Arc<LoadedModule>, out: &mut MemberCollector) {
        let Some(text) = self.module_text_of(module.clone()) else {
            out.degrade(Degradation::UnresolvedType);
            return;
        };
        for entry in &text.module.tree.exports {
            if out.members.len() >= MAX_SURFACE_MEMBERS {
                out.member_bound = true;
                break;
            }
            let Some(resolved) = self
                .graph
                .resolve_export(&text.module.path, &entry.exported)
            else {
                out.degrade(Degradation::UnresolvedType);
                continue;
            };
            let Some(member) = self.decl_of_resolved(&resolved) else {
                out.degrade(Degradation::UnresolvedType);
                continue;
            };
            // A row the `type` modifier emptied publishes nothing, so it is no
            // member of the module: surfacing it would answer `ns.name` for a
            // name the catalog refuses to offer as an import. This is not a
            // coverage gap — the declaration resolved, the row publishes it
            // nowhere — so it is skipped without a degradation, and *before* the
            // dedup set claims the name, exactly as the catalog's own collection
            // orders the two: a later ordinary row for the same name may still
            // publish it.
            if crate::analysis::item_tree::published_spaces(
                SymbolSpaces::for_kind(member.kind),
                entry.type_only,
            )
            .is_empty()
            {
                continue;
            }
            // The dedup follows the publication decision: a name a row published
            // nowhere must not shadow a later row that does publish it.
            if !out.seen.insert(entry.exported.clone()) {
                continue;
            }
            let signatures = self
                .call_signatures_of_decl(&member)
                .map_or_else(Vec::new, |surface| surface.signatures);
            out.members.push(SurfaceMember {
                name: entry.exported.clone(),
                kind: member.kind,
                owner: None,
                detail: member.headline.clone(),
                completion_detail: member.headline.clone(),
                ty: self.decl_surface_type(&member, &signatures),
                signatures,
                declaration: member,
                inherited: false,
                optional: false,
            });
        }
        if !text.module.tree.stars.is_empty() {
            out.degrade(Degradation::UnresolvedType);
        }
    }

    pub(crate) fn hover_member_owner(&self, member: &SurfaceMember) -> Option<String> {
        if let Some(owner) = &member.owner {
            return Some(render_surface_type(owner));
        }
        let declaration = &member.declaration;
        let parent = self.declaration_at(&declaration.module, declaration.parent_name_range?)?;
        let text = self.module_text_of(parent.module.clone())?;
        let item = text.item_at(&parent.path)?;
        let unbound = type_parameter_set(&text, item);
        Some(render_surface_type(&member_owner(
            &text,
            item,
            TypeScope {
                unbound: &unbound,
                bindings: &HashMap::new(),
            },
        )))
    }
}

/// Resolve a relative declaration import from the published-file table when
/// the generic specifier ladder has no extension candidate for it. SDK type
/// aliases routinely spell `import('../api/@ohos.base').Name` without an
/// extension.
fn relative_declaration_target_candidates(from: &std::path::Path, specifier: &str) -> Vec<PathBuf> {
    if !specifier.starts_with('.') {
        return Vec::new();
    }
    let Some(from) = from.parent() else {
        return Vec::new();
    };
    let base = normalize_lexical_path(&from.join(specifier));
    let mut candidates = vec![base.clone()];
    for suffix in [".d.ts", ".d.ets", ".ts", ".ets"] {
        candidates.push(PathBuf::from(format!("{}{suffix}", base.display())));
    }
    candidates
}

fn normalize_lexical_path(path: &std::path::Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

/// The ambient declaration face of a language type that is written without a
/// declaration name.
///
/// `T[]` is `Array<T>`, and the primitive types are the corresponding standard
/// library interfaces. Returning a named type keeps parameter substitution on
/// the same `members_of_group_with_walk` path as an explicitly written
/// `Array<T>` or `String`.
fn ambient_member_surface_type(ty: &SurfaceType) -> Option<SurfaceType> {
    let named = |name: &str, args: Vec<SurfaceType>| SurfaceType::Name {
        path: vec![name.to_string()],
        args,
    };
    match ty {
        SurfaceType::Array(element) => Some(named("Array", vec![(**element).clone()])),
        SurfaceType::Tuple(elements) => {
            let element = match elements.as_slice() {
                [] => return Some(named("Array", Vec::new())),
                [only] => only.clone(),
                many => SurfaceType::Union(many.to_vec()),
            };
            Some(named("Array", vec![element]))
        }
        SurfaceType::Name { path, args } if path.as_slice() == ["string"] => {
            Some(named("String", args.clone()))
        }
        SurfaceType::Name { path, args } if path.as_slice() == ["number"] => {
            Some(named("Number", args.clone()))
        }
        SurfaceType::Name { path, args } if path.as_slice() == ["boolean"] => {
            Some(named("Boolean", args.clone()))
        }
        SurfaceType::Literal(value)
            if value.starts_with('"') || value.starts_with('\'') || value.starts_with('`') =>
        {
            Some(named("String", Vec::new()))
        }
        SurfaceType::Literal(value) if value.parse::<f64>().is_ok() => {
            Some(named("Number", Vec::new()))
        }
        SurfaceType::Literal(value) if matches!(value.as_str(), "true" | "false") => {
            Some(named("Boolean", Vec::new()))
        }
        _ => None,
    }
}

/// Recover one method declaration's callable signature from the anonymous
/// object type alias that owns `name_range`.
fn object_type_method_signature(
    text: &ModuleText,
    decl: &SurfaceDecl,
    name_range: TextRange,
    optional: bool,
    bindings: &HashMap<String, SurfaceType>,
) -> Option<SurfaceSignature> {
    let item = text.item_at(&decl.path)?;
    let tokens = text.tokens_in(item.range);
    let name = tokens.iter().position(|token| token.range == name_range)?;
    let mut open = name + 1;
    if tokens.get(open)?.kind == TokenKind::Question {
        open += 1;
    }
    if tokens.get(open)?.kind != TokenKind::LParen {
        return None;
    }
    let close = matching_close(tokens, open, TokenKind::LParen, TokenKind::RParen)?;
    let parameters = parse_parameters(text, &tokens[open + 1..close], &HashSet::new());
    let return_tokens = object_type_method_return_tokens(&tokens[close + 1..]);
    let return_type = parse_return_type(text, return_tokens);
    let ret = read_surface_type(return_type.as_deref().unwrap_or(""), &HashSet::new());
    let (parameters, return_type, ret) =
        apply_signature_bindings(parameters, return_type, ret, bindings);
    let parameters_text = parameters
        .iter()
        .map(|parameter| parameter.label.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let optional_marker = if optional { "?" } else { "" };
    let header = format!(
        "{}{optional_marker}({parameters_text})",
        decl_name_at(text, name_range)
    );
    let label = return_type
        .as_ref()
        .map_or_else(|| header.clone(), |returns| format!("{header}: {returns}"));
    Some(SurfaceSignature {
        label,
        declaration_label: header,
        parameters,
        return_type,
        ret,
        has_body: false,
        accessor: None,
        type_parameters: Vec::new(),
        type_parameter_constraints: Vec::new(),
        result: CallResult::Direct,
    })
}

fn object_type_method_return_tokens(tokens: &[Token]) -> &[Token] {
    let mut depth = 0i32;
    let end = tokens
        .iter()
        .position(|token| {
            match token.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                    depth += 1
                }
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt
                    if depth > 0 =>
                {
                    depth -= 1;
                }
                _ => {}
            }
            depth == 0
                && matches!(
                    token.kind,
                    TokenKind::Comma | TokenKind::Semi | TokenKind::RBrace
                )
        })
        .unwrap_or(tokens.len());
    &tokens[..end]
}

fn decl_name_at(text: &ModuleText, range: TextRange) -> String {
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    text.text()
        .get(start..end)
        .map_or_else(String::new, str::to_string)
}

/// The `(local, published)` name of every entry a namespace body's
/// `export { … }` row carries: `export { X as Y }` is `(X, Y)`, `export { X }`
/// is `(X, X)`.
///
/// [`Item::export_names`] holds the row's raw token list, in which an alias is
/// simply the next entry with no marker — so the row's own tokens are read
/// here rather than the flattened list, and two things the list cannot say are
/// read off the tokens: an entry-level `type` modifier is not a name, and an
/// `export … from 'spec'` row publishes another module's name rather than a
/// member of the enclosing namespace. Such a row contributes nothing: this
/// layer cannot place another module's export in the namespace, and answering
/// nothing keeps the walk honest rather than guessing a member.
///
/// The **local** name is what resolves the target declaration; the published
/// name is the member's name. Keeping both is what lets an aliased row answer
/// the target declaration's kind and name token instead of the row's own
/// (which has neither).
fn export_row_entries(text: &ModuleText, row: &Item) -> Vec<(String, String)> {
    if row.module_specifier.is_some() {
        return Vec::new();
    }
    let tokens = text.tokens_in(row.range);
    let Some(open) = tokens
        .iter()
        .position(|token| token.kind == TokenKind::LBrace)
    else {
        return Vec::new();
    };
    let mut names: Vec<(String, String)> = Vec::new();
    let mut index = open + 1;
    while let Some(token) = tokens.get(index) {
        match token.kind {
            TokenKind::RBrace => break,
            TokenKind::Comma => index += 1,
            TokenKind::Ident => {
                let spelling = token_text(text.text(), token);
                // `export { type X }`: the modifier is not a name, and the name
                // it modifies follows it. A lone `type` entry (`export { type }`)
                // is a name, and `type as alias` names `type`.
                if spelling == "type"
                    && tokens.get(index + 1).is_some_and(|next| {
                        next.kind == TokenKind::Ident && token_text(text.text(), next) != "as"
                    })
                {
                    index += 1;
                    continue;
                }
                let mut published = spelling;
                let mut next = index + 1;
                if tokens.get(next).is_some_and(|token| {
                    token.kind == TokenKind::Ident && token_text(text.text(), token) == "as"
                }) && let Some(alias) = tokens
                    .get(next + 1)
                    .filter(|token| token.kind == TokenKind::Ident)
                {
                    published = token_text(text.text(), alias);
                    next += 2;
                }
                names.push((spelling.to_string(), published.to_string()));
                index = next;
            }
            _ => break,
        }
    }
    names
}

/// The **object-literal initializer** `item` holds, when it holds one: the
/// [`ItemKind::ObjectLiteral`] container itself for a declarator, or — for the
/// declaration statement a first declarator resolves to — the container that
/// statement's own first declarator carries.
///
/// The two spellings are one declaration to the surface, because
/// [`find_path`] answers the *statement* for a declaration's first name (the
/// statement's `name`/`name_range` are that declarator's) and the declarator
/// itself for a later one. The pairing is by **name token**, not by order, so
/// `const f = { … }, g = { … }` reads each declaration's own literal and never
/// the other's.
fn object_literal_of(item: &Item) -> Option<&Item> {
    if let Some(literal) = item
        .members
        .iter()
        .find(|member| member.kind == ItemKind::ObjectLiteral)
    {
        return Some(literal);
    }
    let declarator = item.members.iter().find(|member| {
        is_declarator_kind(&member.kind)
            && member.name_range.is_some()
            && member.name_range == item.name_range
    })?;
    declarator
        .members
        .iter()
        .find(|member| member.kind == ItemKind::ObjectLiteral)
}

/// Whether a field item starts with an index signature rather than a named
/// property. The outline keeps the index parameter (`[key: string]`) as the
/// field name, so the token head is the authoritative shape.
fn field_is_index_signature(text: &ModuleText, member: &Item) -> bool {
    let tokens = tokens_between(&text.tokens, member.range);
    let mut head = tokens.iter();
    let token = head.find(|token| {
        !matches!(
            token.kind,
            TokenKind::Ident
                if matches!(
                    token_text(text.text(), token),
                    "declare"
                        | "public"
                        | "private"
                        | "protected"
                        | "static"
                        | "readonly"
                        | "abstract"
                )
        )
    });
    matches!(
        (token.map(|token| token.kind), head.next(), head.next()),
        (
            Some(TokenKind::LBracket),
            Some(Token {
                kind: TokenKind::Ident,
                ..
            }),
            Some(Token {
                kind: TokenKind::Colon,
                ..
            })
        )
    )
}

/// Whether a declaration item is a `const`/`let`/`var`/field whose members are
/// its per-declarator items.
fn is_declarator_kind(kind: &ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Const | ItemKind::Let | ItemKind::Var | ItemKind::Field
    )
}

/// The member collector: source-order members, a name dedup set, a heritage
/// visited set, and the degradations that made the surface incomplete.
#[derive(Default)]
struct MemberCollector {
    members: Vec<SurfaceMember>,
    seen: HashSet<String>,
    /// An index signature accepts names that have no `SurfaceMember`.
    has_index_signature: bool,
    /// The traversed type is the open `Object` surface.
    allows_unlisted_keys: bool,
    /// Declarations already fully traversed in this surface. A second heritage
    /// path to the same base (a diamond) is skipped: its members are already
    /// collected.
    traversed: HashSet<(PathBuf, TextRange)>,
    /// The heritage chain currently being traversed, for cycle detection. A
    /// declaration that is its own ancestor is a cycle; reaching it again from a
    /// sibling branch is not.
    visiting: Vec<(PathBuf, TextRange)>,
    degraded: Vec<Degradation>,
    /// The heritage walk reached [`MAX_HERITAGE_DEPTH`].
    depth_bound: bool,
    /// The member list reached [`MAX_SURFACE_MEMBERS`].
    member_bound: bool,
}

impl MemberCollector {
    /// Record a degradation once, in first-seen order.
    fn degrade(&mut self, degradation: Degradation) {
        push_degraded(&mut self.degraded, degradation);
    }

    /// [`degrade`](Self::degrade) for every reason another surface reported, in
    /// its own order: a folded surface is no more complete than the
    /// constituents it was folded from.
    fn degrade_all(&mut self, degraded: &[Degradation]) {
        for degradation in degraded {
            self.degrade(*degradation);
        }
    }

    /// The surface, with the bounds and completeness resolved.
    fn finish(mut self) -> MemberSurface {
        if self.member_bound {
            self.degrade(Degradation::MemberBound);
        }
        if self.depth_bound {
            self.degrade(Degradation::TraversalBound);
        }
        let complete = self.degraded.is_empty();
        MemberSurface {
            members: self.members,
            has_index_signature: self.has_index_signature,
            allows_unlisted_keys: self.allows_unlisted_keys,
            complete,
            degraded: self.degraded,
        }
    }
}

/// Push `ty`'s union constituents unless the list already states one: a union
/// that repeats a constituent states one type, not the same type twice, and a
/// constituent that is **itself** a written union contributes its members —
/// `box?: Option` beside `box: Option | undefined` is one union
/// (`Option | undefined`), never a nested `Option | undefined | Option`.
fn push_type_once(types: &mut Vec<SurfaceType>, ty: &SurfaceType) {
    match ty {
        SurfaceType::Union(constituents) => {
            for constituent in constituents {
                push_type_once(types, constituent);
            }
        }
        other => {
            if !types.contains(other) {
                types.push(other.clone());
            }
        }
    }
}

/// Whether `kind` is a member that **states a type** (`box: Box`) rather than a
/// callable declaration (`run(): number`): the two render differently, and the
/// reference folds a name that is a value on any constituent into the former.
fn is_value_member(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Field | ItemKind::Const | ItemKind::Let | ItemKind::Var
    )
}

fn optional_callable_detail(name: &str, label: &str) -> String {
    match label.strip_prefix(name) {
        Some(rest) => format!("{name}?{rest}"),
        None => label.to_string(),
    }
}

/// The rendered text of an **operator** type in a member's `name: Type` line:
/// [`render_surface_type`] with the constituents that carry their own operator
/// precedence parenthesized, so a callable constituent inside a union reads
/// `number | (() => number)` — the reference's spelling — and an intersection
/// `number | (A & B)`. Every other constituent renders exactly as it always
/// does.
fn render_operator_type(ty: &SurfaceType) -> String {
    match ty {
        SurfaceType::Union(constituents) => constituents
            .iter()
            .map(render_operator_constituent)
            .collect::<Vec<_>>()
            .join(" | "),
        other => render_surface_type(other),
    }
}

/// One constituent of [`render_operator_type`]'s union: a function type or an
/// intersection binds looser than `|` in TypeScript's own spelling, so it is
/// parenthesized.
fn render_operator_constituent(ty: &SurfaceType) -> String {
    match ty {
        SurfaceType::Function { .. } | SurfaceType::Intersection(_) => {
            format!("({})", render_surface_type(ty))
        }
        other => render_surface_type(other),
    }
}

/// The measured reference spelling of an **optional** value member
/// (`box?: Option | undefined`): the `?` marker plus the **read** type, which
/// admits `undefined` after the declared constituents.
///
/// This is a rendering rule only. The member's own [`SurfaceMember::ty`] keeps
/// the declaration's type: the surface type is the *declared* type of the
/// member, and `analysis::sdk_types` reads it back into an interned [`TyId`]
/// for every other consumer (relations, flow, diagnostics). Appending
/// `undefined` there would turn every optional SDK declaration into a
/// `T | undefined` member type and change those consumers' answers — the
/// semantic risk registered — while this detail string is read only by
/// hover's headline and completion's `detail`, the two places the reference
/// spells the read type.
///
/// The name is the *declaration's* name; `?` marks optionality, so the marker
/// is added once.
///
/// `declared` decides both questions **structurally**, so the answer does not
/// depend on how the declaration spaced its `|`:
///
/// * a declared type that already states `undefined` as a constituent keeps one
///   spelling — `box?: Option | undefined` (or the declaration's own
///   `Option|undefined`), never `… | undefined | undefined`;
/// * a declared type that binds **looser** than `|` — a function type or an
///   intersection — is parenthesized around its own rendering before
///   `undefined` joins it, exactly as [`render_operator_constituent`] does
///   inside a union: `((event: Option) => void) | undefined`, not the
///   `(event: Option) => void | undefined` a plain text append would read as.
fn optional_value_detail(name: &str, declared: &SurfaceType, display: &str) -> String {
    if declares_undefined(declared) {
        return format!("{name}?: {display}");
    }
    let spelled = match declared {
        SurfaceType::Function { .. } | SurfaceType::Intersection(_) => format!("({display})"),
        _ => display.to_string(),
    };
    format!("{name}?: {spelled} | undefined")
}

/// The declaration owner as a hover names it. Type arguments come from the
/// current traversal scope, so an inherited `CommonMethod<T>` member reached
/// through `TextAttribute` is owned by `CommonMethod<TextAttribute>`.
fn member_owner(text: &ModuleText, item: &Item, scope: TypeScope<'_>) -> SurfaceType {
    let name = item
        .name
        .clone()
        .unwrap_or_else(|| "<anonymous>".to_owned());
    let args = type_parameters_of(text, item)
        .into_iter()
        .map(|parameter| {
            scope.bindings.get(&parameter).map_or_else(
                || SurfaceType::Name {
                    path: vec![parameter],
                    args: Vec::new(),
                },
                |bound| substitute_type(bound, scope.bindings),
            )
        })
        .collect();
    SurfaceType::Name {
        path: vec![name],
        args,
    }
}

/// The source range of each top-level member in an anonymous object type alias.
///
/// The type reader intentionally stores structure without source identity. The
/// member face still needs the field token to bind its leading documentation
/// and hover location, so this walk recovers only those top-level names in
/// source order. Nested object/function/generic groups are skipped.
fn object_type_member_ranges(text: &ModuleText, decl: &SurfaceDecl) -> Vec<TextRange> {
    let Some(item) = text.item_at(&decl.path) else {
        return Vec::new();
    };
    let tokens = text.tokens_in(item.range);
    let Some(name) = tokens
        .iter()
        .position(|token| token.range == decl.name_range)
    else {
        return Vec::new();
    };
    let mut cursor = name + 1;
    let mut angle_depth = 0usize;
    while let Some(token) = tokens.get(cursor) {
        match token.kind {
            TokenKind::Lt => angle_depth += 1,
            TokenKind::Gt => angle_depth = angle_depth.saturating_sub(1),
            TokenKind::Eq if angle_depth == 0 => break,
            _ => {}
        }
        cursor += 1;
    }
    if tokens
        .get(cursor)
        .is_none_or(|token| token.kind != TokenKind::Eq)
    {
        return Vec::new();
    }
    let Some(open) = tokens
        .iter()
        .enumerate()
        .skip(cursor + 1)
        .find_map(|(index, token)| (token.kind == TokenKind::LBrace).then_some(index))
    else {
        return Vec::new();
    };

    let mut ranges = Vec::new();
    let mut depth = 0usize;
    let mut expect_name = true;
    for token in tokens.iter().skip(open + 1) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                depth += 1;
                expect_name = false;
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt => {
                if token.kind == TokenKind::RBrace && depth == 0 {
                    break;
                }
                depth = depth.saturating_sub(1);
            }
            TokenKind::GtGt => depth = depth.saturating_sub(2),
            TokenKind::GtGtGt => depth = depth.saturating_sub(3),
            TokenKind::Comma | TokenKind::Semi if depth == 0 => expect_name = true,
            TokenKind::Ident | TokenKind::String | TokenKind::Number | TokenKind::BigInt
                if depth == 0 && expect_name =>
            {
                ranges.push(token.range);
                expect_name = false;
            }
            _ => {}
        }
    }
    ranges
}

/// Whether `ty` already states `undefined` as a **top-level** union
/// constituent. Read through [`push_type_once`]'s own flattening rule, so a
/// nested written union (`A | (undefined | B)` cannot occur, but
/// `Union([Union([…]), …])` can) is inspected down to its constituents.
fn declares_undefined(ty: &SurfaceType) -> bool {
    match ty {
        SurfaceType::Union(constituents) => constituents.iter().any(declares_undefined),
        other => *other == undefined_name(),
    }
}

/// The callee of a plain `callee(...)` initializer in one declaration slice.
///
/// The slice is the declaration's own source (`const value = make();`). Only
/// the first `=` and the call's opening `(` are read, and the callee must be a
/// dotted identifier path with optional type arguments; anything else (an
/// operator, a `new` expression, a function literal) is not this shape.
fn initializer_callee(slice: &str) -> Option<&str> {
    let eq = slice.find('=')?;
    let initializer = slice.get(eq + 1..)?.trim_start();
    let open = initializer.find('(')?;
    let callee = initializer.get(..open)?.trim();
    if callee.is_empty() || callee.contains(' ') || callee.starts_with("new ") {
        return None;
    }
    let callee = callee.split('<').next()?.trim();
    if callee.is_empty()
        || !callee.split('.').all(|segment| {
            !segment.is_empty() && segment.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
        })
    {
        return None;
    }
    Some(callee)
}

/// Whether `kind` is a declaration `typeDefinition` may answer.
fn is_type_declaration_kind(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Class
            | ItemKind::Struct
            | ItemKind::Interface
            | ItemKind::Annotation
            | ItemKind::Enum
            | ItemKind::TypeAlias
            | ItemKind::Namespace
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::host::AnalysisHost;
    use crate::project::model::ProjectModel;
    use crate::resolution::sdk::SdkModel;
    use crate::text::Document;

    fn named(name: &str, args: Vec<SurfaceType>) -> SurfaceType {
        SurfaceType::Name {
            path: vec![name.to_owned()],
            args,
        }
    }

    /// The SDK/ambient module text built the way the surface's own
    /// `module_text_of` builds it, for the oracle below.
    fn module_text_for(source: &str) -> Rc<ModuleText> {
        use crate::project::model::ModuleModel;
        use crate::text::LanguageKind;
        let root = PathBuf::from("/heritage-slices");
        let project = ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: "file:///heritage-slices".into(),
            modules: vec![ModuleModel {
                name: "entry".into(),
                root: root.clone(),
                source_root: root,
                language: LanguageKind::ArkTs,
                dependencies: Default::default(),
                oh_modules_roots: vec![],
                sdk: None,
            }],
            products: vec![],
            sdk: Default::default(),
            issues: vec![],
            config_digest: "heritage-slices".into(),
        };
        let mut host = AnalysisHost::new(Arc::new(project), Arc::new(SdkModel::empty()));
        host.open(Document::new("file:///heritage-slices/sdk.ets", 1, source));
        let snapshot = host.snapshot();
        let graph = ModuleGraph::new(&snapshot);
        let surface = SdkSurface::with_cache(&snapshot, &graph, ModuleCache::default());
        let module = graph
            .load_uri("file:///heritage-slices/sdk.ets")
            .expect("the module loads");
        surface.module_text_of(module).expect("the module text")
    }

    /// The pre-migration `extends`-only reader, frozen verbatim so the typed
    /// view is measured against what it replaced instead of against itself.
    fn frozen_heritage_slices(text: &ModuleText, item: &Item) -> Vec<String> {
        let tokens = text.tokens_in(header_range(item));
        let Some(extends) = tokens.iter().position(|token| {
            token.kind == TokenKind::Ident && token_text(text.text(), token) == "extends"
        }) else {
            return Vec::new();
        };
        let mut slices = Vec::new();
        let mut start = extends + 1;
        let mut depth = 0i32;
        let mut index = extends + 1;
        while index < tokens.len() {
            let token = &tokens[index];
            if depth == 0
                && token.kind == TokenKind::Ident
                && token_text(text.text(), token) == "implements"
            {
                break;
            }
            match token.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Lt => {
                    depth += 1
                }
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Gt => {
                    depth -= 1
                }
                TokenKind::Comma if depth == 0 => {
                    frozen_push_slice(text, &tokens[start..index], &mut slices);
                    start = index + 1;
                }
                _ => {}
            }
            index += 1;
        }
        frozen_push_slice(text, &tokens[start..index], &mut slices);
        slices
    }

    fn frozen_push_slice(
        text: &ModuleText,
        tokens: &[crate::syntax::Token],
        out: &mut Vec<String>,
    ) {
        let Some(first) = tokens.first() else {
            return;
        };
        let Some(last) = tokens.last() else {
            return;
        };
        let start = u32::from(first.range.start()) as usize;
        let end = u32::from(last.range.end()) as usize;
        if let Some(slice) = text.text().get(start..end) {
            let collapsed = collapse(slice);
            if !collapsed.is_empty() {
                out.push(collapsed);
            }
        }
    }

    fn all_declarations<'a>(items: &'a [Item], out: &mut Vec<&'a Item>) {
        for item in items {
            if matches!(
                item.kind,
                ItemKind::Class
                    | ItemKind::Struct
                    | ItemKind::Interface
                    | ItemKind::ClassExpression
            ) {
                out.push(item);
            }
            all_declarations(&item.members, out);
        }
    }

    #[test]
    fn member_surface_distinguishes_index_signatures_from_named_fields() {
        let text = module_text_for(
            "interface Options {\n  level?: number;\n  readonly [key: string]: number;\n}\n",
        );
        let options = text
            .items()
            .iter()
            .find(|item| item.name.as_deref() == Some("Options"))
            .expect("the options declaration");
        let indexed = options
            .members
            .iter()
            .find(|member| member.name.as_deref() == Some("key"))
            .expect("the index signature outline");
        let named = options
            .members
            .iter()
            .find(|member| member.name.as_deref() == Some("level"))
            .expect("the named field");
        assert!(field_is_index_signature(&text, indexed));
        assert!(!field_is_index_signature(&text, named));
    }

    /// The typed `extends` reader against the frozen token scan over the SDK
    /// shapes it has to serve, plus the spelling the surface publishes.
    #[test]
    fn heritage_slices_read_the_typed_entries_and_match_the_frozen_scan() {
        let shapes = [
            "class A {}",
            "class B extends A {}",
            "class C extends A implements I {}",
            "class D extends A.B {}",
            "class E extends A<B> {}",
            "class F extends A < B > {}",
            "class G extends A<B, C> {}",
            "class H extends mixin(A) {}",
            "class I extends (A) {}",
            "interface J extends A, B {}",
            "interface K extends A<B> {}",
            "interface L extends A<B>, C<D> {}",
            "class M extends A { n(): void {} }",
            "class N { }\nclass O extends N {}",
            "export class P extends A {}",
            "export default class Q extends A {}",
            "@Observed\nclass R extends A {}",
            "@Observed export class S extends A {}",
            "class T extends A implements {}",
            "class U extends {}",
            "class V extends A<B {}",
            "class X<T> extends A<T> implements I<T> {}",
            "class Y extends new B<T> {}",
            "class Z extends A<string>, B {}",
            "namespace N { export class Inner extends A {} }",
            "const C = class extends A {};",
            "const D = class<T> extends A<T> {};",
        ];
        let mut checked = 0usize;
        for source in shapes {
            let text = module_text_for(source);
            let mut declarations = Vec::new();
            all_declarations(text.items(), &mut declarations);
            assert!(
                !declarations.is_empty(),
                "{source}: the corpus must contain a declaration"
            );
            for item in declarations {
                let expected = frozen_heritage_slices(&text, item);
                let got = heritage_slices(&text, item);
                if source == "class U extends {}" {
                    // The one registered difference: an `extends` with no
                    // target is a recovered clause entry with an empty span
                    // (fail-closed, §24), while the old raw scan published the
                    // body's `{}` as a base. No base type is invented.
                    assert_eq!(got, Vec::<String>::new(), "{source}");
                    assert_eq!(expected, ["{}"], "{source}: the frozen scan");
                } else {
                    assert_eq!(
                        got,
                        expected,
                        "{source}: {:?} {}",
                        item.kind,
                        item.name.as_deref().unwrap_or("<anon>")
                    );
                }
                checked += 1;
            }
        }
        // The corpus covers every declaration shape above; a silent shrink
        // (an item kind the walk misses) would otherwise pass vacuously.
        assert!(checked >= 28, "checked {checked} declarations");
    }

    /// End to end: an ambient/SDK class inherits the members of its typed
    /// `extends` base (the consumer of `heritage_slices`).
    #[test]
    fn ambient_classes_inherit_members_through_the_typed_extends_entries() {
        let source = concat!(
            "declare class CommonMethod { id(value: string): this; }\n",
            "declare class CommonAttribute extends CommonMethod { width(value: number): this; }\n",
            "declare class ButtonAttribute extends CommonAttribute { enabled(value: boolean): this; }\n",
        );
        let text = module_text_for(source);
        let mut declarations = Vec::new();
        all_declarations(text.items(), &mut declarations);
        let button = declarations
            .iter()
            .find(|item| item.name.as_deref() == Some("ButtonAttribute"))
            .expect("the Button attribute");
        assert_eq!(heritage_slices(&text, button), ["CommonAttribute"]);
        let common = declarations
            .iter()
            .find(|item| item.name.as_deref() == Some("CommonAttribute"))
            .expect("the Common attribute");
        assert_eq!(heritage_slices(&text, common), ["CommonMethod"]);
    }

    #[test]
    fn named_root_faces_share_declaration_identity_across_callers_without_merging_shadows() {
        use crate::project::model::ModuleModel;
        use crate::text::LanguageKind;
        for callers in [1, 32, 128, 512] {
            let root = PathBuf::from("/named-root-sharing");
            let project = ProjectModel {
                effective: Default::default(),
                root: root.clone(),
                workspace_uri: "file:///named-root-sharing".into(),
                modules: vec![ModuleModel {
                    name: "entry".into(),
                    root: root.clone(),
                    source_root: root,
                    language: LanguageKind::ArkTs,
                    dependencies: Default::default(),
                    oh_modules_roots: vec![],
                    sdk: None,
                }],
                products: vec![],
                sdk: Default::default(),
                issues: vec![],
                config_digest: "named-root-sharing".into(),
            };
            let mut host = AnalysisHost::new(Arc::new(project), Arc::new(SdkModel::empty()));
            host.open(Document::new(
                "file:///named-root-sharing/shared.ets",
                1,
                "export class Shared { value: number; } export type Alias = Shared; export namespace Nest { export class Shared { nested: boolean; } }",
            ));
            for index in 0..callers {
                host.open(Document::new(
                    format!("file:///named-root-sharing/caller{index}.ets"),
                    1,
                    "import { Shared, Alias, Nest } from './shared';",
                ));
            }
            host.open(Document::new(
                "file:///named-root-sharing/shadow.ets",
                1,
                "class Shared { other: string; }",
            ));
            host.open(Document::new(
                "file:///named-root-sharing/missing.ets",
                1,
                "const unrelated = 1;",
            ));
            let snapshot = host.snapshot();
            let graph = ModuleGraph::new(&snapshot);
            let cache = ModuleCache::default();
            let surface = SdkSurface::with_cache(&snapshot, &graph, cache.clone());
            for index in 0..callers {
                let module = graph
                    .load_uri(&format!("file:///named-root-sharing/caller{index}.ets"))
                    .expect("caller");
                let face = surface
                    .members_of_surface_type(&module, &named("Shared", vec![]))
                    .expect("shared declaration");
                assert_eq!(
                    face.member("value").expect("value").ty,
                    named("number", vec![])
                );
                assert!(face.member("other").is_none());
                let alias = surface
                    .members_of_surface_type(&module, &named("Alias", vec![]))
                    .expect("alias in declaration scope");
                assert!(alias.member("value").is_some());
                let nested_type = SurfaceType::Name {
                    path: vec!["Nest".into(), "Shared".into()],
                    args: vec![],
                };
                let nested = surface
                    .members_of_surface_type(&module, &nested_type)
                    .expect("nested declaration");
                assert_eq!(
                    nested.member("nested").expect("nested member").ty,
                    named("boolean", vec![])
                );
                assert!(nested.member("value").is_none());
            }
            assert_eq!(
                cache.types.borrow().roots,
                3,
                "three declaration faces regardless of caller count"
            );
            let shadow = graph
                .load_uri("file:///named-root-sharing/shadow.ets")
                .expect("shadow");
            let face = surface
                .members_of_surface_type(&shadow, &named("Shared", vec![]))
                .expect("local shadow");
            assert!(face.member("value").is_none());
            assert_eq!(
                face.member("other").expect("other").ty,
                named("string", vec![])
            );
            let missing = graph
                .load_uri("file:///named-root-sharing/missing.ets")
                .expect("missing");
            assert!(
                surface
                    .members_of_surface_type(&missing, &named("Shared", vec![]))
                    .is_none()
            );
            assert_eq!(
                cache.types.borrow().roots,
                5,
                "different owner and absence remain separate"
            );
            host.open(Document::new(
                "file:///named-root-sharing/shared.ets",
                2,
                "export class Shared { updated: number; }",
            ));
            let changed = host.snapshot();
            let changed_graph = ModuleGraph::new(&changed);
            let caller = changed_graph
                .load_uri("file:///named-root-sharing/caller0.ets")
                .expect("changed caller");
            let changed_face = SdkSurface::new(&changed, &changed_graph)
                .members_of_surface_type(&caller, &named("Shared", vec![]))
                .expect("updated named face");
            assert!(changed_face.member("value").is_none());
            assert!(changed_face.member("updated").is_some());
            let old_caller = graph
                .load_uri("file:///named-root-sharing/caller0.ets")
                .expect("old caller");
            let old_face = surface
                .members_of_surface_type(&old_caller, &named("Shared", vec![]))
                .expect("old face");
            assert!(old_face.member("value").is_some());
            assert!(old_face.member("updated").is_none());
        }
    }

    #[test]
    fn merged_named_faces_keep_all_members_when_identity_sharing_falls_back() {
        use crate::base_db::{InputTransaction, MemLoaderIo};
        for declarations in [
            super::super::MAX_SHARED_ROOT_DECLARATIONS,
            super::super::MAX_SHARED_ROOT_DECLARATIONS + 1,
        ] {
            let io = Arc::new(MemLoaderIo::new());
            for index in 0..declarations {
                io.add_file(
                    format!("/merged-face/sdk/openharmony/ets/component/part{index}.d.ts"),
                    format!("declare interface Merged {{ field{index}: number; }}"),
                );
            }
            let sdk = Arc::new(SdkModel::load(
                io.as_ref(),
                PathBuf::from("/merged-face/sdk"),
            ));
            let project = ProjectModel {
                effective: Default::default(),
                root: PathBuf::from("/merged-face/project"),
                workspace_uri: "file:///merged-face/project".into(),
                modules: vec![],
                products: vec![],
                sdk: Default::default(),
                issues: vec![],
                config_digest: "merged-face".into(),
            };
            let mut host = AnalysisHost::with_loader_io(Arc::new(project), sdk, io);
            // Match the frozen-input boundary used by ambient surface tests;
            // no project seed needs to name every merged declaration.
            let mut transaction = InputTransaction::new();
            for index in 0..declarations {
                transaction.set_file(
                    format!("/merged-face/sdk/openharmony/ets/component/part{index}.d.ts"),
                    Arc::from(format!(
                        "declare interface Merged {{ field{index}: number; }}"
                    )),
                    None,
                    None,
                );
            }
            host.apply(transaction);
            for name in ["a", "b"] {
                host.open(Document::new(
                    format!("file:///merged-face/project/{name}.ets"),
                    1,
                    "const unused = 0;",
                ));
            }
            let snapshot = host.snapshot();
            let graph = ModuleGraph::new(&snapshot);
            assert_eq!(
                graph.resolve_ambient_group("Merged").len(),
                declarations,
                "all merged sites published"
            );
            let cache = ModuleCache::default();
            let surface = SdkSurface::with_cache(&snapshot, &graph, cache.clone());
            for name in ["a", "b"] {
                let module = graph
                    .load_uri(&format!("file:///merged-face/project/{name}.ets"))
                    .expect("caller");
                let face = surface
                    .members_of_surface_type(&module, &named("Merged", vec![]))
                    .expect("merged face");
                assert_eq!(
                    face.members.len(),
                    declarations,
                    "identity bound never truncates semantic results"
                );
                assert!(face.complete);
            }
            assert_eq!(
                cache.types.borrow().roots,
                if declarations <= super::super::MAX_SHARED_ROOT_DECLARATIONS {
                    1
                } else {
                    2
                }
            );
        }
    }

    #[test]
    fn shared_root_types_preserve_generic_arguments_cycles_and_edits() {
        let project = ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/surface-memo"),
            workspace_uri: "file:///surface-memo".to_owned(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: Default::default(),
            issues: Vec::new(),
            config_digest: "surface-memo".to_owned(),
        };
        let mut host = AnalysisHost::new(Arc::new(project), Arc::new(SdkModel::empty()));
        let uri = "file:///surface-memo/types.ets";
        host.open(Document::new(
            uri,
            1,
            "export class Box<T> { value: T; } export type Loop = Loop;",
        ));
        let old = host.snapshot();
        let graph = ModuleGraph::new(&old);
        let module = graph.load_uri(uri).expect("open module");
        let cache = ModuleCache::default();
        let string = named("string", vec![]);
        let number = named("number", vec![]);
        let string_box = named("Box", vec![string.clone()]);
        let number_box = named("Box", vec![number.clone()]);
        for _ in 0..3 {
            let surface = SdkSurface::with_cache(&old, &graph, cache.clone());
            let strings = surface
                .members_of_surface_type(&module, &string_box)
                .expect("Box<string>");
            assert_eq!(strings.member("value").expect("value").ty, string);
            let numbers = surface
                .members_of_surface_type(&module, &number_box)
                .expect("Box<number>");
            assert_eq!(numbers.member("value").expect("value").ty, number);
            let looped = surface.members_of_surface_type(&module, &named("Loop", vec![]));
            if let Some(looped) = looped {
                assert!(!looped.complete, "a cycle cannot become a complete surface");
            }
        }
        // Exercise the separate member budget with actual retained payloads:
        // the third face must evict both half-budget faces, including their
        // now-empty module buckets. An oversized face must retain neither
        // itself nor change the remaining working set.
        let prototype = SdkSurface::new(&old, &graph)
            .members_of_surface_type(&module, &string_box)
            .expect("prototype");
        let face = |count| {
            let mut surface = (*prototype).clone();
            surface.members = vec![surface.members[0].clone(); count];
            surface
        };
        let mut pressure = super::super::RootTypeCache::default();
        let limit = super::super::MAX_CACHED_TYPE_MEMBERS;
        pressure.insert(
            RootTypeScope::Context(PathBuf::from("/first")),
            string_box.clone(),
            Some(Rc::new(face(limit / 2))),
        );
        pressure.insert(
            RootTypeScope::Context(PathBuf::from("/second")),
            string_box.clone(),
            Some(Rc::new(face(limit / 2))),
        );
        assert_eq!(pressure.members, limit);
        pressure.insert(
            RootTypeScope::Context(PathBuf::from("/third")),
            string_box.clone(),
            Some(Rc::new(face(limit / 2 + 1))),
        );
        assert_eq!(pressure.roots, 1);
        assert!(
            !pressure
                .entries
                .contains_key(&RootTypeScope::Context(PathBuf::from("/first")))
        );
        assert!(
            !pressure
                .entries
                .contains_key(&RootTypeScope::Context(PathBuf::from("/second")))
        );
        pressure.insert(
            RootTypeScope::Context(PathBuf::from("/absent")),
            named("Absent", vec![]),
            None,
        );
        pressure.insert(
            RootTypeScope::Context(PathBuf::from("/oversized")),
            string_box.clone(),
            Some(Rc::new(face(limit + 1))),
        );
        assert_eq!(pressure.roots, 2);
        assert_eq!(pressure.order.len(), 2);
        assert_eq!(pressure.members, limit / 2 + 1);
        assert_eq!(
            pressure.entries.values().map(HashMap::len).sum::<usize>(),
            pressure.roots
        );
        assert!(
            !pressure
                .entries
                .contains_key(&RootTypeScope::Context(PathBuf::from("/oversized")))
        );
        // Exhaust the root budget with distinct absent types. Evicted roots
        // and new generic instantiations must retain the original answer.
        for index in 0..super::super::MAX_CACHED_ROOT_TYPES + 5 {
            let surface = SdkSurface::with_cache(&old, &graph, cache.clone());
            let _ =
                surface.members_of_surface_type(&module, &named(&format!("Absent{index}"), vec![]));
        }
        assert_eq!(
            cache.types.borrow().roots,
            super::super::MAX_CACHED_ROOT_TYPES
        );
        let beyond = SdkSurface::with_cache(&old, &graph, cache.clone())
            .members_of_surface_type(&module, &named("Box", vec![named("boolean", vec![])]))
            .expect("uncached generic after budget exhaustion");
        assert_eq!(
            beyond.member("value").expect("value").ty,
            named("boolean", vec![])
        );
        assert!(cache.types.borrow().members <= super::super::MAX_CACHED_TYPE_MEMBERS);
        assert_eq!(
            cache.types.borrow().order.len(),
            super::super::MAX_CACHED_ROOT_TYPES
        );
        assert!(
            cache
                .types
                .borrow()
                .entries
                .get(&RootTypeScope::Context(module.path.clone()))
                .is_some_and(
                    |entries| entries.contains_key(&named("Box", vec![named("boolean", vec![])]))
                )
        );
        let strings = SdkSurface::with_cache(&old, &graph, cache.clone())
            .members_of_surface_type(&module, &string_box)
            .expect("evicted string root recomputed");
        assert_eq!(strings.member("value").expect("value").ty, string);
        host.open(Document::new(
            uri,
            2,
            "export class Box<T> { updated: T; } export type Loop = Box<string>;",
        ));
        let new = host.snapshot();
        let new_graph = ModuleGraph::new(&new);
        let new_module = new_graph.load_uri(uri).expect("new module");
        let fresh = SdkSurface::new(&new, &new_graph);
        let updated = fresh
            .members_of_surface_type(&new_module, &string_box)
            .expect("edited Box");
        assert!(updated.member("value").is_none());
        assert_eq!(updated.member("updated").expect("updated").ty, string);
        let old_surface = SdkSurface::with_cache(&old, &graph, cache);
        assert!(
            old_surface
                .members_of_surface_type(&module, &string_box)
                .expect("old Box")
                .member("updated")
                .is_none()
        );
    }
}
