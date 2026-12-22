use super::*;

impl<'a> Navigation<'a> {
    /// Whether the declaration at `name_range` of `declaring` is a **nested
    /// lexical binding**: it cannot be named by another module's import, a
    /// re-export row or a qualified access, so its occurrence set is its own
    /// document's tokens.
    ///
    /// The exclusions are the identities with a real cross-file route: SDK
    /// declarations (ambient/global spellings), type-body members (receiver
    /// proofs and the candidate scan), namespace/enum children (the qualified
    /// reader), object-literal properties (the literal's own spellings) and
    /// module-scope declarations (import bindings and re-export entries).
    /// Constructor parameter properties can be both lexical parameters and
    /// externally visible members; until that dual identity is modelled
    /// explicitly, every type/container body stays conservative.
    pub(super) fn declaration_is_provably_local(
        &self,
        declaring: &Arc<LoadedModule>,
        name_range: TextRange,
    ) -> bool {
        let identity_name = token_text(declaring.document.text(), name_range).to_string();
        !self.is_sdk_declaration(&declaring.path)
            && declaring.tree.package.is_none()
            && member_declaration(declaring, name_range).is_none()
            && container_member(declaring, name_range).is_none()
            && self
                .object_literal_declaration_property(declaring, name_range, &identity_name)
                .is_none()
            && !module_scope_identity(declaring, name_range)
            && binding_at(&declaring.scope, name_range.start())
                .is_some_and(|binding| binding.identity == name_range)
            && !containers(declaring)
                .iter()
                .any(|container| container.range.contains(name_range.start()))
    }

    pub(super) fn this_occurrences(
        &self,
        declaring: &Arc<LoadedModule>,
        name_range: TextRange,
        scope: OccurrenceScope<'_>,
    ) -> Vec<Occurrence> {
        let Some(body) = type_bodies(declaring)
            .into_iter()
            .find(|body| body.identity == name_range)
        else {
            return Vec::new();
        };
        if !Self::scope_admits(scope, &declaring.path) {
            return Vec::new();
        }
        let tokens = self.tokens(declaring);
        tokens
            .iter()
            .enumerate()
            .filter(|&(index, token)| {
                token.kind == crate::syntax::TokenKind::Ident
                    && token_text(declaring.document.text(), token.range) == "this"
                    && self
                        .this_type_body(declaring, &tokens, index)
                        .is_some_and(|(owner, _)| owner.identity == body.identity)
            })
            .map(|(_, token)| Occurrence {
                uri: declaring.uri.clone(),
                range: token.range,
                role: Role::Use,
                renamable: false,
                text: String::new(),
                edit: EditShape::Plain,
            })
            .collect()
    }

