//! The occurrence scan: every token of the file table whose use-site binding
//! resolves to the anchor's symbol.
//!
//! [`Navigation::occurrences`] is the entry; it dispatches on the anchor's
//! identity into [`Navigation::declaration_occurrences`] (the declaring file's
//! token scan plus every importer binding and re-export — a re-export
//! contributes its imported-name token, the exported alias it publishes, and
//! the alias reached through a whole-module target),
//! [`Navigation::binding_occurrences`] (an unresolved import binding's local
//! set) and [`Navigation::scan_file`] (one file's tokens, classified through
//! the spelling axis). A **whole-module** target is one identity per module and
//! is carved by the alias name its anchor spells it by, so a neighbouring
//! alias of the same module is another symbol rather than a second spelling.
//! [`Navigation::first_unprovable_member_use`] is the
//! fail-closed probe the rename gate consumes: a same-named access in another
//! file this layer cannot resolve to the member's body.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`declaration_lookup`](super::declaration_lookup),
//! [`spelling`](super::spelling), [`anchor`](super::anchor),
//! [`rename_set`](super::rename_set), [`qualified`](super::qualified) for the
//! cross-file qualified/exported-alias spellings the enumeration adds, and
//! [`importers`](super::importers) for what one importer binding contributes.

mod declaration;

use super::{
    Anchor, AnchorTarget, EditShape, Navigation, Occurrence, OccurrenceScope, RenameMode, Role,
    SymbolIdentity,
    containers::{container_member, containers, module_scope_identity, type_bodies},
    declaration_lookup::{declaring_name, member_declaration},
    record_ambient_only_clause_skip, record_clause_posting_hit, record_clause_posting_miss,
    record_clause_residue_file, record_exact_fallback_file, record_exact_fallback_scan,
    record_qualified_alias_scan, record_scoped_clause_candidate, record_scoped_clause_file,
    record_scoped_fallback_scan,
    tokens::{token_index_at, token_text},
};
use crate::analysis::imports::catalog::DeclarationSite;
use crate::analysis::item_tree::ExportSource;
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::scope::binding_at;
use crate::base_db::path_key;
use crate::text::{TextPosition, TextRange};
use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

/// The `default` keyword of the single-line export assignment whose row starts
/// on `declaration`'s line, when that row publishes a bare identifier (or an
/// `identifier as identifier` alias).
///
/// A named `export default class C` anchors its row at the class name and
/// writes that token, so the expression-shape guard keeps it unchanged.
fn default_publication_keyword(file: &LoadedModule, declaration: TextRange) -> Option<TextRange> {
    let text = file.document.text();
    let declaration_start = usize::from(declaration.start());
    // A project `export default Name;` keeps the class/function name as the
    // published identity; only a declaration file's module default (or the
    // nameless expression row) publishes the fixed `default` keyword.
    let declaration_file = {
        let path = file.path.to_string_lossy();
        path.ends_with(".d.ts") || path.ends_with(".d.ets")
    };
    for entry in &file.tree.exports {
        if entry.exported != "default" {
            continue;
        }
        // A project `export default Name;` keeps the declared name as the
        // anchor; only an `as` alias publishes the fixed `default` in a
        // project, and a declaration file's module default always does.
        let alias = line_after_default(text, entry.exported_range)
            .is_some_and(|tail| tail.split_whitespace().nth(1) == Some("as"));
        if !declaration_file && !alias {
            continue;
        }
        let position = usize::from(entry.exported_range.start());
        let line_start = text
            .get(..position)?
            .rfind('\n')
            .map_or(0, |offset| offset + 1);
        let line_end = text
            .get(position..)?
            .find('\n')
            .map_or(text.len(), |offset| position + offset);
        let line = text.get(line_start..line_end)?;
        // Single-line export assignment only: `export default class C { … }`
        // writes its own name token and must keep it.
        if !line.trim_start().starts_with("export default") || !line.contains(';') {
            continue;
        }
        let Some(offset) = line.find("default") else {
            continue;
        };
        let expression = line[offset + "default".len()..]
            .trim()
            .trim_end_matches(';')
            .trim();
        if !is_default_expression(expression) {
            continue;
        }
        // Only the published expression (the value before `as`) moves to the
        // keyword; an `as` alias is a separate declaration occurrence.
        let value = expression.split_whitespace().next()?;
        // The expression begins after `default`; `find` skips the separating
        // whitespace and lands on the published value itself.
        let after_default = &line[offset + "default".len()..];
        let value_start = line_start + offset + "default".len() + after_default.find(value)?;
        let value_end = value_start + value.len();
        let anchors_expression = declaration.is_empty()
            || (declaration_start >= value_start && declaration_start < value_end);
        if !anchors_expression {
            continue;
        }
        let start = u32::try_from(line_start + offset).ok()?;
        let end = start.checked_add(u32::try_from("default".len()).ok()?)?;
        return Some(TextRange::new(
            TextPosition::new(start),
            TextPosition::new(end),
        ));
    }
    None
}

