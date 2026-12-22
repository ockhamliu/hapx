//! Cross-file navigation core (gap plan task N1): use-site binding and
//! occurrence collection over the module graph.
//!
//! One [`Navigation`] is built per request; it owns a [`ModuleGraph`] over
//! the request's snapshot and answers the navigation questions:
//!
//! * [`Navigation::anchor`] — what the identifier under the caret binds:
//!   a same-file declaration (lexical, innermost scope first, member
//!   fallback last), or an import binding resolved across files. A local
//!   declaration shadows an import binding of the same name (module scope
//!   and nested scopes alike); the import binding token itself always
//!   resolves to its import.
//! * [`Navigation::definition`] — the declaration location, possibly in
//!   another file. Unresolvable imports fall back to the in-file binding
//!   token (the pre-N1 behavior); an unresolvable position answers `None`.
//! * [`Navigation::occurrences`] — every identifier occurrence whose
//!   use-site binding resolves to the queried symbol, tagged with its role
//!   (declaration, import specifier, plain use) so `references` reports
//!   exact use sites across files and `rename` can skip the tokens that
//!   must not be rewritten (the alias side of an aliased import). The
//!   enumeration walks the snapshot's **file table** — the published inputs
//!   plus the open documents — so a preloaded project's closed importer is
//!   rewritten too, not only the documents the editor happens to hold.
//! * [`Navigation::rename_requires_complete_project`] — whether the rename
//!   set can only be trusted against a complete file table: the fail-closed
//!   gate of the fail-closed rename rule, consumed by [`super::rename`]. Its edges are the
//!   import binding, the export row that sources the declaration, the
//!   exported local alias
//!   ([`Navigation::rename_refuses_exported_local_alias`]), and a type-body
//!   member whose same-named accesses in another file cannot be resolved
//!   ([`Navigation::first_unprovable_member_use`]).
//!
//! A **type body's member** is a document symbol rather than a lexical
//! binding, so its occurrences are read with member resolution on both sides
//! of the request: the caret's own name token binds the member it spells
//! ([`type_body_member_at`], whatever same-named binding stays visible there),
//! and every same-named token of the table is classified by what it can be
//! **proven** to read ([`Navigation::member_spelling`]) — a member's own
//! declaration token, a property access whose receiver is the member's own type
//! body (`this.m`, `new C().m`, `C.m`, `ns.C.m`, `b.m` with `b: C`), an object
//! binding pattern key (`const { m } = new C()`, its local kept by the edit's
//! `new: m` spelling) or a string-key access (`new C()['m']`).
//!
//! The proof is what keeps the classification honest in both directions. A
//! proven spelling joins the member's set; an access this layer cannot prove is
//! **not** swallowed into it: in the
//! declaring file it keeps the historical lexical rule, and every other file
//! fails closed. A pattern key or string key this layer cannot prove fails
//! closed in **both** files, because no lexical rule ever read those spellings
//! and dropping one would be the silent partial edit the R0 rule forbids.
//!
//! A **namespace path** — `route.unit`, `outer.route.unit`, `E.A` — is
//! resolved from its qualifier down
//! ([`Navigation::qualified_namespace`]): the head must name a namespace/enum
//! declaration of this file that is in scope at the occurrence, every segment
//! before the last must be that container's own child of a container kind, and
//! the last segment must be the member the token spells, in the occurrence's own
//! declaration space. A qualifier of a proven path answers the container it
//! heads, so a namespace's declaration and the qualifiers binding it are one
//! symbol even when a same-named function group would win the bare-name lookup,
//! and a member rename never rewrites a qualifier. A path this layer can prove
//! names a container but no such member — and a qualifier it cannot resolve — is
//! refused (the token stays unresolved) rather than bound to a same-named
//! declaration of another scope, which is what used to merge two namespaces'
//! same-named members, an enum member with a module binding, and `route.unit`
//! with the `route` function group (`R0-QUALIFIED-MEMBER-RESOLUTION`). A body's
//! members are in scope inside that body only, and a **nested** namespace's head
//! only inside the body that declares it.
//!
//! The **cross-file half** of a qualified member (`import { N } from './lib'` +
//! `N.v`, the alias and whole-module spellings alike) is resolved by
//! [`Navigation::imported_qualified_member`] through the shared namespace-member
//! reader, and its uses in other files are enumerated by
//! [`Navigation::qualified_member_uses_in_other_files`]; a spelling that reaches
//! the declaring module without resolving the member — a deeper chain
//! (`M.NS.v`), or a whole-module alias of a module the namespace is nested in —
//! fails closed through
//! [`Navigation::first_unprovable_qualified_member_use`]
//! (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`). The same reader follows a
//! **barrel-aliased deeper chain** (`export * as ns from './lib'` +
//! `M.ns.pick`) transitively through whole-module re-export hops, under a
//! deterministic hop budget, so the use is enumerated, the caret anchors the
//! declaration it proves, or the chain refuses — never a partial edit
//!
//! An **object literal's property** (`{ pick: 1 }`, `{ pick() {} }`,
//! `{ get pick() {} }`, the shorthand `{ pick }`) is a symbol of its own, keyed
//! by its key token (`R0-OBJECT-PROPERTY-SYMBOL`): the caret anchors the key
//! ([`Navigation::property_anchor`]) and the occurrence scan
//! ([`Navigation::object_property_occurrences`]) collects the key and every
//! access, string key or binding pattern key this layer can prove reads the same
//! literal — `o.pick`, `this.pick` inside the literal's own method,
//! `o['pick']`, `const { pick } = o`. A spelling it cannot place refuses the
//! property rename ([`Navigation::first_unprovable_object_property_use`]), and a
//! literal whose **value** another file can bind
//! ([`Navigation::object_property_export_route`]) refuses in every table state,
//! because the far file never names the literal. An object *type*'s member and a
//! receiver this layer cannot read stay unanswered.
//!
//! A **contextual object literal's key** (`const value: Count = { pick: 0 }`,
//! `this.value = { pick: 1 }`) is the member its literal's **written context**
//! names, not the literal's inferred property: the context is read
//! from the source shape alone — a declarator/parameter annotation, or the
//! assignment target's own declared type, through `type X = …` aliases and
//! imports — and the key joins the member's occurrence set
//! ([`Navigation::contextual_object_key_context`]). A context this layer cannot
//! pin to one body (a union containing the member, an unreadable annotation) is
//! a refusal, never a silently dropped key; an inferred or neutral literal's
//! key keeps its own property symbol.
//!
//! A **union value's member** (`function make(): Box | Other; make().run()`) is
//! the union of its constituents' members: the caret answers one member per
//! constituent it can name and refuses the whole answer when one cannot be
//! placed, so a rename rewrites every branch rather than a partial edit of the
//! first. The value-flow **member read** (`makeHolder().box.run()` with
//! `makeHolder(): Holder | OtherHolder`) carries the several bodies through the
//! same path ([`member_read`]), and the occurrence scan classifies the access
//! the union shares for every constituent ([`Navigation::member_spelling`])
//! (`R0-MEMBER-RECEIVER-UNION-CARET`). The constituents may be declared in
//! **other files**: the union is not an in-file shape, so both halves —
//! the bodies the type axis carries and the anchor the caret produces — name a
//! constituent's member in the file that declares it, and the scan enumerates
//! an importer that reaches the member through a **member read** of a value the
//! declaring module publishes, even when that importer never names the
//! declaring body.
//!
//! Roles and rename behavior follow the tsserver conventions: renaming an
//! exported symbol rewrites the declaration, the export/re-export
//! specifiers, and every use site that binds it unaliased; renaming an
//! aliased import binding (`import { a as b }`) rewrites only the alias and
//! its uses in that file. Aliased-ness is a span property: the two specifier
//! tokens of `import { a as a }` are distinct spans even though both spell
//! `a`, so the alias stays local there too, while the unaliased `import { x }`
//! serves both roles with one token. Both tokens of an aliased binding
//! navigate to the remote export: the alias token (the local binding) and the
//! imported-name token (a reference to the exported name). Renaming follows
//! the token: from the alias it stays local, from the imported-name token it
//! renames the whole chain so the specifier keeps spelling the renamed export.
//! Rename sets never carry an edit on an empty span: occurrences that stand
//! for no identifier token (the declaration side of an anonymous `export
//! default`, a whole-module target) are skipped instead of splicing text in.
//!
//! A **container alias** — `export { X as ns } from './lib'`, and its
//! import-forwarded spelling — publishes the declaration under a name of its
//! own, and that name is a spelling of the same symbol: renaming `X` rewrites
//! the clause's imported-name token, its exported alias, every importer of the
//! alias, and the alias reached through a whole-module target
//! (`import * as M from './barrel'; M.ns`), so the barrel and its importers can
//! never disagree about the name. The unaliased clause (`export { X }`)
//! is the same set with the two tokens collapsed, and the fixed publication
//! name `default` is not a symbol spelling and stays. A caret on the clause's
//! **own tokens** anchors the declaration the clause forwards to — the same
//! declaration the rename set is built from — and a clause whose forward cannot
//! be resolved, or cannot be enumerated faithfully, refuses in words rather than
//! answering a silent `None` or a partial edit (, [`re_export`]).
//!
//! The local alias is only *provably* local while it stays private: an export
//! clause that names it (`export { choose }`, `export { other as choose }`,
//! `export default choose`, a re-export clause) turns it into an exported name
//! other files bind, and the specifier token the local set rewrites is then
//! that exported name — or, for `export { other as choose }`, the set rewrites
//! the exported name by spelling. No file table repairs a local edit set that
//! cannot hold the importers of an exported name, so such an anchor is refused
//! in every table state
//! ([`Navigation::rename_refuses_exported_local_alias`]), and the same shape
//! also fails the completeness predicate.

