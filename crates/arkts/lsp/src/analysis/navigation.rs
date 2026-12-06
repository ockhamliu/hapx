//! Shared semantic navigation targets: declaration, type definition and
//! implementation.
//!
//! The protocol has four position-based navigation questions, and they share
//! one semantic model. `definition` keeps its historical answer
//! ([`crate::features::definition`]); this module answers the other three from
//! the facade's declaration identity, the module graph, inference's nominal
//! projection and the surface's heritage facts. The feature layer keeps the
//! caret/token work and projects the answers to `LocationLink`; it does not
//! re-derive a declaration, a base type or a nominal identity on its own.
//!
//! # The answers
//!
//! * [`NavigationTargetKind::Declaration`] — the spelling that declares the
//!   name at the use site (an import/export alias) rather than the publication
//!   target `definition` lands on.
//! * [`NavigationTargetKind::TypeDefinition`] — the static type's declaration.
//!   The type stage is the only source: a definite nominal identity answers its
//!   declarations, a union/intersection answers the stable deduplicated set,
//!   and an unresolvable constituent fails the whole answer closed.
//! * [`NavigationTargetKind::Implementation`] — a proof, never a similarity:
//!   subclasses/implementors of a type body, concrete members matching an
//!   interface/abstract member's identity, and the body of an overload group.
//!
//! # The implementation index
//!
//! The reverse heritage relation is a project-wide fact, so it is built once
//! per snapshot revision and cached on the snapshot
//! ([`AnalysisSnapshot::implementation_index`]). It reads only frozen inputs
//! through the module graph: every project source file's type declarations,
//! their heritage entries and their own members. SDK declaration files are not
//! enumerated as owners — they are the usual *bases*, and their identities are
//! resolved from the project files that name them, so an SDK interface still
//! gets its project implementors without parsing the whole SDK.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::infer::{self, NominalAt};
use crate::analysis::module_graph::{LoadedModule, ModuleGraph};
use crate::analysis::sdk_surface::{ModuleCache, SdkSurface, SurfaceDecl, SurfaceType};
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::syntax::ast::{Item, ItemKind};
use crate::text::{TextPosition, TextRange};

/// The navigation questions that share one semantic model.
///
/// [`Definition`](Self::Definition) is part of the vocabulary so a consumer can
/// name the family in one place; its protocol answer stays the navigation
/// core's historical one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigationTargetKind {
    Definition,
    Declaration,
    TypeDefinition,
    Implementation,
}

/// One semantic navigation target in the crate's own coordinates.
///
/// `origin` is the use-site range the client shows as
/// `originSelectionRange`; `range` is the target declaration's full span and
/// `selection` its name token, the two halves `LocationLink` distinguishes.
#[derive(Debug, Clone)]
pub struct NavigationTarget {
    pub module: Arc<LoadedModule>,
    pub range: TextRange,
    pub selection: TextRange,
    pub origin: Option<TextRange>,
}

/// A declaration identity: a module path plus the declaration's own name token.
///
/// This is the same `(path, name_range)` key the module graph and navigation
/// already use, so the index can be keyed by a fact the rest of the crate
/// already trusts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeclId {
    pub path: PathBuf,
    pub name_range: TextRange,
}

impl DeclId {
    pub fn of(declaration: &SurfaceDecl) -> DeclId {
        DeclId {
            path: declaration.module.path.clone(),
            name_range: declaration.name_range,
        }
    }
}

/// The reverse heritage/implementation index of one snapshot.
///
/// [`build`](Self::build) is the only constructor. It is a pure read of the
/// snapshot's frozen inputs, so a snapshot's index can never observe a later
/// edit — the stale-answer class a revision-independent cache would introduce.
#[derive(Debug, Default)]
pub struct ImplementationIndex {
    /// Project type declarations and their own members. SDK declaration owners
    /// are absent by design (see the module docs); their identities still
    /// appear as keys of [`children`](Self::children).
    types: HashMap<DeclId, TypeRecord>,
    /// Direct subtypes by heritage: `base -> [derived]`, both `extends` and
    /// `implements`, each edge recorded once.
    children: HashMap<DeclId, Vec<DeclId>>,
    /// The inverse edge: `derived -> [base]`, so a member inherited from a
    /// base class still counts as a subtype's concrete implementation.
    parents: HashMap<DeclId, Vec<DeclId>>,
    /// Whether the index covers **every** input the snapshot was asked to
    /// describe: the project table was complete and every project source file
    /// was readable, parseable and its type declarations could be located.
    /// An incomplete index must never answer a "successful" short set.
    complete: bool,
    /// Project paths the build had to skip, in `known_paths` order. Used as the
    /// failure message; a non-empty list is exactly `!complete`.
    gaps: Vec<PathBuf>,
    /// The build stopped because the request was cancelled. Such an index is
    /// never cached and never answers.
    cancelled: bool,
}

