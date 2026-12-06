//! The occurrence posting of one persistent generation,
//! and its overlay-adjusted view.
//!
//! # What a posting is
//!
//! A generation's [`PostingRow`](super::shard::PostingRow)s are the **clause
//! occurrences** of declaration identities: the imported-name token of an
//! import clause that resolves to a declaration, and the two names of a keyed
//! re-export. This module folds those rows into a query structure keyed by the
//! very [`DeclarationSite`] the export rows carry — no name-keyed table, no
//! second resolution, no second declaration list:
//!
//! ```text
//! DeclarationSite { path: "…/a.ets", name_range: 10..13 }  →  [
//!     PostingEntry { target: "…/barrel.ets", range: 20..23, text: "Box", … },
//! ]
//! ```
//!
//! # Why it cannot be a second symbol truth
//!
//! Every row is produced while the catalog assembles a module, by
//! [`ModuleGraph::resolve_binding`] and [`ModuleGraph::forward_target`] — the
//! same readers the catalog's export rows and the rename/references enumeration
//! use. This module **reads persisted rows only**: it does not load a file,
//! parse a document, resolve a name or read a provider
//! ([`SurfaceIndex::occurrence_posting`] is a pure function of the decoded
//! generation). Its key type is the identity type, so a rename asks the same
//! question of the same object the index already publishes.
//!
//! # Coverage, and what it intentionally does not cover
//!
//! An identity is **covered** when some indexed module publishes it as an
//! export row's declaration. A covered identity's posting is the complete set of
//! *indexed modules that spell it in a clause*: a module with a resolving import
//! binding, a module with a keyed re-export, or a module with both.
//!
//! Bare use sites — `Box` in `new Box()` — are deliberately absent. They are
//! body text: persisting them would make a body edit rewrite a module row,
//! which is the one invalidation the per-file surface digest exists to avoid.
//! A consumer resolves them live in the modules the posting names
//! ([`PostingEntry::binding`](super::shard::PostingRow) marks a module it must
//! still load for its alias and use sites). The posting therefore **narrows the
//! files a rename/reference query must read** and answers the clause positions
//! of modules it no longer has to read at all; it never claims an occurrence set
//! the live enumeration would not produce.
//!
//! An identity with **no** posting row and no publishing export row — a private
//! declaration, a type-body member, an object-literal property, an SDK
//! ambient-only name, or a whole-module target — is **not covered**
//! ([`OccurrencePosting::entries`] answers `None`). A consumer must not read
//! `None` as "no occurrences": it falls back to the complete live enumeration.
//! That is the explicit registration the ambient boundary needs, and
//! `docs/arkts-lsp-design.md` records it.
//!
//! # Cross-revision reuse and the overlay-adjusted view
//!
//! A generation is observed at one snapshot revision, but the session's
//! revision moves again on every `didOpen`/`didChange` (the overlay layer) and
//! on some publications that move no index input. Refusing the posting on a
//! revision mismatch would therefore fall back on the live enumeration for
//! every request in an editor session. [`PostingSnapshot`][snapshot] instead
//! proves the generation still describes the captured snapshot and hands the
//! consumer an **adjusted view**:
//!
//! * [`invalidation`](OccurrencePosting::invalidation) takes the host's record
//!   of which **paths moved** after the observation epoch and computes the
//!   modules whose stored rows can no longer be trusted — the moved module
//!   itself and, transitively, every module whose surface was assembled from a
//!   module that moved. The dependency record is the generation's own
//!   [`ModuleRow::consumed`](super::shard::ModuleRow), the same record the
//!   incremental rebuild uses.
//! * [`adjusted`](OccurrencePosting::adjusted) makes a cheap view that excludes
//!   those modules' entries and coverage claims, and exposes their paths as
//!   [`residue_paths`](OccurrencePosting::residue_paths). A consumer answers
//!   the identity's clauses from the trusted rows and runs the live reader on
//!   the residue — the same `referencing_file_occurrences` the whole-table
//!   enumeration runs, so no token is re-classified.
//! * Every unprovable case — no observation epoch, a structural move, a move
//!   log too short to prove the set, an identity published only by a stale
//!   module — answers `None` and keeps the historical live enumeration.
//!
//! [snapshot]: super::persistent_host::PostingSnapshot
//!
//! # An empty or poisoned slot is a fallback too
//!
//! A consumer does not hold a posting directly: the session keeps one in a
//! mutex-guarded slot, so the slot has two failure modes of its own. An **empty**
//! slot means the index is off or no generation has been observed yet; a
//! **poisoned** slot means a lock holder panicked. Both mean "no posting", never
//! "no occurrences": the consumer answers from the complete live enumeration
//! exactly as it does for an uncovered identity. The dispatcher's
//! `posting_for` is that check, and `a_posting_of_a_poisoned_slot_is_discarded`
//! pins the poisoned half so the documentation's claim has a test that can turn
//! red.
//!
//! # Completeness is the module table's, not the catalog's
//!
//! [`OccurrencePosting::is_complete`] asks whether the **module table** is
//! whole (`module_list_complete`: complete project table, every project module
//! loaded, no module cap). A global catalog gap that only shortens an export
//! surface — an unpublished SDK package, a module's export cap, a cut
//! `export *` chain, one unresolved export — is not part of the gate: the
//! affected name is absent from the covered set, so its own query falls back to
//! the live enumeration, while every other identity's posting stays exact.
//! Gating on the full catalog flag would let one such gap disable the posting
//! for a whole ordinary project.
//!
//! # Contradictions fail open, not closed
//!
//! The persisted row carries the declaring token's own name so two rows of one
//! identity can be checked against each other. If they disagree — a hand-edited
//! or future-version file — the identity is dropped from the covered set, which
//! makes every consumer fall back to the live enumeration. A wrong posting can
//! cost pruning, never a position.
//!
//! # No IO
//!
//! Lookups read the in-memory generation. The only provider the crate has is the
//! snapshot's loader, and this module never names it; the query counter
//! ([`OccurrencePosting::lookups`]) exists so a test can prove a consumer did
//! consult the posting rather than silently falling back.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::analysis::imports::catalog::DeclarationSite;
use crate::text::TextRange;

