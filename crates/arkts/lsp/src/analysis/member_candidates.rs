//! The in-memory **member-spelling candidate index**.
//!
//! A reverse table from a spelling to the files whose text can contain it:
//!
//! ```text
//! "sampleKey"  ->  [constants.ets, use_a.ets, use_b.ets]   (sorted)
//! ```
//!
//! A type-body member's reverse query used to materialise every `known_path`,
//! `ModuleGraph::load` each one, resolve every import and lex every token, only
//! to learn that almost none of those files spell the member. With a fixed set
//! of relevant candidates `K`, that work grew with unrelated files `N`. This
//! index supplies the candidate files (or a *reliable negative*: "no file in
//! this table spells this name"), and the navigation family's member/receiver
//! proof decides every token exactly as before.
//!
//! # It is lexical only
//!
//! The index records which *files* contain the byte spelling, never what a
//! spelling means. A query still runs `member_spelling`/`receiver_proof` (the
//! family's one proof) over the candidate files; the index is never consulted
//! for an identity, an anchor, a rename decision or a refusal.
//!
//! The same text generation also records a conservative `:` then `{` token-pair
//! flag for prepareRename's unplaced-shorthand candidates; CST and
//! namespace context refine that superset once per text/ParseConfig, and a
//! language or syntax-feature change invalidates the per-file proof.
//! `ThisGroup::Unknown` requires the pair; every candidate still runs the
//! existing identity and shorthand proof.
//!
//! # Coverage: a provable superset, never a narrowing of the proof
//!
//! [`member_spelling`](crate::features::navigation) accepts two token kinds:
//!
//! * [`TokenKind::Ident`] — a type body's member declaration token, a property
//!   access `recv.m`/`recv?.m`, an object binding pattern key
//!   (`const { m } = …`), and the `C.m`/`this.m` spellings;
//! * [`TokenKind::String`] — a string-key access `recv['m']`. [`string_key_range`]
//!   accepts it when its **raw inner text** equals the name; the index also
//!   decodes ECMAScript escapes (`'\\u006d'`), a superset of what the proof
//!   accepts today and the conservative direction if it widens.
//!
//! No other token kind is accepted: `#m` is not a member spelling, a template
//! without substitution is no string key, and a computed key (`[m]`) spells its
//! expression's identifier, already indexed. A file the extraction does not
//! name can therefore never contain a spelling the proof would accept, so a
//! *missing* candidate can only mean "fall back to the exact full table" (see
//! [`MemberCandidateCell::lookup`]), never "there are no references".
//!
//! # Generations, invalidation and memory
//!
//! The member-spelling table is the snapshot's **project text**: SDK declaration
//! paths are excluded (`AnalysisSnapshot::member_candidate_table_paths`). A
//! declaration file cannot import or re-export a project symbol, and its own
//! uses are other SDK identities, so lexing the platform tree would spend the
//! budget on its largest declarations only to make the generation unusable for
//! the project text it exists for. An SDK declaration's own
//! occurrence query instead uses the complete identifier surface below to select
//! the SDK and project files that can spell the member.
//!
//! The same generation also owns a documentation-and-identifier surface over the
//! snapshot's known files, including SDK declarations. It extracts `{@link}`
//! targets and sorted identifier fingerprints, but does not retain declaration
//! text or per-occurrence strings. The JSDoc postings select documentation
//! references. The fingerprints select global-ambient uses anywhere in the SDK,
//! including use sites outside the declaration group. Fingerprint collisions
//! only add candidates, which the existing exact token identity proof resolves.
//! A complete negative avoids walking the 2,000+ SDK files on every request,
//! while an incomplete or dropped generation takes the exact scan.
//!
//! The cell is **host-owned** and survives revision moves, so a body edit does
//! not rebuild a project-wide text surface. Each file entry pins the `Arc<str>`
//! it was extracted from and is reused while [`Arc::ptr_eq`] says the
//! snapshot's text for that path is the same allocation; a changed file is
//! re-extracted alone. The generation key includes the snapshot revision, input
//! table identity and revision, overlay view, structural epoch, SDK generation
//! and configuration generation, so an unchanged view answers a lookup with one
//! map probe and **no** path enumeration, while a revision move runs one
//! maintenance pass. Path-attributed host changes inspect only their delta;
//! structural changes and expired invalidation history inspect the full table.
//!
//! Memory is accounted in bytes (pinned project text, spellings, JSDoc targets,
//! identifier fingerprints, posting edges and keys). The project member table
//! reserves a conservative transient lexer allowance before asking the lexer to
//! allocate tokens. The documentation pass scans comments and identifiers in
//! place, so it has its own smaller transient bound and never materializes a
//! whole-file token vector. Past
//! [`MemberCandidateLimits::max_bytes`] the generation is
//! **dropped**, the index reports itself unusable, and every query takes the
//! exact full-table fallback; it is rebuilt on the next snapshot if the budget
//! allows. The cell holds at most one generation. The accounting is an
//! over-approximation (a posting edge's path and name bytes per edge), the safe
//! direction for a budget.
//!
//! # Measurement
//!
//! [`MemberCandidateStats`] deterministically counts candidate lookups, entries
//! visited, paths materialised, query text bytes, token lexes,
//! import/class-binding resolves, preparation, maintenance,
//! inspected/re-lexed/removed files, disabled lookups, over-budget resets,
//! incomplete tables, unusable hits and conservative fallbacks. Documentation
//! and ambient-identifier surface files/bytes, cache hit/miss/insert/evict and
//! selected-candidate counts make each candidate step observable without
//! timing. All of it is
//! measurement state: no answer reads it. First preparation is counted under
//! its own name and never folded into query counters; the build is triggered by
//! the first member or documentation query of a generation, never by snapshot
//! creation. Exact declaration and intrinsic-keyword reference-set cache hits,
//! misses, insertions and resident bytes are counted separately, so repeated
//! ArkUI and language-builtin work remains distinguishable without timing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError, RwLock, Weak};

use crate::analysis::doc_links::{DocLinkTarget, parse_links, parse_type_references};
use crate::analysis::module_graph::ModuleGraph;
use crate::base_db::path_key;
use crate::syntax::{ParseConfig, Token, TokenKind, lex};
use crate::text::TextRange;

use super::snapshot::{AnalysisSnapshot, ConfigInputs};

/// The default accounted-byte budget of one resident generation.
///
/// The index is a derived accelerator, not an answer: exceeding the budget can
/// only make a query take the exact full-table fallback, so the budget is a
/// memory bound rather than a semantic knob.
///
/// The bound clears the project member-spelling table plus the sparse JSDoc
/// target postings. Together with the in-place SDK documentation and identifier
/// surface it measured 40,716,082 resident bytes / 41,760,034 peak bytes on the
/// recording project. The documentation extraction does not lex
/// whole SDK files. The budget stays a bound, not an answer: a generation past
/// it is still dropped and the exact fallback still applies.
/// The same constant bounds the rename `spelling_files` cache (see
/// `spelling_files`), so keeping the default at 64 MiB also keeps that cache's
/// ceiling unchanged.
pub const DEFAULT_MEMBER_CANDIDATE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// The budget of the resident member-candidate generation.
///
/// A **zero** budget disables the index: no generation is built and every
/// member query takes the exact full-table fallback. That is the oracle/"index
/// off" shape the equivalence tests compare against (and the negative control
/// for the N-growth budget: with the index off, unrelated files are loaded
/// again). It is a diagnostic budget entry, not a tuning knob to be set from
/// ordinary configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemberCandidateLimits {
    /// The maximum accounted resident bytes. `0` disables the index.
    pub max_bytes: usize,
}

impl Default for MemberCandidateLimits {
    fn default() -> MemberCandidateLimits {
        MemberCandidateLimits {
            max_bytes: DEFAULT_MEMBER_CANDIDATE_MAX_BYTES,
        }
    }
}

impl MemberCandidateLimits {
    /// Limits with `max_bytes` accounted bytes; `0` disables the index.
    pub const fn new(max_bytes: usize) -> MemberCandidateLimits {
        MemberCandidateLimits { max_bytes }
    }
}

/// A plain, `Copy` reading of the session's candidate-index counters.
///
/// Taken without holding the cell's lock: every field is an atomic load, and
/// the reading is a value the caller owns. Every number is measurement state;
/// recording it never changes an answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(debug_assertions, derive(serde::Serialize))]
pub struct MemberCandidateStats {
    /// The generation, spelling and exact-reference admission budget.
    pub budget_bytes: usize,
    /// How many times a generation's first preparation ran (the project member
    /// table was lexed and the JSDoc-target surface was scanned).
    pub first_preparations: usize,
    /// How many times a later snapshot ran incremental maintenance (identity
    /// checks over the file table; only changed files are re-lexed).
    pub incremental_maintenances: usize,
    /// Files compared by the maintenance passes (the sum of each pass's table).
    pub maintenance_files_inspected: usize,
    /// Files re-lexed by maintenance (including every file of a first
    /// preparation).
    pub maintenance_files_relexed: usize,
    /// Bytes of text re-lexed by maintenance.
    pub maintenance_bytes_relexed: usize,
    /// Files dropped from the index because they left the snapshot's table.
    pub maintenance_files_removed: usize,
    /// Generation builds refused because the budget was `0` (index off).
    pub disabled_lookups: usize,
    /// Lookups that could not use the index because no whole generation
    /// existed (a disabled cell, a cancelled refresh, a build over budget, an
    /// incomplete table, a poisoned lock).
    pub cache_misses: usize,
    /// Lookups answered by the exact full-table fallback because the index was
    /// not provable (incomplete, over budget, unusable). This is the
    /// "genuine conservative fallback" counter, separate from a plain miss.
    pub conservative_fallbacks: usize,
    /// Lookups answered from a whole generation.
    pub lookups: usize,
    /// Candidate entries visited: the posting sizes of the looked-up names.
    pub candidate_entries_visited: usize,
    /// Candidate paths materialised for member scans.
    pub paths_materialized: usize,
    /// Text bytes of the candidate files a member scan read.
    pub query_text_bytes: usize,
    /// Files lexed by the query's token memo.
    pub query_lex_files: usize,
    /// Bytes lexed by the query's token memo.
    pub query_lex_bytes: usize,
    /// Files asked for import bindings by `class_bindings`.
    pub class_binding_files: usize,
    /// Import bindings resolved by `class_bindings`.
    pub class_binding_resolves: usize,
    /// Preparations dropped because the accounted bytes exceeded the budget.
    pub budget_fallbacks: usize,
    /// Preparations that saw a table path with no readable text, so the
    /// generation cannot prove absence.
    pub incomplete_tables: usize,
    /// The resident accounted bytes of the current generation (`0` when none).
    #[cfg_attr(debug_assertions, serde(skip_serializing))]
    pub resident_bytes: usize,
    /// Current candidate-owned text pins, including the active preparation.
    #[cfg_attr(debug_assertions, serde(skip_serializing))]
    pub pinned_text_bytes: usize,
    /// Current preparation's resident accounting plus its extraction allowance.
    #[cfg_attr(debug_assertions, serde(skip_serializing))]
    pub in_flight_bytes: usize,
    /// Maximum preparation accounting including the conservative lexer allowance.
    #[cfg_attr(debug_assertions, serde(skip_serializing))]
    pub preparation_peak_bytes: usize,
    /// The file entries of the current generation (`0` when none).
    #[cfg_attr(debug_assertions, serde(skip_serializing))]
    pub resident_files: usize,
    /// The distinct spellings of the current generation (`0` when none).
    #[cfg_attr(debug_assertions, serde(skip_serializing))]
    pub resident_names: usize,
    /// Spelling-file lookups answered from the revision-keyed lexical cache.
    pub spelling_cache_hits: usize,
    /// Spelling-file lookups that had to scan the table's text once.
    pub spelling_cache_misses: usize,
    /// Declaration reference requests answered from the exact-view cache.
    pub member_reference_cache_hits: usize,
    /// Declaration reference requests that had to perform the live scan.
    pub member_reference_cache_misses: usize,
    /// Exact reference sets currently retained.
    pub member_reference_cache_entries: usize,
    /// Accounted bytes retained by exact reference sets and their view key.
    pub member_reference_cache_bytes: usize,
    /// Exact reference sets removed by LRU, view replacement, or budget change.
    pub member_reference_cache_evictions: usize,
    /// Exact reference sets refused because the member-candidate partition had
    /// no room for them.
    pub member_reference_cache_rejected_admissions: usize,
    /// Cache lookups rejected because a semantic input view moved.
    pub member_reference_cache_view_rejections: usize,
    /// Exact declaration reference sets installed in the cache.
    pub member_reference_cache_inserts: usize,
    /// Exact reference hits reached after the session's global revision moved
    /// while the semantic project/SDK/configuration view stayed equal.
    pub member_reference_cache_revision_reuses: usize,
    /// Intrinsic-keyword reference requests answered from the exact-view cache.
    pub intrinsic_reference_cache_hits: usize,
    /// Intrinsic-keyword reference requests that had to perform the live scan.
    pub intrinsic_reference_cache_misses: usize,
    /// Intrinsic-keyword lookups rejected because the semantic view moved.
    pub intrinsic_reference_cache_view_rejections: usize,
    /// Exact intrinsic-keyword reference sets installed in the cache.
    pub intrinsic_reference_cache_inserts: usize,
    /// Intrinsic-keyword cache hits after a revision-only move.
    pub intrinsic_reference_cache_revision_reuses: usize,
    /// Accounted bytes held by declaration and intrinsic exact-reference rows.
    #[cfg_attr(debug_assertions, serde(skip_serializing))]
    pub exact_reference_cache_resident_bytes: usize,
    /// Exact reference sets refused because one entry exceeded the cache bound.
    pub exact_reference_cache_rejected_admissions: usize,
    /// Documentation files whose JSDoc links were extracted by this cell.
    pub documentation_surface_files: usize,
    /// Text bytes read while extracting those JSDoc links.
    pub documentation_surface_bytes: usize,
    /// Documentation-candidate lookups answered by a complete generation.
    pub documentation_cache_hits: usize,
    /// Documentation-candidate lookups that required the exact SDK fallback.
    pub documentation_cache_misses: usize,
    /// Documentation-index file entries inserted.
    pub documentation_index_inserts: usize,
    /// Documentation-index file entries replaced, removed, or dropped with a
    /// generation.
    pub documentation_index_evictions: usize,
    /// Candidate paths selected from a documentation posting.
    pub documentation_selected_candidates: usize,
    /// Documentation files whose JSDoc type expressions were indexed.
    pub jsdoc_type_index_files: usize,
    /// Type-identifier segments retained in JSDoc candidate postings.
    pub jsdoc_type_index_identifiers: usize,
    /// Documentation files indexed by the generation-aware type parser.
    pub jsdoc_type_query_files: usize,
    /// Type expressions parsed during the build of a file index.
    pub jsdoc_type_query_references: usize,
    /// Type identifier segments parsed during a file-index build.
    pub jsdoc_type_query_identifiers: usize,
    /// Parsed type identifier segments resolved to shared declarations.
    pub jsdoc_type_resolved_targets: usize,
    /// Parsed type identifier segments with no proven declaration.
    pub jsdoc_type_unresolved_targets: usize,
    /// Type-candidate lookups answered by a complete generation.
    pub jsdoc_type_candidate_cache_hits: usize,
    /// Type-candidate lookups requiring the exact documentation fallback.
    pub jsdoc_type_candidate_cache_misses: usize,
    /// JSDoc index lookups answered by the parse-generation cache.
    pub jsdoc_type_parse_cache_hits: usize,
    /// JSDoc index lookups that built a missing parse generation.
    pub jsdoc_type_parse_cache_misses: usize,
    /// Parse-generation entries evicted or refused by the byte/entry bound.
    pub jsdoc_type_parse_cache_evictions: usize,
    /// Candidate paths selected specifically by type-expression postings.
    pub jsdoc_type_selected_candidates: usize,
    /// Accounted bytes retained by type-expression postings.
    pub jsdoc_type_resident_bytes: usize,
    /// SDK files whose identifier fingerprints were built or updated.
    pub ambient_spelling_surface_files: usize,
    /// SDK text bytes read while building identifier fingerprints.
    pub ambient_spelling_surface_bytes: usize,
    /// Ambient-spelling lookups answered by a complete generation.
    pub ambient_spelling_cache_hits: usize,
    /// Ambient-spelling lookups that required the exact SDK fallback.
    pub ambient_spelling_cache_misses: usize,
    /// SDK candidate paths selected by an ambient identifier fingerprint.
    pub ambient_spelling_selected_candidates: usize,
    /// Accounted bytes of the revision-keyed spelling-file cache.
    pub spelling_cache_bytes: usize,
}

impl MemberCandidateStats {
    /// All resident sub-owners charged to the one member-candidate partition.
    pub const fn accounted_partition_bytes(&self) -> usize {
        self.resident_bytes
            .saturating_add(self.spelling_cache_bytes)
            .saturating_add(self.member_reference_cache_bytes)
    }
}

/// The atomic counter store behind [`MemberCandidateStats`].
#[derive(Debug, Default)]
struct CounterStore {
    first_preparations: AtomicUsize,
    incremental_maintenances: AtomicUsize,
    maintenance_files_inspected: AtomicUsize,
    maintenance_files_relexed: AtomicUsize,
    maintenance_bytes_relexed: AtomicUsize,
    maintenance_files_removed: AtomicUsize,
    disabled_lookups: AtomicUsize,
    cache_misses: AtomicUsize,
    conservative_fallbacks: AtomicUsize,
    lookups: AtomicUsize,
    candidate_entries_visited: AtomicUsize,
    paths_materialized: AtomicUsize,
    query_text_bytes: AtomicUsize,
    query_lex_files: AtomicUsize,
    query_lex_bytes: AtomicUsize,
    class_binding_files: AtomicUsize,
    class_binding_resolves: AtomicUsize,
    budget_fallbacks: AtomicUsize,
    incomplete_tables: AtomicUsize,
    resident_bytes: AtomicUsize,
    pinned_text_bytes: AtomicUsize,
    in_flight_bytes: AtomicUsize,
    preparation_peak_bytes: AtomicUsize,
    resident_files: AtomicUsize,
    resident_names: AtomicUsize,
    spelling_cache_hits: AtomicUsize,
    spelling_cache_misses: AtomicUsize,
    member_reference_cache_hits: AtomicUsize,
    member_reference_cache_misses: AtomicUsize,
    member_reference_cache_entries: AtomicUsize,
    member_reference_cache_bytes: AtomicUsize,
    member_reference_cache_evictions: AtomicUsize,
    member_reference_cache_rejected_admissions: AtomicUsize,
    member_reference_cache_view_rejections: AtomicUsize,
    member_reference_cache_inserts: AtomicUsize,
    member_reference_cache_revision_reuses: AtomicUsize,
    intrinsic_reference_cache_hits: AtomicUsize,
    intrinsic_reference_cache_misses: AtomicUsize,
    intrinsic_reference_cache_view_rejections: AtomicUsize,
    intrinsic_reference_cache_inserts: AtomicUsize,
    intrinsic_reference_cache_revision_reuses: AtomicUsize,
    exact_reference_cache_resident_bytes: AtomicUsize,
    exact_reference_cache_rejected_admissions: AtomicUsize,
    documentation_surface_files: AtomicUsize,
    documentation_surface_bytes: AtomicUsize,
    documentation_cache_hits: AtomicUsize,
    documentation_cache_misses: AtomicUsize,
    documentation_index_inserts: AtomicUsize,
    documentation_index_evictions: AtomicUsize,
    documentation_selected_candidates: AtomicUsize,
    jsdoc_type_index_files: AtomicUsize,
    jsdoc_type_index_identifiers: AtomicUsize,
    jsdoc_type_candidate_cache_hits: AtomicUsize,
    jsdoc_type_candidate_cache_misses: AtomicUsize,
    jsdoc_type_selected_candidates: AtomicUsize,
    jsdoc_type_resident_bytes: AtomicUsize,
    ambient_spelling_surface_files: AtomicUsize,
    ambient_spelling_surface_bytes: AtomicUsize,
    ambient_spelling_cache_hits: AtomicUsize,
    ambient_spelling_cache_misses: AtomicUsize,
    ambient_spelling_selected_candidates: AtomicUsize,
    spelling_cache_bytes: AtomicUsize,
}

impl CounterStore {
    fn add(&self, field: impl Fn(&Self) -> &AtomicUsize, amount: usize) {
        field(self).fetch_add(amount, Ordering::Relaxed);
        #[cfg(debug_assertions)]
        REQUEST_WORK.with_borrow(|current| {
            if let Some(store) = current {
                field(&store.candidates).fetch_add(amount, Ordering::Relaxed);
            }
        });
    }

