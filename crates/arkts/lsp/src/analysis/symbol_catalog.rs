//! The compact workspace-symbol catalog over the project declaration index
//!
//! # What this is, and what it is not
//!
//! [`SymbolCatalog`] is a **projection** of [`SymbolIndex`]: one row per
//! module/type-level declaration, carrying the stable declaration identity, the
//! name and container, the declaration kind, the declaring file's URI and byte
//! ranges. It holds no CST, no [`Document`](crate::text::document::Document),
//! no parse and no source text, so a workspace-symbol request reads a compact
//! table instead of re-walking the project.
//!
//! The catalog is built from the same [`SymbolIndex`] the `hapx code symbol`
//! command already uses (``), which itself is built from the loader's
//! frozen inputs. This module therefore adds no second whole-project scan.
//!
//! Function-body declarations are deliberately excluded: workspace symbols
//! answer "where is this project-level name", and mixing every function's
//! `local` into a project-wide list would both flood the catalog and make a
//! bounded top-K answer dominated by locals.
//!
//! # Why the persistent public-surface shard is not the source
//!
//! 's generation records, per module, `CatalogExport` rows whose
//! `DeclarationSite` is the **name token's** range, plus public `MemberRow`s
//! that carry an owner identity, a name and a kind but no range. It does not
//! record non-exported module declarations (a plain `class Hidden {}`), the
//! declaration's full span, or a non-exported member's location. A workspace
//! symbol must answer all of those with the same identity the parser produces,
//! so a shard-backed catalog would either drop declarations the existing
//! contract answers or re-read source to recover the missing spans — becoming
//! a second source surface. The catalog therefore projects the declaration
//! index; file-level invalidation below is implemented over that index, not
//! claimed against.
//!
//! # Invalidation
//!
//! Both halves are file-level. The index cell keeps one row group per file,
//! keyed by path, text digest, parse configuration, scope/module classification
//! and declaration budget; a revision move rebuilds only the files whose
//! identity moved and reuses every other group without parsing or binding it
//! again. The catalog keeps one projected group per file ([`CatalogGroup`]) and
//! reuses it exactly when the index reused that file's rows, so an edit
//! re-projects one file's rows. The catalog is still one flat row vector per
//! generation, so assembling it copies the retained rows: the groups avoid
//! re-projecting them, not the final copy. A budget change that rebuilds every
//! index row rebuilds every catalog row too; a stopped build is never installed.
//!
//! The groups retain only identity/name/kind/ranges: no CST, no
//! [`Document`](crate::text::document::Document) and no source text, so a
//! snapshot answer adds no provider read and no second parse.
//!
//! The optional short signature is likewise not stored: the binder symbol the
//! index reads carries no signature text, and re-reading source to synthesize
//! one would make the catalog a second source surface. Resolve fills the
//! container qualifier and the full range instead.
//!
//! # Residuals
//!
//! The identity carries its declaring path per entry and `find` scans the entry
//! table; both are deliberate for this slice (the path must survive the
//! protocol envelope, and resolve is one request per client action). A 400k
//! declaration project would make the duplicated paths and the linear scan
//! measurable, so a file-index identity and a resolve keyed by identity are
//! registered follow-ups rather than claimed improvements.
//!
//! # Identity
//!
//! [`DeclarationIdentity`] is `(declaring file, selection byte range, kind)`.
//! The tuple survives serialization to the LSP `data` field and is re-checked
//! against the catalog of the answering revision: a moved file, a changed
//! selection or an edited declaration no longer resolves, so a stale item is
//! never presented as current.
//!
//! # Bounded top-K
//!
//! [`SymbolCatalog::search_bounded`] keeps at most `limit` matches in a heap and
//! reports how many rows the query matched before the bound, so the protocol
//! layer can say that a list is a ranked prefix instead of letting the cut look
//! like the whole answer. The sort key is `(match class, scope,
//! file, declaration start, entry)`: match class orders exact prefixes before
//! camel-case matches before fuzzy ones, and scope orders project source before
//! dependencies before SDK. Every component is a deterministic integer, so
//! equal content produces the same answer whatever order the loader enumerated
//! directories in — an empty query therefore returns a *stable* ranked prefix of
//! every declaration rather than an invented order.
//!
//! # Completeness
//!
//! The catalog copies the index's gap/stop account. A caller must not present an
//! answer as complete when [`SymbolCatalog::complete`] is false; `workspace/symbol`
//! has no `isIncomplete` flag, so the protocol layer refuses with an explicit
//! error and a recovery action instead.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::symbol::SymbolKind;
use crate::analysis::symbol_search::{
    SymbolIndex, SymbolIndexEntry, SymbolIndexGap, SymbolIndexStop, SymbolScope, SymbolScopeSet,
    SymbolUtf16Range,
};
use crate::text::{TextRange, path_to_uri};

