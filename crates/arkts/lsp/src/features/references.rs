//! Find-references (`textDocument/references`) over the module graph
//! (design §10.1, gap plan task N1).
//!
//! The identifier at the requested position resolves through the shared
//! navigation core ([`super::navigation`]); references are then every
//! identifier occurrence across the snapshot's **file table** (the published
//! inputs plus the open documents) whose use-site binding resolves to the same
//! symbol:
//!
//! * the declaring file's declaration (when the context asked for it) and
//!   its same-file uses;
//! * each importing file's imported-name token in the import clause, the
//!   local alias of an aliased binding, and the alias's use sites;
//! * re-export specifiers along the chain.
//!
//! Type keywords and literal keywords (`string`, `number`, `boolean`, `void`,
//! `object`, `true`, `false`, `null`, `undefined` and the other intrinsic
//! scalar types) have built-in identities rather than declarations. Their
//! references are enumerated directly from reference-role syntax in the shared
//! identifier candidate surface. Type-only spellings require the type
//! namespace, literal spellings may occur in values or literal types, and a
//! same-named lexical declaration or import owns its occurrences instead.
//! Comments, string contents, declarations, property keys and members never
//! enter the set. A complete candidate generation narrows the files read; an
//! unavailable generation takes the exact table scan.
//!
//! Scope-correctness: each occurrence is checked through its file's own
//! use-site binding, so a local declaration that shadows an import is not
//! attributed to the imported symbol (and vice versa). **Member scope is
//! separate from module scope**: a type body's member declaration token binds
//! the body that declares it, so two classes' same-named members are two
//! symbols, a module-level rename never rewrites a same-named member (nor an
//! object literal's property name, nor a provable property read), and a member
//! rename never rewrites a same-named module binding
//! (`R0-MEMBER-OCCURRENCE-SCOPE`). The residue is the receiver this layer
//! cannot prove: the declaring file keeps its historical token rule for it, and
//! every other file fails closed. An unresolvable position yields an empty
//! result: the request never fails and the server answers an empty array.
//!
//! Completeness: the answer is complete for the snapshot's file table, which
//! is the whole project exactly when the table was preloaded
//! ([`AnalysisSnapshot::project_inputs_complete`]). Unlike `rename`,
//! references never refuses a request — it reports what the table holds, and
//! [the renames it feeds](super::rename) carry the fail-closed gate.
//!
//! # A caret on a module specifier
//!
//! A caret inside an `import`/`export … from` **static module specifier**
//! (`import { X } from './EventHub'`) or an expression-position **dynamic
//! import** literal (`import('./EventHub')`) names a module, not a symbol. The
//! answer is every
//! specifier occurrence in the file table whose target resolves to the same
//! module — the importing file's own edge included — projected onto the
//! specifier's content span (quotes excluded; the protocol range the installed
//! DevEco server answers). A specifier the resolver does not select answers the
//! empty list and never falls back to a same-named declaration or an ordinary
//! string. `includeDeclaration` has no declaration token to add for a module:
//! every specifier edge is a reference, so both context values answer the same
//! set (the observed server behaviour on `includeDeclaration: true` is pinned
//! by the real-project evidence).
//!
//! The recognition is [`super::navigation::module_specifier`] for static
//! clauses (the one syntactic rule definition and hover share) and the
//! shared dynamic-import extractor for `import('…')`; a plain string, an
//! object key or a string-key access is never a module path here. Dynamic
//! import edges are included only when the shared resolver **established**
//! their target ([`DynamicImportResolution::Resolved`]), never guessed; when a
//! load reports `dynamic_imports_incomplete` an unestablished edge is omitted
//! rather than invented, so the dynamic half of the answer is a **proven
//! subset** (the same completeness boundary definition and rename use).
//!
//! # The cold gate
//!
//! [`cold_gate`] answers whether a request is **provably answerable without the
//! project preparation** the capability otherwise waits for:
//!
//! * [`ReferencesGate::Local`] — the caret's symbol is a declaration this
//!   module provably cannot reach from another file (a local binding, see
//!   [`Navigation::anchor_is_provably_local`]). The answer reads the queried
//!   document alone, so it waits for neither the startup import surface nor the
//!   member-candidate generation.
//! * [`ReferencesGate::StaticSpecifier`] — the caret is on a static module
//!   specifier whose target is a **project source file**. The specifier edge
//!   set is read from the published file table's own syntax: neither the SDK /
//!   package import surface nor member candidates can change which edges
//!   resolve to a project file, so both waits are skipped. The project table
//!   step still runs, because the reverse edges are only complete over it.
//! * [`ReferencesGate::DynamicSpecifier`] — the same proof for an
//!   expression-position dynamic import literal whose resolver established a
//!   project target; an unestablished or SDK/package-target dynamic edge stays
//!   in [`ReferencesGate::Project`].
//! * [`ReferencesGate::ExactCache`] — the caret resolves to the same exact
//!   declaration identity for which this semantic input view already holds a
//!   complete answer. The worker still performs the normal cached lookup, but
//!   the request needs no project table, import surface or candidate build.
//! * [`ReferencesGate::Project`] — nothing is proven: the historical wait and
//!   preparation are kept. An **unresolved** specifier is deliberately in this
//!   class: an unpublished SDK/package input may be exactly why it does not
//!   resolve, and a missing publication must never be read as "no edges".
//!
//! The gate is read off the request's captured snapshot (published inputs and
//! overlay text only, no provider read) and never narrows the occurrence rules
//! themselves: a cold answer is the same answer the prepared path would give
//! for the same snapshot.

