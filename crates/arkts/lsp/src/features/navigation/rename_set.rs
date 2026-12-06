//! The rename scope: which set an anchor renames, and when that set cannot be
//! trusted.
//!
//! [`Navigation::rename_mode`] answers the [`RenameMode`](super::model::RenameMode)
//! (the whole chain, or a local alias keyed by its own name);
//! [`Navigation::rename_refuses_exported_local_alias`] refuses an anchor whose
//! local alias an export clause publishes,
//! [`Navigation::rename_refuses_sdk_declaration`] refuses an anchor whose
//! resolved declaration is SDK-owned (read-only input), and
//! [`Navigation::export_clause_names_alias`] is the identity filter behind the
//! first.
//! [`Navigation::rename_requires_complete_project`] is the fail-closed gate of
//! the fail-closed rename rule: it answers whether the rename set can only be trusted against
//! a complete file table.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`declaration_lookup`](super::declaration_lookup),
//! [`value_export`](super::value_export), [`scan`](super::scan),
//! [`anchor`](super::anchor).

use super::{
    Anchor, AnchorTarget, Navigation, Occurrence, OccurrenceScope, RenameMode,
    declaration_lookup::{is_span_aliased, member_declaration},
    re_export::ReExportCaret,
    tokens::{enclosing_group, matching_group_end, token_text},
    type_syntax::{ThisGroup, this_group},
    value_export::export_clause_identifiers,
};
use crate::analysis::item_tree::{ImportBinding, ImportedName};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::scope::binding_at;
use crate::analysis::symbol::Namespace;
use crate::syntax::{Token, TokenKind};
use std::sync::Arc;

impl<'a> Navigation<'a> {
    /// `prepareRename` only needs the unplaced-shorthand veto once the file
    /// table is complete. Candidate coverage is lexical, never a rename proof:
    /// each retained file still runs the same identity and edit-shape readers.
    /// An incomplete table or unavailable generation keeps the full query so
    /// the completeness gate receives its historical occurrence set.
    ///
    /// `member_use_proved` is [`Self::first_unprovable_member_use`]'s answer
    /// already being `None` for this anchor: the caller asks that refusal
    /// first, and re-asking it here would pay the member scan twice.
    ///
    /// A shape whose edits are confined to its own document by construction
    /// ([`Self::rename_edits_are_file_local`]) is answered from that document
    /// alone. Before it, the probe walked **every** colon-brace
    /// candidate file of the table — a lexical set that is not tied to the
    /// symbol — and resolved the anchor's identity in each of them, so a fixed
    /// local symbol paid a project's worth of module loads, parses and
    /// import-resolution work for tokens that could not be there. The retained
    /// document still runs the same `occurrences_in` readers, so the veto sees
    /// exactly the tokens `rename` would rewrite.
    pub(crate) fn prepare_rename_safety_occurrences(
        &self,
        anchor: &Anchor,
        member_use_proved: bool,
        spelling_paths: Option<&[std::path::PathBuf]>,
    ) -> Vec<Occurrence> {
        if !self.snapshot.project_inputs_complete() {
            return self.rename_occurrences(anchor);
        }
        // The explicitly disabled generation is the exact-walk oracle: every
        // shape answers the historical occurrence set, so the oracle cannot
        // share a proof with the candidate path it is meant to check (issue
        //  review).
        if self.snapshot.member_candidate_generation_disabled() {
            return self.rename_occurrences(anchor);
        }
        if self.rename_edits_are_file_local(anchor, member_use_proved) {
            // Only the anchor document can carry a token this rename rewrites,
            // so only it can carry the unplaced shorthand the veto looks for.
            // The same two-step check the candidate index applies to that
            // document — the lexical colon-brace pair, then the CST's unplaced
            // reading — answers it without building the project-wide
            // generation.
            if !self.document_may_hold_unplaced_shorthand(&anchor.file) {
                return Vec::new();
            }
            let occurrences =
                self.occurrences_in(anchor, true, OccurrenceScope::Document(&anchor.file.path));
            return self.rename_occurrences_from(anchor, occurrences);
        }
        let Some(names) = self.rename_edit_spellings(anchor) else {
            // A module-scope declaration may be forwarded under an alias this
            // layer cannot name from the anchor (`export { X as ns }`), so the
            // narrow spelling intersection cannot bound its files. Enumerate
            // the spellings the rename really rewrites instead of the whole
            // colon-brace set: a file can only carry an edited token if its
            // text spells that token, so the closure over the anchor's own
            // name and every spelling the readers discover reaches exactly the
            // files the veto needs.
            return match self.full_chain_safety_occurrences(anchor, spelling_paths) {
                Some(occurrences) => self.rename_occurrences_from(anchor, occurrences),
                // An unpublished text means the closure cannot prove its
                // negative; keep the historical table walk.
                None => self.rename_occurrences(anchor),
            };
        };
        let Some(paths) = self.colon_brace_candidates_for_names(&names) else {
            return self.rename_occurrences(anchor);
        };
        let local_alias = matches!(self.rename_mode(anchor), RenameMode::LocalAlias { .. });
        let mut occurrences = Vec::new();
        for path in paths {
            if local_alias
                && crate::base_db::path_key(&path) != crate::base_db::path_key(&anchor.file.path)
            {
                continue;
            }
            occurrences.extend(self.occurrences_in(anchor, true, OccurrenceScope::Document(&path)));
        }
        self.rename_occurrences_from(anchor, occurrences)
    }