/// The default number of symbols one `workspace/symbol` answer carries.
///
/// The protocol has no result limit, so the server's bound is its own: a
/// client-side list of 256 stable, ranked candidates is useful, while an
/// unbounded list of a 400k-declaration project is not.
pub const DEFAULT_SYMBOL_LIMIT: usize = 256;

/// The stable identity of one declaration across revisions and the protocol.
///
/// `file` + `selection` + `kind` is what a `workspaceSymbol/resolve` payload
/// carries back. The declaration's *name* is validated too (see
/// [`SymbolCatalog::find`]); a rename that keeps the range valid is therefore
/// still a miss, and the stale symbol is returned unchanged instead of being
/// re-pointed at a different declaration.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeclarationIdentity {
    pub file: PathBuf,
    pub selection_start: u32,
    pub selection_end: u32,
    pub kind: SymbolKind,
}

impl DeclarationIdentity {
    pub fn new(file: &Path, selection: TextRange, kind: SymbolKind) -> DeclarationIdentity {
        DeclarationIdentity {
            file: file.to_path_buf(),
            selection_start: u32::from(selection.start()),
            selection_end: u32::from(selection.end()),
            kind,
        }
    }
}

/// One file the catalog entries point at. The URI is stored once per file, not
/// once per symbol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogFile {
    pub path: PathBuf,
    pub uri: String,
    pub module: Option<String>,
    pub scope: SymbolScope,
    pub content_version: String,
}

impl CatalogFile {
    fn heap_bytes(&self) -> usize {
        self.path
            .to_string_lossy()
            .len()
            .saturating_add(self.uri.len())
            .saturating_add(self.module.as_ref().map_or(0, String::len))
            .saturating_add(self.content_version.len())
    }
}

/// One project-level declaration in compact form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogEntry {
    /// Index into [`SymbolCatalog::files`].
    pub file: u32,
    pub identity: DeclarationIdentity,
    pub name: String,
    /// The enclosing declaration's name (`User` for `User.name`); `None` for a
    /// module-level declaration.
    pub container: Option<String>,
    pub kind: SymbolKind,
    /// The declaration's full byte span.
    pub declaration: TextRange,
    /// The declared name token's byte span.
    pub selection: TextRange,
    /// The declaration span in LSP UTF-16 coordinates, retained so the
    /// protocol projection needs no source read.
    pub declaration_utf16: SymbolUtf16Range,
    /// The name token's span in LSP UTF-16 coordinates.
    pub selection_utf16: SymbolUtf16Range,
}

/// The catalog: the compact declaration table plus the index's completeness
/// account.
#[derive(Clone, Debug, Default)]
pub struct SymbolCatalog {
    /// Snapshot revision the catalog was projected from.
    pub revision: u64,
    pub scopes: SymbolScopeSet,
    pub files: Vec<CatalogFile>,
    pub entries: Vec<CatalogEntry>,
    pub gaps: Vec<SymbolIndexGap>,
    pub stop: Option<SymbolIndexStop>,
    pub truncated: bool,
    /// File rows whose projection was reused from the previous generation.
    /// Measurement state: the rows are the same rows a cold projection reads.
    pub files_reused: usize,
    /// File rows projected from the index for this generation. Measurement
    /// state.
    pub files_built: usize,
    /// Per-file row groups retained for the next generation. Bounded by the
    /// catalog's own file list: a removed file releases its rows with the old
    /// generation. Measurement state.
    pub cache_files: usize,
}