use super::lsp_projection::to_lsp_location;
use super::navigation::{Role, SymbolIdentity, module_specifier};
use super::request::RequestContext;
use crate::analysis::doc_links::{
    DocLinkDecl, DocLinkOutcome, DocLinkTarget, DocTypeDecl, DocTypeOutcome,
};
use crate::analysis::member_candidates::CachedMemberReference;
use crate::analysis::module_graph::{
    DynamicImportResolution, LoadedModule, ModuleGraph, named_specifiers,
};
use crate::analysis::scope::scope_chain;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::symbol::{Namespace, SymbolKind};
use crate::analysis::syntax_role::{SyntaxRole, for_each_named_reference, role_at};
use crate::base_db::path_key;
use crate::features::caret::offset;
use crate::features::navigation::{EditShape, Occurrence};
use crate::index::posting::OccurrencePosting;
use crate::text::{TextPosition, TextRange, path_to_uri, uri_to_path};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The files that may carry a JSDoc reference to a declaration.
///
/// The shared member-candidate generation indexes both inline links and type
/// identifiers. A missing posting generation or incomplete documentation state
/// takes the exact table scan; a complete generation can answer an empty set.
/// The documentation model still parses each selected file and resolves the
/// link, so candidates remain a superset rather than a second symbol truth.
fn scan_documentation_candidates(
    snapshot: &AnalysisSnapshot,
    name: &str,
    declaring: &Path,
) -> Vec<PathBuf> {
    let mut candidates = match snapshot.documentation_link_candidate_paths(name) {
        Some(paths) => paths,
        None => {
            crate::features::navigation::record_documentation_exact_fallback();
            exact_documentation_candidates(snapshot, name, declaring)
        }
    };
    candidates.retain(|path| !snapshot.sdk.is_other_declaration_tree(path, declaring));
    candidates.sort_by_key(|path| path_key(path));
    candidates.dedup_by(|left, right| path_key(left) == path_key(right));
    candidates
}

fn exact_documentation_candidates(
    snapshot: &AnalysisSnapshot,
    name: &str,
    declaring: &Path,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for path in snapshot.known_paths() {
        if snapshot.cancelled() {
            break;
        }
        if snapshot.sdk.is_other_declaration_tree(&path, declaring) {
            continue;
        }
        let Some(text) = snapshot.text_for_path(&path) else {
            continue;
        };
        crate::features::navigation::record_exact_fallback_file(text.len());
        if crate::analysis::member_candidates::text_mentions_identifier(&text, name) {
            candidates.push(path);
        }
    }
    candidates
}

/// What the references gate proved about one request (see the module docs).
///
/// The state owner reads it before the answer's snapshot is captured: a
/// `Local`/`StaticSpecifier` request skips the startup import surface wait and
/// the member-candidate preparation, and a `Local` request additionally skips
/// the project-table step. Every other value keeps the historical behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferencesGate {
    /// The anchor's symbol is provably in-document: no project preparation.
    Local,
    /// The caret is on a static specifier of a published project source file:
    /// no import-surface or member-candidate preparation.
    StaticSpecifier,
    /// The caret is on an expression-position dynamic import literal whose
    /// resolver established a published project source target: the same skip as
    /// [`Self::StaticSpecifier`], under its own trace class.
    DynamicSpecifier,
    /// The request names an exact declaration or intrinsic identity whose
    /// complete answer is already resident for this semantic input view.
    ExactCache,
    /// Nothing was proven: keep the historical preparation and waits.
    Project,
}

impl ReferencesGate {
    /// Whether this gate skips the startup import surface and member
    /// candidates. `false` means the historical preparation runs unchanged.
    pub fn skips_project_preparation(self) -> bool {
        matches!(
            self,
            ReferencesGate::Local
                | ReferencesGate::StaticSpecifier
                | ReferencesGate::DynamicSpecifier
                | ReferencesGate::ExactCache
        )
    }

    /// Whether the project table step still runs (the reverse-edge answer is
    /// complete only over the published table).
    pub fn needs_project_table(self) -> bool {
        !matches!(self, ReferencesGate::Local | ReferencesGate::ExactCache)
    }

    /// The stable trace spelling, recorded with the request's stage records.
    pub fn trace_name(self) -> &'static str {
        match self {
            ReferencesGate::Local => "local",
            ReferencesGate::StaticSpecifier => "static-specifier",
            ReferencesGate::DynamicSpecifier => "dynamic-specifier",
            ReferencesGate::ExactCache => "exact-cache",
            ReferencesGate::Project => "project",
        }
    }
}

/// The declaration space in which one intrinsic spelling names its built-in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IntrinsicKind {
    Type,
    TypeOrValue,
}

impl IntrinsicKind {
    fn of(name: &str) -> Option<IntrinsicKind> {
        match name {
            "any" | "unknown" | "never" | "void" | "object" | "string" | "number" | "boolean"
            | "bigint" | "symbol" => Some(IntrinsicKind::Type),
            "undefined" | "null" | "true" | "false" => Some(IntrinsicKind::TypeOrValue),
            _ => None,
        }
    }