    /// The edits of a **full-chain** rename whose spellings the anchor cannot
    /// name: every token the rename rewrites, reached by closing over the file
    /// table's spellings instead of over its colon-brace set.
    ///
    /// A token is only an occurrence once the readers say its file resolves it
    /// to the anchor, and that file's text necessarily spells the token. So a
    /// spelling discovered anywhere adds exactly the files that can carry it:
    /// start from the declaration's own name (and the caret's spelling), read
    /// the files that spell it, and add every occurrence spelling they answer
    /// with. The `SearchPage`-style barrel (`export { X as ns } from './lib'`)
    /// needs no special case — its imported token spells `X`, so the file that
    /// introduces `ns` is read in the first round, and `ns` then names the
    /// importers the alias chain reaches in the next.
    ///
    /// `None` means a table text was unpublished, so a spelling's absence is
    /// not proven; the caller keeps the historical whole-table answer. No file
    /// outside the closure can contribute an occurrence (its token would have
    /// to spell a name the closure already holds), so this narrows the work,
    /// never the occurrence set.
    fn full_chain_safety_occurrences(
        &self,
        anchor: &Anchor,
        spelling_paths: Option<&[std::path::PathBuf]>,
    ) -> Option<Vec<Occurrence>> {
        use std::collections::BTreeSet;
        let mut names = self.full_chain_edit_names(anchor)?;
        let mut expanded: BTreeSet<String> = BTreeSet::new();
        let mut visited: BTreeSet<std::path::PathBuf> = BTreeSet::new();
        let mut occurrences = Vec::new();
        // When the caller did not precompute the initial spellers, this call is
        // also what rejects a **default publication** the anchor file alone
        // cannot see (`export { X as default } from './lib'`): the closure must
        // then fall back to the exact enumeration, not answer the partial set.
        let initial: Vec<std::path::PathBuf> = match spelling_paths {
            Some(paths) => paths.to_vec(),
            None => self.full_chain_spelling_paths(anchor)?,
        };
        for path in initial {
            if self.file_publishes_default(anchor, &path)? {
                return None;
            }
            if visited.insert(path.clone()) {
                occurrences.extend(self.occurrences_in(
                    anchor,
                    true,
                    OccurrenceScope::Document(&path),
                ));
            }
        }
        for occurrence in &occurrences {
            if occurrence.renamable && !occurrence.text.is_empty() {
                names.insert(occurrence.text.clone());
            }
        }
        loop {
            let pending: Vec<String> = names
                .iter()
                .filter(|name| !expanded.contains(*name))
                .cloned()
                .collect();
            if pending.is_empty() {
                return Some(occurrences);
            }
            for name in &pending {
                expanded.insert(name.clone());
            }
            // One table pass answers every pending spelling at once.
            let mut frontier = Vec::new();
            for path in self.files_spelling_any(&pending)? {
                if visited.insert(path.clone()) {
                    frontier.push(path);
                }
            }
            for path in frontier {
                // An alias chain can publish the declaration under `default`
                // in a file the initial spellers never reach:
                // `barrel1: export { pick as ns }` / `barrel2: import { ns };
                // export { ns as default }`. The default importers of barrel2
                // spell only their own local names, so the closure cannot name
                // them; any such publication must fall back to the exact
                // enumeration.
                if self.file_publishes_default(anchor, &path)? {
                    return None;
                }
                for occurrence in
                    self.occurrences_in(anchor, true, OccurrenceScope::Document(&path))
                {
                    if occurrence.renamable && !occurrence.text.is_empty() {
                        names.insert(occurrence.text.clone());
                    }
                    occurrences.push(occurrence);
                }
            }
        }
    }

    /// The spellings a full-chain rename at `anchor` is known to rewrite: the
    /// caret's own text and the resolved declaration's name.
    ///
    /// The declaration's file must load: without it the name the declaration
    /// spells cannot be read, so the closure could miss every unaliased use and
    /// the caller falls back.
    ///
    /// A **default** target has no spelling the closure can start from: a
    /// default import binds an arbitrary local name (`import Foo from './lib'`)
    /// and the declaration itself may be anonymous (`export default function`),
    /// so its consumers never spell the declaration's name. Such a shape also
    /// answers `None` and takes the historical whole-table enumeration, which
    /// is the only proof that reaches every default-import local name.
    fn full_chain_edit_names(&self, anchor: &Anchor) -> Option<std::collections::BTreeSet<String>> {
        if self.full_chain_is_default_target(anchor) {
            return None;
        }
        let mut names = std::collections::BTreeSet::new();
        if !anchor.identifier.text.is_empty() {
            names.insert(anchor.identifier.text.clone());
        }
        if let Some((path, name_range)) = self.anchor_declaration_site(anchor) {
            let declaring = self.graph.load(&path)?;
            names.insert(token_text(declaring.document.text(), name_range).to_string());
        }
        Some(names)
    }

    /// The resolved declaration site a full-chain anchor rewrites, when the
    /// anchor has one.
    fn anchor_declaration_site(
        &self,
        anchor: &Anchor,
    ) -> Option<(std::path::PathBuf, crate::text::TextRange)> {
        match &anchor.target {
            AnchorTarget::Local { path, name_range } => Some((path.clone(), *name_range)),
            AnchorTarget::Imported {
                resolved: Some(declaration),
                ..
            } if !declaration.module_target => {
                Some((declaration.path.clone(), declaration.name_range))
            }
            _ => None,
        }
    }