    fn snapshot(&self) -> MemberCandidateStats {
        MemberCandidateStats {
            budget_bytes: 0,
            first_preparations: self.first_preparations.load(Ordering::Relaxed),
            incremental_maintenances: self.incremental_maintenances.load(Ordering::Relaxed),
            maintenance_files_inspected: self.maintenance_files_inspected.load(Ordering::Relaxed),
            maintenance_files_relexed: self.maintenance_files_relexed.load(Ordering::Relaxed),
            maintenance_bytes_relexed: self.maintenance_bytes_relexed.load(Ordering::Relaxed),
            maintenance_files_removed: self.maintenance_files_removed.load(Ordering::Relaxed),
            disabled_lookups: self.disabled_lookups.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            conservative_fallbacks: self.conservative_fallbacks.load(Ordering::Relaxed),
            lookups: self.lookups.load(Ordering::Relaxed),
            candidate_entries_visited: self.candidate_entries_visited.load(Ordering::Relaxed),
            paths_materialized: self.paths_materialized.load(Ordering::Relaxed),
            query_text_bytes: self.query_text_bytes.load(Ordering::Relaxed),
            query_lex_files: self.query_lex_files.load(Ordering::Relaxed),
            query_lex_bytes: self.query_lex_bytes.load(Ordering::Relaxed),
            class_binding_files: self.class_binding_files.load(Ordering::Relaxed),
            class_binding_resolves: self.class_binding_resolves.load(Ordering::Relaxed),
            budget_fallbacks: self.budget_fallbacks.load(Ordering::Relaxed),
            incomplete_tables: self.incomplete_tables.load(Ordering::Relaxed),
            resident_bytes: self.resident_bytes.load(Ordering::Relaxed),
            pinned_text_bytes: self.pinned_text_bytes.load(Ordering::Relaxed),
            in_flight_bytes: self.in_flight_bytes.load(Ordering::Relaxed),
            preparation_peak_bytes: self.preparation_peak_bytes.load(Ordering::Relaxed),
            resident_files: self.resident_files.load(Ordering::Relaxed),
            resident_names: self.resident_names.load(Ordering::Relaxed),
            spelling_cache_hits: self.spelling_cache_hits.load(Ordering::Relaxed),
            spelling_cache_misses: self.spelling_cache_misses.load(Ordering::Relaxed),
            member_reference_cache_hits: self.member_reference_cache_hits.load(Ordering::Relaxed),
            member_reference_cache_misses: self
                .member_reference_cache_misses
                .load(Ordering::Relaxed),
            member_reference_cache_entries: self
                .member_reference_cache_entries
                .load(Ordering::Relaxed),
            member_reference_cache_bytes: self.member_reference_cache_bytes.load(Ordering::Relaxed),
            member_reference_cache_evictions: self
                .member_reference_cache_evictions
                .load(Ordering::Relaxed),
            member_reference_cache_rejected_admissions: self
                .member_reference_cache_rejected_admissions
                .load(Ordering::Relaxed),
            member_reference_cache_view_rejections: self
                .member_reference_cache_view_rejections
                .load(Ordering::Relaxed),
            member_reference_cache_inserts: self
                .member_reference_cache_inserts
                .load(Ordering::Relaxed),
            member_reference_cache_revision_reuses: self
                .member_reference_cache_revision_reuses
                .load(Ordering::Relaxed),
            intrinsic_reference_cache_hits: self
                .intrinsic_reference_cache_hits
                .load(Ordering::Relaxed),
            intrinsic_reference_cache_misses: self
                .intrinsic_reference_cache_misses
                .load(Ordering::Relaxed),
            intrinsic_reference_cache_view_rejections: self
                .intrinsic_reference_cache_view_rejections
                .load(Ordering::Relaxed),
            intrinsic_reference_cache_inserts: self
                .intrinsic_reference_cache_inserts
                .load(Ordering::Relaxed),
            intrinsic_reference_cache_revision_reuses: self
                .intrinsic_reference_cache_revision_reuses
                .load(Ordering::Relaxed),
            exact_reference_cache_resident_bytes: self
                .exact_reference_cache_resident_bytes
                .load(Ordering::Relaxed),
            exact_reference_cache_rejected_admissions: self
                .exact_reference_cache_rejected_admissions
                .load(Ordering::Relaxed),
            documentation_surface_files: self.documentation_surface_files.load(Ordering::Relaxed),
            documentation_surface_bytes: self.documentation_surface_bytes.load(Ordering::Relaxed),
            documentation_cache_hits: self.documentation_cache_hits.load(Ordering::Relaxed),
            documentation_cache_misses: self.documentation_cache_misses.load(Ordering::Relaxed),
            documentation_index_inserts: self.documentation_index_inserts.load(Ordering::Relaxed),
            documentation_index_evictions: self
                .documentation_index_evictions
                .load(Ordering::Relaxed),
            documentation_selected_candidates: self
                .documentation_selected_candidates
                .load(Ordering::Relaxed),
            jsdoc_type_index_files: self.jsdoc_type_index_files.load(Ordering::Relaxed),
            jsdoc_type_index_identifiers: self.jsdoc_type_index_identifiers.load(Ordering::Relaxed),
            jsdoc_type_query_files: 0,
            jsdoc_type_query_references: 0,
            jsdoc_type_query_identifiers: 0,
            jsdoc_type_resolved_targets: 0,
            jsdoc_type_unresolved_targets: 0,
            jsdoc_type_candidate_cache_hits: self
                .jsdoc_type_candidate_cache_hits
                .load(Ordering::Relaxed),
            jsdoc_type_candidate_cache_misses: self
                .jsdoc_type_candidate_cache_misses
                .load(Ordering::Relaxed),
            jsdoc_type_parse_cache_hits: 0,
            jsdoc_type_parse_cache_misses: 0,
            jsdoc_type_parse_cache_evictions: 0,
            jsdoc_type_selected_candidates: self
                .jsdoc_type_selected_candidates
                .load(Ordering::Relaxed),
            jsdoc_type_resident_bytes: self.jsdoc_type_resident_bytes.load(Ordering::Relaxed),
            ambient_spelling_surface_files: self
                .ambient_spelling_surface_files
                .load(Ordering::Relaxed),
            ambient_spelling_surface_bytes: self
                .ambient_spelling_surface_bytes
                .load(Ordering::Relaxed),
            ambient_spelling_cache_hits: self.ambient_spelling_cache_hits.load(Ordering::Relaxed),
            ambient_spelling_cache_misses: self
                .ambient_spelling_cache_misses
                .load(Ordering::Relaxed),
            ambient_spelling_selected_candidates: self
                .ambient_spelling_selected_candidates
                .load(Ordering::Relaxed),
            spelling_cache_bytes: self.spelling_cache_bytes.load(Ordering::Relaxed),
        }
    }
}

#[cfg(debug_assertions)]
use super::query::QueryKind;

#[cfg(debug_assertions)]
#[derive(Clone, Copy, Default, serde::Serialize)]
struct RequestQueryWork {
    executions: usize,
    hits: usize,
}

#[cfg(debug_assertions)]
#[derive(Clone, Copy, Default, serde::Serialize)]
pub(crate) struct AnnotationWork {
    pub lookups: usize,
    pub hits: usize,
    pub scans: usize,
    pub scanned_bytes: usize,
    pub builds: usize,
}

#[cfg(debug_assertions)]
#[derive(Default)]
struct RequestWorkScope {
    candidates: CounterStore,
    queries: std::cell::RefCell<[RequestQueryWork; QueryKind::COUNT]>,
    navigation_tokens: std::cell::Cell<RequestQueryWork>,
    surface_tokens: std::cell::Cell<RequestQueryWork>,
    export_roots: std::cell::Cell<RequestQueryWork>,
    annotations: std::cell::Cell<AnnotationWork>,
}

#[cfg(debug_assertions)]
#[derive(serde::Serialize)]
pub(crate) struct ReferenceWork {
    candidates: MemberCandidateStats,
    module_loads: usize,
    queries: std::collections::BTreeMap<&'static str, RequestQueryWork>,
    annotations: AnnotationWork,
}

#[cfg(debug_assertions)]
thread_local! {
    static REQUEST_WORK: std::cell::RefCell<Option<RequestWorkScope>> = const { std::cell::RefCell::new(None) };
}

#[cfg(debug_assertions)]
pub(super) fn record_request_query(kind: QueryKind, hit: bool) {
    REQUEST_WORK.with_borrow(|current| {
        if let Some(work) = current {
            let mut queries = work.queries.borrow_mut();
            let query = &mut queries[kind.index()];
            if hit {
                query.hits += 1;
            } else {
                query.executions += 1;
            }
        }
    });
}

#[cfg(debug_assertions)]
pub(super) fn record_request_surface_tokens(built: bool) {
    REQUEST_WORK.with_borrow(|current| {
        if let Some(work) = current {
            let mut counts = work.surface_tokens.get();
            if built {
                counts.executions += 1;
            } else {
                counts.hits += 1;
            }
            work.surface_tokens.set(counts);
        }
    });
}

#[cfg(debug_assertions)]
pub(super) fn record_request_navigation_tokens(built: bool) {
    REQUEST_WORK.with_borrow(|current| {
        if let Some(work) = current {
            let mut counts = work.navigation_tokens.get();
            if built {
                counts.executions += 1;
            } else {
                counts.hits += 1;
            }
            work.navigation_tokens.set(counts);
        }
    });
}

#[cfg(debug_assertions)]
pub(super) fn record_request_export_root(hit: bool) {
    REQUEST_WORK.with_borrow(|current| {
        if let Some(work) = current {
            let mut counts = work.export_roots.get();
            if hit {
                counts.hits += 1;
            } else {
                counts.executions += 1;
            }
            work.export_roots.set(counts);
        }
    });
}

#[cfg(debug_assertions)]
pub(crate) fn record_request_annotation_lookup() {
    REQUEST_WORK.with_borrow(|current| {
        if let Some(work) = current {
            let mut counts = work.annotations.get();
            counts.lookups += 1;
            work.annotations.set(counts);
        }
    });
}

#[cfg(debug_assertions)]
pub(crate) fn record_request_annotation_hit() {
    REQUEST_WORK.with_borrow(|current| {
        if let Some(work) = current {
            let mut counts = work.annotations.get();
            counts.hits += 1;
            work.annotations.set(counts);
        }
    });
}

#[cfg(debug_assertions)]
pub(crate) fn record_request_annotation_scan(bytes: usize) {
    REQUEST_WORK.with_borrow(|current| {
        if let Some(work) = current {
            let mut counts = work.annotations.get();
            counts.scans += 1;
            counts.scanned_bytes += bytes;
            work.annotations.set(counts);
        }
    });
}

#[cfg(debug_assertions)]
pub(crate) fn record_request_annotation_build() {
    REQUEST_WORK.with_borrow(|current| {
        if let Some(work) = current {
            let mut counts = work.annotations.get();
            counts.builds += 1;
            work.annotations.set(counts);
        }
    });
}

#[cfg(debug_assertions)]
pub(crate) fn measure_request_work<T>(run: impl FnOnce() -> T) -> (T, ReferenceWork) {
    struct Restore(Option<RequestWorkScope>);
    impl Drop for Restore {
        fn drop(&mut self) {
            REQUEST_WORK.replace(self.0.take());
        }
    }

    let _restore = Restore(REQUEST_WORK.replace(Some(RequestWorkScope::default())));
    let result = run();
    let work = REQUEST_WORK.with_borrow(|current| {
        let scope = current.as_ref().expect("request work scope is active");
        let queries = scope.queries.borrow();
        ReferenceWork {
            candidates: scope.candidates.snapshot(),
            module_loads: queries[QueryKind::ModuleGraphLoad.index()].executions,
            annotations: scope.annotations.get(),
            queries: QueryKind::ALL
                .into_iter()
                .map(|kind| (kind.name(), queries[kind.index()]))
                .chain(std::iter::once((
                    "navigation_tokens",
                    scope.navigation_tokens.get(),
                )))
                .chain(std::iter::once((
                    "surface_tokens",
                    scope.surface_tokens.get(),
                )))
                .chain(std::iter::once(("export_roots", scope.export_roots.get())))
                .collect(),
        }
    });
    (result, work)
}

#[cfg(all(test, debug_assertions))]
#[test]
fn request_work_excludes_concurrent_and_previous_activity() {
    let shared = CounterStore::default();
    let (_, work) = measure_request_work(|| {
        shared.add(|store| &store.paths_materialized, 2);
        record_request_query(QueryKind::ModuleGraphLoad, false);
        record_request_query(QueryKind::Parse, true);
        record_request_query(QueryKind::SemanticSummary, false);
        record_request_annotation_lookup();
        record_request_annotation_hit();
        record_request_annotation_scan(23);
        record_request_annotation_build();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                shared.add(|store| &store.paths_materialized, 7);
                record_request_query(QueryKind::Parse, false);
            });
        });
    });
    assert_eq!(work.candidates.paths_materialized, 2);
    assert_eq!(work.module_loads, 1);
    assert_eq!(
        serde_json::to_value(work.annotations).unwrap(),
        serde_json::json!({
            "lookups": 1,
            "hits": 1,
            "scans": 1,
            "scanned_bytes": 23,
            "builds": 1,
        })
    );
    let encoded = serde_json::to_value(&work).unwrap();
    for gauge in [
        "resident_bytes",
        "resident_files",
        "resident_names",
        "pinned_text_bytes",
        "in_flight_bytes",
        "preparation_peak_bytes",
        "exact_reference_cache_resident_bytes",
    ] {
        assert!(encoded["candidates"].get(gauge).is_none());
    }
    assert_eq!(encoded["candidates"]["paths_materialized"], 2);
    assert_eq!(
        encoded["queries"]["parse"],
        serde_json::json!({"hits": 1, "executions": 0})
    );
    assert_eq!(
        encoded["queries"]["semantic_summary"],
        serde_json::json!({"hits": 0, "executions": 1})
    );

    assert_eq!(shared.snapshot().paths_materialized, 9);
    let (_, next) = measure_request_work(|| {});
    assert_eq!(next.candidates.paths_materialized, 0);
    assert_eq!(next.module_loads, 0);
}

// The retained weak handle prevents address reuse without keeping the value alive.
fn matches_owner<T>(held: &Weak<T>, current: &Weak<T>, equal: impl FnOnce(&T, &T) -> bool) -> bool {
    let (Some(held), Some(current)) = (held.upgrade(), current.upgrade()) else {
        return false;
    };
    Arc::ptr_eq(&held, &current) || equal(&held, &current)
}

fn retained_owner_bytes<T>() -> usize {
    std::mem::size_of::<T>() + 2 * std::mem::size_of::<usize>()
}

/// The snapshot-derived identity of one generation: the revision plus the
/// frozen input table the revision answers from.
///
/// The table identity is part of the key because a *derived* snapshot (the
/// published-inputs view the rename gate builds) shares a revision with the
/// request's snapshot while holding different texts. Reusing by revision alone
/// would answer the gate's view from the request's text allocations.
#[derive(Debug, Clone)]
struct ViewKey {
    revision: u64,
    project: Weak<crate::project::model::ProjectModel>,
    sdk: Weak<crate::resolution::sdk::SdkModel>,
    config: Weak<ConfigInputs>,
    source_roots: [u8; 32],
    inputs: [u8; 32],
    inputs_revision: u64,
    overlays: [u8; 32],
    structural: u64,
}

impl ViewKey {
    fn of(snapshot: &AnalysisSnapshot) -> ViewKey {
        ViewKey {
            revision: snapshot.revision,
            project: Arc::downgrade(&snapshot.project),
            sdk: Arc::downgrade(&snapshot.sdk),
            config: Arc::downgrade(snapshot.config()),
            source_roots: snapshot.source_roots_identity(),
            inputs: snapshot.inputs_identity(),
            inputs_revision: snapshot.inputs().revision(),
            overlays: snapshot.member_candidate_overlay_identity(),
            structural: snapshot.structural_epoch(),
        }
    }

    /// Equal when every input that can change candidate spellings is equal.
    /// `revision` remains the cursor used by the bounded path-change log; a
    /// global move that republishes the same table must not rebuild the index.
    fn semantically_eq(&self, other: &ViewKey) -> bool {
        matches_owner(&self.project, &other.project, PartialEq::eq)
            && matches_owner(&self.sdk, &other.sdk, PartialEq::eq)
            && matches_owner(&self.config, &other.config, |left, right| {
                left.shares_reference_inputs(right)
            })
            && self.source_roots == other.source_roots
            && self.inputs == other.inputs
            && self.inputs_revision == other.inputs_revision
            && self.overlays == other.overlays
            && self.structural == other.structural
    }

    fn retained_owner_bytes(&self) -> usize {
        if self.project.ptr_eq(&Weak::new()) {
            0
        } else {
            retained_owner_bytes::<crate::project::model::ProjectModel>()
                + retained_owner_bytes::<crate::resolution::sdk::SdkModel>()
                + retained_owner_bytes::<ConfigInputs>()
        }
    }
}

/// One file's extracted spellings, with the text allocation they were read
/// from.
#[derive(Debug)]
struct FileEntry {
    text: Arc<str>,
    /// Sorted, deduplicated spellings the proof can accept from this text.
    names: Box<[Box<str>]>,
    colon_brace: bool,
    /// `None` is a syntax-independent lexical negative (or conservative
    /// positive when syntax was unavailable). A pruned syntax proof records
    /// every parser input so unchanged bytes alone cannot justify its reuse.
    parse_config: Option<ParseConfig>,
    /// Accounted bytes of this entry: its path key, pinned text and names.
    bytes: usize,
}

/// One file's JSDoc target spellings. The extraction reads no full parse and
/// pins no text; the generation identity is enough to reuse the entry until the
/// same path presents a different immutable text.
#[derive(Debug)]
struct DocumentationFileEntry {
    generation: DocumentationGeneration,
    names: Box<[Box<str>]>,
    type_names: Box<[Box<str>]>,
    /// Stable fingerprints of the file's identifier spellings. Collisions can
    /// only add a candidate, which is then verified by the request's exact
    /// `token_target`; a matching spelling can never be omitted.
    identifier_hashes: Box<[u64]>,
    bytes: usize,
    type_bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocumentationGeneration {
    Overlay(u64),
    Input(u64),
    Snapshot(u64),
}

#[derive(Debug, Default)]
struct DocumentationIndex {
    files: HashMap<PathBuf, DocumentationFileEntry>,
    postings: HashMap<Box<str>, BTreeSet<PathBuf>>,
    type_postings: HashMap<Box<str>, BTreeSet<PathBuf>>,
    type_candidate_files: BTreeSet<PathBuf>,
    /// Files whose JSDoc type-reference extraction was not complete. Their
    /// direct-link postings remain usable, but an answer that omits them could
    /// miss a type-reference target, so documentation lookup keeps them in the
    /// conservative candidate set.
    incomplete_files: BTreeSet<PathBuf>,
    accounted: usize,
    type_accounted: usize,
    /// Every known file's text was read. This is independent of whether every
    /// JSDoc type reference in those texts parsed completely.
    surface_complete: bool,
}

/// The resident generation: spellings and their candidate files.
#[derive(Debug)]
struct MemberCandidateIndex {
    view: ViewKey,
    files: HashMap<PathBuf, FileEntry>,
    /// spelling -> sorted candidate paths. Each edge holds a cloned path and
    /// the key holds the spelling; both are accounted in [`Self::accounted`].
    postings: HashMap<Box<str>, BTreeSet<PathBuf>>,
    colon_braces: BTreeSet<PathBuf>,
    documentation: DocumentationIndex,
    accounted: usize,
    pinned_text_bytes: usize,
    /// Every table path had a readable text when this generation was built.
    complete: bool,
    /// Whether a query may use this generation at all.
    usable: bool,
    /// Whether any generation has been built in this cell. A budget reset
    /// empties the maps but must not count the rebuild as a first preparation.
    prepared: bool,
}

impl DocumentationIndex {
    fn clear(&mut self, counters: &CounterStore) {
        counters.add(
            |store| &store.documentation_index_evictions,
            self.files.len(),
        );
        self.files = HashMap::new();
        self.postings = HashMap::new();
        self.type_postings = HashMap::new();
        self.type_candidate_files = BTreeSet::new();
        self.incomplete_files = BTreeSet::new();
        self.accounted = 0;
        self.type_accounted = 0;
        self.surface_complete = true;
    }

