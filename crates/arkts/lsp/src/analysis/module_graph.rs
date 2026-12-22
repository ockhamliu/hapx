//! Module graph (ra-architecture §3.3 DefMap layer, gap plan task N1):
//! resolves import bindings across files and answers cross-file queries
//! about exports and reverse references.
//!
//! A [`ModuleGraph`] is built per request from one
//! [`AnalysisSnapshot`]. Completed full-module loads are shared by the host
//! across requests while the path's own parser and overlay identity stays the
//! same. A target edit, a changed target input, or another URI alias selected
//! for that path starts a fresh entry; unrelated open-document changes retain
//! the existing shell. Within one graph, loaded files are additionally memoized
//! so repeated lookups parse each file at most once.
//!
//! There are **two** reads of a file, and they are deliberately separate
//! queries with separate memos: [`ModuleGraph::load`] builds the whole module —
//! ItemTree, DefMap, binder, scope, namespace index, label index — and
//! [`ModuleGraph::imports_of`] builds only the file's import bindings, for the
//! one caller that reads nothing else of a target (the batch checker's
//! planner). Both start at the snapshot's single parse entry point, so the
//! parse itself is shared, counted once as `QueryKind::Parse` and cached
//! across requests; neither memo can answer for the other.
//!
//! File contents and directory listings come from the snapshot: an open
//! document wins (its text is authoritative for LSP-visible state), then the
//! frozen inputs a load published. Only when neither knows a path does the
//! graph consult the snapshot's [`LoaderIo`] provider — through the seam, never
//! `std::fs` — and [`ModuleGraph::seam_reads`] reports how often that happened.
//! A query over preloaded inputs therefore performs no IO at all, and repeating
//! it on the same snapshot repeats its answer. Non-UTF-8 or unreadable files do
//! not resolve (queries answer as if the import were unresolved; nothing
//! panics).
//!
//! Export resolution follows re-export chains (`export { x } from 'spec'`,
//! `export * from 'spec'`, `export * as ns from 'spec'`) with a visited
//! *path* guard, so circular imports terminate. The guard is a genuine path
//! stack: a module is on it only between its own frame's entry and the
//! matching exit, so a sibling branch (the next `export *` fallthrough) may
//! re-enter a module an earlier branch already left, and a frame that returns
//! early because the module could not be loaded leaves nothing behind. The
//! guard compares the lexical resolved paths; a symlinked directory can make
//! every hop a *fresh* path that still names the same physical file
//! (`./link/a` from a file inside `link -> .` resolves one `link` deeper each
//! time), so a chain also has a hard depth bound ([`MAX_EXPORT_CHAIN_DEPTH`])
//! and a per-query work bound ([`MAX_EXPORT_CHAIN_FRAMES`]). All three
//! mechanisms are deterministic and only ever cut off a chain (they answer
//! `None`, never a wrong target).
//!
//! Module identity is lexical: a file's identity is its resolved
//! [`PathBuf`]/URI, not its filesystem inode. A symlinked path and the real
//! path it points at are two modules with two documents, even though they
//! read the same bytes; queries answer for the identity the import
//! specifier resolved to.
//!
//! Reverse references enumerate **every file the VFS knows about** — published
//! inputs plus open documents — whose import bindings resolve to a target
//! file. That is complete for the file table the snapshot holds, and incomplete
//! for a project file no load has read and no editor has opened; a caller that
//! must not miss an importer (a project-wide rename) has to establish that the
//! file table is complete first. The function has no production caller yet
//! (gap plan task R3-WORKSPACE-OCCURRENCES owns the full index), so it is
//! documented here rather than silently trusted.
//!
//! The SDK's **ambient/global** surface — the names HarmonyOS makes visible
//! without an import (`Text`, `Column`, `Resource`), and the members of a
//! component's `<Name>Attribute` class — is read **by name** through the SDK
//! model's own declaration-driven index
//! ([`SdkModel::ambient_index`](crate::resolution::sdk::SdkModel::ambient_index)):
//! [`ModuleGraph::resolve_ambient`],
//! [`ModuleGraph::resolve_ambient_group`] and
//! [`ModuleGraph::resolve_ambient_attribute`] resolve one name by consulting
//! that index and loading only the declaring files of the queried name
//! (: a single-name query must not build a snapshot-wide ambient
//! index out of every published ambient file). The per-name answer is
//! memoized for the graph's lifetime from the snapshot's **frozen inputs
//! only** (an ambient file the loader never published is not part of the
//! surface), and it answers `None` for a snapshot with no SDK — see the
//! methods for the exact areas and the deliberately uncovered shapes.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use crate::analysis::brace_context::BraceContextIndex;
use crate::analysis::def_map::{DefMap, link_scopes};
use crate::analysis::item_tree::LocalId;
use crate::analysis::labels::LabelIndex;
use crate::analysis::namespace::NamespaceIndex;
use crate::analysis::query::{LoweredFile, ParsedFile, QueryKind};
use crate::analysis::scope::bind_module;
use crate::analysis::semantic_cache::{BinderBundle, SemanticSummary};
use crate::analysis::snapshot::{AnalysisSnapshot, OpenDocuments};
use crate::base_db::LayeredView;
use crate::resolution::imports::{
    ImportContext, ImportResolution, ImportVisibility, resolve_import_scoped_probed_in,
};
use crate::resolution::target::ModuleTarget;
use crate::syntax::ast::{DynamicImport, Item, ItemKind};
use crate::syntax::green::GreenElement;
use crate::syntax::kind::SyntaxKind;
use crate::syntax::{ParseOutput, TokenKind};
use crate::text::{Document, LanguageKind, TextPosition, TextRange, uri_to_path};

use super::item_tree::{
    self, ExportEntry, ExportSource, ImportBinding, ImportedName, ItemEntry, ItemTree,
};
use super::scope::Scope;
use super::scope::class_expression_bodies;
use super::symbol::Symbol;

/// Hard bound on the modules one re-export chain may put on its path
/// (including the module the query starts at). The path guard handles lexical
/// cycles; this bound additionally terminates a chain whose paths are all
/// distinct because a symlinked directory is traversed (`link -> .`), where
/// every hop appends another lexical component while staying on the same
/// physical file. A frame that would exceed the bound answers `None`.
const MAX_EXPORT_CHAIN_DEPTH: usize = 64;

/// Hard bound on the work one [`ModuleGraph::resolve_export`] query may
/// spend: the number of frames the query enters, across all branches. The
/// depth bound alone does not bound the work: with a path guard a
/// *reconvergent* fan-out (two barrels that both re-export a shared module,
/// chained through several levels) reaches one module by exponentially many
/// distinct routes, every one of them legal because no module repeats on a
/// single path. `8192` frames is orders of magnitude above a real barrel
/// structure — a failing query over an 8-level diamond ladder costs 1021 —
/// while keeping the worst case bounded; a query past the bound answers
/// `None`, the same conservative truncation the depth bound applies.
const MAX_EXPORT_CHAIN_FRAMES: usize = 8192;

/// Bound the number of completed root export answers one request retains.
const MAX_MEMOIZED_EXPORTS: usize = 2048;

/// The DFS state of one [`ModuleGraph::resolve_export`] query.
///
/// `path` is the chain's visited guard, and it is a genuine *path stack*: a
/// module is on it only between its own frame's entry and the matching exit.
/// [`with_frame`](Self::with_frame) brackets the frame's whole body, so the
/// `?` early returns inside a frame (an unloadable module, a dangling local
/// export entry) cannot unbalance it. An earlier revision pushed on entry but
/// popped only on the normal exit, which turned the guard into a leaky
/// accumulation: dead branches stayed on it — the frame's own pop removed the
/// leaked entry instead of its own path — so unloadable sibling branches
/// consumed the depth budget of the live frame and a chain that resolves was
/// refused (locked by
/// `unreadable_star_branches_do_not_consume_the_live_depth_budget`).
///
/// `frames` counts every frame this query has entered, across all branches.
/// It is deliberately *not* the path length: the depth bound applies to one
/// route ([`MAX_EXPORT_CHAIN_DEPTH`]), while the work bound applies to the
/// whole query ([`MAX_EXPORT_CHAIN_FRAMES`]).
#[derive(Default)]
struct ExportChain {
    path: Vec<PathBuf>,
    frames: usize,
}

impl ExportChain {
    /// Runs `frame` for `path` and returns its answer, or `None` when the
    /// chain may not enter it: the module is already on the current path (a
    /// lexical cycle) or one of the bounds is reached. The push and the pop
    /// bracket the call, so the stack is balanced whatever `frame` returns
    /// through.
    fn with_frame<T>(
        &mut self,
        path: &Path,
        frame: impl FnOnce(&mut ExportChain) -> Option<T>,
    ) -> Option<T> {
        if self.path.len() >= MAX_EXPORT_CHAIN_DEPTH || self.frames >= MAX_EXPORT_CHAIN_FRAMES {
            return None;
        }
        if self.path.iter().any(|visited| visited == path) {
            return None;
        }
        self.path.push(path.to_path_buf());
        self.frames += 1;
        let resolved = frame(self);
        self.path.pop();
        resolved
    }
}

/// One loaded file: parsed ItemTree, bound module scope, the file's DefMap
/// (three-space symbol table over the ItemTree), and the document used for
/// UTF-16 range conversion.
///
/// # The lowering is shared, not owned
///
/// [`tree`](Self::tree) and [`def_map`](Self::def_map) are the very `Arc`s the
/// host's semantic cache holds
/// ([`AnalysisSnapshot::semantic_summary_of`]): a file that is loaded and then
/// type-checked is lowered **once**, and the module graph is not a second owner
/// of that work. Both are immutable; every reader clones the `Arc` (or borrows
/// through it), never the value.
///
/// The binder fields beside them are shared the same way: they are
/// the other half of that same summary, so a load whose summary is resident
/// allocates nothing for them.
///
/// [`AnalysisSnapshot::semantic_summary_of`]: crate::analysis::snapshot::AnalysisSnapshot::semantic_summary_of
#[derive(Debug)]
pub struct LoadedModule {
    pub path: PathBuf,
    pub uri: String,
    /// Whether the file is an open snapshot document (its text is
    /// authoritative; a closed file was read from disk).
    pub open: bool,
    pub document: Document,
    pub tree: Arc<ItemTree>,
    /// The module scope tree, shared with every other load of this parse
    /// the binder half of the file's semantic summary, built once
    /// per parse by the host rather than once per request. `Arc<Scope>` reads
    /// exactly like `Scope` (it dereferences), and a hit clones a refcount
    /// instead of a scope tree.
    pub scope: Arc<Scope>,
    pub(crate) identifier_names: Arc<[String]>,
    pub(crate) may_contribute_globals: bool,
    /// The type bodies this file's **class expressions** open, beside the scope
    /// tree: `const C = class { m() {} }` declares no symbol in any scope, but
    /// its members are members, and the occurrence scan resolves them through
    /// this list ([`crate::analysis::scope::class_expression_bodies`]).
    pub expression_bodies: Arc<[Symbol]>,
    /// Which declaration space every identifier occurrence in the file
    /// occupies, read off the CST (see [`NamespaceIndex`]); navigation needs
    /// it so a type-parameter occurrence and a same-named value declaration
    /// never merge.
    pub namespaces: Arc<NamespaceIndex>,
    /// The file's `label:` declarations with their `break`/`continue`
    /// targets (see [`LabelIndex`]): labels are symbols of their own and must
    /// not resolve a same-named value declaration.
    pub labels: Arc<LabelIndex>,
    /// The statement-vs-expression context of the file's brace groups (see
    /// [`BraceContextIndex`]): the CST is the only place a label/case colon can
    /// be told from a ternary's, because the flat token run carries no
    /// statement context.
    pub braces: Arc<BraceContextIndex>,
    pub def_map: Arc<DefMap>,
    /// The expression-position dynamic imports the file's parse recorded, in
    /// source order.
    ///
    /// Private, and read only through
    /// [`ModuleGraph::dynamic_imports_of`]: the edge's *resolution* is this
    /// request's answer about the file, so a reader must ask the graph, not the
    /// parser record — the two differ exactly when the target is not published
    /// or the resolver's ladder cannot decide. The record itself is the parser
    /// outline's one extraction
    /// ([`crate::syntax::ast::Module::dynamic_imports`]); the load's closure
    /// walk reads the same list.
    dynamic_imports: Arc<[DynamicImport]>,
}

/// One module edge an inference can follow: the module and specifier that
/// declare it, and the entry file the resolver picked for it (
/// slice 2).
///
/// The target is part of the edge's identity, so a replacement entry file
/// (`lib.ets` appearing beside `lib.ts`) invalidates an answer computed over
/// the other one even when neither module's text changed.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct ModuleEdge {
    /// The declaring module's path.
    pub from: PathBuf,
    /// The specifier exactly as the declaring module spells it.
    pub specifier: String,
    /// The entry file the resolver selected for that specifier.
    pub target: PathBuf,
}

/// Deterministic edge order: a lookup and the bytes an entry is charged must
/// not depend on the order the walk visited modules in.
fn sort_edges(edges: &mut Vec<ModuleEdge>) {
    edges.sort_by(|a, b| {
        a.from
            .cmp(&b.from)
            .then_with(|| a.specifier.cmp(&b.specifier))
            .then_with(|| a.target.cmp(&b.target))
    });
    edges.dedup();
}

/// A resolved cross-file declaration: which file exports it, under which
/// span it is declared, and (for namespace/star targets) whether it stands
/// for the whole module.
#[derive(Debug, Clone)]
pub struct ResolvedDeclaration {
    pub path: PathBuf,
    pub uri: String,
    /// The declaration's own name; `None` when the target is a whole module.
    pub name: Option<String>,
    /// The identity of the declaration's group *where the group is
    /// canonicalizable*: the name token of its first declaration (see
    /// [`crate::analysis::symbol::Symbol::identity`]), which is what the
    /// navigation features key occurrences on. For a same-scope `function`
    /// overload group this is the first signature's token whatever the export
    /// table spelled; empty for whole-module targets.
    ///
    /// The guarantee stops there. A merged `var` group is **not**
    /// canonicalized (see [`ModuleGraph::resolve_export`]), so its range is
    /// whichever declaration the export table named — the later one for
    /// `export { state }` after `var state = 1; var state = 2;`. A caller that
    /// needs the group identity of a merged `var` must not rely on this range;
    /// the gap is pinned by
    /// `tests/analysis/overload_identity.rs::a_merged_var_export_is_not_canonicalized_and_the_gap_is_pinned`.
    pub name_range: TextRange,
    pub file: Arc<LoadedModule>,
    /// Whether the target is a whole module (namespace imports and
    /// `export * as ns`).
    pub module_target: bool,
}

/// The [`ItemEntry`] a resolved declaration names in its own file: the item
/// owning the resolved range, else the first item spelling the resolved name
/// (the canonicalized-range fallback a merged declaration group needs).
///
/// This is the declaration identity every reader of the export surface keys on:
/// the import catalog's row reader and [`ModuleGraph::resolve_export`]'s row
/// publication check both resolve a [`ResolvedDeclaration`] through it, so the
/// item a candidate describes and the item a row publishes cannot be two.
pub(crate) fn declaration_item(declaration: &ResolvedDeclaration) -> Option<&ItemEntry> {
    if let Some(item) = declaration
        .file
        .tree
        .items
        .iter()
        .find(|item| item.name_range == declaration.name_range)
    {
        return Some(item);
    }
    let name = declaration.name.as_deref()?;
    declaration.file.tree.find_by_name(name)
}

/// Whether a publishing site leaves the declaration it names a meaning at all,
/// per [`published_spaces`](super::item_tree::published_spaces) — the one
/// predicate the import catalog's keyed-row collection
/// ([`keyed_exports`](crate::analysis::imports::catalog)) and
/// [`ModuleGraph::resolve_export`]'s row selection both ask.
///
/// `type_only` is the site's own `type` modifier. `module_alias` marks the one
/// shape that publishes a **module** under the name rather than a declaration —
/// the keyed `export * as ns from '…'` row, or a star hop onto a target that
/// published such a name: the catalog publishes it as a namespace unless the
/// modifier emptied it, and there is no target declaration to ask the spaces
/// of. Any *other* row that resolves to a whole module publishes nothing (the
/// catalog records it as an unresolved export), and a declaration's own item
/// must be reachable — an empty `published_spaces` and an unreachable item are
/// equally "not published".
fn entry_publishes(declaration: &ResolvedDeclaration, type_only: bool, module_alias: bool) -> bool {
    if module_alias {
        return !type_only;
    }
    if declaration.module_target {
        return false;
    }
    declaration_item(declaration)
        .is_some_and(|item| !super::item_tree::published_spaces(item.spaces, type_only).is_empty())
}

/// Whether a keyed export row is the namespace-alias shape
/// (`export * as ns from '…'`), the one row whose publication is decided by its
/// own modifier instead of by a resolved declaration's spaces.
fn is_namespace_alias(entry: &ExportEntry) -> bool {
    matches!(entry.source, ExportSource::Star { .. })
}