    /// Whether this full-chain rename targets a module's **default export**,
    /// through either side: the caret is a default import binding, the
    /// declaration's name span is empty (an anonymous default), or the
    /// declaration is what `default` resolves to (including
    /// `export { X as default }`).
    ///
    /// Every default-imported local name is arbitrary and independent of the
    /// declaration's spelling, so the spelling closure cannot enumerate them;
    /// the caller falls back to the exact occurrence enumeration.
    fn full_chain_is_default_target(&self, anchor: &Anchor) -> bool {
        if matches!(
            &anchor.target,
            AnchorTarget::Imported { binding, .. }
                if binding.imported == ImportedName::Default
        ) {
            return true;
        }
        let Some((path, name_range)) = self.anchor_declaration_site(anchor) else {
            return false;
        };
        if u32::from(name_range.start()) == u32::from(name_range.end()) {
            return true;
        }
        matches!(
            self.graph.resolve_export(&path, "default"),
            Some(resolved)
                if !resolved.module_target
                    && resolved.path == path
                    && resolved.name_range == name_range
        )
    }

    /// The table files whose text spells any of `names` as an identifier
    /// token, or `None` when a file's text is unpublished (the absence proof
    /// then fails).
    ///
    /// The per-name answer is the shared lexical spelling cache's (a
    /// revision-keyed superset that matches inside comments and strings too),
    /// so a hot request scans no table text and a cold one scans it once. The
    /// occurrence readers still decide identity afterwards; this only bounds
    /// which files they run on.
    fn files_spelling_any(&self, names: &[String]) -> Option<Vec<std::path::PathBuf>> {
        let mut paths = std::collections::BTreeSet::new();
        for name in names {
            paths.extend(self.snapshot.spelling_files(name)?.iter().cloned());
        }
        Some(paths.into_iter().collect())
    }

    /// The files that spell a shape's named edit spellings, or `None` when the
    /// anchor has no name set (a module-scope full-chain shape, which uses
    /// [`Self::full_chain_spelling_paths`]).
    pub(crate) fn named_spelling_paths(&self, anchor: &Anchor) -> Option<Vec<std::path::PathBuf>> {
        let names = self.rename_edit_spellings(anchor)?;
        self.files_spelling_any(&names)
    }

    /// The initial spellers of a full-chain rename whose alias chain the anchor
    /// cannot name, or `None` when the shape is not one of those (it has a
    /// named spelling set or a member/container identity) or a text is
    /// unpublished.
    ///
    /// The qualified-member refusal reads this list instead of the candidate
    /// index, so a `prepareRename` on an exported declaration never pays the
    /// shared first preparation.
    pub(crate) fn full_chain_spelling_paths(
        &self,
        anchor: &Anchor,
    ) -> Option<Vec<std::path::PathBuf>> {
        if self.rename_edit_spellings(anchor).is_some() {
            return None;
        }
        let names: Vec<String> = self.full_chain_edit_names(anchor)?.into_iter().collect();
        let paths = self.files_spelling_any(&names)?;
        // A barrel may publish the declaration under the fixed name `default`
        // (`export { X as default } from './lib'`), which the declaring file's
        // own export table never shows. Default importers spell arbitrary local
        // names, so any such publication means the exact enumeration, not this
        // closure (reviews 1413/1423).
        if self.any_file_publishes_default(anchor, &paths)? {
            return None;
        }
        Some(paths)
    }

    /// Whether any of `paths` publishes the anchor's declaration under the
    /// fixed export name `default`.
    fn any_file_publishes_default(
        &self,
        anchor: &Anchor,
        paths: &[std::path::PathBuf],
    ) -> Option<bool> {
        for path in paths {
            if self.file_publishes_default(anchor, path)? {
                return Some(true);
            }
        }
        Some(false)
    }

    /// Whether `path` publishes the anchor's declaration as `default`.
    ///
    /// This reads the file's **export table**, so every publication form is
    /// covered: a declaration the default names directly
    /// (`export default function`), a reference (`export default x`), a
    /// re-export (`export { X as default } from './lib'`), and an
    /// import-forwarded alias (`import { ns } …; export { ns as default }`).
    /// `None` when the file cannot be read, which makes the caller keep the
    /// historical exact enumeration rather than answer a partial set.
    fn file_publishes_default(&self, anchor: &Anchor, path: &std::path::Path) -> Option<bool> {
        let Some((declaring_path, name_range)) = self.anchor_declaration_site(anchor) else {
            return Some(false);
        };
        // The spelling scope is lexical, so it also names non-module texts (a
        // `main_pages.json` page path spells `SearchPage`). Such a text cannot
        // publish a default; the occurrence model skips it too, so this is the
        // same boundary rather than a silent narrowing.
        let Some(file) = self.graph.load(path) else {
            return Some(false);
        };
        Some(self.loaded_file_publishes_default(&declaring_path, name_range, &file))
    }

    /// Whether an already loaded `file` publishes `(declaring_path, name_range)`
    /// under the fixed export name `default`.
    ///
    /// The scoped clause scan uses this before it can answer a partial alias
    /// closure: a default publication has no spelling the closure can follow,
    /// so the caller must take the exact whole-table enumeration.
    pub(super) fn loaded_file_publishes_default(
        &self,
        declaring_path: &std::path::Path,
        name_range: crate::text::TextRange,
        file: &Arc<LoadedModule>,
    ) -> bool {
        if crate::base_db::path_key(&file.path) == crate::base_db::path_key(declaring_path) {
            return matches!(
                self.graph.resolve_export(declaring_path, "default"),
                Some(resolved)
                    if !resolved.module_target
                        && resolved.path == declaring_path
                        && resolved.name_range == name_range
            );
        }
        file.tree.exports.iter().any(|entry| {
            entry.exported == "default"
                && self
                    .graph
                    .forward_target(file, entry)
                    .is_some_and(|target| {
                        target.path == declaring_path && target.name_range == name_range
                    })
        })
    }