/// The text after `default` on the row's line, or `None` when the row does not
/// sit on a single-line export assignment.
fn line_after_default(text: &str, exported: TextRange) -> Option<&str> {
    let position = usize::from(exported.start());
    let line_start = text
        .get(..position)?
        .rfind('\n')
        .map_or(0, |offset| offset + 1);
    let line_end = text
        .get(position..)?
        .find('\n')
        .map_or(text.len(), |offset| position + offset);
    let line = text.get(line_start..line_end)?;
    let offset = line.find("default")?;
    Some(&line[offset + "default".len()..])
}

/// Whether an `export default` tail is the two shapes whose publication this
/// projection re-anchors: one identifier, or `identifier as identifier`. A
/// class/function declaration (or a dotted expression) writes its own name
/// token and keeps it.
fn is_default_expression(expression: &str) -> bool {
    let mut words = expression.split_whitespace();
    match (words.next(), words.next(), words.next()) {
        (Some(name), None, _) => is_identifier(name),
        (Some(name), Some("as"), Some(alias)) => is_identifier(name) && is_identifier(alias),
        _ => false,
    }
}

fn is_identifier(text: &str) -> bool {
    let mut characters = text.chars();
    characters
        .next()
        .is_some_and(|first| first.is_alphabetic() || matches!(first, '_' | '$'))
        && characters.all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
}

impl<'a> Navigation<'a> {
    /// The occurrences of a **known declaration identity**, across the snapshot
    /// file table. This is the same enumeration [`Self::occurrences`] starts
    /// from once its anchor has proved an identity, so call hierarchy reuses
    /// the one reverse query instead of scanning tokens of its own.
    ///
    /// An identity no anchor can name (an unresolved binding, a whole-module
    /// target) has no declaration occurrence and answers empty.
    pub(crate) fn identity_occurrences(
        &self,
        path: &std::path::Path,
        name_range: TextRange,
    ) -> Vec<Occurrence> {
        let mut occurrences = self.declaration_occurrences(
            &SymbolIdentity::Declaration {
                path: path.to_path_buf(),
                name_range,
            },
            OccurrenceScope::Table,
            None,
        );
        Self::order_occurrences(&mut occurrences, true);
        occurrences
    }

    /// Every identifier occurrence whose use-site binding resolves to the
    /// anchor's symbol, across the snapshot's file table. Declaration first
    /// (when requested), then occurrences by document URI and source order.
    ///
    /// The answer is in the crate's own coordinates — `(uri, byte range)` — and
    /// carries no protocol type: the feature layer projects it into
    /// `lsp_types::Location`s at the adapter edge
    /// ([`crate::features::lsp_projection`]).
    ///
    /// This is the **complete** reverse query
    /// ([`OccurrenceScope::Table`]): the one `references` and `rename` need,
    /// because an importer in a closed published file is still a use site. A
    /// feature that needs less asks for less — [`Self::occurrences_in`] and
    /// [`Self::declarations`] exist so that a declaration-only jump or an
    /// in-file highlight does not pay for it.
    pub(crate) fn occurrences(
        &self,
        anchor: &Anchor,
        include_declaration: bool,
    ) -> Vec<Occurrence> {
        self.occurrences_in(anchor, include_declaration, OccurrenceScope::Table)
    }

    pub(crate) fn occurrences_for_declarations(
        &self,
        identities: &[(std::path::PathBuf, TextRange)],
        include_declaration: bool,
    ) -> Vec<Occurrence> {
        let mut occurrences = Vec::new();
        for (path, name_range) in identities {
            occurrences.extend(self.declaration_occurrences(
                &SymbolIdentity::Declaration {
                    path: path.clone(),
                    name_range: *name_range,
                },
                OccurrenceScope::Table,
                None,
            ));
        }
        Self::order_occurrences(&mut occurrences, include_declaration);
        occurrences
    }