/// What a caller that only needs a file's imports reads of it: its own
/// identity (the path it was asked for, and that path as a URI) and its
/// **import bindings** — exactly [`ItemTree::imports`], and nothing else.
///
/// This is the value of an imports-only load ([`ModuleGraph::imports_of`]):
/// the parse is the snapshot's single parse entry point, while the ItemTree,
/// DefMap, binder, scope, namespace index and label index a full
/// [`LoadedModule`] builds are all absent. The batch checker's planner is the
/// only consumer, and all it reads of a target is where the target is and which
/// specifiers it imports.
///
/// The bindings and the *resolvable* specifiers are deliberately two things.
/// [`imports`](Self::imports) is the clause walk's answer (what
/// [`ItemTree::imports`] holds, pinned by `tests/checker/planning.rs`);
/// [`planner_specifiers`](Self::planner_specifiers) is the **load's** specifier
/// set, read from the parser's own outline (`Module::items[].module_path`) —
/// the specifiers the load probed and published, and therefore the only ones
/// the planner may resolve without leaving the frozen inputs. The two still
/// disagree on one clause form, the one the outline marks malformed with no
/// specifier (`import x = require('…')`) while the clause walk still finds its
/// string token; resolving that is what made planning read the provider behind
/// the load's budget. (`import type X from '…'` used to be the second such
/// form; `R1-TYPE-ONLY-IMPORT-EDGE` taught the outline its specifier, so the
/// load now probes that ladder and the planner follows it.)
#[derive(Debug)]
pub struct ModuleImports {
    /// The path this record was asked for (the identity an import resolves
    /// against, exactly what [`ModuleGraph::load`]'s `LoadedModule::path` is).
    pub path: PathBuf,
    /// [`path`](Self::path) as a URI, spelled the one way
    /// [`path_to_uri`] spells it.
    pub uri: String,
    /// The file's import bindings, in source order — the same list
    /// [`ItemTree::imports`] holds for this file.
    pub imports: Vec<ImportBinding>,
    /// Parallel to [`imports`](Self::imports) and the same length: for each
    /// binding, the specifier the **load's own extraction** reported for the
    /// clause it came from, or `None` when the load reported none. Private so
    /// the two lists cannot drift: the only way to read it is
    /// [`planner_specifiers`](Self::planner_specifiers), which skips the
    /// `None`s.
    plan_specifiers: Vec<Option<String>>,
    /// Every module specifier the file names, in source order: the top-level
    /// import and re-export clauses plus every literal expression-position
    /// dynamic import.
    ///
    /// Wider than `plan_specifiers` on two counts, deliberately: planning
    /// resolves only the specifiers a clause **binding** reported, while a
    /// dependency relation must also follow `export … from` (a re-export chain
    /// is how one file's surface reaches a file that never imports it) and
    /// `import('…')` (the load follows both). Private like `plan_specifiers`,
    /// so the only way to read it is
    /// [`named_specifiers`](Self::named_specifiers).
    named_specifiers: Vec<String>,
}

impl ModuleImports {
    /// The path this record was asked for; what an import from this file
    /// resolves against.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The file's import bindings, in source order.
    pub fn imports(&self) -> &[ImportBinding] {
        &self.imports
    }

    /// The specifiers a planner may resolve, in source order: one per binding
    /// whose clause the **load's own extraction** reported a specifier for.
    ///
    /// This is the load's specifier set, not the clause walk's. It is what the
    /// load probed, so resolving these walks ladders the load already walked —
    /// and for a relative specifier it therefore stays inside the frozen
    /// inputs. A clause the load did not report (the one malformed form above)
    /// contributes nothing here, so the planner neither resolves it nor reads
    /// for it. The specifier text is the outline's own, so a divergence between
    /// the two extractions is a divergence in the *bindings* list, never in
    /// what the planner follows.
    ///
    /// It bounds *which* specifiers planning resolves; it does not by itself
    /// guarantee that resolution reads nothing, because a **package**
    /// specifier's entry probe needs a directory listing the load may have
    /// refused under its own directory budget (see
    /// [`CheckSession::planning_provider_reads`]).
    ///
    /// [`CheckSession::planning_provider_reads`]: crate::check::CheckSession::planning_provider_reads
    pub fn planner_specifiers(&self) -> impl Iterator<Item = &str> {
        self.plan_specifiers.iter().filter_map(Option::as_deref)
    }

    /// Every module specifier this file names, in source order: the top-level
    /// import and re-export clauses ([`Item::module_path`]) followed by the
    /// literal expression-position dynamic imports.
    ///
    /// This is the closure walk's own question — "which modules does this file
    /// name" — answered from the one record the outline publishes, so it is
    /// the relation the **load** followed and the only set a dependency proof
    /// may use. [`planner_specifiers`](Self::planner_specifiers) is narrower:
    /// it is what planning may resolve without leaving the frozen inputs, and
    /// a re-export clause or a dynamic import carries no planner edge. A
    /// caller that must know which files can read this one's surface uses
    /// *this* list, not the planner's.
    pub fn named_specifiers(&self) -> impl Iterator<Item = &str> {
        self.named_specifiers.iter().map(String::as_str)
    }
}

/// A DefMap-level cross-file resolution: the defining file and the
/// [`LocalId`] of the declaration the binding lands on (task N3: the same
/// target [`ResolvedDeclaration`] surfaces, keyed by ItemTree identity).
/// Whole-module targets (namespace imports, `export * as ns`) carry
/// `id: None`.
#[derive(Debug)]
pub struct ResolvedDef {
    pub file: Arc<LoadedModule>,
    pub id: Option<LocalId>,
    pub module_target: bool,
}

/// One importer edge: the file that binds a symbol of another file, its
/// binding, and where the binding resolves to.
///
/// `resolved` is always `Some` for an [`Importer`] the graph produces:
/// [`ModuleGraph::reverse_dependencies`] emits an edge only after the binding
/// resolved to the requested target. The field keeps `Option` for API
/// stability, but no caller can observe `None` today, so treating it as a
/// fallible lookup only adds an unreachable branch.
#[derive(Debug)]
pub struct Importer {
    pub file: Arc<LoadedModule>,
    pub binding: ImportBinding,
    pub resolved: Option<ResolvedDeclaration>,
}

/// One **dynamic import edge**: an expression-position `import('…')` a file
/// writes, and what the shared resolver established about it.
///
/// The edge is **typed** — a record with a verdict, not a bare `PathBuf` —
/// because the two facts a caller must never conflate are the same shape's two
/// outcomes: "this specifier resolved to this published module" and "this
/// dynamic import is not statically resolvable". A caller handed only a target
/// would read the second as the first and guess. The verdicts are exactly the
/// resolution ladder's own distinctions
/// ([`ImportProbe`](crate::resolution::imports::ImportProbe)): a probed
/// absence is not "could not establish", and neither is a published target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicImportEdge {
    /// The importing file's path: the edge's source.
    pub from: PathBuf,
    /// The whole `import(…)` span.
    pub range: TextRange,
    /// The specifier literal's own span, quotes included, when the argument is
    /// a string literal; `None` for a non-literal argument. This is the span a
    /// caret on the specifier is read against.
    pub specifier_range: Option<TextRange>,
    /// The specifier text (the literal's value), when the argument is a string
    /// literal.
    pub specifier: Option<String>,
    /// What the resolver established.
    pub resolution: DynamicImportResolution,
}

/// What the shared import ladder established about one [`DynamicImportEdge`].
///
/// The four outcomes are the fail-closed rule's whole vocabulary, and the
/// distinction between the last three is the point: only
/// [`NotFound`](Self::NotFound) is an *established absence*, and only
/// [`Resolved`](Self::Resolved) is an answer. [`NonLiteral`](Self::NonLiteral)
/// and [`Unestablished`](Self::Unestablished) mean the target is **unknown**,
/// which no consumer may read as "no such module".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DynamicImportResolution {
    /// The literal specifier resolved to a module **published in this
    /// snapshot**: the target file, which the edge's consumers may navigate
    /// to.
    Resolved(PathBuf),
    /// The argument is not a single string literal (a template, a variable, a
    /// call, a second argument, an empty list): the target is not statically
    /// known. Recorded, never guessed.
    NonLiteral,
    /// The ladder probed every candidate and established that the specifier
    /// names nothing (`probe.unlistable.is_empty()`): the same *probed
    /// absence* a static import's 4002 reports, and a fact a caller may act on
    /// as "there is no such module".
    NotFound,
    /// The ladder could not establish an answer: a directory it could not
    /// list, a lexically impossible specifier, a built-in with no module file,
    /// or a resolved target this snapshot never published (a budget-stopped
    /// load, a file nothing read). A caller must treat this as unknown.
    Unestablished,
}

/// The three-way answer to "does the module at this path publish `name`?".
///
/// It exists because a plain `Option` from [`ModuleGraph::resolve_export`]
/// cannot tell **proven absence** from **cannot decide**: a missing export
/// report may only accuse a module whose surface was fully
/// observed. Every unobservable branch — an unloadable module, a target with
/// lexical or syntax errors, an unresolved `export *` hop, a cycle or a chain
/// bound, an ambiguous relative candidate — answers
/// [`Unproven`](Self::Unproven) rather than being folded into absence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExportPresence {
    /// A keyed export row (a declaration, local list, named/star-alias
    /// re-export) or an `export =` default publishes the name.
    Published,
    /// Every keyed row and every reachable `export *` surface was observed and
    /// none publishes the name.
    ProvenAbsent,
    /// At least one surface could not be observed or terminated, so absence is
    /// not proven.
    Unproven,
}

/// The per-request module graph over one snapshot.
///
/// All reads go through [`view`](Self::view): the open documents first, then
/// the published frozen inputs, and **no provider**. The graph never calls
/// `std::fs`, and [`seam_reads`](Self::seam_reads) is structurally zero.
pub struct ModuleGraph<'a> {
    snapshot: &'a AnalysisSnapshot,
    /// One project JSON5 setting parse per immutable request, not per candidate.
    case_sensitive_check: OnceCell<bool>,
    /// The load's per-module package sets. A bare specifier from
    /// a file resolves through that file's **own** module index, so module
    /// A's copy of a name can never answer module B's import.
    packages: crate::resolution::packages::PackageSet,
    /// The editor overlay, kept as a value ([`OpenDocuments`] is a copy of one
    /// borrow) so [`view`](Self::view) can layer it over the frozen inputs
    /// without a self-referential struct.
    documents: OpenDocuments<'a>,
    cache: RefCell<HashMap<PathBuf, Option<Arc<LoadedModule>>>>,
    /// The imports-only memo, kept separate from [`cache`](Self::cache)
    /// because the two answer with different values: a hit must hand back the
    /// very value a miss would have computed, and an imports-only record is
    /// not a [`LoadedModule`].
    imports_cache: RefCell<HashMap<PathBuf, Option<Arc<ModuleImports>>>>,
    export_roots: Option<RefCell<ExportRoots>>,
    /// Resolution is a pure query over this graph's frozen view. Member
    /// proofs repeatedly ask the same import from the same caller; retain
    /// the complete ordered answer, including ambiguity and empty answers.
    /// This memo never crosses a snapshot or replaces loader probe evidence.
    specifier_entries: RefCell<super::snapshot::SpecifierResolutionMap>,
    /// The per-name ambient resolution memo: one queried name → its published
    /// declaration sites, resolved lazily from the SDK model's own index on
    /// the first [`resolve_ambient`](Self::resolve_ambient) ask and memoized
    /// for this graph's lifetime. A name is present even when it resolves to
    /// no site (no SDK, an unknown name, a declaration the snapshot never
    /// published), so the empty answer is computed once too.
    ambient: RefCell<HashMap<String, Arc<AmbientSites>>>,
    /// The static ETS package index, built from the snapshot's published table
    /// the first time a package-scope question is asked. One graph is one
    /// request, and the snapshot is immutable for its revision, so the index
    /// never needs invalidating inside a graph.
    static_packages: RefCell<Option<Arc<super::static_ets::StaticPackageIndex>>>,
}

#[derive(Default)]
struct ExportRoots {
    by_module: HashMap<PathBuf, HashMap<String, Option<ResolvedDeclaration>>>,
    entries: usize,
}

/// Published canonical sites of one name, in SDK declaration order.
///
/// The SDK index orders files by path and declarations by source position.
/// Resolution preserves that order while deduplicating canonical identities,
/// and admits only text already published in the snapshot (zero provider IO).
type AmbientSites = Vec<(PathBuf, TextRange)>;

/// Most completed full-module loads the cache retains across all views.
const MODULE_LOAD_CACHE_CAPACITY: usize = 4_096;

const MODULE_LOAD_CACHE_DEFAULT_BYTES: usize = 64 * 1024 * 1024;

/// Host-owned full-module loads for one path identity.
///
/// A graph is rebuilt for every request, while the parse, lowering and binder
/// bundle it selects are already shared by the semantic cache. This cache
/// shares the remaining path/URI/document shell too. Both positive and
/// negative loads are remembered because a snapshot's frozen inputs and open
/// documents are immutable for its revision. The key separates project/SDK
/// configurations, then names only the selected path's input/document
/// generation, URI identity, source root and parse configuration. An
/// unrelated document revision therefore does not displace every module shell.
#[derive(Debug)]
pub struct ModuleLoadCache {
    entries: RwLock<ModuleLoadEntries>,
    clock: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
    rejected_admissions: AtomicU64,
}

impl Default for ModuleLoadCache {
    fn default() -> ModuleLoadCache {
        ModuleLoadCache::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ModuleLoadViewKey {
    project: usize,
    sdk: usize,
    path: [u8; 32],
}

impl ModuleLoadViewKey {
    pub(crate) fn new(project: usize, sdk: usize, path: [u8; 32]) -> ModuleLoadViewKey {
        ModuleLoadViewKey { project, sdk, path }
    }
}

#[derive(Debug)]
struct ModuleLoadEntries {
    by_view: HashMap<ModuleLoadViewKey, HashMap<PathBuf, ModuleLoadEntry>>,
    budget_bytes: usize,
    resident_bytes: usize,
    total: usize,
}

impl Default for ModuleLoadEntries {
    fn default() -> Self {
        ModuleLoadEntries {
            by_view: HashMap::new(),
            budget_bytes: MODULE_LOAD_CACHE_DEFAULT_BYTES,
            resident_bytes: 0,
            total: 0,
        }
    }
}

#[derive(Debug)]
struct ModuleLoadEntry {
    module: Option<Arc<LoadedModule>>,
    accounted_bytes: usize,
    last_used: AtomicU64,
}

/// Deterministic evidence for the full-module cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModuleLoadCacheStats {
    pub entries: usize,
    pub views: usize,
    pub resident_bytes: usize,
    pub budget_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub rejected_admissions: u64,
}

impl ModuleLoadCache {
    pub(crate) fn new() -> ModuleLoadCache {
        ModuleLoadCache::with_budget(MODULE_LOAD_CACHE_DEFAULT_BYTES)
    }

    pub(crate) fn with_budget(budget_bytes: usize) -> ModuleLoadCache {
        ModuleLoadCache {
            entries: RwLock::new(ModuleLoadEntries {
                budget_bytes,
                ..ModuleLoadEntries::default()
            }),
            clock: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            rejected_admissions: AtomicU64::new(0),
        }
    }

    pub(crate) fn get(
        &self,
        key: ModuleLoadViewKey,
        path: &Path,
    ) -> Option<Option<Arc<LoadedModule>>> {
        let entries = self.entries.read().ok()?;
        let Some(entry) = entries
            .by_view
            .get(&key)
            .and_then(|by_path| by_path.get(path))
        else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let found = entry.module.clone();
        self.hits.fetch_add(1, Ordering::Relaxed);
        let last_used = self.clock.fetch_add(1, Ordering::Relaxed);
        entry.last_used.store(last_used, Ordering::Relaxed);
        Some(found)
    }