    /// Whether `file` can carry the unplaced-shorthand token the veto looks for:
    /// the lexical colon-preceded brace pair, then the CST's `ThisGroup::Unknown`
    /// reading. This is the per-document form of the candidate generation's
    /// flag, so a local shape pays its own document and no project index.
    fn document_may_hold_unplaced_shorthand(&self, file: &Arc<LoadedModule>) -> bool {
        let tokens = self.tokens(file);
        crate::analysis::member_candidates::may_have_colon_brace(&tokens)
            && file
                .braces
                .may_have_unplaced_value_shorthand(&tokens, &file.namespaces)
    }

    /// The colon-brace candidate files the named spellings of this rename's
    /// veto may need to read, or `None` when the candidate generation cannot
    /// prove a negative (the caller then keeps the historical full occurrence
    /// set).
    ///
    /// The colon-brace set is a **lexical** superset keyed by a syntax shape,
    /// not by a symbol, so a project with a hundred damaged brace groups made a
    /// fixed member's safety probe resolve the anchor in a hundred unrelated
    /// files, and made every request copy that hundred-path list
    /// (`paths_materialized`). For the shapes whose edited tokens all spell a
    /// name this layer can name — a **type-body member** (every spelling is
    /// `.name` or the declaration token), a **union anchor**'s constituents, a
    /// **namespace/enum child**, and an **import alias** — the shared
    /// member-spelling index answers the intersection directly: only files that
    /// spell one of those names **and** carry the brace shape are returned, and
    /// the project-wide list is never materialized. The retained files still
    /// run the same `occurrences_in` readers, so this narrows the work, never
    /// the proof.
    ///
    /// A shape whose alias chain this layer cannot name does not come here:
    /// [`Self::full_chain_safety_occurrences`] closes over the table's
    /// spellings instead.
    fn colon_brace_candidates_for_names(
        &self,
        names: &[String],
    ) -> Option<Vec<std::path::PathBuf>> {
        // A resident generation answers the intersection exactly; a generation
        // that does not exist yet must not be built on a rename request — the
        // spelling closure below is the same lexical superset without the
        // project-wide lex. A disabled generation keeps the
        // historical full walk.
        let mut paths = std::collections::BTreeSet::new();
        for name in names {
            match self
                .snapshot
                .colon_brace_candidate_paths_spelled_resident(name)
            {
                Some(found) => paths.extend(found),
                None if self.snapshot.member_candidate_generation_disabled() => return None,
                None => return self.files_spelling_any(names),
            }
        }
        Some(paths.into_iter().collect())
    }

    /// The spellings every token this anchor's rename can rewrite is known to
    /// carry, or `None` when the chain may introduce one this layer cannot name
    /// from the anchor alone.
    ///
    /// The answer is deliberately narrow rather than clever:
    ///
    /// * a **local alias** rewrites the binding token and its uses in this
    ///   document, all spelled by the alias;
    /// * a **type-body member** (including each constituent of a union anchor)
    ///   is reached as `.name` and declared as `name`, so every edited token
    ///   spells the member's own name;
    /// * a **namespace/enum child** is reached as `NS.name` / `E.name`, so every
    ///   edited token spells the child's own name;
    /// * everything else — above all a **module-scope declaration** — may be
    ///   forwarded by a re-export clause under an arbitrary alias
    ///   (`export { X as ns } from './lib'`), whose importers spell `ns` and
    ///   not `X`. The caller closes over the discovered spellings instead
    ///   ([`Self::full_chain_safety_occurrences`]).
    fn rename_edit_spellings(&self, anchor: &Anchor) -> Option<Vec<String>> {
        if let RenameMode::LocalAlias { local_name } = self.rename_mode(anchor) {
            return Some(vec![local_name]);
        }
        if !anchor.union_members.is_empty() {
            let mut names = Vec::new();
            for (path, name_range) in &anchor.union_members {
                let declaring = self.graph.load(path)?;
                let (member, _) = member_declaration(&declaring, *name_range)?;
                names.push(member.name.clone());
            }
            return Some(names);
        }
        let AnchorTarget::Local { path, name_range } = &anchor.target else {
            return None;
        };
        let declaring = self.graph.load(path)?;
        if let Some((member, _)) = member_declaration(&declaring, *name_range) {
            return Some(vec![member.name.clone()]);
        }
        // A namespace/enum child: `NS.name` / `E.name` on every cross-file use
        // and the child token on the declaration (`qualified.rs`).
        super::containers::container_member(&declaring, *name_range)
            .map(|(_, child)| vec![child.name.clone()])
    }

