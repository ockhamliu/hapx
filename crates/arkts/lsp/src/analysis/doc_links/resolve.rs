//! The **doc-link resolver**: what a parsed inline-link target names, over one
//! snapshot's frozen inputs.
//!
//! # The resolution rules
//!
//! A [`DocLinkTarget::Url`] is a URL and a [`DocLinkTarget::Scheme`] is refused;
//! neither names a declaration, and the model says so instead of looking a name
//! up anyway.
//!
//! A [`DocLinkTarget::Local`] name is resolved **where the comment lives** — the
//! comment's own file — through the SDK surface's one visibility rule
//! ([`SdkSurface::resolve_name_in`]: a declaration of that module, one of its
//! import bindings, then the ambient surface), so a local name answers what
//! hover and completion already say about it.
//!
//! A [`DocLinkTarget::ModuleSymbol`] target is resolved **in the module it
//! names**, and never falls back to a same-named local declaration: that is the
//! whole point of the `module:symbol` spelling. The module specifier goes
//! through the ordinary import ladder ([`ModuleGraph::resolve_specifier_from`]),
//! and the symbol is resolved as a name that module carries:
//!
//! 1. a name the module **publishes** ([`ModuleGraph::resolve_export`]) — its
//!    own exported declaration, or one a re-export chain forwards, which is the
//!    route a project barrel (`export { util } from './Utils'`) needs;
//! 2. the name visible in the module's own file (a declaration of its own, or an
//!    import binding) — an **ambient** answer is refused here, because an
//!    ambient global is not a name the named module declares, and accepting it
//!    would resolve a private or nonexistent member to an unrelated global;
//! 3. the module's **default export**, which is how a HarmonyOS `@ohos.*`
//!    declaration publishes its namespace (`declare namespace uri { … }
//!    export default uri;`): the symbol may name that declaration itself, or —
//!    when it is written unqualified — one of its members.
//!
//! Routes 2 and 3 are deliberately "a name the module's own file carries", not
//! "a name the module's export table lists": the HarmonyOS shape above publishes
//! its namespace *only* through `export default`, so an export-table-only rule
//! would resolve nothing. They are not a licence to guess either — the name
//! must be declared in (or imported by) the named module, and nothing else in
//! the project is consulted. Two routes that land on the same declaration are
//! one answer, and two that land on different ones are
//! [`UnresolvedReason::Ambiguous`] rather than a choice.
//!
//! # Degradation, never fabrication
//!
//! Every answer is one of: a resolved declaration, a URL, a refused scheme, or
//! an explicit [`UnresolvedReason`]. `NoModule` (the specifier resolved nowhere,
//! a missing SDK included), `NoSymbol` (the module resolved, the symbol did
//! not — including the cyclic re-export a resolution chain refuses) and
//! `Ambiguous` (the routes above name more than one distinct declaration) are
//! all answers a consumer must respect; none of them is a target.
//!
//! # Cost
//!
//! Every read goes through the module graph, which answers from the open
//! documents and the published frozen inputs only, so a doc-link query performs
//! no provider IO ([`crate::analysis::snapshot::AnalysisSnapshot::provider_reads`]
//! does not move).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::item_tree::ImportedName;
use crate::analysis::module_graph::{LoadedModule, ModuleGraph, ResolvedDeclaration};
use crate::analysis::sdk_surface::{SdkSurface, SurfaceDecl};
use crate::syntax::ast::{Item, ItemKind};
use crate::text::{TextPosition, TextRange};

use super::parse::{DocLink, DocLinkTarget};
use super::types::{DocTypeIdentifier, DocTypeTag};

/// A resolved declaration a link target names: the module that owns it, its own
/// name token, and its full span — everything definition, hover and semantic
/// tokens need, from the one resolution.
#[derive(Clone, Debug)]
pub struct DocLinkDecl {
    /// The module declaring it (an SDK declaration file for an SDK symbol).
    pub module: Arc<LoadedModule>,
    /// The declared name; `None` for a whole-module target.
    pub name: Option<String>,
    pub kind: ItemKind,
    /// The declaration's own name token (empty for a whole-module target).
    pub name_range: TextRange,
    /// The declaration's full span.
    pub range: TextRange,
    /// Whether this stands for a whole module (`import * as ns`, `export * as
    /// ns`) rather than a named declaration.
    pub module_surface: bool,
}

/// Why a symbol-shaped target named no declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnresolvedReason {
    /// The module specifier resolved to no file in this snapshot — including a
    /// missing SDK.
    NoModule,
    /// The module resolved; the symbol names nothing it publishes. A cyclic
    /// re-export chain ends here too, because the chain refuses to terminate on
    /// a guess.
    NoSymbol,
    /// The target names more than one distinct declaration, so naming one would
    /// be picking rather than resolving.
    Ambiguous,
    /// The comment's own file is not a loaded module of this snapshot, so no
    /// target could be resolved from it at all.
    NoOrigin,
}

/// What one link target resolved to.
#[derive(Clone, Debug)]
pub enum DocLinkOutcome {
    /// A declaration the snapshot holds.
    Resolved(DocLinkDecl),
    /// An `http`/`https` URL: a link, but not a symbol target.
    Url(String),
    /// A scheme the model refuses to read as a symbol target — a renderer must
    /// not turn it into a link either.
    Unsupported(String),
    /// A symbol-shaped target that did not resolve, with the reason.
    Unresolved(UnresolvedReason),
}

impl DocLinkOutcome {
    /// The resolved declaration, when there is one.
    pub fn declaration(&self) -> Option<&DocLinkDecl> {
        match self {
            DocLinkOutcome::Resolved(decl) => Some(decl),
            _ => None,
        }
    }

    /// Whether this outcome is a fabricated target: it never is, by
    /// construction — the method exists so a consumer's "do not navigate on
    /// this" assertion reads as the contract rather than as a negation.
    pub const fn names_a_declaration(&self) -> bool {
        matches!(self, DocLinkOutcome::Resolved(_))
    }
}

/// One link and what it resolved to, kept together: a consumer that has the
/// tag's span also has the answer for it, and a resolution is done once per
/// snapshot rather than once per consumer.
#[derive(Clone, Debug)]
pub struct DocLinkEntry {
    pub link: DocLink,
    pub outcome: DocLinkOutcome,
    pub(crate) effective_comment: bool,
}

/// The declaration kind a JSDoc type identifier resolved to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocTypeDeclKind {
    Surface(ItemKind),
    TypeParameter,
}

/// One declaration a JSDoc type identifier resolved to.
#[derive(Clone, Debug)]
pub struct DocTypeDecl {
    pub module: Arc<LoadedModule>,
    pub name: String,
    pub name_range: TextRange,
    pub range: TextRange,
    pub kind: DocTypeDeclKind,
}

/// What one identifier segment of a JSDoc type expression resolved to.
#[derive(Clone, Debug)]
pub enum DocTypeOutcome {
    /// Every declaration site the shared group resolver returned. A merged
    /// ambient declaration legitimately has more than one.
    Resolved(Arc<[DocTypeDecl]>),
    Unresolved(UnresolvedReason),
}

/// One exact type-identifier range and its shared-resolution outcome.
#[derive(Clone, Debug)]
pub struct DocTypeEntry {
    pub tag: DocTypeTag,
    pub identifier: DocTypeIdentifier,
    pub outcome: DocTypeOutcome,
    pub(crate) effective_comment: bool,
}

/// Which part of a tag a byte offset falls in — the lookup definition and hover
/// share so both treat the module part, the symbol part, the label and the rest
/// of the tag the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocLinkPart {
    /// Inside the tag but in no part with its own meaning (the braces, the `@`,
    /// the tag name, the separator).
    Tag,
    /// Inside the module part of a `module:symbol` target.
    Module,
    /// Inside the span a symbol is anchored on.
    Symbol,
    /// Inside the optional display text.
    Label,
}

/// One file's documentation links: every well-formed inline tag in its `/** … */`
/// comments, with its resolution, in source order.
///
/// Built once per file per snapshot ([`DocLinkMemo`]) and shared by every
/// consumer of that snapshot, so semantic tokens, definition and hover read one
/// parse and one resolution rather than three.
#[derive(Debug)]
pub struct DocLinkIndex {
    path: PathBuf,
    uri: String,
    entries: Vec<DocLinkEntry>,
    type_entries: Vec<DocTypeEntry>,
    type_references: usize,
    complete: bool,
}

impl DocLinkIndex {
    /// The path this index was built for.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// [`path`](Self::path) as a URI.
    pub fn uri(&self) -> &str {
        &self.uri
    }

