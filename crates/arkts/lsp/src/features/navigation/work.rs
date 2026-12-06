//! Per-request occurrence-scan work counters.
//!
//! The references fast path has four ways to answer an identity, and each has a
//! different cost profile: a **clause posting hit** answers most files without
//! reading them, the **residue** files an overlay-adjusted view cannot prove are
//! read live, a **scoped fallback** follows the member-candidate index's alias
//! closure, an **exact fallback** reads the whole table, and the **SDK ambient**
//! candidate scan reads and lowers same-named candidate files. Without a
//! per-request reading of those groups, a latency number cannot say which one
//! produced it.
//!
//! # Debug-only, and not a gate
//!
//! The counters live in a thread-local scope around one request's worker
//! closure, so two concurrent requests never see each other's numbers and no
//! answer is affected. They are recorded in **debug builds only**;
//! `counters_available` is `false` in a release build and a report must then say
//! the numbers are debug attribution, never a release latency gate. The
//! release-latency acceptance still comes from the wall time of the same
//! request.
//!
//! The high-frequency-spelling group is not recorded here: it is the member
//! candidate index's own [statistics](crate::analysis::member_candidates::MemberCandidateStats)
//! (`spelling_cache_hits`/`spelling_cache_misses`, `query_lex_files`/bytes,
//! `query_text_bytes`), which the same debug `reference_work` trace carries.

#[cfg(debug_assertions)]
use std::cell::RefCell;

/// One request's grouped occurrence-scan work.
///
/// Every field is a count or a byte total; the hit **rate** is derived by the
/// reader (`hits / (hits + misses)`), so the identity of the report cannot drift
/// from the counts.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Default, serde::Serialize)]
pub(crate) struct NavigationWork {
    /// Whether these numbers were recorded at all: `true` in debug builds, where
    /// the scopes are compiled in, and `false` in release, where every counter
    /// stays zero. A report must not read a release zero as "no work".
    pub counters_available: bool,
    /// The generation available to the request when it started computing.
    pub posting_view: Option<&'static str>,
    /// Identities answered from a posting (exact or adjusted).
    pub clause_posting_hits: usize,
    /// Posting rows those hits carried (the clause positions answered without a
    /// file read).
    pub clause_posting_entries: usize,
    /// Identities the posting refused: uncovered, incomplete table, a stale
    /// publisher, or no posting at all. Each is the exact live fallback.
    pub clause_posting_misses: usize,
    /// Residue files an adjusted view read live.
    pub clause_residue_files: usize,
    /// Text bytes of those residue files.
    pub clause_residue_bytes: usize,
    /// Whole-table exact fallbacks taken.
    pub exact_fallback_scans: usize,
    /// Files the exact fallbacks loaded.
    pub exact_fallback_files: usize,
    /// Text bytes of those files.
    pub exact_fallback_bytes: usize,
    /// Reverse-clause fallbacks narrowed by the lexical candidate index.
    pub scoped_fallback_scans: usize,
    /// Candidate files inspected in those scoped fallbacks.
    pub scoped_clause_candidates: usize,
    /// Candidate files that spelled a relevant import/export name and were
    /// fully loaded.
    pub scoped_clause_files: usize,
    /// Text bytes of those fully loaded files.
    pub scoped_clause_bytes: usize,
    /// Distinct exported aliases whose qualified uses were scanned.
    pub qualified_alias_scans: usize,
    /// Repeated alias requests answered by the first scan.
    pub qualified_alias_scan_skips: usize,
    /// Same-named ambient candidate files the SDK ambient scan read.
    pub ambient_candidate_files: usize,
    /// Text bytes of those candidates.
    pub ambient_candidate_bytes: usize,
    /// Candidate paths selected before text/load filtering.
    pub ambient_candidate_paths: usize,
    /// Global ambient identities whose impossible module import/re-export scan
    /// was skipped.
    pub ambient_only_clause_skips: usize,
    /// Published ArkUI files whose component callee ranges were lowered once
    /// for this request.
    pub arkui_component_surface_files: usize,
    /// Documentation candidate paths selected for an ambient identity.
    pub documentation_candidate_paths: usize,
    /// Documentation candidate files asked for their shared JSDoc index.
    pub documentation_candidate_files: usize,
    /// Documentation candidate groups that required an exact text scan because
    /// the shared generation could not prove completeness.
    pub documentation_exact_fallbacks: usize,
}

#[cfg(debug_assertions)]
thread_local! {
    static CURRENT: RefCell<Option<NavigationWork>> = const { RefCell::new(None) };
}

