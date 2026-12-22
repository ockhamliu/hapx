//! The **cross-file half** of the occurrence scan: one published file's tokens
//! classified against the anchor, the ambient/global spellings the import and
//! export enumeration cannot reach, the member uses in files that never name
//! the declaring body, and the fail-closed probe the rename gate consumes
//! (`R0-MEMBER-UNPROVABLE-FAR-SPELLING`).
//!
//! [`Navigation::ambient_uses_in_other_files`] reads the bare-identifier uses of
//! an ambient declaration, [`Navigation::scan_file`] classifies one file's
//! tokens through the spelling axis, and
//! [`Navigation::member_uses_in_other_files`] enumerates a type-body member's
//! uses in an importer that reaches it through a receiver.
//! [`Navigation::first_unprovable_member_use`] is the fail-closed probe the
//! rename gate consumes: a same-named access in another file this layer cannot
//! resolve to the member's body. [`Navigation::binding_occurrences`] answers an
//! unresolved import binding's local set.
//!
//! The entry ([`scan`](super::scan)) keeps the declaring file's token scan, the
//! ordering and the occurrence-set composition; this module owns the walk over
//! **other** files in the table.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`declaration_lookup`](super::declaration_lookup),
//! [`spelling`](super::spelling), [`anchor`](super::anchor),
//! [`rename_set`](super::rename_set), [`qualified`](super::qualified),
//! [`importers`](super::importers), [`object_literal`](super::object_literal).
use super::{
    Anchor, AnchorTarget, ClassBindings, EditShape, MemberProof, MemberScan, MemberSpelling,
    Navigation, Occurrence, OccurrenceScope, Role, SymbolIdentity, Undecided, UnprovableMemberUse,
    declaration_lookup::{declaring_name, member_at_token, member_declaration},
    record_ambient_candidate_file, record_ambient_candidate_paths,
    spelling::object_literal_property_name,
    tokens::{in_package_header, member_side, token_text},
};
use crate::analysis::item_tree::ExportSource;
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::scope::canonical_identity;
use crate::analysis::symbol::Symbol;
use crate::base_db::path_key;
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;
use std::path::PathBuf;
use std::sync::Arc;

pub(super) struct AmbientScan {
    pub(super) occurrences: Vec<Occurrence>,
    /// The identity is a published ambient global with no module export route.
    /// Module import and re-export clauses therefore cannot name it.
    pub(super) global_only: bool,
}

impl<'a> Navigation<'a> {
    /// The **bare-identifier uses** of an ambient declaration's name in the
    /// other files of the snapshot's table.
    ///
    /// The import/export enumeration above cannot reach these: a name the SDK
    /// publishes as an ambient/global declaration is spelled without an
    /// import, and the only rule that answers such a spelling is the ambient
    /// index ([`Self::ambient_target`], through `anchor_target`). The scan
    /// asks that same question of every same-named, non-property token of
    /// every other published file, so the request path and the occurrence set
    /// can never disagree about which spelling is a use.
    ///
    /// Fail-closed and cheap in the same way the declaring file's scan is: a
    /// token whose receiver is provably another value's property is no global
    /// ([`Self::lexical_identity_token_is_property`]), a token a local binding
    /// or an import shadows resolves elsewhere and is dropped by the identity
    /// match, and a file whose text does not spell the name at all is skipped
    /// before it is lowered.
    pub(super) fn ambient_uses_in_other_files(
        &self,
        declaring: &Arc<LoadedModule>,
        identity: &SymbolIdentity,
        scope: OccurrenceScope<'_>,
    ) -> AmbientScan {
        let SymbolIdentity::Declaration { name_range, .. } = identity else {
            return AmbientScan {
                occurrences: Vec::new(),
                global_only: false,
            };
        };
        let Some(name) = declaring_name(declaring, *name_range) else {
            return AmbientScan {
                occurrences: Vec::new(),
                global_only: false,
            };
        };
        let (candidates, global_only) =
            self.ambient_candidate_paths_for(declaring, &name, identity, scope);
        record_ambient_candidate_paths(candidates.len());
        let mut out = Vec::new();
        for candidate in candidates {
            if candidate == declaring.path {
                continue;
            }
            let Some(text) = self.snapshot.text_for_path(&candidate) else {
                continue;
            };
            if !text.contains(name.as_str()) {
                continue;
            }
            let Some(file) = self.graph.load(&candidate) else {
                continue;
            };
            record_ambient_candidate_file(text.len());
            let tokens = self.tokens(&file);
            for (index, token) in tokens.iter().enumerate() {
                if token.kind != TokenKind::Ident
                    || token_text(&text, token.range) != name
                    || in_package_header(&file, token.range)
                {
                    continue;
                }
                // The **request path's own classification** decides whether
                // this token is a spelling of the name at all
                // ([`Self::token_target`]): a provable property read or an
                // object literal's key answers no target, exactly as it would
                // under the caret. Asking anything else here would let the
                // occurrence set and `textDocument/references` disagree.
                let Some(target) =
                    self.token_target(&file, &tokens, index, &name, token.range.start())
                else {
                    continue;
                };
                if !self.matches_identity(&target, identity) {
                    continue;
                }
                out.push(Occurrence {
                    uri: file.uri.clone(),
                    range: token.range,
                    role: Role::Use,
                    renamable: true,
                    text: name.clone(),
                    edit: EditShape::Plain,
                });
            }
        }
        AmbientScan {
            occurrences: out,
            global_only,
        }
    }