    /// Every link of the file, with its resolution, in source order.
    pub fn entries(&self) -> &[DocLinkEntry] {
        &self.entries
    }

    /// Every resolved type-expression identifier segment in source order.
    pub fn type_entries(&self) -> &[DocTypeEntry] {
        &self.type_entries
    }

    /// Complete type expressions parsed for this file.
    pub fn type_references(&self) -> usize {
        self.type_references
    }

    /// Whether the whole file was scanned: `false` when the file carried more
    /// tags than [`parse::MAX_DOC_LINKS_PER_FILE`](super::MAX_DOC_LINKS_PER_FILE),
    /// in which case the list is a deterministic prefix.
    pub fn complete(&self) -> bool {
        self.complete
    }

    /// The entry whose tag contains `offset`, and which part of it `offset`
    /// falls in.
    pub fn part_at(&self, offset: TextPosition) -> Option<(&DocLinkEntry, DocLinkPart)> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.link.range.contains(offset))?;
        let part = if entry
            .link
            .symbol_range
            .is_some_and(|range| range.contains(offset))
        {
            DocLinkPart::Symbol
        } else if entry
            .link
            .module_range
            .is_some_and(|range| range.contains(offset))
        {
            DocLinkPart::Module
        } else if entry
            .link
            .label_range
            .is_some_and(|range| range.contains(offset))
        {
            DocLinkPart::Label
        } else {
            DocLinkPart::Tag
        };
        Some((entry, part))
    }
}

/// The snapshot-owned memo of per-file doc-link indexes.
///
/// Keyed by the **parse** each index was computed from, held by identity, so a
/// re-parse (an edited comment, a reloaded SDK file, a closed overlay, a new
/// revision) is a different key and a stale range or declaration identity can
/// never answer for the new text. The memo is dropped with the snapshot that
/// owns it, which bounds what its keys pin; a **new** snapshot — the one an
/// edit, an overlay close or an SDK reload produces — starts empty, so
/// invalidation needs no event of its own.
#[derive(Debug)]
pub(crate) struct DocLinkMemo {
    entries: std::sync::Mutex<DocLinkCache>,
    named: std::sync::Mutex<NamedDocCache>,
    max_bytes: usize,
    max_entries: usize,
    named_max_bytes: usize,
    named_max_entries: usize,
}

const DEFAULT_DOC_LINK_CACHE_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_DOC_LINK_CACHE_ENTRIES: usize = 4096;

/// Bounded, generation-keyed JSDoc parse and resolution counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DocLinkStats {
    pub query_files: usize,
    pub query_type_references: usize,
    pub query_type_identifiers: usize,
    pub resolved_type_identifiers: usize,
    pub unresolved_type_identifiers: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
    pub cache_evictions: usize,
    pub resident_bytes: usize,
    pub resident_entries: usize,
    /// Named-projection lookups served from the memo.
    pub named_hits: usize,
    /// Named projections built because the memo held none.
    pub named_misses: usize,
    /// Named projections refused admission by the byte bound.
    pub named_rejections: usize,
    /// Named projections evicted by the entry or byte bound.
    pub named_evictions: usize,
}

/// Bound on the named projections: they hold only the admitted entries, so a
/// few thousand small values cover a session without displacing full indexes.
const NAMED_DOC_CACHE_BYTES: usize = 4 * 1024 * 1024;
const NAMED_DOC_CACHE_ENTRIES: usize = 16_384;

/// The identity of one named projection: the file and parse it projects, the
/// queried name, and the declaration identity its alias filter was keyed by.
///
/// The target belongs in the key because [`alias_locals`] admits an import
/// alias only when its binding resolves to that exact declaration. Without it,
/// two same-named declarations would share the first one's alias set and the
/// second query would silently miss every alias spelled for it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct NamedDocKey {
    file: DocLinkKey,
    name: Box<str>,
    /// Canonical target path and declaration name range; `None` when the
    /// caller names no declaration and only spelling-shaped tags are admitted.
    target: Option<(PathBuf, TextRange)>,
}

impl NamedDocKey {
    fn new(
        path: &Path,
        parse: &Arc<crate::syntax::ParseOutput>,
        name: &str,
        target: Option<(&Path, TextRange)>,
    ) -> NamedDocKey {
        NamedDocKey {
            file: DocLinkKey::new(path, parse),
            name: Box::from(name),
            target: target
                .map(|(target_path, range)| (crate::base_db::path_key(target_path), range)),
        }
    }
}

#[derive(Debug, Default)]
struct NamedDocCache {
    entries: HashMap<NamedDocKey, Arc<NamedDocOccurrences>>,
    order: VecDeque<NamedDocKey>,
    bytes: usize,
    hits: usize,
    misses: usize,
    rejected: usize,
    evictions: usize,
    query_files: usize,
    query_references: usize,
    query_identifiers: usize,
    resolved: usize,
    unresolved: usize,
}

#[derive(Debug, Default)]
struct DocLinkCache {
    entries: std::collections::HashMap<DocLinkKey, Arc<DocLinkIndex>>,
    order: VecDeque<DocLinkKey>,
    resident_bytes: usize,
    stats: DocLinkStats,
}

impl DocLinkMemo {
    /// An empty memo.
    pub(crate) fn new() -> DocLinkMemo {
        DocLinkMemo {
            entries: std::sync::Mutex::new(DocLinkCache::default()),
            named: std::sync::Mutex::new(NamedDocCache::default()),
            max_bytes: DEFAULT_DOC_LINK_CACHE_BYTES,
            max_entries: DEFAULT_DOC_LINK_CACHE_ENTRIES,
            named_max_bytes: NAMED_DOC_CACHE_BYTES,
            named_max_entries: NAMED_DOC_CACHE_ENTRIES,
        }
    }

    #[cfg(test)]
    fn with_limits(max_bytes: usize, max_entries: usize) -> DocLinkMemo {
        DocLinkMemo {
            entries: std::sync::Mutex::new(DocLinkCache::default()),
            named: std::sync::Mutex::new(NamedDocCache::default()),
            max_bytes,
            max_entries,
            named_max_bytes: max_bytes,
            named_max_entries: max_entries,
        }
    }

    /// The index already computed for `(path, parse)`, when this memo holds one.
    ///
    /// The lookup takes the parse rather than a key so a caller cannot build a
    /// key for a *different* parse than the one it holds: the key is derived
    /// from the value in one place ([`DocLinkKey::new`]).
    pub(crate) fn get(
        &self,
        path: &Path,
        parse: &Arc<crate::syntax::ParseOutput>,
    ) -> Option<Arc<DocLinkIndex>> {
        let mut cache = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = DocLinkKey::new(path, parse);
        if let Some(index) = cache.entries.get(&key).cloned() {
            cache.stats.cache_hits += 1;
            return Some(index);
        }
        cache.stats.cache_misses += 1;
        None
    }

    /// Remember `index` as the index of `(path, parse)`.
    pub(crate) fn insert(
        &self,
        path: &Path,
        parse: &Arc<crate::syntax::ParseOutput>,
        index: Arc<DocLinkIndex>,
    ) {
        let mut cache = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = DocLinkKey::new(path, parse);
        if let Some(old) = cache.entries.remove(&key) {
            cache.resident_bytes = cache
                .resident_bytes
                .saturating_sub(doc_link_index_bytes(&old));
            cache.order.retain(|candidate| candidate != &key);
            cache.stats.cache_evictions += 1;
        }
        let bytes = doc_link_index_bytes(&index);
        cache.stats.query_files += 1;
        cache.stats.query_type_references += index.type_references;
        cache.stats.query_type_identifiers += index.type_entries.len();
        for entry in &index.type_entries {
            match &entry.outcome {
                DocTypeOutcome::Resolved(_) => cache.stats.resolved_type_identifiers += 1,
                DocTypeOutcome::Unresolved(_) => cache.stats.unresolved_type_identifiers += 1,
            }
        }
        if bytes > self.max_bytes || self.max_entries == 0 {
            cache.stats.cache_evictions += 1;
            return;
        }
        cache.entries.insert(key.clone(), index);
        cache.order.push_back(key);
        cache.resident_bytes = cache.resident_bytes.saturating_add(bytes);
        while cache.entries.len() > self.max_entries || cache.resident_bytes > self.max_bytes {
            let Some(oldest) = cache.order.pop_front() else {
                break;
            };
            if let Some(index) = cache.entries.remove(&oldest) {
                cache.resident_bytes = cache
                    .resident_bytes
                    .saturating_sub(doc_link_index_bytes(&index));
                cache.stats.cache_evictions += 1;
            }
        }
    }