//! # The family's module map (`R2-FEATURE-NAV-SPLIT`)
//!
//! Forty-seven modules, one responsibility each, none over 1,100 lines
//! (`tests/architecture/layer_guard.rs` pins the count and the ceiling). A new
//! shape is added by adding a reader **at its layer**, not by reaching across.
//!
//! ## Dependency direction
//!
//! * **The vocabulary is [`model`]'s.** Every type two modules pass between them
//!   is declared in [`model`] and nowhere else, and `model` names no other family
//!   module, so the arrow never comes back.
//! * **Free functions point one way**: a module may call the free functions of
//!   the modules *below* it — `model` → `tokens` → `type_syntax` →
//!   `type_annotation` → `syntax_regions` → `containers` → `declaration_lookup`
//!   → `identity`/`declaration_identity`/`value_shape` →
//!   `object_literal`/`spelling`/`verdict` → `contextual` → `proof` → `heritage`/
//!   `value_export` → `value_reachability`, with
//!   `rename_set`/`scan`/`property`/`qualified`/`re_export`/`anchor`/
//!   `cross_file_scan`/`sdk_surface` on top.
//!
//!   Two back edges are model-level, not accidents: **`anchor` ↔ `proof`** (an
//!   anchor is a receiver, and a receiver is only provable against the anchor it
//!   came from) and **`member_read`** (the union member read composes `identity`
//!   and `verdict`, and both call it back, so the caret and the scan answer the
//!   same constituents).
//! * **Inherent methods are the type's**, not a module's: an `impl` block may sit
//!   anywhere and any module may call it. The layering constrains the free
//!   functions and the shared types.
//!
//! Each module's own docs state its surface; the ownership list is not repeated
//! here.
//!
//! ## The axes
//!
//! The three semantic axes each have **one documented entry**, and each entry's
//! clauses are enumerable data:
//!
//! * **receiver classification** — [`Receiver`] is the verdict, and
//!   [`proof::RECEIVER_CLAUSES`] names which reader decides which shape;
//! * **type-body resolution** — [`identity::TYPE_BODY_CLAUSES`] is the registry
//!   that turns a receiver into a type body's declaration identity;
//! * **member spelling** — [`spelling::SPELLING_CLAUSES`] is the registry of the
//!   spellings [`spelling::member_spelling`] recognises.
//!
//! `tests/architecture/layer_guard.rs` pins each registry's length, so adding a
//! shape is an explicit edit of the literal.