#[derive(Debug)]
struct TypeRecord {
    declaration: SurfaceDecl,
    /// The type's **own** members (inherited ones are not copied here; an
    /// implementation query asks the derived type's own member list).
    members: Vec<SurfaceDecl>,
}

impl ImplementationIndex {
    /// Build the index over `snapshot` through `graph`.
    ///
    /// Only project source files are enumerated as owners. A cancellation
    /// state is honored before the walk and between files: a cancelled request
    /// gets an empty index and the caller answers nothing rather than a
    /// half-built set.
    pub fn build(snapshot: &AnalysisSnapshot, graph: &ModuleGraph<'_>) -> ImplementationIndex {
        let mut index = ImplementationIndex {
            complete: snapshot.project_inputs_complete(),
            ..ImplementationIndex::default()
        };
        if snapshot.cancelled() {
            index.cancelled = true;
            index.complete = false;
            return index;
        }
        let surface = SdkSurface::with_cache(snapshot, graph, ModuleCache::default());
        for path in snapshot.known_paths() {
            if snapshot.cancelled() {
                index.cancelled = true;
                index.complete = false;
                return index;
            }
            if snapshot.sdk.owns_declaration_file(&path) || !is_source_path(&path) {
                continue;
            }
            let Some(module) = graph.load(&path) else {
                index.gap(path);
                continue;
            };
            let Some(file_id) = snapshot.file_id_for_path(&path) else {
                index.gap(path);
                continue;
            };
            let Some(parsed) = snapshot.parse_id(file_id) else {
                index.gap(path);
                continue;
            };
            index.file(&surface, &module, &parsed.output.module.items);
        }
        index.finish();
        index
    }

    /// Record one unreadable project input and fail the completeness proof.
    fn gap(&mut self, path: PathBuf) {
        self.complete = false;
        if !self.gaps.contains(&path) {
            self.gaps.push(path);
        }
    }

    /// Whether the index covers every project input.
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// Whether the build stopped on a cancelled request.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    /// The index of a request cancelled before it could read: never cached,
    /// never a successful answer.
    pub fn cancelled() -> ImplementationIndex {
        ImplementationIndex {
            complete: false,
            cancelled: true,
            ..ImplementationIndex::default()
        }
    }