/// One file's projected catalog rows, retained for the next generation.
///
/// This is the catalog half of file-level invalidation: a file whose index row
/// was reused keeps its already-projected identity/range/name rows, so a
/// one-file edit projects one file instead of the whole table. The rows come
/// from the same [`SymbolIndexEntry`] a cold projection reads, never from a
/// second parse or a different range source.
#[derive(Clone, Debug)]
pub(crate) struct CatalogGroup {
    pub(crate) file: CatalogFile,
    pub(crate) entries: Arc<[CatalogEntry]>,
}

/// The held per-file projected rows, keyed by declaring path.
pub(crate) type CatalogGroups = BTreeMap<PathBuf, CatalogGroup>;

impl SymbolCatalog {
    /// Project `index` into a catalog for `revision`.
    pub fn from_index(revision: u64, index: &SymbolIndex) -> SymbolCatalog {
        Self::project(revision, index, None).0
    }

    /// Project `index`, reusing the previous generation's rows for every file
    /// whose index row was reused rather than rebuilt.
    ///
    /// The returned group map is the state to retain for the next revision; it
    /// holds exactly the current catalog's files, so a removed file's rows are
    /// released with the old generation.
    pub(crate) fn from_index_incremental(
        revision: u64,
        index: &SymbolIndex,
        previous: &CatalogGroups,
    ) -> (SymbolCatalog, CatalogGroups) {
        Self::project(revision, index, Some(previous))
    }