mod anchor;
mod annotation;
mod containers;
mod contextual;
pub(crate) use self::contextual::{
    CallContextualKeyMember, CallContextualKeyMemberResult, InferredCallContextualKeyMember,
    UnionNarrowing, contextual_string_key_identifier, has_omitted_receiver,
};
mod cross_file_scan;
mod declaration_identity;
mod declaration_lookup;
mod dynamic_import;
mod factory;
mod heritage;
mod identity;
mod importers;
mod keyword;
mod member_read;
mod model;
mod object_literal;
mod proof;
mod property;
mod publications;
mod qualified;
mod re_export;
mod rename_set;
mod scan;
mod sdk_surface;
mod spelling;
mod syntax_regions;
mod targets;
pub(crate) mod tokens;
mod type_annotation;
mod type_syntax;
mod value_export;
mod value_reachability;
mod value_shape;
mod verdict;
mod work;

pub(crate) use self::dynamic_import::{
    ModuleSpecifierTarget, module_specifier, module_target_range,
};
pub(crate) use self::model::{
    Anchor, DefinitionCardinality, EditShape, Occurrence, OccurrenceScope, RenameMode, Role,
    SymbolIdentity, UnprovableMemberUse, ValueExportRoute,
};

// The per-request grouped work counters: the request layer installs
// one scope around a references worker and puts the reading in its trace.
#[cfg(debug_assertions)]
pub(crate) use self::work::{measure_navigation_work, record_posting_view};
pub(crate) use self::work::{
    record_ambient_candidate_file, record_ambient_candidate_paths, record_ambient_only_clause_skip,
    record_arkui_component_surface_file, record_clause_posting_hit, record_clause_posting_miss,
    record_clause_residue_file, record_documentation_candidate_file,
    record_documentation_candidate_paths, record_documentation_exact_fallback,
    record_exact_fallback_file, record_exact_fallback_scan, record_qualified_alias_scan,
    record_scoped_clause_candidate, record_scoped_clause_file, record_scoped_fallback_scan,
};

