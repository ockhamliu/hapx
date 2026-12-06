//! The declared parameter names behind a call the shared inference answer
//! renders without names.
//!
//! The shared signature answer is the call's **type** selection: it states the
//! candidate the call resolved and each parameter's instantiated type. For a
//! declaration someone else owns — a class method's single declaration, a
//! class's single constructor, a function imported from another project file —
//! the type core erases parameter *names* (they are presentation, not type
//! identity), so the hint layer would otherwise stay silent on the most common
//! call shapes.
//!
//! This module reads the declaration itself, through the owners that already
//! answer declaration questions — the module graph's import/binding resolver,
//! the item tree and the parsed `Item` AST — and answers the parameter names of
//! **exactly one arity-compatible declaration**. It computes no type and
//! re-renders no signature: a type check or a second inference would be a
//! parallel model, and this is only a read of the declaration the call named.
//! The parameter names themselves are the AST's structured binding names, so a
//! visibility modifier, a `readonly` marker or a decorator can never be read as
//! one.
//!
//! # Fail closed
//!
//! * the written callee must resolve to a declaration the model can read (a
//!   local `function`/`class`/`struct`, or an import binding the module graph
//!   resolves); an unresolved name answers nothing;
//! * the declaration group must contain **exactly one** member accepting the
//!   call's arity — an overload group with several arity-compatible candidates
//!   answers nothing, because the inference selection's names are not this
//!   module's to re-choose;
//! * a member is read nearest-first through the `extends` chain and, for an
//!   inherited interface default, the `implements` interfaces with a body; a
//!   member several bases declare, an unresolved base, a cycle or over-deep
//!   chain, and a field that shadows a base method all stay silent rather than
//!   picking one;
//! * a parameter binding that is not a plain identifier (a destructuring
//!   pattern, a recovered parameter) keeps a `None` name rather than a guessed
//!   one;
//! * the declaration's header text is bounded, so a pathological declaration
//!   cannot become an unbounded label or tooltip.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use crate::analysis::item_tree::ImportBinding;
use crate::analysis::module_graph::{LoadedModule, ModuleGraph, ResolvedDeclaration};
use crate::analysis::query::ParsedFile;
use crate::analysis::sdk_surface::{SdkSurface, SurfaceDecl, SurfaceType};
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::ty::NominalDeclaration;
use crate::syntax::ast::Item;
use crate::syntax::ast::ItemKind;
use crate::text::TextRange;

/// The declared parameters of one arity-compatible declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeclaredParameters {
    /// The declared name of each parameter, in source order.
    pub names: Vec<Option<String>>,
    /// Whether each parameter is a `...` rest parameter.
    pub rest: Vec<bool>,
    /// The declaration's own header text — its name through the parameter
    /// list's closing `)` — when its source is readable.
    pub detail: Option<String>,
}

/// The declared parameters of the one declaration a written `callee` names,
/// accepting `arity` arguments.
///
/// `module` is the module the call appears in (its import bindings are how a
/// cross-file callee is found); `is_new` says the callee is a constructor.
pub(crate) fn declared_parameters(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    module: &Arc<LoadedModule>,
    callee: &str,
    is_new: bool,
    arity: usize,
) -> Option<DeclaredParameters> {
    match is_new {
        true => constructor_parameters(snapshot, graph, module, callee, arity),
        false => function_parameters(snapshot, graph, module, callee, arity),
    }
}

/// The parameters of the instance member `member` of the class/struct the
/// inference answer named by `declaration`, accepting `arity` arguments.
///
/// The receiver's declaration identity comes from the shared nominal
/// projection, so the member is read from the file and type the call's own
/// receiver has — not from a display name that a same-named class could
/// shadow. The declaration's own members answer first; a member it does not
/// declare is read from the `extends` chain (nearest base first) and, for a
/// class that inherits an interface's default implementation, from the
/// `implements` interfaces whose member carries a body. Imports and generic
/// bases are resolved through the same surface hover and completion use; a base
/// written as a type alias declares no container whose members could be read, so
/// the lookup stays silent instead of guessing through the alias. A chain that
/// cycles, that a base cannot be resolved on, or that exceeds
/// [`MAX_MEMBER_HERITAGE_DEPTH`] is refused as a whole: a shorter chain cannot
/// prove that a farther declaration is not the one the call selected.
pub(crate) fn member_parameters(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    declaration: &NominalDeclaration,
    member: &str,
    arity: usize,
) -> Option<DeclaredParameters> {
    let module = graph.load(&declaration.path)?;
    let semantics = Semantics::with_graph(snapshot, graph);
    let surface = semantics.surface();
    let declaration = surface.declaration_at(&module, declaration.name_range)?;
    let mut query = MemberQuery {
        snapshot,
        surface: &surface,
        member,
        arity,
        visiting: HashSet::new(),
    };
    match query.lookup(&declaration, 0) {
        Lookup::Found(answer) => answer,
        Lookup::Missing | Lookup::Refused => None,
    }
}