    fn admits(self, namespace: Namespace) -> bool {
        self == IntrinsicKind::TypeOrValue || namespace == Namespace::Type
    }
}

struct IntrinsicQuery {
    name: String,
}

fn intrinsic_query(
    context: &RequestContext<'_>,
    file: &crate::analysis::module_graph::LoadedModule,
    position: lsp_types::Position,
) -> Option<IntrinsicQuery> {
    let word = context.caret(&file.document, position).word()?;
    let kind = IntrinsicKind::of(&word.text)?;
    let snapshot = context.snapshot();
    let parsed = snapshot
        .file_id_for_path(&file.path)
        .and_then(|file_id| snapshot.parse_id(file_id))?;
    intrinsic_occurrence(file, &parsed, &word.text, kind, word.range)
        .then_some(IntrinsicQuery { name: word.text })
}

fn intrinsic_occurrence(
    file: &crate::analysis::module_graph::LoadedModule,
    parsed: &crate::analysis::query::ParsedFile,
    name: &str,
    kind: IntrinsicKind,
    range: TextRange,
) -> bool {
    let namespace = file.namespaces.namespace_at(range.start());
    kind.admits(namespace)
        && role_at(&parsed.output.green, &file.namespaces, range) == SyntaxRole::Reference
        && !intrinsic_is_shadowed(file, name, range, namespace)
}

/// A user binding of an intrinsic spelling owns that occurrence. The parser's
/// role excludes declaration tokens and members; this check excludes the reads
/// that resolve to a same-named visible declaration or import.
fn intrinsic_is_shadowed(
    file: &crate::analysis::module_graph::LoadedModule,
    name: &str,
    range: TextRange,
    namespace: Namespace,
) -> bool {
    if file.tree.import_binding(name).is_some() {
        return true;
    }
    scope_chain(&file.scope, range.start())
        .into_iter()
        .any(|scope| {
            scope.symbols_at(range.start()).any(|symbol| {
                symbol.name == name
                    && symbol.kind != SymbolKind::Import
                    && symbol.kind.accepts(namespace)
            })
        })
}

fn intrinsic_references(
    context: &RequestContext<'_>,
    uri: &str,
    position: lsp_types::Position,
) -> Option<Vec<lsp_types::Location>> {
    let graph = context.graph();
    let file = graph.load_uri(uri)?;
    let query = intrinsic_query(context, &file, position)?;
    let snapshot = context.snapshot();
    if let Some(rows) = snapshot.cached_intrinsic_references(&query.name) {
        return Some(cached_reference_locations(snapshot, &rows, true));
    }

    let Some(candidates) = intrinsic_candidate_paths(snapshot, &query.name) else {
        return Some(Vec::new());
    };
    let kind = IntrinsicKind::of(&query.name).expect("the query classified its intrinsic");
    let mut locations = Vec::new();
    for path in candidates {
        if snapshot.cancelled() {
            return Some(Vec::new());
        }
        let Some(file_id) = snapshot.file_id_for_path(&path) else {
            continue;
        };
        let Some(parsed) = snapshot.parse_id(file_id) else {
            continue;
        };
        let Some(module) = graph.load(&path) else {
            continue;
        };
        snapshot.record_member_query_text(parsed.text.len());
        snapshot.record_member_query_lex(parsed.text.len());
        for_each_named_reference(
            &parsed.output.green,
            &module.namespaces,
            &query.name,
            |range| {
                if intrinsic_occurrence(&module, &parsed, &query.name, kind, range) {
                    locations.push(to_lsp_location(&module.document, &module.uri, range));
                }
            },
        );
    }
    if snapshot.cancelled() {
        return Some(Vec::new());
    }
    let locations = deduplicate_locations(snapshot, locations);
    snapshot.cache_intrinsic_references(
        &query.name,
        locations
            .iter()
            .map(cached_reference_row)
            .collect::<Vec<_>>(),
    );
    Some(locations)
}

fn intrinsic_candidate_paths(snapshot: &AnalysisSnapshot, name: &str) -> Option<Vec<PathBuf>> {
    let indexed = snapshot.ambient_spelling_candidates(name);
    let mut candidates = match indexed {
        Some(paths) => paths,
        None => {
            crate::features::navigation::record_exact_fallback_scan();
            let mut paths = Vec::new();
            for path in snapshot.known_paths() {
                if snapshot.cancelled() {
                    return None;
                }
                let parsed = snapshot
                    .file_id_for_path(&path)
                    .and_then(|file_id| snapshot.parse_id(file_id));
                let Some(parsed) = parsed else {
                    // A known path with no readable source proves nothing about
                    // the spelling; skipping it must not erase the occurrences
                    // the other candidates can prove.
                    crate::features::navigation::record_exact_fallback_file(0);
                    continue;
                };
                crate::features::navigation::record_exact_fallback_file(parsed.text.len());
                if crate::analysis::member_candidates::text_mentions_identifier(&parsed.text, name)
                {
                    paths.push(path);
                }
            }
            paths
        }
    };
    candidates.sort_by_key(|path| path_key(path));
    candidates.dedup_by(|left, right| path_key(left) == path_key(right));
    Some(candidates)
}