    fn replace_file(
        &mut self,
        path: PathBuf,
        generation: DocumentationGeneration,
        extraction: DocumentationExtraction,
        counters: &CounterStore,
    ) {
        let DocumentationExtraction {
            names,
            type_names,
            identifier_hashes,
            complete,
            ..
        } = extraction;
        if let Some(old) = self.files.remove(&path) {
            self.unpost(&path, &old.names);
            self.unpost_types(&path, &old.type_names);
            if !old.type_names.is_empty() && self.type_candidate_files.remove(&path) {
                self.type_accounted = self
                    .type_accounted
                    .saturating_sub(posting_edge_bytes(&path));
            }
            self.accounted = self.accounted.saturating_sub(old.bytes);
            self.type_accounted = self.type_accounted.saturating_sub(old.type_bytes);
            counters.add(|store| &store.documentation_index_evictions, 1);
        }
        if self.incomplete_files.remove(&path) {
            self.type_accounted = self
                .type_accounted
                .saturating_sub(posting_edge_bytes(&path));
        }
        let mut bytes = std::mem::size_of::<DocumentationFileEntry>()
            + path.as_os_str().len()
            + names.len() * std::mem::size_of::<Box<str>>()
            + identifier_hashes.len() * std::mem::size_of::<u64>();
        for name in &names {
            bytes = bytes.saturating_add(name.len());
            let vacant = !self.postings.contains_key(name.as_ref());
            let postings = self.postings.entry(name.clone()).or_default();
            if vacant {
                self.accounted = self.accounted.saturating_add(posting_key_bytes(name));
            }
            if postings.insert(path.clone()) {
                self.accounted = self.accounted.saturating_add(posting_edge_bytes(&path));
            }
        }
        let mut type_bytes = type_names.len() * std::mem::size_of::<Box<str>>();
        for name in &type_names {
            type_bytes = type_bytes.saturating_add(name.len());
            let vacant = !self.type_postings.contains_key(name.as_ref());
            let postings = self.type_postings.entry(name.clone()).or_default();
            if vacant {
                self.type_accounted = self.type_accounted.saturating_add(posting_key_bytes(name));
            }
            if postings.insert(path.clone()) {
                self.type_accounted = self
                    .type_accounted
                    .saturating_add(posting_edge_bytes(&path));
            }
        }
        if !type_names.is_empty() && self.type_candidate_files.insert(path.clone()) {
            self.type_accounted = self
                .type_accounted
                .saturating_add(posting_edge_bytes(&path));
        }
        if !complete && self.incomplete_files.insert(path.clone()) {
            self.type_accounted = self
                .type_accounted
                .saturating_add(posting_edge_bytes(&path));
        }
        self.type_accounted = self.type_accounted.saturating_add(type_bytes);
        self.accounted = self.accounted.saturating_add(bytes);
        counters.add(|store| &store.documentation_index_inserts, 1);
        self.files.insert(
            path,
            DocumentationFileEntry {
                generation,
                names,
                type_names,
                identifier_hashes,
                bytes,
                type_bytes,
            },
        );
    }

    fn remove_file(&mut self, path: &Path, counters: &CounterStore) {
        if let Some(old) = self.files.remove(path) {
            self.unpost(path, &old.names);
            self.unpost_types(path, &old.type_names);
            if !old.type_names.is_empty() && self.type_candidate_files.remove(path) {
                self.type_accounted = self.type_accounted.saturating_sub(posting_edge_bytes(path));
            }
            self.accounted = self.accounted.saturating_sub(old.bytes);
            self.type_accounted = self.type_accounted.saturating_sub(old.type_bytes);
            counters.add(|store| &store.documentation_index_evictions, 1);
        }
        if self.incomplete_files.remove(path) {
            self.type_accounted = self.type_accounted.saturating_sub(posting_edge_bytes(path));
        }
    }

    fn unpost(&mut self, path: &Path, names: &[Box<str>]) {
        for name in names {
            let Some(postings) = self.postings.get_mut(name.as_ref()) else {
                continue;
            };
            if postings.remove(path) {
                self.accounted = self.accounted.saturating_sub(posting_edge_bytes(path));
            }
            if postings.is_empty() {
                self.postings.remove(name.as_ref());
                self.accounted = self.accounted.saturating_sub(posting_key_bytes(name));
            }
        }
    }

    fn unpost_types(&mut self, path: &Path, names: &[Box<str>]) {
        for name in names {
            let Some(postings) = self.type_postings.get_mut(name.as_ref()) else {
                continue;
            };
            if postings.remove(path) {
                self.type_accounted = self.type_accounted.saturating_sub(posting_edge_bytes(path));
            }
            if postings.is_empty() {
                self.type_postings.remove(name.as_ref());
                self.type_accounted = self.type_accounted.saturating_sub(posting_key_bytes(name));
            }
        }
    }

    fn candidates(&self, name: &str, counters: &CounterStore) -> Option<Vec<PathBuf>> {
        if !self.surface_complete {
            return None;
        }
        let selected = self.postings.get(name).map_or(0, BTreeSet::len);
        counters.add(|store| &store.documentation_selected_candidates, selected);
        let type_selected = self.type_candidate_files.len();
        counters.add(
            |store| &store.jsdoc_type_selected_candidates,
            type_selected.saturating_add(self.incomplete_files.len()),
        );
        // A syntax-only posting cannot map an import alias to the declaration
        // it names. Merge every file with a projected type expression so
        // the resolver can apply declaration identity to both direct and
        // aliased spellings without scanning the whole input table.
        Some(merge_sorted_paths(
            self.postings.get(name),
            &self.type_candidate_files,
            &self.incomplete_files,
        ))
    }

    fn spelling_candidates(&self, name: &str, counters: &CounterStore) -> Option<Vec<PathBuf>> {
        if !self.surface_complete {
            return None;
        }
        let fingerprint = identifier_fingerprint(name);
        let mut paths: Vec<PathBuf> = self
            .files
            .iter()
            .filter(|(_, entry)| entry.identifier_hashes.binary_search(&fingerprint).is_ok())
            .map(|(path, _)| path.clone())
            .collect();
        paths.sort_by_key(|path| path_key(path));
        counters.add(
            |store| &store.ambient_spelling_selected_candidates,
            paths.len(),
        );
        Some(paths)
    }

    fn accounted_usage(&self) -> usize {
        self.accounted
            .saturating_add(self.type_accounted)
            .saturating_add(
                self.files
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(PathBuf, DocumentationFileEntry)>()),
            )
            .saturating_add(
                self.postings
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(Box<str>, BTreeSet<PathBuf>)>()),
            )
            .saturating_add(
                self.type_postings
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(Box<str>, BTreeSet<PathBuf>)>()),
            )
    }
}

fn merge_sorted_paths(
    direct: Option<&BTreeSet<PathBuf>>,
    type_candidates: &BTreeSet<PathBuf>,
    incomplete_candidates: &BTreeSet<PathBuf>,
) -> Vec<PathBuf> {
    let mut merged = Vec::with_capacity(
        direct
            .map_or(0, BTreeSet::len)
            .saturating_add(type_candidates.len())
            .saturating_add(incomplete_candidates.len()),
    );
    let mut direct = direct.into_iter().flatten().peekable();
    let mut types = type_candidates.iter().peekable();
    let mut incomplete = incomplete_candidates.iter().peekable();
    loop {
        let direct_path = direct.peek().copied();
        let type_path = types.peek().copied();
        let incomplete_path = incomplete.peek().copied();
        let Some(next) = direct_path
            .into_iter()
            .chain(type_path)
            .chain(incomplete_path)
            .min()
        else {
            break;
        };
        merged.push((*next).clone());
        if direct_path == Some(next) {
            direct.next();
        }
        if type_path == Some(next) {
            types.next();
        }
        if incomplete_path == Some(next) {
            incomplete.next();
        }
    }
    merged
}

impl MemberCandidateIndex {
    fn empty(view: ViewKey) -> MemberCandidateIndex {
        MemberCandidateIndex {
            view,
            files: HashMap::new(),
            postings: HashMap::new(),
            colon_braces: BTreeSet::new(),
            documentation: DocumentationIndex {
                surface_complete: true,
                ..DocumentationIndex::default()
            },
            accounted: 0,
            pinned_text_bytes: 0,
            complete: true,
            usable: false,
            prepared: false,
        }
    }

    /// Rebuild/refresh this generation from `snapshot`, reusing every file
    /// whose text allocation is unchanged.
    fn refresh(
        &mut self,
        snapshot: &AnalysisSnapshot,
        counters: &CounterStore,
        max_bytes: usize,
        delta: Option<&[PathBuf]>,
        keep_building: impl Fn() -> bool,
    ) -> bool {
        let first = !self.prepared;
        self.prepared = true;
        if first {
            counters.add(|store| &store.first_preparations, 1);
        } else {
            counters.add(|store| &store.incremental_maintenances, 1);
        }
        self.view = ViewKey::of(snapshot);
        self.complete = true;
        let delta_some = delta.is_some();
        let documentation_paths =
            (!delta_some || !self.documentation.surface_complete).then(|| snapshot.known_paths());
        let paths: Box<dyn Iterator<Item = PathBuf> + '_> = match delta {
            Some(paths) => Box::new(paths.iter().cloned()),
            None => Box::new(snapshot.member_candidate_table_paths()),
        };
        let mut present = HashSet::new();
        let mut relexed = 0usize;
        let mut relexed_bytes = 0usize;
        let mut interrupted = false;
        let mut budget_exceeded = false;
        for path in paths {
            if !keep_building() {
                interrupted = true;
                break;
            }
            if delta_some && snapshot.sdk.owns_declaration_path(&path) {
                continue;
            }
            counters.add(|store| &store.maintenance_files_inspected, 1);
            if !delta_some {
                present.insert(path.clone());
            }
            let Some(text) = snapshot.text_for_path(&path) else {
                if delta_some {
                    let removed = usize::from(self.files.contains_key(&path));
                    self.remove_file(&path);
                    counters.add(|store| &store.maintenance_files_removed, removed);
                    continue;
                }
                // A table path whose text this snapshot cannot read means the
                // index cannot prove absence for it; the generation stays
                // unusable and every query falls back to the exact table walk.
                self.complete = false;
                continue;
            };
            if let Some(entry) = self.files.get(&path)
                && Arc::ptr_eq(&entry.text, &text)
                && (entry.parse_config.is_none()
                    || entry.parse_config == snapshot.parse_config_for_path(&path))
            {
                continue;
            }
            // A byte can yield a token and a lexical error. Reserve a conservative
            // extraction allowance before asking the lexer to allocate its vectors.
            let extraction = lexer_extraction_allowance(text.len());
            if extraction > max_bytes {
                budget_exceeded = true;
                break;
            }
            let working_bytes = self.accounted_usage().saturating_add(extraction);
            counters
                .in_flight_bytes
                .store(working_bytes, Ordering::Relaxed);
            counters
                .preparation_peak_bytes
                .fetch_max(working_bytes, Ordering::Relaxed);
            counters.pinned_text_bytes.store(
                self.pinned_text_bytes.saturating_add(text.len()),
                Ordering::Relaxed,
            );
            let tokens = lex(&text).tokens;
            let mut facts = spelling_names_in(&text, &tokens);
            let mut proof_config = None;
            if facts.1
                && let Some(config) = snapshot.parse_config_for_path(&path)
                && let Some(file) = ModuleGraph::new(snapshot).load(&path)
            {
                proof_config = Some(config);
                facts.1 = file
                    .braces
                    .may_have_unplaced_value_shorthand(&tokens, &file.namespaces);
            }
            self.replace_file(path.clone(), text.clone(), facts, proof_config);
            counters
                .in_flight_bytes
                .store(self.accounted_usage(), Ordering::Relaxed);
            counters
                .preparation_peak_bytes
                .fetch_max(self.accounted_usage(), Ordering::Relaxed);
            counters
                .pinned_text_bytes
                .store(self.pinned_text_bytes, Ordering::Relaxed);
            relexed += 1;
            relexed_bytes += text.len();
            if self.accounted_usage() > max_bytes {
                budget_exceeded = true;
                break;
            }
        }
        if !interrupted && !budget_exceeded {
            let documentation_full = documentation_paths.is_some();
            let documentation: Box<dyn Iterator<Item = PathBuf> + '_> =
                match documentation_paths.as_deref() {
                    Some(paths) => Box::new(paths.iter().cloned()),
                    None => Box::new(delta.into_iter().flatten().cloned()),
                };
            let mut documentation_present = HashSet::new();
            if documentation_full {
                self.documentation.surface_complete = true;
            }
            for path in documentation {
                if !keep_building() {
                    interrupted = true;
                    break;
                }
                if documentation_full {
                    documentation_present.insert(path.clone());
                }
                let Some(text) = snapshot.text_for_path(&path) else {
                    if documentation_full {
                        self.documentation.surface_complete = false;
                    } else {
                        self.documentation.remove_file(&path, counters);
                    }
                    continue;
                };
                let generation = if let Some(revision) = snapshot.open_file_revision(&path) {
                    DocumentationGeneration::Overlay(revision)
                } else if let Some(revision) = snapshot.input_revision(&path) {
                    DocumentationGeneration::Input(revision)
                } else {
                    DocumentationGeneration::Snapshot(snapshot.revision)
                };
                if self
                    .documentation
                    .files
                    .get(&path)
                    .is_some_and(|entry| entry.generation == generation)
                {
                    continue;
                }
                // This extraction reads comments and scans identifier runs in place.
                // It does not materialize a whole-file token vector, so its
                // transient bound must not charge the unrelated lexer allowance.
                let extraction = documentation_extraction_allowance(text.len());
                let working_bytes = self.accounted_usage().saturating_add(extraction);
                counters
                    .in_flight_bytes
                    .store(working_bytes, Ordering::Relaxed);
                counters
                    .preparation_peak_bytes
                    .fetch_max(working_bytes, Ordering::Relaxed);
                if working_bytes > max_bytes {
                    budget_exceeded = true;
                    break;
                }
                counters.add(|store| &store.documentation_surface_files, 1);
                counters.add(|store| &store.documentation_surface_bytes, text.len());
                let documentation = documentation_names_in(&text);
                counters.add(|store| &store.jsdoc_type_index_files, 1);
                counters.add(
                    |store| &store.jsdoc_type_index_identifiers,
                    documentation.type_identifiers,
                );
                if snapshot.sdk.owns_declaration_path(&path) {
                    counters.add(|store| &store.ambient_spelling_surface_files, 1);
                    counters.add(|store| &store.ambient_spelling_surface_bytes, text.len());
                }
                self.documentation
                    .replace_file(path.clone(), generation, documentation, counters);
                counters
                    .in_flight_bytes
                    .store(self.accounted_usage(), Ordering::Relaxed);
                counters
                    .preparation_peak_bytes
                    .fetch_max(self.accounted_usage(), Ordering::Relaxed);
                if self.accounted_usage() > max_bytes {
                    budget_exceeded = true;
                    break;
                }
            }
            if documentation_full && !interrupted && !budget_exceeded {
                let stale: Vec<PathBuf> = self
                    .documentation
                    .files
                    .keys()
                    .filter(|path| !documentation_present.contains(*path))
                    .cloned()
                    .collect();
                for path in stale {
                    self.documentation.remove_file(&path, counters);
                }
            }
        }
        counters.add(|store| &store.maintenance_files_relexed, relexed);
        counters.add(|store| &store.maintenance_bytes_relexed, relexed_bytes);
        if interrupted {
            return false;
        }
        if budget_exceeded || self.accounted_usage() > max_bytes {
            self.files = HashMap::new();
            self.postings = HashMap::new();
            self.colon_braces.clear();
            self.documentation.clear(counters);
            self.accounted = 0;
            self.pinned_text_bytes = 0;
            self.usable = false;
            self.view.project = Weak::new();
            self.view.sdk = Weak::new();
            counters.in_flight_bytes.store(0, Ordering::Relaxed);
            counters.pinned_text_bytes.store(0, Ordering::Relaxed);
            counters.add(|store| &store.budget_fallbacks, 1);
            return true;
        }
        if !delta_some {
            let stale: Vec<PathBuf> = self
                .files
                .keys()
                .filter(|path| !present.contains(*path))
                .cloned()
                .collect();
            let removed = stale.len();
            for path in stale {
                self.remove_file(&path);
            }
            counters.add(|store| &store.maintenance_files_removed, removed);
        }
        if !self.complete {
            counters.add(|store| &store.incomplete_tables, 1);
        }
        self.usable = self.complete;
        true
    }

    fn accounted_usage(&self) -> usize {
        self.view
            .retained_owner_bytes()
            .saturating_add(self.accounted)
            .saturating_add(
                self.files
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(PathBuf, FileEntry)>()),
            )
            .saturating_add(
                self.postings
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(Box<str>, BTreeSet<PathBuf>)>()),
            )
            .saturating_add(self.documentation.accounted_usage())
    }

    fn replace_file(
        &mut self,
        path: PathBuf,
        text: Arc<str>,
        facts: (Box<[Box<str>]>, bool),
        parse_config: Option<ParseConfig>,
    ) {
        let (names, colon_brace) = facts;
        if let Some(old) = self.files.remove(&path) {
            self.pinned_text_bytes = self.pinned_text_bytes.saturating_sub(old.text.len());
            self.unpost(&path, &old.names);
            if old.colon_brace {
                self.colon_braces.remove(&crate::base_db::path_key(&path));
            }
            self.accounted = self.accounted.saturating_sub(old.bytes);
        }
        let mut bytes = path.as_os_str().len()
            + text.len()
            + 4 * (std::mem::size_of::<FileEntry>() + std::mem::size_of::<PathBuf>())
            + names.len() * std::mem::size_of::<Box<str>>();
        if colon_brace {
            self.colon_braces.insert(crate::base_db::path_key(&path));
            bytes += posting_edge_bytes(&path);
        }
        for name in &names {
            bytes += name.len();
        }
        for name in &names {
            let vacant = !self.postings.contains_key(name.as_ref());
            let postings = self.postings.entry(name.clone()).or_default();
            if vacant {
                self.accounted += posting_key_bytes(name);
            }
            if postings.insert(path.clone()) {
                self.accounted += posting_edge_bytes(&path);
            }
        }
        self.accounted += bytes;
        self.pinned_text_bytes += text.len();
        self.files.insert(
            path,
            FileEntry {
                text,
                names,
                colon_brace,
                parse_config,
                bytes,
            },
        );
    }

    fn remove_file(&mut self, path: &Path) {
        if let Some(entry) = self.files.remove(path) {
            self.pinned_text_bytes = self.pinned_text_bytes.saturating_sub(entry.text.len());
            self.unpost(path, &entry.names);
            if entry.colon_brace {
                self.colon_braces.remove(&crate::base_db::path_key(path));
            }
            self.accounted = self.accounted.saturating_sub(entry.bytes);
        }
    }

    fn unpost(&mut self, path: &Path, names: &[Box<str>]) {
        for name in names {
            let Some(postings) = self.postings.get_mut(name.as_ref()) else {
                continue;
            };
            if postings.remove(path) {
                self.accounted = self.accounted.saturating_sub(posting_edge_bytes(path));
            }
            if postings.is_empty() {
                self.postings.remove(name.as_ref());
                self.accounted = self.accounted.saturating_sub(posting_key_bytes(name));
            }
        }
    }

    /// Whether `path` is one of this generation's colon-brace candidates — the
    /// membership form of [`Self::candidates`]' question, so a caller that only
    /// needs "is the anchor document a candidate?" does not materialize the
    /// whole project-wide path list.
    #[cfg(test)]
    fn colon_brace_contains(&self, path: &Path, counters: &CounterStore) -> Option<bool> {
        counters.add(|store| &store.candidate_entries_visited, 1);
        Some(self.colon_braces.contains(&crate::base_db::path_key(path)))
    }

    /// The files that are **both** colon-brace candidates and spellers of
    /// `name`, answered by intersecting the two postings instead of
    /// materialising the project-wide colon-brace list.
    ///
    /// The two sides are not independent: a brace shape is a property of the
    /// text, so every file this returns is already proven to spell the name and
    /// to carry an unplaced colon-preceded brace. `Some(empty)` is the reliable
    /// negative (no file spells the name, or none of its spellers has the brace
    /// shape); `None` never comes from here — the whole generation proves both
    /// halves, and the caller only sees a value.
    fn colon_brace_spelled(&self, name: &str, counters: &CounterStore) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let Some(postings) = self.postings.get(name) else {
            return out;
        };
        for path in postings {
            counters.add(|store| &store.candidate_entries_visited, 1);
            if self.colon_braces.contains(&crate::base_db::path_key(path)) {
                out.push(path.clone());
            }
        }
        counters.add(|store| &store.paths_materialized, out.len());
        out
    }

    /// The candidate paths for `name`, or `Some(empty)` when no file in the
    /// table spells it (a reliable negative).
    fn candidates(&self, name: Option<&str>, counters: &CounterStore) -> Option<Vec<PathBuf>> {
        let postings = match name {
            Some(name) => self.postings.get(name),
            None => Some(&self.colon_braces),
        };
        let Some(postings) = postings else {
            counters.add(|store| &store.candidate_entries_visited, 0);
            counters.add(|store| &store.paths_materialized, 0);
            return Some(Vec::new());
        };
        counters.add(|store| &store.candidate_entries_visited, postings.len());
        counters.add(|store| &store.paths_materialized, postings.len());
        Some(postings.iter().cloned().collect())
    }
}