/// The most heritage declarations one member lookup follows before refusing.
const MAX_MEMBER_HERITAGE_DEPTH: usize = 16;

/// One member lookup over a declaration and its heritage chain.
struct MemberQuery<'q, 'a, 'g> {
    snapshot: &'a AnalysisSnapshot,
    surface: &'q SdkSurface<'a, 'g>,
    member: &'q str,
    arity: usize,
    /// The declarations on the current chain: a cycle names no further member.
    visiting: HashSet<(std::path::PathBuf, TextRange)>,
}

impl<'q, 'a, 'g> MemberQuery<'q, 'a, 'g> {
    /// Whether `decl` spells `member`, or what one of its bases spells.
    fn lookup(&mut self, decl: &SurfaceDecl, depth: usize) -> Lookup {
        if depth >= MAX_MEMBER_HERITAGE_DEPTH {
            return Lookup::Refused;
        }
        let identity = (decl.module.path.clone(), decl.name_range);
        if !self.visiting.insert(identity.clone()) {
            return Lookup::Refused;
        }
        let answer = self.lookup_in_declaration(decl, depth);
        self.visiting.remove(&identity);
        answer
    }

    fn lookup_in_declaration(&mut self, decl: &SurfaceDecl, depth: usize) -> Lookup {
        let Some(file) = parsed_file(self.snapshot, &decl.module.path) else {
            return Lookup::Missing;
        };
        let Some(container) = item_by_name_range(file.items(), decl.name_range) else {
            return Lookup::Missing;
        };
        let named = container
            .members
            .iter()
            .filter(|item| item.name.as_deref() == Some(self.member))
            .collect::<Vec<_>>();
        // A field with the member's name is a property, not a method: the
        // call's declaration is not that item nor a base method it hides, so
        // the chain cannot prove a parameter list here.
        if named.iter().any(|item| item.kind != ItemKind::Function) {
            return Lookup::Found(None);
        }
        // The nearest declaration shadows every base: when it is ambiguous or
        // arity-incompatible the call's declaration is not provable here, and a
        // farther base must not answer in its place.
        if !named.is_empty() {
            return Lookup::Found(one_accepting(&file.text, &named, self.arity));
        }

        let heritage = self.surface.heritage_of(decl);
        let mut bases = Vec::new();
        let mut unresolved = false;
        for base in heritage.iter().filter(|base| !base.implements) {
            match resolve_base(self.surface, decl, &base.written) {
                Some(base) => bases.push(base),
                None => unresolved = true,
            }
        }
        if unresolved {
            // A base the surface cannot resolve could declare (or shadow) the
            // member: silence instead of answering from a shorter chain.
            return Lookup::Found(None);
        }
        if !bases.is_empty() {
            let mut answers = Vec::new();
            let mut refused = false;
            for base in &bases {
                match self.lookup(base, depth + 1) {
                    Lookup::Found(answer) => answers.push(answer),
                    Lookup::Missing => {}
                    Lookup::Refused => refused = true,
                }
            }
            if refused {
                // A refused base may declare or shadow the member: an answer
                // read from the shorter part of the chain is not a proof, so
                // the refusal propagates instead of falling through to an
                // `implements` default.
                return Lookup::Refused;
            }
            match answers.len() {
                0 => {}
                1 => return Lookup::Found(answers.pop().expect("one answer")),
                _ => return Lookup::Found(None),
            }
        }

        let mut defaults = Vec::new();
        let mut unresolved_interface = false;
        for base in heritage.iter().filter(|base| base.implements) {
            let Some(base) = resolve_base(self.surface, decl, &base.written) else {
                unresolved_interface = true;
                continue;
            };
            let Some(member_surface) = self.surface.member_of(&base, self.member) else {
                continue;
            };
            if !member_surface
                .signatures
                .iter()
                .any(|signature| signature.has_body)
            {
                continue;
            }
            defaults.push(declared_member_parameters(
                self.snapshot,
                &member_surface.declaration,
                self.member,
                self.arity,
                true,
            ));
        }
        if unresolved_interface {
            // An interface the surface cannot resolve could provide the same
            // default: silence instead of choosing among a shortened set.
            return Lookup::Found(None);
        }
        match defaults.len() {
            0 => Lookup::Missing,
            1 => Lookup::Found(defaults.pop().expect("one answer")),
            _ => Lookup::Found(None),
        }
    }
}