    /// Candidate paths for one global ambient declaration.
    ///
    /// For an ambient identity, the shared documentation generation selects all
    /// known files whose lexed identifiers spell the name, including SDK use
    /// sites outside the declaration group. The declaration group is always
    /// added so the defining token remains available. An identity that is not
    /// ambient keeps the wider SDK candidate rule in
    /// [`Self::member_candidate_paths_for`], because another SDK declaration
    /// may be a real occurrence of an SDK namespace member.
    fn ambient_candidate_paths_for(
        &self,
        declaring: &Arc<LoadedModule>,
        name: &str,
        identity: &SymbolIdentity,
        scope: OccurrenceScope<'_>,
    ) -> (Vec<PathBuf>, bool) {
        let SymbolIdentity::Declaration { path, name_range } = identity else {
            return (Vec::new(), false);
        };
        let declarations = self.graph.resolve_ambient_group(name);
        let is_ambient = declarations
            .iter()
            .any(|site| site.path == *path && site.name_range == *name_range);
        if !is_ambient {
            return (
                self.member_candidate_paths_for(declaring, name, scope),
                false,
            );
        }
        let publishes_identity = declaring
            .tree
            .exports
            .iter()
            .any(|entry| match &entry.source {
                ExportSource::Local(id) | ExportSource::DefaultReference(id) => {
                    declaring.tree.get(*id).is_some_and(|item| {
                        canonical_identity(&declaring.scope, item.name_range) == *name_range
                    })
                }
                ExportSource::Import(_) | ExportSource::ReExport { .. } => self
                    .graph
                    .forward_target(declaring, entry)
                    .is_some_and(|target| target.path == *path && target.name_range == *name_range),
                ExportSource::Star { .. } => false,
            });
        let global_only = declaring.tree.export_assignment.is_none() && !publishes_identity;
        if let OccurrenceScope::Document(document) = scope {
            return (vec![document.to_path_buf()], global_only);
        }
        let Some(spelling_candidates) = self.snapshot.ambient_spelling_candidates(name) else {
            return (
                self.member_candidate_paths_for(declaring, name, scope),
                global_only,
            );
        };
        let mut candidates: Vec<PathBuf> = spelling_candidates
            .into_iter()
            .filter(|candidate| Self::scope_admits(scope, candidate))
            .filter(|candidate| !self.snapshot.sdk.is_other_declaration_tree(candidate, path))
            .collect();
        candidates.extend(
            declarations
                .into_iter()
                .map(|site| site.path)
                .filter(|candidate| Self::scope_admits(scope, candidate)),
        );
        candidates.sort_by_key(|candidate| path_key(candidate));
        candidates.dedup_by(|left, right| path_key(left) == path_key(right));
        (candidates, global_only)
    }