    /// Why the index is incomplete, when it is.
    pub fn incomplete_reason(&self) -> Option<String> {
        match self.complete {
            true => None,
            false if self.cancelled => Some("implementation index build was cancelled".to_string()),
            false => {
                let detail = match self.gaps.is_empty() {
                    true => "the project input table is incomplete".to_string(),
                    false => format!(
                        "{} project file(s) could not be read: {}",
                        self.gaps.len(),
                        self.gaps
                            .iter()
                            .take(3)
                            .map(|path| path.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                };
                Some(format!("implementation index is incomplete: {detail}"))
            }
        }
    }

    /// Add one file's type declarations and member lists.
    fn file(&mut self, surface: &SdkSurface<'_, '_>, module: &Arc<LoadedModule>, items: &[Item]) {
        let mut types = Vec::new();
        collect_type_items(items, &mut types);
        for item in types {
            let Some(name_range) = item.name_range else {
                continue;
            };
            let Some(declaration) = surface.declaration_at(module, name_range) else {
                self.gap(module.path.clone());
                continue;
            };
            let id = DeclId::of(&declaration);
            let mut members = Vec::new();
            for member in &item.members {
                let Some(member_range) = member.name_range else {
                    continue;
                };
                if !member_is_member(member.kind) {
                    continue;
                }
                match surface.declaration_at(module, member_range) {
                    Some(member) => members.push(member),
                    None => self.gap(module.path.clone()),
                }
            }
            for heritage in surface.heritage_of(&declaration) {
                for base in resolve_written_bases(surface, module, &heritage.written) {
                    let base_id = DeclId::of(&base);
                    if base_id == id {
                        continue;
                    }
                    let edges = self.children.entry(base_id.clone()).or_default();
                    if !edges.contains(&id) {
                        edges.push(id.clone());
                    }
                    let bases = self.parents.entry(id.clone()).or_default();
                    if !bases.contains(&base_id) {
                        bases.push(base_id);
                    }
                }
            }
            self.types.insert(
                id,
                TypeRecord {
                    declaration,
                    members,
                },
            );
        }
    }

    /// Deterministic order for every edge list.
    fn finish(&mut self) {
        for edges in self.children.values_mut().chain(self.parents.values_mut()) {
            edges.sort_by(|a, b| {
                a.path
                    .cmp(&b.path)
                    .then_with(|| a.name_range.start().cmp(&b.name_range.start()))
                    .then_with(|| a.name_range.end().cmp(&b.name_range.end()))
            });
            edges.dedup();
        }
    }

    /// `id` and its transitive bases, most-derived first.
    fn lineage(&self, id: &DeclId) -> Vec<DeclId> {
        let mut seen = HashSet::new();
        let mut queue = std::collections::VecDeque::new();
        queue.push_back(id.clone());
        let mut out = Vec::new();
        while let Some(current) = queue.pop_front() {
            if !seen.insert(current.clone()) {
                continue;
            }
            out.push(current.clone());
            if let Some(bases) = self.parents.get(&current) {
                queue.extend(bases.iter().cloned());
            }
        }
        out
    }

    /// The type body `declaration` names, when it is one of the indexed project
    /// types or any type declaration at all.
    pub fn owner_of(&self, declaration: &SurfaceDecl) -> Option<DeclId> {
        if is_type_body(declaration.kind) {
            return Some(DeclId::of(declaration));
        }
        declaration.parent_name_range.map(|range| DeclId {
            path: declaration.module.path.clone(),
            name_range: range,
        })
    }

    /// Every direct subtype of `base` that the index proves: one reverse
    /// heritage edge per derived declaration, stable and deduplicated.
    ///
    /// This is the type-hierarchy answer: LSP asks for one level
    /// of subtypes and the client walks the chain, so the query never expands
    /// recursively and a cyclic heritage graph cannot loop here.
    pub fn direct_subtypes(&self, base: &DeclId) -> Vec<&SurfaceDecl> {
        let mut out: Vec<&SurfaceDecl> = self
            .children
            .get(base)
            .into_iter()
            .flatten()
            .filter_map(|child| self.types.get(child).map(|record| &record.declaration))
            .collect();
        out.sort_by(|a, b| {
            a.module
                .path
                .cmp(&b.module.path)
                .then_with(|| a.name_range.start().cmp(&b.name_range.start()))
                .then_with(|| a.name_range.end().cmp(&b.name_range.end()))
        });
        out.dedup_by(|a, b| a.module.path == b.module.path && a.name_range == b.name_range);
        out
    }

    /// Every transitive subtype of `base`, stable and deduplicated.
    pub fn subtypes(&self, base: &DeclId) -> Vec<&SurfaceDecl> {
        let mut seen = HashSet::new();
        let mut stack = vec![base.clone()];
        let mut out = Vec::new();
        while let Some(current) = stack.pop() {
            let Some(children) = self.children.get(&current) else {
                continue;
            };
            for child in children {
                if !seen.insert(child.clone()) {
                    continue;
                }
                if let Some(record) = self.types.get(child) {
                    out.push(&record.declaration);
                }
                stack.push(child.clone());
            }
        }
        out.sort_by(|a, b| {
            a.module
                .path
                .cmp(&b.module.path)
                .then_with(|| a.name_range.start().cmp(&b.name_range.start()))
        });
        out
    }

    /// The concrete implementations of one member of `owner`: every transitive
    /// subtype's own member with the same name and a body, **including a
    /// member inherited from a base class**. The lineage walk is what makes
    /// `class Sub extends Base implements Runner` count when only `Base.run`
    /// has a body.
    pub fn member_implementations(&self, owner: &DeclId, name: &str) -> Vec<&SurfaceDecl> {
        let mut out = Vec::new();
        for subtype in self.subtypes(owner) {
            let id = DeclId::of(subtype);
            for lineage in self.lineage(&id) {
                let Some(record) = self.types.get(&lineage) else {
                    continue;
                };
                for member in &record.members {
                    if member.name.as_deref() == Some(name) && member.body_range.is_some() {
                        out.push(member);
                    }
                }
            }
        }
        out.sort_by(|a, b| {
            a.module
                .path
                .cmp(&b.module.path)
                .then_with(|| a.name_range.start().cmp(&b.name_range.start()))
        });
        out.dedup_by(|a, b| a.module.path == b.module.path && a.name_range == b.name_range);
        out
    }
}

/// The declaration a caret anchor names, resolved through the facade's one
/// declaration reader.
///
/// The feature layer passes the identity the anchor proved; this function only
/// converts it to a [`SurfaceDecl`]. `None` is the honest "the anchor did not
/// prove a declaration" (an unresolved import binding, a token no declaration
/// owns).
pub fn declaration_at(
    semantics: &Semantics<'_, '_>,
    module: &Arc<LoadedModule>,
    name_range: TextRange,
) -> Option<SurfaceDecl> {
    semantics.surface().declaration_at(module, name_range)
}

/// The declaration a resolved cross-file target names.
pub fn declaration_of(
    semantics: &Semantics<'_, '_>,
    resolved: &crate::analysis::module_graph::ResolvedDeclaration,
) -> Option<SurfaceDecl> {
    semantics.surface().declaration_of(resolved)
}

/// One target identity whose module is not readable in the request's frozen
/// inputs. The caller decides whether that is a fail-closed empty answer
/// (declaration/typeDefinition) or an explicit refusal (implementation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetGap {
    pub path: PathBuf,
}

impl TargetGap {
    pub fn reason(&self) -> String {
        format!(
            "navigation target {} is not readable in the snapshot",
            self.path.display()
        )
    }
}

/// Project a set of declaration identities to navigation targets.
///
/// Each identity is read through the facade's declaration reader, so a target
/// carries the declaration's full span and its name token, not just the token
/// the graph happened to store. A target module the request never published is
/// an explicit gap, never a silently shorter set.
pub fn targets_for_sites(
    semantics: &Semantics<'_, '_>,
    sites: impl IntoIterator<Item = (PathBuf, TextRange)>,
    origin: Option<TextRange>,
) -> Result<Vec<NavigationTarget>, TargetGap> {
    let graph = semantics.graph();
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    for (path, range) in sites {
        if !seen.insert((path.clone(), range)) {
            continue;
        }
        let Some(module) = graph.load(&path) else {
            return Err(TargetGap { path });
        };
        let Some(declaration) = semantics.surface().declaration_at(&module, range) else {
            // The identity did not resolve to an item in this module (an
            // import binding, a recovered declaration): keep the coordinate the
            // caller proved rather than inventing a wider span.
            targets.push(NavigationTarget {
                module,
                range,
                selection: range,
                origin,
            });
            continue;
        };
        targets.push(NavigationTarget {
            module,
            range: declaration.range,
            selection: declaration.name_range,
            origin,
        });
    }
    Ok(normalize_targets(targets))
}

/// Stable order `(path, target start, target end)` and deduplication by
/// `(path, target range)`, which the acceptance criteria require.
pub fn normalize_targets(mut targets: Vec<NavigationTarget>) -> Vec<NavigationTarget> {
    targets.sort_by(|a, b| {
        a.module
            .path
            .cmp(&b.module.path)
            .then_with(|| a.range.start().cmp(&b.range.start()))
            .then_with(|| a.range.end().cmp(&b.range.end()))
    });
    targets.dedup_by(|a, b| a.module.path == b.module.path && a.range == b.range);
    targets
}

/// `textDocument/typeDefinition`'s semantic answer.
///
/// The declared type of the caret symbol is read in this order:
///
/// 1. a type declaration under the caret is its own type — `class Box` is the
///    declaration a `Box` use means;
/// 2. the type stage's nominal projection for the expression/binding under the
///    caret ([`infer::nominal_in_file`]); a definite answer is authoritative,
///    and an [`Incomplete`](NominalAt::Incomplete) answer refuses instead of
///    returning a partial set;
/// 3. a declaration whose own annotation names the type, read through the
///    surface's `value_type`, for positions the body inference cannot reach
///    (an SDK declaration, a closed untyped file).
///
/// `declared` is the anchor's declaration when the anchor proved one.
pub fn type_definition_targets(
    snapshot: &AnalysisSnapshot,
    semantics: &Semantics<'_, '_>,
    file: &Arc<LoadedModule>,
    offset: TextPosition,
    declared: Option<&SurfaceDecl>,
    origin: Option<TextRange>,
) -> Vec<NavigationTarget> {
    if snapshot.cancelled() {
        return Vec::new();
    }
    if let Some(declaration) = declared
        && is_type_declaration(declaration.kind)
    {
        return targets_for_sites(
            semantics,
            [(declaration.module.path.clone(), declaration.name_range)],
            origin,
        )
        .unwrap_or_default();
    }
    if let Some(file_id) = snapshot.file_id_for_path(&file.path)
        && let Some(nominal) = infer::nominal_in_file(snapshot, file_id, offset)
    {
        match nominal {
            NominalAt::Declarations(declarations) => {
                return targets_for_sites(
                    semantics,
                    declarations
                        .into_iter()
                        .map(|declaration| (declaration.path, declaration.name_range)),
                    origin,
                )
                .unwrap_or_default();
            }
            NominalAt::Incomplete => {
                // A cross-module callee's result type is a reference the query
                // file may never import; inference's value environment cannot
                // resolve it there. Fall back to the initializer's callee's
                // return annotation before failing closed.
                if let Some(declaration) = declared
                    && let Some(targets) = initializer_call_targets(semantics, declaration, origin)
                {
                    return targets;
                }
                return Vec::new();
            }
            NominalAt::NotNominal => {}
        }
    }
    if let Some(declaration) = declared {
        let surface = semantics.surface();
        return written_type_targets(
            semantics,
            declaration,
            surface.value_type(declaration),
            origin,
        );
    }
    Vec::new()
}

/// The implementation query's answer: concrete targets, or an explicit
/// refusal because the project-wide index could not be proven complete.
#[derive(Debug, Clone)]
pub enum ImplementationOutcome {
    Targets(Vec<NavigationTarget>),
    Incomplete(String),
}

/// `textDocument/implementation`'s semantic answer.
///
/// The target must be a declaration this model can place. The answer depends on
/// what the declaration is:
///
/// * a type body — every transitive **concrete** subclass/implementor
///   (`extends` and `implements`); an interface or abstract class is not an
///   implementation of itself and stays out of the set;
/// * an interface/abstract member — every concrete subtype's own same-named
///   member with a body, including a concrete member inherited from a base
///   class (member identity, never a name-only similarity);
/// * an overload signature — the same group's implementation signature(s),
///   recognized by their body.
///
/// A cancelled request and an incomplete project table are [`Incomplete`]:
/// the query must not answer a shorter set that looks successful.
pub fn implementation_targets(
    snapshot: &AnalysisSnapshot,
    semantics: &Semantics<'_, '_>,
    declared: Option<&SurfaceDecl>,
    origin: Option<TextRange>,
) -> ImplementationOutcome {
    let Some(declaration) = declared else {
        return ImplementationOutcome::Targets(Vec::new());
    };
    if snapshot.cancelled() {
        return ImplementationOutcome::Incomplete("implementation query was cancelled".to_string());
    }
    // An overload signature is answered within its own declaration group; this
    // is a different question from a heritage implementation, so it is asked
    // first and by the declaration's own shape.
    if declaration.kind == ItemKind::Function
        && declaration.body_range.is_none()
        && let Some(implementation) = overload_implementation(semantics, declaration)
    {
        return match targets_for_sites(
            semantics,
            [(
                implementation.module.path.clone(),
                implementation.name_range,
            )],
            origin,
        ) {
            Ok(targets) => ImplementationOutcome::Targets(targets),
            Err(gap) => ImplementationOutcome::Incomplete(gap.reason()),
        };
    }
    // A declaration no type can implement — a module-level value, an alias, an
    // enum — has no implementation answer, and the project-wide index is not
    // built to discover that. A type body and any member of a container are the
    // shapes that can.
    if !is_type_body(declaration.kind) && declaration.parent_name_range.is_none() {
        return ImplementationOutcome::Targets(Vec::new());
    }
    let index = snapshot.implementation_index(semantics);
    if !index.is_complete() {
        return ImplementationOutcome::Incomplete(
            index
                .incomplete_reason()
                .unwrap_or_else(|| "implementation index is incomplete".to_string()),
        );
    }
    let Some(owner) = index.owner_of(declaration) else {
        return ImplementationOutcome::Targets(Vec::new());
    };
    let sites = match is_type_body(declaration.kind) {
        true => index
            .subtypes(&owner)
            .into_iter()
            .filter(|subtype| is_concrete_type(subtype))
            .map(|subtype| (subtype.module.path.clone(), subtype.name_range))
            .collect::<Vec<_>>(),
        false => {
            let Some(name) = declaration.name.as_deref() else {
                return ImplementationOutcome::Targets(Vec::new());
            };
            index
                .member_implementations(&owner, name)
                .into_iter()
                .map(|member| (member.module.path.clone(), member.name_range))
                .collect()
        }
    };
    match targets_for_sites(semantics, sites, origin) {
        Ok(targets) => ImplementationOutcome::Targets(targets),
        Err(gap) => ImplementationOutcome::Incomplete(gap.reason()),
    }
}

/// The implementation signature of the overload group `signature` belongs to,
/// if the group has one.
///
/// The group is recognized by the declaration's own `(name, parent)` identity:
/// a top-level `function` group and a class/interface method group both use the
/// same rule, so no second overload model is introduced. A group whose body is
/// no readable declaration answers `None` (fail closed).
fn overload_implementation(
    semantics: &Semantics<'_, '_>,
    signature: &SurfaceDecl,
) -> Option<SurfaceDecl> {
    let name = signature.name.as_deref()?;
    let module = &signature.module;
    let file_id = semantics.snapshot.file_id_for_path(&module.path)?;
    let parsed = semantics.snapshot.parse_id(file_id)?;
    let mut implementations = Vec::new();
    collect_function_items(&parsed.output.module.items, None, &mut |parent, item| {
        if item.kind == ItemKind::Function
            && item.name.as_deref() == Some(name)
            && item.body_range.is_some()
            && parent == signature.parent_name_range
            && item.name_range != Some(signature.name_range)
        {
            implementations.push(item.clone());
        }
    });
    // A top-level group's parent is `None`; a member group's is the container's
    // name token. The declaration's own parent is the group's container, so the
    // callback's `parent` and the signature's parent identity agree by
    // construction.
    let implementation = implementations.first()?;
    semantics
        .surface()
        .declaration_at(module, implementation.name_range?)
}

/// The declarations an unannotated value's initializer call returns, when the
/// callee resolves in the value's own module.
fn initializer_call_targets(
    semantics: &Semantics<'_, '_>,
    declaration: &SurfaceDecl,
    origin: Option<TextRange>,
) -> Option<Vec<NavigationTarget>> {
    let returned = semantics
        .surface()
        .initializer_call_return_declarations(declaration);
    if returned.is_empty() {
        return None;
    }
    Some(
        targets_for_sites(
            semantics,
            returned
                .into_iter()
                .map(|declaration| (declaration.module.path.clone(), declaration.name_range)),
            origin,
        )
        .unwrap_or_default(),
    )
}

/// Project a written `SurfaceType` to the declarations it names.
fn written_type_targets(
    semantics: &Semantics<'_, '_>,
    declaration: &SurfaceDecl,
    ty: SurfaceType,
    origin: Option<TextRange>,
) -> Vec<NavigationTarget> {
    let mut paths = Vec::new();
    let complete = collect_named_paths(&ty, &mut paths);
    if !complete || paths.is_empty() {
        return Vec::new();
    }
    let surface = semantics.surface();
    let mut sites = Vec::new();
    for path in paths {
        let declarations = surface.resolve_group_in(&declaration.module, &path);
        if declarations.is_empty() {
            return Vec::new();
        }
        for resolved in declarations {
            if resolved.module_surface || !is_type_declaration(resolved.kind) {
                continue;
            }
            sites.push((resolved.module.path.clone(), resolved.name_range));
        }
    }
    targets_for_sites(semantics, sites, origin).unwrap_or_default()
}

/// Collect the named types of a written surface type. `false` means a
/// constituent the surface cannot place (an opaque, function or object type):
/// the caller refuses the whole answer instead of returning a partial set.
fn collect_named_paths(ty: &SurfaceType, out: &mut Vec<String>) -> bool {
    match ty {
        SurfaceType::Name { path, .. } => {
            // A written `Box<string>` names the same declaration as `Box`; the
            // type arguments select an instantiation, not another target.
            out.push(path.join("."));
            true
        }
        SurfaceType::Union(members) | SurfaceType::Intersection(members) => members
            .iter()
            .all(|member| collect_named_paths(member, out)),
        SurfaceType::Parameter(_) => false,
        // `Box[]` is not a declaration use, and a tuple of named types is not
        // the value's static type declaration either.
        SurfaceType::Array(_) | SurfaceType::Tuple(_) => false,
        SurfaceType::Function { .. }
        | SurfaceType::Literal(_)
        | SurfaceType::Object(_)
        | SurfaceType::Opaque(_)
        | SurfaceType::Missing => false,
    }
}

/// Resolve the base types of a heritage entry in the declaring module.
fn resolve_written_bases(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    written: &SurfaceType,
) -> Vec<SurfaceDecl> {
    let SurfaceType::Name { path, .. } = written else {
        return Vec::new();
    };
    surface
        .resolve_group_in(module, &path.join("."))
        .into_iter()
        .filter(|declaration| !declaration.module_surface && is_type_body(declaration.kind))
        .collect()
}

/// Every type declaration item of a module, at any nesting depth, with its
/// members.
fn collect_type_items<'a>(items: &'a [Item], out: &mut Vec<&'a Item>) {
    for item in items {
        // A type body is a declaration owner; a namespace is its container. A
        // class declared inside a function is not a project-wide owner this
        // index can key on, so function/block bodies are not descended.
        if is_type_body(item.kind) {
            out.push(item);
            collect_type_items(&item.members, out);
        } else if item.kind == ItemKind::Namespace {
            collect_type_items(&item.members, out);
        }
    }
}