/// The single type declaration a heritage entry names.
///
/// A non-nominal entry, an unresolved name, an ambient module object or a name
/// with several declaration sites is not one base whose members could be read.
fn resolve_base(
    surface: &SdkSurface<'_, '_>,
    decl: &SurfaceDecl,
    written: &SurfaceType,
) -> Option<SurfaceDecl> {
    let SurfaceType::Name { path, .. } = written else {
        return None;
    };
    let name = path.join(".");
    let mut candidates = surface.resolve_group_in(&decl.module, &name);
    candidates.retain(|candidate| !candidate.module_surface && is_heritage_container(candidate));
    let mut identities = HashSet::new();
    candidates.retain(|candidate| {
        identities.insert((candidate.module.path.clone(), candidate.name_range))
    });
    (candidates.len() == 1).then(|| candidates.remove(0))
}

/// The structured parameters of the declaration site of a `member` surface.
fn declared_member_parameters(
    snapshot: &AnalysisSnapshot,
    declaration: &SurfaceDecl,
    member: &str,
    arity: usize,
    default_only: bool,
) -> Option<DeclaredParameters> {
    let file = parsed_file(snapshot, &declaration.module.path)?;
    let container = item_by_name_range(file.items(), declaration.parent_name_range?)?;
    let candidates = container
        .members
        .iter()
        .filter(|item| item.kind == ItemKind::Function && item.name.as_deref() == Some(member))
        .filter(|item| !default_only || item.body_range.is_some())
        .collect::<Vec<_>>();
    one_accepting(&file.text, &candidates, arity)
}

/// The item whose name token is exactly `range`, searched depth-first.
fn item_by_name_range(items: &[Item], range: TextRange) -> Option<&Item> {
    for item in items {
        if item.name_range == Some(range) {
            return Some(item);
        }
        if let Some(found) = item_by_name_range(&item.members, range) {
            return Some(found);
        }
    }
    None
}

/// Whether `decl` is a declaration whose members a type can inherit.
fn is_heritage_container(decl: &SurfaceDecl) -> bool {
    matches!(
        decl.kind,
        ItemKind::Class | ItemKind::Struct | ItemKind::Interface
    )
}

/// The parameters of the function `name` (local or imported) accepting
/// `arity` arguments.
fn function_parameters(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    module: &Arc<LoadedModule>,
    name: &str,
    arity: usize,
) -> Option<DeclaredParameters> {
    let local = parsed_file(snapshot, &module.path)?;
    match functions_in(&local, name, arity) {
        Lookup::Found(answer) => return answer,
        Lookup::Missing => {}
        Lookup::Refused => return None,
    }
    let resolved = resolve_import(graph, module, name)?;
    let target = parsed_file(snapshot, &resolved.path)?;
    let declared = resolved.name.as_deref().unwrap_or(name);
    match functions_in(&target, declared, arity) {
        Lookup::Found(answer) => answer,
        Lookup::Missing | Lookup::Refused => None,
    }
}

/// The parameters of the constructor of the class/struct `name` (local or
/// imported) accepting `arity` arguments.
fn constructor_parameters(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    module: &Arc<LoadedModule>,
    name: &str,
    arity: usize,
) -> Option<DeclaredParameters> {
    let local = parsed_file(snapshot, &module.path)?;
    match constructors_in(&local, name, arity) {
        Lookup::Found(answer) => return answer,
        Lookup::Missing => {}
        Lookup::Refused => return None,
    }
    let resolved = resolve_import(graph, module, name)?;
    let target = parsed_file(snapshot, &resolved.path)?;
    let declared = resolved.name.as_deref().unwrap_or(name);
    match constructors_in(&target, declared, arity) {
        Lookup::Found(answer) => answer,
        Lookup::Missing | Lookup::Refused => None,
    }
}

/// Whether a name resolved in the file the lookup read, and what it answered.
///
/// `Missing` is "no declaration of that name is in this file" — the caller may
/// then look at the name's import target. `Found(None)` is "the declaration is
/// here but does not answer" (no arity-compatible candidate, an ambiguous group,
/// an unreadable source): an import of the same name must not shadow a local
/// declaration that exists, so the caller stops. `Refused` is "the heritage
/// chain cannot be read to its end" (a cycle, the depth bound, or a base the
/// surface does not resolve into one container): the declaration group is not
/// proven absent, so no other source may answer in its place either.
enum Lookup {
    Found(Option<DeclaredParameters>),
    Missing,
    Refused,
}

/// The `name` function's arity-compatible declaration in `file`.
fn functions_in(file: &ParsedItems, name: &str, arity: usize) -> Lookup {
    let candidates = file
        .items()
        .iter()
        .filter(|item| item.kind == ItemKind::Function && item.name.as_deref() == Some(name))
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Lookup::Missing;
    }
    Lookup::Found(one_accepting(&file.text, &candidates, arity))
}