    /// The use sites of a declaring file's own declaration: identifier tokens
    /// spelling its name whose binding resolves to the symbol.
    ///
    /// A **type-body member** identity is classified by member resolution, not
    /// by the lexical rule ([`Self::member_spelling`]): the tokens that *are*
    /// member occurrences — a member's own name token inside a type body, a
    /// property access whose receiver is provably the member's type body
    /// (`this.m`, `new C().m`, `new ns.C().m`, `b.m` where `b: C`), an object
    /// binding pattern key (`const { m } = new C()`), and a string-key access
    /// (`new C()['m']`) — answer the file's member for that name
    /// ([`type_body_descendant`]), whatever lexical binding stays visible there.
    /// That is what keeps the member's own uses in the edit set when a
    /// same-named module-scope declaration shadows them, without dragging in an
    /// access whose receiver this layer cannot prove.
    ///
    /// The tokens this layer does **not** prove keep the historical rule: an
    /// undecidable property access falls back to the lexical rule
    /// ([`Undecided::Lexical`]), an undecidable pattern key or string key is
    /// dropped here and refused by [`Self::first_unprovable_member_use`] — no
    /// lexical rule ever read those spellings, so dropping one would be the
    /// silent partial edit the spelling rule forbids.
    ///
    /// Every *other* token keeps the lexical rule, so a same-named top-level
    /// binding's own declaration and uses stay out of the member's set — and a
    /// top-level binding's rename keeps the historical token scan. The
    /// approximation is per file and deliberately coarse (every same-named
    /// member token of the file is one set, `R0-MEMBER-OCCURRENCE-SCOPE`); the
    /// cross-file half of the set, which cannot use that approximation, lives in
    /// [`Self::member_uses_in_other_files`].
    pub(super) fn scan_file(
        &self,
        file: &Arc<LoadedModule>,
        name: &str,
        identity: &SymbolIdentity,
    ) -> Vec<Occurrence> {
        let text = file.document.text();
        let tokens = self.tokens(file);
        let member = match identity {
            SymbolIdentity::Declaration { name_range, .. } => member_declaration(file, *name_range),
            SymbolIdentity::Binding { .. } => None,
        };
        // The identity a proven member spelling carries: the scanned
        // declaration's own group leader. `member_spelling` has already proved
        // the token reads *this* member, so no same-named token of another body
        // can enter here.
        let member_identity = match identity {
            SymbolIdentity::Declaration { name_range, .. } => Some(*name_range),
            SymbolIdentity::Binding { .. } => None,
        };
        let bindings = match member {
            Some((_, class)) => self.class_bindings(file, file, class),
            None => ClassBindings::default(),
        };
        let proof = member.map(|(member, class)| MemberProof {
            file,
            declaring: file,
            class,
            member,
            side: member_side(&tokens, text, member),
            bindings: &bindings,
        });
        let mut out = Vec::new();
        for (index, token) in tokens.iter().enumerate() {
            if in_package_header(file, token.range) {
                continue;
            }
            let spelling = match &proof {
                Some(proof) => {
                    self.member_spelling(&tokens, index, name, proof, Undecided::Lexical)
                }
                None => None,
            };
            let (range, edit, target) = match spelling {
                Some(MemberSpelling::Member {
                    range,
                    preserve_local,
                    ..
                }) => {
                    let Some(name_range) = member_identity else {
                        continue;
                    };
                    (
                        range,
                        EditShape::of_key(preserve_local),
                        AnchorTarget::Local {
                            path: file.path.clone(),
                            name_range,
                        },
                    )
                }
                // The undecidable pattern spellings are refused by the request
                // path (`first_unprovable_member_use`); no edit is answered for
                // a token this layer cannot prove, and the lexical rule never
                // read it either.
                Some(MemberSpelling::Undecided { .. }) => continue,
                // A token proved to name another symbol: out of the set *and*
                // out of the refusal. Handing it to the lexical rule would let
                // the document-symbol fallback pull it back into the member's
                // set when no same-named binding shields its token.
                Some(MemberSpelling::Excluded) => continue,
                // The lexical fallback of an undecidable property access, and
                // every token that is no member spelling at all.
                Some(MemberSpelling::LexicalRule) | None => {
                    if token.kind != TokenKind::Ident || token_text(text, token.range) != name {
                        continue;
                    }
                    // An object literal's key reads nothing, and — for an
                    // identity that is no type-body member — a property read of
                    // a provably object-valued receiver reads that object's
                    // property: neither is an occurrence of a same-named
                    // lexical binding (`R0-MEMBER-OCCURRENCE-SCOPE`). A
                    // member's own fallback keeps the read, because there the
                    // proof may name a subtype the member is inherited by.
                    let excluded = match proof.is_some() {
                        true => object_literal_property_name(file, &tokens, index, name),
                        false => {
                            self.lexical_identity_token_is_property(&tokens, index, file, name)
                        }
                    };
                    if excluded {
                        continue;
                    }
                    // A shorthand token spells its own property key beside the
                    // local the caret renames: the edit keeps that key
                    // (`{ m }` → `m: new_name`), which the plain replacement
                    // would otherwise rewrite.
                    let edit =
                        EditShape::of_local(self.local_shorthand(file, &tokens, index, name));
                    match self.anchor_target(file, name, token.range.start()) {
                        Some(target) => (token.range, edit, target),
                        None => continue,
                    }
                }
            };
            if !self.matches_identity(&target, identity) {
                continue;
            }
            out.push(Occurrence {
                uri: file.uri.clone(),
                range,
                role: Role::Use,
                renamable: true,
                text: name.to_string(),
                edit,
            });
        }
        out
    }