fn cached_reference_row(location: &lsp_types::Location) -> CachedMemberReference {
    CachedMemberReference {
        uri: location.uri.as_str().to_owned(),
        start_line: location.range.start.line,
        start_character: location.range.start.character,
        end_line: location.range.end.line,
        end_character: location.range.end.character,
        declaration: false,
    }
}

/// [`textDocument/references`] for `uri`: locations of every use site that
/// resolves to the symbol at `position`, across the snapshot's file table, in
/// deterministic order (declaration first when requested, then by document
/// URI and source order). Empty when there is no identifier under
/// `position` or nothing resolvable.
pub fn references(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    include_declaration: bool,
) -> Vec<lsp_types::Location> {
    references_with_posting(snapshot, None, uri, position, include_declaration)
}

/// [`references`] with the session's persistent-generation posting.
///
/// The posting's key is the declaration identity the index rows already carry,
/// so the enumeration can narrow the files it reads without asking a second
/// symbol table. `None` (no generation, another snapshot, an uncovered
/// identity) keeps the historical whole-table answer; the posting can only ever
/// change *which files are loaded*, never which tokens are occurrences.
pub fn references_with_posting(
    snapshot: &AnalysisSnapshot,
    posting: Option<&OccurrencePosting>,
    uri: &str,
    position: lsp_types::Position,
    include_declaration: bool,
) -> Vec<lsp_types::Location> {
    // One request context: the anchor and the occurrence set come from the same
    // navigation core, whose single module graph this request owns.
    let context = RequestContext::with_posting(snapshot, posting);
    if let Some(locations) = specifier_references(&context, uri, position) {
        return deduplicate_locations(snapshot, locations);
    }
    if let Some(locations) = intrinsic_references(&context, uri, position) {
        return locations;
    }
    if context.navigation().package_header_at(uri, position) {
        return Vec::new();
    }
    let navigation = context.navigation();
    let Some(anchor) = navigation.anchor(uri, position) else {
        return statement_keyword_references(snapshot, posting, uri, position, include_declaration)
            .unwrap_or_default();
    };
    let member_identities = navigation.cacheable_reference_identities(&anchor);
    if let Some(identities) = &member_identities
        && let Some(rows) = snapshot.cached_member_references(identities)
    {
        return cached_reference_locations(snapshot, &rows, include_declaration);
    }
    let declaration_identity = navigation.anchor_declaration_identity(&anchor);
    let documentation_name = navigation.documentation_declaration_name(&anchor);
    // The occurrence set is in the navigation core's own coordinates; this is
    // the adapter edge that projects it (`R2-FEATURE-NAV-SPLIT`, task N3).
    let mut occurrences = if let Some(identities) = &member_identities
        && identities.len() > 1
    {
        navigation.occurrences_for_declarations(identities, true)
    } else if member_identities.is_some() {
        navigation.occurrences(&anchor, true)
    } else {
        navigation.occurrences(&anchor, include_declaration)
    };
    if let (Some(identity), Some(name)) =
        (declaration_identity.as_ref(), documentation_name.as_deref())
    {
        let documentation = documentation_occurrences(snapshot, identity, name);
        navigation.append_documentation_occurrences(
            &mut occurrences,
            documentation,
            include_declaration || member_identities.is_some(),
        );
    }
    let occurrences = navigation.reference_declaration_ranges(occurrences);
    if let Some(identities) = member_identities {
        let rows: Vec<CachedMemberReference> = occurrences
            .iter()
            .map(|occurrence| {
                let location = navigation.occurrence_location(occurrence);
                CachedMemberReference {
                    uri: location.uri.to_string(),
                    start_line: location.range.start.line,
                    start_character: location.range.start.character,
                    end_line: location.range.end.line,
                    end_character: location.range.end.character,
                    declaration: occurrence.role == Role::Declaration,
                }
            })
            .collect();
        let locations = cached_reference_locations(snapshot, &rows, include_declaration);
        snapshot.cache_member_references(&identities, rows);
        return locations;
    }
    let locations = navigation.occurrence_locations(&occurrences);
    deduplicate_locations(snapshot, locations)
}

fn location_identity(
    snapshot: &AnalysisSnapshot,
    location: &lsp_types::Location,
) -> (String, u32, u32, u32, u32) {
    let uri = if let Some(path) = uri_to_path(location.uri.as_str()) {
        path_to_uri(&snapshot.canonical_path(&path))
    } else {
        location.uri.to_string()
    };
    (
        uri,
        location.range.start.line,
        location.range.start.character,
        location.range.end.line,
        location.range.end.character,
    )
}

fn deduplicate_locations(
    snapshot: &AnalysisSnapshot,
    locations: Vec<lsp_types::Location>,
) -> Vec<lsp_types::Location> {
    let mut seen = std::collections::HashSet::new();
    locations
        .into_iter()
        .filter(|location| seen.insert(location_identity(snapshot, location)))
        .collect()
}