    pub(crate) fn insert(
        &self,
        key: ModuleLoadViewKey,
        path: PathBuf,
        module: Option<Arc<LoadedModule>>,
    ) {
        let Ok(mut entries) = self.entries.write() else {
            return;
        };
        let accounted_bytes = module_load_accounted_bytes(&path, module.as_deref());
        if accounted_bytes > entries.budget_bytes {
            self.rejected_admissions.fetch_add(1, Ordering::Relaxed);
            remove_entry(&mut entries, key, &path);
            return;
        }
        remove_entry(&mut entries, key, &path);
        while entries.total >= MODULE_LOAD_CACHE_CAPACITY
            || entries.resident_bytes.saturating_add(accounted_bytes) > entries.budget_bytes
        {
            if !self.evict_least_recently_used(&mut entries) {
                break;
            }
        }
        if entries.total >= MODULE_LOAD_CACHE_CAPACITY
            || entries.resident_bytes.saturating_add(accounted_bytes) > entries.budget_bytes
        {
            self.rejected_admissions.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let last_used = self.clock.fetch_add(1, Ordering::Relaxed);
        entries.by_view.entry(key).or_default().insert(
            path,
            ModuleLoadEntry {
                module,
                accounted_bytes,
                last_used: AtomicU64::new(last_used),
            },
        );
        entries.total = entries.total.saturating_add(1);
        entries.resident_bytes = entries.resident_bytes.saturating_add(accounted_bytes);
    }

    pub(crate) fn set_budget_bytes(&self, budget_bytes: usize) {
        let Ok(mut entries) = self.entries.write() else {
            return;
        };
        entries.budget_bytes = budget_bytes;
        while entries.resident_bytes > budget_bytes && self.evict_least_recently_used(&mut entries)
        {
        }
    }

    pub(crate) fn stats(&self) -> ModuleLoadCacheStats {
        let Ok(entries) = self.entries.read() else {
            return ModuleLoadCacheStats::default();
        };
        ModuleLoadCacheStats {
            entries: entries.total,
            views: entries.by_view.len(),
            resident_bytes: entries.resident_bytes,
            budget_bytes: entries.budget_bytes,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            rejected_admissions: self.rejected_admissions.load(Ordering::Relaxed),
        }
    }

    fn evict_least_recently_used(&self, entries: &mut ModuleLoadEntries) -> bool {
        // Keeping at most 4,096 entries makes this deterministic O(n) victim
        // selection cheaper than maintaining a second linked index lock-step.
        let victim = entries
            .by_view
            .iter()
            .flat_map(|(view, by_path)| {
                by_path.iter().map(move |(path, entry)| {
                    (entry.last_used.load(Ordering::Relaxed), *view, path.clone())
                })
            })
            .min();
        let Some((_, view, path)) = victim else {
            return false;
        };
        if remove_entry(entries, view, &path) {
            self.evictions.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    }
}

fn module_load_accounted_bytes(path: &Path, module: Option<&LoadedModule>) -> usize {
    let index_bytes = std::mem::size_of::<(ModuleLoadViewKey, PathBuf, ModuleLoadEntry)>();
    let key_bytes = path.as_os_str().len();
    let shell_bytes = module.map_or(0, |module| {
        std::mem::size_of::<LoadedModule>()
            + module.path.as_os_str().len()
            + module.uri.capacity()
            + std::mem::size_of::<Document>()
            + module.document.uri().len()
            + module.document.len()
    });
    index_bytes
        .saturating_add(key_bytes)
        .saturating_add(shell_bytes)
}

fn remove_entry(entries: &mut ModuleLoadEntries, key: ModuleLoadViewKey, path: &Path) -> bool {
    let Some(by_path) = entries.by_view.get_mut(&key) else {
        return false;
    };
    let Some(removed) = by_path.remove(path) else {
        return false;
    };
    entries.total = entries.total.saturating_sub(1);
    entries.resident_bytes = entries
        .resident_bytes
        .saturating_sub(removed.accounted_bytes);
    if by_path.is_empty() {
        entries.by_view.remove(&key);
    }
    true
}

/// Whether the one production-authorized `HAPX_QUERY_TRACE` opt-in is set.
///
/// Query owners in other modules consume this cached boolean instead of
/// reading the process environment themselves.
pub(crate) fn query_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("HAPX_QUERY_TRACE").is_some())
}

impl<'a> ModuleGraph<'a> {
    pub fn new(snapshot: &'a AnalysisSnapshot) -> ModuleGraph<'a> {
        let documents = snapshot.open_documents();
        // The load froze the package set in the snapshot: a
        // query reads it instead of scanning `oh_modules` again, and the answer
        // belongs to the same observation as every other frozen input.
        let packages = snapshot.resolution_packages().clone();
        ModuleGraph {
            snapshot,
            case_sensitive_check: OnceCell::new(),
            packages,
            documents,
            cache: RefCell::default(),
            imports_cache: RefCell::default(),
            export_roots: None,
            specifier_entries: RefCell::default(),
            ambient: RefCell::default(),
            static_packages: RefCell::default(),
        }
    }

    /// Share completed export queries across one navigation request.
    pub(crate) fn with_export_root_memo(mut self) -> Self {
        self.export_roots = Some(RefCell::default());
        self
    }

    /// How many reads this graph performed through the provider: **always
    /// zero**, because the graph resolves against the open documents and the
    /// published inputs only and has no provider seam at all.
    ///
    /// It stays a method because that zero is the invariant every query test
    /// asserts. The reads a *load* performs are counted where they happen —
    /// [`AnalysisSnapshot::provider_reads`] for the snapshot's own memo and
    /// the loader IO's own counter for the transaction — so a caller that
    /// wants to prove a query added no IO measures the provider before and
    /// after, which this method cannot hide.
    pub fn seam_reads(&self) -> usize {
        0
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.snapshot.cancelled()
    }

    /// The view the graph reads through, for callers that need the same input
    /// semantics (candidate probing, package entry resolution): the open
    /// documents, then the published frozen inputs, never the provider.
    ///
    /// Returned by value because the two layers are borrowed from `self` for
    /// the duration of the call; the type is a pair of borrows, so this costs
    /// nothing and a caller keeps the same one-view-per-graph guarantee.
    pub fn view(&self) -> LayeredView<'_> {
        LayeredView::frozen(&self.documents, self.snapshot.inputs())
    }

    /// Whether `path` is one of the SDK's ambient/global declaration files.
    ///
    /// A façade over the resolution layer's single rule
    /// ([`SdkModel::is_ambient_declaration`]): the feature layer asks *this*
    /// question and never re-derives the SDK layout from path joins.
    pub fn is_ambient_declaration(&self, path: &Path) -> bool {
        self.snapshot.sdk.is_ambient_declaration(path)
    }

    /// How many distinct modules this graph has parsed. One module is parsed
    /// at most once per graph, so a request that looks a dependency up twice
    /// does not parse it twice.
    pub fn loaded_count(&self) -> usize {
        self.cache
            .borrow()
            .values()
            .filter(|loaded| loaded.is_some())
            .count()
    }

    /// How many distinct files this graph has read **imports-only**. Counted
    /// over the same per-graph lifetime as [`loaded_count`](Self::loaded_count),
    /// and over its own memo: the two counts are independent, so a graph that
    /// read a file's imports does not report it as a loaded module.
    pub fn imports_count(&self) -> usize {
        self.imports_cache
            .borrow()
            .values()
            .filter(|imports| imports.is_some())
            .count()
    }

    /// The **declaration surfaces** this graph has read so far, in path order
    ///
    /// One row per module whose `ItemTree` the graph loaded — the exact set a
    /// nominal environment can have read a declaration from. Each row carries
    /// the module's surface digest, so an inference answer can record "these
    /// surfaces, as they read" and a later snapshot can prove they did not
    /// move.
    ///
    /// The digest is over the span-free content summary
    /// ([`ItemTree::surface_digest`](crate::analysis::item_tree::ItemTree::surface_digest)):
    /// a generation that only changed a body keeps its digest, which is the
    /// "text revision is not public-surface revision" distinction the memo
    /// keys on.
    pub fn read_surfaces(&self) -> Vec<(PathBuf, u64)> {
        let cache = self.cache.borrow();
        let mut surfaces: Vec<(PathBuf, u64)> = cache
            .iter()
            .filter_map(|(path, module)| {
                module
                    .as_ref()
                    .map(|module| (path.clone(), module.tree.surface_digest()))
            })
            .collect();
        surfaces.sort_by(|a, b| a.0.cmp(&b.0));
        surfaces
    }

    /// Every **module edge** `tree` declares in `from`, with the entry file the
    /// resolver picked for it — `None` when any edge cannot be resolved to a
    /// module this snapshot can read.
    ///
    /// The edges are the whole set an inference can follow to another module:
    /// every import clause (including a binding-free `import './x'`), every
    /// `export * from` star and every `export … from` / `export * as ns from`
    /// row. A malformed clause that spells no specifier declares no edge and is
    /// skipped; a **dynamic** `import()` is not an edge here because the
    /// inference stage never follows one (only navigation resolves it).
    ///
    /// The resolved target is part of the answer, not just an availability
    /// bit: a later resolution of the same specifier can pick a different entry
    /// file (`./lib` beside both `lib.ets` and `lib.ts`), and an answer
    /// computed over one target must not be served for the other. Resolution
    /// and the published text both come from the snapshot, so this adds no
    /// module load to a query's own accounting.
    pub fn resolved_module_edges(&self, from: &Path, tree: &ItemTree) -> Option<Vec<ModuleEdge>> {
        let stars = tree.stars.iter().map(|star| star.specifier.as_str());
        let reexports = tree.exports.iter().filter_map(|entry| match &entry.source {
            ExportSource::ReExport { specifier, .. } | ExportSource::Star { specifier, .. } => {
                Some(specifier.as_str())
            }
            ExportSource::Local(_)
            | ExportSource::Import(_)
            | ExportSource::DefaultReference(_) => None,
        });
        let clauses = tree
            .import_clauses
            .iter()
            .map(|clause| clause.specifier.as_str())
            .filter(|specifier| !specifier.is_empty());
        let mut edges = Vec::new();
        for specifier in clauses.chain(stars).chain(reexports) {
            let target = self.resolve_specifier_from(
                from,
                specifier,
                crate::text::TextRange::empty(0u32.into()),
            )?;
            if !self.is_readable(&target) {
                return None;
            }
            edges.push(ModuleEdge {
                from: from.to_path_buf(),
                specifier: specifier.to_string(),
                target,
            });
        }
        sort_edges(&mut edges);
        Some(edges)
    }

    /// [`resolved_module_edges`](Self::resolved_module_edges) for every module
    /// this graph has already loaded: each of those could have followed one of
    /// its edges, so an unreadable edge there is the same unproven dependency. A
    /// target this graph could not load is not in the set, but it *is* the
    /// target of a checked edge, so it is covered by the source module's own
    /// edges.
    pub fn resolved_edges_of_loaded(&self) -> Option<Vec<ModuleEdge>> {
        let modules: Vec<(PathBuf, Arc<LoadedModule>)> = self
            .cache
            .borrow()
            .iter()
            .filter_map(|(path, module)| {
                module.as_ref().map(|module| (path.clone(), module.clone()))
            })
            .collect();
        let mut edges = Vec::new();
        for (path, module) in modules {
            edges.extend(self.resolved_module_edges(&path, &module.tree)?);
        }
        sort_edges(&mut edges);
        Some(edges)
    }

    /// The entry file `edge`'s specifier resolves to **now**, when that module
    /// is readable: a lookup compares it with the target recorded at compute
    /// time and treats a different one as a miss.
    pub fn module_edge_target(&self, edge: &ModuleEdge) -> Option<PathBuf> {
        let target = self.resolve_specifier_from(
            &edge.from,
            &edge.specifier,
            crate::text::TextRange::empty(0u32.into()),
        )?;
        self.is_readable(&target).then_some(target)
    }

    /// Whether the snapshot can produce `path`'s text (an overlay or a
    /// published input), without loading, recording a read, or touching the
    /// provider.
    fn is_readable(&self, path: &Path) -> bool {
        self.snapshot.document_by_path(path).is_some()
            || self.snapshot.inputs().text(path).is_some()
    }

    /// The **current** declaration-surface digest of `path`, loading the module
    /// if this graph has not read it yet.
    ///
    /// `None` when the snapshot publishes no text for the path: a dependency
    /// that cannot be re-read cannot be proven unchanged, and a caller must
    /// refuse the answer rather than assume it.
    pub fn surface_digest(&self, path: &Path) -> Option<u64> {
        self.load(path).map(|module| module.tree.surface_digest())
    }

    /// The loaded module for a file path, from **published inputs only**: the
    /// open document, else the frozen input a load published. `None` when this
    /// snapshot's table does not hold the path at all, when nothing published
    /// its text, or when it is unreadable.
    ///
    /// This is the graph's query boundary: the whole per-file load — parse,
    /// ItemTree, DefMap, binder — is memoized here, keyed by path, and a
    /// completed load is shared across request graphs while this path keeps the
    /// same identity. A repeated load is a hit ([`QueryKind::ModuleGraphLoad`]);
    /// the first load of a path identity, including one that answers `None`, is
    /// an execution. The selected input/document generation, URI alias, source
    /// root and parse configuration define that identity, so an unrelated
    /// revision move does not reuse another shell and a target move cannot
    /// reuse a stale one.
    ///
    /// It **never reads through the provider** (roadmap `R1-NO-QUERY-IO`): the
    /// parse comes from [`AnalysisSnapshot::parse_id`], the query entry, which
    /// is keyed by identity and has no provider fallback. A file a query must
    /// see — an import target, a package entry, an SDK declaration — is
    /// published by the request's budget-bounded preparation gate **before**
    /// the query runs; an unpublished path therefore fails closed here instead
    /// of turning a caret query into an unbudgeted filesystem read. The
    /// loading entry ([`AnalysisSnapshot::parse_file`]) is what the loader and
    /// the checker use when a read is the point.
    pub fn load(&self, path: &Path) -> Option<Arc<LoadedModule>> {
        self.load_module(path, false)
    }

    /// Load a candidate for cross-file import bindings or forwarding export
    /// rows. Both originate in root-level import/export clauses: a default
    /// export of an imported binding also needs the import clause.
    pub(crate) fn load_clause_candidate(&self, path: &Path) -> Option<Arc<LoadedModule>> {
        self.load_module(path, true)
    }

    fn load_module(&self, path: &Path, clauses_only: bool) -> Option<Arc<LoadedModule>> {
        let counters = self.snapshot.query_counters();
        if let Some(cached) = self.cache.borrow().get(path) {
            counters.record_hit(QueryKind::ModuleGraphLoad);
            if query_trace_enabled() {
                eprintln!(
                    "hapx-query module_graph_load outcome=request_hit path={}",
                    path.display()
                );
            }
            return cached.clone();
        }
        // A cancelled request may still project documents this graph loaded
        // before cancellation, but it must not start a new host-cache lookup or
        // module build after the flag flips.
        if self.snapshot.cancelled() {
            return None;
        }
        if !clauses_only && let Some(loaded) = self.snapshot.remembered_module_load(path) {
            self.snapshot.note_module_load_dependency(path);
            counters.record_hit(QueryKind::ModuleGraphLoad);
            counters.record_module_graph_cache_hit();
            if query_trace_enabled() {
                eprintln!(
                    "hapx-query module_graph_load outcome=cross_request_hit path={}",
                    path.display()
                );
            }
            self.cache
                .borrow_mut()
                .insert(path.to_path_buf(), loaded.clone());
            return loaded;
        }
        let input = self
            .snapshot
            .file_id_for_path(path)
            .and_then(|id| self.snapshot.parse_id(id).map(|parsed| (id, parsed)));
        if clauses_only
            && let Some((_, parsed)) = &input
            && !parsed.output.green.children().into_iter().any(|child| {
                let GreenElement::Node(node) = child else {
                    return false;
                };
                match node.kind() {
                    SyntaxKind::ImportDeclaration => true,
                    // The export-clause reader takes its specifier from a
                    // direct string token. Without it or an import, there
                    // can be no forwarding row for another file.
                    SyntaxKind::ExportDeclaration => node.children().into_iter().any(|child| {
                        matches!(child, GreenElement::Token(token)
                            if token.kind() == SyntaxKind::Token(TokenKind::String))
                    }),
                    _ => false,
                }
            })
        {
            // A negative clause check says nothing about an ordinary load.
            return None;
        }
        let loaded = counters.counted(QueryKind::ModuleGraphLoad, || {
            let (file_id, parsed) = input?;
            self.build_module(file_id, &parsed)
        });
        if query_trace_enabled() {
            eprintln!(
                "hapx-query module_graph_load outcome=execution result={} path={}",
                if loaded.is_some() { "loaded" } else { "absent" },
                path.display()
            );
        }
        if !clauses_only {
            self.snapshot.remember_module_load(path, loaded.clone());
        }
        self.cache
            .borrow_mut()
            .insert(path.to_path_buf(), loaded.clone());
        loaded
    }

    /// [`load`](Self::load) for a document URI.
    pub fn load_uri(&self, uri: &str) -> Option<Arc<LoadedModule>> {
        self.load(&uri_to_path(uri)?)
    }