    /// [`Self::occurrences`] over an explicit file **scope**.
    ///
    /// The scope decides which files the enumeration may read; it never decides
    /// which token is an occurrence — every candidate is classified by the same
    /// anchor and identity predicates in either scope. The anchor's identity is
    /// still resolved across files under both scopes (an import binding, a
    /// re-export chain, an SDK ambient declaration), because a token in a file
    /// is only an occurrence once the two are the same symbol.
    ///
    /// `references` and `rename` keep [`OccurrenceScope::Table`], whose
    /// completeness their answers depend on. `documentHighlight` passes its own
    /// document's path, so it pays for the identity resolution its anchor already
    /// needed and for its own document's tokens, never for a scan of the project.
    pub(crate) fn occurrences_in(
        &self,
        anchor: &Anchor,
        include_declaration: bool,
        scope: OccurrenceScope<'_>,
    ) -> Vec<Occurrence> {
        if anchor.identifier.text == "this"
            && let AnchorTarget::Local { name_range, .. } = &anchor.target
        {
            let mut occurrences = self.this_occurrences(&anchor.file, *name_range, scope);
            Self::order_occurrences(&mut occurrences, include_declaration);
            return occurrences;
        }
        // A **union member** anchor names one member per constituent
        // (`function make(): Box | Other; make().run()`): the answer is the
        // union of their occurrence sets, so a rename rewrites every
        // constituent rather than a partial edit of the first
        // (`R0-MEMBER-RECEIVER-UNION-CARET`). Every other anchor has one
        // identity and keeps the historical answer.
        let mut occurrences = match anchor.union_members.is_empty() {
            true => {
                let identity = self.identity(anchor);
                match &identity {
                    SymbolIdentity::Declaration { .. } => {
                        // A whole-module target is one identity per **module**,
                        // reached under one name per binding; the name the anchor
                        // spells it by is part of the question, so the
                        // enumeration is told which name to answer for.
                        // Every other declaration answers `None`: its aliases are
                        // all the same symbol.
                        let module_alias = self.module_alias_of_anchor(anchor);
                        self.declaration_occurrences(&identity, scope, module_alias.as_deref())
                    }
                    SymbolIdentity::Binding { specifier, binding } => {
                        self.binding_occurrences(anchor, specifier, binding)
                    }
                }
            }
            false => {
                let mut all = Vec::new();
                for (path, name_range) in &anchor.union_members {
                    // A union constituent is a **type-body member**, never a
                    // whole-module target, so no name carves it.
                    all.extend(self.declaration_occurrences(
                        &SymbolIdentity::Declaration {
                            path: path.clone(),
                            name_range: *name_range,
                        },
                        scope,
                        None,
                    ));
                }
                all
            }
        };
        Self::order_occurrences(&mut occurrences, include_declaration);
        occurrences
    }

    /// The **declaration set** of the anchor's symbol: one occurrence per
    /// declaration of a merged declaration group (a same-scope `function`
    /// overload group's signatures and implementation, a `var` merge, a
    /// multi-declaration member group), exactly one for a symbol that stands
    /// alone, every union constituent's declarations, or — for an unresolved
    /// import binding — its own in-file binding token.
    ///
    /// This is the query `definition` answers with. It never enumerates a
    /// use site, so a declaration-only jump cannot pay for a project-wide scan
    /// whose result the protocol projection would then filter away. The rules
    /// that decide *which* tokens are declarations are not re-implemented here:
    /// the walk is [`Self::declaration_group`], the very same group walk the
    /// complete query starts from, and the order is
    /// [`Self::order_occurrences`], so the answer is exactly the declaration
    /// role of [`Self::occurrences`] for every anchor.
    pub(crate) fn declarations(&self, anchor: &Anchor) -> Vec<Occurrence> {
        let mut declarations = match anchor.union_members.is_empty() {
            true => {
                let identity = self.identity(anchor);
                match &identity {
                    SymbolIdentity::Declaration { path, name_range } => {
                        self.declaration_group(path, *name_range)
                    }
                    // An unresolved import binding declares nothing outside its
                    // own clause: its declaration is the binding token, and the
                    // rest of its occurrence set is that binding's use sites,
                    // which a declaration-only query must not collect.
                    SymbolIdentity::Binding { specifier, binding } => self
                        .binding_occurrences(anchor, specifier, binding)
                        .into_iter()
                        .filter(|occurrence| occurrence.role == Role::Declaration)
                        .collect(),
                }
            }
            false => {
                let mut all = Vec::new();
                for (path, name_range) in &anchor.union_members {
                    all.extend(self.declaration_group(path, *name_range));
                }
                all
            }
        };
        // `include_declaration` is `true`: this set **is** the declaration role,
        // and the pipeline's role flags are what order it declaration-first and
        // deduplicate it against the group walk.
        Self::order_occurrences(&mut declarations, true);
        declarations
    }