fn posting_edge_bytes(path: &Path) -> usize {
    path.as_os_str().len() + 4 * (std::mem::size_of::<PathBuf>() + std::mem::size_of::<usize>())
}

fn posting_key_bytes(name: &str) -> usize {
    name.len() + 4 * (std::mem::size_of::<Box<str>>() + std::mem::size_of::<BTreeSet<PathBuf>>())
}

fn counter_resident(counters: &CounterStore, index: &MemberCandidateIndex) {
    counters
        .pinned_text_bytes
        .store(index.pinned_text_bytes, Ordering::Relaxed);
    counters
        .resident_bytes
        .store(index.accounted_usage(), Ordering::Relaxed);
    counters
        .resident_files
        .store(index.files.len(), Ordering::Relaxed);
    counters
        .resident_names
        .store(index.postings.len(), Ordering::Relaxed);
    counters
        .jsdoc_type_resident_bytes
        .store(index.documentation.type_accounted, Ordering::Relaxed);
}

/// A bounded invalidation history, independent of which snapshot last queried.
#[derive(Debug, Default)]
struct CandidateChanges {
    revisions: BTreeMap<u64, Option<BTreeSet<PathBuf>>>,
}

impl CandidateChanges {
    fn note(&mut self, revision: u64, paths: Option<&[PathBuf]>) {
        let paths = paths.filter(|paths| {
            paths
                .iter()
                .map(|path| path.as_os_str().len() + std::mem::size_of::<PathBuf>())
                .sum::<usize>()
                <= 256 * 1024
        });
        let entry = self
            .revisions
            .entry(revision)
            .or_insert_with(|| Some(BTreeSet::new()));
        match (entry, paths) {
            (Some(held), Some(paths)) => held.extend(paths.iter().cloned()),
            (entry, None) => *entry = None,
            (None, Some(_)) => {}
        }
        let bytes: usize = self
            .revisions
            .values()
            .flatten()
            .flat_map(|paths| paths.iter())
            .map(|path| path.as_os_str().len() + std::mem::size_of::<PathBuf>())
            .sum();
        if self.revisions.len() > 128 || bytes > 256 * 1024 {
            self.revisions.clear();
            self.revisions.insert(revision, None);
        }
    }

    fn delta(&self, from: u64, to: u64) -> Option<Vec<PathBuf>> {
        if from >= to {
            return None;
        }
        let mut expected = from.checked_add(1)?;
        let mut paths = BTreeSet::new();
        for (&revision, change) in self.revisions.range(expected..=to) {
            if revision != expected {
                return None;
            }
            paths.extend(change.as_ref()?.iter().cloned());
            expected = revision.checked_add(1)?;
        }
        (expected == to.checked_add(1)?).then(|| paths.into_iter().collect())
    }
}

/// The session's one resident member-candidate generation.
///
/// Host-owned and shared by every snapshot the host produces (see the module
/// docs). The lock is only held for the lookup/mutation itself: a caller gets
/// an owned `Vec<PathBuf>` and the stats are read from atomics, so feature work
/// never runs under the lock.
#[derive(Debug)]
pub struct MemberCandidateCell {
    held: RwLock<Option<MemberCandidateIndex>>,
    building: AtomicBool,
    /// A retired owner cannot be re-enabled by a retained snapshot.
    retired: AtomicBool,
    background_only: AtomicBool,
    changes: RwLock<CandidateChanges>,
    counters: Arc<CounterStore>,
    max_bytes: AtomicUsize,
    /// One revision's lexical spelling files, keyed by name. This is not the
    /// generation: it holds no texts, tokens or postings, only the paths a
    /// name's byte scan found, so it answers a rename request without either
    /// the project-wide lex or a per-request text scan.
    spellings: RwLock<Option<SpellingCache>>,
    member_references: RwLock<Option<MemberReferenceCache>>,
}

/// The revision a spelling cache answers for, and the names it has resolved.
#[derive(Debug)]
struct SpellingCache {
    view: ViewKey,
    files: HashMap<Box<str>, Arc<[PathBuf]>>,
    accounted: usize,
}

/// Names one revision caches before the cache is dropped. Each entry holds only
/// the paths that spell one name; the bound keeps a pathological query mix from
/// growing it without limit.
const SPELLING_CACHE_NAMES: usize = 256;

/// One exact reference location, independent of protocol types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedMemberReference {
    pub(crate) uri: String,
    pub(crate) start_line: u32,
    pub(crate) start_character: u32,
    pub(crate) end_line: u32,
    pub(crate) end_character: u32,
    pub(crate) declaration: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MemberReferenceKey(Box<[(PathBuf, u32, u32)]>);

impl MemberReferenceKey {
    fn new(identities: &[(PathBuf, TextRange)]) -> MemberReferenceKey {
        MemberReferenceKey(
            identities
                .iter()
                .map(|(path, range)| {
                    (
                        path.clone(),
                        u32::from(range.start()),
                        u32::from(range.end()),
                    )
                })
                .collect(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ExactReferenceKey {
    Declaration(MemberReferenceKey),
    Intrinsic(Box<str>),
}

#[derive(Debug)]
struct CachedReferenceSet {
    rows: Arc<[CachedMemberReference]>,
    bytes: usize,
}

#[derive(Debug)]
struct MemberReferenceCache {
    revision: u64,
    view: ReferenceViewKey,
    entries: HashMap<ExactReferenceKey, CachedReferenceSet>,
    order: VecDeque<ExactReferenceKey>,
    accounted: usize,
}

enum ExactReferenceLookup {
    Hit(ExactReferenceHit),
    Miss,
    ViewRejected,
}

struct ExactReferenceHit {
    rows: Arc<[CachedMemberReference]>,
    revision_reuse: bool,
}

enum ExactReferenceInstall {
    Inserted,
    Rejected,
    Cancelled,
}

/// The semantic inputs an exact reference set was computed from. A global
/// revision or a replacement `Inputs` allocation with equal content can move
/// while every fact below stays equal, so the exact answer remains reusable.
#[derive(Debug, Clone)]
struct ReferenceViewKey {
    project: Weak<crate::project::model::ProjectModel>,
    source_roots: [u8; 32],
    inputs: [u8; 32],
    overlays: [u8; 32],
    sdk: Weak<crate::resolution::sdk::SdkModel>,
    config: Weak<super::snapshot::ConfigInputs>,
    structural: u64,
}

impl ReferenceViewKey {
    fn of(snapshot: &AnalysisSnapshot) -> ReferenceViewKey {
        let view = ViewKey::of(snapshot);
        ReferenceViewKey {
            project: view.project,
            source_roots: view.source_roots,
            inputs: view.inputs,
            overlays: view.overlays,
            sdk: view.sdk,
            config: Arc::downgrade(snapshot.config()),
            structural: view.structural,
        }
    }

    fn semantically_eq(&self, other: &ReferenceViewKey) -> bool {
        matches_owner(&self.project, &other.project, PartialEq::eq)
            && self.source_roots == other.source_roots
            && self.inputs == other.inputs
            && self.overlays == other.overlays
            && self.structural == other.structural
            && matches_owner(&self.sdk, &other.sdk, PartialEq::eq)
            && matches_owner(&self.config, &other.config, |left, right| {
                left.shares_reference_inputs(right)
            })
    }

    fn retained_owner_bytes(&self) -> usize {
        retained_owner_bytes::<crate::project::model::ProjectModel>()
            + retained_owner_bytes::<crate::resolution::sdk::SdkModel>()
            + retained_owner_bytes::<super::snapshot::ConfigInputs>()
    }
}

/// Exact declaration and intrinsic-keyword reference sets for one snapshot view.
///
/// The key is the declaration identity the live scan answers for, so a second
/// request from another use or from the declaration returns the same ordered
/// set without repeating the whole-table receiver proof. A view change drops
/// the generation on the next miss; no occurrence answer reads these rows
/// without matching the captured snapshot's identity.
const MEMBER_REFERENCE_CACHE_ENTRIES: usize = 32;
const MEMBER_REFERENCE_CACHE_BYTES: usize = 32 * 1024 * 1024;

struct CandidateBuildClaim<'a>(&'a MemberCandidateCell);

impl Drop for CandidateBuildClaim<'_> {
    fn drop(&mut self) {
        self.0.counters.in_flight_bytes.store(0, Ordering::Relaxed);
        let pinned = self
            .0
            .held
            .read()
            .ok()
            .and_then(|held| held.as_ref().map(|index| index.pinned_text_bytes))
            .unwrap_or(0);
        self.0
            .counters
            .pinned_text_bytes
            .store(pinned, Ordering::Relaxed);
        self.0.building.store(false, Ordering::Release);
    }
}

impl MemberCandidateCell {
    fn claim_build(&self) -> Option<CandidateBuildClaim<'_>> {
        self.building
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| CandidateBuildClaim(self))
    }

    pub(crate) fn note_paths(&self, revision: u64, paths: &[PathBuf]) {
        self.changes
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .note(revision, Some(paths));
    }

    pub(crate) fn note_structural(&self, revision: u64) {
        self.changes
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .note(revision, None);
    }

    fn delta(
        &self,
        index: &MemberCandidateIndex,
        snapshot: &AnalysisSnapshot,
    ) -> Option<Vec<PathBuf>> {
        if !index.usable
            || !matches_owner(
                &index.view.project,
                &Arc::downgrade(&snapshot.project),
                PartialEq::eq,
            )
            || !matches_owner(
                &index.view.sdk,
                &Arc::downgrade(&snapshot.sdk),
                PartialEq::eq,
            )
            || index.view.source_roots != snapshot.source_roots_identity()
        {
            return None;
        }
        self.changes
            .read()
            .ok()?
            .delta(index.view.revision, snapshot.revision)
    }

    pub(crate) fn use_background_preparation(&self) {
        self.background_only.store(true, Ordering::Release);
    }

    /// An empty cell with the default budget.
    pub(crate) fn new() -> MemberCandidateCell {
        MemberCandidateCell::with_limits(MemberCandidateLimits::default())
    }

    /// An empty cell with `limits`.
    pub(crate) fn with_limits(limits: MemberCandidateLimits) -> MemberCandidateCell {
        MemberCandidateCell {
            held: RwLock::new(None),
            building: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            background_only: AtomicBool::new(false),
            changes: RwLock::new(CandidateChanges::default()),
            counters: Arc::new(CounterStore::default()),
            max_bytes: AtomicUsize::new(limits.max_bytes),
            spellings: RwLock::new(None),
            member_references: RwLock::new(None),
        }
    }

    /// A plain reading of the counters, without the generation lock.
    pub(crate) fn stats(&self) -> MemberCandidateStats {
        let mut stats = self.counters.snapshot();
        stats.budget_bytes = self.max_bytes.load(Ordering::Relaxed);
        stats
    }

    /// Replace the budget (the oracle/negative-control entry).
    pub(crate) fn set_max_bytes(&self, max_bytes: usize) {
        let mut held = self.held.write().unwrap_or_else(PoisonError::into_inner);
        let mut spellings = self
            .spellings
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if self.retired.load(Ordering::Acquire) {
            return;
        }
        self.max_bytes.store(max_bytes, Ordering::Relaxed);
        let generation_bytes = self.counters.resident_bytes.load(Ordering::Relaxed);
        let spelling_bytes = self.counters.spelling_cache_bytes.load(Ordering::Relaxed);
        let reference_bytes = self
            .counters
            .member_reference_cache_bytes
            .load(Ordering::Relaxed);
        if generation_bytes
            .saturating_add(spelling_bytes)
            .saturating_add(reference_bytes)
            > max_bytes
        {
            self.clear_member_references();
        }
        if max_bytes == 0 || generation_bytes.saturating_add(spelling_bytes) > max_bytes {
            self.clear_admission(&mut held, &mut spellings);
        }
    }

    /// Permanently disable this candidate owner and release both the generation
    /// and spelling admissions.
    pub(crate) fn retire(&self) {
        let mut held = self.held.write().unwrap_or_else(PoisonError::into_inner);
        let mut spellings = self
            .spellings
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        self.retired.store(true, Ordering::Release);
        self.max_bytes.store(0, Ordering::Release);
        self.clear_admission(&mut held, &mut spellings);
    }

    fn clear_admission(
        &self,
        held: &mut Option<MemberCandidateIndex>,
        spellings: &mut Option<SpellingCache>,
    ) {
        if let Some(index) = held.as_ref() {
            self.counters.add(
                |store| &store.documentation_index_evictions,
                index.documentation.files.len(),
            );
        }
        *held = None;
        self.counters.resident_bytes.store(0, Ordering::Relaxed);
        self.counters
            .jsdoc_type_resident_bytes
            .store(0, Ordering::Relaxed);
        self.counters.pinned_text_bytes.store(0, Ordering::Relaxed);
        self.counters.resident_files.store(0, Ordering::Relaxed);
        self.counters.resident_names.store(0, Ordering::Relaxed);
        self.clear_member_references();
        *spellings = None;
        self.counters
            .spelling_cache_bytes
            .store(0, Ordering::Relaxed);
    }