/// Run `run` inside one request's work scope and return what it recorded.
///
/// Nested scopes restore the outer value, so a measurement wrapper and an
/// unrelated inner scope cannot clobber each other. Without a scope the
/// `record_*` functions are no-ops.
#[cfg(debug_assertions)]
pub(crate) fn measure_navigation_work<T>(run: impl FnOnce() -> T) -> (T, NavigationWork) {
    struct Restore(Option<NavigationWork>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            CURRENT.with_borrow_mut(|current| *current = previous);
        }
    }

    let previous = CURRENT.with_borrow_mut(|current| {
        current.replace(NavigationWork {
            counters_available: cfg!(debug_assertions),
            ..NavigationWork::default()
        })
    });
    let _restore = Restore(previous);
    let result = run();
    let work = CURRENT.with_borrow(|current| current.clone().unwrap_or_default());
    (result, work)
}

#[cfg(debug_assertions)]
fn update(record: impl FnOnce(&mut NavigationWork)) {
    CURRENT.with_borrow_mut(|current| {
        if let Some(work) = current {
            record(work);
        }
    });
}

/// Capture the index view selected for this request's snapshot.
#[cfg(debug_assertions)]
pub(crate) fn record_posting_view(view: &'static str) {
    update(|work| work.posting_view = Some(view));
}

/// One identity was answered from the posting, carrying `entries` rows.
pub(crate) fn record_clause_posting_hit(entries: usize) {
    #[cfg(debug_assertions)]
    update(|work| {
        work.clause_posting_hits += 1;
        work.clause_posting_entries += entries;
    });
    #[cfg(not(debug_assertions))]
    let _ = entries;
}

/// One identity the posting refused; the caller takes the exact fallback.
pub(crate) fn record_clause_posting_miss() {
    #[cfg(debug_assertions)]
    update(|work| work.clause_posting_misses += 1);
}

/// One residue file an overlay-adjusted view read live.
pub(crate) fn record_clause_residue_file(bytes: usize) {
    #[cfg(debug_assertions)]
    update(|work| {
        work.clause_residue_files += 1;
        work.clause_residue_bytes += bytes;
    });
    #[cfg(not(debug_assertions))]
    let _ = bytes;
}

/// One whole-table exact fallback was taken.
pub(crate) fn record_exact_fallback_scan() {
    #[cfg(debug_assertions)]
    update(|work| work.exact_fallback_scans += 1);
}

/// One file a whole-table exact fallback loaded.
pub(crate) fn record_exact_fallback_file(bytes: usize) {
    #[cfg(debug_assertions)]
    update(|work| {
        work.exact_fallback_files += 1;
        work.exact_fallback_bytes += bytes;
    });
    #[cfg(not(debug_assertions))]
    let _ = bytes;
}

/// One reverse-clause fallback was narrowed by the lexical candidate index.
pub(crate) fn record_scoped_fallback_scan() {
    #[cfg(debug_assertions)]
    update(|work| work.scoped_fallback_scans += 1);
}

/// One lexical candidate was inspected before deciding whether to lower it.
pub(crate) fn record_scoped_clause_candidate() {
    #[cfg(debug_assertions)]
    update(|work| work.scoped_clause_candidates += 1);
}

/// One scoped candidate carried a relevant import/export name and was loaded.
pub(crate) fn record_scoped_clause_file(bytes: usize) {
    #[cfg(debug_assertions)]
    update(|work| {
        work.scoped_clause_files += 1;
        work.scoped_clause_bytes += bytes;
    });
    #[cfg(not(debug_assertions))]
    let _ = bytes;
}

/// One exported alias was scanned, or a repeat reused its first result.
pub(crate) fn record_qualified_alias_scan(first: bool) {
    #[cfg(debug_assertions)]
    update(|work| {
        if first {
            work.qualified_alias_scans += 1;
        } else {
            work.qualified_alias_scan_skips += 1;
        }
    });
    #[cfg(not(debug_assertions))]
    let _ = first;
}

/// One same-named candidate file the SDK ambient scan read.
pub(crate) fn record_ambient_candidate_file(bytes: usize) {
    #[cfg(debug_assertions)]
    update(|work| {
        work.ambient_candidate_files += 1;
        work.ambient_candidate_bytes += bytes;
    });
    #[cfg(not(debug_assertions))]
    let _ = bytes;
}

/// One candidate-path batch selected by the ambient occurrence scan.
pub(crate) fn record_ambient_candidate_paths(count: usize) {
    #[cfg(debug_assertions)]
    update(|work| work.ambient_candidate_paths += count);
    #[cfg(not(debug_assertions))]
    let _ = count;
}