    /// The declaration locations `textDocument/definition` reports for
    /// `anchor`.
    ///
    /// This is the definition-specific projection of [`Self::declarations`].
    /// It keeps declarations, references and rename on one identity while
    /// applying the two definition-only distinctions the language server's
    /// target model exposes:
    ///
    /// * a use imported through a barrel answers the importing binding,
    ///   because the barrel hop is part of the declaration the editor follows;
    ///   a direct import still answers the target module's declaration;
    /// * a typed shorthand property key names both the local value it reads and
    ///   the contextual type member whose name it spells.
    pub(crate) fn definition_declarations(&self, anchor: &Anchor) -> Vec<Occurrence> {
        if let Some(binding) = self.definition_binding(anchor) {
            return vec![binding];
        }
        if let Some(mut declarations) = self.definition_shorthand(anchor) {
            Self::order_occurrences(&mut declarations, true);
            return declarations;
        }
        if let Some(mut declarations) = self.definition_ambient_group(anchor) {
            Self::order_occurrences(&mut declarations, true);
            return declarations;
        }
        self.declarations(anchor)
    }

    /// Every declaration merged under an ambient name, when the anchor resolved
    /// to one of those sites. The ambient index intentionally keeps different
    /// declaration kinds (`interface Object` and `declare var Object`) as one
    /// semantic group, so definition must expose the same group.
    fn definition_ambient_group(&self, anchor: &Anchor) -> Option<Vec<Occurrence>> {
        let AnchorTarget::Local { path, name_range } = &anchor.target else {
            return None;
        };
        let declarations = self.graph.resolve_ambient_group(&anchor.identifier.text);
        if !declarations
            .iter()
            .any(|declaration| declaration.path == *path && declaration.name_range == *name_range)
        {
            return None;
        }
        Some(
            declarations
                .into_iter()
                .map(|declaration| Occurrence {
                    uri: declaration.uri,
                    range: declaration.name_range,
                    role: Role::Declaration,
                    renamable: true,
                    text: String::new(),
                    edit: EditShape::Plain,
                })
                .collect(),
        )
    }

    /// The local import binding a use site names when the import resolves
    /// through a barrel. `None` when the import is direct, unresolved, a
    /// whole-module target, or the caret is on either token of the import
    /// clause itself.
    fn definition_binding(&self, anchor: &Anchor) -> Option<Occurrence> {
        let AnchorTarget::Imported {
            binding,
            resolved: Some(resolved),
            on_imported_name: false,
        } = &anchor.target
        else {
            return None;
        };
        if anchor.identifier.range == binding.binding_range
            || anchor.identifier.range == binding.imported_name_range()
            || resolved.module_target
        {
            return None;
        }
        // A package-folder import publishes a module union, so there is no
        // single local barrel hop to stop at; the resolved declaration is the
        // answer.
        if self
            .graph
            .static_package_folder(&anchor.file, &binding.specifier)
            .is_some()
        {
            return None;
        }
        let immediate = self.graph.resolve_specifier(
            &anchor.file,
            &binding.specifier,
            binding.binding_range,
        )?;
        // A package entry may itself be a declaration barrel. The reference
        // Definition answer follows that package-owned barrel to the exported
        // declaration, unlike a project-relative barrel where the local import
        // binding remains the editor-visible hop.
        if self.graph.package_owner(&immediate).is_some() {
            return None;
        }
        (path_key(&immediate) != path_key(&resolved.path)).then(|| Occurrence {
            uri: anchor.file.uri.clone(),
            range: binding.binding_range,
            role: Role::Declaration,
            renamable: true,
            text: String::new(),
            edit: EditShape::Plain,
        })
    }

    /// The two declarations a typed shorthand property names: its local value
    /// and the contextual member supplied by the literal's written type. An
    /// untyped shorthand still answers its local value, unlike the
    /// object-property symbol alone.
    fn definition_shorthand(&self, anchor: &Anchor) -> Option<Vec<Occurrence>> {
        let tokens = self.tokens(&anchor.file);
        let index = token_index_at(&tokens, anchor.identifier.range.start())
            .filter(|index| tokens[*index].range == anchor.identifier.range)?;
        let name = &anchor.identifier.text;
        if !self.local_shorthand(&anchor.file, &tokens, index, name) {
            return None;
        }
        let Some(AnchorTarget::Local { path, name_range }) =
            self.resolve_bare(&anchor.file, name, anchor.identifier.range.start())
        else {
            return None;
        };
        if path_key(&path) != path_key(&anchor.file.path) {
            return None;
        }
        let mut declarations = self.declaration_group(&path, name_range);
        if let crate::features::navigation::CallContextualKeyMemberResult::Unique(member) = self
            .call_contextual_object_key_member(
                &anchor.file,
                &tokens,
                index,
                name,
                crate::features::navigation::UnionNarrowing::ByValue,
            )
        {
            declarations.extend(self.declaration_group(
                &member.member.declaration.module.path,
                member.member.declaration.name_range,
            ));
        }
        Some(declarations)
    }