/// Walk every function item with the span of its containing declaration.
fn collect_function_items(
    items: &[Item],
    parent: Option<TextRange>,
    visit: &mut impl FnMut(Option<TextRange>, &Item),
) {
    for item in items {
        visit(parent, item);
        // Only a container's body is a member scope; a function body's nested
        // declarations are not members of the enclosing type.
        if is_type_body(item.kind) || item.kind == ItemKind::Namespace {
            // The container's identity, not its full span: member declarations
            // carry the container's name token as their owner key.
            collect_function_items(
                &item.members,
                Some(item.name_range.unwrap_or(item.range)),
                visit,
            );
        }
    }
}

/// Whether `declaration` is a **concrete** type a caller can jump to as an
/// implementation: a class/struct that is not `abstract`. An interface has no
/// instance body and an abstract class cannot be instantiated, so neither is
/// an implementation of the declaration it refines.
fn is_concrete_type(declaration: &SurfaceDecl) -> bool {
    matches!(declaration.kind, ItemKind::Class | ItemKind::Struct) && !declaration.is_abstract
}

/// Whether `kind` opens a type body whose members a type can implement.
///
/// Also the nominal-type gate of the type-hierarchy query: only a
/// declaration with a body identity can be the root of a heritage walk.
pub(crate) fn is_type_body(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Class | ItemKind::Struct | ItemKind::Interface | ItemKind::Annotation
    )
}

/// Whether `kind` is a declaration a `typeDefinition` target may answer.
fn is_type_declaration(kind: ItemKind) -> bool {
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

/// Whether `kind` declares a member of a containing type.
fn member_is_member(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Function | ItemKind::Field | ItemKind::Const | ItemKind::Let | ItemKind::Var
    )
}

/// A project source file the implementation index may enumerate.
fn is_source_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("ets" | "ts" | "js" | "tsx" | "jsx")
    )
}