    /// The candidate files a **member's** other-file scan must read (issue
    /// the files that can spell `name`, or — when the in-memory
    /// candidate index cannot prove its answer — the exact historical
    /// whole-table scope.
    ///
    /// The index is lexical and conservative: it names every file whose text
    /// contains a token spelling the proof can accept, and `None` from it is a
    /// generation that cannot prove anything (disabled, incomplete, over
    /// budget, cancelled), never "no references". A reliable negative is
    /// `Some(empty)`: no file of the table spells the name, so no token of it
    /// can be an occurrence. The generation indexes project text only; an SDK
    /// declaration's own identity keeps the whole table (see
    /// [`Self::member_candidate_paths_for`]).
    pub(super) fn member_candidate_paths_for(
        &self,
        declaring: &Arc<LoadedModule>,
        name: &str,
        scope: OccurrenceScope<'_>,
    ) -> Vec<PathBuf> {
        if let OccurrenceScope::Document(path) = scope {
            return vec![path.to_path_buf()];
        }
        if self.is_sdk_declaration(&declaring.path) {
            // SDK occurrences can live in both project files and other SDK
            // declaration files. The documentation generation's identifier
            // surface covers every known table path, so its lexical posting is
            // the complete candidate superset without loading the whole table.
            // An unavailable surface still keeps the historical exact scope.
            let mut candidates = match self.snapshot.ambient_spelling_candidates(name) {
                Some(paths) => paths,
                None => self.scope_paths(scope),
            };
            candidates.retain(|candidate| {
                Self::scope_admits(scope, candidate)
                    && !self
                        .snapshot
                        .sdk
                        .is_other_declaration_tree(candidate, &declaring.path)
            });
            return candidates;
        }
        match self.snapshot.member_candidate_paths(name) {
            Some(paths) => paths
                .into_iter()
                .filter(|path| Self::scope_admits(scope, path))
                .collect(),
            None => self.scope_paths(scope),
        }
    }