    /// The one ordering pipeline of an occurrence set: deduplicate by
    /// `(document, span)`, order declaration-first and by document URI and
    /// source order within each document, then drop the declaration role when
    /// the caller asked not to see it.
    ///
    /// Every entry above funnels through it, so the set `definition` reports is
    /// the same prefix of the set `references` reports, in the same order, for
    /// the same caret.
    pub(super) fn order_occurrences(occurrences: &mut Vec<Occurrence>, include_declaration: bool) {
        // Deterministic order: deduplicate the collection by (document,
        // span) first, then order declaration-first and by document URI and
        // source order within each document.
        occurrences.sort_by_key(|occurrence| (occurrence.uri.clone(), occurrence.range.start()));
        occurrences.dedup_by(|a, b| a.uri == b.uri && a.range == b.range);
        occurrences.sort_by_key(|occurrence| occurrence.role != Role::Declaration);
        if !include_declaration {
            occurrences.retain(|occurrence| occurrence.role != Role::Declaration);
        }
    }

    /// The candidate paths a scan of `scope` may read: the whole file table
    /// (`known_paths`: the published inputs plus the open documents), or the one
    /// document the scope names.
    pub(super) fn scope_paths(&self, scope: OccurrenceScope<'_>) -> Vec<PathBuf> {
        match scope {
            OccurrenceScope::Table => self.snapshot.known_paths(),
            OccurrenceScope::Document(document) => vec![document.to_path_buf()],
        }
    }

    /// Whether `path` is inside `scope`.
    ///
    /// The document comparison is on **path keys** — the same document-identity
    /// rule the overlay index has always used — so a document opened under a
    /// non-canonical spelling is still its own document and still highlights its
    /// own occurrences.
    pub(super) fn scope_admits(scope: OccurrenceScope<'_>, path: &std::path::Path) -> bool {
        match scope {
            OccurrenceScope::Table => true,
            OccurrenceScope::Document(document) => path_key(path) == path_key(document),
        }
    }

    /// The occurrences [`rename`](super::rename) rewrites for the anchor:
    /// the [`RenameMode::FullChain`] set (every renamable occurrence) or
    /// the [`RenameMode::LocalAlias`] set — the anchor document's tokens
    /// spelling the binding's local alias, keyed by role and span so the
    /// imported-name token of an aliased binding stays even when it spells
    /// the alias word (`import { a as a }`: it is a separate span that
    /// names the remote export). Occurrences without a token span are
    /// never edit targets: a declaration occurrence on an empty name span
    /// (an anonymous `export default`) or a whole-module target names no
    /// identifier, and inserting there would splice the new name into the
    /// surrounding text.
    pub(crate) fn rename_occurrences(&self, anchor: &Anchor) -> Vec<Occurrence> {
        self.rename_occurrences_from(anchor, self.occurrences(anchor, true))
    }

    /// Project an already collected occurrence set into editable tokens. A
    /// caller that needs the raw set first must not enumerate the table again.
    pub(crate) fn rename_occurrences_from(
        &self,
        anchor: &Anchor,
        occurrences: Vec<Occurrence>,
    ) -> Vec<Occurrence> {
        let mut renamed = match (&anchor.target, self.rename_mode(anchor)) {
            (_, RenameMode::FullChain) => occurrences
                .into_iter()
                .filter(|occurrence| occurrence.renamable)
                .collect::<Vec<_>>(),
            (AnchorTarget::Imported { binding, .. }, RenameMode::LocalAlias { local_name }) => {
                let alias_range = binding.binding_range;
                occurrences
                    .into_iter()
                    .filter(|occurrence| {
                        occurrence.uri.as_str() == anchor.file.uri.as_str()
                            && occurrence.text == *local_name
                            && (occurrence.role != Role::ImportSpecifier
                                || occurrence.range == alias_range)
                    })
                    .collect()
            }
            // A local anchor always renames with the full chain; the
            // local-alias set keys on an import binding's alias token.
            (AnchorTarget::Local { .. }, RenameMode::LocalAlias { .. }) => Vec::new(),
        };
        renamed.retain(|occurrence| occurrence.range.start() != occurrence.range.end());
        renamed
    }

    /// The reference projection of a declaration occurrence set.
    ///
    /// A **default publication** (`export default <expression>;`) publishes the
    /// fixed name `default`, and the vendor references answer anchors the
    /// `default` keyword rather than the expression's identifier (or the empty
    /// span this layer records for the nameless row). Rewriting the export edge
    /// keeps definition and rename on their existing identity: the keyword is
    /// no editable token, so `renamable` is cleared.
    pub(crate) fn reference_declaration_ranges(
        &self,
        mut occurrences: Vec<Occurrence>,
    ) -> Vec<Occurrence> {
        for occurrence in &mut occurrences {
            let Some(file) = self.graph.load_uri(&occurrence.uri) else {
                continue;
            };
            let Some(range) = default_publication_keyword(&file, occurrence.range) else {
                continue;
            };
            occurrence.range = range;
            occurrence.renamable = false;
        }
        occurrences
    }