    fn project(
        revision: u64,
        index: &SymbolIndex,
        previous: Option<&CatalogGroups>,
    ) -> (SymbolCatalog, CatalogGroups) {
        let mut wanted: BTreeMap<PathBuf, CatalogFile> = BTreeMap::new();
        for file in &index.files {
            wanted.insert(
                file.path.clone(),
                CatalogFile {
                    path: file.path.clone(),
                    uri: path_to_uri(&file.path),
                    module: file.module.clone(),
                    scope: file.scope,
                    content_version: file.content_version.clone(),
                },
            );
        }
        for entry in &index.entries {
            if entry.local {
                continue;
            }
            wanted
                .entry(entry.file.clone())
                .or_insert_with(|| CatalogFile {
                    path: entry.file.clone(),
                    uri: path_to_uri(&entry.file),
                    module: entry.module.clone(),
                    scope: entry.scope,
                    content_version: entry.content_version.clone(),
                });
        }
        let files: Vec<CatalogFile> = wanted.into_values().collect();
        let file_index: BTreeMap<&Path, u32> = files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                (
                    file.path.as_path(),
                    u32::try_from(index).unwrap_or(u32::MAX),
                )
            })
            .collect();
        // A group is reusable only when the index reused that file's rows, the
        // file row itself is unchanged, and the file still contributes the
        // same number of catalog rows. The count is not cosmetic: the global
        // declaration budget is shared across files, so an earlier file that
        // shrinks can let a later file's already-built slice contribute more
        // rows without the later file being rebuilt. `rebuilt_files` alone
        // would keep the later file's old (shorter) projection.
        let mut row_counts: BTreeMap<&Path, usize> = BTreeMap::new();
        for entry in &index.entries {
            if !entry.local {
                *row_counts.entry(entry.file.as_path()).or_default() += 1;
            }
        }
        let reusable: BTreeMap<&Path, &CatalogGroup> = previous
            .map(|previous| {
                files
                    .iter()
                    .filter(|file| !index.rebuilt_files().contains(&file.path))
                    .filter_map(|file| {
                        previous
                            .get(&file.path)
                            .filter(|group| group.file == *file)
                            .filter(|group| {
                                group.entries.len()
                                    == row_counts
                                        .get(file.path.as_path())
                                        .copied()
                                        .unwrap_or_default()
                            })
                            .map(|group| (file.path.as_path(), group))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut projected: BTreeMap<PathBuf, Vec<CatalogEntry>> = BTreeMap::new();
        for entry in &index.entries {
            if entry.local || reusable.contains_key(entry.file.as_path()) {
                continue;
            }
            let Some(&file) = file_index.get(entry.file.as_path()) else {
                continue;
            };
            projected
                .entry(entry.file.clone())
                .or_default()
                .push(project_entry(entry, file));
        }
        let mut entries = Vec::new();
        let mut groups: CatalogGroups = BTreeMap::new();
        let mut files_reused = 0;
        let mut files_built = 0;
        for (index, file) in files.iter().enumerate() {
            let file_index = u32::try_from(index).unwrap_or(u32::MAX);
            let group = match reusable.get(file.path.as_path()) {
                Some(group) => {
                    let entries = if group
                        .entries
                        .first()
                        .is_some_and(|entry| entry.file != file_index)
                    {
                        Arc::from(
                            group
                                .entries
                                .iter()
                                .cloned()
                                .map(|mut entry| {
                                    entry.file = file_index;
                                    entry
                                })
                                .collect::<Vec<_>>(),
                        )
                    } else {
                        group.entries.clone()
                    };
                    files_reused += 1;
                    CatalogGroup {
                        file: file.clone(),
                        entries,
                    }
                }
                None => {
                    files_built += 1;
                    CatalogGroup {
                        file: file.clone(),
                        entries: Arc::from(projected.remove(&file.path).unwrap_or_default()),
                    }
                }
            };
            entries.extend(group.entries.iter().cloned());
            groups.insert(file.path.clone(), group);
        }
        let catalog = SymbolCatalog {
            revision,
            scopes: index.scopes,
            files,
            entries,
            gaps: index.gaps.clone(),
            stop: index.stop,
            truncated: index.truncated,
            files_reused,
            files_built,
            cache_files: groups.len(),
        };
        (catalog, groups)
    }

    /// Whether the catalog proves it searched every declaration its scope set
    /// names. A `false` answer is never a partial success.
    pub fn complete(&self) -> bool {
        self.gaps.is_empty() && self.stop.is_none() && !self.truncated
    }

    /// Deterministic heap payload retained by this catalog.
    ///
    /// This is an accounting figure, not process RSS: it counts vector storage
    /// and owned path/string/gap payload, and deliberately excludes allocator
    /// metadata, capacity beyond the reported vectors or other cache owners.
    /// Equal catalog contents therefore report the same number.
    pub fn resident_bytes(&self) -> usize {
        let files_storage = self
            .files
            .capacity()
            .saturating_mul(std::mem::size_of::<CatalogFile>());
        let files_heap = self
            .files
            .iter()
            .map(CatalogFile::heap_bytes)
            .fold(0usize, usize::saturating_add);
        let entries_storage = self
            .entries
            .capacity()
            .saturating_mul(std::mem::size_of::<CatalogEntry>());
        let entries_heap = self
            .entries
            .iter()
            .map(entry_heap_bytes)
            .fold(0usize, usize::saturating_add);
        let gaps_storage = self
            .gaps
            .capacity()
            .saturating_mul(std::mem::size_of::<SymbolIndexGap>());
        let gaps_heap = self
            .gaps
            .iter()
            .map(|gap| gap.code.len().saturating_add(gap.message.len()))
            .fold(0usize, usize::saturating_add);
        files_storage
            .saturating_add(files_heap)
            .saturating_add(entries_storage)
            .saturating_add(entries_heap)
            .saturating_add(gaps_storage)
            .saturating_add(gaps_heap)
    }

    /// The file row of `entry`.
    pub fn file_of(&self, entry: &CatalogEntry) -> &CatalogFile {
        &self.files[entry.file as usize]
    }

    /// Find the declaration `identity` names **and** that still carries
    /// `name`.
    ///
    /// The name check is what makes a stale `data` envelope safe: a different
    /// declaration that happens to reuse the old byte range is not silently
    /// re-labelled as the symbol the client asked to resolve.
    pub fn find(&self, identity: &DeclarationIdentity, name: &str) -> Option<&CatalogEntry> {
        let file = self
            .files
            .binary_search_by(|file| file.path.as_path().cmp(identity.file.as_path()))
            .ok()?;
        self.entries.iter().find(|entry| {
            entry.file as usize == file && entry.identity == *identity && entry.name == name
        })
    }

    /// The bounded top-K answer for `query`.
    ///
    /// An empty query answers the first `limit` declarations in the stable
    /// (scope, file, position) order, which gives a client an initial list
    /// without a query string.
    pub fn search(&self, query: &str, limit: usize) -> Vec<&CatalogEntry> {
        self.search_bounded(query, limit).0
    }

    /// [`search`](Self::search) plus the number of catalog rows the query
    /// matched before the bound was applied.
    ///
    /// The count is what makes the product bound honest: a caller that returns
    /// `limit` rows while `matched` is larger knows the list is a ranked prefix,
    /// not the whole answer, and says so to the client. No row is dropped for
    /// any other reason; `matched - returned` is exactly the cut.
    pub fn search_bounded(&self, query: &str, limit: usize) -> (Vec<&CatalogEntry>, usize) {
        if limit == 0 {
            return (Vec::new(), 0);
        }
        let needle = query.trim();
        let folded = needle.to_lowercase();
        let mut matched = 0usize;
        let mut heap: std::collections::BinaryHeap<Ranked> =
            std::collections::BinaryHeap::with_capacity(limit + 1);
        for (index, entry) in self.entries.iter().enumerate() {
            let Some(class) = match_class(entry, needle, &folded) else {
                continue;
            };
            matched += 1;
            let ranked = Ranked {
                class,
                scope: scope_rank(self.file_of(entry).scope),
                file: entry.file,
                start: u32::from(entry.selection.start()),
                entry: index,
            };
            if heap.len() < limit {
                heap.push(ranked);
            } else if heap.peek().is_some_and(|worst| ranked < *worst) {
                heap.pop();
                heap.push(ranked);
            }
        }
        (
            heap.into_sorted_vec()
                .into_iter()
                .map(|ranked| &self.entries[ranked.entry])
                .collect(),
            matched,
        )
    }
}

fn entry_heap_bytes(entry: &CatalogEntry) -> usize {
    entry
        .identity
        .file
        .to_string_lossy()
        .len()
        .saturating_add(entry.name.len())
        .saturating_add(entry.container.as_ref().map_or(0, String::len))
}

/// Deterministic heap payload retained by the per-file catalog cache.
///
/// The flat catalog and the reusable groups deliberately own separate
/// allocations. Map allocator metadata is excluded for the same reason as
/// [`SymbolCatalog::resident_bytes`].
pub(crate) fn groups_resident_bytes(groups: &CatalogGroups) -> usize {
    groups
        .iter()
        .map(|(path, group)| {
            path.to_string_lossy()
                .len()
                .saturating_add(std::mem::size_of::<PathBuf>())
                .saturating_add(std::mem::size_of::<CatalogGroup>())
                .saturating_add(group.file.heap_bytes())
                .saturating_add(
                    group
                        .entries
                        .len()
                        .saturating_mul(std::mem::size_of::<CatalogEntry>()),
                )
                .saturating_add(
                    group
                        .entries
                        .iter()
                        .map(entry_heap_bytes)
                        .fold(0usize, usize::saturating_add),
                )
        })
        .fold(0usize, usize::saturating_add)
}

fn project_entry(entry: &SymbolIndexEntry, file: u32) -> CatalogEntry {
    CatalogEntry {
        file,
        identity: DeclarationIdentity::new(&entry.file, entry.selection, entry.kind),
        name: entry.name.clone(),
        container: entry.owner.clone(),
        kind: entry.kind,
        declaration: entry.declaration,
        selection: entry.selection,
        declaration_utf16: entry.declaration_utf16,
        selection_utf16: entry.selection_utf16,
    }
}

/// The match class of one entry, from best to worst.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum MatchClass {
    /// The name, container or a `container.suffix` query matches exactly at a
    /// prefix boundary.
    ExactPrefix,
    /// The query matches the name's camel-case word initials.
    Camel,
    /// The query is a case-insensitive substring of the name or container.
    Fuzzy,
}

/// The total order of one candidate: match class, scope, file, declaration
/// start, then the entry's own index (which is the index order, itself
/// deterministic).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Ranked {
    class: MatchClass,
    scope: u8,
    file: u32,
    start: u32,
    entry: usize,
}