    /// Every same-named spelling of the member declared by `member` in the
    /// **other files** of the table, plus the first spelling whose membership
    /// cannot be decided.
    ///
    /// A file is admitted in three cases: it binds a name of the declaring body
    /// ([`Self::class_bindings`], the historical prefilter — `new Box()`,
    /// `Box.m`, `ns.Box`); it proves at least one spelling of the member
    /// without binding the body at all — the **member-read chain** an exported
    /// value of the declaring module opens (`makeHolder().box.run()`,
    /// `make().run()`), which the receiver proof decides from the member's own
    /// body identity and needs no binding for; or it **spells the name in a
    /// candidate position and proves nothing about it** (the
    /// `Undecided::Refuse` arm of [`Self::member_spelling`] —
    /// `R0-MEMBER-UNPROVABLE-FAR-SPELLING`). The second case is what makes a
    /// cross-file union's access reachable at all; the third is 's.
    ///
    /// The third case is deliberately the **conservative** arbitration: an
    /// undecidable candidate is a file the edit set may have to cover, so
    /// dropping it answers exactly the failing shape — `const f = makeHolder;
    /// f().box.run()` in a page that binds the declaring module's factory but
    /// never names the body — where the declaration-side rename rewrote the
    /// declaring file alone and left the page's spelling stale, while the
    /// access caret already answers `None` for the same token. Deciding the
    /// access positively would need the declarator value flow this layer does
    /// not model (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`), so the honest answer is
    /// the refusal. **No second judgement is introduced**: the change is which
    /// files reach the occurrence axis's existing classification, and the
    /// candidate is the `Undecided::Refuse` answer of the same
    /// [`Self::member_spelling`] / [`Self::receiver_proof`] pair whose
    /// convergence with the caret is the axis's own rule
    /// (`R0-MEMBER-PROOF-CONVERGENCE`) — the access side reads the same
    /// unprovable value/type facts through its anchor readers and answers
    /// `None` for them. The cost is that a same-named access this layer cannot
    /// place anywhere in the table refuses the member's rename — the "may
    /// answer less" side of the R0 rule, not a second answer to the same
    /// question. A file that spells no candidate at all (the overwhelmingly
    /// common case) keeps the historical skip, so no unrelated name turns into
    /// a refusal.
    pub(super) fn member_uses_in_other_files(
        &self,
        declaring: &Arc<LoadedModule>,
        member: &Symbol,
        class: &Symbol,
        name: &str,
        scope: OccurrenceScope<'_>,
    ) -> MemberScan {
        self.member_scan_in_candidate_files(declaring, member, class, name, scope, false)
    }

    /// [`Self::member_uses_in_other_files`] with the one difference the
    /// **refusal** probe needs: `stop_at_unprovable` ends the walk at the first
    /// candidate whose spelling cannot be decided.
    ///
    /// The answer is a predicate ([`Self::first_unprovable_member_use`]): a
    /// single undecidable candidate is the whole result, and the remaining
    /// candidates cannot change it. The occurrence walk must keep reading all
    /// of them — every proven use is part of the edit set — but a refusal that
    /// already holds does not, and a common member name (`type`, `code`) spells
    /// hundreds of candidate files whose proofs are then paid for nothing.
    /// Stopping early keeps the **same** candidate order and the same
    /// `unprovable` answer: only the reads after the first one are dropped.
    fn member_scan_in_candidate_files(
        &self,
        declaring: &Arc<LoadedModule>,
        member: &Symbol,
        class: &Symbol,
        name: &str,
        scope: OccurrenceScope<'_>,
        stop_at_unprovable: bool,
    ) -> MemberScan {
        let mut scan = MemberScan::default();
        let side = self.member_side_of(declaring, member);
        let sdk_member = self.is_sdk_declaration(&declaring.path);
        for candidate in self.member_candidate_paths_for(declaring, name, scope) {
            if candidate == declaring.path {
                continue;
            }
            // SDK members bypass the spelling index. Every supported spelling,
            // including a string key, contains the raw name.
            if sdk_member
                && self
                    .snapshot
                    .text_for_path(&candidate)
                    .is_some_and(|text| !text.contains(name))
            {
                continue;
            }
            let Some(file) = self.graph.load(&candidate) else {
                continue;
            };
            // What the query actually read: the candidate's text, not the
            // table's. This is the counter that must stay flat as unrelated
            // files grow.
            self.snapshot
                .record_member_query_text(file.document.text().len());
            let bindings = self.class_bindings(&file, declaring, class);
            let proof = MemberProof {
                file: &file,
                declaring,
                class,
                member,
                side,
                bindings: &bindings,
            };
            // A file that binds **no name of the declaring body** can still
            // spell the member: an exported value of the declaring module
            // reaches the body through the member reads its result type spells
            // (`makeHolder().box.run()`, `make().run()`), and the receiver proof
            // needs no binding to decide that — the body identity it compares is
            // the member's own.
            //
            // The file's three possible contributions are read before it is
            // skipped, and the **undecidable** one is load-bearing: a
            // file that spells the name in a candidate position and proves
            // nothing is a file the edit set may have to cover, so its
            // candidate must refuse the rename. Skipping it — the historical
            // behavior, which dropped `from_file.unprovable` with the file —
            // answered a **partial** edit: the declaring file's tokens while
            // the far spelling kept the old name, exactly the outcome the R0
            // rule forbids. The caret's own answer for that token is `None` —
            // it reads the same unprovable value/type facts through its anchor
            // readers — so the two sides of one request answer the same
            // question about completeness rather than two. Only a file with
            // nothing to contribute — no binding, no proof, no candidate —
            // keeps the skip, so an unrelated same-named name never turns into
            // a refusal.
            let mut from_file = MemberScan::default();
            self.collect_member_spellings(&mut from_file, &proof, name, Undecided::Refuse);
            if bindings.is_empty() && from_file.uses.is_empty() && from_file.unprovable.is_none() {
                continue;
            }
            scan.uses.extend(from_file.uses);
            if scan.unprovable.is_none() {
                scan.unprovable = from_file.unprovable;
            }
            if stop_at_unprovable && scan.unprovable.is_some() {
                break;
            }
        }
        scan
    }