    /// The **imports only** of a file path: its identity plus its import
    /// bindings, without the ItemTree, DefMap, binder, scope, namespace index
    /// or label index a full [`load`](Self::load) builds. `None` when the
    /// snapshot cannot answer for the path (exactly [`load`](Self::load)'s
    /// condition, because both start at the same parse entry point).
    ///
    /// This is the graph's second query boundary, and the reason it exists is
    /// cost: a caller that needs nothing but a file's import specifiers — the
    /// batch checker's planner ([`crate::check::schedule::plan`]) — must not
    /// pay for a full module load. The parse is deliberately *not* duplicated:
    /// this goes through [`AnalysisSnapshot::parse_file`], the snapshot's
    /// single loading parse entry point, so the parse is keyed the same way
    /// every other reader's is, counted as [`QueryKind::Parse`], and **may** be
    /// served from the host's [`ParseCache`] — whether it is depends on the
    /// cache still holding the entry, not on this call. A **closed** file's
    /// parse is admitted *probationary*: a project whose parses exceed the
    /// cache's byte budget churns its own class, and such a reader may
    /// re-parse. A parse whose text is an **open document's** overlay — or one
    /// a hit has already promoted — is *protected* and survives a sweep of the
    /// closed files **while the budget can hold the protected share** (three
    /// quarters of it): below `4/3 · entry` the entry is demoted first and the
    /// sweep evicts it, which costs a re-parse and never an answer
    /// (`R2-QUERY-CACHE-POLICY`; the over-budget churn the older note recorded
    /// as `R2-QUERY-CACHE-EVICTION-THRASH` is now confined to the probationary
    /// class).
    ///
    /// The lowering is the imports-only half of [`ItemTree::lower`]: the same
    /// top-level import clauses, read with the same token rules, producing the
    /// same [`ImportBinding`]s [`ItemTree::imports`] would hold.
    /// `tests/checker/planning.rs::both_import_reads_are_published_for_every_shape_and_agree_on_identity`
    /// compares the two lists — binding, kind, imported name and every range,
    /// plus the specifier text both walks read off the CST — over fourteen
    /// clause shapes (default, named, aliased, namespace, side-effect,
    /// `import type`, re-export clauses and malformed clauses). That comparison
    /// is *between the two lowerings*, so a change they share (the shape the
    /// lane-A review calls a common mode) is invisible to it; the independent
    /// source-truth property is pinned beside it by
    /// `planner_specifiers_are_the_loaders_outline_specifiers`, which compares
    /// what the planner may resolve against the parser's own outline rather
    /// than against either lowering. Nothing else is lowered: no
    /// `QueryKind::ItemTree`, no `QueryKind::DefMap`, no binder and no scope.
    ///
    /// Memoized per graph, keyed by path, exactly like [`load`](Self::load):
    /// the first ask for a path is one [`QueryKind::ModuleImports`] execution
    /// (including one that answers `None`), a repeat is a hit.
    ///
    /// [`AnalysisSnapshot::parse_file`]: crate::analysis::snapshot::AnalysisSnapshot::parse_file
    /// [`ParseCache`]: crate::analysis::query::ParseCache
    pub fn imports_of(&self, path: &Path) -> Option<Arc<ModuleImports>> {
        let counters = self.snapshot.query_counters();
        if let Some(cached) = self.imports_cache.borrow().get(path) {
            counters.record_hit(QueryKind::ModuleImports);
            return cached.clone();
        }
        let imports = counters.counted(QueryKind::ModuleImports, || self.imports_uncached(path));
        self.imports_cache
            .borrow_mut()
            .insert(path.to_path_buf(), imports.clone());
        imports
    }

    fn imports_uncached(&self, path: &Path) -> Option<Arc<ModuleImports>> {
        // The **query** parse entry, keyed by identity, exactly like
        // [`load`](Self::load): the open document first, then
        // the frozen input a load published, and no provider fallback. This
        // reader belongs to the checker's planner
        // ([`crate::check::schedule::plan`]), which gates every target on
        // `answers_for` — a target the bounded load left unpublished is not
        // planned — so the refusal here is structural rather than merely
        // intended. An imports-only read of a file a module load already parsed
        // asks the parse cache over the same key, so it *may* be served from it
        // (`QueryKind::Parse` records the hit) — the parse cache's budget
        // decides whether the entry is still resident, not this call.
        let file_id = self.snapshot.file_id_for_path(path)?;
        let parsed = self.snapshot.parse_id(file_id)?;
        let path = self.snapshot.path(file_id)?;
        let (imports, plan_specifiers) = import_bindings_only(&parsed.output);
        let named_specifiers = named_specifiers(&parsed.output)
            .map(str::to_owned)
            .collect();
        Some(Arc::new(ModuleImports {
            uri: self.snapshot.uri(file_id)?.to_string(),
            path,
            imports,
            plan_specifiers,
            named_specifiers,
        }))
    }

    fn build_module(
        &self,
        file_id: crate::base_db::FileId,
        parsed: &Arc<ParsedFile>,
    ) -> Option<Arc<LoadedModule>> {
        // The **query** parse entry, keyed by identity: the open document
        // first, then the frozen input a load published, and deliberately no
        // provider fallback. The identity comes from the path-keyed overlay
        // index first (`file_id_for_path`), so an open buffer is found whatever
        // spelling its client URI used. A path this snapshot's table does not
        // hold, or one nothing published, refuses here — the read that would
        // have published it belongs to the request's preparation gate.
        //
        // The parse itself is shared across requests by the host's parse cache
        // (`QueryKind::Parse` records the hit), and its lowering **and** binder
        // bundle are shared with every other reader of that parse by the host's
        // semantic cache (; `QueryKind::ItemTree`/`DefMap` and
        // `QueryKind::SemanticSummary` record the hits).
        let path = self.snapshot.path(file_id)?;
        let uri = self.snapshot.uri(file_id)?.to_string();
        // `open` is a property of this snapshot's document table, and the
        // cache key pins the selected document and its open/closed state.
        let open = self.snapshot.document_by_id(file_id).is_some();
        // The load's semantic summary: lowering **and** binder bundle, both
        // reused across requests and snapshots by the host's cache.
        // The binder builder runs only on a miss, and
        // `build_binder_bundle` is its only construction site.
        let summary = self.snapshot.semantic_summary_of(parsed, |lowered| {
            build_binder_bundle(&parsed.output, lowered)
        });
        Some(Arc::new(LoadedModule::build(
            path,
            uri,
            open,
            parsed,
            &summary.value,
        )))
    }

    /// The file an import specifier resolves to: the selected candidate for
    /// relative specifiers, an installed package's index file for package
    /// names. Unresolved, builtin, and unreadable specifiers bind nothing.
    pub fn resolve_specifier(
        &self,
        from: &LoadedModule,
        specifier: &str,
        at: TextRange,
    ) -> Option<PathBuf> {
        self.resolve_specifier_from(&from.path, specifier, at)
    }

    /// [`resolve_specifier`](Self::resolve_specifier) for a caller that holds
    /// the importing file's **path** instead of a loaded module — the
    /// imports-only reader ([`ModuleImports::path`]), whose value carries
    /// exactly the one field this resolution reads (`&from.path`; a module's
    /// tree, scope and DefMap are not consulted here).
    ///
    /// A relative specifier can establish **more than one** existing candidate
    /// (`./x` beside both `x.ets` and `x.ts`). The historical answer is the
    /// first entry in the resolver's priority order; a caller that must not
    /// guess between two modules asks
    /// [`resolve_specifier_entries_from`](Self::resolve_specifier_entries_from)
    /// and fails closed on the multi-entry answer.
    pub fn resolve_specifier_from(
        &self,
        from: &Path,
        specifier: &str,
        at: TextRange,
    ) -> Option<PathBuf> {
        self.shared_specifier_entries(from, specifier, at)
            .first()
            .cloned()
    }

    /// Test the selected entry against an already normalized target path.
    pub(crate) fn specifier_targets(&self, from: &Path, specifier: &str, target: &Path) -> bool {
        let static_source = self
            .snapshot
            .parse_config_for_path(from)
            .is_some_and(|config| config.language_mode == crate::syntax::LanguageMode::EtsStatic);
        if static_source
            && let Some(file) = self.load(from)
            && let Some(children) = self.static_package_folder(&file, specifier)
        {
            return children
                .iter()
                .any(|child| child == target || crate::base_db::path_key(child) == target);
        }
        self.shared_specifier_entries(from, specifier, TextRange::empty(0u32.into()))
            .first()
            .is_some_and(|entry| entry == target || crate::base_db::path_key(entry) == target)
    }

    /// Every entry file a specifier resolves to, in the resolver's priority
    /// order.
    ///
    /// Empty when the specifier does not resolve, names a language builtin, or
    /// escapes its project/package root. More than one entry is the relative
    /// ladder's real ambiguity (`./x` beside both `x.ets` and `x.ts`), not an
    /// error: [`resolve_specifier_from`](Self::resolve_specifier_from) keeps
    /// the selected first candidate, while the missing-export rule
    /// ([`crate::analysis::missing_exports`]) refuses to decide an export
    /// surface for an ambiguous target. Entries are deduplicated and keep the
    /// resolver's order.
    pub(crate) fn resolve_specifier_entries_from(
        &self,
        from: &Path,
        specifier: &str,
        at: TextRange,
    ) -> Vec<PathBuf> {
        self.shared_specifier_entries(from, specifier, at).to_vec()
    }

    /// The static ETS package index for this graph's snapshot.
    ///
    /// Built on the first package-scope question. The build reads only the
    /// snapshot's published table through its lowering memo, so it performs no
    /// provider read; a file the table does not hold is simply not a package
    /// module of this revision.
    pub(crate) fn static_packages(&self) -> Arc<super::static_ets::StaticPackageIndex> {
        if let Some(index) = self.static_packages.borrow().as_ref() {
            return Arc::clone(index);
        }
        let built = Arc::new(super::static_ets::StaticPackageIndex::build(
            self.snapshot,
            |path| {
                let module = self.load(path)?;
                Some(super::static_ets::PackageModuleFacts::new(
                    Arc::clone(&module.tree),
                    Arc::clone(&module.def_map),
                    Arc::clone(&module.scope),
                ))
            },
        ));
        *self.static_packages.borrow_mut() = Some(Arc::clone(&built));
        built
    }

    /// The package modules a static ETS **folder import** names.
    ///
    /// Only a relative specifier from a static ETS source can name a package
    /// folder. The folder is preferred over a same-stem file; an index/barrel
    /// entry still keeps the ordinary ladder. The caller uses this for binding
    /// resolution: a package folder publishes the union of its validated
    /// direct children's exports.
    pub(crate) fn static_package_folder(
        &self,
        from: &LoadedModule,
        specifier: &str,
    ) -> Option<Vec<PathBuf>> {
        let static_source = self
            .snapshot
            .parse_config_for_path(&from.path)
            .is_some_and(|config| config.language_mode == crate::syntax::LanguageMode::EtsStatic);
        if !static_source || !crate::resolution::imports::is_relative(specifier) {
            return None;
        }
        let base = from.path.parent()?;
        let dir = crate::base_db::normalize_lexically(&base.join(specifier));
        let module = self
            .snapshot
            .project
            .module_for_file(&from.path)
            .map(|module| module.source_root.clone());
        self.static_packages().folder_files(&dir, module.as_deref())
    }

    /// The module targets a specifier names for binding/export resolution.
    ///
    /// A static ETS package folder wins over the ordinary relative ladder: the
    /// import names the package folder's modules, not a same-stem file beside
    /// it. Every other specifier keeps the ordinary selected entry.
    fn resolved_module_targets(&self, from: &LoadedModule, specifier: &str) -> Vec<PathBuf> {
        if let Some(children) = self.static_package_folder(from, specifier) {
            return children;
        }
        self.resolve_specifier(from, specifier, TextRange::empty(0u32.into()))
            .into_iter()
            .collect()
    }

    fn shared_specifier_entries(
        &self,
        from: &Path,
        specifier: &str,
        at: TextRange,
    ) -> Arc<[PathBuf]> {
        if let Some(entries) = self
            .specifier_entries
            .borrow()
            .get(from)
            .and_then(|entries| entries.get(specifier))
        {
            return entries.clone();
        }
        // The graph is rebuilt per request, so a whole-table scan would re-probe
        // every candidate directory on each ask. Resolution is a pure query over
        // the frozen inputs, so the snapshot — the revision boundary — may serve
        // it to every later request that reads the same revision.
        let counters = self.snapshot.query_counters();
        if let Some(entries) = self
            .snapshot
            .remembered_specifier_resolution(from, specifier)
        {
            counters.record_hit(QueryKind::SpecifierResolution);
            self.specifier_entries
                .borrow_mut()
                .entry(from.to_path_buf())
                .or_default()
                .insert(specifier.to_owned(), Arc::clone(&entries));
            return entries;
        }
        // `at` only locates resolver diagnostics, which this query does not
        // return. It cannot change the ordered entry paths. The caller path
        // remains in the key: package visibility is caller-dependent.
        let entries: Arc<[PathBuf]> = counters.counted(QueryKind::SpecifierResolution, || {
            self.compute_specifier_entries_from(from, specifier, at)
                .into()
        });
        self.snapshot
            .remember_specifier_resolution(from, specifier, &entries);
        self.specifier_entries
            .borrow_mut()
            .entry(from.to_path_buf())
            .or_default()
            .insert(specifier.to_owned(), entries.clone());
        entries
    }