fn scope_rank(scope: SymbolScope) -> u8 {
    match scope {
        SymbolScope::Project => 0,
        SymbolScope::Dependency => 1,
        SymbolScope::Sdk => 2,
    }
}

/// The match class of `entry` for `query` (`""` matches everything at the best
/// class).
fn match_class(entry: &CatalogEntry, query: &str, folded: &str) -> Option<MatchClass> {
    if query.is_empty() {
        return Some(MatchClass::ExactPrefix);
    }
    if entry.name.starts_with(query) {
        return Some(MatchClass::ExactPrefix);
    }
    if let Some(container) = &entry.container {
        // A container query (`User`) lists its members; a qualified query
        // (`User.na`) matches the container and the member's own prefix.
        if container.starts_with(query) || container == query {
            return Some(MatchClass::ExactPrefix);
        }
        if let Some((owner, member)) = query.rsplit_once('.')
            && container == owner
            && entry.name.starts_with(member)
        {
            return Some(MatchClass::ExactPrefix);
        }
    }
    if camel_matches(entry, query) {
        return Some(MatchClass::Camel);
    }
    if entry.name.to_lowercase().contains(folded)
        || entry
            .container
            .as_ref()
            .is_some_and(|container| container.to_lowercase().contains(folded))
    {
        return Some(MatchClass::Fuzzy);
    }
    None
}