    /// Whether a same-named **member declaration token** of the proof's file is
    /// a spelling of the member being renamed rather than of another type
    /// body's member.
    ///
    /// Ownership decides it ([`member_at_token`]): the token belongs to the body
    /// that declares it, so a page that declares its own unrelated
    /// `Other { run() {} }` never joins `Box`'s set, and neither does a
    /// subclass's override. A body that does **not** declare the name has no
    /// declaration token of it at all, so the question of inheritance never
    /// arises here — the *receiver* proofs are where heritage is read
    /// ([`other_type_body_proof`]).
    pub(super) fn member_declaration_is_member(
        &self,
        proof: &MemberProof<'_>,
        tokens: &[Token],
        text: &str,
        range: TextRange,
        name: &str,
    ) -> bool {
        member_at_token(proof.file, range.start(), name).is_some_and(|symbol| {
            // The same declaration group **on the same side**: a group that
            // mixes the two sides holds two symbols, and only the member's own
            // side may call the token a spelling of it
            // (`R0-MEMBER-THIS-STATIC-SCOPE`).
            symbol.identity == proof.member.identity
                && member_side(tokens, text, symbol) == proof.side
        })
    }

    /// The first same-named spelling whose membership cannot be decided, if any:
    /// the shape-level refusal of the member rename (see
    /// [`Self::member_uses_in_other_files`] and [`Self::member_spelling`]).
    /// `None` for every anchor that is not a type-body member.
    ///
    /// Both halves are checked: the **declaring file's** undecidable pattern and
    /// string-key spellings (its property accesses keep the lexical rule
    /// instead, so they are never refused here), and every other file's
    /// undecidable spelling of any shape.
    pub(crate) fn first_unprovable_member_use(
        &self,
        anchor: &Anchor,
    ) -> Option<UnprovableMemberUse> {
        self.first_unprovable_member_use_with(anchor, None)
    }

    /// [`Self::first_unprovable_member_use`] with the qualified half reading an
    /// explicit spelling scope.
    ///
    /// A `prepareRename` request already knows the files that spell the names
    /// it may rewrite, so the qualified refusal does not have to build the
    /// shared candidate generation. The member half keeps its own
    /// candidate scope: a member's spellings are not limited to the names the
    /// anchor can read, and its scan owns that proof.
    pub(crate) fn first_unprovable_member_use_with(
        &self,
        anchor: &Anchor,
        candidates: Option<&[PathBuf]>,
    ) -> Option<UnprovableMemberUse> {
        // A **union member** anchor refuses when **any** constituent's own
        // spellings cannot all be decided: answering the decididable
        // constituents' tokens alone would be the partial edit the R0 rule
        // forbids (`R0-MEMBER-RECEIVER-UNION-CARET`). The explicit spelling
        // scope is a single-name question and does not map onto the
        // constituents, so the union keeps its own scope.
        if !anchor.union_members.is_empty() {
            return anchor.union_members.iter().find_map(|(path, name_range)| {
                self.member_unprovable_use(path, *name_range, None)
            });
        }
        let SymbolIdentity::Declaration { path, name_range } = self.identity(anchor) else {
            return None;
        };
        self.member_unprovable_use(&path, name_range, candidates)
    }