// The named re-export clause refusal travels to the rename adapter, which turns
// its reason into the message the client reads — the same projection
// [`UnprovableMemberUse`] takes.
pub(crate) use self::re_export::{ReExportClauseRefusal, ReExportRefusal};

// The shared target query's answer travels to the protocol projection in
// `features/navigation_targets.rs`; the family keeps its coordinates.
pub(crate) use self::targets::TargetAnswer;

// The one value/type-position gate for import bindings: the family's
// caret candidate construction consumes it, and so do the two features outside
// the family that answer a name from the in-file binder alone — hover and
// completion, in both their bare-name and their member-receiver questions — so
// no feature derives the value/type decision again.
pub(crate) use self::declaration_lookup::{
    import_binding_is_hidden, symbol_answers_at, visible_declaration_at,
};

// The family-internal vocabulary of the axes, re-exported for the same reason:
// a sibling writes `super::Side`, and `model` stays the one declaration site.
// Private, which in Rust means "visible to this module and its descendants" —
// exactly the family — so the re-export never widens the item's own visibility.
use self::declaration_lookup::{declaring_name, member_declaration, symbol_of_identity};
pub(crate) use self::model::AnchorTarget;
use self::model::{
    AliasWalk, ClassBindings, DestructuredKey, MemberProof, MemberScan, MemberSpelling,
    ObjectLiteralContext, ObjectProperty, ObjectPropertySpelling, PatternSource, PropertyAnchor,
    Qualified, Receiver, Side, Undecided,
};

use crate::analysis::module_graph::{LoadedModule, ModuleGraph};
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::symbol::{Namespace, SymbolKind};
use crate::base_db::FileId;
use crate::index::posting::OccurrencePosting;
use crate::syntax::{Token, ast::ItemKind};
use crate::text::TextRange;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

/// The per-request navigation core over one snapshot.
pub(crate) struct Navigation<'a> {
    pub(super) snapshot: &'a AnalysisSnapshot,
    pub(super) graph: ModuleGraph<'a>,
    /// One SDK declaration/type memo for the whole occurrence query, rather
    /// than rebuilding every inherited member surface for each access token.
    pub(super) sdk_modules: crate::analysis::sdk_surface::ModuleCache,
    /// The lexed tokens of one file, memoized per request: resolving a
    /// **qualified** spelling (`route.unit`) needs the token run around the
    /// occurrence (the `.` before a member name, the chain it belongs to), and
    /// the occurrence scan asks the resolver once per token of a file, so
    /// re-lexing per question would make one scan quadratic.
    pub(super) tokens: RefCell<HashMap<PathBuf, Arc<[Token]>>>,
    /// ArkUI component callee ranges by file id for this request. The component
    /// question is asked for every same-named token, while the published parse
    /// and call-head walk are one fact per file. The hash set answers the
    /// membership check without a linear scan of all component calls.
    pub(super) arkui_component_callees: RefCell<HashMap<FileId, Rc<HashSet<TextRange>>>>,
    /// The occurrence posting the request may read, when the session holds a
    /// persistent generation **of this very snapshot**.
    ///
    /// `None` is the common case: the persistent index is opt-in and the
    /// request layer only passes a posting whose revision matches the captured
    /// snapshot. The occurrence enumeration then answers exactly as it did
    /// before; a posting can only narrow the files it reads, never the
    /// occurrences it reports (`scan.rs`).
    pub(super) posting: Option<&'a OccurrencePosting>,
}