fn cached_reference_locations(
    snapshot: &AnalysisSnapshot,
    rows: &[CachedMemberReference],
    include_declaration: bool,
) -> Vec<lsp_types::Location> {
    let mut seen = std::collections::HashSet::new();
    let mut uris: HashMap<String, lsp_types::Uri> = HashMap::new();
    rows.iter()
        .filter(|row| include_declaration || !row.declaration)
        .map(|row| {
            let range = lsp_types::Range {
                start: lsp_types::Position {
                    line: row.start_line,
                    character: row.start_character,
                },
                end: lsp_types::Position {
                    line: row.end_line,
                    character: row.end_character,
                },
            };
            lsp_types::Location {
                uri: uris
                    .entry(row.uri.clone())
                    .or_insert_with(|| row.uri.parse().expect("snapshot URIs are valid"))
                    .clone(),
                range,
            }
        })
        .filter(|location| seen.insert(location_identity(snapshot, location)))
        .collect()
}

fn documentation_occurrences(
    snapshot: &AnalysisSnapshot,
    identity: &(PathBuf, TextRange),
    name: &str,
) -> Vec<Occurrence> {
    let target = (identity.0.as_path(), identity.1);
    let candidates = scan_documentation_candidates(snapshot, name, &identity.0);
    let identity = SymbolIdentity::Declaration {
        path: identity.0.clone(),
        name_range: identity.1,
    };
    crate::features::navigation::record_documentation_candidate_paths(candidates.len());
    let mut occurrences = Vec::new();
    for path in candidates {
        if snapshot.cancelled() {
            break;
        }
        crate::features::navigation::record_documentation_candidate_file();
        // The candidate is admitted because this file's documentation spells
        // the declaration's name; the projection resolves exactly those tags
        // instead of every unrelated tag in the file.
        let Some(documentation) = snapshot.documentation_occurrences_of(&path, name, Some(target))
        else {
            continue;
        };
        for entry in &documentation.links {
            if !entry.effective_comment
                || matches!(entry.link.target, DocLinkTarget::ModuleSymbol { .. })
            {
                continue;
            }
            let DocLinkOutcome::Resolved(declaration) = &entry.outcome else {
                continue;
            };
            if !declaration_matches(snapshot, &identity, declaration) {
                continue;
            }
            let Some(range) = entry.link.member_range.or(entry.link.symbol_range) else {
                continue;
            };
            // A qualified local target (`{@link camera.CameraInput}`) names the
            // declaration in its final segment; the vendor references answer
            // anchors that segment, not the whole dotted spelling.
            let range = if entry.link.member_range.is_some() {
                range
            } else {
                last_documentation_segment(snapshot, &path, range)
            };
            occurrences.push(Occurrence {
                uri: path_to_uri(&path),
                range,
                renamable: false,
                role: Role::Use,
                text: name.to_owned(),
                edit: EditShape::Plain,
            });
        }
        for entry in &documentation.types {
            if !entry.effective_comment || !entry.tag.projects_references() {
                continue;
            }
            let DocTypeOutcome::Resolved(declarations) = &entry.outcome else {
                continue;
            };
            if !declarations
                .iter()
                .any(|declaration| type_declaration_matches(snapshot, &identity, declaration))
            {
                continue;
            }
            let text = entry
                .identifier
                .path
                .rsplit('.')
                .next()
                .unwrap_or(name)
                .to_owned();
            occurrences.push(Occurrence {
                uri: path_to_uri(&path),
                range: entry.identifier.range,
                renamable: false,
                role: Role::Use,
                text,
                edit: EditShape::Plain,
            });
        }
    }
    occurrences
}

/// The final dotted segment of a documentation link's symbol span, when the
/// comment text carries one. A non-dotted span is returned unchanged.
fn last_documentation_segment(
    snapshot: &AnalysisSnapshot,
    path: &Path,
    range: crate::text::TextRange,
) -> crate::text::TextRange {
    let Some(text) = snapshot.text_for_path(path) else {
        return range;
    };
    let (start, end) = (usize::from(range.start()), usize::from(range.end()));
    let Some(raw) = text.get(start..end) else {
        return range;
    };
    let Some(dot) = raw.rfind('.') else {
        return range;
    };
    let Some(start) = u32::try_from(start + dot + 1).ok().map(Into::into) else {
        return range;
    };
    crate::text::TextRange::new(start, range.end())
}

fn declaration_matches(
    snapshot: &AnalysisSnapshot,
    identity: &SymbolIdentity,
    declaration: &DocLinkDecl,
) -> bool {
    matches!(
        identity,
        SymbolIdentity::Declaration { path, name_range }
            if same_canonical_path(snapshot, path, &declaration.module.path)
                && *name_range == declaration.name_range
    )
}

fn type_declaration_matches(
    snapshot: &AnalysisSnapshot,
    identity: &SymbolIdentity,
    declaration: &DocTypeDecl,
) -> bool {
    matches!(
        identity,
        SymbolIdentity::Declaration { path, name_range }
            if same_canonical_path(snapshot, path, &declaration.module.path)
                && *name_range == declaration.name_range
    )
}

fn same_canonical_path(snapshot: &AnalysisSnapshot, left: &Path, right: &Path) -> bool {
    snapshot.canonical_path(left) == snapshot.canonical_path(right)
}