    /// Whether every token this anchor's rename can rewrite lives in the
    /// anchor's **own document by the shape's construction**, so the safety
    /// probe above never has to enumerate the project.
    ///
    /// The answer is the shape half of
    /// [`Self::rename_requires_complete_project`] — the very predicates that
    /// license answering a rename without a complete file table — evaluated
    /// without the occurrence set:
    ///
    /// * an **SDK-owned declaration** is refused whatever the table holds, so
    ///   its (empty) set needs no enumeration;
    /// * a **union member** anchor is conservatively not local: its
    ///   constituents are separate declarations of the same caret;
    /// * an **unresolved import** may resolve to a remote declaration once the
    ///   table completes; a **resolved** one is local exactly when its mode is
    ///   [`RenameMode::LocalAlias`] and no export clause of this file publishes
    ///   the alias;
    /// * a **local declaration** is local when no export row sources it, no
    ///   body it belongs to is reachable from another file (through the type
    ///   body's own export paths or a value route of that type), no container
    ///   above it is exported, and an object property's literal has no export
    ///   route.
    ///
    /// `member_use_proved` is the one disjunct that is a property of the
    /// table's tokens rather than of the shape: an undecidable same-named
    /// member spelling anywhere in the table is a shape-level refusal, and the
    /// caller already asked it ([`Self::first_unprovable_member_use`]) and did
    /// not refuse. The remaining table-reading disjunct of
    /// [`Self::rename_requires_complete_project`] — "an edit already lands in
    /// another document" — is the guard a cross-file shape trips; a shape whose
    /// every edge above answers "no other file can name it" has no such
    /// document by construction, so there is nothing for the guard to catch and
    /// no enumeration that could find one. That is why the caller may skip the
    /// project walk: the proof it would re-derive is the one above.
    pub(crate) fn rename_edits_are_file_local(
        &self,
        anchor: &Anchor,
        member_use_proved: bool,
    ) -> bool {
        if self.rename_refuses_sdk_declaration(anchor) {
            return true;
        }
        if !anchor.union_members.is_empty() || !member_use_proved {
            return false;
        }
        match &anchor.target {
            AnchorTarget::Imported { resolved: None, .. } => false,
            AnchorTarget::Imported {
                resolved: Some(_), ..
            } => {
                matches!(self.rename_mode(anchor), RenameMode::LocalAlias { .. })
                    && !self.rename_refuses_exported_local_alias(anchor)
            }
            AnchorTarget::Local { path, name_range } => {
                !self.declaration_reachable_from_another_file(path, *name_range)
                    && !self.member_body_reachable_from_another_file(path, *name_range)
                    && !self.container_member_reachable_from_another_file(path, *name_range)
                    && self.object_property_export_route(anchor).is_none()
            }
        }
    }

    /// Whether one of the tokens `renamed` is about to rewrite sits in a brace
    /// group the CST could not place, where it **may be the shorthand value of
    /// an object literal** (`{ pick }`) rather than the local's plain read.
    ///
    /// A shorthand property spells the local beside the key the literal
    /// carries, so renaming the local has to keep that key
    /// (`{ pick }` → `{ pick: renamed }`). Inside an unplaced group the two
    /// readings are indistinguishable — the group may be a literal's property
    /// value or a label's/statement's block — and rewriting the token alone
    /// would change the object's shape to `{ renamed }`. The edit cannot be
    /// proven safe, so `rename` and `prepare_rename` answer nothing
    /// (`R0-OBJECT-PROPERTY-SYMBOL`).
    ///
    /// **The probe reads the round's own occurrence set**, not the declaring
    /// file's tokens: the edits are exactly the tokens `renamed` carries, every
    /// one of them in the document that spells it and under that document's own
    /// name for the symbol. An importer's shorthand is a use site of the
    /// *importer's* file — under the alias of an aliased binding — so a scan of
    /// the declaration's file can neither see that token nor know the spelling
    /// it uses, and it would answer edits it cannot prove while vetoing
    /// unrelated same-named tokens of the declaration's file. Each occurrence is
    /// therefore asked in its own file, which is what keeps the refusal tied to
    /// the symbol rather than to the name's spelling anywhere in the project.
    pub(crate) fn rename_refuses_unplaced_shorthand(&self, renamed: &[Occurrence]) -> bool {
        renamed.iter().any(|occurrence| {
            let Some(file) = self.graph.load_uri(&occurrence.uri) else {
                return false;
            };
            let tokens = self.tokens(&file);
            let Some(index) = tokens
                .iter()
                .position(|token| token.range == occurrence.range)
            else {
                return false;
            };
            self.unplaced_shorthand_value(&file, &tokens, index)
        })
    }

    /// The per-token half of [`Self::rename_refuses_unplaced_shorthand`]: the
    /// token is an identifier that would be the **shorthand value** of the
    /// brace group enclosing it if that group were an object literal, and the
    /// group is one the CST could not place ([`ThisGroup::Unknown`]).
    ///
    /// The group may be a literal's property value — the token then spells the
    /// literal's key beside the local — or a label's/statement's block, where
    /// it is the local's plain read. The flat run cannot separate the two (see
    /// the module docs of [`BraceContextIndex`]), so the edit is refused rather
    /// than guessed: rewriting the token alone would turn `{ pick }` into
    /// `{ renamed }` and silently change the object's shape
    /// (`R0-OBJECT-PROPERTY-SYMBOL`).
    ///
    /// A token a **scope declares** is no literal shorthand value: the nested
    /// key of a destructuring pattern (`const { a: { run } } = o`) binds a local
    /// of its own and is decided by the binding rules, not refused here.
    ///
    /// [`BraceContextIndex`]: crate::analysis::brace_context::BraceContextIndex
    fn unplaced_shorthand_value(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
    ) -> bool {
        if tokens.get(index).map(|token| token.kind) != Some(TokenKind::Ident) {
            return false;
        }
        let name = token_text(file.document.text(), tokens[index].range);
        if binding_at(&file.scope, tokens[index].range.start()).is_some() {
            return false;
        }
        let Some(open) = enclosing_group(tokens, index) else {
            return false;
        };
        let Some(close) = matching_group_end(tokens, open) else {
            return false;
        };
        let namespace = file.namespaces.namespace_at(tokens[index].range.start());
        if namespace != Namespace::Value {
            return false;
        }
        if !matches!(
            this_group(tokens, file.document.text(), open, &file.braces),
            ThisGroup::Unknown
        ) {
            return false;
        }
        self.object_literal_key(file, tokens, open, close, name)
            .is_some_and(|property| property.shorthand && property.key == tokens[index].range)
    }