    /// The declaration-role occurrences of the declaring file's merged group at
    /// `(path, name_range)`: the group identity's own token plus one token per
    /// same-scope overload signature and implementation. The declaring file is
    /// loaded (a memo hit for every caller that reached this identity through the
    /// anchor).
    ///
    /// A **type-body member's** group needs one more filter than a module-scope
    /// group: the binder merges a body's same-named members by name alone, so a
    /// group that mixes the two sides carries the other side's declaration token
    /// under the same identity, and only a token of the member's **own side** is
    /// a spelling of it (`R0-MEMBER-THIS-STATIC-SCOPE`). Every other identity (a
    /// module-scope overload group, a `var` merge) keeps the whole walk.
    fn declaration_group(&self, path: &std::path::Path, name_range: TextRange) -> Vec<Occurrence> {
        let Some(declaring) = self.graph.load(path) else {
            return Vec::new();
        };
        let mut raw = Vec::new();
        let identity_name = token_text(declaring.document.text(), name_range).to_string();
        // An **object-literal property** (`{ pick: 1 }`) is a symbol of its own
        // with no module-scope item: its identity is the key token, and its
        // occurrences are that key plus every access this layer can prove reads
        // the literal's property (`R0-OBJECT-PROPERTY-SYMBOL`). A shorthand key
        // (`{ pick }`) also binds a local, so its declaration occurrence keeps
        // the local spelling (`new_name: pick`).
        let property =
            self.object_literal_declaration_property(&declaring, name_range, &identity_name);
        // The declaration occurrence itself: the group identity's token in
        // the declaring file. It stands for no identifier when the target is
        // a whole module (`import * as ns`, `export * as ns`) or the
        // declaration side of an anonymous `export default` — the empty span
        // is the (historical) definition answer, and `rename` drops empty
        // ranges so no edit ever splices text into it.
        //
        // The token's **edit shape** is the shorthand question: an object
        // literal's shorthand key keeps the local it binds
        // ([`EditShape::KeepLocal`]), while a shorthand object **pattern** key
        // declares the local and keeps the property key it also spells
        // ([`EditShape::KeepKey`]). The second is why the declaration is asked
        // even when the identity is no literal property: `const { m } = o`'s
        // only declaration token is the pattern key, and renaming the local has
        // to expand it rather than rewrite the key.
        let edit = match property {
            Some(property) if property.shorthand => EditShape::KeepLocal,
            _ if self.local_shorthand_declaration(&declaring, name_range, &identity_name) => {
                EditShape::KeepKey
            }
            _ => EditShape::Plain,
        };
        raw.push(Occurrence {
            uri: declaring.uri.clone(),
            range: name_range,
            role: Role::Declaration,
            renamable: true,
            // A shorthand token spells the other side of its shape beside the
            // new name, so the edit needs the occurrence's own text; every
            // other declaration spells nothing the edit has to repeat.
            text: match edit {
                EditShape::Plain => String::new(),
                EditShape::KeepLocal | EditShape::KeepKey => identity_name.clone(),
            },
            edit,
        });
        // The remaining declaration tokens of the group: one per overload
        // signature and implementation of a same-scope `function` overload
        // group. The declaring file's token scan re-finds them as plain uses;
        // the dedup in [`Self::order_occurrences`] keeps this declaration-role
        // entry, so `references` reports them as declarations and `rename`
        // rewrites them with the identity.
        let member = member_declaration(&declaring, name_range);
        let member_side = member.and_then(|(member, _)| self.member_side_of(&declaring, member));
        for declaration in
            crate::analysis::scope::group_declaration_ranges(&declaring.scope, name_range)
        {
            if declaration == name_range {
                continue;
            }
            if let Some((_, class)) = member
                && !class.children.iter().any(|child| {
                    child.name_range == declaration
                        && self.member_side_of(&declaring, child) == member_side
                })
            {
                continue;
            }
            raw.push(Occurrence {
                uri: declaring.uri.clone(),
                range: declaration,
                role: Role::Declaration,
                renamable: true,
                text: String::new(),
                edit: EditShape::Plain,
            });
        }
        raw
    }

    /// The name the anchor spells a **whole-module** target by, when its
    /// identity is one: the local name of the import binding that reaches the
    /// module.
    ///
    /// A module is one object with many names — every importer binds it under
    /// its own local name, and every re-export publishes it under its own — so
    /// the name is part of the question `references` asks and of the answer it
    /// gives. `None` for every other anchor, including every real declaration:
    /// its identity is a declaration, whose aliases (an aliased import, a
    /// re-export alias) are all spellings of the one symbol.
    pub(super) fn module_alias_of_anchor(&self, anchor: &Anchor) -> Option<String> {
        let AnchorTarget::Imported {
            binding, resolved, ..
        } = &anchor.target
        else {
            return None;
        };
        resolved
            .as_ref()
            .is_some_and(|resolved| resolved.module_target)
            .then(|| binding.binding.clone())
    }