use super::persistent::SurfaceIndex;

/// One occurrence the posting records, in the module that spells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostingEntry {
    /// The module that spells the declaration.
    pub target: PathBuf,
    /// The module's URI spelling, ready for the adapter edge.
    pub uri: String,
    /// The occurrence's byte range.
    pub range: TextRange,
    /// The name the occurrence spells.
    pub text: String,
    /// Whether the module also holds an import binding for the identity, so a
    /// consumer must still resolve its local alias and use sites live.
    pub binding: bool,
    /// The declaration's own name, as persisted: the posting's own consistency
    /// witness (every row of one identity must agree), never a lookup key.
    pub declaration_name: String,
}

/// What one generation's rows hold, shared by the exact posting and every
/// adjusted view derived from it.
///
/// The maps are immutable after [`OccurrencePosting::build`]; an adjusted view
/// clones an [`Arc`] and adds a small delta, so serving an overlay-affected
/// request never re-folds the generation.
#[derive(Debug, Default)]
struct PostingData {
    /// Whether the generation's **module table** is whole: the project table
    /// is complete, every project module was loaded, and no module cap was
    /// reached. A consumer must fall back when it is not: a module the build
    /// could not read is a module whose clauses the posting does not hold.
    ///
    /// It deliberately does **not** include the catalog-wide
    /// [`ImportCoverage::complete`](crate::analysis::imports::catalog::ImportCoverage::complete)
    /// flag. Gaps such as an unpublished SDK package, a module's export cap, a
    /// cut `export *` chain or one unresolved export do not hide a project
    /// module's clauses: a name whose export row is missing simply leaves that
    /// identity out of [`publishers`](Self::publishers), so its query gets
    /// `None` and falls back to the live enumeration, while every other
    /// identity's posting is still exact. Binding the posting to the full flag
    /// made one such gap disable the whole posting on ordinary projects.
    complete: bool,
    /// Identities some indexed module publishes, with the modules that publish
    /// them. An identity is **covered** exactly when it is in this map; the
    /// publisher list is what lets an adjusted view refuse an identity whose
    /// every publisher is stale.
    publishers: BTreeMap<DeclarationSite, Vec<PathBuf>>,
    entries: BTreeMap<DeclarationSite, Vec<PostingEntry>>,
    /// Each indexed module's direct dependency record: the files its row's
    /// assembly read (its own file and the modules its clauses and rows resolve
    /// through), as the generation's [`ModuleRow::consumed`] records it.
    dependencies: BTreeMap<PathBuf, Vec<PathBuf>>,
    /// The inverse of [`dependencies`](Self::dependencies): for each file, the
    /// modules whose rows were assembled from it. The invalidation wave walks
    /// this direction, so computing it once per generation keeps every overlay
    /// adjustment a walk over the affected modules, never over the table.
    consumers: BTreeMap<PathBuf, Vec<PathBuf>>,
    /// Lookups served, for the "did the consumer actually consult it" evidence.
    lookups: AtomicUsize,
}