/// One global ambient identity skipped the module import/re-export scan that
/// cannot name it.
pub(crate) fn record_ambient_only_clause_skip() {
    #[cfg(debug_assertions)]
    update(|work| work.ambient_only_clause_skips += 1);
}

/// One published file whose ArkUI component call heads were lowered.
pub(crate) fn record_arkui_component_surface_file() {
    #[cfg(debug_assertions)]
    update(|work| work.arkui_component_surface_files += 1);
}

/// One batch of documentation candidate paths for an ambient identity.
pub(crate) fn record_documentation_candidate_paths(count: usize) {
    #[cfg(debug_assertions)]
    update(|work| work.documentation_candidate_paths += count);
    #[cfg(not(debug_assertions))]
    let _ = count;
}

/// One documentation candidate whose shared JSDoc index was read.
pub(crate) fn record_documentation_candidate_file() {
    #[cfg(debug_assertions)]
    update(|work| work.documentation_candidate_files += 1);
}

/// One documentation candidate group answered by an exact text scan.
pub(crate) fn record_documentation_exact_fallback() {
    #[cfg(debug_assertions)]
    update(|work| work.documentation_exact_fallbacks += 1);
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;

    /// One scope records the events between its start and end, and outside a
    /// scope recording is a no-op: no request can charge another's counters.
    #[test]
    fn a_scope_records_only_its_own_events() {
        record_clause_posting_miss();
        let ((), work) = measure_navigation_work(|| {
            record_posting_view("exact");
            record_clause_posting_hit(3);
            record_clause_residue_file(11);
            record_exact_fallback_scan();
            record_exact_fallback_file(7);
            record_scoped_fallback_scan();
            record_scoped_clause_candidate();
            record_scoped_clause_file(9);
            record_qualified_alias_scan(true);
            record_qualified_alias_scan(false);
            record_ambient_candidate_file(5);
            record_ambient_candidate_paths(2);
            record_ambient_only_clause_skip();
            record_arkui_component_surface_file();
            record_documentation_candidate_paths(3);
            record_documentation_candidate_file();
            record_documentation_exact_fallback();
        });
        assert_eq!(work.posting_view, Some("exact"));
        assert_eq!(work.clause_posting_hits, 1);
        assert_eq!(work.clause_posting_entries, 3);
        assert_eq!(
            work.clause_posting_misses, 0,
            "the pre-scope event is not charged"
        );
        assert_eq!(work.clause_residue_files, 1);
        assert_eq!(work.clause_residue_bytes, 11);
        assert_eq!(work.exact_fallback_scans, 1);
        assert_eq!(work.exact_fallback_files, 1);
        assert_eq!(work.exact_fallback_bytes, 7);
        assert_eq!(work.scoped_fallback_scans, 1);
        assert_eq!(work.scoped_clause_candidates, 1);
        assert_eq!(work.scoped_clause_files, 1);
        assert_eq!(work.scoped_clause_bytes, 9);
        assert_eq!(work.qualified_alias_scans, 1);
        assert_eq!(work.qualified_alias_scan_skips, 1);
        assert_eq!(work.ambient_candidate_files, 1);
        assert_eq!(work.ambient_candidate_bytes, 5);
        assert_eq!(work.ambient_candidate_paths, 2);
        assert_eq!(work.ambient_only_clause_skips, 1);
        assert_eq!(work.arkui_component_surface_files, 1);
        assert_eq!(work.documentation_candidate_paths, 3);
        assert_eq!(work.documentation_candidate_files, 1);
        assert_eq!(work.documentation_exact_fallbacks, 1);
        assert_eq!(
            work.counters_available,
            cfg!(debug_assertions),
            "a release build reports the counters as unavailable, never as zero work"
        );
        let ((), after) = measure_navigation_work(|| {});
        assert_eq!(after.posting_view, None);
        assert_eq!(after.clause_posting_hits, 0);
    }

    /// A nested scope restores the outer one, so wrapping a request in more than
    /// one measurement cannot lose the outer reading.
    #[test]
    fn a_nested_scope_restores_the_outer_one() {
        let inner = std::cell::RefCell::new(NavigationWork::default());
        let ((), outer) = measure_navigation_work(|| {
            record_clause_posting_hit(1);
            let ((), nested) = measure_navigation_work(|| {
                record_clause_posting_miss();
            });
            *inner.borrow_mut() = nested;
            record_clause_posting_hit(2);
        });
        let inner = inner.into_inner();
        assert_eq!(inner.clause_posting_misses, 1);
        assert_eq!(outer.clause_posting_hits, 2);
        assert_eq!(outer.clause_posting_entries, 3);
        assert_eq!(outer.clause_posting_misses, 0);
    }
}