    /// The named projection already computed for `(path, parse, name, target)`.
    pub(crate) fn get_named(
        &self,
        path: &Path,
        parse: &Arc<crate::syntax::ParseOutput>,
        name: &str,
        target: Option<(&Path, TextRange)>,
    ) -> Option<Arc<NamedDocOccurrences>> {
        let mut cache = self
            .named
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = NamedDocKey::new(path, parse, name, target);
        if let Some(value) = cache.entries.get(&key).cloned() {
            cache.hits = cache.hits.saturating_add(1);
            return Some(value);
        }
        cache.misses = cache.misses.saturating_add(1);
        None
    }

    /// Remember `value` as the named projection of
    /// `(path, parse, name, target)`.
    pub(crate) fn insert_named(
        &self,
        path: &Path,
        parse: &Arc<crate::syntax::ParseOutput>,
        name: &str,
        target: Option<(&Path, TextRange)>,
        value: Arc<NamedDocOccurrences>,
    ) {
        let mut cache = self
            .named
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = NamedDocKey::new(path, parse, name, target);
        let bytes = named_entry_bytes(&key, &value);
        if bytes > self.named_max_bytes || self.named_max_entries == 0 {
            cache.rejected = cache.rejected.saturating_add(1);
            return;
        }
        if let Some(old) = cache.entries.remove(&key) {
            cache.bytes = cache.bytes.saturating_sub(named_entry_bytes(&key, &old));
            cache.order.retain(|candidate| candidate != &key);
            cache.evictions = cache.evictions.saturating_add(1);
        }
        cache.bytes = cache.bytes.saturating_add(bytes);
        cache.query_files = cache.query_files.saturating_add(1);
        cache.query_references = cache.query_references.saturating_add(value.type_references);
        cache.query_identifiers = cache.query_identifiers.saturating_add(value.types.len());
        for entry in &value.types {
            match &entry.outcome {
                DocTypeOutcome::Resolved(_) => cache.resolved = cache.resolved.saturating_add(1),
                DocTypeOutcome::Unresolved(_) => {
                    cache.unresolved = cache.unresolved.saturating_add(1);
                }
            }
        }
        cache.entries.insert(key.clone(), value);
        cache.order.push_back(key);
        while cache.entries.len() > self.named_max_entries || cache.bytes > self.named_max_bytes {
            let Some(oldest) = cache.order.pop_front() else {
                break;
            };
            if let Some(old) = cache.entries.remove(&oldest) {
                cache.bytes = cache.bytes.saturating_sub(named_entry_bytes(&oldest, &old));
                cache.evictions = cache.evictions.saturating_add(1);
            }
        }
    }

    pub(crate) fn stats(&self) -> DocLinkStats {
        let named = self
            .named
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cache = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        DocLinkStats {
            query_files: cache.stats.query_files.saturating_add(named.query_files),
            query_type_references: cache
                .stats
                .query_type_references
                .saturating_add(named.query_references),
            query_type_identifiers: cache
                .stats
                .query_type_identifiers
                .saturating_add(named.query_identifiers),
            resolved_type_identifiers: cache
                .stats
                .resolved_type_identifiers
                .saturating_add(named.resolved),
            unresolved_type_identifiers: cache
                .stats
                .unresolved_type_identifiers
                .saturating_add(named.unresolved),
            cache_hits: cache.stats.cache_hits,
            cache_misses: cache.stats.cache_misses,
            cache_evictions: cache.stats.cache_evictions,
            resident_bytes: cache.resident_bytes.saturating_add(named.bytes),
            resident_entries: cache.entries.len().saturating_add(named.entries.len()),
            named_hits: named.hits,
            named_misses: named.misses,
            named_rejections: named.rejected,
            named_evictions: named.evictions,
        }
    }
}

fn doc_link_index_bytes(index: &DocLinkIndex) -> usize {
    let mut bytes = std::mem::size_of::<DocLinkIndex>()
        .saturating_add(index.path.as_os_str().len())
        .saturating_add(index.uri.len())
        .saturating_add(
            index
                .entries
                .len()
                .saturating_mul(std::mem::size_of::<DocLinkEntry>()),
        )
        .saturating_add(
            index
                .type_entries
                .len()
                .saturating_mul(std::mem::size_of::<DocTypeEntry>()),
        );
    for entry in &index.entries {
        bytes = bytes
            .saturating_add(entry.link.label.as_ref().map_or(0, String::len))
            .saturating_add(match &entry.link.target {
                DocLinkTarget::Local { name } => name.len(),
                DocLinkTarget::ModuleSymbol { module, symbol } => {
                    module.len().saturating_add(symbol.len())
                }
                DocLinkTarget::Url { url } => url.len(),
                DocLinkTarget::Scheme { scheme } => scheme.len(),
            });
    }
    for entry in &index.type_entries {
        bytes = bytes.saturating_add(entry.identifier.path.len());
        if let DocTypeOutcome::Resolved(declarations) = &entry.outcome {
            for declaration in declarations.iter() {
                bytes = bytes
                    .saturating_add(std::mem::size_of::<DocTypeDecl>())
                    .saturating_add(declaration.name.len())
                    .saturating_add(declaration.module.path.as_os_str().len());
            }
        }
    }
    bytes
}

/// The identity of one file's doc-link index: its path, and the parse it was
/// computed from **by pointer identity** (see
/// [`crate::analysis::semantic_cache::SemanticCache`] for why the `Arc` is held
/// rather than its address: a freed parse's address could be handed to a new
/// allocation, and the key would then answer for the wrong value).
#[derive(Clone)]
struct DocLinkKey {
    path: PathBuf,
    parse: Arc<crate::syntax::ParseOutput>,
}

impl DocLinkKey {
    fn new(path: &Path, parse: &Arc<crate::syntax::ParseOutput>) -> DocLinkKey {
        DocLinkKey {
            path: path.to_path_buf(),
            parse: parse.clone(),
        }
    }
}

impl PartialEq for DocLinkKey {
    fn eq(&self, other: &DocLinkKey) -> bool {
        self.path == other.path && Arc::ptr_eq(&self.parse, &other.parse)
    }
}

impl Eq for DocLinkKey {}

impl std::fmt::Debug for DocLinkKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DocLinkKey")
            .field("path", &self.path)
            .field("parse", &Arc::as_ptr(&self.parse))
            .finish()
    }
}

impl std::hash::Hash for DocLinkKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.path.hash(state);
        std::ptr::hash(Arc::as_ptr(&self.parse), state);
    }
}

/// Build one file's index over `snapshot`'s frozen inputs.
///
/// `parsed` is the snapshot's own parse entry's value for `path`
/// ([`AnalysisSnapshot::parse_id`]), which supplies both the text the spans
/// index into and the lossless CST the comments are read off, so the query
/// never re-reads or re-parses the file. The file's documentation comments are
/// enumerated by [`super::doc_comments`], which is the one rule for which block
/// comments are documentation.
///
/// [`AnalysisSnapshot::parse_id`]: crate::analysis::snapshot::AnalysisSnapshot::parse_id
pub(crate) fn build(
    snapshot: &crate::analysis::snapshot::AnalysisSnapshot,
    path: &Path,
    parsed: &crate::analysis::query::ParsedFile,
) -> Arc<DocLinkIndex> {
    let (entries, type_entries, type_references, complete) =
        build_entries(snapshot, path, parsed, None);
    Arc::new(DocLinkIndex {
        path: path.to_path_buf(),
        uri: crate::text::path_to_uri(path),
        entries,
        type_entries,
        type_references,
        complete,
    })
}

/// Resolve only links in the rendered declaration's own documentation. Earlier
/// tags still count toward the file's deterministic prefix.
pub(super) fn build_in_range(
    snapshot: &crate::analysis::snapshot::AnalysisSnapshot,
    path: &Path,
    parsed: &crate::analysis::query::ParsedFile,
    range: TextRange,
) -> Vec<DocLinkEntry> {
    build_entries(snapshot, path, parsed, Some(range)).0
}