    fn compute_specifier_entries_from(
        &self,
        from: &Path,
        specifier: &str,
        at: TextRange,
    ) -> Vec<PathBuf> {
        let view = self.view();
        // The importing file's own configuration: a module's own
        // index and declared surface, or an installed package's own context.
        // A snapshot with no plan (a detached file) keeps the historical
        // single-index answer.
        let plan = self.snapshot.dependency_plan();
        let mut context = if plan.is_empty() {
            ImportContext {
                case_sensitive_check: None,
                index: self
                    .packages
                    .resolution_index_for(&self.snapshot.project, from),
                visibility: ImportVisibility::Unrestricted,
            }
        } else {
            plan.import_context(
                &self.snapshot.project,
                self.snapshot.resolution_packages(),
                from,
            )
        };
        context.case_sensitive_check = Some(
            *self
                .case_sensitive_check
                .get_or_init(|| self.snapshot.project.case_sensitive_check(&view)),
        );
        let probe = resolve_import_scoped_probed_in(
            &view,
            &self.snapshot.project,
            &self.snapshot.sdk,
            context,
            specifier,
            from,
            at,
        );
        let Ok(resolution) = probe.resolution else {
            return Vec::new();
        };
        let ImportResolution::Found(targets) = resolution else {
            return Vec::new();
        };
        // A file target answers itself; a package directory goes through the
        // shared ladder — a resolved SDK declaration is *not* probed as a
        // directory (`docs/arkts-lsp-design.md`).
        let mut entries: Vec<PathBuf> = Vec::with_capacity(targets.len());
        for target in &targets {
            let Some(entry) = target.resolve_entry(&view) else {
                continue;
            };
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
        entries
    }

    /// The installed entity owning a file, from the same frozen package set
    /// used by resolution. This also identifies non-entry implementation files.
    pub(crate) fn package_owner(
        &self,
        path: &Path,
    ) -> Option<&hapx_project::package::PackageEntityId> {
        // Resolution packages are rebuilt from the current frozen inputs,
        // including nested contexts. A nonempty dependency plan may still
        // describe an older install layout and must not override these facts.
        self.packages.package_for_file(path)
    }

    /// The installed package name whose entry file is `path`: `Some(name)`
    /// when `path` is the entry of a package under one of the project's
    /// `oh_modules` roots — the specifier an import of that file spells.
    ///
    /// Deterministic: the deepest package directory containing `path` wins,
    /// ties broken by package name. Every other file (a package's internal
    /// module, a project file) answers `None`, because no package specifier
    /// would resolve to it.
    pub fn package_name_of(&self, path: &Path) -> Option<String> {
        // The file-to-entity direction of the frozen per-module package set:
        // the deepest installed copy containing `path` owns it, and only a
        // file that is that copy's **entry** spells the package as a
        // specifier.
        // The snapshot's resolution set includes installed package contexts
        // so nested copies keep their own public entry rather
        // than being classified as ordinary project files.
        let entity = self.package_owner(path)?;
        let view = self.view();
        let entry = crate::resolution::imports::package_entry_in(&view, &entity.install_dir);
        (entry.as_deref() == Some(path)).then(|| entity.name.clone())
    }

    /// Every installed `oh_modules` package the project's dependency set
    /// indexes, as `(name, entry path)`, sorted by name.
    ///
    /// The same [`PackageIndex`](crate::resolution::packages::PackageIndex) the
    /// resolution ladder uses answers this, so a name listed here is exactly a
    /// specifier that will resolve — and the entry it resolves to is the file a
    /// caller that needs the package's surface must publish. Read-free: the
    /// index is a pure function of the published listings.
    pub fn package_entries(&self) -> Vec<(String, PathBuf)> {
        self.package_entries_in(None)
    }

    /// Every installed package entry a **module** can import, as
    /// `(name, entry path)`, sorted by name; `None` answers the union over every
    /// module (the whole-project inventory).
    ///
    /// This is the visibility half the completion layer needs:
    /// the entities are the module's own, so a name installed only in another
    /// module is absent rather than ranked lower. Read-free: the frozen index
    /// is a pure function of the published listings.
    pub fn package_entries_in(&self, module: Option<&str>) -> Vec<(String, PathBuf)> {
        let view = self.view();
        let mut entries: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut collect = |name: &str, target: Option<ModuleTarget>| {
            let Some(target) = target else {
                return;
            };
            let Some(entry) = target.resolve_entry(&view) else {
                return;
            };
            entries.entry(name.to_string()).or_insert(entry);
        };
        match module {
            Some(module) => {
                let index = self.packages.index_of(module);
                for name in index.names() {
                    collect(name, index.target(name));
                }
            }
            None => {
                for module in &self.snapshot.project.modules {
                    let index = self.packages.index_of(&module.name);
                    for name in index.names() {
                        collect(name, index.target(name));
                    }
                }
            }
        }
        entries.into_iter().collect()
    }

    /// Every dynamic-import edge of one file, in source order. `None` when
    /// this snapshot does not answer for the path at all — exactly
    /// [`load`](Self::load)'s condition, because the edges are read off the
    /// same load.
    ///
    /// Each edge's specifier goes through the **same** resolution ladder every
    /// static import uses (`crate::resolution::imports::resolve_import_probed_in`,
    /// over [`view`](Self::view), so the open documents and the frozen inputs
    /// only — never the provider): a relative, package or SDK literal resolves
    /// exactly as the identical static specifier would.
    ///
    /// # Fail closed
    ///
    /// The verdict distinguishes what the ladder established
    /// ([`DynamicImportResolution`]):
    ///
    /// * a non-literal argument is [`NonLiteral`](DynamicImportResolution::NonLiteral);
    /// * a ladder that probed every candidate and found nothing, with no
    ///   unlistable directory below it, is
    ///   [`NotFound`](DynamicImportResolution::NotFound) — an *established*
    ///   absence, the fact a static import's 4002 reports;
    /// * everything else — an unlistable directory, a lexically impossible
    ///   specifier, a built-in, a target entry this snapshot never published —
    ///   is [`Unestablished`](DynamicImportResolution::Unestablished). A
    ///   target the ladder names but the view cannot turn into a published
    ///   entry stays unknown rather than being reported as resolved to
    ///   nothing: the load budget stopped the read.
    pub fn dynamic_imports_of(&self, path: &Path) -> Option<Vec<DynamicImportEdge>> {
        let file = self.load(path)?;
        let view = self.view();
        Some(
            file.dynamic_imports
                .iter()
                .map(|import| DynamicImportEdge {
                    from: file.path.clone(),
                    range: import.range,
                    specifier_range: import.specifier.as_ref().map(|literal| literal.range),
                    specifier: import
                        .specifier
                        .as_ref()
                        .map(|literal| literal.text.clone()),
                    resolution: match &import.specifier {
                        None => DynamicImportResolution::NonLiteral,
                        Some(literal) => {
                            let plan = self.snapshot.dependency_plan();
                            let context = if plan.is_empty() {
                                ImportContext {
                                    case_sensitive_check: None,
                                    index: self
                                        .packages
                                        .resolution_index_for(&self.snapshot.project, &file.path),
                                    visibility: ImportVisibility::Unrestricted,
                                }
                            } else {
                                plan.import_context(
                                    &self.snapshot.project,
                                    self.snapshot.resolution_packages(),
                                    &file.path,
                                )
                            };
                            let probe = resolve_import_scoped_probed_in(
                                &view,
                                &self.snapshot.project,
                                &self.snapshot.sdk,
                                context,
                                &literal.text,
                                &file.path,
                                literal.range,
                            );
                            match probe.resolution {
                                Ok(ImportResolution::Found(targets)) => targets
                                    .iter()
                                    .find_map(|target| target.resolve_entry(&view))
                                    .filter(|entry| self.snapshot.file_id_for_path(entry).is_some())
                                    .map_or(DynamicImportResolution::Unestablished, |entry| {
                                        DynamicImportResolution::Resolved(entry)
                                    }),
                                Ok(ImportResolution::NotFound(_))
                                    if probe.unlistable.is_empty() =>
                                {
                                    DynamicImportResolution::NotFound
                                }
                                Ok(ImportResolution::NotFound(_))
                                | Ok(ImportResolution::Builtin)
                                | Err(_) => DynamicImportResolution::Unestablished,
                            }
                        }
                    },
                })
                .collect(),
        )
    }

    /// Resolve one import binding to its declaration, following re-export
    /// chains with a cycle guard. Namespace bindings resolve to the target
    /// module itself. `None` when the specifier or the exported name does
    /// not resolve.
    pub fn resolve_binding(
        &self,
        from: &LoadedModule,
        binding: &ImportBinding,
    ) -> Option<ResolvedDeclaration> {
        self.resolve_binding_with_chain(from, binding, None)
    }

    /// [`resolve_binding`](Self::resolve_binding) inside an existing export
    /// chain: the same lookup, sharing the chain's path guard and work budget.
    ///
    /// This is what an import-forwarded export needs
    /// ([`ExportSource::Import`]). A kit barrel that writes
    /// `import { X } from 'pkg'; export { X };` forwards its own binding, so
    /// resolving the barrel's export of `X` is resolving that binding — and
    /// because the barrel is on the chain's path while this runs, a cycle
    /// (`a` forwards `X` from `b`, `b` forwards `X` from `a`) terminates at
    /// the path guard instead of recursing. A fresh chain here would restart
    /// the depth budget on every hop and could not see the cycle at all.
    fn resolve_binding_with_chain(
        &self,
        from: &LoadedModule,
        binding: &ImportBinding,
        mut chain: Option<&mut ExportChain>,
    ) -> Option<ResolvedDeclaration> {
        // A static ETS folder import names a **package**, whose exported
        // surface is the union of its modules'. The ordinary ladder only
        // resolves one entry file, so a package folder is answered by its
        // module list instead; every other specifier keeps the single selected
        // target unchanged.
        let targets = self.resolved_module_targets(from, &binding.specifier);
        if targets.is_empty() {
            return None;
        }
        let mut resolve = |name: &str, target: &PathBuf| match chain.as_deref_mut() {
            Some(chain) => self.resolve_export_visited(target, name, chain, false),
            None => self.resolve_export(target, name),
        };
        match &binding.imported {
            ImportedName::Named { name, .. } => {
                // A name published by two modules of one package is a
                // compile-time duplicate export. HAPX does not diagnose it
                // yet, so the binding refuses to choose one module.
                let mut answer = None;
                for target in &targets {
                    let resolved = resolve(name, target);
                    if let Some(resolved) = resolved {
                        if answer.is_some() {
                            return None;
                        }
                        answer = Some(resolved);
                    }
                }
                answer
            }
            ImportedName::Default => {
                let mut answer = None;
                for target in &targets {
                    if let Some(default) = resolve("default", target) {
                        if answer.is_some() {
                            return None;
                        }
                        answer = Some(default);
                    }
                }
                if let Some(default) = answer {
                    return Some(default);
                }
                if targets.len() != 1 {
                    return None;
                }
                // The CommonJS `export = <identifier>` shape (the dayjs
                // declaration is `export = dayjs`): no `default` export row
                // exists, so the default binding is that identifier's
                // declaration.
                let module_target = self.load(&targets[0])?;
                let (name, name_range) = module_target.tree.export_assignment.clone()?;
                Some(ResolvedDeclaration {
                    path: module_target.path.clone(),
                    uri: module_target.uri.clone(),
                    name: Some(name),
                    name_range,
                    file: module_target,
                    module_target: false,
                })
            }
            ImportedName::Namespace => {
                // A whole-module answer is one declaration shell. A package
                // folder has no single shell, so its first module is the
                // target the namespace spelling is projected through; every
                // named binding still resolves per module above.
                let file = self.load(targets.first()?)?;
                Some(ResolvedDeclaration {
                    path: file.path.clone(),
                    uri: file.uri.clone(),
                    name: None,
                    name_range: TextRange::empty(0u32.into()),
                    file,
                    module_target: true,
                })
            }
        }
    }

    /// [`resolve_binding`](Self::resolve_binding) at the DefMap level: the
    /// same target, keyed as defining file + [`LocalId`] through the
    /// defining file's ItemTree source map (task N3). The cycle guard is
    /// the re-export chain's visited set.
    pub fn resolve_binding_def(
        &self,
        from: &LoadedModule,
        binding: &ImportBinding,
    ) -> Option<ResolvedDef> {
        Self::def_of(self.resolve_binding(from, binding)?)
    }

    fn def_of(resolved: ResolvedDeclaration) -> Option<ResolvedDef> {
        let id = (!resolved.module_target)
            .then(|| resolved.file.tree.item_at_name(resolved.name_range))
            .flatten()
            .map(|entry| entry.id);
        Some(ResolvedDef {
            file: resolved.file,
            id,
            module_target: resolved.module_target,
        })
    }

    /// The location of exported `name` in the module at `path`, following
    /// re-export chains (cycles terminate via the chain's path guard; a chain
    /// past [`MAX_EXPORT_CHAIN_DEPTH`] or [`MAX_EXPORT_CHAIN_FRAMES`] answers
    /// `None`).
    ///
    /// # Which row answers
    ///
    /// `name` is answered by the first **publishing** row of the module's
    /// export table — keyed rows in table order, then `export *` fallthroughs —
    /// where a row publishes exactly when its clause leaves the declaration a
    /// meaning (`entry_publishes`, on the shared
    /// [`published_spaces`](super::item_tree::published_spaces) rule). That is
    /// the row the import catalog publishes for the same name, so a name's
    /// declaration identity is one answer across the catalog, the namespace
    /// member surface and this resolver.
    ///
    /// A name **no** row publishes still falls back to the first row that
    /// resolves at all. That conservative half is deliberate: a written import
    /// binding keeps resolving through a `type`-modified row, which is what
    /// keeps the importer's spelling — and the rename-refusal predicates over
    /// it — alive.
    pub fn resolve_export(&self, path: &Path, name: &str) -> Option<ResolvedDeclaration> {
        let Some(memo) = &self.export_roots else {
            return self.resolve_export_visited(path, name, &mut ExportChain::default(), false);
        };
        let cached = memo
            .borrow()
            .by_module
            .get(path)
            .and_then(|names| names.get(name))
            .cloned();
        if let Some(answer) = cached {
            #[cfg(debug_assertions)]
            super::member_candidates::record_request_export_root(true);
            return answer;
        }
        #[cfg(debug_assertions)]
        super::member_candidates::record_request_export_root(false);
        let answer = self.resolve_export_visited(path, name, &mut ExportChain::default(), false);
        if !self.cancelled() {
            let mut roots = memo.borrow_mut();
            if roots.entries < MAX_MEMOIZED_EXPORTS {
                roots
                    .by_module
                    .entry(path.to_path_buf())
                    .or_default()
                    .insert(name.to_owned(), answer.clone());
                roots.entries += 1;
            }
        }
        answer
    }

    fn resolve_export_visited(
        &self,
        path: &Path,
        name: &str,
        chain: &mut ExportChain,
        allow_ambient_local: bool,
    ) -> Option<ResolvedDeclaration> {
        chain.with_frame(path, |chain| {
            let file = self.load(path)?;
            // The row selection is the catalog's, not "first row by name": the
            // first **publishing** site wins, where a site publishes exactly
            // when its clause leaves the declaration a meaning
            // ([`published_spaces`], the one place the `type` narrowing is
            // decided — the same predicate `imports::catalog::keyed_exports`
            // folds every keyed row through, ).
            //
            // A name no site publishes still falls back to the first site that
            // resolves at all, in the same order. That is the deliberate
            // conservative half pinned: a *written* import binding must keep
            // resolving through a `type`-modified row, because the resolver's
            // answer is what keeps the importer's spelling — and the
            // rename-refusal predicates over it — alive
            // (`tests/resolution/type_only_import.rs`,
            // `a_written_binding_still_resolves_through_a_type_only_row`).
            // Failing closed here would leave that binding stale.
            let mut fallback = None;
            // Keyed entries first: local declarations, then named re-exports.
            for entry in file
                .tree
                .exports
                .iter()
                .filter(|entry| entry.exported == name)
            {
                let Some(candidate) = self.entry_declaration_visited(&file, entry, chain) else {
                    continue;
                };
                if entry_publishes(&candidate, entry.type_only, is_namespace_alias(entry)) {
                    return Some(candidate);
                }
                fallback.get_or_insert(candidate);
            }
            // SDK declaration modules expose ambient top-level declarations
            // through named re-exports even when the declaration itself has no
            // `export` modifier (`export { LengthMetrics } from './Graphics'`
            // targeting `declare class LengthMetrics`). Keep this allowance on
            // the named-export edge only, so a normal import still observes the
            // target module's explicit export table.
            if allow_ambient_local
                && fallback.is_none()
                && file.document.language().is_declaration()
                && let Some(item) = file.tree.find_by_name(name)
            {
                return Some(ResolvedDeclaration {
                    path: file.path.clone(),
                    uri: file.uri.clone(),
                    name: item.name.clone(),
                    name_range: super::scope::canonical_identity(&file.scope, item.name_range),
                    file,
                    module_target: false,
                });
            }
            // Fallthrough star re-exports, in source order; they never
            // re-export a default, and a keyed entry that publishes the name
            // has already answered.
            if name != "default" {
                for star in &file.tree.stars {
                    let Some(target) = self.resolve_specifier(
                        &file,
                        &star.specifier,
                        TextRange::empty(0u32.into()),
                    ) else {
                        continue;
                    };
                    let Some(found) = self.resolve_export_visited(&target, name, chain, false)
                    else {
                        continue;
                    };
                    // One hop of the catalog's star rule: a `type`-modified
                    // star publishes only the declaration's type meaning, so a
                    // name it empties is as unpublished as one the module never
                    // had and the next star may still publish it. A target that
                    // published the name as a namespace (`export * as ns`) is
                    // the one module-shaped name a star carries on.
                    if entry_publishes(&found, star.type_only, found.module_target) {
                        return Some(found);
                    }
                    fallback.get_or_insert(found);
                }
            }
            fallback
        })
    }

    /// Whether the module at `path` publishes the exported `name`, in the
    /// three-way form a missing-export report needs.
    ///
    /// # What reports
    ///
    /// [`ExportPresence::ProvenAbsent`] requires **every** surface the module
    /// can publish through to have been observed:
    ///
    /// * its keyed export table (declarations, local lists, named re-exports
    ///   and `export * as ns` aliases), read from the same lowered
    ///   [`ItemTree`](crate::analysis::item_tree::ItemTree) the resolver and
    ///   the import catalog read;
    /// * every `export *` hop, resolved through the same specifier ladder and
    ///   loaded through this graph, stopping at a cycle or the shared export
    ///   chain bounds — either of which is **unproven**, never absent;
    /// * the target's own parse: lexical or syntax errors make the export
    ///   table untrustworthy, so a broken target answers
    ///   [`Unproven`](Self::Unproven);
    /// * a relative specifier that establishes more than one candidate
    ///   (`./x` beside `x.ets` and `x.ts`) is ambiguous and answers
    ///   [`Unproven`](Self::Unproven), because this query cannot know which
    ///   module the compiler selected;
    /// * a non-source target (JSON/resource) is not an ArkTS module and
    ///   answers [`Unproven`](Self::Unproven), never absent.
    ///
    /// `default` is answered by a keyed `default` row or the CommonJS
    /// `export = <identifier>` shape; `export *` never publishes a default, so
    /// a module with neither is proven not to export one. The missing-export
    /// rule deliberately does not report default bindings (TS 1192 is a
    /// different code and anchor), but the query states the fact so a future
    /// owner does not have to re-derive it.
    ///
    /// A matching keyed row is [`Published`](Self::Published) whether or not
    /// the row's own target resolves: "the module states this exported name"
    /// is its export table's answer, and a re-export whose target is broken is
    /// the *exporting* file's error, not its importer's. This is the
    /// fail-closed direction — it can miss a report, never invent one.
    pub(crate) fn export_presence(&self, path: &Path, name: &str) -> ExportPresence {
        self.export_presence_visited(path, name, &mut ExportChain::default())
    }

    fn export_presence_visited(
        &self,
        path: &Path,
        name: &str,
        chain: &mut ExportChain,
    ) -> ExportPresence {
        chain
            .with_frame(path, |chain| {
                Some(self.export_presence_frame(path, name, chain))
            })
            .unwrap_or(ExportPresence::Unproven)
    }

    fn export_presence_frame(
        &self,
        path: &Path,
        name: &str,
        chain: &mut ExportChain,
    ) -> ExportPresence {
        match self.snapshot.language_for_path(path) {
            None | Some(LanguageKind::JavaScript) => return ExportPresence::Unproven,
            Some(_) => {}
        }
        let Some(file_id) = self.snapshot.file_id_for_path(path) else {
            return ExportPresence::Unproven;
        };
        let Some(parsed) = self.snapshot.parse_id(file_id) else {
            return ExportPresence::Unproven;
        };
        if !parsed.output.errors.is_empty() {
            return ExportPresence::Unproven;
        }
        let Some(file) = self.load(path) else {
            return ExportPresence::Unproven;
        };
        if file.tree.exports.iter().any(|entry| entry.exported == name) {
            return ExportPresence::Published;
        }
        if name == "default" {
            return if file.tree.export_assignment.is_some() {
                ExportPresence::Published
            } else {
                ExportPresence::ProvenAbsent
            };
        }
        // `export = <identifier>` (CommonJS) publishes the assigned entity's
        // members through a shape this table does not expand. A named query
        // cannot be proven absent there; the default half above is exact.
        if file.tree.export_assignment.is_some() {
            return ExportPresence::Unproven;
        }
        let mut unproven = false;
        for star in &file.tree.stars {
            let targets = self.resolve_specifier_entries_from(
                &file.path,
                &star.specifier,
                TextRange::empty(0u32.into()),
            );
            let [target] = targets.as_slice() else {
                unproven = true;
                continue;
            };
            match self.export_presence_visited(target, name, chain) {
                ExportPresence::Published => return ExportPresence::Published,
                ExportPresence::ProvenAbsent => {}
                ExportPresence::Unproven => unproven = true,
            }
        }
        if unproven {
            ExportPresence::Unproven
        } else {
            ExportPresence::ProvenAbsent
        }
    }

    /// The declaration one keyed export row of `file` names, resolved inside
    /// the caller's export chain: `None` when the row names no reachable
    /// declaration (a dropped local item, an unresolved specifier, an
    /// unloadable target, an import binding the tree does not hold).
    ///
    /// This is the export table's one per-row resolution: the keyed half of
    /// [`resolve_export_visited`] selects rows through it, and it applies the
    /// same reachability the catalog's own row reader does, so the row a caller
    /// selects and the declaration it names cannot drift apart.
    fn entry_declaration_visited(
        &self,
        file: &Arc<LoadedModule>,
        entry: &ExportEntry,
        chain: &mut ExportChain,
    ) -> Option<ResolvedDeclaration> {
        match &entry.source {
            ExportSource::Local(id) | ExportSource::DefaultReference(id) => {
                let item = file.tree.get(*id)?;
                Some(ResolvedDeclaration {
                    path: file.path.clone(),
                    uri: file.uri.clone(),
                    name: item.name.clone(),
                    // The export table may name any declaration of a
                    // *function* overload group (the first item for
                    // `export function f`, the item `by_name` holds
                    // for `export { f }`), so the range is
                    // canonicalized to that group's identity — the one
                    // in-file navigation keys occurrences on.
                    //
                    // The guarantee is exactly that wide. A merged
                    // `var` group cannot be canonicalized here: the
                    // binder replaced the merged declaration's own name
                    // token with the group identity
                    // (`scope::hoist_vars`), so `canonical_identity`
                    // finds no symbol owning the later declaration's
                    // ItemTree range and hands it back unchanged. An
                    // importer of `export { state }` after
                    // `var state = 1; var state = 2;` therefore binds
                    // the *later* declaration while in-file navigation
                    // uses the first — the merged-`var` export gap,
                    // pinned in `tests/analysis/overload_identity.rs`.
                    name_range: super::scope::canonical_identity(&file.scope, item.name_range),
                    file: file.clone(),
                    module_target: false,
                })
            }
            ExportSource::Import(id) => {
                // Import-forwarded export: the binding's own identity.
                // Its specifier may point anywhere the import ladder
                // resolves, including the same file (refused by the
                // path guard) or a module that forwards it again.
                let binding = file.tree.import(*id)?;
                self.resolve_binding_with_chain(file, binding, Some(chain))
            }
            ExportSource::ReExport {
                specifier,
                imported,
                ..
            } => {
                let targets = self.resolved_module_targets(file, specifier);
                let mut answer = None;
                for target in targets {
                    if let Some(candidate) =
                        self.resolve_export_visited(&target, imported, chain, true)
                    {
                        if answer.is_some() {
                            return None;
                        }
                        answer = Some(candidate);
                    }
                }
                answer
            }
            ExportSource::Star { specifier, .. } => {
                let target =
                    self.resolve_specifier(file, specifier, TextRange::empty(0u32.into()))?;
                let target_file = self.load(&target)?;
                Some(ResolvedDeclaration {
                    path: target_file.path.clone(),
                    uri: target_file.uri.clone(),
                    name: None,
                    name_range: TextRange::empty(0u32.into()),
                    file: target_file,
                    module_target: true,
                })
            }
        }
    }

    /// The declaration a keyed export entry forwards to: a direct named
    /// re-export (`export { x } from 'spec'`) or an import-forwarded export
    /// (`export { x }` where `x` is an import binding of this file, the
    /// `@kit.*` barrel shape). Keyed star entries and entries that resolve to a
    /// local declaration answer `None` here — a local declaration is not
    /// *forwarded* anywhere, it is [`ExportEntry::source`]'s
    /// [`ExportSource::Local`].
    pub fn forward_target(
        &self,
        from: &LoadedModule,
        entry: &ExportEntry,
    ) -> Option<ResolvedDeclaration> {
        let (specifier, imported) = match &entry.source {
            ExportSource::ReExport {
                specifier,
                imported,
                ..
            } => (specifier, imported.as_str()),
            ExportSource::Import(id) => {
                let binding = from.tree.import(*id)?;
                let imported = match &binding.imported {
                    ImportedName::Named { name, .. } => name.as_str(),
                    ImportedName::Default => "default",
                    // A namespace binding forwards the whole module, which has
                    // no single declaration to point at.
                    ImportedName::Namespace => return None,
                };
                (&binding.specifier, imported)
            }
            ExportSource::Local(_)
            | ExportSource::DefaultReference(_)
            | ExportSource::Star { .. } => return None,
        };
        let targets = self.resolved_module_targets(from, specifier);
        let mut answer = None;
        for target in targets {
            let candidate = if LanguageKind::from_path(&target)
                .is_some_and(|language| language.is_declaration())
            {
                self.resolve_export_visited(&target, imported, &mut ExportChain::default(), true)
            } else {
                self.resolve_export(&target, imported)
            };
            if let Some(candidate) = candidate {
                if answer.is_some() {
                    return None;
                }
                answer = Some(candidate);
            }
        }
        answer
    }

    /// Reverse references: every file the VFS knows about — the snapshot's
    /// published inputs plus its open documents — whose import bindings
    /// resolve into `target`, with the resolving binding each.
    ///
    /// Sorted by path; one entry per binding (several bindings of one file can
    /// bind the same symbol through different spellings). Complete for the
    /// snapshot's file table, and deliberately *not* a project-wide answer: a
    /// file no load read and no editor opened is invisible here (see the module
    /// documentation).
    pub fn reverse_dependencies(&self, target: &Path) -> Vec<Importer> {
        let mut out = Vec::new();
        // `known_paths()` is sorted by path for determinism.
        for path in self.snapshot.known_paths() {
            if path == *target {
                continue;
            }
            let Some(file) = self.load(&path) else {
                continue;
            };
            for binding in &file.tree.imports {
                let resolved = self.resolve_binding(&file, binding);
                if resolved
                    .as_ref()
                    .is_some_and(|resolved| resolved.path == *target)
                {
                    out.push(Importer {
                        file: file.clone(),
                        binding: binding.clone(),
                        resolved,
                    });
                }
            }
        }
        out
    }

    /// The SDK's ambient/global declaration of `name`, if the snapshot's
    /// published ambient surface declares it: `Text`, `Column`, `Resource` —
    /// the names HarmonyOS makes visible without an import.
    ///
    /// The answer points into the declaring SDK file
    /// (`<subroot>/component/text.d.ts`, `<subroot>/api/global/resource.d.ts`,
    /// or a top-level `<subroot>/*.d.ts`), at the declaration's own name token,
    /// canonicalized to its group identity exactly as
    /// [`resolve_export`](Self::resolve_export) canonicalizes an exported
    /// declaration — so an overload group answers one range for both the
    /// caret and the occurrence scan.
    ///
    /// Only **published** ambient declarations are visible: the index reads
    /// the snapshot's frozen inputs (plus open documents) and is filtered so
    /// it never reaches the provider. A name no published ambient file
    /// declares answers `None` — fail closed, so navigation never invents a
    /// target for a global the SDK did not publish. A snapshot with no SDK (no
    /// declaration subroot) or no published ambient file answers `None` for
    /// every name, and a request over such a snapshot behaves exactly as it did
    /// before this entry existed.
    ///
    /// # Deliberate non-coverage
    ///
    /// Which names are indexed is the resolution layer's rule
    /// ([`crate::resolution::ambient::declared_ambient_names`]), not a second
    /// spelling here. It keys top-level declaration keywords and the members of
    /// a top-level `declare global { … }` block, so:
    ///
    /// * a `declare global { … }` block's members **are** indexed — they are
    ///   globals, and the resolution index records them;
    /// * a member of a nested `namespace`/`class`/`interface` body is not
    ///   indexed (it is not a global), and a name spelled only in the
    ///   right-hand side of a `type` alias is not reached;
    /// * `api/@ohos.*.d.ts` and `kits/**` are **not** ambient globals and are
    ///   excluded ([`is_ambient_declaration`] admits only the three ambient
    ///   areas);
    /// * a name a published ambient file only **re-exports**
    ///   (`export * from`, `export { X } from`) is not indexed: the index is
    ///   lexical over the file's own declarations and does not follow a
    ///   re-export chain.
    pub fn resolve_ambient(&self, name: &str) -> Option<ResolvedDeclaration> {
        let (path, name_range) = self.ambient_sites(name).first()?.clone();
        let file = self.load(&path)?;
        Some(ResolvedDeclaration {
            path: file.path.clone(),
            uri: file.uri.clone(),
            name: Some(name.to_string()),
            name_range,
            file,
            module_target: false,
        })
    }

    /// Every **published** declaration site of one ambient name, in the
    /// resolution layer's order (`R1-AMBIENT-TYPE-SURFACE`).
    ///
    /// A declaration-merged name — two `interface`s, a `namespace` and a
    /// `function`, a class and an interface — has more than one site, and a
    /// type surface that reads only [`resolve_ambient`](Self::resolve_ambient)
    /// would silently see the first file's members and drop the rest. This is
    /// the accessor that keeps the merge visible to `analysis::sdk_surface`,
    /// with the same publication filter as the canonical answer: a path the
    /// snapshot does not answer for without the provider is not in the group.
    ///
    /// Empty when the name is unknown or no site is published, so a caller that
    /// wants "unknown ambient name" and "declared but unpublished" to differ
    /// must consult [`ambient_names`](Self::ambient_names) as well.
    pub fn resolve_ambient_group(&self, name: &str) -> Vec<ResolvedDeclaration> {
        self.ambient_sites(name)
            .iter()
            .filter_map(|(path, name_range)| {
                let file = self.load(path)?;
                Some(ResolvedDeclaration {
                    path: file.path.clone(),
                    uri: file.uri.clone(),
                    name: Some(name.to_string()),
                    name_range: *name_range,
                    file,
                    module_target: false,
                })
            })
            .collect()
    }

    /// The SDK member an ArkUI **component attribute** names: for
    /// `Text('x').fontSize(12)`, `component = "Text"` and `attribute =
    /// "fontSize"` answer the `fontSize` member token of `declare class
    /// TextAttribute` in the SDK's `component/text.d.ts`.
    ///
    /// The component's attribute class is spelled as `<Component>Attribute` and
    /// resolved **by name** through [`resolve_ambient`](Self::resolve_ambient)'s
    /// declaration-driven index, so the declaring file's stem is irrelevant
    /// (`ActionSheet` in `component/action_sheet.d.ts`, `Alignment` in
    /// `component/enums.d.ts`). The pair resolves only when
    /// `<Component>Attribute` is a top-level ambient declaration this table
    /// published *and* it has a child named `attribute`. The child's identity is
    /// returned, so a mixed static/instance group keys the same member the
    /// occurrence scan does.
    ///
    /// Non-coverage: a component whose `<Name>Attribute` type is not itself a
    /// top-level ambient name — a nested or aliased type — answers `None`,
    /// because the index never descends into a declaration body.
    pub fn resolve_ambient_attribute(
        &self,
        component: &str,
        attribute: &str,
    ) -> Option<(PathBuf, TextRange)> {
        let class = format!("{component}Attribute");
        let (path, name_range) = self.ambient_sites(&class).first()?.clone();
        let file = self.load(&path)?;
        // The class is a **top-level** ambient declaration, so the root scope's
        // own symbol list is exactly where to look; matching the indexed range
        // first keeps the answer on the declaration the index chose (a merged
        // `class`/`interface` group still keys its group identity).
        let body = file
            .scope
            .symbols
            .iter()
            .find(|symbol| symbol.name_range == name_range || symbol.identity == name_range)
            .or_else(|| crate::analysis::scope::find_symbol(&file.scope, &class))?;
        body.children
            .iter()
            .find(|child| child.name == attribute)
            .map(|child| (path, child.identity))
    }

    /// Every name the snapshot's published ambient surface declares, sorted
    /// and deduplicated.
    ///
    /// This is the enumerable half of the same index
    /// [`resolve_ambient`](Self::resolve_ambient) queries by name: the set is
    /// exactly the keys that resolve there, built from the same frozen inputs
    /// with the same zero-provider guarantee. Sorted, so an unqualified
    /// completion list drawn from it is deterministic without a second sort.
    pub fn ambient_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .snapshot
            .sdk
            .ambient_index()
            .names()
            .into_iter()
            .filter(|name| !self.ambient_sites(name).is_empty())
            .collect();
        names.sort_unstable();
        names
    }