    /// Whether a use site's own **name** is the one the query's module-target
    /// identity is spelled by.
    ///
    /// `expected` is `None` for every anchor whose identity is a declaration
    /// rather than a module: there the site's name is irrelevant, because every
    /// alias in the chain is the same symbol. A module target is reached under
    /// one name per binding, and only the sites that spell *this* name are
    /// occurrences of it — a neighbouring alias of the same module is another
    /// symbol, not a second spelling.
    fn module_alias_admits(expected: Option<&str>, found: &str) -> bool {
        expected.is_none_or(|expected| expected == found)
    }

    /// Whether the anchor's symbol is **provably in-document**: a local
    /// declaration no other file can name, so a reference request for it needs
    /// no project preparation.
    ///
    /// A whole-module target, an import binding, a cross-file member or any
    /// anchor whose identity may be reachable through an import/re-export edge
    /// answers `false`; the caller then keeps the historical preparation. The
    /// set of symbols this admits is exactly the one
    /// [`Self::declaration_occurrences`] narrows to the declaring document
    /// ([`Self::declaration_is_provably_local`]), so the gate and the scan
    /// cannot disagree about locality.
    pub(crate) fn anchor_is_provably_local(&self, anchor: &Anchor) -> bool {
        let AnchorTarget::Local { path, name_range } = &anchor.target else {
            return false;
        };
        if path_key(path) != path_key(&anchor.file.path) {
            return false;
        }
        let Some(declaring) = self.graph.load(path) else {
            return false;
        };
        self.declaration_is_provably_local(&declaring, *name_range)
    }

    /// The occurrences one **other** file contributes to a module-scope
    /// declaration: every import binding that resolves to `(path, name_range)`
    /// and every publication row that names it.
    ///
    /// This is the historical loop body, lifted so the posting path and the
    /// whole-table path run the *same* reader. A posting can only decide which
    /// files this function is called for; it never re-classifies a token.
    fn referencing_file_occurrences(
        &self,
        declaring: &Arc<LoadedModule>,
        file: &Arc<LoadedModule>,
        path: &std::path::Path,
        name_range: TextRange,
        module_alias: Option<&str>,
        qualified_aliases: &mut BTreeSet<String>,
    ) -> Vec<Occurrence> {
        let mut raw = Vec::new();
        let identity_name = token_text(declaring.document.text(), name_range).to_string();
        for binding in &file.tree.imports {
            let Some(resolved) = self
                .semantics()
                .import_binding_answer(file, binding)
                .resolved
            else {
                continue;
            };
            if resolved.path != path || resolved.name_range != name_range {
                continue;
            }
            // A whole-module target is reached under one name per binding:
            // a neighbouring binding of the same module under another local
            // name is another symbol, not a second spelling of this one
            if !Self::module_alias_admits(module_alias, &binding.binding) {
                continue;
            }
            raw.extend(self.importer_occurrences(file, binding, &resolved));
        }
        for (entry, target) in self.publications(file) {
            if target.path != path || target.name_range != name_range {
                continue;
            }
            // The **imported-name** token of a named re-export
            // (`export { X as ns } from './lib'`) is a reference to the
            // declaration, so it renames with it. An import-forwarded export
            // names the same token through its import binding, which the loop
            // above already added. The fixed imported name `default` has no
            // token to rewrite (symmetric to the exported-name skip below).
            //
            // The token spells the name the row reads from its target module,
            // so a whole-module target is carved by that name.
            if let ExportSource::ReExport {
                imported,
                imported_range,
                ..
            } = &entry.source
                && imported != "default"
                && Self::module_alias_admits(module_alias, imported)
            {
                raw.push(Occurrence {
                    uri: file.uri.clone(),
                    range: *imported_range,
                    role: Role::ImportSpecifier,
                    renamable: true,
                    text: entry.exported.clone(),
                    edit: EditShape::Plain,
                });
            }
            // The **exported name** is a spelling of the same declaration; the
            // unaliased spelling dedups against the imported token above, and
            // the fixed publication name `default` has no token to rewrite.
            if entry.exported != "default"
                && Self::module_alias_admits(module_alias, &entry.exported)
            {
                raw.push(Occurrence {
                    uri: file.uri.clone(),
                    range: entry.exported_range,
                    role: Role::ImportSpecifier,
                    renamable: true,
                    text: entry.exported.clone(),
                    edit: EditShape::Plain,
                });
                // The alias is also spellable through a whole-module target of
                // the module that publishes it; the qualified reader resolves
                // that reading (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`).
                if entry.exported != identity_name {
                    Self::remember_qualified_alias(qualified_aliases, &entry.exported);
                }
            }
        }
        raw
    }