/// The gate for one `textDocument/references` request (see the module docs).
///
/// Read-only over the captured snapshot: the queried document's published /
/// overlay text and the publisher's own module graph answer it, so the state
/// owner can decide *before* any preparation whether the request can skip it.
pub fn cold_gate(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> ReferencesGate {
    let context = RequestContext::new(snapshot);
    let graph = context.graph();
    let Some(file) = graph.load_uri(uri) else {
        return ReferencesGate::Project;
    };
    let offset = offset(&file.document, position);
    if let Some((specifier, range)) = module_specifier(&file, offset) {
        // A specifier the resolver selects to a published **project source
        // file** is the one provenance no SDK/package or member-candidate
        // preparation can change: which project files spell an edge to that
        // target is a fact of their own syntax and the resolver's path ladder.
        // An unresolved specifier stays in the historical class (a missing
        // publication may be the cause).
        return match graph.resolve_specifier(&file, specifier, range) {
            Some(target) if is_project_source_file(snapshot, &target) => {
                ReferencesGate::StaticSpecifier
            }
            _ => ReferencesGate::Project,
        };
    }
    match dynamic_import_at(graph, &file, offset) {
        DynamicImportAt::Resolved(target) if is_project_source_file(snapshot, &target) => {
            return ReferencesGate::DynamicSpecifier;
        }
        DynamicImportAt::Resolved(_) | DynamicImportAt::Unresolved => {
            // An SDK/package target or an unestablished dynamic edge keeps the
            // historical preparation: the dynamic extraction's completeness and
            // the import surface are exactly what may decide it.
            return ReferencesGate::Project;
        }
        DynamicImportAt::NotASpecifier => {}
    }
    if let Some(query) = intrinsic_query(&context, &file, position)
        && snapshot.cached_intrinsic_references(&query.name).is_some()
    {
        return ReferencesGate::ExactCache;
    }
    let navigation = context.navigation();
    let Some(anchor) = navigation.anchor(uri, position) else {
        return ReferencesGate::Project;
    };
    if navigation.anchor_is_provably_local(&anchor) {
        return ReferencesGate::Local;
    }
    if navigation
        .cacheable_reference_identities(&anchor)
        .is_some_and(|identities| snapshot.cached_member_references(&identities).is_some())
    {
        return ReferencesGate::ExactCache;
    }
    ReferencesGate::Project
}

/// The specifier target of a project **source** file: a published file under
/// one of the project's module source roots. Package entries and SDK
/// declarations are excluded — their import surface is exactly what the
/// startup preparation builds, so a specifier resolving there keeps the
/// historical wait.
fn is_project_source_file(snapshot: &AnalysisSnapshot, target: &Path) -> bool {
    snapshot
        .project
        .modules
        .iter()
        .any(|module| target.starts_with(&module.source_root))
        && snapshot
            .file_id_for_path(target)
            .is_some_and(|file_id| snapshot.parse_id(file_id).is_some())
}

/// The module-specifier answer for a caret inside one, or `None` when the
/// caret is not inside a specifier span (the symbol anchor then decides).
///
/// `Some` is a **decision**: an unresolved specifier answers `Some(empty)` and
/// never falls back to the symbol anchor, exactly as definition's
/// `ModuleSpecifierTarget::Unresolved` does.
fn specifier_references(
    context: &RequestContext<'_>,
    uri: &str,
    position: lsp_types::Position,
) -> Option<Vec<lsp_types::Location>> {
    let graph = context.graph();
    let file = graph.load_uri(uri)?;
    let offset = offset(&file.document, position);
    if let Some((specifier, range)) = module_specifier(&file, offset) {
        let target = graph
            .static_package_folder(&file, specifier)
            .and_then(|children| children.first().cloned())
            .or_else(|| graph.resolve_specifier(&file, specifier, range));
        let Some(target) = target else {
            return Some(Vec::new());
        };
        return Some(specifier_occurrences(context, &target));
    }
    match dynamic_import_at(graph, &file, offset) {
        DynamicImportAt::NotASpecifier => None,
        DynamicImportAt::Unresolved => Some(Vec::new()),
        DynamicImportAt::Resolved(target) => Some(specifier_occurrences(context, &target)),
    }
}

/// The statement keywords whose caret the server answers with the declaration
/// the statement introduces.
///
/// A caret on `import`/`from`/`export`/`const`/… is not on a symbol, so the
/// navigation core refuses it, while the product answers the binding the
/// statement declares: the fixed 1,000-point ledger holds 126 such carets and
/// 85 of them answer exactly the official set. Only an exact keyword spelling
/// is admitted, and the answer is the ordinary reference set of the name the
/// statement introduces, so a caret that names a symbol (or any other
/// position) is untouched.
const STATEMENT_KEYWORDS: &[&str] = &[
    "abstract",
    "async",
    "class",
    "const",
    "declare",
    "enum",
    "export",
    "from",
    "function",
    "import",
    "interface",
    "let",
    "namespace",
    "type",
    "var",
];

/// Reference locations for a caret on a declaration/import/export statement
/// keyword, or `None` when the caret is not such a keyword.
fn statement_keyword_references(
    snapshot: &AnalysisSnapshot,
    posting: Option<&OccurrencePosting>,
    uri: &str,
    position: lsp_types::Position,
    include_declaration: bool,
) -> Option<Vec<lsp_types::Location>> {
    let context = RequestContext::with_posting(snapshot, posting);
    let file = context.graph().load_uri(uri)?;
    let word = context.caret(&file.document, position).word()?;
    if !STATEMENT_KEYWORDS.contains(&word.text.as_str()) {
        return None;
    }
    let parsed = snapshot
        .file_id_for_path(&file.path)
        .and_then(|file_id| snapshot.parse_id(file_id))?;
    let caret = crate::features::caret::offset(&file.document, position);
    let target = statement_target(&parsed.output.green, &file.tree, caret, &word.text)?;
    // A specifier caret reads one byte into the string token, which is the
    // position the module-specifier reader resolves; a name caret is the
    // declaration's own name token.
    let target_offset = match target {
        StatementTarget::Name(offset) => offset,
        StatementTarget::Specifier(range) => range.start() + TextPosition::new(1),
    };
    let target_position =
        crate::features::lsp_projection::to_lsp_position(&file.document, target_offset);
    Some(references_with_posting(
        snapshot,
        posting,
        uri,
        target_position,
        include_declaration,
    ))
}

/// What the statement under a keyword caret introduces.
enum StatementTarget {
    /// A declaration or import binding name token.
    Name(TextPosition),
    /// A module specifier's string token, quotes included.
    Specifier(TextRange),
}

/// What the statement containing `caret` introduces under a keyword caret.
///
/// `from` names the clause's module specifier and a single-binding `import`
/// names its binding; every other keyword caret names the first identifier the
/// statement declares (`export class X`, `const X`, `async m()`). Each of the
/// three is the identity the product answers for that caret, and a shape it
/// answers with nothing (a multi-binding import) answers nothing here.
fn statement_target(
    green: &crate::syntax::GreenNode,
    tree: &crate::analysis::item_tree::ItemTree,
    caret: TextPosition,
    word: &str,
) -> Option<StatementTarget> {
    use crate::analysis::item_tree::{export_clause, import_clause};
    use crate::syntax::GreenElement;

    let mut start = TextPosition::new(0);
    let mut node = green.clone();
    loop {
        let mut descended = false;
        let mut offset = start;
        for child in node.children() {
            let end = offset + child.text_len();
            if let GreenElement::Node(inner) = child
                && TextRange::new(offset, end).contains(caret)
            {
                node = inner;
                start = offset;
                descended = true;
                break;
            }
            offset = end;
        }
        if !descended {
            break;
        }
    }
    match node.kind() {
        crate::syntax::SyntaxKind::ImportDeclaration => {
            let clause = import_clause(&node, start)?;
            let specifier = clause.specifier_range.map(StatementTarget::Specifier);
            if word == "from" {
                return specifier;
            }
            // A clause that binds one name answers that binding; an ambiguous
            // multi-binding clause answers nothing, which is what the product
            // does for the keyword caret.
            match clause.bindings.as_slice() {
                [binding] => Some(StatementTarget::Name(binding.binding_range.start())),
                [] => specifier,
                _ => None,
            }
        }
        crate::syntax::SyntaxKind::ExportDeclaration => export_clause(&node, start)
            .and_then(|clause| clause.specifier_range)
            .filter(|_| word == "from")
            .map(StatementTarget::Specifier)
            .or_else(|| first_identifier_after(&node, start, caret).map(StatementTarget::Name)),
        _ => first_identifier_after(&node, start, caret)
            .map(StatementTarget::Name)
            .or_else(|| {
                tree.items
                    .iter()
                    .find(|item| {
                        item.range.contains(caret)
                            && !item.name_range.is_empty()
                            && item.name_range.start() > caret
                    })
                    .map(|item| StatementTarget::Name(item.name_range.start()))
            }),
    }
}

/// The first non-keyword identifier token that starts after `caret` inside
/// `node` — the name a declaration statement introduces.
fn first_identifier_after(
    node: &crate::syntax::GreenNode,
    start: TextPosition,
    caret: TextPosition,
) -> Option<TextPosition> {
    use crate::syntax::{GreenElement, SyntaxKind, TokenKind};
    let mut offset = start;
    for child in node.children() {
        match child {
            GreenElement::Token(token) => {
                let end = offset + token.text_len();
                if offset > caret
                    && matches!(token.kind(), SyntaxKind::Token(TokenKind::Ident))
                    && !crate::syntax::keyword::reserved_word(token.text())
                {
                    return Some(offset);
                }
                offset = end;
            }
            GreenElement::Node(inner) => {
                if let Some(found) = first_identifier_after(&inner, offset, caret) {
                    return Some(found);
                }
                offset += inner.text_len();
            }
        }
    }
    None
}

/// What a caret inside an expression-position dynamic import literal names.
enum DynamicImportAt {
    /// The caret is not inside a dynamic import literal: the symbol anchor (or
    /// the static-clause reader) decides.
    NotASpecifier,
    /// The caret is inside a literal whose resolution the resolver did **not**
    /// establish (a non-literal argument is [`Self::NotASpecifier`]).
    Unresolved,
    /// The caret is inside a literal whose target the resolver established.
    Resolved(PathBuf),
}

/// The dynamic import edge containing `offset`, from the graph's own extractor.
///
/// A caret at the literal's right boundary names the specifier (the position
/// `dynamic_import_anchor` already accepts), so containment includes the end.
fn dynamic_import_at(
    graph: &ModuleGraph<'_>,
    file: &LoadedModule,
    offset: crate::text::TextPosition,
) -> DynamicImportAt {
    let Some(edges) = graph.dynamic_imports_of(&file.path) else {
        return DynamicImportAt::NotASpecifier;
    };
    let Some(edge) = edges.iter().find(|edge| {
        edge.specifier_range
            .is_some_and(|range| range.start() <= offset && offset <= range.end())
    }) else {
        return DynamicImportAt::NotASpecifier;
    };
    match &edge.resolution {
        DynamicImportResolution::Resolved(target) => DynamicImportAt::Resolved(target.clone()),
        DynamicImportResolution::NonLiteral
        | DynamicImportResolution::NotFound
        | DynamicImportResolution::Unestablished => DynamicImportAt::Unresolved,
    }
}

/// Every specifier occurrence whose edge resolves to `target`, across the
/// snapshot's file table, ordered by document URI and source offset.
///
/// The parser's outline and dynamic-import facts supply borrowed specifiers.
/// Only files with an edge to `target` need a full module load for exact spans.
fn specifier_occurrences(context: &RequestContext<'_>, target: &Path) -> Vec<lsp_types::Location> {
    let graph = context.graph();
    let snapshot = context.snapshot();
    let mut locations = Vec::new();
    let mut seen: Vec<(PathBuf, TextRange)> = Vec::new();
    let target_key = path_key(target);
    let candidates = snapshot.specifier_reference_candidates(&target_key, || {
        snapshot
            .known_paths()
            .into_iter()
            .take_while(|_| !snapshot.cancelled())
            .filter(|path| imports_target(snapshot, graph, path, &target_key))
            .collect()
    });
    for path in candidates.iter() {
        let Some(file) = graph.load(path) else {
            continue;
        };
        collect_specifier_spans(graph, &file, target, &mut locations, &mut seen);
    }
    locations.sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));
    locations
}