    /// The published declaration sites of **one** ambient name, resolved by
    /// name through the SDK model's own index and memoized per graph (issue
    /// The returned `Arc` is shared, so the sites are immutable once
    /// resolved and every later ask for the same name is a borrow plus a
    /// clone.
    fn ambient_sites(&self, name: &str) -> Arc<AmbientSites> {
        let counters = self.snapshot.query_counters();
        if let Some(sites) = self.ambient.borrow().get(name) {
            counters.record_hit(QueryKind::AmbientSites);
            return sites.clone();
        }
        if let Some(sites) = self.snapshot.remembered_ambient_sites(name) {
            counters.record_hit(QueryKind::AmbientSites);
            self.ambient
                .borrow_mut()
                .insert(name.to_string(), sites.clone());
            return sites;
        }
        let sites = Arc::new(counters.counted(QueryKind::AmbientSites, || {
            self.ambient_sites_uncached(name)
        }));
        self.snapshot.remember_ambient_sites(name, &sites);
        self.ambient
            .borrow_mut()
            .insert(name.to_string(), sites.clone());
        sites
    }

    /// Resolve one ambient name's sites from the snapshot's frozen inputs.
    ///
    /// The name's candidate sites come from the resolution layer's
    /// declaration-driven index ([`SdkModel::ambient_index`]), built once
    /// while the model was built: analysis never re-spells the layout, never
    /// re-scans a declaration file and never guesses a name from a file name,
    /// and — the point of the per-name shape — a query for one name never
    /// touches the sites of any other. The load pays the ordinary per-file
    /// lowering, all of it over published text.
    ///
    /// Determinism, the zero-IO guarantee and the publication filter are
    /// documented on the memo's value type; a site's range is the
    /// **canonicalized group identity** the declaring file's scope records
    /// for the indexed declaration — the same canonicalization
    /// [`Self::resolve_export`] applies to an exported declaration.
    fn ambient_sites_uncached(&self, name: &str) -> AmbientSites {
        let mut sites: Vec<(PathBuf, TextRange)> = Vec::new();
        let index = self.snapshot.sdk.ambient_index();
        for (path, range) in index.declarations_of(name) {
            // Only a file the snapshot already answers for without the
            // provider may enter the surface: the filter keeps an ambient
            // path the loader's model indexed but never published out of it
            // (fail closed), and it is what makes this resolution IO-free.
            if self.snapshot.text_for_path(path).is_none() {
                continue;
            }
            let Some(file) = self.load(path) else {
                continue;
            };
            let identity = super::scope::canonical_identity(&file.scope, *range);
            let site = (file.path.clone(), identity);
            if !sites.contains(&site) {
                sites.push(site);
            }
        }
        sites
    }
}

// ------------------------------------------------- imports-only lowering

/// The import bindings of a parsed file — [`ItemTree::imports`] and nothing
/// else — and, parallel to them, the specifier the **load's own extraction**
/// reported for the clause each binding came from.
///
/// The bindings are the imports-only half of [`ItemTree::lower`], and they are
/// read by the **same** typed clause view + projection the full lowering's
/// second pass uses ([`item_tree::import_bindings`], `pub(crate)` for this
/// reader): one implementation, so the two lowerings cannot disagree about a
/// binding, its kind, its ranges or its space. The structural read itself lives
/// in `syntax::typed_ast::import_export`; this path only pairs the projection
/// with the load's outline. The walk *around* that reader stays separate
/// here because the full lowering is one indivisible unit behind
/// [`ItemTree::lower`] — its declaration pass, export table, DefMap and binder
/// are precisely the work an imports-only reader must not pay for — while this
/// one pairs each clause with the outline specifier below.
/// `tests/checker/planning.rs::both_import_reads_are_published_for_every_shape_and_agree_on_identity`
/// compares the two lists (binding, kind, imported name, every range and the
/// specifier both walks read off the CST) over fourteen clause shapes. Since
/// this function calls the shared walk, the binding half of that comparison is
/// identical by construction; the schedule's independent property is the
/// specifier list below, which the test pins against the loader's outline.
///
/// The specifier list is the load's, not the clause walk's: the load discovers
/// what to read from the parser's outline ([`Item::module_path`], one
/// [`ItemKind::Import`] item per top-level `import` clause) while the typed
/// clause view reads the node, and the two still disagree on one clause form the
/// outline marks malformed with no specifier — `import x = require('…')`. The
/// load never probes that ladder, so a planner that resolved the clause walk's
/// specifier left the frozen inputs behind the load's budget (measured: 2
/// provider reads; `R5-CHECK-PLANNING-LOAD-COST`). (`import type X from '…'`
/// was the other such form until `R1-TYPE-ONLY-IMPORT-EDGE` taught the outline
/// its specifier, so it is now probed and planned like an ordinary clause.)
/// Pairing is by **span**: the outline item carrying the clause's own
/// statement, so a clause the outline never recorded cannot shift a later
/// clause's specifier onto it, and an unmatched clause resolves nothing
/// (fail closed).
///
/// [`Item::module_path`]: crate::syntax::ast::Item::module_path
/// [`ItemKind::Import`]: crate::syntax::ast::ItemKind::Import
fn import_bindings_only(parsed: &ParseOutput) -> (Vec<ImportBinding>, Vec<Option<String>>) {
    let outline: Vec<&Item> = parsed
        .module
        .items
        .iter()
        .filter(|item| item.kind == ItemKind::Import)
        .collect();
    let mut bindings = Vec::new();
    let mut plan_specifiers = Vec::new();
    let mut offset = TextPosition::default();
    for child in parsed.green.children() {
        let start = offset;
        offset += child.text_len();
        if let GreenElement::Node(node) = child
            && node.kind() == SyntaxKind::ImportDeclaration
        {
            let range = TextRange::new(start, offset);
            let specifier = outline
                .iter()
                .find(|item| item.range == range)
                .and_then(|item| item.module_specifier.clone());
            for binding in item_tree::import_bindings(&node, start) {
                bindings.push(binding);
                plan_specifiers.push(specifier.clone());
            }
        }
    }
    (bindings, plan_specifiers)
}

/// Every module specifier one parse names, in source order: the top-level
/// import and re-export clauses, then the literal expression-position dynamic
/// imports.
///
/// The two shapes come from the one record the parser publishes for this
/// question ([`Item::module_path`] over `items`, and
/// [`Module::dynamic_imports`](crate::syntax::ast::Module::dynamic_imports)),
/// which is exactly what the loader's closure walk follows — an import of a
/// *dependency relation* owes both, because a re-export chain and a dynamic
/// import both make one file's surface reachable from another. Read for a
/// relation, never for planning: planning resolves
/// [`planner_specifiers`](ModuleImports::planner_specifiers), the narrower set
/// the load's clause bindings reported.
///
/// [`Item::module_path`]: crate::syntax::ast::Item::module_path
pub(crate) fn named_specifiers(parsed: &ParseOutput) -> impl Iterator<Item = &str> {
    parsed
        .module
        .items
        .iter()
        .filter_map(Item::module_path)
        .chain(parsed.module.dynamic_imports.iter().filter_map(|import| {
            import
                .specifier
                .as_ref()
                .map(|literal| literal.text.as_str())
        }))
}

impl LoadedModule {
    fn build(
        path: PathBuf,
        uri: String,
        open: bool,
        parsed: &Arc<ParsedFile>,
        summary: &Arc<SemanticSummary>,
    ) -> LoadedModule {
        let lowered = summary.lowered();
        let binder = summary.binder();
        // The module's document is the **parse's own text generation**
        // ([`crate::text::FileText`]): the same allocation and the same line
        // index the cache holds and the input published, so a load copies no
        // file's text and builds no line index. `Document::from_file_text` is
        // the zero-copy constructor; `Document::new` would copy the bytes.
        let document = Document::from_file_text(uri.clone(), 0, parsed.text.clone());
        // The parse was resolved and counted at the snapshot's parse entry
        // point (`AnalysisSnapshot::parse_file`); this function lowers it and
        // must not parse again.
        let output = &parsed.output;
        // The lowering is the **host's** semantic summary
        // ([`SemanticCache`](crate::analysis::semantic_cache::SemanticCache)),
        // handed in by the caller: the module graph does not lower a file at
        // all. The very `Arc`s a check of the same file will read are the ones
        // recorded here, which is what makes a load followed by a type-check
        // lower the file once — and a later request lower it not at all. The
        // counters move at that boundary
        // (`AnalysisSnapshot::semantic_summary_of`), never here.
        let tree = lowered.tree().clone();
        // The binder half comes from the host's shared semantic summary (issue
        // every field below is a refcount clone of a value built once per
        // parse by `build_binder_bundle`, never a per-request rebuild.
        let _ = output;
        let def_map = lowered.def_map().clone();
        LoadedModule {
            path,
            uri,
            open,
            document,
            tree,
            scope: binder.scope.clone(),
            identifier_names: binder.identifier_names.clone(),
            may_contribute_globals: binder.may_contribute_globals,
            expression_bodies: binder.expression_bodies.clone(),
            namespaces: binder.namespaces.clone(),
            labels: binder.labels.clone(),
            braces: binder.braces.clone(),
            def_map,
            dynamic_imports: binder.dynamic_imports.clone(),
        }
    }