/// One generation's occurrence posting: the identity-keyed clause occurrences.
///
/// [`adjusted`](Self::adjusted) derives the overlay-adjusted view of the same
/// generation; every other method is the exact posting's answer.
#[derive(Debug, Clone, Default)]
pub struct OccurrencePosting {
    data: Arc<PostingData>,
    /// Present only on an adjusted view; `None` is the exact posting.
    delta: Option<PostingDelta>,
}

/// The modules an adjusted view may not trust, and the files it must read live.
#[derive(Debug, Clone, Default)]
struct PostingDelta {
    /// Modules whose stored rows are excluded: moved themselves, or assembled
    /// from a module that moved.
    stale_modules: BTreeSet<PathBuf>,
    /// Paths the consumer must answer live: the stale modules that are still
    /// part of the captured snapshot's table, plus moved paths outside the
    /// generation (a new open document, a newly published input).
    residue: Vec<PathBuf>,
}

impl OccurrencePosting {
    /// Fold one generation's shard rows into a posting. Pure: reads the decoded
    /// rows and nothing else.
    fn build(index: &SurfaceIndex) -> OccurrencePosting {
        let modules: Vec<&super::shard::ModuleRow> = index.modules().collect();
        let module_targets: BTreeSet<PathBuf> =
            modules.iter().map(|module| module.target.clone()).collect();
        // The identities a generation **publishes**: every export row whose
        // declaration lives in an indexed module. An SDK or package declaration
        // is published by a row too, but the posting cannot describe its
        // occurrences (the SDK is read-only input and its modules are not in the
        // table), so it stays outside the covered set and the live enumeration
        // answers it.
        //
        // The publisher list is kept per identity: an overlay edit that moves a
        // publisher makes that publication claim unprovable, and an adjusted
        // view answers `None` for an identity no trusted module publishes.
        let mut publishers: BTreeMap<DeclarationSite, Vec<PathBuf>> = BTreeMap::new();
        // The dependency record and its inverse come from the generation's own
        // `consumed` pairs, the same record the incremental rebuild uses.
        let mut dependencies: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
        let mut consumers: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
        for module in &modules {
            for export in &module.exports {
                if module_targets.contains(&export.declaration.path) {
                    publishers
                        .entry(export.declaration.clone())
                        .or_default()
                        .push(module.target.clone());
                }
            }
            let mut own: Vec<PathBuf> = module
                .consumed
                .iter()
                .map(|(path, _)| path.clone())
                .collect();
            // The module's own file is part of the row's input even when a
            // persisted row recorded no pair for it.
            own.push(module.target.clone());
            own.sort();
            own.dedup();
            for path in &own {
                consumers
                    .entry(path.clone())
                    .or_default()
                    .push(module.target.clone());
            }
            dependencies.insert(module.target.clone(), own);
        }
        for rows in publishers.values_mut() {
            rows.sort();
            rows.dedup();
        }
        for rows in consumers.values_mut() {
            rows.sort();
            rows.dedup();
        }
        let mut entries: BTreeMap<DeclarationSite, Vec<PostingEntry>> = BTreeMap::new();
        let mut names: BTreeMap<DeclarationSite, String> = BTreeMap::new();
        let mut contradicted: BTreeSet<DeclarationSite> = BTreeSet::new();
        for module in &modules {
            for posting in &module.postings {
                let identity = posting.declaration();
                if !publishers.contains_key(&identity) {
                    continue;
                }
                match names.get(&identity) {
                    Some(name) if *name != posting.declaration_name => {
                        contradicted.insert(identity);
                        continue;
                    }
                    Some(_) => {}
                    None => {
                        names.insert(identity.clone(), posting.declaration_name.clone());
                    }
                }
                entries.entry(identity).or_default().push(PostingEntry {
                    target: module.target.clone(),
                    uri: module.uri.clone(),
                    range: TextRange::new(posting.start.into(), posting.end.into()),
                    text: posting.text.clone(),
                    binding: posting.binding,
                    declaration_name: posting.declaration_name.clone(),
                });
            }
        }
        for identity in contradicted {
            publishers.remove(&identity);
            entries.remove(&identity);
        }
        for rows in entries.values_mut() {
            rows.sort_by(|left, right| {
                left.target
                    .cmp(&right.target)
                    .then_with(|| left.range.start().cmp(&right.range.start()))
                    .then_with(|| left.range.end().cmp(&right.range.end()))
            });
            rows.dedup();
        }
        OccurrencePosting {
            // The posting needs the **module table**, not the export surface:
            // see [`OccurrencePosting::is_complete`] for why every other
            // coverage gap is harmless to it.
            data: Arc::new(PostingData {
                complete: index.coverage().module_list_complete,
                publishers,
                entries,
                dependencies,
                consumers,
                lookups: AtomicUsize::new(0),
            }),
            delta: None,
        }
    }