/// Whether `specifier` names `target`, including a package folder whose
/// selected children contain it.
fn specifier_resolves_to(
    graph: &ModuleGraph<'_>,
    file: &LoadedModule,
    specifier: &str,
    range: TextRange,
    target: &Path,
) -> bool {
    graph
        .static_package_folder(file, specifier)
        .is_some_and(|children| {
            children
                .iter()
                .any(|child| path_key(child) == path_key(target))
        })
        || graph
            .resolve_specifier(file, specifier, range)
            .is_some_and(|resolved| path_key(&resolved) == path_key(target))
}

/// Whether `path` names any module specifier that resolves to `target`.
///
/// Read the same frozen parse as a graph load. The parsed module already
/// holds both specifier families, so no import bindings or owned list are built.
fn imports_target(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    path: &Path,
    target: &Path,
) -> bool {
    // A static or dynamic edge needs a literal import/export keyword.
    // Comments and string contents can admit extra candidates; the parse
    // remains authoritative for their exclusion.
    if snapshot
        .text_for_path(path)
        .is_some_and(|text| !text.contains("import") && !text.contains("export"))
    {
        return false;
    }
    let Some(parsed) = snapshot
        .file_id_for_path(path)
        .and_then(|id| snapshot.parse_id(id))
    else {
        return false;
    };
    named_specifiers(&parsed.output)
        .any(|specifier| graph.specifier_targets(path, specifier, target))
}