    /// The exported names of the top-level declaration whose name token
    /// spans `name_range` (empty when the declaration is not top-level, e.g.
    ///
    /// Kept (rather than removed as unused) as one of the export-table
    /// primitives the cross-file query surface exposes next to
    /// [`ModuleGraph::reverse_dependencies`]: it is the reverse of an export
    /// clause lookup, and the N3 follow-up tests lock its semantics. It has
    /// no production consumer yet.
    pub fn exported_name(&self, name_range: TextRange) -> Option<String> {
        let item = self
            .tree
            .items
            .iter()
            .find(|item| item.name_range == name_range)?;
        self.tree
            .exported_names(item.id)
            .first()
            .map(|name| (*name).to_string())
    }

    /// The expression-position dynamic imports this module's parse recorded,
    /// in source order.
    ///
    /// This is the **record**, not the answer: whether a specifier resolves is
    /// [`ModuleGraph::dynamic_imports_of`]'s verdict. The navigation family
    /// reads it for the caret's identifier — the literal token a rename would
    /// rewrite — and the load's closure walk reads the same list through the
    /// parse it already holds.
    pub fn dynamic_imports(&self) -> &[DynamicImport] {
        self.dynamic_imports.as_ref()
    }
}

/// The binder half of one file's semantic summary: everything a load carries
/// beside the lowering, built from the parse alone.
///
/// This is the **one** construction site of the bundle. The host's
/// [`SemanticCache`](crate::analysis::semantic_cache::SemanticCache) calls it at most
/// once per parse, outside any lock, and every later load — of this snapshot or
/// of any later one — reads the same values through [`LoadedModule`]'s shared
/// fields.
///
/// The work is the file's CST and outline: `bind_module` reads the module
/// outline's declarations and the green tree's callable stream (its declared
/// type parameters and parameter binding leaves), the three indexes walk the
/// green tree, and `link_scopes` bridges the scope tree to the lowered
/// declarations. Nothing here reads a provider, a document or another file,
/// which is what makes the bundle a pure function of the parse and safe to file
/// under its identity.
pub(crate) fn build_binder_bundle(
    parsed: &ParseOutput,
    lowered: &Arc<LoweredFile>,
) -> BinderBundle {
    let tree = lowered.tree();
    // The binder's import symbols are the clause table's own bindings (the
    // local aliases), not the outline item's imported-name projection: one
    // source of truth for what an `import` clause binds.
    let mut scope = bind_module(parsed, &tree.imports);
    let expression_bodies = class_expression_bodies(&parsed.module);
    let namespaces = NamespaceIndex::build(&parsed.green);
    let labels = LabelIndex::build(&parsed.green);
    // The statement-vs-expression verdict per brace group: the
    // navigation family's `this_group` reads it to tell a labelled/case body
    // from an object literal, so a `:`-preceded group is only a literal when
    // the CST proves it an expression.
    let braces = BraceContextIndex::build(&parsed.green);
    // Binder bridge (task N3): function-body scopes carry their owning ItemTree
    // declaration's id.
    link_scopes(&mut scope, tree);
    let identifier_names: std::collections::BTreeSet<String> = parsed
        .green
        .tokens()
        .into_iter()
        .filter(|token| {
            token.kind() == crate::syntax::SyntaxKind::Token(crate::syntax::TokenKind::Ident)
        })
        .map(|token| token.text().to_string())
        .collect();
    let may_contribute_globals = !crate::analysis::syntax_role::is_module_shape(&parsed.module)
        || crate::resolution::ambient::has_global_augmentation(&parsed.green.text());
    BinderBundle {
        may_contribute_globals,
        identifier_names: identifier_names.into_iter().collect::<Vec<_>>().into(),
        scope: Arc::new(scope),
        expression_bodies: expression_bodies.into(),
        namespaces: Arc::new(namespaces),
        labels: Arc::new(labels),
        braces: Arc::new(braces),
        dynamic_imports: parsed.module.dynamic_imports.clone().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolver_host() -> crate::analysis::host::AnalysisHost {
        let project = crate::project::model::ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/resolver"),
            workspace_uri: "file:///resolver".to_owned(),
            modules: vec![crate::project::model::ModuleModel {
                name: "entry".to_owned(),
                root: PathBuf::from("/resolver"),
                source_root: PathBuf::from("/resolver"),
                language: crate::text::LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: crate::project::SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "resolver-test".to_owned(),
        };
        crate::analysis::host::AnalysisHost::new(
            Arc::new(project),
            Arc::new(crate::resolution::sdk::SdkModel::empty()),
        )
    }

    #[test]
    fn specifier_memo_keeps_caller_identity_ambiguity_and_snapshot_isolation() {
        let mut host = resolver_host();
        for path in ["a/lib.ets", "a/lib.ts", "b/lib.ets"] {
            host.open(Document::new(
                format!("file:///resolver/{path}"),
                1,
                "export const x = 1;",
            ));
        }
        let old = host.snapshot();
        let graph = ModuleGraph::new(&old);
        let a = Path::new("/resolver/a/main.ets");
        let b = Path::new("/resolver/b/main.ets");
        let at = TextRange::empty(0u32.into());
        let expected = graph.compute_specifier_entries_from(a, "./lib", at);
        assert_eq!(expected.len(), 2, "ambiguity must survive the memo");
        let same_revision = host.snapshot();
        let first = graph.shared_specifier_entries(a, "./lib", at);
        let next = ModuleGraph::new(&same_revision).shared_specifier_entries(a, "./lib", at);
        assert!(
            Arc::ptr_eq(&first, &next),
            "requests share the resolved paths"
        );
        for _ in 0..100 {
            assert_eq!(
                graph.resolve_specifier_entries_from(a, "./lib", at),
                expected
            );
        }
        assert_eq!(
            graph.resolve_specifier_from(a, "./lib", at),
            expected.first().cloned()
        );
        assert_eq!(
            graph.resolve_specifier_from(b, "./lib", at),
            Some(PathBuf::from("/resolver/b/lib.ets"))
        );
        assert!(graph.resolve_specifier_from(a, "./new", at).is_none());
        host.open(Document::new(
            "file:///resolver/a/new.ets",
            1,
            "export const added = 1;",
        ));
        let new = host.snapshot();
        let new_graph = ModuleGraph::new(&new);
        assert_eq!(
            new_graph.resolve_specifier_from(a, "./new", at),
            Some(PathBuf::from("/resolver/a/new.ets"))
        );
        assert!(
            graph.resolve_specifier_from(a, "./new", at).is_none(),
            "old snapshot's absence stays frozen"
        );
        assert_eq!(graph.seam_reads(), 0);
    }

    #[test]
    fn empty_graph_loads_nothing() {
        let project = crate::project::model::ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/nowhere"),
            workspace_uri: "file:///nowhere".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: crate::project::SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "test".to_string(),
        };
        let sdk = crate::resolution::sdk::SdkModel::empty();
        let host = crate::analysis::host::AnalysisHost::new(Arc::new(project), Arc::new(sdk));
        let snapshot = host.snapshot();
        let graph = ModuleGraph::new(&snapshot);
        assert!(graph.load(Path::new("/nowhere/missing.ets")).is_none());
        assert!(graph.load_uri("file:///nowhere/missing.ets").is_none());
    }

    #[test]
    fn full_module_loads_share_by_path_identity_and_target_edit_invalidates() {
        let mut host = resolver_host();
        let uri = "file:///resolver/a/main.ets";
        let path = Path::new("/resolver/a/main.ets");
        host.open(Document::new(uri, 1, "export const value = 1;"));

        let first_snapshot = host.snapshot();
        let first_revision = host.revision();
        let first = ModuleGraph::new(&first_snapshot)
            .load(path)
            .expect("the open document loads");
        assert_eq!(
            first_snapshot.query_executions(QueryKind::ModuleGraphLoad),
            1
        );
        let first_cache = host.module_load_cache_stats();
        assert_eq!(first_cache.entries, 1);
        assert_eq!(first_cache.misses, 1);

        let same_revision = host.snapshot();
        assert_eq!(host.revision(), first_revision);
        let reused = ModuleGraph::new(&same_revision)
            .load(path)
            .expect("the same revision reuses the loaded module");
        assert!(Arc::ptr_eq(&first, &reused));
        assert_eq!(
            same_revision.query_executions(QueryKind::ModuleGraphLoad),
            0,
            "a shared positive load must not execute twice"
        );
        assert_eq!(same_revision.query_hits(QueryKind::ModuleGraphLoad), 1);
        assert_eq!(same_revision.query_counters().module_graph_cache_hits(), 1);
        let shared_cache = host.module_load_cache_stats();
        assert_eq!(shared_cache.entries, 1);
        assert_eq!(shared_cache.resident_bytes, first_cache.resident_bytes);
        assert_eq!(shared_cache.hits, 1);

        let missing = Path::new("/resolver/a/missing.ets");
        assert!(ModuleGraph::new(&same_revision).load(missing).is_none());
        let executions_after_negative = same_revision.query_executions(QueryKind::ModuleGraphLoad);
        assert_eq!(executions_after_negative, 1);
        assert!(ModuleGraph::new(&same_revision).load(missing).is_none());
        assert_eq!(
            same_revision.query_executions(QueryKind::ModuleGraphLoad),
            executions_after_negative,
            "a shared negative load must not execute twice"
        );
        assert_eq!(same_revision.query_hits(QueryKind::ModuleGraphLoad), 2);
        assert_eq!(same_revision.query_counters().module_graph_cache_hits(), 2);
        let negative_cache = host.module_load_cache_stats();
        assert_eq!(negative_cache.entries, 2);
        assert_eq!(negative_cache.hits, 2);

        host.open(Document::new(uri, 2, "export const value = 2;"));
        let changed = host.snapshot();
        assert_ne!(host.revision(), first_revision);
        let changed_module = ModuleGraph::new(&changed)
            .load(path)
            .expect("the edited document loads");
        assert!(!Arc::ptr_eq(&first, &changed_module));
        assert_eq!(changed_module.document.text(), "export const value = 2;");
        assert_eq!(
            changed.query_executions(QueryKind::ModuleGraphLoad),
            1,
            "a changed revision must execute a fresh load"
        );
    }

    #[test]
    fn unrelated_open_edit_and_close_retain_the_loaded_module() {
        let mut host = resolver_host();
        let retained_uri = "file:///resolver/a/retained.ets";
        let retained_path = Path::new("/resolver/a/retained.ets");
        let unrelated_uri = "file:///resolver/a/unrelated.ets";
        host.open(Document::new(retained_uri, 1, "export const retained = 1;"));

        let first = ModuleGraph::new(&host.snapshot())
            .load(retained_path)
            .expect("the retained document loads");
        let seeded = host.module_load_cache_stats();
        assert_eq!((seeded.entries, seeded.misses), (1, 1));

        host.open(Document::new(
            unrelated_uri,
            1,
            "export const unrelated = 1;",
        ));
        let after_open = host.snapshot();
        let reopened = ModuleGraph::new(&after_open)
            .load(retained_path)
            .expect("an unrelated open retains the shell");
        assert!(Arc::ptr_eq(&first, &reopened));
        assert_eq!(after_open.query_executions(QueryKind::ModuleGraphLoad), 0);
        assert_eq!(after_open.query_hits(QueryKind::ModuleGraphLoad), 1);
        assert_eq!(after_open.query_counters().module_graph_cache_hits(), 1);

        host.open(Document::new(
            unrelated_uri,
            2,
            "export const unrelated = 2;",
        ));
        let after_edit = host.snapshot();
        let edited_sibling = ModuleGraph::new(&after_edit)
            .load(retained_path)
            .expect("an unrelated edit retains the shell");
        assert!(Arc::ptr_eq(&first, &edited_sibling));
        assert_eq!(after_edit.query_executions(QueryKind::ModuleGraphLoad), 0);
        assert_eq!(after_edit.query_hits(QueryKind::ModuleGraphLoad), 1);

        assert!(host.close(unrelated_uri));
        let after_close = host.snapshot();
        let closed_sibling = ModuleGraph::new(&after_close)
            .load(retained_path)
            .expect("an unrelated close retains the shell");
        assert!(Arc::ptr_eq(&first, &closed_sibling));
        assert_eq!(after_close.query_executions(QueryKind::ModuleGraphLoad), 0);
        assert_eq!(after_close.query_hits(QueryKind::ModuleGraphLoad), 1);

        let stats = host.module_load_cache_stats();
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.views, 1);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.hits, 3);
        assert_eq!(stats.resident_bytes, seeded.resident_bytes);
    }