    fn clear_member_references(&self) {
        let mut cache = self
            .member_references
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(cache) = cache.as_ref() {
            self.counters.add(
                |store| &store.member_reference_cache_evictions,
                cache.entries.len(),
            );
        }
        *cache = None;
        self.counters
            .member_reference_cache_entries
            .store(0, Ordering::Relaxed);
        self.counters
            .member_reference_cache_bytes
            .store(0, Ordering::Relaxed);
        self.counters
            .exact_reference_cache_resident_bytes
            .store(0, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn clear_member_references_for_test(&self) {
        self.clear_member_references();
    }

    /// Record one file lexed by the query's token memo.
    pub(crate) fn record_query_lex(&self, bytes: usize) {
        self.counters.add(|store| &store.query_lex_files, 1);
        self.counters.add(|store| &store.query_lex_bytes, bytes);
    }

    /// Record one candidate file's text read by a member scan.
    pub(crate) fn record_query_text(&self, bytes: usize) {
        self.counters.add(|store| &store.query_text_bytes, bytes);
    }

    /// Record one file whose import bindings `class_bindings` resolved.
    pub(crate) fn record_class_bindings(&self, resolves: usize) {
        self.counters.add(|store| &store.class_binding_files, 1);
        self.counters
            .add(|store| &store.class_binding_resolves, resolves);
    }

    /// The candidate paths of `name` in `snapshot`'s file table, or `None` when
    /// the index cannot answer provably and the caller must use the exact
    /// full-table walk.
    ///
    /// `Some(Vec::new())` is a **reliable negative** — no file of the table
    /// spells the name — and is only answered from a whole generation; every
    /// other state (disabled, empty, incomplete, over budget, cancelled,
    /// poisoned) answers `None`, which is a fallback, never an empty answer.
    pub(crate) fn lookup(&self, snapshot: &AnalysisSnapshot, name: &str) -> Option<Vec<PathBuf>> {
        self.lookup_candidates(snapshot, CandidateQuery::Name(name))
    }

    /// The files whose JSDoc links can target `name`, answered by the same
    /// resident generation and budget as member spellings.
    ///
    /// `Some(empty)` is a reliable negative from a complete documentation
    /// index. An incomplete index, a budget reset, cancellation, a poisoned
    /// lock, or an in-flight build all answer `None`; the caller then performs
    /// the exact SDK documentation scan.
    pub(crate) fn documentation_link_candidates(
        &self,
        snapshot: &AnalysisSnapshot,
        name: &str,
    ) -> Option<Vec<PathBuf>> {
        let answer = self.lookup_candidates(snapshot, CandidateQuery::Documentation(name));
        if answer.is_some() {
            self.counters
                .add(|store| &store.documentation_cache_hits, 1);
            self.counters
                .add(|store| &store.jsdoc_type_candidate_cache_hits, 1);
        } else {
            self.counters
                .add(|store| &store.documentation_cache_misses, 1);
            self.counters
                .add(|store| &store.jsdoc_type_candidate_cache_misses, 1);
        }
        answer
    }

    /// SDK files whose lexed identifiers may spell `name`.
    ///
    /// This is a conservative lexical index over the same SDK texts the
    /// documentation generation already scans. A hit still passes through the
    /// request's exact binder/token identity check; `None` keeps the historical
    /// exact SDK scan.
    pub(crate) fn ambient_spelling_candidates(
        &self,
        snapshot: &AnalysisSnapshot,
        name: &str,
    ) -> Option<Vec<PathBuf>> {
        let answer = self.lookup_candidates(snapshot, CandidateQuery::SdkSpelling(name));
        if answer.is_some() {
            self.counters
                .add(|store| &store.ambient_spelling_cache_hits, 1);
        } else {
            self.counters
                .add(|store| &store.ambient_spelling_cache_misses, 1);
        }
        answer
    }

    /// The table files whose text spells `name` as a whole identifier token.
    ///
    /// The answer is a **lexical superset** by design: it matches comments and
    /// strings too, so a file it rejects cannot spell a token an occurrence
    /// reader would accept. It is cached for one revision (the view key), so a
    /// hot rename request pays neither the shared generation's build nor a
    /// project-wide text scan.
    ///
    /// `None` means a table text was unpublished, so the absence of the name is
    /// not proven; the caller keeps its historical fallback.
    pub(crate) fn spelling_files(
        &self,
        snapshot: &AnalysisSnapshot,
        name: &str,
    ) -> Option<Arc<[PathBuf]>> {
        let view = ViewKey::of(snapshot);
        if let Ok(cache) = self.spellings.read()
            && let Some(cache) = cache.as_ref()
            && cache.view.semantically_eq(&view)
            && let Some(files) = cache.files.get(name)
        {
            self.counters.add(|store| &store.spelling_cache_hits, 1);
            return Some(files.clone());
        }
        self.counters.add(|store| &store.spelling_cache_misses, 1);
        let mut files = Vec::new();
        for path in snapshot.known_paths() {
            // An SDK declaration is read-only external input; it cannot import
            // or re-export a project symbol, so it cannot carry an occurrence
            // of one. Excluding it keeps a common name (an SDK's own `Status`)
            // from widening a project rename's closure.
            if snapshot.sdk.owns_declaration_path(&path) {
                continue;
            }
            let text = snapshot.text_for_path(&path)?;
            if text_mentions_identifier(&text, name) {
                files.push(path);
            }
        }
        let files: Arc<[PathBuf]> = files.into();
        if let Ok(mut cache) = self.spellings.write()
            && !self.retired.load(Ordering::Acquire)
            && self.max_bytes.load(Ordering::Relaxed) != 0
        {
            if cache
                .as_ref()
                .is_none_or(|cache| !cache.view.semantically_eq(&view))
            {
                let accounted = view.retained_owner_bytes();
                *cache = Some(SpellingCache {
                    view: view.clone(),
                    files: HashMap::new(),
                    accounted,
                });
            }
            if cache
                .as_ref()
                .is_some_and(|cache| cache.view.semantically_eq(&view))
            {
                let bytes = name.len()
                    + files
                        .iter()
                        .map(|path| posting_edge_bytes(path))
                        .sum::<usize>();
                let generation_bytes = self.counters.resident_bytes.load(Ordering::Relaxed);
                let reference_bytes = self
                    .counters
                    .member_reference_cache_bytes
                    .load(Ordering::Relaxed);
                let available = self
                    .max_bytes
                    .load(Ordering::Relaxed)
                    .saturating_sub(generation_bytes)
                    .saturating_sub(reference_bytes);
                let owner_bytes = cache
                    .as_ref()
                    .map(|cache| cache.view.retained_owner_bytes())
                    .unwrap_or(0);
                if owner_bytes > available {
                    *cache = None;
                    self.counters
                        .spelling_cache_bytes
                        .store(0, Ordering::Relaxed);
                    return Some(files);
                }
                if let Some(held) = cache.as_mut() {
                    if !held.files.contains_key(name) {
                        if held.files.len() >= SPELLING_CACHE_NAMES
                            || held
                                .accounted
                                .saturating_add(owner_bytes)
                                .saturating_add(bytes)
                                > available
                        {
                            held.files = HashMap::new();
                            held.accounted = owner_bytes;
                        }
                        if held.accounted.saturating_add(bytes) <= available {
                            held.accounted += bytes;
                            held.files.insert(Box::from(name), files.clone());
                        }
                    }
                    self.counters
                        .spelling_cache_bytes
                        .store(held.accounted, Ordering::Relaxed);
                }
            }
        }
        Some(files)
    }

    /// The exact reference set for cacheable declaration identities in this
    /// snapshot's view, when one has already been computed.
    pub(crate) fn cached_member_references(
        &self,
        snapshot: &AnalysisSnapshot,
        identities: &[(PathBuf, TextRange)],
    ) -> Option<Arc<[CachedMemberReference]>> {
        if self.generation_disabled() || !snapshot.project_inputs_complete() {
            return None;
        }
        let key = ExactReferenceKey::Declaration(MemberReferenceKey::new(identities));
        match self.lookup_exact_reference_cache(snapshot, key) {
            ExactReferenceLookup::Hit(hit) => {
                self.counters
                    .add(|store| &store.member_reference_cache_hits, 1);
                if hit.revision_reuse {
                    self.counters
                        .add(|store| &store.member_reference_cache_revision_reuses, 1);
                }
                Some(hit.rows)
            }
            ExactReferenceLookup::Miss => {
                self.counters
                    .add(|store| &store.member_reference_cache_misses, 1);
                None
            }
            ExactReferenceLookup::ViewRejected => {
                self.counters
                    .add(|store| &store.member_reference_cache_view_rejections, 1);
                self.counters
                    .add(|store| &store.member_reference_cache_misses, 1);
                None
            }
        }
    }

    /// The exact intrinsic-keyword occurrence set for `snapshot`'s view.
    pub(crate) fn cached_intrinsic_references(
        &self,
        snapshot: &AnalysisSnapshot,
        name: &str,
    ) -> Option<Arc<[CachedMemberReference]>> {
        if self.generation_disabled() || !snapshot.project_inputs_complete() {
            return None;
        }
        let key = ExactReferenceKey::Intrinsic(Box::from(name));
        match self.lookup_exact_reference_cache(snapshot, key) {
            ExactReferenceLookup::Hit(hit) => {
                self.counters
                    .add(|store| &store.intrinsic_reference_cache_hits, 1);
                if hit.revision_reuse {
                    self.counters
                        .add(|store| &store.intrinsic_reference_cache_revision_reuses, 1);
                }
                Some(hit.rows)
            }
            ExactReferenceLookup::Miss => {
                self.counters
                    .add(|store| &store.intrinsic_reference_cache_misses, 1);
                None
            }
            ExactReferenceLookup::ViewRejected => {
                self.counters
                    .add(|store| &store.intrinsic_reference_cache_view_rejections, 1);
                self.counters
                    .add(|store| &store.intrinsic_reference_cache_misses, 1);
                None
            }
        }
    }

    fn lookup_exact_reference_cache(
        &self,
        snapshot: &AnalysisSnapshot,
        key: ExactReferenceKey,
    ) -> ExactReferenceLookup {
        let view = ReferenceViewKey::of(snapshot);
        let mut cache = self
            .member_references
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(held) = cache.as_ref() else {
            return ExactReferenceLookup::Miss;
        };
        if !held.view.semantically_eq(&view) {
            self.counters.add(
                |store| &store.member_reference_cache_evictions,
                held.entries.len(),
            );
            let owner_bytes = view.retained_owner_bytes();
            let admission_limit = self
                .max_bytes
                .load(Ordering::Relaxed)
                .saturating_sub(self.counters.resident_bytes.load(Ordering::Relaxed))
                .saturating_sub(self.counters.spelling_cache_bytes.load(Ordering::Relaxed))
                .min(MEMBER_REFERENCE_CACHE_BYTES);
            let accounted = if owner_bytes <= admission_limit {
                *cache = Some(MemberReferenceCache {
                    revision: snapshot.revision,
                    view: view.clone(),
                    entries: HashMap::new(),
                    order: VecDeque::new(),
                    accounted: owner_bytes,
                });
                owner_bytes
            } else {
                *cache = None;
                0
            };
            self.counters
                .member_reference_cache_entries
                .store(0, Ordering::Relaxed);
            self.counters
                .member_reference_cache_bytes
                .store(accounted, Ordering::Relaxed);
            self.counters
                .exact_reference_cache_resident_bytes
                .store(accounted, Ordering::Relaxed);
            return ExactReferenceLookup::ViewRejected;
        }
        let cache = cache
            .as_mut()
            .expect("the resident cache was checked above");
        let revision_reuse = cache.revision != snapshot.revision;
        let Some(entry) = cache.entries.get(&key) else {
            return ExactReferenceLookup::Miss;
        };
        let rows = entry.rows.clone();
        // Keep the installed revision so every request from an equal semantic
        // view reports that it reused the answer across the revision move.
        if let Some(index) = cache.order.iter().position(|held| held == &key) {
            cache.order.remove(index);
        }
        cache.order.push_back(key);
        ExactReferenceLookup::Hit(ExactReferenceHit {
            rows,
            revision_reuse,
        })
    }

    fn install_exact_reference_cache(
        &self,
        snapshot: &AnalysisSnapshot,
        key: ExactReferenceKey,
        rows: Vec<CachedMemberReference>,
    ) -> ExactReferenceInstall {
        let bytes = exact_reference_key_bytes(&key)
            + rows
                .iter()
                .map(|row| {
                    row.uri.len()
                        + std::mem::size_of::<CachedMemberReference>()
                        + std::mem::size_of::<usize>()
                })
                .sum::<usize>();
        if bytes > MEMBER_REFERENCE_CACHE_BYTES {
            return ExactReferenceInstall::Rejected;
        }
        let view = ReferenceViewKey::of(snapshot);
        let mut cache = self
            .member_references
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if snapshot.cancelled() {
            return ExactReferenceInstall::Cancelled;
        }
        let generation_bytes = self.counters.resident_bytes.load(Ordering::Relaxed);
        let spelling_bytes = self.counters.spelling_cache_bytes.load(Ordering::Relaxed);
        let admission_limit = self
            .max_bytes
            .load(Ordering::Relaxed)
            .saturating_sub(generation_bytes)
            .saturating_sub(spelling_bytes)
            .min(MEMBER_REFERENCE_CACHE_BYTES);
        let owner_bytes = view.retained_owner_bytes();
        if owner_bytes.saturating_add(bytes) > admission_limit {
            if let Some(old) = cache
                .as_ref()
                .filter(|cache| !cache.view.semantically_eq(&view))
            {
                self.counters.add(
                    |store| &store.member_reference_cache_evictions,
                    old.entries.len(),
                );
                *cache = None;
                self.counters
                    .member_reference_cache_entries
                    .store(0, Ordering::Relaxed);
                self.counters
                    .member_reference_cache_bytes
                    .store(0, Ordering::Relaxed);
                self.counters
                    .exact_reference_cache_resident_bytes
                    .store(0, Ordering::Relaxed);
            }
            self.counters
                .add(|store| &store.member_reference_cache_rejected_admissions, 1);
            return ExactReferenceInstall::Rejected;
        }
        if cache
            .as_ref()
            .is_none_or(|cache| !cache.view.semantically_eq(&view))
        {
            if let Some(old) = cache.as_ref() {
                self.counters.add(
                    |store| &store.member_reference_cache_evictions,
                    old.entries.len(),
                );
            }
            *cache = Some(MemberReferenceCache {
                revision: snapshot.revision,
                view,
                entries: HashMap::new(),
                order: VecDeque::new(),
                accounted: owner_bytes,
            });
        }
        let cache = cache.as_mut().expect("the cache was installed above");
        cache.revision = cache.revision.max(snapshot.revision);
        if let Some(old) = cache.entries.remove(&key) {
            cache.accounted = cache.accounted.saturating_sub(old.bytes);
            if let Some(index) = cache.order.iter().position(|held| held == &key) {
                cache.order.remove(index);
            }
        }
        cache.accounted = cache.accounted.saturating_add(bytes);
        cache.entries.insert(
            key.clone(),
            CachedReferenceSet {
                rows: rows.into(),
                bytes,
            },
        );
        cache.order.push_back(key);
        let mut evicted = 0;
        while cache.entries.len() > MEMBER_REFERENCE_CACHE_ENTRIES
            || cache.accounted > admission_limit
        {
            let Some(oldest) = cache.order.pop_front() else {
                break;
            };
            if let Some(old) = cache.entries.remove(&oldest) {
                cache.accounted = cache.accounted.saturating_sub(old.bytes);
                evicted += 1;
            }
        }
        if evicted > 0 {
            self.counters
                .add(|store| &store.member_reference_cache_evictions, evicted);
        }
        self.counters
            .member_reference_cache_entries
            .store(cache.entries.len(), Ordering::Relaxed);
        self.counters
            .member_reference_cache_bytes
            .store(cache.accounted, Ordering::Relaxed);
        self.counters
            .exact_reference_cache_resident_bytes
            .store(cache.accounted, Ordering::Relaxed);
        ExactReferenceInstall::Inserted
    }

    /// Install one complete declaration reference set for `snapshot`.
    ///
    /// Cache only nonempty, complete results from uncancelled requests.
    pub(crate) fn cache_member_references(
        &self,
        snapshot: &AnalysisSnapshot,
        identities: &[(PathBuf, TextRange)],
        rows: Vec<CachedMemberReference>,
    ) {
        let rows = deduplicate_member_reference_rows(rows);
        if identities.is_empty()
            || rows.is_empty()
            || self.generation_disabled()
            || !snapshot.project_inputs_complete()
            || snapshot.cancelled()
        {
            return;
        }
        let key = ExactReferenceKey::Declaration(MemberReferenceKey::new(identities));
        match self.install_exact_reference_cache(snapshot, key, rows) {
            ExactReferenceInstall::Inserted => {
                self.counters
                    .add(|store| &store.member_reference_cache_inserts, 1);
            }
            ExactReferenceInstall::Rejected => {
                self.counters
                    .add(|store| &store.exact_reference_cache_rejected_admissions, 1);
            }
            ExactReferenceInstall::Cancelled => {}
        }
    }

    /// Install one complete intrinsic-keyword occurrence set.
    pub(crate) fn cache_intrinsic_references(
        &self,
        snapshot: &AnalysisSnapshot,
        name: &str,
        rows: Vec<CachedMemberReference>,
    ) {
        let rows = deduplicate_member_reference_rows(rows);
        if name.is_empty()
            || rows.is_empty()
            || self.generation_disabled()
            || !snapshot.project_inputs_complete()
            || snapshot.cancelled()
        {
            return;
        }
        let key = ExactReferenceKey::Intrinsic(Box::from(name));
        match self.install_exact_reference_cache(snapshot, key, rows) {
            ExactReferenceInstall::Inserted => {
                self.counters
                    .add(|store| &store.intrinsic_reference_cache_inserts, 1);
            }
            ExactReferenceInstall::Rejected => {
                self.counters
                    .add(|store| &store.exact_reference_cache_rejected_admissions, 1);
            }
            ExactReferenceInstall::Cancelled => {}
        }
    }

    /// Whether this cell would answer only by building a generation: the
    /// caller then keeps its own lexical proof instead of paying the shared
    /// first preparation on a rename request.
    pub(crate) fn generation_disabled(&self) -> bool {
        self.max_bytes.load(Ordering::Relaxed) == 0
    }

    /// [`Self::colon_brace_spelled`] answered from an **already resident**
    /// generation for this view, or `None` when answering would need a build
    /// (or the generation is disabled/over budget/poisoned).
    ///
    /// A rename request must not trigger the shared first preparation: it uses
    /// this form when another feature already prepared the generation, and its
    /// own lexical spelling closure otherwise.
    pub(crate) fn colon_brace_spelled_resident(
        &self,
        snapshot: &AnalysisSnapshot,
        name: &str,
    ) -> Option<Vec<PathBuf>> {
        self.resident(snapshot, CandidateQuery::ColonBraceSpelled(name))
    }

    fn resident(
        &self,
        snapshot: &AnalysisSnapshot,
        query: CandidateQuery<'_>,
    ) -> Option<Vec<PathBuf>> {
        let view = ViewKey::of(snapshot);
        let max_bytes = self.max_bytes.load(Ordering::Relaxed);
        if max_bytes == 0 {
            return None;
        }
        let held = self.held.read().ok()?;
        let index = held.as_ref()?;
        if !index.view.semantically_eq(&view)
            || !index.usable
            || index.accounted_usage() > max_bytes
        {
            return None;
        }
        self.counters.add(|store| &store.lookups, 1);
        Self::answer(index, query, self.counters.as_ref())
    }

    pub(crate) fn prepare_generation(
        &self,
        snapshot: &AnalysisSnapshot,
        still_current: impl Fn() -> bool,
    ) -> bool {
        let max_bytes = self.max_bytes.load(Ordering::Relaxed);
        if max_bytes == 0 || snapshot.cancelled() || !still_current() {
            return false;
        }
        let Some(_claim) = self.claim_build() else {
            return false;
        };
        let view = ViewKey::of(snapshot);
        let Ok(mut held) = self.held.write() else {
            return false;
        };
        if let Some(index) = held.as_ref()
            && index.view.semantically_eq(&view)
            && index.accounted_usage() <= max_bytes
        {
            return index.usable;
        }
        // The generation, spelling and exact-reference caches share one
        // admission partition. A refreshed generation may consume all of it,
        // so neither path cache can remain alongside it.
        *self
            .spellings
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
        self.counters
            .spelling_cache_bytes
            .store(0, Ordering::Relaxed);
        self.clear_member_references();
        let mut index = held
            .take()
            .unwrap_or_else(|| MemberCandidateIndex::empty(view));
        self.counters.resident_bytes.store(0, Ordering::Relaxed);
        self.counters.resident_files.store(0, Ordering::Relaxed);
        self.counters.resident_names.store(0, Ordering::Relaxed);
        drop(held);

        // The shared claim owns maintenance too; readers never wait on lexing.
        let delta = self.delta(&index, snapshot);
        if !index.refresh(
            snapshot,
            self.counters.as_ref(),
            max_bytes,
            delta.as_deref(),
            || !snapshot.cancelled() && still_current(),
        ) {
            return false;
        }
        if let Ok(mut held) = self.held.write()
            && held.is_none()
            && !snapshot.cancelled()
            && still_current()
            && self.max_bytes.load(Ordering::Relaxed) == max_bytes
        {
            let mut spellings = self
                .spellings
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *spellings = None;
            self.counters
                .spelling_cache_bytes
                .store(0, Ordering::Relaxed);
            counter_resident(self.counters.as_ref(), &index);
            let usable = index.usable;
            *held = Some(index);
            return usable;
        }
        false
    }

    fn lookup_candidates(
        &self,
        snapshot: &AnalysisSnapshot,
        query: CandidateQuery<'_>,
    ) -> Option<Vec<PathBuf>> {
        let view = ViewKey::of(snapshot);
        let max_bytes = self.max_bytes.load(Ordering::Relaxed);
        {
            // A poisoned lock is a state this cell cannot vouch for: fall back
            // to the exact walk and count it, exactly like the empty slot. (The
            // cell holds one value, never a multi-step invariant, so poisoning
            // can only come from a panicking holder; recovering it silently
            // would hide that the generation may be half-updated.)
            let Ok(held) = self.held.read() else {
                self.counters.add(|store| &store.cache_misses, 1);
                self.counters.add(|store| &store.conservative_fallbacks, 1);
                return None;
            };
            // The budget is checked on the fast path too: a caller that lowers
            // it (the index-off oracle) must not keep answering from a
            // generation built under the old budget.
            if let Some(index) = held.as_ref()
                && index.view.semantically_eq(&view)
                && index.usable
                && max_bytes != 0
                && index.accounted_usage() <= max_bytes
            {
                self.counters.add(|store| &store.lookups, 1);
                return Self::answer(index, query, self.counters.as_ref());
            }
        }
        if max_bytes == 0 {
            self.counters.add(|store| &store.disabled_lookups, 1);
            self.counters.add(|store| &store.cache_misses, 1);
            self.counters.add(|store| &store.conservative_fallbacks, 1);
            return None;
        }
        if self.background_only.load(Ordering::Acquire) {
            self.counters.add(|store| &store.cache_misses, 1);
            self.counters.add(|store| &store.conservative_fallbacks, 1);
            return None;
        }
        if snapshot.cancelled() {
            // A cancelled request must not publish a half-built generation.
            self.counters.add(|store| &store.cache_misses, 1);
            return None;
        }
        let Some(_claim) = self.claim_build() else {
            self.counters.add(|store| &store.cache_misses, 1);
            self.counters.add(|store| &store.conservative_fallbacks, 1);
            return None;
        };
        let Ok(mut held) = self.held.write() else {
            self.counters.add(|store| &store.cache_misses, 1);
            self.counters.add(|store| &store.conservative_fallbacks, 1);
            return None;
        };
        let needs_refresh = match held.as_ref() {
            Some(index) => {
                !index.view.semantically_eq(&view) || index.accounted_usage() > max_bytes
            }
            None => true,
        };
        if needs_refresh {
            *self
                .spellings
                .write()
                .unwrap_or_else(PoisonError::into_inner) = None;
            self.counters
                .spelling_cache_bytes
                .store(0, Ordering::Relaxed);
            self.clear_member_references();
            let mut index = held
                .take()
                .unwrap_or_else(|| MemberCandidateIndex::empty(view));
            let delta = self.delta(&index, snapshot);
            if !index.refresh(
                snapshot,
                self.counters.as_ref(),
                max_bytes,
                delta.as_deref(),
                || !snapshot.cancelled(),
            ) {
                self.counters.resident_bytes.store(0, Ordering::Relaxed);
                self.counters
                    .jsdoc_type_resident_bytes
                    .store(0, Ordering::Relaxed);
                self.counters.resident_files.store(0, Ordering::Relaxed);
                self.counters.resident_names.store(0, Ordering::Relaxed);
                self.counters.add(|store| &store.cache_misses, 1);
                return None;
            }
            if self.retired.load(Ordering::Acquire)
                || self.max_bytes.load(Ordering::Relaxed) != max_bytes
                || index.accounted_usage() > max_bytes
            {
                self.counters.resident_bytes.store(0, Ordering::Relaxed);
                self.counters
                    .jsdoc_type_resident_bytes
                    .store(0, Ordering::Relaxed);
                self.counters.resident_files.store(0, Ordering::Relaxed);
                self.counters.resident_names.store(0, Ordering::Relaxed);
                self.counters.add(|store| &store.budget_fallbacks, 1);
                return None;
            }
            let mut spellings = self
                .spellings
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *spellings = None;
            self.counters
                .spelling_cache_bytes
                .store(0, Ordering::Relaxed);
            counter_resident(self.counters.as_ref(), &index);
            *held = Some(index);
        }
        let Some(index) = held.as_ref() else {
            self.counters.add(|store| &store.cache_misses, 1);
            return None;
        };
        if !index.usable {
            self.counters.add(|store| &store.conservative_fallbacks, 1);
            return None;
        }
        self.counters.add(|store| &store.lookups, 1);
        let answer = Self::answer(index, query, self.counters.as_ref());
        if answer.is_none() {
            self.counters.add(|store| &store.conservative_fallbacks, 1);
        }
        answer
    }

    /// One index answer in the caller's shape: a path list, or the membership
    /// bit projected into a one-entry list (`Some(vec![])`/`Some(vec![path])`)
    /// so the cell keeps a single fallback contract — `None` means "the
    /// generation cannot prove anything".
    fn answer(
        index: &MemberCandidateIndex,
        query: CandidateQuery<'_>,
        counters: &CounterStore,
    ) -> Option<Vec<PathBuf>> {
        match query {
            CandidateQuery::Name(name) => index.candidates(Some(name), counters),
            CandidateQuery::ColonBraceSpelled(name) => {
                Some(index.colon_brace_spelled(name, counters))
            }
            CandidateQuery::Documentation(name) => index.documentation.candidates(name, counters),
            CandidateQuery::SdkSpelling(name) => {
                index.documentation.spelling_candidates(name, counters)
            }
        }
    }
}

fn deduplicate_member_reference_rows(
    mut rows: Vec<CachedMemberReference>,
) -> Vec<CachedMemberReference> {
    let mut seen = std::collections::HashSet::new();
    rows.retain(|row| {
        seen.insert((
            row.uri.clone(),
            row.start_line,
            row.start_character,
            row.end_line,
            row.end_character,
        ))
    });
    rows
}

fn exact_reference_key_bytes(key: &ExactReferenceKey) -> usize {
    match key {
        ExactReferenceKey::Declaration(key) => {
            key.0
                .iter()
                .map(|(path, _, _)| {
                    path.as_os_str().len() + std::mem::size_of::<(PathBuf, u32, u32)>()
                })
                .sum::<usize>()
                + std::mem::size_of::<MemberReferenceKey>()
        }
        ExactReferenceKey::Intrinsic(name) => name.len() + std::mem::size_of::<ExactReferenceKey>(),
    }
}

/// What one lookup asks the resident generation.
#[derive(Clone, Copy)]
enum CandidateQuery<'a> {
    /// The files that spell `name`.
    Name(&'a str),
    /// The files in that group that also spell `name`.
    ColonBraceSpelled(&'a str),
    /// The files whose JSDoc links can name `name`.
    Documentation(&'a str),
    /// SDK files whose lexed identifier tokens can spell `name`.
    SdkSpelling(&'a str),
}

impl Default for MemberCandidateCell {
    fn default() -> MemberCandidateCell {
        MemberCandidateCell::new()
    }
}

/// The spellings of `text` the member proof can accept, sorted and
/// deduplicated: every identifier token, and every string token's plain or
/// escape-decoded inner text.
///
/// This is the module's load-bearing **superset** invariant: it must never
/// miss a token [`member_spelling`](crate::features::navigation) accepts. See
/// the module docs for the token-kind enumeration.
#[cfg(test)]
fn spelling_names(text: &str) -> (Box<[Box<str>]>, bool) {
    spelling_names_in(text, &lex(text).tokens)
}

/// Whether `text` contains `name` as a whole identifier token.
///
/// Deliberately coarser than the lexer (it also matches comments and strings):
/// the answer only bounds which texts an occurrence reader must visit, so the
/// superset never drops a file that carries an occurrence.
pub(crate) fn text_mentions_identifier(text: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut from = 0;
    while let Some(offset) = text[from..].find(name) {
        let start = from + offset;
        let end = start + name.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if !before.is_some_and(is_identifier_char) && !after.is_some_and(is_identifier_char) {
            return true;
        }
        // Advance one character, never one byte: `start` is a char boundary and
        // an overlapping match can be the standalone occurrence.
        let Some(next) = text[start..].chars().next() else {
            return false;
        };
        from = start + next.len_utf8();
    }
    false
}

fn is_identifier_char(character: char) -> bool {
    character == '_' || character == '$' || character.is_alphanumeric()
}

/// Whether the token run carries the lexical colon-preceded brace shape. This
/// is the **conservative negative** half of the unplaced-shorthand proof: no
/// such pair means the document cannot produce `ThisGroup::Unknown`, while a
/// pair still needs the CST check (`BraceContextIndex`). Shared with the
/// per-document rename probe so the index and the request cannot disagree.
pub(crate) fn may_have_colon_brace(tokens: &[Token]) -> bool {
    tokens
        .windows(2)
        .any(|pair| pair[0].kind == TokenKind::Colon && pair[1].kind == TokenKind::LBrace)
}

fn spelling_names_in(text: &str, tokens: &[Token]) -> (Box<[Box<str>]>, bool) {
    let mut names: BTreeSet<Box<str>> = BTreeSet::new();
    let colon_brace = may_have_colon_brace(tokens);
    for token in tokens {
        let start = u32::from(token.range.start()) as usize;
        let end = u32::from(token.range.end()) as usize;
        let Some(spelled) = text.get(start..end) else {
            continue;
        };
        match token.kind {
            // Every identifier spelling: member declaration, property access,
            // destructuring key. A reserved word is an `Ident` in this lexer,
            // so a property named `default` is covered too.
            TokenKind::Ident => {
                names.insert(Box::from(spelled));
            }
            TokenKind::String => {
                if let Some(inner) = string_inner(spelled)
                    && let Some(spelling) = string_spelling(inner)
                {
                    names.insert(spelling);
                }
            }
            // The proof accepts no other token kind as a member spelling; a
            // template's text or a regex's body never equals an identifier
            // name, and `#m` is not a spelling the proof reads.
            _ => {}
        }
    }
    (names.into_iter().collect(), colon_brace)
}

/// The text between a string token's quotes, or `None` for an unterminated
/// string (the lexer's error token keeps the whole tail, without a closing
/// quote).
fn string_inner(spelled: &str) -> Option<&str> {
    let bytes = spelled.as_bytes();
    let quote = *bytes.first()?;
    if quote != b'\'' && quote != b'"' {
        return None;
    }
    if bytes.len() < 2 || bytes.last() != Some(&quote) {
        return None;
    }
    spelled.get(1..spelled.len() - 1)
}

/// The spelling a string's inner text can carry: a plain inner text is indexed
/// as-is; an escaped one is indexed by its decoded value (and by its raw text
/// when the escape sequence is not one this reader understands, keeping the
/// superset direction).
///
/// Inner text containing whitespace is not a possible member name — the proof
/// compares the raw inner text with the declaration's identifier — so it is not
/// indexed; that keeps big string literals out of the posting table without
/// narrowing the accepted spellings.
fn string_spelling(inner: &str) -> Option<Box<str>> {
    if inner.is_empty() || inner.chars().any(char::is_whitespace) {
        return None;
    }
    match decode_escaped(inner) {
        Some(decoded) if !decoded.is_empty() => Some(decoded.into_boxed_str()),
        Some(_) => None,
        // An escape this reader does not understand is kept raw: a raw string
        // never equals an identifier, so indexing it is harmless, while a
        // future proof that reads it would still find its file.
        None => Some(Box::from(inner)),
    }
}

/// Decode ECMAScript string escapes for indexing purposes. `None` when the
/// inner text holds an escape this reader does not decode (then the caller
/// keeps the raw text as a conservative candidate).
fn decode_escaped(inner: &str) -> Option<String> {
    if !inner.contains('\\') {
        return Some(inner.to_string());
    }
    let mut decoded = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            decoded.push(c);
            continue;
        }
        let escape = chars.next()?;
        match escape {
            'n' => decoded.push('\n'),
            'r' => decoded.push('\r'),
            't' => decoded.push('\t'),
            'b' => decoded.push('\u{0008}'),
            'f' => decoded.push('\u{000c}'),
            'v' => decoded.push('\u{000b}'),
            '0' => decoded.push('\0'),
            '\'' => decoded.push('\''),
            '"' => decoded.push('"'),
            '\\' => decoded.push('\\'),
            'x' => {
                let high = chars.next()?.to_digit(16)?;
                let low = chars.next()?.to_digit(16)?;
                decoded.push(char::from_u32(high * 16 + low)?);
            }
            'u' => {
                let value = if chars.peek() == Some(&'{') {
                    chars.next();
                    let mut value: u32 = 0;
                    let mut any = false;
                    loop {
                        let c = chars.next()?;
                        if c == '}' {
                            break;
                        }
                        value = value.checked_mul(16)?.checked_add(c.to_digit(16)?)?;
                        any = true;
                    }
                    if !any {
                        return None;
                    }
                    value
                } else {
                    let mut value: u32 = 0;
                    for _ in 0..4 {
                        value = value * 16 + chars.next()?.to_digit(16)?;
                    }
                    value
                };
                decoded.push(char::from_u32(value)?);
            }
            _ => return None,
        }
    }
    Some(decoded)
}

struct DocumentationExtraction {
    names: Box<[Box<str>]>,
    type_names: Box<[Box<str>]>,
    identifier_hashes: Box<[u64]>,
    type_identifiers: usize,
    complete: bool,
}

fn documentation_names_in(text: &str) -> DocumentationExtraction {
    let mut names = BTreeSet::new();
    let mut type_names = BTreeSet::new();
    let mut type_identifiers = 0usize;
    let mut complete = true;
    let mut from = 0usize;
    while let Some(relative) = text[from..].find("/**") {
        let start = from + relative;
        let Some(close) = text[start + 3..].find("*/") else {
            break;
        };
        let end = start + 3 + close + 2;
        let range = TextRange::new(
            u32::try_from(start).unwrap_or(u32::MAX).into(),
            u32::try_from(end).unwrap_or(u32::MAX).into(),
        );
        for link in parse_links(text, range) {
            let target = match link.target {
                DocLinkTarget::Local { name } => Some(name),
                DocLinkTarget::ModuleSymbol { symbol, .. } => Some(symbol),
                DocLinkTarget::Url { .. } | DocLinkTarget::Scheme { .. } => None,
            };
            let Some(target) = target else {
                continue;
            };
            if !target.is_empty() {
                names.insert(Box::from(target.as_str()));
            }
            for segment in target.split(['.', '#', '~']) {
                // A local target may carry the member's signature
                // (`CommonMethod#width(value: Length)`): the posting is the
                // member's name, not the whole call shape.
                let segment = segment.split('(').next().unwrap_or(segment);
                if !segment.is_empty() {
                    names.insert(Box::from(segment));
                }
            }
        }
        let parsed_types = parse_type_references(text, range);
        complete &= parsed_types.complete;
        for reference in parsed_types.references {
            if !reference.tag.projects_references() {
                continue;
            }
            for identifier in reference.identifiers {
                type_identifiers += 1;
                names.insert(Box::from(identifier.path.as_str()));
                type_names.insert(Box::from(identifier.path.as_str()));
                if let Some(segment) = identifier.path.rsplit('.').next() {
                    names.insert(Box::from(segment));
                    type_names.insert(Box::from(segment));
                }
            }
        }
        from = end;
    }
    DocumentationExtraction {
        names: names.into_iter().collect(),
        type_names: type_names.into_iter().collect(),
        identifier_hashes: identifier_hashes_in(text),
        type_identifiers,
        complete,
    }
}

/// Conservative transient allocation allowed while one file is lexed.
///
/// A byte can yield a token and a lexical error. This estimate is deliberately
/// independent of the lexer's implementation so an implementation change
/// cannot silently move resident allocation outside the configured budget.
fn lexer_extraction_allowance(text_bytes: usize) -> usize {
    text_bytes.saturating_mul(64).saturating_add(64 * 1024)
}

/// This extraction parses comment spans and scans identifiers in place. It does
/// not retain source text or allocate one item per source byte, but a bounded
/// multiple of the text keeps transient link/type candidates inside the
/// accounted envelope before they are admitted.
fn documentation_extraction_allowance(text_bytes: usize) -> usize {
    text_bytes.saturating_mul(4).saturating_add(64 * 1024)
}

/// A deterministic 64-bit fingerprint of one identifier spelling.
///
/// The resident index uses the fingerprint only to reject files. A collision
/// admits a false-positive candidate whose identity the request still proves,
/// so changing this function affects residency and candidate breadth, never an
/// answer.
fn identifier_fingerprint(name: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in name.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Sorted, deduplicated fingerprints of every identifier-like run in `text`.
///
/// Ambient reference uses are bare identifier tokens. This deliberately coarser
/// in-place scan also sees runs in comments and strings, so it over-approximates
/// the lexer category without allocating a whole-file token vector. The identity
/// proof still decides every candidate.
fn identifier_hashes_in(text: &str) -> Box<[u64]> {
    let mut hashes = BTreeSet::new();
    let mut start = None;
    for (offset, character) in text.char_indices() {
        if start.is_some() && (is_identifier_char(character) || character == '\\') {
            continue;
        }
        if let Some(start) = start.take() {
            hashes.insert(identifier_fingerprint(&text[start..offset]));
        }
        if character.is_alphabetic() || matches!(character, '_' | '$' | '\\') {
            start = Some(offset);
        }
    }
    if let Some(start) = start {
        hashes.insert(identifier_fingerprint(&text[start..]));
    }
    hashes.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    use crate::analysis::host::AnalysisHost;
    use crate::analysis::query::QueryKind;
    use crate::analysis::snapshot::{
        ConfigInputs, InputCompleteness, InputObservation, LoadGeneration, SnapshotIdentity,
        SnapshotInputs,
    };
    use crate::base_db::{DirListing, MemLoaderIo};
    use crate::cancel::CancelToken;
    use crate::features::references::references;
    use crate::project::SdkVersions;
    use crate::project::model::{ModuleModel, ProjectModel};
    use crate::resolution::sdk::SdkModel;
    use crate::text::{Document, LanguageKind, path_to_uri};
    use arkts_lsp_test_support::coords::{location_in, position_of};

    fn documentation_extraction(
        text: &str,
        names: Vec<&str>,
        type_names: Vec<&str>,
        complete: bool,
    ) -> DocumentationExtraction {
        DocumentationExtraction {
            names: names
                .into_iter()
                .map(Box::<str>::from)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            type_names: type_names
                .into_iter()
                .map(Box::<str>::from)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            identifier_hashes: identifier_hashes_in(text),
            type_identifiers: 0,
            complete,
        }
    }

    /// A snapshot with an **empty** file table: enough to ask the cell whether
    /// a name has a spelling anywhere, without a project.
    fn empty_snapshot() -> AnalysisSnapshot {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/fixture-a/empty"),
            workspace_uri: "file:///fixture-a/empty".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "n802-empty".to_string(),
        });
        AnalysisSnapshot::new(
            project,
            Arc::new(SdkModel::empty()),
            SnapshotInputs::default(),
            SnapshotIdentity {
                revision: 0,
                session: 0,
            },
            InputObservation::new(InputCompleteness::default(), LoadGeneration::NotAttempted),
            HashMap::new(),
            HashMap::new(),
        )
    }

    #[test]
    fn the_documentation_view_key_includes_config_and_sdk_generations() {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/fixture-a/config"),
            workspace_uri: "file:///fixture-a/config".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "n802-config".to_string(),
        });
        let sdk = Arc::new(SdkModel::empty());
        let inputs = SnapshotInputs::default();
        let mut replaced = inputs.clone();
        replaced.config = Arc::new(ConfigInputs::default());
        let replaced_sdk_inputs = inputs.clone();
        let identity = SnapshotIdentity {
            revision: 0,
            session: 0,
        };
        let first = AnalysisSnapshot::new(
            project.clone(),
            sdk.clone(),
            inputs,
            identity,
            InputObservation::new(InputCompleteness::default(), LoadGeneration::NotAttempted),
            HashMap::new(),
            HashMap::new(),
        );
        let second = AnalysisSnapshot::new(
            project.clone(),
            sdk.clone(),
            replaced,
            identity,
            InputObservation::new(InputCompleteness::default(), LoadGeneration::NotAttempted),
            HashMap::new(),
            HashMap::new(),
        );
        let third = AnalysisSnapshot::new(
            project,
            Arc::new(SdkModel::empty()),
            replaced_sdk_inputs,
            identity,
            InputObservation::new(InputCompleteness::default(), LoadGeneration::NotAttempted),
            HashMap::new(),
            HashMap::new(),
        );
        let first = ViewKey::of(&first);
        let second = ViewKey::of(&second);
        let third = ViewKey::of(&third);
        assert!(!first.config.ptr_eq(&second.config));
        assert!(!first.sdk.ptr_eq(&third.sdk));
    }