/// The `name` class/struct's constructor in `file`.
fn constructors_in(file: &ParsedItems, name: &str, arity: usize) -> Lookup {
    let classes = file
        .items()
        .iter()
        .filter(|item| is_type_container(item) && item.name.as_deref() == Some(name))
        .collect::<Vec<_>>();
    if classes.is_empty() {
        return Lookup::Missing;
    }
    let candidates = classes
        .iter()
        .flat_map(|class| class.members.iter())
        .filter(|item| {
            item.kind == ItemKind::Function && item.name.as_deref() == Some("constructor")
        })
        .collect::<Vec<_>>();
    Lookup::Found(one_accepting(&file.text, &candidates, arity))
}

/// The declaration `name` binds in `module` itself, or the one its import
/// binding resolves to.
fn resolve_import(
    graph: &ModuleGraph<'_>,
    module: &Arc<LoadedModule>,
    name: &str,
) -> Option<ResolvedDeclaration> {
    let binding: &ImportBinding = module
        .tree
        .imports
        .iter()
        .find(|binding| binding.binding == name)?;
    graph.resolve_binding(module, binding)
}

/// The one candidate accepting `arity` arguments, with its parameter facts.
///
/// Two arity-compatible declarations are an ambiguity the inference answer's
/// selection owns — not this reader's — so it answers nothing.
fn one_accepting(text: &str, candidates: &[&Item], arity: usize) -> Option<DeclaredParameters> {
    let mut matching = candidates.iter().filter(|item| accepts_arity(item, arity));
    let first = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    Some(parameters_of(text, first))
}

/// One declaration's structured parameter facts and bounded header.
fn parameters_of(text: &str, item: &Item) -> DeclaredParameters {
    let parameters = item
        .signature
        .as_ref()
        .map(|signature| signature.parameters.as_slice())
        .unwrap_or_default();
    DeclaredParameters {
        names: parameters
            .iter()
            .map(|parameter| parameter.binding.name.clone())
            .collect(),
        rest: parameters
            .iter()
            .map(|parameter| parameter.is_rest)
            .collect(),
        detail: declaration_header(text, item),
    }
}

/// The declaration's own header text: its name through the parameter list's
/// closing `)`, bounded by [`MAX_DECLARATION_HEADER_CHARS`].
fn declaration_header(text: &str, item: &Item) -> Option<String> {
    let signature = item.signature.as_ref()?;
    let start = usize::from(item.name_range?.start());
    let end = usize::from(signature.parameters_range.end());
    text.get(start..end).map(bound_header)
}

/// The longest declaration header this reader publishes (characters).
const MAX_DECLARATION_HEADER_CHARS: usize = 300;

/// `header` cut to [`MAX_DECLARATION_HEADER_CHARS`] with an explicit marker.
fn bound_header(header: &str) -> String {
    if header.chars().count() <= MAX_DECLARATION_HEADER_CHARS {
        return header.to_string();
    }
    let mut bounded = header
        .chars()
        .take(MAX_DECLARATION_HEADER_CHARS)
        .collect::<String>();
    bounded.push('…');
    bounded
}

/// Whether `item` declares a parameter list that can accept `arity`
/// arguments.
///
/// A call may supply fewer arguments than declared when every omitted trailing
/// parameter is omittable (`?`, a default initializer, or a rest parameter),
/// and more when the declaration ends in a rest parameter. Both are ordinary
/// call shapes — a unique constructor with `constructor(a, ...rest)` called
/// with one argument is not an arity mismatch — so refusing them would silence
/// a declaration the call really names.
fn accepts_arity(item: &Item, arity: usize) -> bool {
    let Some(signature) = item.signature.as_ref() else {
        return false;
    };
    let parameters = &signature.parameters;
    if parameters.len() == arity {
        return true;
    }
    if parameters.len() < arity {
        return parameters.last().is_some_and(|last| last.is_rest);
    }
    parameters[arity..].iter().all(|parameter| {
        parameter.is_optional || parameter.initializer_range.is_some() || parameter.is_rest
    })
}

/// Whether `item` declares a type whose members are methods and a constructor.
fn is_type_container(item: &Item) -> bool {
    matches!(item.kind, ItemKind::Class | ItemKind::Struct)
}

/// One file's own parsed items and text, read through the snapshot's shared
/// parse entry.
struct ParsedItems {
    text: Arc<str>,
    output: Arc<crate::syntax::ParseOutput>,
}

impl ParsedItems {
    fn items(&self) -> &[Item] {
        &self.output.module.items
    }
}

/// [`ParsedItems`] for `path`, or `None` when the snapshot publishes no text
/// or parse for it.
fn parsed_file(snapshot: &AnalysisSnapshot, path: &Path) -> Option<ParsedItems> {
    let file = snapshot.file_id_for_path(path)?;
    let parsed: Arc<ParsedFile> = snapshot.parse_id(file)?;
    let text = snapshot.text(file)?;
    Some(ParsedItems {
        text,
        output: Arc::clone(&parsed.output),
    })
}