impl<'a> Navigation<'a> {
    pub(crate) fn new(snapshot: &'a AnalysisSnapshot) -> Navigation<'a> {
        Navigation::with_posting(snapshot, None)
    }

    /// [`new`](Self::new) plus the generation's occurrence posting.
    ///
    /// The caller owns the revision check: a posting built from another
    /// snapshot's rows must not be passed here (`PersistentIndex::posting`
    /// pairs the two, and the request table compares the pair).
    pub(crate) fn with_posting(
        snapshot: &'a AnalysisSnapshot,
        posting: Option<&'a OccurrencePosting>,
    ) -> Navigation<'a> {
        Navigation {
            snapshot,
            graph: ModuleGraph::new(snapshot).with_export_root_memo(),
            sdk_modules: crate::analysis::sdk_surface::ModuleCache::default(),
            tokens: RefCell::new(HashMap::new()),
            arkui_component_callees: RefCell::new(HashMap::new()),
            posting,
        }
    }

    /// The module a namespace-import anchor names, when the anchor's resolved
    /// declaration is a whole module rather than an exported name.
    pub(crate) fn definition_module_target(&self, anchor: &Anchor) -> Option<Arc<LoadedModule>> {
        match &anchor.target {
            AnchorTarget::Imported {
                resolved: Some(resolved),
                ..
            } if resolved.module_target => Some(Arc::clone(&resolved.file)),
            AnchorTarget::Imported {
                resolved: Some(_), ..
            }
            | AnchorTarget::Imported { resolved: None, .. }
            | AnchorTarget::Local { .. } => None,
        }
    }

    /// The declaration identity the anchor's symbol names, when it is one
    /// declaration this crate can key on.
    ///
    /// An unresolved import binding has an identity only inside its own clause,
    /// and a union-receiver anchor names several members (no single callable),
    /// so both answer `None` and a caller that needs one identity fails closed.
    pub(crate) fn anchor_declaration_identity(
        &self,
        anchor: &Anchor,
    ) -> Option<(PathBuf, TextRange)> {
        if !anchor.union_members.is_empty() {
            return None;
        }
        match self.identity(anchor) {
            SymbolIdentity::Declaration { path, name_range } => Some((path, name_range)),
            SymbolIdentity::Binding { .. } => None,
        }
    }

    /// The single or union declaration identities an exact reference answer
    /// can be keyed by. Project and SDK declarations share the same frozen
    /// input view. Unresolved bindings and whole-module aliases have no cache
    /// key independent of the request and answer `None`.
    pub(crate) fn cacheable_reference_identities(
        &self,
        anchor: &Anchor,
    ) -> Option<Vec<(PathBuf, TextRange)>> {
        if crate::analysis::arkui::is_this_receiver(&anchor.identifier.text)
            && matches!(anchor.target, AnchorTarget::Local { .. })
        {
            return None;
        }
        if self.module_alias_of_anchor(anchor).is_some() {
            return None;
        }
        let single_identity = if anchor.union_members.is_empty() {
            self.anchor_declaration_identity(anchor)
        } else {
            None
        };
        let mut identities = if let Some((path, name_range)) = single_identity {
            let declaring = self.graph.load(&path);
            let surface = crate::analysis::sdk_surface::SdkSurface::with_cache(
                self.snapshot,
                &self.graph,
                self.sdk_modules.clone(),
            );
            let anchor_space = anchor
                .file
                .namespaces
                .namespace_at(anchor.identifier.range.start());
            let ambient_group = declaring.as_ref().and_then(|declaring| {
                let name = declaring_name(declaring, name_range)?;
                let sites = self.graph.resolve_ambient_group(&name);
                if !sites
                    .iter()
                    .any(|site| site.path == path && site.name_range == name_range)
                {
                    return None;
                }
                Some(
                    sites
                        .into_iter()
                        .filter(|site| {
                            surface
                                .declaration_at(&site.file, site.name_range)
                                .is_some_and(|declaration| {
                                    declaration_has_space(declaration.kind, anchor_space)
                                })
                        })
                        .map(|site| (site.path, site.name_range))
                        .collect(),
                )
            });
            ambient_group.unwrap_or_else(|| vec![(path, name_range)])
        } else if !anchor.union_members.is_empty() {
            anchor.union_members.clone()
        } else {
            return None;
        };
        identities.sort_by(|(left_path, left), (right_path, right)| {
            left_path
                .cmp(right_path)
                .then_with(|| left.start().cmp(&right.start()))
                .then_with(|| left.end().cmp(&right.end()))
        });
        identities.dedup();
        Some(identities)
    }