    /// A whole generation may answer the **reliable negative** (`Some(empty)`);
    /// a disabled cell must answer the fallback (`None`), never the empty set.
    #[test]
    fn a_whole_generation_answers_the_reliable_negative_and_a_disabled_cell_does_not() {
        let snapshot = empty_snapshot();
        let cell = MemberCandidateCell::new();
        assert_eq!(
            cell.lookup(&snapshot, "neverSpelled"),
            Some(Vec::new()),
            "an empty table provably contains no spelling, answered by a whole generation"
        );
        let stats = cell.stats();
        assert_eq!(stats.lookups, 1);
        assert_eq!(stats.first_preparations, 1);
        assert_eq!(stats.cache_misses, 0);
        assert_eq!(stats.conservative_fallbacks, 0);

        let disabled = MemberCandidateCell::with_limits(MemberCandidateLimits::new(0));
        assert_eq!(
            disabled.lookup(&snapshot, "neverSpelled"),
            None,
            "a disabled cell cannot prove the negative: the caller must walk the table"
        );
        let stats = disabled.stats();
        assert_eq!(stats.disabled_lookups, 1);
        assert_eq!(stats.cache_misses, 1);
        assert_eq!(
            stats.conservative_fallbacks, 1,
            "the disabled lookup is a conservative fallback, counted separately from a hit"
        );
    }

    /// A cell whose lock a panicking holder poisoned answers the fallback and
    /// counts it; it never turns the unprovable state into an empty answer.
    #[test]
    fn a_poisoned_cell_falls_back_and_counts_instead_of_answering() {
        let snapshot = empty_snapshot();
        let cell = Arc::new(MemberCandidateCell::new());
        let poisoned = Arc::clone(&cell);
        let outcome = std::thread::spawn(move || {
            let _guard = poisoned.held.write().expect("the lock is free");
            panic!("poison the candidate cell on purpose");
        })
        .join();
        assert!(
            outcome.is_err(),
            "the holder panicked while holding the lock"
        );
        assert_eq!(
            cell.lookup(&snapshot, "neverSpelled"),
            None,
            "a poisoned cell is not trusted: the exact walk answers"
        );
        assert_eq!(
            cell.documentation_link_candidates(&snapshot, "Stack"),
            None,
            "a poisoned documentation index is never treated as empty"
        );
        let stats = cell.stats();
        assert_eq!(stats.cache_misses, 2);
        assert_eq!(stats.conservative_fallbacks, 2);
        assert_eq!(stats.documentation_cache_misses, 1);
        assert_eq!(stats.lookups, 0, "no generation lookup was served");
    }

    /// Disabling the budget releases the resident generation: the reading goes
    /// to zero and the next lookup is a fallback, not a stale hit.
    #[test]
    fn disabling_the_budget_releases_the_generation() {
        let snapshot = empty_snapshot();
        let cell = MemberCandidateCell::new();
        assert_eq!(cell.lookup(&snapshot, "neverSpelled"), Some(Vec::new()));
        assert_eq!(cell.stats().first_preparations, 1);
        cell.set_max_bytes(0);
        assert_eq!(cell.stats().resident_bytes, 0);
        assert_eq!(cell.stats().resident_files, 0);
        assert_eq!(cell.stats().resident_names, 0);
        assert_eq!(cell.lookup(&snapshot, "neverSpelled"), None);
    }

    /// The extraction is a **superset** of every spelling the member proof can
    /// accept: identifiers, private-ident text is *not* a proof spelling but
    /// its bare text would be indexed only if it were an `Ident`, string keys
    /// plain and escaped, and nothing is lost for a name with unicode.
    #[test]
    fn extraction_covers_every_proof_spelling() {
        let text = "\
class Box {
  run() {}
  static pick = 1;
  'quoted'() {}
}
const { pick } = box;
box.run();
box['run'];
box[\"pick\"];
box['\\u0072un'];
box[`run`];
box.#run;
const نام = 1;
";
        let (names, _) = spelling_names(text);
        let has = |name: &str| names.iter().any(|spelled| &**spelled == name);
        for expected in ["run", "pick", "quoted", "Box", "box", "نام"] {
            assert!(
                has(expected),
                "missing {expected:?} from the extracted spellings: {names:?}"
            );
        }
        // The proof reads no other token kind: `#run` is a `PrivateIdent`, and
        // a no-substitution template is no string key, so neither is indexed.
        assert!(!has("#run"), "a private identifier is not a proof spelling");
        assert!(
            names.windows(2).all(|pair| pair[0] < pair[1]),
            "the spellings are sorted and deduplicated"
        );
    }