fn build_entries(
    snapshot: &crate::analysis::snapshot::AnalysisSnapshot,
    path: &Path,
    parsed: &crate::analysis::query::ParsedFile,
    range: Option<TextRange>,
) -> (Vec<DocLinkEntry>, Vec<DocTypeEntry>, usize, bool) {
    let graph = ModuleGraph::new(snapshot);
    let surface = SdkSurface::new(snapshot, &graph);
    let source = graph.load(path);
    let mut entries = Vec::new();
    let mut type_entries = Vec::new();
    let mut type_references = 0usize;
    let mut links_seen = 0;
    let mut type_identifiers_seen = 0usize;
    let mut type_outcomes = HashMap::new();
    let mut complete = true;
    let end = range.map_or(parsed.output.green.text_len(), |range| range.end());
    let comments: Vec<_> = super::doc_comments(&parsed.output, &parsed.text, end).collect();
    let declaration_starts = declaration_starts(&parsed.output.module);
    for comment in comments {
        let next_declaration = declaration_starts
            .iter()
            .copied()
            .filter(|start| *start > comment.end())
            .min();
        let effective_comment = next_declaration.is_some_and(|start| {
            parsed.text[usize::from(comment.end())..usize::from(start)]
                .trim()
                .is_empty()
        });
        let enclosing = source.as_ref().and_then(|module| {
            enclosing_declaration(&surface, module, &parsed.output.module, comment.start())
        });
        for link in super::parse::parse_links(&parsed.text, comment) {
            if links_seen >= super::MAX_DOC_LINKS_PER_FILE {
                return (entries, type_entries, type_references, false);
            }
            links_seen += 1;
            if range.is_some_and(|range| !range.contains_range(link.range)) {
                continue;
            }
            let outcome = match &source {
                Some(module) => resolve_link(&graph, &surface, module, &link, enclosing.as_ref()),
                None => outcome_without_origin(&link),
            };
            entries.push(DocLinkEntry {
                link,
                outcome,
                effective_comment,
            });
        }
        if range.is_none() {
            let parsed_types = super::parse_type_references(&parsed.text, comment);
            complete &= parsed_types.complete;
            for reference in parsed_types.references {
                type_references += 1;
                for identifier in reference.identifiers {
                    if type_identifiers_seen >= super::MAX_JSDOC_TYPE_IDENTIFIERS_PER_COMMENT {
                        complete = false;
                        break;
                    }
                    type_identifiers_seen += 1;
                    let outcome = match &source {
                        Some(source) => resolve_type_identifier(
                            &graph,
                            &surface,
                            TypeResolutionInput {
                                snapshot,
                                source,
                                module: &parsed.output.module,
                                text: &parsed.text,
                                comment,
                            },
                            &identifier,
                            &mut type_outcomes,
                        ),
                        None => DocTypeOutcome::Unresolved(UnresolvedReason::NoOrigin),
                    };
                    type_entries.push(DocTypeEntry {
                        tag: reference.tag,
                        identifier,
                        outcome,
                        effective_comment,
                    });
                }
                if !complete
                    && type_identifiers_seen >= super::MAX_JSDOC_TYPE_IDENTIFIERS_PER_COMMENT
                {
                    break;
                }
            }
        }
    }
    (entries, type_entries, type_references, complete)
}

/// One file's documentation occurrences that can name **one** queried
/// declaration.
///
/// The full index ([`build`]) resolves every tag of a file, which is what hover
/// and definition ask for. A references query names one declaration, so for it
/// resolving every unrelated tag in every candidate file is the request's
/// dominant cost. This projection admits a tag only when its
/// spelling can name the target — the target's own name, a segment-final
/// spelling of it (`NS.Name`), or a local import alias whose resolved
/// declaration is the target — and resolves exactly those through the same
/// [`resolve_link`] and [`resolve_type_identifier`] the full index uses. The
/// identity comparison stays with the consumer, so the answer is still one
/// declaration identity, not a spelling.
#[derive(Debug)]
pub(crate) struct NamedDocOccurrences {
    pub links: Vec<DocLinkEntry>,
    pub types: Vec<DocTypeEntry>,
    /// Complete type expressions parsed from this file's projecting tags.
    pub type_references: usize,
}

impl NamedDocOccurrences {
    /// The documented spelling of one tag, or `None` when the tag names no
    /// symbol (a URL or a refused scheme).
    fn spelling(target: &DocLinkTarget) -> Option<&str> {
        match target {
            DocLinkTarget::Local { name } => Some(name.as_str()),
            DocLinkTarget::ModuleSymbol { symbol, .. } => Some(symbol.as_str()),
            DocLinkTarget::Url { .. } | DocLinkTarget::Scheme { .. } => None,
        }
    }
}

/// The spellings one query admits in one file: the queried name, every spelling
/// that ends in it, and the local aliases that resolve to the same declaration.
struct NameFilter<'a> {
    name: &'a str,
    aliases: Vec<String>,
}

impl NameFilter<'_> {
    fn admits(&self, spelled: &str) -> bool {
        if spelled == self.name || spelled.rsplit('.').next() == Some(self.name) {
            return true;
        }
        // A method-like target is `Owner#member(signature)`: the filter asks
        // about the member, and the signature is not part of its spelling.
        let member = spelled
            .rsplit(['#', '~'])
            .next()
            .unwrap_or(spelled)
            .split('(')
            .next()
            .unwrap_or(spelled);
        if member == self.name {
            return true;
        }
        let head = spelled.split('.').next().unwrap_or(spelled);
        self.aliases.iter().any(|alias| alias == head)
    }
}

/// Build one file's named projection over `snapshot`'s frozen inputs.
///
/// `target` is the declaration identity the query is looking for when the
/// caller has one; it is what proves a differently spelled alias names the same
/// declaration through a re-export chain. Without it, only name-shaped
/// spellings are admitted.
pub(crate) fn named_occurrences(
    snapshot: &crate::analysis::snapshot::AnalysisSnapshot,
    path: &Path,
    parsed: &crate::analysis::query::ParsedFile,
    name: &str,
    target: Option<(&Path, TextRange)>,
) -> NamedDocOccurrences {
    let graph = ModuleGraph::new(snapshot);
    let surface = SdkSurface::new(snapshot, &graph);
    let source = graph.load(path);
    let comments: Vec<_> =
        super::doc_comments(&parsed.output, &parsed.text, parsed.output.green.text_len()).collect();
    // Pass 1 reads the file's spellings without resolving any of them: the
    // filter needs the set before it can decide what pass 2 resolves.
    let mut spellings: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut parsed_comments = Vec::with_capacity(comments.len());
    for comment in comments {
        let links = super::parse::parse_links(&parsed.text, comment);
        let types = super::parse_type_references(&parsed.text, comment);
        for link in &links {
            if let Some(spelled) = NamedDocOccurrences::spelling(&link.target) {
                spellings.insert(spelled.to_owned());
            }
        }
        for reference in &types.references {
            if !reference.tag.projects_references() {
                continue;
            }
            for identifier in &reference.identifiers {
                spellings.insert(identifier.path.clone());
            }
        }
        parsed_comments.push((comment, links, types));
    }
    let filter = NameFilter {
        name,
        aliases: alias_locals(&surface, source.as_ref(), &spellings, name, target),
    };
    let declaration_starts = declaration_starts(&parsed.output.module);
    let mut type_outcomes = HashMap::new();
    let mut links = Vec::new();
    let mut types = Vec::new();
    let mut type_references = 0usize;
    for (comment, comment_links, comment_types) in parsed_comments {
        type_references = type_references.saturating_add(comment_types.references.len());
        let next_declaration = declaration_starts
            .iter()
            .copied()
            .filter(|start| *start > comment.end())
            .min();
        let effective_comment = next_declaration.is_some_and(|start| {
            parsed.text[usize::from(comment.end())..usize::from(start)]
                .trim()
                .is_empty()
        });
        let enclosing = source.as_ref().and_then(|module| {
            enclosing_declaration(&surface, module, &parsed.output.module, comment.start())
        });
        for link in comment_links {
            let Some(spelled) = NamedDocOccurrences::spelling(&link.target) else {
                continue;
            };
            if !filter.admits(spelled) {
                continue;
            }
            let outcome = match &source {
                Some(module) => resolve_link(&graph, &surface, module, &link, enclosing.as_ref()),
                None => outcome_without_origin(&link),
            };
            links.push(DocLinkEntry {
                link,
                outcome,
                effective_comment,
            });
        }
        for reference in comment_types.references {
            if !reference.tag.projects_references() {
                continue;
            }
            for identifier in reference.identifiers {
                if !filter.admits(&identifier.path) {
                    continue;
                }
                let outcome = match &source {
                    Some(source) => resolve_type_identifier(
                        &graph,
                        &surface,
                        TypeResolutionInput {
                            snapshot,
                            source,
                            module: &parsed.output.module,
                            text: &parsed.text,
                            comment,
                        },
                        &identifier,
                        &mut type_outcomes,
                    ),
                    None => DocTypeOutcome::Unresolved(UnresolvedReason::NoOrigin),
                };
                types.push(DocTypeEntry {
                    tag: reference.tag,
                    identifier,
                    outcome,
                    effective_comment,
                });
            }
        }
    }
    NamedDocOccurrences {
        links,
        types,
        type_references,
    }
}