    /// Whether renaming the anchor rewrites the whole chain (declaration,
    /// specifiers, unaliased uses) or only the local alias in this file.
    ///
    /// Aliases are decided by span: a named binding is aliased when its
    /// imported-name token and alias token are two separate spans, even
    /// when both spell the same word (`import { a as a }` — the alias is a
    /// local name of its own and stays local), while the unaliased
    /// `import { x }` serves both roles with one token. The imported-name
    /// token of an aliased binding renames with the whole chain (the
    /// specifier must keep spelling the renamed export), while the alias
    /// token and whole-module targets stay local. An unresolved import
    /// always stays local: there is no remote declaration to rename.
    pub(crate) fn rename_mode(&self, anchor: &Anchor) -> RenameMode {
        match &anchor.target {
            AnchorTarget::Local { .. } => RenameMode::FullChain,
            AnchorTarget::Imported {
                binding,
                resolved,
                on_imported_name,
            } => match resolved {
                Some(decl)
                    if !decl.module_target && (!is_span_aliased(binding) || *on_imported_name) =>
                {
                    RenameMode::FullChain
                }
                _ => RenameMode::LocalAlias {
                    local_name: binding.binding.clone(),
                },
            },
        }
    }

    /// Whether the [`rename_occurrences`](Self::rename_occurrences) set of
    /// `anchor` can only be trusted against a **complete** project file
    /// table — that is, whether the edits may reach a document the snapshot
    /// does not hold. `renamed` is that set, passed in because the caller
    /// already computed it.
    ///
    /// The answer is `true` exactly when one of the four edges holds
    /// (the fail-closed rename rule:
    /// 项目闭包不完整时 rename 明确拒绝或限制为 local):
    ///
    /// * **undecidable member use** — the anchor is a type-body member and a
    ///   same-named access in another file of the table cannot be resolved to
    ///   the member's type body ([`Self::first_unprovable_member_use`]). No
    ///   table state repairs this one: the candidate is *in* the table, and the
    ///   refusal is the shape's — the request layer reports it as such, with
    ///   the candidate's location, before the table message.
    ///
    /// * **span** — an edit already lands in a document other than the
    ///   anchor's: the rename is cross-file *by measurement*, and the table
    ///   must be the whole project's for the enumeration to have found every
    ///   such document. Measured as redundant (no fixture reaches it as the
    ///   sole edge: an edit in another document comes from an importer or a
    ///   re-export that resolves to the anchor, and both of those already
    ///   hold an edge below): it is kept as a guard, not as a third
    ///   independently regressable edge.
    /// * **import binding** — the anchor binds an import. An unresolved
    ///   binding proves nothing (the table's silence is exactly what makes it
    ///   look local: a complete table might resolve it, and the rename would
    ///   then have to rewrite the remote declaration), so it fails closed. A
    ///   resolved binding fails closed whenever its
    ///   [`RenameMode`] is [`RenameMode::FullChain`]; the local-alias mode is
    ///   the one import shape whose edits are decided by the binding's own
    ///   spans, so it stays available — unless this file's export surface
    ///   names the alias, which makes the alias an exported name
    ///   ([`Self::rename_refuses_exported_local_alias`]).
    /// * **export edge** — the anchor is a declaration of the anchor file
    ///   that an export row of that file **sources**
    ///   ([`Self::declaration_reachable_from_another_file`]): any other file
    ///   may bind it through an import, and only a complete table enumerates
    ///   those importers. A **member** takes the same edge through the type
    ///   body that declares it
    ///   ([`Self::member_body_reachable_from_another_file`]): a member has no
    ///   module-scope item of its own, but a body another file can bind
    ///   (`export class Box`, `export { Box as Widget }`,
    ///   `export const C = class { … }`, an exported namespace above it) is
    ///   one whose closed importers keep the member's old spelling, so the
    ///   rename needs the table exactly as the body's own rename does. The
    ///   edge reads the **type** body's publication paths — the export rows
    ///   that let an importer *name the body itself* and reach its members
    ///   through a receiver this layer can resolve — **and** the module's
    ///   **value** routes to that body
    ///   ([`Self::member_value_export_route`]), which reach a member without
    ///   naming the body at all. The route's **value-binding** half is a
    ///   *refusal in every table state*, so it enters the predicate as a
    ///   disjunct while the request layer consults it independently of the table
    ///   (see below); its **call-result** half is the table's question and
    ///   enters the predicate the same way, because a closed importer may spell
    ///   it and only a complete table enumerates that importer.
    ///
    /// Everything else is provably local: a body-local declaration, a
    /// parameter, a label, a file-internal declaration that no export row
    /// sources — whatever it is *called* — and a member whose owning type body
    /// neither an export path publishes nor an exported value of that type
    /// carries (the declaring file's token-level approximation is in-file by
    /// construction, another file's uses are enumerated through the receiver
    /// only when they can be proven, and no other file can form a *binding to
    /// the body* at all).
    ///
    /// **The value-export route** (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`): that
    /// last clause holds for a body **nothing** publishes, but publishing the
    /// body is not the only way another file reaches its members. A module that
    /// exports a **value of that type** — `export const box = new Box()`,
    /// `export function make(): Box` — gives a closed importer a route this
    /// edge does not read: `import { box } from './lib'; box.run()` never names
    /// the body, so no export row of the declaring file sources it, the
    /// type-side edge answers `false`, and the occurrence scan would need value
    /// flow to prove the far receiver. Left at that, the layer answers a
    /// **partial edit**: the declaring file's token alone while the closed
    /// importer keeps the member's old spelling, which the reference then
    /// reports as `TS2339` on that importer.
    ///
    /// The arbitrated repair (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`, named in
    /// `docs/arkts-lsp.md`) is **fail closed for every
    /// shape the enumeration reaches** — the caveat below is part of the claim,
    /// not a footnote to it:
    /// [`Self::member_body_reachable_from_another_file`] gains
    /// disjuncts that ask [`Self::member_value_export_route`] whether the
    /// declaring module publishes such a value, and one that does is treated as
    /// reachable from another file, so the predicate answers `true` and the
    /// **incomplete** table refuses with its own message. How the **complete**
    /// table answers is the route's far receiver, and split the route
    /// there:
    ///
    /// * a **value binding** (`export const box = new Box()`) is refused in every
    ///   table state as well (`prepareRename` `null`, `rename`
    ///   [`crate::features::rename::IncompleteProject`]) — a shape refusal the
    ///   request layer consults independently of the table — because the receiver
    ///   proof cannot follow an imported **name** to a value declarator's type,
    ///   so no preload makes the enumeration find that receiver;
    /// * a **call result** (`export function make(): Box`) is answered once the
    ///   table is complete: the far file's `make().run()` resolves its callee to
    ///   the export row's own declaration and the scan reads that declaration's
    ///   result with the shared reader, so the spelling *is* enumerated, and one
    ///   the reader cannot read keeps failing closed through
    ///   [`Self::first_unprovable_member_use`]
    ///   (`R0-MEMBER-UNPROVABLE-FAR-SPELLING`). Value-flow enumeration is still
    ///   deliberately not implemented; a local downgrade with change annotations
    ///   is a partial `WorkspaceEdit` too, which the R0 rule forbids
    ///   (`docs/arkts-lsp.md`: rename stays fail closed
    ///   rather than trading a partial edit for a wider answer).
    ///
    /// The route is **enumerative over proven value-flow positions**, not a
    /// search for the body's name: an export row is a route when a position this
    /// layer reads proves the body — a declarator's annotation or initializer, a
    /// type position that mentions the body, an exported function's `return`s,
    /// or a function-like body inside a declarator's initializer (see
    /// [`Self::exported_binding_type_is_body`] and
    /// [`Self::function_expression_result_is_type_body`]). A position outside
    /// that list is **not** covered, and no claim of "unconditional fail closed"
    /// may be read beyond it; the real fix for the whole class is
    /// `R2-RENAME-INDEX-FIRST`. The **spelling coverage** of the positions it
    /// does read is the conservative one
    /// (`R0-MEMBER-VALUE-EXPORT-ANNOTATION-GAP`, found by the round-1 review of
    /// this repair): a type position that *mentions* the body anywhere
    /// (`export let box: Box | null`, `export const boxes: Box[]`,
    /// `export const f: () => Box`), an exported function whose body returns a
    /// value that proves the body (`export function make() { return new
    /// Box(); }`), a declarator whose **initializer** proves the body even
    /// beside an annotation this layer cannot parse, and the module's
    /// `export = <expression>` assignment (which the item tree does not model as
    /// an export row at all). Each addition makes the refusal fire **more**
    /// often, never less: a mention is not a proof that the value really carries
    /// an instance, and over-rejecting that way is the accepted cost of the
    /// refusal, which is why every clause is documented by the shape it must not
    /// miss rather than by the shape it proves.
    pub(crate) fn rename_requires_complete_project(
        &self,
        anchor: &Anchor,
        renamed: &[Occurrence],
    ) -> bool {
        // An SDK-owned declaration is refused **whatever the table holds**, and
        // the reason is the declaration's ownership, not an unenumerated
        // importer ([`Self::rename_refuses_sdk_declaration`]). Answering
        // `false` here keeps the table gate from being the mechanism that
        // refuses it: the dedicated refusal is consulted first and reports the
        // SDK-owned message.
        if self.rename_refuses_sdk_declaration(anchor) {
            return false;
        }
        // A member whose same-named accesses in another file cannot be decided
        // is refused whatever the table holds: the undecided candidate is *in*
        // the table, and no preload makes its membership provable
        // ([`Self::first_unprovable_member_use`]). Checked before the table
        // edges so the shape, not the table, is the reason.
        if self.first_unprovable_member_use(anchor).is_some() {
            return true;
        }
        if renamed
            .iter()
            .any(|occurrence| occurrence.uri.as_str() != anchor.file.uri.as_str())
        {
            return true;
        }
        // A **union member** anchor holds one member per constituent: the table
        // is needed when **any** of them is reachable from another file, exactly
        // as the single-member edge above decides it
        // (`R0-MEMBER-RECEIVER-UNION-CARET`).
        if !anchor.union_members.is_empty() {
            return anchor.union_members.iter().any(|(path, name_range)| {
                self.declaration_reachable_from_another_file(path, *name_range)
                    || self.member_body_reachable_from_another_file(path, *name_range)
                    || self.container_member_reachable_from_another_file(path, *name_range)
            });
        }
        match &anchor.target {
            AnchorTarget::Imported { resolved: None, .. } => true,
            AnchorTarget::Imported {
                resolved: Some(_), ..
            } => {
                !matches!(self.rename_mode(anchor), RenameMode::LocalAlias { .. })
                    || self.rename_refuses_exported_local_alias(anchor)
            }
            AnchorTarget::Local { path, name_range } => {
                self.declaration_reachable_from_another_file(path, *name_range)
                    || self.member_body_reachable_from_another_file(path, *name_range)
                    || self.container_member_reachable_from_another_file(path, *name_range)
                    || self.object_property_export_route(anchor).is_some()
            }
        }
    }