    #[test]
    fn documentation_targets_are_indexed_by_each_symbol_segment() {
        let text = "\
/**
 * {@link Stack} and {@linkcode ArkUI.Navigation}.
 * {@linkplain @ohos.widget:Stack#title}
 * {@link https://example.com/Stack}.
 */
declare const documentation: number;
";
        let names = documentation_names_in(text).names;
        let has = |name: &str| names.iter().any(|spelled| &**spelled == name);
        for expected in ["Stack", "ArkUI", "Navigation", "ArkUI.Navigation", "title"] {
            assert!(
                has(expected),
                "missing {expected:?} from documentation targets: {names:?}"
            );
        }
        assert!(
            !has("example.com"),
            "URL targets do not name SDK documentation declarations"
        );
        assert!(
            names.windows(2).all(|pair| pair[0] < pair[1]),
            "documentation targets are sorted and deduplicated"
        );
    }

    #[test]
    fn identifier_fingerprints_are_complete_sorted_and_may_over_approximate() {
        let text = "ProbeName(ProbeName, Other); 123AfterNumber // Hidden";
        let hashes = identifier_hashes_in(text);
        assert!(
            hashes
                .binary_search(&identifier_fingerprint("ProbeName"))
                .is_ok()
        );
        assert!(
            hashes
                .binary_search(&identifier_fingerprint("Other"))
                .is_ok()
        );
        assert!(
            hashes
                .binary_search(&identifier_fingerprint("AfterNumber"))
                .is_ok(),
            "a number ending immediately before a letter does not hide the lexical identifier"
        );
        assert!(
            hashes
                .binary_search(&identifier_fingerprint("Hidden"))
                .is_ok(),
            "the in-place scan deliberately over-approximates comments so it cannot miss a token"
        );
        assert!(
            hashes.windows(2).all(|pair| pair[0] < pair[1]),
            "fingerprints are sorted and deduplicated"
        );
    }

    #[test]
    fn an_incomplete_documentation_index_never_answers_the_reliable_negative() {
        let mut index = MemberCandidateIndex::empty(ViewKey {
            revision: 0,
            project: Weak::new(),
            sdk: Weak::new(),
            config: Weak::new(),
            source_roots: [0; 32],
            inputs: [0; 32],
            inputs_revision: 0,
            overlays: [0; 32],
            structural: 0,
        });
        let counters = CounterStore::default();
        index.documentation.surface_complete = false;
        assert_eq!(
            index.documentation.candidates("Stack", &counters),
            None,
            "an incomplete index must fall back instead of claiming no links"
        );
        assert_eq!(counters.snapshot().documentation_selected_candidates, 0);
    }

    #[test]
    fn an_incomplete_type_parse_keeps_only_the_unproven_files_in_the_candidate_set() {
        let counters = CounterStore::default();
        let mut index = DocumentationIndex {
            surface_complete: true,
            ..DocumentationIndex::default()
        };
        let direct = PathBuf::from("/project/direct.ets");
        let incomplete = PathBuf::from("/project/incomplete.ets");
        let unrelated = PathBuf::from("/project/unrelated.ets");

        index.replace_file(
            direct.clone(),
            DocumentationGeneration::Snapshot(1),
            documentation_extraction("class Stack {}", vec!["Stack"], Vec::new(), true),
            &counters,
        );
        let incomplete_text = "class TypeOnly {}";
        index.replace_file(
            incomplete.clone(),
            DocumentationGeneration::Snapshot(1),
            documentation_extraction(incomplete_text, Vec::new(), Vec::new(), false),
            &counters,
        );
        index.replace_file(
            unrelated.clone(),
            DocumentationGeneration::Snapshot(1),
            documentation_extraction("class Other {}", vec!["Other"], Vec::new(), true),
            &counters,
        );

        assert_eq!(
            index.candidates("Stack", &counters),
            Some(vec![direct, incomplete.clone()]),
            "only the incomplete file is added beyond the exact direct posting"
        );
        assert_eq!(
            index.spelling_candidates("TypeOnly", &counters),
            Some(vec![incomplete]),
            "an incomplete JSDoc type parse does not invalidate identifier-token candidates"
        );
        assert_eq!(counters.snapshot().jsdoc_type_selected_candidates, 1);
        assert!(
            index
                .candidates("Other", &counters)
                .expect("the text surface is complete")
                .contains(&unrelated)
        );
    }

    #[test]
    fn a_type_alias_file_is_merged_with_the_declaration_direct_posting() {
        let counters = CounterStore::default();
        let mut index = DocumentationIndex {
            surface_complete: true,
            ..DocumentationIndex::default()
        };
        let direct = PathBuf::from("/project/direct.ets");
        let alias = PathBuf::from("/project/use.ets");
        index.replace_file(
            direct.clone(),
            DocumentationGeneration::Snapshot(1),
            documentation_extraction("interface Original {}", vec!["Original"], Vec::new(), true),
            &counters,
        );
        index.replace_file(
            alias.clone(),
            DocumentationGeneration::Snapshot(1),
            documentation_extraction("type Alias = Original", vec!["Alias"], vec!["Alias"], true),
            &counters,
        );
        assert!(
            !index.type_postings.is_empty(),
            "the JSDoc alias is retained as a type posting"
        );
        assert!(
            index.postings.contains_key("Original"),
            "the direct JSDoc link posts the declaration spelling"
        );

        assert_eq!(
            index.candidates("Original", &counters),
            Some(vec![direct, alias.clone()]),
            "the declaration candidate set includes its direct posting and alias-bearing documents"
        );
        assert_eq!(
            counters.snapshot().documentation_selected_candidates,
            1,
            "only the direct posting is charged to the spelling lookup"
        );
        assert_eq!(
            counters.snapshot().jsdoc_type_selected_candidates,
            1,
            "the bounded type-file set contains one candidate, not the whole file table"
        );
    }

    #[test]
    fn colon_brace_candidates_use_effective_tokens_and_keep_false_positives() {
        for text in [
            "label: { value }",
            "key: /* comment */ { value }",
            "type T = { key: { value: number } }",
            "key:\n{",
            "key: // comment\n{ value }",
        ] {
            assert!(spelling_names(text).1, "{text:?}");
        }
        for text in [
            "const s = ': {';",
            "// : {\nvalue;",
            "const o = { value };",
            "key: call({ value })",
        ] {
            assert!(!spelling_names(text).1, "{text:?}");
        }
    }

    #[test]
    fn colon_brace_posting_is_removed_on_replacement_and_cleanup() {
        let mut index = MemberCandidateIndex::empty(ViewKey {
            revision: 0,
            project: Weak::new(),
            sdk: Weak::new(),
            config: Weak::new(),
            source_roots: [0; 32],
            inputs: [0; 32],
            inputs_revision: 0,
            overlays: [0; 32],
            structural: 0,
        });
        let counters = CounterStore::default();
        let path = PathBuf::from("/p/a.ets");
        let text = "key: { value }";
        index.replace_file(path.clone(), Arc::from(text), spelling_names(text), None);
        assert_eq!(index.colon_brace_contains(&path, &counters), Some(true));
        let text = "const value = 1;";
        index.replace_file(path.clone(), Arc::from(text), spelling_names(text), None);
        assert_eq!(index.colon_brace_contains(&path, &counters), Some(false));
        index.remove_file(&path);
        assert_eq!(index.accounted, 0);
        assert!(index.colon_braces.is_empty());
    }

    #[test]
    fn documentation_postings_and_accounting_unwind_on_replacement_and_cleanup() {
        let counters = CounterStore::default();
        let mut index = DocumentationIndex {
            surface_complete: true,
            ..DocumentationIndex::default()
        };
        let path = PathBuf::from("/sdk/api/docs.d.ts");
        index.replace_file(
            path.clone(),
            DocumentationGeneration::Input(1),
            documentation_extraction(
                "interface Stack { navigation: Navigation }",
                vec!["Stack", "Navigation"],
                vec!["Stack"],
                true,
            ),
            &counters,
        );
        assert!(index.accounted > 0);
        assert_eq!(
            index.candidates("Stack", &counters).unwrap(),
            vec![path.clone()]
        );
        assert_eq!(
            index.spelling_candidates("Stack", &counters).unwrap(),
            vec![path.clone()]
        );
        index.replace_file(
            path.clone(),
            DocumentationGeneration::Input(2),
            documentation_extraction(
                "interface Navigation {}",
                vec!["Navigation"],
                Vec::new(),
                true,
            ),
            &counters,
        );
        assert!(
            index.candidates("Stack", &counters).unwrap().is_empty(),
            "replacing one file removes every stale posting it owned"
        );
        assert_eq!(
            index.candidates("Navigation", &counters).unwrap(),
            vec![path.clone()]
        );
        assert!(
            index
                .spelling_candidates("Stack", &counters)
                .unwrap()
                .is_empty(),
            "replacement removes stale identifier fingerprints"
        );
        index.remove_file(&path, &counters);
        assert_eq!(index.accounted, 0);
        assert!(index.files.is_empty());
        assert!(index.postings.is_empty());
    }

    #[test]
    fn escaped_string_keys_are_indexed_by_their_decoded_spelling() {
        assert_eq!(
            &*string_spelling("\\u0072un").expect("decodable"),
            "run",
            "a unicode escape decodes to the identifier it spells"
        );
        assert_eq!(&*string_spelling("\\x72un").expect("decodable"), "run");
        assert_eq!(
            &*string_spelling("run").expect("plain"),
            "run",
            "a plain key is its own spelling"
        );
        assert!(
            string_spelling("two words").is_none(),
            "whitespace cannot be part of an identifier spelling"
        );
    }

    /// The accounted bytes are an over-approximation of the resident data and
    /// are unwound exactly when a file is replaced or dropped.
    #[test]
    fn accounting_unwinds_when_a_file_is_replaced_or_removed() {
        let mut index = MemberCandidateIndex::empty(ViewKey {
            revision: 0,
            project: Weak::new(),
            sdk: Weak::new(),
            config: Weak::new(),
            source_roots: [0; 32],
            inputs: [0; 32],
            inputs_revision: 0,
            overlays: [0; 32],
            structural: 0,
        });
        let path = PathBuf::from("/p/a.ets");
        index.replace_file(
            path.clone(),
            Arc::from("class Box { run() {} }"),
            spelling_names("class Box { run() {} }"),
            None,
        );
        let first = index.accounted;
        assert!(first > 0);
        assert_eq!(index.files.len(), 1);
        // Replacing the same path must not accumulate the old edges.
        index.replace_file(
            path.clone(),
            Arc::from("class Box { walk() {} }"),
            spelling_names("class Box { walk() {} }"),
            None,
        );
        assert!(
            !index.postings.contains_key("run"),
            "the old spelling's posting is unwound"
        );
        index.remove_file(&path);
        assert_eq!(index.accounted, 0, "every accounted byte is released");
        assert!(index.files.is_empty());
        assert!(index.postings.is_empty());
    }

    // ------------------------------------------------ incomplete table

    const TABLE_ROOT: &str = "/fixture-a/incomplete";
    const TABLE_ETS: &str = "/fixture-a/incomplete/entry/src/main/ets";
    const TABLE_CONSTANTS: &str = "/fixture-a/incomplete/entry/src/main/ets/constants.ets";
    const TABLE_USE_A: &str = "/fixture-a/incomplete/entry/src/main/ets/use_a.ets";
    const TABLE_USE_B: &str = "/fixture-a/incomplete/entry/src/main/ets/use_b.ets";
    const TABLE_CONSTANTS_TEXT: &str = "\
export class NameConstants {
  static readonly sampleKey: string = 'social';
}
";
    const TABLE_USE_A_TEXT: &str = "\
import { NameConstants } from './constants';
export function first(): string {
  return NameConstants.sampleKey;
}
";
    const TABLE_USE_B_TEXT: &str = "\
import { NameConstants } from './constants';
export function second(): string {
  return NameConstants.sampleKey;
}
";

    fn table_noise_path(index: usize) -> PathBuf {
        PathBuf::from(format!("{TABLE_ETS}/noise/noise_{index}.ets"))
    }

    fn table_noise_text(index: usize) -> String {
        format!(
            "export class Noise{index} {{\n  static unrelated{index}(): number {{ return {index}; }}\n}}\n"
        )
    }

    /// A preloaded table with the declaration, its two uses and two unrelated
    /// files; the host is returned so a test can capture a later revision.
    fn incomplete_table() -> (AnalysisHost, AnalysisSnapshot) {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(TABLE_CONSTANTS, TABLE_CONSTANTS_TEXT)
            .add_file(TABLE_USE_A, TABLE_USE_A_TEXT)
            .add_file(TABLE_USE_B, TABLE_USE_B_TEXT);
        for index in 0..2 {
            io.add_file(table_noise_path(index), table_noise_text(index));
        }
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from(TABLE_ROOT),
            workspace_uri: path_to_uri(Path::new(TABLE_ROOT)),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: PathBuf::from(TABLE_ROOT).join("entry"),
                source_root: PathBuf::from(TABLE_ETS),
                language: LanguageKind::ArkTs,
                dependencies: Default::default(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "n802-incomplete".to_string(),
        });
        let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io);
        let load = host
            .try_preload_project()
            .expect("the hermetic project generation publishes");
        assert!(
            !load.report.truncated && load.report.failures.is_empty(),
            "the hermetic table must preload whole: {:?}",
            load.report.failures
        );
        assert!(host.project_inputs_complete());
        let snapshot = host.snapshot();
        assert_eq!(
            snapshot.known_paths().len(),
            5,
            "the declaration, its two uses and two noise files"
        );
        (host, snapshot)
    }

    #[test]
    fn foreground_does_not_build_a_second_generation_during_background_preparation() {
        let (_host, snapshot) = incomplete_table();
        let cell = snapshot.member_candidate_cell();
        let (entered, entry) = std::sync::mpsc::sync_channel(0);
        let (release, gate) = std::sync::mpsc::sync_channel(0);
        std::thread::scope(|scope| {
            let worker_cell = &cell;
            let worker_snapshot = &snapshot;
            let worker = scope.spawn(move || {
                let cell = worker_cell;
                let snapshot = worker_snapshot;
                let checks = std::cell::Cell::new(0);
                cell.prepare_generation(snapshot, || {
                    let check = checks.get();
                    checks.set(check + 1);
                    if check == 1 {
                        entered.send(()).unwrap();
                        gate.recv_timeout(std::time::Duration::from_secs(30))
                            .unwrap();
                    }
                    true
                });
            });
            entry
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap();
            assert!(cell.lookup(&snapshot, "sampleKey").is_none());
            assert_eq!(cell.stats().first_preparations, 1);
            assert_eq!(cell.stats().resident_bytes, 0);
            release.send(()).unwrap();
            worker.join().unwrap();
        });
        assert_eq!(cell.lookup(&snapshot, "sampleKey").unwrap().len(), 3);
        assert_eq!(cell.stats().first_preparations, 1);
        assert!(!cell.building.load(Ordering::Acquire));
    }

    #[test]
    fn first_background_generation_stops_at_the_memory_budget() {
        let (_host, snapshot) = incomplete_table();
        let snapshot = snapshot.with_member_candidate_limits(MemberCandidateLimits::new(1));
        let cell = snapshot.member_candidate_cell();
        cell.prepare_generation(&snapshot, || true);
        let stats = cell.stats();
        assert_eq!(stats.maintenance_files_relexed, 0);
        assert_eq!(stats.budget_fallbacks, 1);
        assert_eq!(stats.resident_bytes, 0);
        assert!(cell.lookup(&snapshot, "sampleKey").is_none());
        assert!(
            cell.documentation_link_candidates(&snapshot, "Stack")
                .is_none()
        );
        assert_eq!(cell.stats().first_preparations, stats.first_preparations);
    }

    #[test]
    fn a_retired_cell_cannot_be_revived_by_a_retained_snapshot() {
        let (_host, snapshot) = incomplete_table();
        let cell = snapshot.member_candidate_cell();
        assert!(cell.prepare_generation(&snapshot, || true));
        assert!(cell.stats().resident_bytes > 0);
        let spellings = cell.spelling_files(&snapshot, "sampleKey").unwrap();
        assert!(cell.stats().spelling_cache_bytes > 0);

        snapshot.retire_cache_admission();
        assert_eq!(cell.stats().budget_bytes, 0);
        cell.set_max_bytes(usize::MAX);
        assert_eq!(cell.stats().budget_bytes, 0);
        assert!(cell.generation_disabled());
        assert!(cell.lookup(&snapshot, "sampleKey").is_none());
        assert_eq!(cell.spelling_files(&snapshot, "sampleKey"), Some(spellings));
        assert_eq!(cell.stats().resident_bytes, 0);
        assert_eq!(cell.stats().spelling_cache_bytes, 0);
        assert!(cell.stats().disabled_lookups > 0);
    }

    #[test]
    fn a_budget_abort_cannot_turn_stale_row_removal_into_a_complete_generation() {
        let (_host, snapshot) = incomplete_table();
        let mut index = MemberCandidateIndex::empty(ViewKey::of(&snapshot));
        let counters = CounterStore::default();
        assert!(index.refresh(
            &snapshot,
            &counters,
            DEFAULT_MEMBER_CANDIDATE_MAX_BYTES,
            None,
            || true
        ));
        let first = snapshot.member_candidate_table_paths().next().unwrap();
        index.replace_file(first, Arc::from("old"), spelling_names("old"), None);
        index.replace_file(
            PathBuf::from("/no-longer-present.ets"),
            Arc::from("stale"),
            spelling_names("stale"),
            None,
        );
        assert!(index.refresh(&snapshot, &counters, 1, None, || true));
        assert!(!index.usable);
        assert_eq!(index.accounted_usage(), 0);
        assert_eq!(index.files.capacity(), 0);
        assert_eq!(index.postings.capacity(), 0);
        assert_eq!(counters.snapshot().budget_fallbacks, 1);
    }

    #[test]
    fn documentation_extraction_does_not_reserve_a_whole_file_lexer() {
        let (_host, snapshot) = incomplete_table();
        let mut index = MemberCandidateIndex::empty(ViewKey::of(&snapshot));
        index.documentation.surface_complete = false;
        let counters = CounterStore::default();

        assert!(index.refresh(&snapshot, &counters, 4 * 1024 * 1024, Some(&[]), || true));

        let stats = counters.snapshot();
        assert!(
            stats.documentation_surface_files > 0,
            "the documentation surface was extracted without a whole-file lexer"
        );
        assert_eq!(
            stats.budget_fallbacks, 0,
            "comment parsing and in-place identifier scanning fit the transient allowance"
        );
        assert!(stats.preparation_peak_bytes >= stats.in_flight_bytes);
    }

    #[test]
    fn obsolete_background_generation_never_becomes_resident() {
        let (_host, snapshot) = incomplete_table();
        let cell = snapshot.member_candidate_cell();
        cell.prepare_generation(&snapshot, || cell.stats().maintenance_files_relexed == 0);
        assert_eq!(cell.stats().maintenance_files_relexed, 5);
        assert_eq!(cell.stats().resident_files, 0);
        assert!(cell.held.read().unwrap().is_none());

        cell.prepare_generation(&snapshot, || true);
        assert_eq!(cell.stats().resident_files, 5);
        let before = cell.stats();
        assert_eq!(cell.lookup(&snapshot, "sampleKey").unwrap().len(), 3);
        assert_eq!(cell.stats().first_preparations, before.first_preparations);
    }

    #[test]
    fn shorthand_syntax_candidates_follow_edits_language_and_old_snapshots() {
        let (mut host, before) = incomplete_table();
        let cell = before.member_candidate_cell();
        // A resident-only query answers the view the generation was built for;
        // `lookup` is the member query that builds/re-keys it on demand.
        let _ = cell.lookup(&before, "pick");
        assert_eq!(
            cell.colon_brace_spelled_resident(&before, "pick"),
            Some(Vec::new())
        );
        let damaged =
            "import { pick } from './constants'; const o = { m() { return { a: : { pick } }; } };";
        host.open(Document::from_path(
            path_to_uri(Path::new(TABLE_USE_A)),
            Path::new(TABLE_USE_A),
            2,
            damaged,
        ));
        let edited = host.snapshot();
        let _ = cell.lookup(&edited, "pick");
        assert_eq!(
            cell.colon_brace_spelled_resident(&edited, "pick"),
            Some(vec![PathBuf::from(TABLE_USE_A)])
        );
        // A resident-only query answers the view the generation was built for.
        // `lookup` is the member query that re-keys it on demand, so switching
        // back to the old snapshot recomputes its own (negative) proof.
        let _ = cell.lookup(&before, "pick");
        assert_eq!(
            cell.colon_brace_spelled_resident(&before, "pick"),
            Some(Vec::new()),
            "an old snapshot retains its own negative proof"
        );
        let text = edited.text_for_path(Path::new(TABLE_USE_A)).unwrap();
        let relexed = cell.stats().maintenance_files_relexed;
        assert!(host.declare_language(Path::new(TABLE_USE_A), Some(LanguageKind::TypeScript)));
        let changed = host.snapshot();
        assert!(Arc::ptr_eq(
            &text,
            &changed.text_for_path(Path::new(TABLE_USE_A)).unwrap()
        ));
        let _ = cell.lookup(&changed, "pick");
        assert!(
            cell.colon_brace_spelled_resident(&changed, "pick")
                .is_some()
        );
        assert_eq!(
            cell.stats().maintenance_files_relexed - relexed,
            1,
            "the changed ParseConfig invalidates syntax proof even with identical text"
        );
        assert_eq!(
            cell.held.read().unwrap().as_ref().unwrap().files[Path::new(TABLE_USE_A)].parse_config,
            changed.parse_config_for_path(Path::new(TABLE_USE_A))
        );
    }

    fn table_constants_uri() -> String {
        path_to_uri(Path::new(TABLE_CONSTANTS))
    }

    fn table_declaration() -> lsp_types::Position {
        position_of(TABLE_CONSTANTS_TEXT, "sampleKey", 0)
    }

    fn table_expected() -> Vec<lsp_types::Location> {
        vec![
            location_in(&table_constants_uri(), TABLE_CONSTANTS_TEXT, "sampleKey", 0),
            location_in(
                &path_to_uri(Path::new(TABLE_USE_A)),
                TABLE_USE_A_TEXT,
                "sampleKey",
                0,
            ),
            location_in(
                &path_to_uri(Path::new(TABLE_USE_B)),
                TABLE_USE_B_TEXT,
                "sampleKey",
                0,
            ),
        ]
    }

    fn ambient_reference_snapshot() -> (AnalysisSnapshot, String) {
        let root = PathBuf::from("/member-reference-cache/project");
        let sdk_root = PathBuf::from("/member-reference-cache/sdk");
        let mut project = ProjectModel::detached(&root);
        project.modules.push(ModuleModel {
            name: "entry".into(),
            root: root.clone(),
            source_root: root.clone(),
            language: LanguageKind::ArkTs,
            dependencies: Default::default(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        });
        let io = Arc::new(MemLoaderIo::new());
        io.add_dir(sdk_root.join("openharmony/ets/api/global"));
        io.add_file(
            sdk_root.join("sdk-pkg.json"),
            r#"{"data":{"apiVersion":"12","platformVersion":"5.0.0"}}"#,
        );
        let declaration = sdk_root.join("openharmony/ets/component/names.d.ts");
        io.add_file(&declaration, "declare const Published: number;");
        for index in 0..4 {
            io.add_file(
                root.join(format!("use{index}.ets")),
                "const value = Published;",
            );
        }
        let sdk = Arc::new(SdkModel::load(io.as_ref(), sdk_root));
        let mut host = AnalysisHost::with_loader_io(Arc::new(project), sdk, io);
        assert!(
            host.try_preload_project()
                .expect("the superseding project generation publishes")
                .report
                .failures
                .is_empty()
        );
        assert!(host.project_inputs_complete());
        (host.snapshot(), path_to_uri(&declaration))
    }

    #[test]
    fn cancelled_ambient_references_do_not_cache_partial_rows() {
        let (oracle, declaration) = ambient_reference_snapshot();
        let oracle = oracle.with_member_candidate_limits(MemberCandidateLimits::new(0));
        let position = position_of("declare const Published: number;", "Published", 0);
        let expected = references(&oracle, &declaration, position, true);
        assert_eq!(expected.len(), 5);

        let (baseline, _) = ambient_reference_snapshot();
        let counting = CancelToken::after(usize::MAX);
        let complete = baseline.with_cancellation(counting.clone());
        assert_eq!(
            references(&complete, &declaration, position, true),
            expected
        );

        let (snapshot, partial) = (1..=counting.reads())
            .find_map(|checkpoint| {
                let (snapshot, _) = ambient_reference_snapshot();
                let cancelled = snapshot
                    .clone()
                    .with_cancellation(CancelToken::after(checkpoint));
                let partial = references(&cancelled, &declaration, position, true);
                (cancelled.cancelled() && (2..expected.len()).contains(&partial.len()))
                    .then_some((snapshot, partial))
            })
            .expect("a file checkpoint interrupts the scan after at least one use");
        assert!(partial.iter().all(|location| expected.contains(location)));
        let after_cancel = snapshot.member_candidate_stats();
        assert_eq!(after_cancel.member_reference_cache_misses, 1);
        assert_eq!(after_cancel.member_reference_cache_inserts, 0);
        assert_eq!(after_cancel.member_reference_cache_hits, 0);
        assert_eq!(
            references(&snapshot, &declaration, position, true),
            expected
        );
        let after_retry = snapshot.member_candidate_stats();
        assert_eq!(after_retry.member_reference_cache_misses, 2);
        assert_eq!(after_retry.member_reference_cache_inserts, 1);
        assert_eq!(after_retry.member_reference_cache_hits, 0);
    }

    #[test]
    fn project_references_reuse_the_exact_cache_and_a_small_budget_only_slows_them() {
        let (_host, snapshot) = incomplete_table();
        let expected = table_expected();
        let (_no_cache_host, no_cache) = incomplete_table();
        let no_cache = no_cache.with_member_candidate_limits(MemberCandidateLimits::new(0));
        assert_eq!(
            references(&no_cache, &table_constants_uri(), table_declaration(), true),
            expected
        );
        let no_cache_first = no_cache.member_candidate_stats();
        assert_eq!(
            references(&no_cache, &table_constants_uri(), table_declaration(), true),
            expected
        );
        let no_cache_second = no_cache.member_candidate_stats();
        assert_eq!(no_cache_second.member_reference_cache_hits, 0);
        assert_eq!(no_cache_second.member_reference_cache_misses, 0);
        println!(
            "project-reference no-cache: misses={} hits={} query_lex_files={}->{} \
             query_text_bytes={}->{} candidate_entries={}->{}",
            no_cache_second.member_reference_cache_misses,
            no_cache_second.member_reference_cache_hits,
            no_cache_first.query_lex_files,
            no_cache_second.query_lex_files,
            no_cache_first.query_text_bytes,
            no_cache_second.query_text_bytes,
            no_cache_first.candidate_entries_visited,
            no_cache_second.candidate_entries_visited,
        );
        assert!(
            no_cache_second.query_text_bytes > no_cache_first.query_text_bytes,
            "the no-cache control rereads candidate text"
        );

        assert_eq!(
            references(&snapshot, &table_constants_uri(), table_declaration(), true),
            expected
        );
        let first = snapshot.member_candidate_stats();
        assert_eq!(first.member_reference_cache_misses, 1);
        assert_eq!(first.member_reference_cache_inserts, 1);
        assert_eq!(first.member_reference_cache_entries, 1);
        assert!(first.member_reference_cache_bytes > 0);

        assert_eq!(
            references(&snapshot, &table_constants_uri(), table_declaration(), true),
            expected,
            "the repeated project reference request returns the same multiset"
        );
        let second = snapshot.member_candidate_stats();
        assert_eq!(second.member_reference_cache_misses, 1);
        assert_eq!(second.member_reference_cache_hits, 1);
        assert_eq!(
            second.query_lex_files, first.query_lex_files,
            "a cache hit must not scan the occurrence table again"
        );
        assert_eq!(second.query_text_bytes, first.query_text_bytes);
        assert_eq!(
            second.candidate_entries_visited,
            first.candidate_entries_visited
        );
        println!(
            "project-reference repeat: misses={} hits={} inserts={} entries={} resident_bytes={} \
             query_lex_files={} query_text_bytes={} candidate_entries={}",
            second.member_reference_cache_misses,
            second.member_reference_cache_hits,
            second.member_reference_cache_inserts,
            second.member_reference_cache_entries,
            second.member_reference_cache_bytes,
            second.query_lex_files,
            second.query_text_bytes,
            second.candidate_entries_visited,
        );

        let (_small_host, small) = incomplete_table();
        let small = small.with_member_candidate_limits(MemberCandidateLimits::new(1));
        assert_eq!(
            references(&small, &table_constants_uri(), table_declaration(), true),
            expected,
            "a small cache budget can recompute but must not change the answer"
        );
        let small_stats = small.member_candidate_stats();
        assert_eq!(small_stats.member_reference_cache_entries, 0);
        assert_eq!(small_stats.member_reference_cache_bytes, 0);
        assert!(small_stats.member_reference_cache_rejected_admissions > 0);
        println!(
            "project-reference low-budget: entries={} resident_bytes={} rejected_admissions={} \
             hits={} misses={}",
            small_stats.member_reference_cache_entries,
            small_stats.member_reference_cache_bytes,
            small_stats.member_reference_cache_rejected_admissions,
            small_stats.member_reference_cache_hits,
            small_stats.member_reference_cache_misses,
        );

        let cell = snapshot.member_candidate_cell();
        cell.set_max_bytes(1);
        let shrunk = snapshot.member_candidate_stats();
        assert_eq!(shrunk.member_reference_cache_entries, 0);
        assert_eq!(shrunk.member_reference_cache_bytes, 0);
        assert!(shrunk.member_reference_cache_evictions > 0);
        println!(
            "project-reference budget-shrink: entries={} resident_bytes={} evictions={}",
            shrunk.member_reference_cache_entries,
            shrunk.member_reference_cache_bytes,
            shrunk.member_reference_cache_evictions,
        );
    }

    fn reference_cache_key(index: usize) -> [(PathBuf, TextRange); 1] {
        [(
            PathBuf::from(format!("/sdk/{index}.d.ts")),
            TextRange::empty(0.into()),
        )]
    }

    fn reference_cache_row(uri: String) -> Vec<CachedMemberReference> {
        vec![CachedMemberReference {
            uri,
            start_line: 0,
            start_character: 0,
            end_line: 0,
            end_character: 1,
            declaration: true,
        }]
    }

    #[test]
    fn exact_reference_cache_rejects_each_retired_owner() {
        let (snapshot, _) = ambient_reference_snapshot();
        let current = ReferenceViewKey::of(&snapshot);
        let project = Arc::new((*snapshot.project).clone());
        let sdk = Arc::new((*snapshot.sdk).clone());
        let config = Arc::new((**snapshot.config()).clone());
        let mut retired = current.clone();
        retired.project = Arc::downgrade(&project);
        assert!(retired.semantically_eq(&current));
        drop(project);
        assert!(retired.project.ptr_eq(&retired.project.clone()));
        assert!(!retired.semantically_eq(&current));

        let mut retired = current.clone();
        retired.sdk = Arc::downgrade(&sdk);
        assert!(retired.semantically_eq(&current));
        drop(sdk);
        assert!(retired.sdk.ptr_eq(&retired.sdk.clone()));
        assert!(!retired.semantically_eq(&current));

        let mut retired = current.clone();
        retired.config = Arc::downgrade(&config);
        assert!(retired.semantically_eq(&current));
        drop(config);
        assert!(retired.config.ptr_eq(&retired.config.clone()));
        assert!(!retired.semantically_eq(&current));
        assert!(!retired.semantically_eq(&retired));
    }

    #[test]
    fn exact_reference_cache_reuses_a_reallocated_equal_project_and_rejects_a_change() {
        let (_host, snapshot) = incomplete_table();
        let cell = snapshot.member_candidate_cell();
        let key = reference_cache_key(0);
        cell.cache_member_references(
            &snapshot,
            &key,
            reference_cache_row("file:///sdk/project.d.ts".into()),
        );

        let mut equal = snapshot.clone();
        equal.project = Arc::new((*snapshot.project).clone());
        assert!(
            cell.cached_member_references(&equal, &key).is_some(),
            "an equal project owner rebuilt at another address must hit"
        );

        let mut changed = (*snapshot.project).clone();
        changed.workspace_uri.push_str("/changed");
        let mut changed_snapshot = snapshot.clone();
        changed_snapshot.project = Arc::new(changed);
        let changed = changed_snapshot;
        assert!(cell.cached_member_references(&changed, &key).is_none());
        assert_eq!(cell.stats().member_reference_cache_view_rejections, 1);
    }

    #[test]
    fn exact_reference_cache_reuses_a_reallocated_equal_sdk_and_rejects_a_change() {
        let (snapshot, _) = ambient_reference_snapshot();
        let cell = snapshot.member_candidate_cell();
        let key = reference_cache_key(0);
        cell.cache_member_references(
            &snapshot,
            &key,
            reference_cache_row("file:///sdk/equal.d.ts".into()),
        );

        let mut equal = snapshot.clone();
        equal.sdk = Arc::new((*snapshot.sdk).clone());
        assert!(
            cell.cached_member_references(&equal, &key).is_some(),
            "an equal SDK owner rebuilt at another address must hit"
        );

        let mut changed = snapshot.clone();
        changed.sdk = Arc::new(SdkModel::empty());
        assert!(cell.cached_member_references(&changed, &key).is_none());
        assert_eq!(cell.stats().member_reference_cache_view_rejections, 1);
    }

    #[test]
    fn exact_reference_cache_reuses_a_reallocated_equal_config_and_rejects_a_change() {
        let (_host, snapshot) = incomplete_table();
        let cell = snapshot.member_candidate_cell();
        let key = reference_cache_key(0);
        cell.cache_member_references(
            &snapshot,
            &key,
            reference_cache_row("file:///sdk/config.d.ts".into()),
        );

        let equal = snapshot
            .clone()
            .with_config_for_test(Arc::new((**snapshot.config()).clone()));
        assert!(
            cell.cached_member_references(&equal, &key).is_some(),
            "an equal configuration owner rebuilt at another address must hit"
        );

        let mut changed = (**snapshot.config()).clone();
        changed.sdk_facts_digest.push_str("-changed");
        let changed = snapshot.clone().with_config_for_test(Arc::new(changed));
        assert!(cell.cached_member_references(&changed, &key).is_none());
        assert_eq!(cell.stats().member_reference_cache_view_rejections, 1);
    }

    #[test]
    fn member_reference_cache_evicts_the_least_recently_used_at_32_entries() {
        let (_host, snapshot) = incomplete_table();
        let cell = snapshot.member_candidate_cell();
        for index in 0..32 {
            cell.cache_member_references(
                &snapshot,
                &reference_cache_key(index),
                reference_cache_row(format!("file:///sdk/{index}.d.ts")),
            );
        }
        assert!(
            cell.cached_member_references(&snapshot, &reference_cache_key(0))
                .is_some()
        );
        cell.cache_member_references(
            &snapshot,
            &reference_cache_key(32),
            reference_cache_row("file:///sdk/32.d.ts".into()),
        );
        assert!(
            cell.cached_member_references(&snapshot, &reference_cache_key(1))
                .is_none()
        );
        assert!(
            cell.cached_member_references(&snapshot, &reference_cache_key(0))
                .is_some()
        );
        assert!(
            cell.cached_member_references(&snapshot, &reference_cache_key(32))
                .is_some()
        );
        let stats = cell.stats();
        assert_eq!(stats.member_reference_cache_inserts, 33);
        assert_eq!(stats.member_reference_cache_hits, 3);
        assert_eq!(stats.member_reference_cache_misses, 1);
    }

    #[test]
    fn member_reference_cache_evicts_under_byte_pressure() {
        let (_host, snapshot) = incomplete_table();
        let cell = snapshot.member_candidate_cell();
        cell.set_max_bytes(MEMBER_REFERENCE_CACHE_BYTES);
        for index in 0..2 {
            cell.cache_member_references(
                &snapshot,
                &reference_cache_key(index),
                reference_cache_row("a".repeat(MEMBER_REFERENCE_CACHE_BYTES / 2)),
            );
        }
        assert!(
            cell.cached_member_references(&snapshot, &reference_cache_key(0))
                .is_none()
        );
        assert!(
            cell.cached_member_references(&snapshot, &reference_cache_key(1))
                .is_some()
        );
        let stats = cell.stats();
        assert_eq!(stats.member_reference_cache_inserts, 2);
        assert_eq!(stats.member_reference_cache_hits, 1);
        assert_eq!(stats.member_reference_cache_misses, 1);
        assert_eq!(stats.member_reference_cache_entries, 1);
        assert!(stats.member_reference_cache_bytes <= MEMBER_REFERENCE_CACHE_BYTES);
        assert_eq!(stats.member_reference_cache_evictions, 1);
    }

    #[test]
    fn exact_reference_cache_reuses_an_equal_input_view_across_a_revision_move() {
        let (_host, snapshot) = incomplete_table();
        let cell = snapshot.member_candidate_cell();
        let key = reference_cache_key(0);
        assert!(cell.cached_member_references(&snapshot, &key).is_none());
        cell.cache_member_references(
            &snapshot,
            &key,
            reference_cache_row("file:///sdk/0.d.ts".into()),
        );

        let mut moved = snapshot.clone();
        moved.revision = moved.revision.saturating_add(2);
        assert!(
            cell.cached_member_references(&moved, &key).is_some(),
            "a global revision move with equal input content is not a semantic change"
        );
        let stats = cell.stats();
        assert_eq!(stats.member_reference_cache_misses, 1);
        assert_eq!(stats.member_reference_cache_hits, 1);
        assert_eq!(stats.member_reference_cache_revision_reuses, 1);
    }

    #[test]
    fn exact_reference_cache_releases_its_resident_bytes_when_disabled() {
        let (_host, snapshot) = incomplete_table();
        let cell = snapshot.member_candidate_cell();
        let key = reference_cache_key(0);
        cell.cache_member_references(
            &snapshot,
            &key,
            reference_cache_row("file:///sdk/0.d.ts".into()),
        );
        assert!(cell.stats().exact_reference_cache_resident_bytes > 0);

        cell.set_max_bytes(0);

        assert_eq!(cell.stats().exact_reference_cache_resident_bytes, 0);
    }

    #[test]
    fn exact_reference_cache_keys_the_input_parent_chain_not_its_revision_cursor() {
        let (_host, snapshot) = incomplete_table();
        let cell = snapshot.member_candidate_cell();
        let key = reference_cache_key(0);
        assert!(cell.cached_member_references(&snapshot, &key).is_none());
        cell.cache_member_references(
            &snapshot,
            &key,
            reference_cache_row("file:///sdk/0.d.ts".into()),
        );

        let mut revision_only = snapshot.inputs_arc().as_ref().clone();
        revision_only.touch();
        let revision_only = snapshot
            .clone()
            .with_inputs_for_test(Arc::new(revision_only));
        assert!(
            cell.cached_member_references(&revision_only, &key)
                .is_some(),
            "a revision cursor alone is not a semantic input change"
        );

        let mut parent_chain = snapshot.inputs_arc().as_ref().clone();
        assert!(parent_chain.set_dir(
            Path::new(TABLE_ETS),
            DirListing::new(
                vec![PathBuf::from(TABLE_CONSTANTS)],
                vec![PathBuf::from(
                    "/fixture-a/incomplete/entry/src/main/ets/new"
                )],
                Vec::new(),
            ),
        ));
        let parent_chain = snapshot
            .clone()
            .with_inputs_for_test(Arc::new(parent_chain));
        assert!(
            cell.cached_member_references(&parent_chain, &key).is_none(),
            "the exact result depends on the published parent chain"
        );
        assert_eq!(
            cell.stats().member_reference_cache_view_rejections,
            1,
            "the changed parent chain is reported as a semantic cache rejection"
        );
    }

    #[test]
    fn cancellation_discards_partial_preparation_and_a_fresh_query_repairs_it() {
        let (_host, first) = incomplete_table();
        let cancelled = first.clone().with_cancellation(CancelToken::after(4));
        assert!(cancelled.member_candidate_paths("sampleKey").is_none());
        let stats = first.member_candidate_stats();
        assert_eq!(stats.first_preparations, 1);
        assert_eq!(stats.resident_files, 0);
        assert_eq!(stats.resident_bytes, 0);
        assert_eq!(stats.in_flight_bytes, 0);
        assert_eq!(stats.pinned_text_bytes, 0);
        assert_eq!(
            references(&first, &table_constants_uri(), table_declaration(), true),
            table_expected()
        );
        let after = first.member_candidate_stats();
        assert_eq!(after.first_preparations, 2);
        assert_eq!(after.resident_files, 5);
        assert!(after.pinned_text_bytes > 0);
        assert_eq!(after.in_flight_bytes, 0);
        assert!(after.preparation_peak_bytes <= DEFAULT_MEMBER_CANDIDATE_MAX_BYTES * 2);
    }

    #[test]
    fn a_cancelled_documentation_lookup_takes_the_exact_fallback() {
        let (_host, snapshot) = incomplete_table();
        let cancelled = snapshot.clone().with_cancellation(CancelToken::after(0));
        let cell = snapshot.member_candidate_cell();
        assert!(
            cell.documentation_link_candidates(&cancelled, "Stack")
                .is_none()
        );
        let stats = cell.stats();
        assert_eq!(stats.documentation_cache_misses, 1);
        assert_eq!(stats.documentation_cache_hits, 0);
        assert_eq!(stats.documentation_surface_files, 0);
        assert_eq!(stats.resident_files, 0);
        assert_eq!(stats.resident_bytes, 0);
    }

    #[test]
    fn background_delta_maintenance_inspects_only_the_changed_path_and_preserves_old_answers() {
        let (mut host, first) = incomplete_table();
        let cell = first.member_candidate_cell();
        cell.use_background_preparation();
        assert!(cell.lookup(&first, "sampleKey").is_none());
        assert_eq!(cell.stats().first_preparations, 0);
        cell.prepare_generation(&first, || true);
        let before = cell.stats();
        host.open(Document::from_path(
            path_to_uri(&table_noise_path(1)),
            &table_noise_path(1),
            2,
            "// displaced\nexport class Noise1 { static unrelated1(): number { return 1; } }",
        ));
        let second = host.snapshot();
        cell.prepare_generation(&second, || true);
        let after = cell.stats();
        assert_eq!(
            after.maintenance_files_inspected - before.maintenance_files_inspected,
            1
        );
        assert_eq!(
            after.maintenance_files_relexed - before.maintenance_files_relexed,
            1
        );
        assert_eq!(
            references(&second, &table_constants_uri(), table_declaration(), true),
            table_expected()
        );
        assert_eq!(
            references(&first, &table_constants_uri(), table_declaration(), true),
            table_expected()
        );
        assert_eq!(
            cell.stats().incremental_maintenances,
            after.incremental_maintenances
        );
        let loads = first
            .query_counters()
            .snapshot_of(QueryKind::ModuleGraphLoad);
        assert!(
            loads.executions + loads.hits >= first.known_paths().len(),
            "the old snapshot traverses the exact fallback; retained shells answer as hits"
        );
    }
}

#[cfg(test)]
mod documentation_names_tests {
    use super::documentation_names_in;

    #[test]
    fn a_member_link_signature_indexes_the_member_name() {
        let names = documentation_names_in(
            "/**\n * When the [width]{@link CommonMethod#width(value: Length)} attribute is set.\n */\n",
        );
        assert!(
            names.names.iter().any(|name| name.as_ref() == "width"),
            "{:?}",
            names.names
        );
    }
}