/// The local import aliases of `source` that also name the queried declaration.
///
/// Only a binding the file's documentation actually spells is resolved, so the
/// common case pays one set lookup per import and no resolution at all.
fn alias_locals(
    surface: &SdkSurface<'_, '_>,
    source: Option<&Arc<LoadedModule>>,
    spellings: &std::collections::BTreeSet<String>,
    name: &str,
    target: Option<(&Path, TextRange)>,
) -> Vec<String> {
    let Some(source) = source else {
        return Vec::new();
    };
    let mut aliases = Vec::new();
    for binding in &source.tree.imports {
        if binding.binding == name || !spellings.contains(&binding.binding) {
            continue;
        }
        if let ImportedName::Named { name: imported, .. } = &binding.imported
            && imported == name
        {
            aliases.push(binding.binding.clone());
            continue;
        }
        let Some((target_path, target_range)) = target else {
            continue;
        };
        let Some(declaration) = surface.resolve_name_in(source, &binding.binding) else {
            continue;
        };
        let declaration = decl_of(&declaration);
        if crate::base_db::path_key(&declaration.module.path)
            == crate::base_db::path_key(target_path)
            && declaration.name_range == target_range
        {
            aliases.push(binding.binding.clone());
        }
    }
    aliases
}

/// Resident bytes of one named entry: its key (the queried name and the target
/// path) plus its projection. An estimate, never smaller than the key and the
/// fixed-size projection records.
fn named_entry_bytes(key: &NamedDocKey, value: &NamedDocOccurrences) -> usize {
    std::mem::size_of::<NamedDocKey>()
        .saturating_add(key.name.len())
        .saturating_add(
            key.target
                .as_ref()
                .map_or(0, |(path, _)| path.as_os_str().len()),
        )
        .saturating_add(named_occurrences_bytes(value))
}

fn named_occurrences_bytes(value: &NamedDocOccurrences) -> usize {
    let mut bytes = std::mem::size_of::<NamedDocOccurrences>()
        .saturating_add(
            value
                .links
                .len()
                .saturating_mul(std::mem::size_of::<DocLinkEntry>()),
        )
        .saturating_add(
            value
                .types
                .len()
                .saturating_mul(std::mem::size_of::<DocTypeEntry>()),
        );
    for entry in &value.links {
        bytes = bytes.saturating_add(
            NamedDocOccurrences::spelling(&entry.link.target).map_or(0, |spelled| spelled.len()),
        );
        if let DocLinkOutcome::Resolved(declaration) = &entry.outcome {
            bytes = bytes
                .saturating_add(declaration.name.as_ref().map_or(0, String::len))
                .saturating_add(declaration.module.path.as_os_str().len());
        }
    }
    for entry in &value.types {
        bytes = bytes.saturating_add(entry.identifier.path.len());
        if let DocTypeOutcome::Resolved(declarations) = &entry.outcome {
            for declaration in declarations.iter() {
                bytes = bytes
                    .saturating_add(declaration.name.len())
                    .saturating_add(declaration.module.path.as_os_str().len());
            }
        }
    }
    bytes
}

fn declaration_starts(module: &crate::syntax::ast::Module) -> Vec<TextPosition> {
    let mut starts = Vec::new();
    collect_declaration_starts(&module.items, &mut starts);
    starts.sort();
    starts
}

fn collect_declaration_starts(items: &[Item], starts: &mut Vec<TextPosition>) {
    for item in items {
        starts.push(item.range.start());
        collect_declaration_starts(&item.members, starts);
    }
}

struct TypeResolutionInput<'a> {
    snapshot: &'a crate::analysis::snapshot::AnalysisSnapshot,
    source: &'a Arc<LoadedModule>,
    module: &'a crate::syntax::ast::Module,
    text: &'a str,
    comment: TextRange,
}

fn resolve_type_identifier(
    graph: &ModuleGraph<'_>,
    surface: &SdkSurface<'_, '_>,
    input: TypeResolutionInput<'_>,
    identifier: &DocTypeIdentifier,
    outcomes: &mut HashMap<(Option<String>, String), DocTypeOutcome>,
) -> DocTypeOutcome {
    let cache_key = (
        identifier
            .import
            .as_ref()
            .map(|import| import.specifier.clone()),
        identifier.path.clone(),
    );
    if let Some(outcome) = outcomes.get(&cache_key) {
        return outcome.clone();
    }
    if let Some(import) = &identifier.import {
        let outcome = resolve_import_type_identifier(
            graph,
            surface,
            input.source,
            &import.specifier,
            import.range,
            &identifier.path,
        );
        outcomes.insert(cache_key, outcome.clone());
        return outcome;
    }
    let head = identifier
        .path
        .split('.')
        .next()
        .unwrap_or(&identifier.path);
    if matches!(
        input.snapshot.sdk.area_of(&input.source.path),
        crate::resolution::sdk::SdkArea::Api | crate::resolution::sdk::SdkArea::Kits
    ) && input
        .source
        .identifier_names
        .binary_search_by(|name| name.as_str().cmp(head))
        .is_err()
    {
        return DocTypeOutcome::Unresolved(UnresolvedReason::NoSymbol);
    }
    if !identifier.path.contains('.')
        && let Some(parameter) =
            visible_type_parameter(input.module, input.text, input.comment, &identifier.path)
    {
        return DocTypeOutcome::Resolved(Arc::from([DocTypeDecl {
            module: input.source.clone(),
            name: parameter.name,
            name_range: parameter.name_range,
            range: parameter.name_range,
            kind: DocTypeDeclKind::TypeParameter,
        }]));
    }
    let mut declarations: Vec<DocLinkDecl> = surface
        .resolve_group_in(input.source, &identifier.path)
        .iter()
        .filter(|declaration| documentation_type_kind(declaration.kind))
        .map(decl_of)
        .collect();
    declarations.sort_by(|left, right| {
        crate::base_db::path_key(&left.module.path)
            .cmp(&crate::base_db::path_key(&right.module.path))
            .then_with(|| left.name_range.start().cmp(&right.name_range.start()))
            .then_with(|| left.name_range.end().cmp(&right.name_range.end()))
    });
    declarations.dedup_by(|left, right| {
        crate::base_db::path_key(&left.module.path) == crate::base_db::path_key(&right.module.path)
            && left.name_range == right.name_range
    });
    let outcome = if declarations.is_empty() {
        DocTypeOutcome::Unresolved(UnresolvedReason::NoSymbol)
    } else {
        DocTypeOutcome::Resolved(
            declarations
                .into_iter()
                .map(|declaration| DocTypeDecl {
                    module: declaration.module,
                    name: declaration.name.unwrap_or_default(),
                    name_range: declaration.name_range,
                    range: declaration.range,
                    kind: DocTypeDeclKind::Surface(declaration.kind),
                })
                .collect(),
        )
    };
    outcomes.insert(cache_key, outcome.clone());
    outcome
}