    /// Occurrences of a resolved declaration: the declaring file's token scan
    /// plus every importer binding and re-export that resolves to it — over the
    /// files `scope` admits.
    ///
    /// `module_alias` is the name the query spells a **whole-module** target by,
    /// or `None` when the identity is a declaration. A module is one
    /// identity per **module** reached under one name per binding, so
    /// `import * as ns from './m'` and `import * as other_ns from './m'` — and,
    /// symmetrically, the rows that publish those names — are separate symbols,
    /// and the enumeration answers only the sites whose own name is
    /// `module_alias`'s. For a declaration the parameter admits every site: an
    /// aliased import and a re-export alias of one declaration are that
    /// declaration's own symbol whatever each site spells.
    ///
    /// In [`OccurrenceScope::Document`] the declaring file joins only when it
    /// **is** that document: a use in another document reads nothing from its
    /// tokens, so loading and scanning them would be exactly the project-wide
    /// work this issue removes. The identity work that cannot be skipped — the
    /// re-export chain the anchor resolved, the member/qualified spellings a
    /// candidate file must ask about — still runs, because the scope narrows
    /// *where* occurrences may be found, never *what* makes two tokens one
    /// symbol.
    pub(super) fn declaration_occurrences(
        &self,
        identity: &SymbolIdentity,
        scope: OccurrenceScope<'_>,
        module_alias: Option<&str>,
    ) -> Vec<Occurrence> {
        let SymbolIdentity::Declaration { path, name_range } = identity else {
            return Vec::new();
        };
        let Some(declaring) = self.graph.load(path) else {
            return Vec::new();
        };
        let member = member_declaration(&declaring, *name_range);
        let identity_name = token_text(declaring.document.text(), *name_range).to_string();
        // A **namespace/enum child** and an **object-literal property** are
        // symbol identities no module-scope clause can name: an import binding,
        // a re-export row and a publication all target a module-scope
        // declaration (the container itself, or the literal's binding), never a
        // child of either. The module-scope enumeration below would therefore
        // load every file of the table to find nothing — the same N-growth the
        // type-body member skip removes. Their own cross-file
        // routes are the qualified reader and the literal's in-file spellings.
        let container = container_member(&declaring, *name_range);
        let property =
            self.object_literal_declaration_property(&declaring, *name_range, &identity_name);
        // A nested lexical binding cannot be named by another module's import
        // or qualified access. Keep the same identity reader, but avoid asking
        // every unrelated file to prove that negative. Members and namespace/
        // enum children have their own cross-file routes; an unbound identity
        // (including a whole-module target) must retain the requested scope.
        let local_binding = module_alias.is_none()
            && !self.snapshot.member_candidate_generation_disabled()
            && self.declaration_is_provably_local(&declaring, *name_range);
        let scope = if local_binding && matches!(scope, OccurrenceScope::Table) {
            OccurrenceScope::Document(&declaring.path)
        } else {
            scope
        };
        let mut raw = Vec::new();
        let declaring_admitted = Self::scope_admits(scope, &declaring.path);
        if declaring_admitted {
            raw.extend(self.declaration_group(path, *name_range));
        }
        // The name to scan the declaring file by: the top-level item whose
        // name token is the group identity, or — when the declaration is not
        // top-level (a class/struct member reached through the
        // document-symbol fallback) — the name of the same-named document
        // symbol. Whole-module targets (namespace/star imports) have
        // neither; uses spell the local binding names.
        let declaring_name = declaring_name(&declaring, *name_range);
        // Whether this identity is a **type body's member** (a class, struct,
        // interface or annotation child) rather than a module-scope binding.
        // The answer decides both halves below: the member's cross-file scan is
        // candidate-scoped, and the module-scope import/export
        // enumeration is skipped, because an import binding, a re-export row or
        // a publication can only name a module-scope declaration — never a
        // member of a type body — so that walk could contribute no occurrence
        // and only cost one module load per file of the table.
        if let Some(name) = declaring_name {
            if declaring_admitted {
                raw.extend(self.scan_file(&declaring, &name, identity));
            }
            // A package sibling spells the declaration without an import or an
            // export clause: the module-scope enumeration below cannot reach
            // those bare uses, so the package scan adds them.
            if member.is_none() && container.is_none() && property.is_none() {
                raw.extend(self.package_uses_in_other_files(&declaring, identity, scope));
            }
            // A type-body member's set has a second half the declaring file's
            // token approximation cannot reach: the same member's uses in the
            // other files of the table (see
            // [`Self::member_uses_in_other_files`], scoped). A member of an
            // unexported type body has none — no other file can bind the
            // declaration.
            if let Some((member, class)) = member {
                let member_name = member.name.clone();
                raw.extend(
                    self.member_uses_in_other_files(&declaring, member, class, &member_name, scope)
                        .uses,
                );
            }
        }
        // A **qualified member** — a namespace's or enum's child, or a
        // module-scope export reached through a whole-module target — used from
        // another file through a qualifier (`import { NS } from './lib'; NS.v`
        // and `import * as ns from './lib'; ns.pick`, the alias and re-export
        // spellings of the target alike). Neither shape is an import binding or
        // a re-export row, so the enumeration below cannot see it; the
        // qualifier is resolved instead
        // (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`).
        raw.extend(self.qualified_member_uses_in_other_files(&declaring, *name_range, scope));
        // The property's own file's spellings: the key token and every access,
        // pattern key or string key this layer proves reads it. A property
        // cannot cross files without the literal's value being bindable
        // elsewhere, which [`Self::object_property_export_route`] refuses.
        if declaring_admitted && property.is_some() {
            raw.extend(self.object_property_occurrences(&declaring, &identity_name, *name_range));
        }
        // The SDK's **ambient/global** declarations (`Text`, `Column`, …) are
        // never imported, so the import/export enumeration below can never see
        // their uses: an ambient name is spelled bare and only the ambient
        // index answers it ([`Self::ambient_target`]). When the declaration is
        // one of them, every other file the scope admits is re-asked the same
        // bare-name question — the token a local binding or an import shadows
        // resolves elsewhere and stays out. The same holds for a **member** of
        // an SDK declaration (`hilog.info`, `ohos.ability.start`): a
        // qualified member use is neither an import binding nor a re-export
        // entry, so the enumeration below cannot see it either. The
        // declaration file, not the global-name index, is what decides —
        // `api/@ohos.*.d.ts` is SDK-owned without being an ambient global.
        let ambient_scan = self
            .is_sdk_declaration(path)
            .then(|| self.ambient_uses_in_other_files(&declaring, identity, scope));
        let ambient_only = ambient_scan.as_ref().is_some_and(|scan| scan.global_only);
        if let Some(scan) = ambient_scan {
            raw.extend(scan.occurrences);
        }
        // Other files the snapshot holds: import bindings resolving to the
        // symbol and re-export entries pointing at it. The enumeration is the
        // whole **file table** (`known_paths`: the published inputs plus the
        // open documents), not only the open documents, so a project whose
        // inputs were preloaded (roadmap R1) also rewrites an importer that is
        // closed on disk. An importer left behind is the silent partial rename
        // the roadmap's R0 completion rule forbids; the safety gate that keeps
        // this enumeration honest lives in
        // [`Self::rename_requires_complete_project`]. The scope is what a
        // reverse query narrows when its answer cannot leave one document.
        // With a persistent generation of this very snapshot, the posting
        // names every indexed module whose **clause** resolves to the identity
        // and carries those clause positions; a module it marks `binding` is
        // still loaded for its local alias and use sites, which are body text
        // the generation deliberately does not hold. The posting's key is the
        // declaration identity itself, so this is the same question the export
        // rows already answer — not a second symbol table. `None` (no
        // generation, another snapshot, an uncovered identity, a whole-module
        // target) keeps the historical whole-table enumeration unchanged.
        // A type-body member is outside the module-scope clause surface: no
        // import binding's resolved `name_range` is a member's, and no export
        // row's target is one. The enumeration would therefore load every file
        // of the table (and resolve every import of it) to find nothing — the
        // exact N-growth this issue removes — while the member's candidates
        // above already cover every file that can spell it.
        // The same skip covers the **namespace/enum child** and the
        // **object-literal property** (`container`/`property`): neither is a
        // module-scope declaration, so no import binding's resolved
        // `name_range` and no export row's target can be theirs. A
        // namespace/enum child's cross-file uses are the qualified reader
        // above; a literal property's are its own file's spellings plus the
        // every-state route refusal.
        if member.is_none() && container.is_none() && property.is_none() && !ambient_only {
            let mut qualified_aliases = BTreeSet::new();
            // The posting is the *exact* generation's, or an overlay-adjusted
            // view of it. Both answer with the same rows: the
            // adjusted view drops the rows of modules the captured snapshot's
            // move record invalidated and names them in `residue_paths`, which
            // the loop below answers with the live reader.
            let posting = match (self.posting, module_alias) {
                (Some(posting), None) if posting.is_complete() => Some(posting),
                _ => None,
            };
            let posted = posting.and_then(|posting| {
                posting.entries(&DeclarationSite {
                    path: path.clone(),
                    name_range: *name_range,
                })
            });
            match &posted {
                Some(entries) => record_clause_posting_hit(entries.len()),
                None => record_clause_posting_miss(),
            }
            match posted {
                Some(entries) => {
                    let mut bound_targets: BTreeSet<PathBuf> = BTreeSet::new();
                    for entry in entries.iter() {
                        if !Self::scope_admits(scope, &entry.target) {
                            continue;
                        }
                        // The declaring file's own spellings are the group and
                        // token scans above; the live enumeration skips it too.
                        if path_key(&entry.target) == path_key(path) {
                            continue;
                        }
                        raw.push(Occurrence {
                            uri: entry.uri.clone(),
                            range: entry.range,
                            role: Role::ImportSpecifier,
                            renamable: true,
                            text: entry.text.clone(),
                            edit: EditShape::Plain,
                        });
                        // A published alias is also spellable through a
                        // whole-module target of the module that publishes it; that
                        // reading is not a clause of this file, so the qualified
                        // reader answers it for each published name (dedup keeps
                        // repeats harmless). Only a **publication** row (`binding`
                        // false) carries a published name: an import-binding row's
                        // text is the clause's imported/local token, which the live
                        // enumeration never asks the qualified reader about.
                        if !entry.binding && entry.text != identity_name {
                            Self::remember_qualified_alias(&mut qualified_aliases, &entry.text);
                        }
                        // One load per module however many clause rows it has.
                        if entry.binding && bound_targets.insert(entry.target.clone()) {
                            let Some(file) = self.graph.load(&entry.target) else {
                                continue;
                            };
                            raw.extend(self.referencing_file_occurrences(
                                &declaring,
                                &file,
                                path,
                                *name_range,
                                module_alias,
                                &mut qualified_aliases,
                            ));
                        }
                    }
                    // The overlay-adjusted half: every file the view does not
                    // prove current is answered by the same live reader the
                    // whole-table enumeration would run for it. The rows above
                    // are exact for the trusted modules, so the union is the
                    // complete live answer — never a subset the posting could
                    // not prove.
                    if let Some(posting) = posting {
                        for candidate in posting.residue_paths() {
                            if !Self::scope_admits(scope, candidate)
                                || path_key(candidate) == path_key(path)
                            {
                                continue;
                            }
                            let Some(file) = self.graph.load_clause_candidate(candidate) else {
                                continue;
                            };
                            record_clause_residue_file(file.document.text().len());
                            if file.uri == declaring.uri {
                                continue;
                            }
                            raw.extend(self.referencing_file_occurrences(
                                &declaring,
                                &file,
                                path,
                                *name_range,
                                module_alias,
                                &mut qualified_aliases,
                            ));
                        }
                    }
                }
                None => {
                    let scoped = (module_alias.is_none()
                        && matches!(scope, OccurrenceScope::Table))
                    .then(|| {
                        self.scoped_clause_occurrences(
                            &declaring,
                            *name_range,
                            &identity_name,
                            &mut qualified_aliases,
                        )
                    });
                    match scoped.flatten() {
                        Some(occurrences) => raw.extend(occurrences),
                        None => {
                            record_exact_fallback_scan();
                            for candidate in self.scope_paths(scope) {
                                let Some(file) = self.graph.load_clause_candidate(&candidate)
                                else {
                                    continue;
                                };
                                record_exact_fallback_file(file.document.text().len());
                                if file.uri == declaring.uri {
                                    continue;
                                }
                                raw.extend(self.referencing_file_occurrences(
                                    &declaring,
                                    &file,
                                    path,
                                    *name_range,
                                    module_alias,
                                    &mut qualified_aliases,
                                ));
                            }
                        }
                    }
                }
            }
            for alias in qualified_aliases {
                if alias == identity_name {
                    continue;
                }
                record_qualified_alias_scan(true);
                raw.extend(self.qualified_name_uses_in_other_files(
                    &declaring,
                    &alias,
                    *name_range,
                    scope,
                ));
            }
        } else if ambient_only {
            record_ambient_only_clause_skip();
        }
        raw
    }
}