    /// Whether renaming `anchor` is refused **whatever the table state**,
    /// because the anchor is the local alias of an import this file's export
    /// surface names (`import { pick as choose } …; export { choose };`).
    ///
    /// The local-alias edit set is the anchor file's own tokens, keyed by the
    /// binding's spans. That set is complete only while the alias is a private
    /// local name; an export clause makes it an exported name other files
    /// bind, and no table state enumerates those importers into a local set:
    ///
    /// * `export { choose }` and `export { choose as choose }` rewrite the
    ///   token that *is* the exported name;
    /// * `export { other as choose }` rewrites the exported name by spelling
    ///   (the clause token resolves to any same-named module-scope binding in
    ///   the occurrence model — the `R0-EXPORT-ALIAS-RENAME` family);
    /// * a re-export clause (`export { choose } from './x'`) rewrites another
    ///   module's imported name;
    ///
    /// so the rename is refused outright rather than answered with an edit
    /// that changes an exported name while the files binding it stay stale
    /// (the fail-closed rename rule: no看似成功的残缺 WorkspaceEdit). The refusal applies to
    /// every export spelling that names the alias, including the ones whose
    /// local rename would happen to stay sound (`export { choose as other }`):
    /// the conservative side is the only one this layer can prove today.
    ///
    /// Identity, not spelling: a clause token counts only when it resolves to
    /// the very binding the anchor is, so a same-named local declaration that
    /// shadows the alias, and a clause naming some other declaration, are not
    /// edges.
    pub(crate) fn rename_refuses_exported_local_alias(&self, anchor: &Anchor) -> bool {
        let AnchorTarget::Imported { binding, .. } = &anchor.target else {
            return false;
        };
        matches!(self.rename_mode(anchor), RenameMode::LocalAlias { .. })
            && self.export_clause_names_alias(anchor, binding)
    }