/// Resolve `import("specifier").Name` in the named module's published export
/// surface. The comment's own declarations and ambient globals are never
/// consulted, so a failed specifier remains unresolved.
fn resolve_import_type_identifier(
    graph: &ModuleGraph<'_>,
    surface: &SdkSurface<'_, '_>,
    source: &Arc<LoadedModule>,
    specifier: &str,
    at: TextRange,
    path: &str,
) -> DocTypeOutcome {
    let Some(target) = graph.resolve_specifier(source, specifier, at) else {
        return DocTypeOutcome::Unresolved(UnresolvedReason::NoModule);
    };
    let segments: Vec<&str> = path
        .split('.')
        .filter(|segment| !segment.is_empty())
        .collect();
    let Some((head, members)) = segments.split_first() else {
        return DocTypeOutcome::Unresolved(UnresolvedReason::NoSymbol);
    };
    let Some(published) = graph.resolve_export(&target, head) else {
        return DocTypeOutcome::Unresolved(UnresolvedReason::NoSymbol);
    };
    let Some(declaration) = surface_decl_of(surface, &published) else {
        return DocTypeOutcome::Unresolved(UnresolvedReason::NoSymbol);
    };
    let found = if members.is_empty() {
        declaration
    } else if let Some(found) = walk_members(surface, declaration, members) {
        found
    } else {
        return DocTypeOutcome::Unresolved(UnresolvedReason::NoSymbol);
    };
    if !documentation_type_kind(found.kind) {
        return DocTypeOutcome::Unresolved(UnresolvedReason::NoSymbol);
    }
    DocTypeOutcome::Resolved(Arc::from([DocTypeDecl {
        module: found.module,
        name: found.name.unwrap_or_default(),
        name_range: found.name_range,
        range: found.range,
        kind: DocTypeDeclKind::Surface(found.kind),
    }]))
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

fn visible_type_parameter(
    module: &crate::syntax::ast::Module,
    text: &str,
    comment: TextRange,
    name: &str,
) -> Option<crate::syntax::ast::TypeParameter> {
    let tail = text.get(usize::from(comment.end())..)?;
    let next = TextPosition::new(u32::try_from(text.len() - tail.trim_start().len()).ok()?);
    let mut parameters = Vec::new();
    enclosing_type_parameters(&module.items, next, &mut parameters);
    parameters
        .into_iter()
        .rev()
        .find(|parameter| parameter.name == name)
}

fn enclosing_type_parameters(
    items: &[Item],
    at: TextPosition,
    parameters: &mut Vec<crate::syntax::ast::TypeParameter>,
) {
    let Some(item) = items.iter().find(|item| item.range.contains(at)) else {
        return;
    };
    if let Some(signature) = &item.signature {
        parameters.extend(signature.type_parameters.iter().cloned());
    }
    enclosing_type_parameters(&item.members, at, parameters);
}

/// The outcome of one link when the comment's own file is not a loaded module.
///
/// A URL is still a URL and a scheme is still refused — neither needs an
/// origin — while a symbol-shaped target has nowhere to be resolved from.
fn outcome_without_origin(link: &DocLink) -> DocLinkOutcome {
    match &link.target {
        DocLinkTarget::Url { url } => DocLinkOutcome::Url(url.clone()),
        DocLinkTarget::Scheme { scheme } => DocLinkOutcome::Unsupported(scheme.clone()),
        DocLinkTarget::Local { .. } | DocLinkTarget::ModuleSymbol { .. } => {
            DocLinkOutcome::Unresolved(UnresolvedReason::NoOrigin)
        }
    }
}

/// One link's outcome, resolved in `source` (the module the comment lives in).
pub(super) fn resolve_link(
    graph: &ModuleGraph<'_>,
    surface: &SdkSurface<'_, '_>,
    source: &Arc<LoadedModule>,
    link: &DocLink,
    enclosing: Option<&SurfaceDecl>,
) -> DocLinkOutcome {
    match &link.target {
        DocLinkTarget::Url { url } => DocLinkOutcome::Url(url.clone()),
        DocLinkTarget::Scheme { scheme } => DocLinkOutcome::Unsupported(scheme.clone()),
        DocLinkTarget::Local { name } => {
            // A relative spelling (`./span`) names the sibling declaration
            // module the documentation page lives beside, not a symbol in the
            // comment's own file. The component docs use it for every sibling
            // component page, and the file stem is the published declaration's
            // PascalCase name (`span` -> `Span`).
            if (name.starts_with("./") || name.starts_with("../"))
                && let Some(decl) = resolve_sibling_module(graph, surface, source, name)
            {
                return DocLinkOutcome::Resolved(decl);
            }
            // A slash spelling is a declaration path beside the documenting
            // module (`bundleManager/BundleInfo` in `api/`), not a local name.
            if name.contains('/')
                && !name.starts_with("./")
                && !name.starts_with("../")
                && let Some(decl) = resolve_documented_path(graph, surface, source, name)
            {
                return DocLinkOutcome::Resolved(decl);
            }
            // A module spelling with no symbol (`@ohos.arkui.ArcList`) names
            // the whole declaration surface, not a name in the comment's file.
            if name.starts_with('@')
                && let Some(path) = resolve_module_path(graph, &source.path, name)
                && let Some(module) = graph.load(&path)
            {
                return DocLinkOutcome::Resolved(module_surface_decl(module));
            }
            let (head_at, head_len) = super::parse::local_head(name);
            let head = &name[head_at..head_at + head_len];
            let tail = &name[head_at + head_len..];
            let members: Option<Vec<&str>> = tail.strip_prefix(['#', '~']).map(|tail| {
                tail.split(['.', '#', '~'])
                    .map(|segment| segment.split('(').next().unwrap_or(segment))
                    .filter(|segment| !segment.is_empty())
                    .collect()
            });
            // A component page's `CommonMethod#...` owner is an ambient global
            // in another SDK file, not a local of the comment's module. The
            // surface's ambient group is the declaration set the SDK exposes
            // globally, so it is the fallback owner.
            let local = surface.resolve_name_in(source, head);
            // An unqualified member (`{@link flexShrink}`) written inside a
            // declaration's own documentation names that declaration's member,
            // including one inherited from a base (`GridAttribute` extends
            // `CommonMethod`). The enclosing declaration is the identity the
            // comment is bound to; no name lookup is involved.
            let enclosing_member = if local.is_none() && !name[..head_at + head_len].contains('.') {
                enclosing.and_then(|owner| surface.member_of(owner, head))
            } else {
                None
            };
            let ambient = if local.is_none() && enclosing_member.is_none() && members.is_some() {
                surface.ambient_group(head)
            } else {
                Vec::new()
            };
            for decl in local
                .iter()
                .cloned()
                .chain(
                    enclosing_member
                        .iter()
                        .map(|member| member.declaration.clone()),
                )
                .chain(ambient.iter().cloned())
            {
                let Some(members) = members.as_deref() else {
                    return DocLinkOutcome::Resolved(decl_of(&decl));
                };
                if let Some(found) = walk_members(surface, decl, members) {
                    return DocLinkOutcome::Resolved(decl_of(&found));
                }
            }
            // An `api/` module documents the application context classes
            // beside it by bare name (`UIAbilityContext`); resolve the class in
            // that file, not a global of the same spelling.
            if local.is_none()
                && enclosing_member.is_none()
                && let Some(decl) = resolve_application_name(graph, surface, source, name)
            {
                return DocLinkOutcome::Resolved(decl);
            }
            // A bare component page (`common`, `navigation`) is a sibling
            // file in the same directory; only a name with no member or path
            // spelling is retried this way, and only after the local scope and
            // the ambient group refused it.
            if let Some(decl) = resolve_plain_sibling(graph, surface, source, name) {
                return DocLinkOutcome::Resolved(decl);
            }
            DocLinkOutcome::Unresolved(UnresolvedReason::NoSymbol)
        }
        DocLinkTarget::ModuleSymbol { module, symbol } => {
            resolve_module_symbol(graph, surface, source, module, symbol)
        }
    }
}

/// A whole-module declaration: the link names the module's surface, not a
/// member of it (an empty `module:` symbol or a bare `@ohos.*` page).
fn module_surface_decl(module: Arc<LoadedModule>) -> DocLinkDecl {
    DocLinkDecl {
        module,
        name: None,
        kind: ItemKind::Namespace,
        name_range: TextRange::empty(TextPosition::new(0)),
        range: TextRange::empty(TextPosition::new(0)),
        module_surface: true,
    }
}

/// The declaration a documentation comment is written inside: the innermost
/// enclosing class/interface/struct/namespace/enum, or `None` for a top-level
/// comment. The comment's own range lies before the member it documents, so
/// the member item itself does not contain it.
fn enclosing_declaration(
    surface: &SdkSurface<'_, '_>,
    module: &Arc<LoadedModule>,
    ast: &crate::syntax::ast::Module,
    at: TextPosition,
) -> Option<SurfaceDecl> {
    fn is_container(item: &Item) -> bool {
        matches!(
            item.kind,
            ItemKind::Class
                | ItemKind::Interface
                | ItemKind::Struct
                | ItemKind::Namespace
                | ItemKind::Enum
                | ItemKind::Annotation
        )
    }
    fn deepest<'a>(
        items: &'a [Item],
        at: TextPosition,
        parent: Option<&'a Item>,
    ) -> Option<&'a Item> {
        for item in items {
            if !item.range.contains(at) {
                continue;
            }
            let container = if is_container(item) {
                Some(item)
            } else {
                parent
            };
            return deepest(&item.members, at, container).or(container);
        }
        None
    }
    let item = deepest(&ast.items, at, None)?;
    surface.declaration_at(module, item.name_range?)
}