    /// The declared spelling an anchor resolves to, for type-expression
    /// candidate selection. The final match remains the anchor's shared
    /// [`SymbolIdentity`], never this spelling.
    pub(crate) fn documentation_declaration_name(&self, anchor: &Anchor) -> Option<String> {
        let (path, name_range) = self.anchor_declaration_identity(anchor)?;
        let declaring = self.graph.load(&path)?;
        let name = declaring_name(&declaring, name_range)?;
        // SDK **members** carry JSDoc links too: `component/alphabet_indexer.d.ts`
        // documents its adaptive width as `[width]{@link CommonMethod#width}`,
        // and the vendor references answer includes that link. The link still
        // resolves to the member's own `(path, name_range)`; the declaration
        // form only decides whether the documentation surface is consulted.
        let sdk_member = self.snapshot.sdk.owns_declaration_path(&path)
            && member_declaration(&declaring, name_range).is_some();
        (self.is_documentation_type_declaration(&path, name_range)
            || sdk_member
            || self
                .graph
                .resolve_ambient_group(&name)
                .iter()
                .any(|site| site.path == path && site.name_range == name_range))
        .then_some(name)
    }

    fn is_documentation_type_declaration(
        &self,
        path: &std::path::Path,
        name_range: TextRange,
    ) -> bool {
        let Some(declaring) = self.graph.load(path) else {
            return false;
        };
        declaring
            .tree
            .item_at_name(name_range)
            .is_some_and(|item| documentation_type_kind(item.kind))
            || symbol_of_identity(&declaring, name_range.start(), name_range)
                .is_some_and(|symbol| symbol.kind == SymbolKind::TypeParameter)
            || crate::analysis::sdk_surface::SdkSurface::with_cache(
                self.snapshot,
                &self.graph,
                self.sdk_modules.clone(),
            )
            .declaration_at(&declaring, name_range)
            .is_some_and(|declaration| documentation_type_kind(declaration.kind))
    }

    /// Add documentation-link uses to an occurrence set and apply the single
    /// declaration-first ordering rule.
    pub(crate) fn append_documentation_occurrences(
        &self,
        occurrences: &mut Vec<Occurrence>,
        documentation: Vec<Occurrence>,
        include_declaration: bool,
    ) {
        occurrences.extend(documentation);
        Self::order_occurrences(occurrences, include_declaration);
    }

    /// The module graph this core reads: the request's own, so a request that
    /// also runs the cross-file candidate query
    /// ([`super::completion::import_candidate_groups`]) shares one graph
    /// instead of building a second (task `R2-REQUEST-CONTEXT`).
    pub(crate) fn graph(&self) -> &ModuleGraph<'a> {
        &self.graph
    }

    /// A facade session borrowing this core's graph, for the import/label
    /// leaves that no longer reach the graph or the label index directly.
    pub(super) fn semantics(&self) -> Semantics<'_, '_> {
        Semantics::with_graph(self.snapshot, &self.graph)
    }
}

fn documentation_type_kind(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Class
            | ItemKind::Struct
            | ItemKind::Interface
            | ItemKind::Annotation
            | ItemKind::Enum
            | ItemKind::EnumMember
            | ItemKind::TypeAlias
            | ItemKind::Namespace
    )
}

fn declaration_has_space(kind: ItemKind, space: Namespace) -> bool {
    match space {
        Namespace::Type => documentation_type_kind(kind),
        Namespace::Value => matches!(
            kind,
            ItemKind::Function
                | ItemKind::Const
                | ItemKind::Let
                | ItemKind::Var
                | ItemKind::Class
                | ItemKind::Struct
                | ItemKind::Enum
                | ItemKind::EnumMember
                | ItemKind::Field
                | ItemKind::Namespace
        ),
    }
}