    fn remember_qualified_alias(aliases: &mut BTreeSet<String>, alias: &str) {
        let first = aliases.insert(alias.to_owned());
        record_qualified_alias_scan(first);
    }

    /// Exact clause occurrences narrowed by the resident lexical candidate
    /// index.
    ///
    /// The declaration's own spelling seeds an alias closure. Every candidate
    /// file must spell one alias in an import/export clause before this method
    /// lowers it, and each matched publication contributes its exported name to
    /// the queue. `None` is never a negative answer: a disabled, over-budget or
    /// otherwise unprovable candidate generation, an unresolved candidate parse,
    /// a default publication, or an `export =` shape keeps the historical
    /// whole-table fallback.
    fn scoped_clause_occurrences(
        &self,
        declaring: &Arc<LoadedModule>,
        name_range: TextRange,
        identity_name: &str,
        qualified_aliases: &mut BTreeSet<String>,
    ) -> Option<Vec<Occurrence>> {
        if self.is_sdk_declaration(&declaring.path) {
            return None;
        }
        let path = declaring.path.as_path();
        let needs_exact_fallback = {
            let parsed = self
                .snapshot
                .file_id_for_path(path)
                .and_then(|id| self.snapshot.parse_id(id))?;
            parsed
                .output
                .module
                .items
                .iter()
                .any(|item| item.kind == crate::syntax::ItemKind::ExportAssignment)
        };
        if needs_exact_fallback
            || declaring
                .tree
                .exports
                .iter()
                .any(|entry| entry.exported == "default")
        {
            return None;
        }

        let mut aliases = BTreeSet::from([identity_name.to_owned()]);
        for (entry, target) in self.publications(declaring) {
            if target.path != path || target.name_range != name_range {
                continue;
            }
            if entry.exported == "default" {
                return None;
            }
            aliases.insert(entry.exported.clone());
        }
        let mut pending: VecDeque<String> = aliases.iter().cloned().collect();
        let mut queued_aliases = aliases.clone();
        let mut scanned_aliases = BTreeSet::new();
        let mut loaded_files = BTreeSet::new();
        let mut occurrences = Vec::new();
        record_scoped_fallback_scan();

        while let Some(alias) = pending.pop_front() {
            queued_aliases.remove(&alias);
            if alias == "default" {
                return None;
            }
            if !scanned_aliases.insert(alias.clone()) {
                record_qualified_alias_scan(false);
                continue;
            }
            let mut candidates = self.snapshot.member_candidate_paths(&alias)?;
            candidates.sort();
            candidates.dedup();
            for candidate in candidates {
                if path_key(&candidate) == path_key(path) || loaded_files.contains(&candidate) {
                    continue;
                }
                record_scoped_clause_candidate();
                match self.import_export_clause_spells(&candidate, &alias) {
                    Some(true) => {}
                    Some(false) => continue,
                    None => return None,
                }
                let Some(file) = self.graph.load_clause_candidate(&candidate) else {
                    continue;
                };
                if self.loaded_file_publishes_default(path, name_range, &file) {
                    return None;
                }
                loaded_files.insert(candidate.clone());
                record_scoped_clause_file(file.document.text().len());
                occurrences.extend(self.referencing_file_occurrences(
                    declaring,
                    &file,
                    path,
                    name_range,
                    None,
                    &mut aliases,
                ));
            }
            for alias in aliases.iter() {
                if !scanned_aliases.contains(alias) && queued_aliases.insert(alias.clone()) {
                    pending.push_back(alias.clone());
                }
            }
        }
        for alias in aliases {
            Self::remember_qualified_alias(qualified_aliases, &alias);
        }
        Some(occurrences)
    }

    /// Whether one candidate's parsed outline spells `alias` in a top-level
    /// import or export clause. `None` means its parse is not published, so the
    /// scoped path cannot prove that the file is unrelated.
    fn import_export_clause_spells(&self, path: &std::path::Path, alias: &str) -> Option<bool> {
        let parsed = self
            .snapshot
            .file_id_for_path(path)
            .and_then(|id| self.snapshot.parse_id(id))?;
        if parsed
            .output
            .module
            .items
            .iter()
            .any(|item| item.kind == crate::syntax::ItemKind::ExportAssignment)
        {
            return None;
        }
        Some(parsed.output.module.items.iter().any(|item| {
            matches!(
                item.kind,
                crate::syntax::ItemKind::Import | crate::syntax::ItemKind::Export
            ) && item
                .import_names
                .iter()
                .chain(&item.export_names)
                .any(|name| name == alias)
        }))
    }
}