/// A relative sibling target: the module file beside the comment, whose
/// PascalCase file stem names the component declaration it publishes
/// (`./container_span` -> `ContainerSpan`).
fn resolve_sibling_module(
    graph: &ModuleGraph<'_>,
    surface: &SdkSurface<'_, '_>,
    source: &Arc<LoadedModule>,
    name: &str,
) -> Option<DocLinkDecl> {
    let path = resolve_module_path(graph, &source.path, name.split(['#', '~']).next()?)?;
    sibling_declaration(graph, surface, &path)
}

/// A bare sibling page target (`common`, `navigation`): only an unqualified
/// component name is retried, so a member target (`Class#member`) and a dotted
/// name keep their local resolution.
fn resolve_plain_sibling(
    graph: &ModuleGraph<'_>,
    surface: &SdkSurface<'_, '_>,
    source: &Arc<LoadedModule>,
    name: &str,
) -> Option<DocLinkDecl> {
    if name.is_empty()
        || name.contains(['.', '#', '~', ':', '/'])
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let specifier = format!("./{name}");
    let path = resolve_module_path(graph, &source.path, &specifier)?;
    sibling_declaration(graph, surface, &path)
}

/// A declaration path written beside the documenting module
/// (`bundleManager/BundleInfo`): the file stem names the declaration.
fn resolve_documented_path(
    graph: &ModuleGraph<'_>,
    surface: &SdkSurface<'_, '_>,
    source: &Arc<LoadedModule>,
    name: &str,
) -> Option<DocLinkDecl> {
    let parent = source.path.parent()?;
    for suffix in [".d.ts", ".d.ets", ".ets", ".ts"] {
        let path = parent.join(format!("{name}{suffix}"));
        let Some(module) = graph.load(&path) else {
            continue;
        };
        let stem = name.rsplit('/').next()?;
        let wanted = pascal_case(stem);
        if let Some(decl) = surface.resolve_name_in(&module, &wanted) {
            return Some(decl_of(&decl));
        }
        return Some(module_surface_decl(module));
    }
    None
}

/// An application context class declared beside an `api/` module
/// (`api/application/UIAbilityContext.d.ts`).
fn resolve_application_name(
    graph: &ModuleGraph<'_>,
    surface: &SdkSurface<'_, '_>,
    source: &Arc<LoadedModule>,
    name: &str,
) -> Option<DocLinkDecl> {
    if name.is_empty()
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
    {
        return None;
    }
    let path = source
        .path
        .parent()?
        .join("application")
        .join(format!("{name}.d.ts"));
    let module = graph.load(&path)?;
    let decl = surface.resolve_name_in(&module, name)?;
    Some(decl_of(&decl))
}

/// The declaration a sibling module publishes under its own PascalCase stem.
fn sibling_declaration(
    graph: &ModuleGraph<'_>,
    surface: &SdkSurface<'_, '_>,
    path: &Path,
) -> Option<DocLinkDecl> {
    let module = graph.load(path)?;
    // `span.d.ts` keeps `.d` as part of its `file_stem`, so the component stem
    // is the file name up to its first dot (`@ohos.foo.d.ts` -> `@ohos`).
    let file_name = path.file_name()?.to_str()?;
    let stem = file_name.split('.').next()?;
    let wanted = pascal_case(stem);
    if let Some(decl) = surface.resolve_name_in(&module, &wanted)
        && module_scoped(graph, &module, &decl)
    {
        return Some(decl_of(&decl));
    }
    // A page need not publish a declaration named after its stem (`gesture`
    // declares `GestureHandler`/`GestureControl`, not `Gesture`); the page
    // itself is the destination, so the module surface is the declaration.
    Some(module_surface_decl(module))
}

/// `container_span` -> `ContainerSpan`; other characters are preserved.
fn pascal_case(name: &str) -> String {
    let mut value = String::with_capacity(name.len());
    for segment in name.split(['_', '-']).filter(|segment| !segment.is_empty()) {
        let mut chars = segment.chars();
        if let Some(first) = chars.next() {
            value.extend(first.to_uppercase());
            value.push_str(chars.as_str());
        }
    }
    value
}

/// A `module:symbol` target: the named module, then the symbol in it.
fn resolve_module_symbol(
    graph: &ModuleGraph<'_>,
    surface: &SdkSurface<'_, '_>,
    source: &Arc<LoadedModule>,
    specifier: &str,
    symbol: &str,
) -> DocLinkOutcome {
    // The documentation spells `module: symbol` with a space in a few pages;
    // the separator's own colon is not part of the module name.
    let specifier = specifier.trim_end_matches(':').trim();
    let symbol = symbol.trim();
    if specifier.is_empty() {
        return DocLinkOutcome::Unresolved(UnresolvedReason::NoModule);
    }
    let path = match resolve_module_path(graph, &source.path, specifier) {
        Some(path) => path,
        None => {
            let mut found = None;
            for suffix in [".d.ts", ".d.ets"] {
                let Some(parent) = source.path.parent() else {
                    break;
                };
                let candidate = parent.join(format!("{specifier}{suffix}"));
                if graph.load(&candidate).is_some() {
                    found = Some(candidate);
                    break;
                }
            }
            let Some(path) = found else {
                return DocLinkOutcome::Unresolved(UnresolvedReason::NoModule);
            };
            path
        }
    };
    let Some(module) = graph.load(&path) else {
        return DocLinkOutcome::Unresolved(UnresolvedReason::NoModule);
    };
    if symbol.is_empty() {
        return DocLinkOutcome::Resolved(module_surface_decl(module));
    }
    // A qualified member is written with the member separator of the doc syntax:
    // `.` for a static member, `#`/`~` for the instance and inner spellings
    // JSDoc also allows.
    let segments: Vec<&str> = symbol
        .split(['.', '#', '~'])
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.is_empty() {
        return DocLinkOutcome::Unresolved(UnresolvedReason::NoSymbol);
    }
    let mut candidates: Vec<DocLinkDecl> = Vec::new();
    // (1) A name the named module **publishes** — its own declaration or a
    // re-export chain it forwards (`export { util } from './Utils'`). This is the
    // route a project barrel needs, and `resolve_export` is the shared export
    // resolver, cycle guard and all.
    if let Some(published) = graph.resolve_export(&path, segments[0])
        && let Some(decl) = surface_decl_of(surface, &published)
        && let Some(found) = walk_members(surface, decl, &segments[1..])
    {
        push_candidate(&mut candidates, decl_of(&found));
    }
    // (2) The name visible in the named module's own file, walked through
    // members for a qualified one. An ambient answer is refused: the target
    // named *this* module, and a global that module does not declare is not a
    // name it publishes.
    let lookup = segments.join(".");
    if let Some(decl) = surface.resolve_name_in(&module, &lookup)
        && module_scoped(graph, &module, &decl)
    {
        push_candidate(&mut candidates, decl_of(&decl));
    }
    // (3) The module's default export — how a `@ohos.*` declaration publishes
    // its namespace — naming the declaration itself, or one of its members.
    if let Some(default) = graph.resolve_export(&path, "default")
        && let Some(decl) = surface_decl_of(surface, &default)
    {
        let head_matches = default.name.as_deref() == Some(segments[0]);
        let walked = if head_matches {
            walk_members(surface, decl.clone(), &segments[1..])
        } else {
            walk_members(surface, decl, &segments)
        };
        if let Some(found) = walked {
            push_candidate(&mut candidates, decl_of(&found));
        }
    }
    match candidates.len() {
        0 => DocLinkOutcome::Unresolved(UnresolvedReason::NoSymbol),
        1 => DocLinkOutcome::Resolved(candidates.remove(0)),
        _ => DocLinkOutcome::Unresolved(UnresolvedReason::Ambiguous),
    }
}

/// The file a doc target's module specifier names, relative to the comment's
/// own file first.
///
/// A HarmonyOS `@ohos.*` declaration quotes a sibling declaration relatively
/// (`./@ohos.uri`), while a **project** comment quoting the same SDK module has
/// no such sibling. The documentation's one leading `./` is therefore retried
/// through the ordinary specifier ladder, which is what resolves an SDK package
/// name (`@ohos.uri`, `@kit.*`). Only a single leading `./` is rewritten and
/// `../` never is, so the retry cannot walk out of the file's own directory by a
/// rule a reader could not predict.
fn resolve_module_path(graph: &ModuleGraph<'_>, from: &Path, specifier: &str) -> Option<PathBuf> {
    let at = TextRange::empty(TextPosition::new(0));
    if let Some(path) = graph.resolve_specifier_from(from, specifier, at) {
        return Some(path);
    }
    let stripped = specifier.strip_prefix("./")?;
    if stripped.is_empty() {
        return None;
    }
    graph.resolve_specifier_from(from, stripped, at)
}