    /// Whether renaming `anchor` is refused **whatever the table state**,
    /// because its resolved declaration is **SDK-owned**: it lives in a file
    /// the SDK's declaration subroot contains (its ambient surface, or a
    /// module the SDK's package ladder resolved into).
    ///
    /// The SDK is read-only input the loader re-publishes, not project source:
    /// an edit under the subroot is discarded by the next load, and answering
    /// it would report a rename that leaves every published copy of the
    /// declaration stale. The refusal is table-independent by construction — it
    /// reads only the anchor's resolved declaration path and the subroot — so it
    /// fires even on a complete file table; it is the anchor-ownership
    /// counterpart of [`Self::rename_refuses_exported_local_alias`].
    ///
    /// A `Local` anchor (including the SDK's ambient/global declarations the
    /// navigation layer resolves through
    /// [`crate::analysis::module_graph::ModuleGraph::resolve_ambient`]) and a
    /// **resolved** `Imported` anchor are both covered. An unresolved import
    /// proves no declaration path, so it is not this refusal's shape; the
    /// completeness gate owns it.
    pub(crate) fn rename_refuses_sdk_declaration(&self, anchor: &Anchor) -> bool {
        // A **union member** anchor's constituents are all members of the same
        // caret; the refusal fires when **any** of their declaring files is
        // SDK-owned (`R0-MEMBER-RECEIVER-UNION-CARET`).
        if !anchor.union_members.is_empty() {
            return anchor
                .union_members
                .iter()
                .any(|(path, _)| self.snapshot.sdk.owns_declaration_path(path));
        }
        let path = match &anchor.target {
            AnchorTarget::Local { path, .. } => path,
            AnchorTarget::Imported {
                resolved: Some(declared),
                ..
            } => &declared.path,
            AnchorTarget::Imported { resolved: None, .. } => return false,
        };
        self.snapshot.sdk.owns_declaration_path(path)
    }

    /// Whether one of the file's export clauses carries an identifier token
    /// that resolves to this import binding, or a **named re-export clause**
    /// token that spells the binding's name.
    ///
    /// The filter has **two disjuncts, not one identity test**, and the second is
    /// deliberately coarser than the first:
    ///
    /// * the **identity** half is the historical one — an export-clause token
    ///   whose own resolution is this very import binding (`export { choose }`,
    ///   `export { other as choose }`, the `export default`/`export =`/`export *
    ///   as` spellings);
    /// * the **clause-membership** half is 's: a token of a named re-export
    ///   clause (`export { choose } from '../lib'`) no longer resolves to the
    ///   local alias — it names the declaration the clause forwards to, or
    ///   nothing when that forward is refused — so identity alone would miss it.
    ///   The test is therefore spelling plus clause membership
    ///   ([`ReExportCaret`]'s only non-clause answer is `NotClause`), and it is
    ///   **not** a claim that the clause forwards to *this* binding.
    ///
    /// The coarseness is the conservative direction and is kept on purpose: the
    /// clause publishes a name other files can bind, so the local-alias edit set
    /// is short of those importers by construction, and refusing the shape is
    /// what requires. Its only over-refusal is an already-invalid
    /// redeclaration (`import { pick as choose } …; const choose = 9; export
    /// { choose } from './lib';`), which no valid program can write — a
    /// conservative boundary the PR records rather than a behavior to narrow.
    fn export_clause_names_alias(&self, anchor: &Anchor, binding: &ImportBinding) -> bool {
        let text = anchor.file.document.text();
        export_clause_identifiers(&self.tokens(&anchor.file), text)
            .into_iter()
            .any(|range| {
                token_text(text, range) == binding.binding
                    && (matches!(
                        self.anchor_target(
                            &anchor.file,
                            &binding.binding,
                            range.start(),
                        ),
                        Some(AnchorTarget::Imported { binding: named, .. })
                            if named.binding_range == binding.binding_range
                    ) || !matches!(
                        self.re_export_caret(&anchor.file, range.start()),
                        ReExportCaret::NotClause
                    ))
            })
    }
}