/// Whether the query's case-insensitive characters match word initials of the
/// name (`US` -> `UserService`), including a same-case prefix of a word
/// (`userS` -> `UserService` is handled by the fuzzy fallback).
fn camel_matches(entry: &CatalogEntry, query: &str) -> bool {
    let mut wanted = query.chars().flat_map(char::to_lowercase);
    let mut words = name_words(&entry.name).into_iter();
    let Some(mut current) = wanted.next() else {
        return false;
    };
    let Some(first) = words.next() else {
        return false;
    };
    if first.to_lowercase().next() != Some(current) {
        // The first query character may start inside the first word, which is
        // the fuzzy prefix case, not a camel word-initial match.
        return false;
    }
    current = match wanted.next() {
        Some(next) => next,
        None => return true,
    };
    for word in words {
        if word.to_lowercase().next() == Some(current) {
            current = match wanted.next() {
                Some(next) => next,
                None => return true,
            };
        }
    }
    false
}

/// The word starts of a camel/Pascal name, plus the first character.
fn name_words(name: &str) -> Vec<char> {
    let mut words = Vec::new();
    let mut previous_lower = false;
    for ch in name.chars() {
        if ch == '_' || ch == '$' {
            previous_lower = false;
            continue;
        }
        if words.is_empty() || (ch.is_uppercase() && previous_lower) {
            words.push(ch);
        }
        previous_lower = ch.is_lowercase() || ch.is_numeric();
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::TextRange;

    fn entry(file: u32, name: &str, container: Option<&str>, start: u32) -> CatalogEntry {
        let selection = TextRange::new(start.into(), (start + 1).into());
        CatalogEntry {
            file,
            identity: DeclarationIdentity::new(Path::new("/p/a.ets"), selection, SymbolKind::Class),
            name: name.to_string(),
            container: container.map(str::to_owned),
            kind: SymbolKind::Class,
            declaration: TextRange::new(start.into(), (start + 10).into()),
            selection,
            declaration_utf16: SymbolUtf16Range {
                start_line: 0,
                start_character: start,
                end_line: 0,
                end_character: start + 10,
            },
            selection_utf16: SymbolUtf16Range {
                start_line: 0,
                start_character: start,
                end_line: 0,
                end_character: start + 1,
            },
        }
    }

    fn catalog(mut entries: Vec<CatalogEntry>) -> SymbolCatalog {
        let mut files: Vec<CatalogFile> = Vec::new();
        for entry in &entries {
            let index = entry.file as usize;
            while files.len() <= index {
                let path = PathBuf::from(format!("/p/{}.ets", files.len()));
                files.push(CatalogFile {
                    uri: path_to_uri(&path),
                    path,
                    module: Some("entry".to_string()),
                    scope: SymbolScope::Project,
                    content_version: "x".to_string(),
                });
            }
        }
        for entry in &mut entries {
            entry.identity.file = files[entry.file as usize].path.clone();
        }
        let files_built = files.len();
        let cache_files = files.len();
        SymbolCatalog {
            revision: 1,
            scopes: SymbolScopeSet {
                project: true,
                dependency: true,
                sdk: true,
            },
            files,
            entries,
            gaps: Vec::new(),
            stop: None,
            truncated: false,
            files_reused: 0,
            files_built,
            cache_files,
        }
    }

    #[test]
    fn an_empty_query_answers_the_stable_prefix_of_the_catalog() {
        let catalog = catalog(vec![entry(0, "Zebra", None, 2), entry(0, "Alpha", None, 0)]);
        let hits = catalog.search("", 10);
        assert_eq!(
            hits.iter().map(|hit| hit.name.as_str()).collect::<Vec<_>>(),
            vec!["Alpha", "Zebra"]
        );
    }

    #[test]
    fn a_bounded_answer_reports_the_matches_it_cut() {
        let catalog = catalog(vec![
            entry(0, "Alpha", None, 0),
            entry(0, "Beta", None, 4),
            entry(0, "Gamma", None, 8),
        ]);
        // The empty query matches everything; the bound returns two and reports
        // the three it matched, so the cut is visible rather than silent.
        let (hits, matched) = catalog.search_bounded("", 2);
        assert_eq!(
            hits.iter().map(|hit| hit.name.as_str()).collect::<Vec<_>>(),
            vec!["Alpha", "Beta"]
        );
        assert_eq!(matched, 3);
        // A query whose matches fit the bound reports no cut.
        let (hits, matched) = catalog.search_bounded("Ga", 2);
        assert_eq!(hits.len(), 1);
        assert_eq!(matched, 1);
        // A zero bound answers nothing and matches nothing: the caller asked for
        // no list, so there is no cut to report.
        assert_eq!(catalog.search_bounded("", 0), (Vec::new(), 0));
    }

    #[test]
    fn exact_prefix_beats_camel_and_fuzzy_and_scope_breaks_the_tie() {
        let mut catalog = catalog(vec![
            entry(0, "Username", None, 0),
            entry(1, "UserService", None, 0),
            entry(2, "GetUserService", None, 0),
        ]);
        catalog.files[0].scope = SymbolScope::Sdk;
        catalog.files[1].scope = SymbolScope::Project;
        catalog.files[2].scope = SymbolScope::Dependency;
        let hits = catalog.search("User", 10);
        assert_eq!(
            hits.iter().map(|hit| hit.name.as_str()).collect::<Vec<_>>(),
            vec!["UserService", "Username", "GetUserService"]
        );
        let hits = catalog.search("US", 10);
        assert_eq!(
            hits.iter().map(|hit| hit.name.as_str()).collect::<Vec<_>>(),
            vec!["UserService", "GetUserService", "Username"]
        );
    }

    #[test]
    fn a_container_query_lists_its_members_and_qualified_queries_match() {
        let catalog = catalog(vec![entry(0, "name", Some("User"), 10)]);
        assert_eq!(catalog.search("User", 10).len(), 1);
        assert_eq!(catalog.search("User.na", 10).len(), 1);
        assert!(catalog.search("User.zz", 10).is_empty());
    }

    #[test]
    fn the_heap_is_bounded_and_keeps_the_best_rows() {
        let entries = (0..1000)
            .map(|index| entry(0, &format!("Item{index:04}"), None, index))
            .collect();
        let catalog = catalog(entries);
        let hits = catalog.search("Item", 10);
        assert_eq!(hits.len(), 10);
        assert_eq!(
            hits.iter().map(|hit| hit.name.as_str()).collect::<Vec<_>>(),
            (0..10)
                .map(|index| format!("Item{index:04}"))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_truncated_catalog_is_not_complete_even_without_a_gap() {
        let mut catalog = catalog(vec![entry(0, "User", None, 4)]);
        assert!(catalog.complete());
        catalog.truncated = true;
        assert!(
            !catalog.complete(),
            "a budget cut is an incomplete catalog even if the gap list is empty"
        );
    }

    #[test]
    fn find_requires_the_identity_and_the_name_to_still_match() {
        let catalog = catalog(vec![entry(0, "User", None, 4)]);
        let identity = catalog.entries[0].identity.clone();
        assert!(catalog.find(&identity, "User").is_some());
        assert!(catalog.find(&identity, "Renamed").is_none());
        let mut moved = identity.clone();
        moved.selection_start += 1;
        assert!(catalog.find(&moved, "User").is_none());
    }
}