    /// The first same-named spelling of the member declared at
    /// `(path, name_range)` whose membership cannot be decided, if any. This is
    /// the per-member half of [`Self::first_unprovable_member_use`].
    fn member_unprovable_use(
        &self,
        path: &std::path::Path,
        name_range: TextRange,
        candidates: Option<&[PathBuf]>,
    ) -> Option<UnprovableMemberUse> {
        let declaring = self.graph.load(path)?;
        // A **container member** (a namespace/enum child) has a cross-file
        // unprovable shape of its own: a qualifier that reaches the declaring
        // module but not the member. Checked before the type-body member walk,
        // which answers `None` for it (`R0-QUALIFIED-MEMBER-CROSS-FILE-USE`).
        if let Some(use_site) =
            self.first_unprovable_qualified_member_use_in(&declaring, name_range, candidates)
        {
            return Some(use_site);
        }
        // An **object-literal property** has the same shape-level refusal for
        // its own uses (`R0-OBJECT-PROPERTY-SYMBOL`); `member_declaration`
        // answers `None` for it, so the probe runs before that early return.
        if let Some(use_site) = self.first_unprovable_object_property_use(&declaring, name_range) {
            return Some(use_site);
        }
        let (member, class) = member_declaration(&declaring, name_range)?;
        let name = member.name.clone();
        let mut scan = MemberScan::default();
        let bindings = self.class_bindings(&declaring, &declaring, class);
        let proof = MemberProof {
            file: &declaring,
            declaring: &declaring,
            class,
            member,
            side: self.member_side_of(&declaring, member),
            bindings: &bindings,
        };
        self.collect_member_spellings(&mut scan, &proof, &name, Undecided::Lexical);
        scan.unprovable.or_else(|| {
            // The refusal is the **rename** gate: it must keep asking the whole
            // table, whatever scope a highlight asked for. It is a
            // predicate, so the walk ends at the first undecidable candidate
            // the remaining candidates cannot change `Some`.
            self.member_scan_in_candidate_files(
                &declaring,
                member,
                class,
                &name,
                OccurrenceScope::Table,
                true,
            )
            .unprovable
        })
    }

    /// Occurrences of an unresolved import binding: the binding token
    /// (the in-file declaration anchor) and its use sites in the same file.
    pub(super) fn binding_occurrences(
        &self,
        anchor: &Anchor,
        specifier: &str,
        binding: &str,
    ) -> Vec<Occurrence> {
        let file = &anchor.file;
        let text = file.document.text();
        let tokens = self.tokens(file);
        let mut out = Vec::new();
        for (index, token) in tokens.iter().enumerate() {
            if token.kind != TokenKind::Ident
                || token_text(text, token.range) != binding
                || in_package_header(file, token.range)
            {
                continue;
            }
            if self.lexical_token_is_property(&tokens, index, file, binding) {
                continue;
            }
            let Some(target) = self.anchor_target(file, binding, token.range.start()) else {
                continue;
            };
            let found = match target {
                AnchorTarget::Imported {
                    binding: found,
                    resolved: None,
                    ..
                } if found.specifier == specifier && found.binding == binding => found,
                _ => continue,
            };
            out.push(Occurrence {
                uri: file.uri.clone(),
                range: token.range,
                role: if token.range == found.binding_range {
                    Role::Declaration
                } else if found.imported_name_range().contains_range(token.range) {
                    // The token spells the imported name (the same word as
                    // the alias for `import { a as a }`), not the local
                    // binding: the local-alias rename set never rewrites it.
                    Role::ImportSpecifier
                } else {
                    Role::Use
                },
                renamable: true,
                text: found.binding.clone(),
                edit: EditShape::Plain,
            });
        }
        out
    }
}