/// The specifier spans of one loaded file whose edge resolves to `target`:
/// source-order import clauses, re-export clauses and established dynamic
/// imports.
fn collect_specifier_spans(
    graph: &ModuleGraph<'_>,
    file: &LoadedModule,
    target: &Path,
    locations: &mut Vec<lsp_types::Location>,
    seen: &mut Vec<(PathBuf, TextRange)>,
) {
    let mut push = |range: TextRange| {
        let key = (file.path.clone(), range);
        if seen.contains(&key) {
            return;
        }
        seen.push(key);
        if let Some(content) = specifier_content_range(&file.document, range) {
            locations.push(to_lsp_location(&file.document, &file.uri, content));
        }
    };
    for clause in &file.tree.import_clauses {
        let Some(range) = clause.specifier_range else {
            continue;
        };
        if specifier_resolves_to(graph, file, &clause.specifier, range, target) {
            push(range);
        }
    }
    for clause in &file.tree.export_clauses {
        let Some(range) = clause.specifier_range else {
            continue;
        };
        if specifier_resolves_to(graph, file, &clause.specifier, range, target) {
            push(range);
        }
    }
    if let Some(edges) = graph.dynamic_imports_of(&file.path) {
        for edge in edges {
            let Some(range) = edge.specifier_range else {
                continue;
            };
            if let DynamicImportResolution::Resolved(resolved) = &edge.resolution
                && path_key(resolved) == path_key(target)
            {
                push(range);
            }
        }
    }
}

/// The content span of a specifier string token: the documented protocol range
/// excludes the quoting delimiters (the observed server answers
/// `start..end` inside the quotes). A token that is not a quoted string keeps
/// its own span.
fn specifier_content_range(
    document: &crate::text::Document,
    range: TextRange,
) -> Option<TextRange> {
    let text = document.text();
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    let bytes = text.as_bytes();
    let quoted = end.saturating_sub(start) >= 2
        && matches!(bytes.get(start), Some(b'"' | b'\''))
        && matches!(bytes.get(end - 1), Some(b'"' | b'\''));
    if !quoted {
        return Some(range);
    }
    Some(TextRange::new(
        crate::text::TextPosition::new((start + 1) as u32),
        crate::text::TextPosition::new((end - 1) as u32),
    ))
}