/// Whether `decl` is a name the module `module` publishes rather than an
/// ambient global: a declaration of the module itself, or one in a
/// non-ambient declaration file (an import binding's target).
///
/// [`ModuleGraph::is_ambient_declaration`] is the resolution layer's own
/// verdict, so this asks the same question the loader does.
fn module_scoped(graph: &ModuleGraph<'_>, module: &Arc<LoadedModule>, decl: &SurfaceDecl) -> bool {
    decl.module.path == module.path || !graph.is_ambient_declaration(&decl.module.path)
}

/// The surface declaration of `resolved`, or `None` when it cannot be
/// located in its own module.
///
/// The lookup asks the surface for the declaration's own **name** in its own
/// file, which is the resolution the surface already owns; the identity check
/// then refuses an answer that is not that declaration, so an ambient fallback
/// can never stand in for it.
fn surface_decl_of(
    surface: &SdkSurface<'_, '_>,
    resolved: &ResolvedDeclaration,
) -> Option<SurfaceDecl> {
    let name = resolved.name.as_deref()?;
    let decl = surface.resolve_name_in(&resolved.file, name)?;
    (decl.module.path == resolved.path && decl.name_range == resolved.name_range).then_some(decl)
}

/// `decl` with `segments` walked through its members, in order.
fn walk_members(
    surface: &SdkSurface<'_, '_>,
    decl: SurfaceDecl,
    segments: &[&str],
) -> Option<SurfaceDecl> {
    let mut current = decl;
    for segment in segments {
        current = surface.member_of(&current, segment)?.declaration;
    }
    Some(current)
}

/// Record `decl` once, by declaration identity.
fn push_candidate(candidates: &mut Vec<DocLinkDecl>, decl: DocLinkDecl) {
    let duplicate = candidates.iter().any(|existing| {
        existing.module.path == decl.module.path
            && existing.name_range == decl.name_range
            && existing.kind == decl.kind
            && existing.module_surface == decl.module_surface
    });
    if !duplicate {
        candidates.push(decl);
    }
}

/// The value type of a surface declaration.
pub(super) fn decl_of(decl: &SurfaceDecl) -> DocLinkDecl {
    DocLinkDecl {
        module: decl.module.clone(),
        name: decl.name.clone(),
        kind: decl.kind,
        name_range: decl.name_range,
        range: decl.range,
        module_surface: decl.module_surface,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(path: &str) -> Arc<DocLinkIndex> {
        Arc::new(DocLinkIndex {
            path: PathBuf::from(path),
            uri: crate::text::path_to_uri(Path::new(path)),
            entries: Vec::new(),
            type_entries: Vec::new(),
            type_references: 0,
            complete: true,
        })
    }

    fn parse(source: &str) -> Arc<crate::syntax::ParseOutput> {
        Arc::new(crate::syntax::parse(source))
    }

    #[test]
    fn parse_generation_cache_is_bounded_and_evicts_old_entries() {
        let memo = DocLinkMemo::with_limits(usize::MAX, 1);
        let first_parse = parse("/** @param {A} value */\n");
        let second_parse = parse("/** @param {B} value */\n");
        let first_path = Path::new("/p/first.ets");
        let second_path = Path::new("/p/second.ets");
        let first = index("/p/first.ets");
        let second = index("/p/second.ets");

        memo.insert(first_path, &first_parse, first.clone());
        assert!(Arc::ptr_eq(
            &memo.get(first_path, &first_parse).expect("the first entry"),
            &first
        ));
        memo.insert(second_path, &second_parse, second.clone());
        assert!(memo.get(first_path, &first_parse).is_none());
        assert!(Arc::ptr_eq(
            &memo
                .get(second_path, &second_parse)
                .expect("the newest entry"),
            &second
        ));
        let stats = memo.stats();
        assert_eq!(stats.resident_entries, 1);
        assert_eq!(stats.cache_evictions, 1);
        assert!(stats.resident_bytes > 0);
    }

    fn named_value() -> Arc<NamedDocOccurrences> {
        Arc::new(NamedDocOccurrences {
            links: Vec::new(),
            types: Vec::new(),
            type_references: 0,
        })
    }

    #[test]
    fn named_projections_are_memoized_by_name_and_generation() {
        let memo = DocLinkMemo::with_limits(usize::MAX, usize::MAX);
        let generation = parse("/** @param {A} value */\n");
        let other_generation = parse("/** @param {A} value */\n// moved\n");
        let path = Path::new("/p/named.ets");
        let value = named_value();

        memo.insert_named(path, &generation, "A", None, value.clone());
        assert!(Arc::ptr_eq(
            &memo
                .get_named(path, &generation, "A", None)
                .expect("the same name hits"),
            &value
        ));
        assert!(
            memo.get_named(path, &generation, "B", None).is_none(),
            "a different queried name is a different projection"
        );
        assert!(
            memo.get_named(path, &other_generation, "A", None).is_none(),
            "a re-parse is a different generation"
        );
        let stats = memo.stats();
        assert_eq!(stats.named_hits, 1);
        assert_eq!(stats.named_misses, 2);
        assert_eq!(stats.query_files, 1);
        assert!(stats.resident_bytes > 0);
    }

    #[test]
    fn named_projections_are_keyed_by_declaration_identity() {
        let memo = DocLinkMemo::with_limits(usize::MAX, usize::MAX);
        let generation = parse("/** @param {A} value */\n");
        let path = Path::new("/p/same-name.ets");
        let first_path = Path::new("/p/first.ets");
        let second_path = Path::new("/p/second.ets");
        let first_range = TextRange::new((0u32).into(), (5u32).into());
        let second_range = TextRange::new((20u32).into(), (25u32).into());
        let first_value = named_value();
        let second_value = named_value();

        memo.insert_named(
            path,
            &generation,
            "A",
            Some((first_path, first_range)),
            first_value.clone(),
        );
        assert!(Arc::ptr_eq(
            &memo
                .get_named(path, &generation, "A", Some((first_path, first_range)))
                .expect("the same declaration hits"),
            &first_value
        ));
        assert!(
            memo.get_named(path, &generation, "A", Some((second_path, second_range)))
                .is_none(),
            "a same-named declaration elsewhere is a different projection"
        );
        assert!(
            memo.get_named(path, &generation, "A", None).is_none(),
            "a name-only query is not the projection of a declaration"
        );

        memo.insert_named(
            path,
            &generation,
            "A",
            Some((second_path, second_range)),
            second_value.clone(),
        );
        assert!(Arc::ptr_eq(
            &memo
                .get_named(path, &generation, "A", Some((second_path, second_range)))
                .expect("the second declaration keeps its own projection"),
            &second_value
        ));
        assert_eq!(memo.stats().named_hits, 2);
        assert_eq!(memo.stats().named_misses, 2);
    }

    #[test]
    fn named_projections_are_bounded_and_evict_the_oldest() {
        let memo = DocLinkMemo::with_limits(usize::MAX, 1);
        let generation = parse("/** @param {A} value */\n");
        let path = Path::new("/p/bounded.ets");
        memo.insert_named(path, &generation, "A", None, named_value());
        memo.insert_named(path, &generation, "B", None, named_value());
        assert!(memo.get_named(path, &generation, "A", None).is_none());
        assert!(memo.get_named(path, &generation, "B", None).is_some());
        assert_eq!(memo.stats().named_evictions, 1);
    }

    #[test]
    fn an_oversized_named_projection_is_executed_but_not_retained() {
        let memo = DocLinkMemo::with_limits(1, 1);
        let generation = parse("/** @param {A} value */\n");
        let path = Path::new("/p/oversized-named.ets");
        memo.insert_named(path, &generation, "A", None, named_value());
        assert!(memo.get_named(path, &generation, "A", None).is_none());
        let stats = memo.stats();
        assert_eq!(stats.named_rejections, 1);
        assert_eq!(stats.resident_entries, 0);
    }

    #[test]
    fn an_oversized_generation_is_executed_but_not_retained() {
        let memo = DocLinkMemo::with_limits(1, 1);
        let parse = parse("/** @type {Promise<Value>} */\n");
        let path = Path::new("/p/oversized.ets");
        memo.insert(path, &parse, index("/p/oversized.ets"));
        assert!(memo.get(path, &parse).is_none());
        let stats = memo.stats();
        assert_eq!(stats.query_files, 1);
        assert_eq!(stats.resident_entries, 0);
        assert_eq!(stats.cache_evictions, 1);
    }
}