    /// The clause occurrences of `identity`, or `None` when this view does not
    /// cover it and the caller must use the complete live enumeration.
    ///
    /// A covered identity with no clause occurrence answers `Some(&[])`: "no
    /// module names it in an import or re-export clause" is a real answer, not a
    /// missing one.
    ///
    /// On an adjusted view the answer borrows nothing: it drops the rows of
    /// modules the view cannot prove current and answers `None` when every
    /// publisher of the identity is stale, so the caller falls back to the live
    /// enumeration. Either way the returned rows are the exact posting rows;
    /// the view never rewrites one.
    pub fn entries(&self, identity: &DeclarationSite) -> Option<Cow<'_, [PostingEntry]>> {
        self.data.lookups.fetch_add(1, Ordering::Relaxed);
        let publishers = self.data.publishers.get(identity)?;
        let Some(delta) = &self.delta else {
            return Some(Cow::Borrowed(
                self.data
                    .entries
                    .get(identity)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            ));
        };
        // An identity is covered only while some **trusted** module still
        // publishes it: a stale publisher may have stopped publishing it, and a
        // stale module may have started.
        if !publishers
            .iter()
            .any(|module| !delta.stale_modules.contains(module))
        {
            return None;
        }
        if delta.stale_modules.is_empty() {
            return Some(Cow::Borrowed(
                self.data
                    .entries
                    .get(identity)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            ));
        }
        Some(Cow::Owned(
            self.data
                .entries
                .get(identity)
                .map(|rows| {
                    rows.iter()
                        .filter(|row| !delta.stale_modules.contains(&row.target))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
        ))
    }

    /// The paths an adjusted view does **not** prove: the consumer must answer
    /// them with the live occurrence reader.
    ///
    /// Empty on the exact posting, which proves every file it names. The paths
    /// are already restricted to the captured snapshot's table; a path the
    /// snapshot no longer knows contributes nothing live either.
    pub fn residue_paths(&self) -> &[PathBuf] {
        self.delta
            .as_ref()
            .map(|delta| delta.residue.as_slice())
            .unwrap_or(&[])
    }

    /// Whether this value is an overlay-adjusted view rather than the exact
    /// generation's posting. Measurement and tests only; it never changes an
    /// answer (`entries` and `residue_paths` already carry the contract).
    pub fn is_adjusted(&self) -> bool {
        self.delta.is_some()
    }

    /// The modules whose stored rows a moved input invalidates, computed from
    /// the generation's own dependency record.
    ///
    /// A module is stale when its own file, or a module whose surface its row
    /// was assembled from, moved after the observation. The wave walks the
    /// `consumers` inverse: once a module's surface may have moved, every
    /// module that consumed it is stale too — exactly the invalidation the
    /// targeted rebuild applies, so the posting and the rebuild agree on which
    /// rows a document edit can change.
    pub fn invalidation(&self, moved: &BTreeSet<PathBuf>) -> BTreeSet<PathBuf> {
        let mut stale: BTreeSet<PathBuf> = BTreeSet::new();
        let mut work: Vec<PathBuf> = moved.iter().cloned().collect();
        while let Some(path) = work.pop() {
            let Some(consumers) = self.data.consumers.get(&path) else {
                continue;
            };
            for module in consumers {
                if stale.insert(module.clone()) {
                    // The module's own surface may have moved, so the modules
                    // that consumed it are prompted in turn.
                    work.push(module.clone());
                }
            }
        }
        stale
    }

    /// This generation's posting with an overlay adjustment: `stale_modules`
    /// rows are excluded and `residue` names the files the consumer must read
    /// live.
    ///
    /// Cheap by construction: the heavy maps are shared through an [`Arc`], so
    /// an overlay-affected request pays one allocation for the delta, never a
    /// re-fold of the generation.
    pub fn adjusted(
        &self,
        stale_modules: BTreeSet<PathBuf>,
        residue: Vec<PathBuf>,
    ) -> OccurrencePosting {
        OccurrencePosting {
            data: Arc::clone(&self.data),
            delta: Some(PostingDelta {
                stale_modules,
                residue,
            }),
        }
    }

    /// Whether the generation's **module table** is whole, the posting's own
    /// completeness condition (not the catalog-wide `complete` flag).
    ///
    /// True when the project table is complete, every project module loaded and
    /// no module cap was reached. Non-structural gaps (an unpublished SDK
    /// package, an export cap, a cut `export *` chain, an unresolved export)
    /// leave the affected identity uncovered — `entries` answers `None` for it —
    /// instead of disabling the posting for every other identity.
    pub fn is_complete(&self) -> bool {
        self.data.complete
    }

    /// How many identities the posting can answer for.
    pub fn covered_count(&self) -> usize {
        self.data.publishers.len()
    }

    /// How many clause occurrences it holds.
    pub fn entry_count(&self) -> usize {
        self.data.entries.values().map(Vec::len).sum()
    }

    /// How many modules the generation's dependency record covers.
    pub fn module_count(&self) -> usize {
        self.data.dependencies.len()
    }

    /// How many lookups it served. Measurement state: a test uses it to prove a
    /// consumer consulted the posting rather than falling back.
    pub fn lookups(&self) -> usize {
        self.data.lookups.load(Ordering::Relaxed)
    }
}

impl SurfaceIndex {
    /// Fold this generation's rows into an occurrence posting.
    ///
    /// Zero provider IO by construction: the generation is decoded and resident,
    /// and this function reads only its rows. It never loads a module, parses a
    /// document or consults the snapshot.
    pub fn occurrence_posting(&self) -> OccurrencePosting {
        OccurrencePosting::build(self)
    }
}