    #[test]
    fn target_published_input_change_invalidates_the_loaded_module() {
        let mut host = resolver_host();
        let path = Path::new("/resolver/a/closed.ets");
        let mut first_input = crate::base_db::InputTransaction::new();
        first_input.set_file(
            path,
            Arc::from("export const value = 1;"),
            None,
            Some(LanguageKind::ArkTs),
        );
        host.apply(first_input);
        let first = ModuleGraph::new(&host.snapshot())
            .load(path)
            .expect("the first published input loads");
        assert_eq!(first.document.text(), "export const value = 1;");

        let mut second_input = crate::base_db::InputTransaction::new();
        second_input.set_file(
            path,
            Arc::from("export const value = 2;"),
            None,
            Some(LanguageKind::ArkTs),
        );
        host.apply(second_input);
        let changed = host.snapshot();
        let second = ModuleGraph::new(&changed)
            .load(path)
            .expect("the changed published input loads");
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.document.text(), "export const value = 2;");
        assert_eq!(changed.query_executions(QueryKind::ModuleGraphLoad), 1);
        assert_eq!(changed.query_counters().module_graph_cache_hits(), 0);
    }

    #[test]
    fn negative_module_load_survives_an_unrelated_revision() {
        let mut host = resolver_host();
        let missing = Path::new("/resolver/a/missing.ets");
        let first = host.snapshot();
        assert!(ModuleGraph::new(&first).load(missing).is_none());
        assert_eq!(first.query_executions(QueryKind::ModuleGraphLoad), 1);

        host.open(Document::new(
            "file:///resolver/a/unrelated.ets",
            1,
            "export const unrelated = 1;",
        ));
        let second = host.snapshot();
        assert!(ModuleGraph::new(&second).load(missing).is_none());
        assert_eq!(
            second.query_executions(QueryKind::ModuleGraphLoad),
            0,
            "an unrelated revision does not execute a cached negative load again"
        );
        assert_eq!(second.query_hits(QueryKind::ModuleGraphLoad), 1);
        assert_eq!(second.query_counters().module_graph_cache_hits(), 1);
        assert_eq!(host.module_load_cache_stats().entries, 1);
    }

    #[test]
    fn source_root_identity_and_parse_config_moves_invalidate_the_shell() {
        use crate::base_db::{SourceRootConfig, SourceRootId};

        let mut host = resolver_host();
        let uri = "file:///resolver/a/main.ets";
        let path = Path::new("/resolver/a/main.ets");
        host.open(Document::new(uri, 1, "export const value = 1;"));
        let first_root = SourceRootId::from_raw(41);
        let second_root = SourceRootId::from_raw(42);
        let api_10 = SourceRootConfig {
            api_level: Some(10),
            ..SourceRootConfig::arkts()
        };
        let api_11 = SourceRootConfig {
            api_level: Some(11),
            ..SourceRootConfig::arkts()
        };
        host.set_file_source_root(uri, first_root);
        host.set_source_root_config(first_root, api_10);

        let first = ModuleGraph::new(&host.snapshot())
            .load(path)
            .expect("the first source-root identity loads");

        host.set_file_source_root(uri, second_root);
        host.set_source_root_config(second_root, api_10);
        let moved_root = host.snapshot();
        let moved = ModuleGraph::new(&moved_root)
            .load(path)
            .expect("the moved source-root identity loads");
        assert!(
            !Arc::ptr_eq(&first, &moved),
            "a source-root identity move must not reuse the shell"
        );
        assert_eq!(moved_root.query_executions(QueryKind::ModuleGraphLoad), 1);
        assert_eq!(moved_root.query_counters().module_graph_cache_hits(), 0);

        host.set_source_root_config(second_root, api_11);
        let moved_config = host.snapshot();
        let reconfigured = ModuleGraph::new(&moved_config)
            .load(path)
            .expect("the parse-config move loads");
        assert!(
            !Arc::ptr_eq(&moved, &reconfigured),
            "a parse-config move must not reuse the shell"
        );
        assert_eq!(moved_config.query_executions(QueryKind::ModuleGraphLoad), 1);
        assert_eq!(moved_config.query_counters().module_graph_cache_hits(), 0);
    }

    #[test]
    fn retained_module_shells_fit_default_and_medium_memory_partitions() {
        use crate::memory_budget::{DEFAULT_LSP_MEMORY_BYTES, LspMemoryBudget};

        for total_bytes in [DEFAULT_LSP_MEMORY_BYTES, 512 * 1024 * 1024] {
            let envelope = LspMemoryBudget::balanced(total_bytes);
            let partition = envelope.module_loads_bytes();
            let mut host = resolver_host().with_module_load_budget(partition);
            let mut paths = Vec::new();
            for index in 0..32 {
                let path = PathBuf::from(format!("/resolver/a/module-{index}.ets"));
                host.open(Document::new(
                    crate::text::path_to_uri(&path),
                    1,
                    format!("export const value{index} = {index};"),
                ));
                paths.push(path);
            }

            let first = host.snapshot();
            for path in &paths {
                assert!(ModuleGraph::new(&first).load(path).is_some());
            }
            let cold = host.module_load_cache_stats();
            assert_eq!(cold.budget_bytes, partition);
            assert_eq!(cold.entries, paths.len());
            assert_eq!(cold.misses, paths.len() as u64);
            assert_eq!(cold.hits, 0);
            assert!(cold.resident_bytes <= partition);
            assert!(
                envelope
                    .partition_violations([("moduleLoadsBytes", cold.resident_bytes)])
                    .is_empty()
            );

            let second = host.snapshot();
            for path in &paths {
                assert!(ModuleGraph::new(&second).load(path).is_some());
            }
            let warm = host.module_load_cache_stats();
            assert_eq!(warm.misses, cold.misses);
            assert_eq!(warm.hits, paths.len() as u64);
            assert_eq!(warm.entries, paths.len());
            assert_eq!(warm.views, paths.len());
            assert_eq!(warm.resident_bytes, cold.resident_bytes);
            assert_eq!(warm.evictions, 0);
            assert_eq!(warm.rejected_admissions, 0);
            assert!(
                envelope
                    .partition_violations([("moduleLoadsBytes", warm.resident_bytes)])
                    .is_empty()
            );
        }
    }

    #[test]
    fn zero_module_cache_budget_keeps_answers_and_records_rejections() {
        let mut host = resolver_host().with_module_load_budget(0);
        let uri = "file:///resolver/a/main.ets";
        let path = Path::new("/resolver/a/main.ets");
        host.open(Document::new(uri, 1, "export const value = 1;"));

        let first = host.snapshot();
        let first_module = ModuleGraph::new(&first)
            .load(path)
            .expect("a cache miss still produces the exact answer");
        let second = host.snapshot();
        let second_module = ModuleGraph::new(&second)
            .load(path)
            .expect("the disabled cache changes work, not the answer");
        assert!(!Arc::ptr_eq(&first_module, &second_module));
        assert_eq!(second.query_executions(QueryKind::ModuleGraphLoad), 1);
        assert_eq!(second.query_hits(QueryKind::ModuleGraphLoad), 0);
        let stats = host.module_load_cache_stats();
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.resident_bytes, 0);
        assert_eq!(stats.rejected_admissions, 2);
    }

    #[test]
    fn lowering_module_budget_evicts_entries_visible_to_old_snapshots() {
        let mut host = resolver_host();
        let uri = "file:///resolver/a/main.ets";
        let path = Path::new("/resolver/a/main.ets");
        host.open(Document::new(uri, 1, "export const value = 1;"));
        let old = host.snapshot();
        assert!(ModuleGraph::new(&old).load(path).is_some());
        assert_eq!(old.module_load_cache_stats().entries, 1);

        host.set_module_load_budget(0);
        let stats = old.module_load_cache_stats();
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.resident_bytes, 0);
        assert_eq!(stats.evictions, 1);
    }

    #[test]
    fn full_module_loads_are_isolated_by_open_document_alias_view() {
        let mut host = resolver_host();
        let canonical_uri = "file:///resolver/a/main.ets";
        let alias_uri = "file:///resolver/a/%6Dain.ets";
        let path = Path::new("/resolver/a/main.ets");
        host.open(Document::new(
            canonical_uri,
            1,
            "export const spelling = 'canonical';",
        ));
        host.open(Document::new(
            alias_uri,
            1,
            "export const spelling = 'alias';",
        ));

        let base = host.snapshot();
        let canonical = base.clone().with_document_uri(Some(canonical_uri));
        let alias = base.clone().with_document_uri(Some(alias_uri));
        let canonical_module = ModuleGraph::new(&canonical)
            .load(path)
            .expect("the canonical view loads");
        let alias_module = ModuleGraph::new(&alias)
            .load(path)
            .expect("the alias view loads");

        assert_eq!(canonical_module.uri, canonical_uri);
        assert_eq!(
            canonical_module.document.text(),
            "export const spelling = 'canonical';"
        );
        assert_eq!(alias_module.uri, alias_uri);
        assert_eq!(
            alias_module.document.text(),
            "export const spelling = 'alias';"
        );
        assert!(
            !Arc::ptr_eq(&canonical_module, &alias_module),
            "one URI spelling must not reuse another view's loaded shell"
        );
        assert_eq!(
            base.query_executions(QueryKind::ModuleGraphLoad),
            2,
            "each alias computes its own module shell"
        );

        let alias_again = base.clone().with_document_uri(Some(alias_uri));
        let reused = ModuleGraph::new(&alias_again)
            .load(path)
            .expect("a later alias request reuses its shell");
        assert!(Arc::ptr_eq(&alias_module, &reused));
        assert_eq!(
            base.query_executions(QueryKind::ModuleGraphLoad),
            2,
            "a later alias request is a cross-request hit"
        );
    }

    #[test]
    fn full_module_loads_are_isolated_by_same_text_open_document_alias_view() {
        let mut host = resolver_host();
        let canonical_uri = "file:///resolver/a/main.ets";
        let alias_uri = "file:///resolver/a/%6Dain.ets";
        let path = Path::new("/resolver/a/main.ets");
        let text = "export const spelling = 'same';";
        let mut transaction = crate::base_db::InputTransaction::new();
        transaction.set_file(
            path,
            Arc::from(text),
            None,
            Some(crate::text::LanguageKind::ArkTs),
        );
        host.apply(transaction);
        host.open(Document::new(canonical_uri, 1, text));
        host.open(Document::new(alias_uri, 1, text));

        let base = host.snapshot();
        let canonical = base.clone().with_document_uri(Some(canonical_uri));
        let alias = base.clone().with_document_uri(Some(alias_uri));
        let canonical_module = ModuleGraph::new(&canonical)
            .load(path)
            .expect("the canonical open document loads");
        let alias_module = ModuleGraph::new(&alias)
            .load(path)
            .expect("the alias open document loads");

        assert_eq!(canonical_module.uri, canonical_uri);
        assert_eq!(alias_module.uri, alias_uri);
        assert!(canonical_module.open);
        assert!(alias_module.open);
        assert!(
            !Arc::ptr_eq(&canonical_module, &alias_module),
            "same text must not let one open-document URI reuse another view's module shell"
        );
        assert_eq!(
            base.query_executions(QueryKind::ModuleGraphLoad),
            2,
            "each same-text URI spelling computes its own module shell"
        );
        let alias_again = base.clone().with_document_uri(Some(alias_uri));
        let reused = ModuleGraph::new(&alias_again)
            .load(path)
            .expect("a later same-text alias request reuses its shell");
        assert!(Arc::ptr_eq(&alias_module, &reused));
        assert_eq!(base.query_executions(QueryKind::ModuleGraphLoad), 2);
    }

    #[test]
    fn cancelled_snapshot_does_not_reuse_cross_request_load() {
        let mut host = resolver_host();
        let uri = "file:///resolver/a/main.ets";
        let path = Path::new("/resolver/a/main.ets");
        host.open(Document::new(uri, 1, "export const value = 1;"));
        assert!(
            ModuleGraph::new(&host.snapshot()).load(path).is_some(),
            "seed the host-owned module cache"
        );

        let token = crate::cancel::CancelToken::new();
        token.cancel();
        let cancelled = host.snapshot().with_cancellation(token);
        assert!(
            ModuleGraph::new(&cancelled).load(path).is_none(),
            "cancellation must be observed before a cross-request cache hit"
        );
        assert_eq!(
            cancelled.query_executions(QueryKind::ModuleGraphLoad),
            0,
            "a cancelled lookup records no execution"
        );
        assert_eq!(
            cancelled.query_hits(QueryKind::ModuleGraphLoad),
            0,
            "a cancelled lookup records no hit"
        );
    }

    #[test]
    fn cross_request_hit_records_the_module_dependency() {
        let mut host = resolver_host();
        let cached = Path::new("/resolver/a/cached.ets");
        let sibling = Path::new("/resolver/a/sibling.ets");
        let mut publish = crate::base_db::InputTransaction::new();
        publish.set_file(
            cached,
            Arc::from("export const cached = 1;"),
            None,
            Some(crate::text::LanguageKind::ArkTs),
        );
        publish.set_file(
            sibling,
            Arc::from("export const sibling = 1;"),
            None,
            Some(crate::text::LanguageKind::ArkTs),
        );
        host.apply(publish);
        assert!(
            ModuleGraph::new(&host.snapshot()).load(cached).is_some(),
            "seed the host-owned module cache"
        );

        let request = host.snapshot();
        let graph = ModuleGraph::new(&request);
        assert!(graph.load(cached).is_some(), "consume the cached module");
        assert!(
            graph.load(sibling).is_some(),
            "another read makes the dependency set non-empty"
        );
        assert_eq!(
            request.recorded_dependency_paths(),
            vec![cached.to_path_buf(), sibling.to_path_buf()]
        );

        let mut edit = crate::base_db::InputTransaction::new();
        edit.set_file(
            cached,
            Arc::from("export const cached = 2;"),
            None,
            Some(crate::text::LanguageKind::ArkTs),
        );
        host.apply(edit);
        assert!(matches!(
            request.dependencies_are_fresh(),
            crate::analysis::dependencies::DependencyVerdict::Stale { .. }
        ));
    }

    #[test]
    fn module_load_cache_is_view_keyed_and_zero_budget_rejects_admission() {
        let cache = ModuleLoadCache::with_budget(0);
        let first_view = ModuleLoadViewKey::new(10, 20, [1; 32]);
        let second_view = ModuleLoadViewKey::new(10, 20, [2; 32]);
        cache.insert(first_view, PathBuf::from("/module/zero.ets"), None);
        assert!(
            cache
                .get(second_view, Path::new("/module/zero.ets"))
                .is_none(),
            "another open-document view never reads the first view's entries"
        );
        assert!(
            cache
                .get(first_view, Path::new("/module/zero.ets"))
                .is_none()
        );
        let stats = cache.stats();
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.resident_bytes, 0);
        assert_eq!(stats.rejected_admissions, 1);
        assert_eq!(stats.misses, 2);
    }

    #[test]
    fn module_load_cache_evicts_lru_to_stay_in_bytes_and_capacity() {
        let first_view = ModuleLoadViewKey::new(10, 20, [1; 32]);
        let first = PathBuf::from("/module/a.ets");
        let second = PathBuf::from("/module/b.ets");
        let third = PathBuf::from("/module/c.ets");
        let entry_bytes = module_load_accounted_bytes(&first, None);
        let cache = ModuleLoadCache::with_budget(entry_bytes * 2);
        cache.insert(first_view, first.clone(), None);
        cache.insert(first_view, second.clone(), None);
        assert!(
            cache.get(first_view, &first).is_some(),
            "touch the LRU tail"
        );
        cache.insert(first_view, third.clone(), None);

        assert!(cache.get(first_view, &second).is_none());
        assert!(cache.get(first_view, &first).is_some());
        assert!(cache.get(first_view, &third).is_some());
        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.resident_bytes, entry_bytes * 2);
        assert_eq!(stats.evictions, 1);

        let unbounded = ModuleLoadCache::with_budget(usize::MAX);
        for index in 0..MODULE_LOAD_CACHE_CAPACITY {
            unbounded.insert(
                first_view,
                PathBuf::from(format!("/module/{index}.ets")),
                None,
            );
        }
        unbounded.insert(first_view, PathBuf::from("/module/overflow.ets"), None);
        assert_eq!(unbounded.stats().entries, MODULE_LOAD_CACHE_CAPACITY);
        assert_eq!(unbounded.stats().evictions, 1);
        assert!(
            unbounded
                .get(first_view, Path::new("/module/0.ets"))
                .is_none(),
            "the oldest entry is evicted at the hard entry bound"
        );
    }

    #[test]
    fn module_load_cache_replacement_does_not_double_charge_or_grow() {
        let view = ModuleLoadViewKey::new(10, 20, [1; 32]);
        let path = PathBuf::from("/module/same.ets");
        let charge = module_load_accounted_bytes(&path, None);
        let cache = ModuleLoadCache::with_budget(charge);
        cache.insert(view, path.clone(), None);
        cache.insert(view, path.clone(), None);
        let stats = cache.stats();
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.views, 1);
        assert_eq!(stats.resident_bytes, charge);
    }
}
