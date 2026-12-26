//! Ledger for the `src/analysis/**` public surface that has no production
//! consumer.
//!
//! `analysis` is a library layer: `pub` there means "reachable from the
//! protocol layer or from tests", and an item that only tests reach is a
//! liability nobody notices — it grows, it is refactored against no caller, and
//! its docs promise a contract nothing enforces. This guard makes every such
//! item explicit: an entry with a one-line reason, plus a pinned entry count,
//! so the set can only change by editing this file.
//!
//! # What the scan measures
//!
//! * **Scope**: every `pub`/`pub(crate)` item in `src/<root>/**/*.rs` for each
//!   root of [`SCANNED_ROOTS`] (today: `analysis`) — `fn`, `struct`, `enum`,
//!   `trait`, `type`, `const`, `static`, `mod`, and `pub` fields of a `pub`
//!   struct.
//! * **Comments and in-file test modules are stripped first**: a doc link is
//!   not a use, and a call from a `#[cfg(test)] mod tests` inside a source file
//!   is a test consumer, not a production one.
//! * **A reference** is a whole-word occurrence of the item's identifier in the
//!   code of any file under `src/`, excluding the occurrences on the item's own
//!   definition line.
//! * An item is **consumer-less** when that count is zero. The guard then
//!   requires it to be in [`LEDGER`], and requires every [`LEDGER`] entry to be
//!   consumer-less: the ledger is a set equality, not an allowlist that may
//!   grow in one direction only.
//!
//! # Coverage boundary (why the ledger is not crate-wide)
//!
//! [`SCANNED_ROOTS`] is the single definition of the scan's scope; today it is
//! `["analysis"]`, so the ledger covers exactly `src/analysis/**` and no other
//! top-level module. That is a recorded decision, not an accident of the
//! guard's history: widening the scan means classifying the whole public
//! surface of the protocol and feature roots in one change. Measured with this
//! file's own scanner rule when the decision was made: the fourteen
//! out-of-scope roots hold **2,925** distinct `(path, item)` items, against the
//! 1,659 inside `analysis`; the crate-wide surface is 4,659 once the three
//! top-level files are included. A rushed classification of 2,925 items would
//! be worse than an explicit gap, so the boundary is made machine-checkable
//! instead (a named constant plus an assertion that the scan covers exactly
//! it), and a later widening is a visible, deliberately measured edit.
//!
//! **Outside the ledger** — the public surface of these roots is neither
//! counted in [`SCANNED_ITEMS`] nor checked against [`LEDGER`]: `base_db`,
//! `bin`, `check`, `config_lang`, `features`, `index`, `metrics`, `project`,
//! `resolution`, `resources`, `server`, `syntax`, `text`, `trace`. A
//! consumer-less `pub`/`pub(crate)` item in any of them is **not reported by
//! this guard**.
//!
//! Direct answer to the question this section exists for: **a `pub fn` added
//! under `project/**` that loses every consumer reddens no assertion in this
//! file — none of these tests scans that module.** It is caught only by the
//! manual review checkpoint below, not by CI.
//!
//! # Review checkpoint for the out-of-scope roots
//!
//! A PR that adds or changes a `pub`/`pub(crate)` item outside
//! [`SCANNED_ROOTS`] must show the item's consumers in review. Check them with
//! a whole-word search over production code, not over tests:
//!
//! ```text
//! grep -rn '\bthe_new_name\b' crates/arkts/lsp/src --include='*.rs'
//! ```
//!
//! A hit inside a `#[cfg(test)]` module or under `crates/arkts/lsp/tests/` is
//! a test consumer and does **not** make the item live; only a hit in
//! production code does. That is the distinction this guard automates inside
//! `analysis/**` and the reviewer has to apply by hand outside it.
//!
//! The current gap is a coverage gap, not a debt: the public entry points the
//!  slice added — `project/discover.rs::{collect_files, walk_and_collect}`,
//! `project/model.rs::ProjectModel::{discover, discover_within,
//! discover_with_error}`, `resolution/sdk.rs::SdkModel::{load, load_from}`,
//! `resolution/packages.rs::PackageIndex::{scan, scan_from}` and
//! `resolution/ambient/reexport.rs`'s `scan` — all have production consumers.
//!
//! If a later change does widen the scope, edit [`SCANNED_ROOTS`], re-measure
//! [`SCANNED_ITEMS`] on the widened tree (never carry the old pin over), and
//! classify every newly consumer-less item into [`LEDGER`] or
//! [`DETECTOR_BLIND`]. [`the_scan_is_scoped_to_exactly_the_declared_roots`]
//! keeps the constant and the scan in step, and the pinned count makes the
//! re-measurement unavoidable.
//!
//! # Documented blind spots (why [`DETECTOR_BLIND`] exists)
//!
//! The scan is textual, so it cannot see everything:
//!
//! * **Name collisions** — a method whose name is also a field, a parameter or
//!   a method of another type (`len`, `is_empty`, `resolved`, `budget_bytes`)
//!   always looks referenced.
//! * **Transitive deadness** — an item used only by another consumer-less item
//!   in the same file counts as referenced.
//!
//! Both classes are registered in [`DETECTOR_BLIND`], each with the reason it
//! is invisible, and the guard asserts those entries really are invisible (so an
//! entry that becomes detectable must move into [`LEDGER`]). The mandate-listed
//! items my verification found to *have* production consumers are recorded in
//! [`AUDITED`] with the consumer, and the guard asserts they stay out of the
//! ledger.
//!
//! Mutation evidence: adding an unreferenced `pub fn` to any `src/analysis/**`
//! module reddens [`every_consumer_less_analysis_item_is_ledgered`] and
//! [`the_ledger_entry_count_is_pinned`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use arkts_lsp_test_support::source_scan::{SourceCode, source_code};

/// One ledger entry: the item and why it is still here.
struct Entry {
    /// Path relative to the crate root, e.g. `src/analysis/query.rs`.
    path: &'static str,
    /// The item's identifier — `Struct.field` for a public field.
    item: &'static str,
    /// One line saying what keeps the item alive (or that nothing does).
    reason: &'static str,
}

/// Every consumer-less `pub`/`pub(crate)` item of `src/analysis/**` and why it
/// is still there.
///
/// `deletion candidate` means the scan and the test tree both find no consumer
/// at all.
const LEDGER: &[Entry] = &[
    Entry {
        path: "src/analysis/check.rs",
        item: "resolution_diagnostics",
        reason: "stage helper driven directly by the R1 seam tests (r1_no_query_io, rev_r1_server_preload)",
    },
    Entry {
        path: "src/analysis/def_map.rs",
        item: "spaces_of",
        reason: "space classification asserted by tests/analysis/def_map.rs",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "quiesce_retired_generations",
        reason: "deterministic barrier for tests/shutdown over the asynchronous retired-generation dropper",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "retired_generation_counts",
        reason: "measurement accessor for the retired-generation dropper; consumed by the host retirement tests, never by a query",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "set_project",
        reason: "hermetic host entry used by project-generation fixtures to exercise admission refusal and retry",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "open_document",
        reason: "source-compatible document entry retained for hermetic fixture migration; production uses try_open_document",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "preload_project",
        reason: "source-compatible preload retained for fixtures; ProjectLoad carries the explicit terminal and production uses try_preload_project where refusal needs branching",
    },
    Entry {
        path: "src/analysis/loader.rs",
        item: "publication_refusal",
        reason: "explicit refusal accessor consumed by the host and check-session terminal regressions",
    },
    Entry {
        path: "src/analysis/loader.rs",
        item: "was_cancelled",
        reason: "explicit cancellation terminal accessor consumed by terminal consistency regressions",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "set_source_root_config",
        reason: "test-only host setup (loader-input and server-preload tests)",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "set_file_source_root",
        reason: "test-only host setup (file-id diagnostics and query-cache tests)",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "with_schema_reader",
        reason: "test-only schema seam: the checker's hermetic config test reaches it through CheckSession's test-oriented wrapper; production uses with_schema_root",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "with_schema_plan",
        reason: "test-only schema seam: the checker's hermetic config test reaches it through CheckSession's test-oriented wrapper; production uses with_schema_root",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "with_permission_catalog",
        reason: "hermetic permission-catalog seam: the configuration test injects an unavailable catalog through the same load path the server uses; production publishes the bundled PermissionCatalog::bundled()",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "with_sys_table_plan",
        reason: "hermetic loader seam (): the resource table loader's success path runs the real digest verification against a fixture's bytes through this builder; production always uses the verified built-in plan",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "with_inference_memo_budget",
        reason: "focused cache test seam; native sessions install their memory partitions through the host constructors and shared-cache setter",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "sys_table_sources",
        reason: "the traceable source record of the published SDK table: tests pin the file/relative/SDK/API/digest/adaptor tuple, and it is the accessor an operator or a future log line reads; no current production caller",
    },
    Entry {
        path: "src/analysis/item_tree.rs",
        item: "item_containing",
        reason: "containing-item lookup asserted by tests/analysis/def_map.rs",
    },
    Entry {
        path: "src/analysis/loader.rs",
        item: "source_targets",
        reason: "the standalone enumeration entry, reached by the loader-level tests that need the source-root walk without the closure walk;  folded the production preload onto the resumable cursor (start_project/step_project), so the old in-file caller became a wrapper and only tests call this entry point now",
    },
    Entry {
        path: "src/analysis/loader.rs",
        item: "load_resource_targets",
        reason: "the standalone resource-root entry, reached by the resource-index tests; the production preload uses load_project_with_resources (one cursor over both halves), so only tests call this entry point now",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "is_suspended",
        reason: "the ProjectBuildStep predicate's own convenience accessor; the dispatch loop matches on the enum directly, which is clearer at the one call site, so the accessor is exercised only by the generation tests",
    },
    Entry {
        path: "src/analysis/snapshot.rs",
        item: "is_building",
        reason: "the LoadGeneration predicate's convenience accessor; the two states it distinguishes are matched directly where they are read, so only the generation tests call it",
    },
    Entry {
        path: "src/analysis/module_graph.rs",
        item: "resolve_binding_def",
        reason: "binding resolution asserted by tests/analysis/def_map.rs",
    },
    Entry {
        path: "src/analysis/module_graph.rs",
        item: "reverse_dependencies",
        reason: "importer edges read by the workspace-index tests",
    },
    Entry {
        path: "src/analysis/module_graph.rs",
        item: "resolve_ambient_attribute",
        reason: "the `<Component>Attribute` name-convention resolver, superseded by the projected expression member identity (`sdk_surface::projection`); no production caller remains, so it is a deletion candidate once the doc links stop naming it",
    },
    Entry {
        path: "src/analysis/query.rs",
        item: "with_default_budget",
        reason: "test-only constructor variant of the parse cache",
    },
    Entry {
        path: "src/analysis/query.rs",
        item: "holds_path",
        reason: "cache membership accessor read by the query-cache tests",
    },
    Entry {
        path: "src/analysis/query.rs",
        item: "protected_len",
        reason: "cache measurement accessor read by tests/database/query_cache_policy.rs",
    },
    Entry {
        path: "src/analysis/query.rs",
        item: "probationary_len",
        reason: "cache measurement accessor read by tests/database/query_cache_policy.rs",
    },
    Entry {
        path: "src/analysis/query.rs",
        item: "protected_cap",
        reason: "cache measurement accessor read by tests/database/query_cache_policy.rs",
    },
    Entry {
        path: "src/analysis/query.rs",
        item: "visited_entries",
        reason: "the index-backed cache's work counter, read only by the scale tests (tests/performance/parse_cache_scale.rs) and by examples/parse_cache_bench.rs as reported measurement; no production decision reads it",
    },
    Entry {
        path: "src/analysis/sdk_surface/annotations.rs",
        item: "is_alive",
        reason: "the weak holder probe that proves the last consumer's drop frees the annotation facts (tests/analysis/sdk_annotations.rs); production lifetime is 's",
    },
    Entry {
        path: "src/analysis/sdk_surface/annotations.rs",
        item: "is_applicability",
        reason: "the vocabulary predicate  will use to separate applicability markers from reader tags; the fact layer needs only the per-kind queries today",
    },
    Entry {
        path: "src/analysis/sdk_surface/annotations.rs",
        item: "reserved_devices",
        reason: "the `@reserved [...]` device facts as one declaration-wide view; the availability projection reads the selected block's entries directly so it can scope the list to that version, and  consumes this accessor for device-scoped reporting",
    },
    Entry {
        path: "src/analysis/sdk_surface/annotations.rs",
        item: "since_values",
        reason: "the fact-side `@since` view, asserted against the display projection by the annotation tests;  reads block versions instead",
    },
    Entry {
        path: "src/analysis/sdk_surface/annotations.rs",
        item: "system_api",
        reason: "the `@systemapi` support fact as a versioned interval, read by the annotation tests; the availability projection decides system-only from the selected block",
    },
    Entry {
        path: "src/analysis/sdk_surface/annotations.rs",
        item: "unknown_tags",
        reason: "the traceability accessor for unrecognised markers, asserted by the annotation tests and consumed by 's diagnostics when it reports an unreadable marker",
    },
    Entry {
        path: "src/analysis/sdk_surface/annotations.rs",
        item: "weak",
        reason: "the test-only handle that proves the fact holder is freed with its last consumer; no production caller needs a weak probe",
    },
    Entry {
        path: "src/analysis/sdk_surface/members.rs",
        item: "decl_support",
        reason: "the declaration-level availability entry point the features layer adopts in ; the annotation tests are its only caller today",
    },
    Entry {
        path: "src/analysis/sdk_surface/atomic.rs",
        item: "from_config_facts",
        reason: "the normalized build-profile projection into AtomicServiceProject; tests/analysis/sdk_atomic_service.rs is its only caller today and  owns the project-context composition that replaces the direct projection",
    },
    Entry {
        path: "src/analysis/sdk_surface/members.rs",
        item: "with_facts",
        reason: "the constructor that hands a surface a fact holder another surface (or 's process owner) already fills; tests/analysis/sdk_annotations.rs is its caller today",
    },
    Entry {
        path: "src/analysis/sdk_surface/members.rs",
        item: "call_result_members",
        reason: "the SDK surface's name-keyed call-result entry point, asserted by tests/features/arkui_sdk_chain.rs and tests/resolution/sdk_type_surface.rs; the feature layer reads `project_expression`/`member_of_expression` exclusively now",
    },
    Entry {
        path: "src/analysis/sdk_surface/members.rs",
        item: "member_of_receiver",
        reason: "the SDK surface's name-keyed member entry point, asserted by tests/resolution/sdk_type_surface.rs; the feature layer reads `member_of_expression` exclusively now",
    },
    Entry {
        path: "src/analysis/snapshot.rs",
        item: "query_executions",
        reason: "query counter read by the workspace-index and query-counter tests",
    },
    Entry {
        path: "src/analysis/snapshot.rs",
        item: "query_hits",
        reason: "query counter read by the workspace-index and query-cache tests",
    },
    Entry {
        path: "src/analysis/member_lookup.rs",
        item: "MEMBER_COVERAGE",
        reason: "the member-existence verdict's proven/refused boundary list (); it documents the rule and is asserted by the module's in-file contract test, so it has no production consumer and must be ledgered — its name is deliberately distinct from type_members.rs::COVERAGE so this word-based scan cannot count one constant as the other's consumer",
    },
    Entry {
        path: "src/analysis/type_members.rs",
        item: "COVERAGE",
        reason: "the covered/uncovered shape list asserted by tests/analysis/type_members.rs",
    },
    Entry {
        path: "src/analysis/type_body.rs",
        item: "member_role_of_node",
        reason: "the typed-view `read_member` reads `MemberHead::role` (`member_role_of_kind`) directly; this analysis-side enum projection is now read only by the duplicate-rule tests, which still need the analysis enum",
    },
    Entry {
        path: "src/analysis/type_body.rs",
        item: "outline_members",
        reason: "the outline-side member enumeration added by R1-TYPEBODY-MEMBER-SINGLE-SOURCE; the persistent index asks the projection for a declaration's member surface (`SdkSurface::declaration_at` + `members_of`) instead of this narrower outline enumeration, so its only remaining consumer is that module's in-file contract test",
    },
    Entry {
        path: "src/analysis/workspace_index.rs",
        item: "imported_name",
        reason: "index accessor read by the workspace-index tests",
    },
    Entry {
        path: "src/analysis/workspace_index.rs",
        item: "importers_of",
        reason: "reverse-edge accessor read by the workspace-index tests",
    },
    Entry {
        path: "src/analysis/workspace_index.rs",
        item: "is_indexed",
        reason: "index verdict accessor read by the workspace-index tests",
    },
    Entry {
        path: "src/analysis/workspace_index.rs",
        item: "in_file_table",
        reason: "index membership accessor read by the workspace-index tests",
    },
    Entry {
        path: "src/analysis/dependencies.rs",
        item: "tracked_paths",
        reason: "input-move index size: measurement state the index's own unit test reads (the index is a hit-or-miss map, never an answer)",
    },
    Entry {
        path: "src/analysis/snapshot.rs",
        item: "recorded_dependency_events",
        reason: "how many read events a request recorded: the observable the cancellation pins use to show a stopped sweep read nothing",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "prepare_project_answer",
        reason: "test-only after : production prepares through the background build (`background_build_plan`/`publish_background_build`), and the rename/index-first and project-generation tests drive the synchronous attempt directly to pin the one-attempt-per-revision bound",
    },
    Entry {
        path: "src/analysis/dependency_plan.rs",
        item: "for_selection",
        reason: "the explicit selection request surface; asserted by tests/project/dependency_plan.rs and the consumer / wire up to",
    },
    Entry {
        path: "src/analysis/dependency_plan.rs",
        item: "declared_in",
        reason: "category-partition helper asserted by tests/project/dependency_plan.rs (dev vs prod declarations)",
    },
    Entry {
        path: "src/analysis/dependency_plan.rs",
        item: "declared_packages",
        reason: "the declared import surface -C filters completion and auto-import by; asserted by tests/project/dependency_plan.rs",
    },
    Entry {
        path: "src/analysis/dependency_plan.rs",
        item: "is_declared",
        reason: "single-name projection of declared_packages for -C and the -E undeclared-import diagnostic",
    },
    Entry {
        path: "src/analysis/dependency_plan.rs",
        item: "locked",
        reason: "lock-version fact asserted by tests/project/dependency_plan.rs; the plan itself reads the map directly",
    },
    Entry {
        path: "src/analysis/snapshot.rs",
        item: "with_member_candidate_limits",
        reason: "the candidate index's budget/oracle builder: the over-budget and index-off equivalence pins read it, no production query sets a budget",
    },
    Entry {
        path: "src/analysis/snapshot.rs",
        item: "with_surface_limits",
        reason: "the live surface generation's oracle builder (the optimization-off shape): the incremental/full-rebuild equivalence pin reads it, no production query sets a limit",
    },
    Entry {
        path: "src/analysis/semantics/resolve.rs",
        item: "import_binding_def",
        reason: "the facade's import-binding -> Def answer: tests/features/crossfile_completion.rs is its only consumer; navigation's AnchorTarget needs the resolved declaration shape and deliberately does not consume this identity, so it remains a test consumer",
    },
    Entry {
        path: "src/analysis/symbol_search.rs",
        item: "unique",
        reason: "the one-declaration predicate of the name-target resolver: its production consumer is `crates/hapx/src/code/symbol_target.rs::run`, outside this crate's scanned `src/`, so the cross-crate caller is invisible to the scan; `name_target_resolution_rejects_a_single_match_from_an_incomplete_index` also pins the completeness gate",
    },
    Entry {
        path: "src/analysis/snapshot.rs",
        item: "symbol_catalog_with",
        reason: "the explicit-budget catalog entry is the integration tests' truncated-budget probe: the production `workspace/symbol` path uses the documented default limits through `symbol_catalog`, so the scan sees only the test consumer",
    },
    Entry {
        path: "src/analysis/snapshot.rs",
        item: "symbol_catalog_builds",
        reason: "the catalog-generation counter is measurement state the bounded-resolve test reads; no answer depends on it, and it stays public so integration tests can prove repeated asks reuse one generation",
    },
    Entry {
        path: "src/analysis/snapshot.rs",
        item: "symbol_catalog_counters",
        reason: "the deterministic build/hit/file/byte counters are measurement state consumed by the workspace-symbol benchmark and hermetic prepare/hit/incremental tests; answers do not read them",
    },
];

/// The pinned number of entries the guard requires in [`LEDGER`].
///
/// The pin is the ledger's change detector: a consumer-less item that is not
/// listed reddens the set equality, and a listed item that regained a production
/// consumer (or disappeared) reddens it from the other side. The number therefore
/// moves only with a deliberate edit that also records the item's one-line reason
/// in [`LEDGER`] — never by deleting the entry to make the guard green.
///
/// An item is **ledgered rather than deleted** when the integration tests are its
/// only consumer and the guard would otherwise lose that evidence; the entry's
/// `deletion candidate` note says so. A shrink is legitimate only for a
/// documented move out of the scanned layer or an item that ceased to exist. The
/// guard's observed count is the authority: re-derive the number from the scan
/// rather than carrying an old one over.
const LEDGER_LEN: usize = 68;

/// The pinned number of items the scan reads out of `src/analysis/**`.
///
/// A scanner that silently stops matching would make the set equality below
/// vacuous, so the scanned surface is pinned too. The count moves only with a
/// deliberate surface change a reviewer can classify: a move *out of* the scanned
/// layer is the only reason it may shrink without a deletion, and a shrink with
/// no such reason is a scanner that stopped matching.
///
/// The per-change history of this number is not recorded here: [`LEDGER`] and
/// [`DETECTOR_BLIND`] carry the per-item classification and reasons, and the
/// guard's observed count is the authority when this file is edited.
// Main's workspace-symbol surface, this branch's owner/member renderer
// helpers, and the completion return-type renderer tests are deliberate
// additions to the scanned surface.
const SCANNED_ITEMS: usize = 3057;

/// The top-level source roots the ledger scans, as directories directly under
/// `src/` (`analysis` -> `src/analysis/**`). This constant is the one
/// definition of the scan's scope: the scanner walks it, and
/// [`the_scan_is_scoped_to_exactly_the_declared_roots`] asserts the roots it
/// actually read equal this list.
///
/// It is deliberately `["analysis"]`. The other roots are outside the ledger
/// by decision; the module docs record which they are, the consequence (a
/// consumer-less item there is not reported), and the manual review
/// checkpoint. Widening it adds items to [`SCANNED_ITEMS`], whose pinned value
/// must be re-measured in the same change, and requires classifying every
/// newly consumer-less item into [`LEDGER`] or [`DETECTOR_BLIND`].
const SCANNED_ROOTS: &[&str] = &["analysis"];

/// Mandate-listed items that my verification found to have production
/// consumers, recorded with the consumer so the audit is reproducible.
///
/// The guard asserts each of these is **not** in [`LEDGER`]: if the consumer
/// disappears, the entry must move into the ledger.
const AUDITED: &[Entry] = &[
    Entry {
        path: "src/analysis/check.rs",
        item: "stages",
        reason: "production consumer: check.rs's own pipeline calls stages::{syntax,type_member,resolution,restriction,arkui}_diagnostics; what is test-only is the `pub use` re-export at features/diagnostics.rs:194, registered as R2-FEATURES-DIAGNOSTICS-STAGES-REEXPORT",
    },
    Entry {
        path: "src/analysis/semantics/resolve.rs",
        item: "def_at",
        reason: "production consumer: features/navigation/anchor.rs::ordinary_lexical_site reads the ordinary non-merged lexical leaves through the request-level Semantics session; tests/analysis/semantics_identity.rs remains the broader unit evidence",
    },
    Entry {
        path: "src/analysis/semantics/source.rs",
        item: "site_of",
        reason: "production consumer: features/navigation/anchor.rs::ordinary_lexical_site projects the facade Def back to its DefSite for the same narrow leaves",
    },
];

/// Consumer-less items the textual scan cannot see, each with the reason it is
/// invisible. The guard asserts they are absent from the detected set (an entry
/// that becomes detectable must move into [`LEDGER`]).
const DETECTOR_BLIND: &[Entry] = &[
    Entry {
        path: "src/analysis/item_tree.rs",
        item: "summary",
        reason: "invisible to the scan: the identifier also appears as a local in analysis/infer.rs, so the item looks referenced",
    },
    Entry {
        path: "src/analysis/module_graph.rs",
        item: "Importer.resolved",
        reason: "invisible to the scan: `resolved` is a common field/method name elsewhere in src/, so the field looks referenced",
    },
    Entry {
        path: "src/analysis/query.rs",
        item: "budget_bytes",
        reason: "invisible to the scan: the method shares its name with its own private field and with a constructor parameter",
    },
    Entry {
        path: "src/analysis/query.rs",
        item: "len",
        reason: "invisible to the scan: used only by the consumer-less `is_empty` in the same file (transitive deadness is not chased), and the name collides with every `Vec::len`",
    },
    Entry {
        path: "src/analysis/query.rs",
        item: "is_empty",
        reason: "invisible to the scan: the name collides with every `slice::is_empty` in src/",
    },
    Entry {
        path: "src/analysis/query.rs",
        item: "evictions",
        reason: "invisible to the scan: the accessor shares its name with the counter field it reads",
    },
    Entry {
        path: "src/analysis/query.rs",
        item: "lock_waits",
        reason: "invisible to the scan: the accessor shares its name with the wait counter field `lock()` increments (the same blind spot as `evictions`/`protected_bytes`)",
    },
    Entry {
        path: "src/analysis/query.rs",
        item: "protected_bytes",
        reason: "invisible to the scan: the accessor shares its name with the protected-region field it reads",
    },
    Entry {
        path: "src/analysis/query.rs",
        item: "resident_bytes",
        reason: "invisible to the scan: the name is also spelled by the host-owned semantic cache's own `resident_bytes` accessor (, `analysis/semantic.rs`) and by the snapshot/metrics readers of both, so the item looks referenced — the same-name blind spot the table already records for `len`/`is_empty`",
    },
    Entry {
        path: "src/analysis/module_graph.rs",
        item: "LoadedModule.open",
        reason: "invisible to the scan: the field is read by nothing, but `open` collides with `AnalysisHost::open`, `check::batch`'s atomic flag and `CallSite.open`, so the item looks referenced (found by the second structural-decay batch's reviewer, F8)",
    },
    Entry {
        path: "src/analysis/item_tree.rs",
        item: "find_by_name",
        reason: "invisible to the scan: the identifier also names an item the import-completion round added (`analysis/imports/**`), so it looks referenced",
    },
    Entry {
        path: "src/analysis/module_graph.rs",
        item: "exported_name",
        reason: "invisible to the scan: the identifier also names an item the import-completion round added (`analysis/imports/**`), so it looks referenced",
    },
    Entry {
        path: "src/analysis/workspace_index.rs",
        item: "coverage",
        reason: "invisible to the scan: the identifier also names an item the import-completion round added (`analysis/imports/**`), so it looks referenced",
    },
    Entry {
        path: "src/analysis/workspace_index.rs",
        item: "is_namespace",
        reason: "invisible to the scan: the identifier also names an item the import-completion round added (`analysis/imports/**`), so it looks referenced",
    },
    Entry {
        path: "src/analysis/host.rs",
        item: "prepare_import_surface",
        reason: "invisible to the scan: the identifier also names `ServerState::prepare_import_surface` in src/server/dispatch.rs, which is the production demand path (it parks the request on a background build), so this host method looks referenced while its only callers are the hermetic import tests (tests/features/completion.rs, tests/resolution/import_candidate_ranking.rs, tests/process/real_sdk_e2e.rs). Registered here rather than deleted because removal would force those tests onto a blocking background driver that production does not have, inventing a new test-only public surface; the entry is pinned and an assertion below fails loudly if the name collision ever goes away, so the item cannot silently become invisible to the ledger",
    },
    Entry {
        path: "src/analysis/semantics/source.rs",
        item: "def_at_name",
        reason: "invisible to the scan's consumer-less set: its only reference is the test-only `import_binding_def` (registered in LEDGER), and the detector does not chase transitive deadness; the identity query is not on a production path yet",
    },
];

#[test]
fn the_ledger_entry_count_is_pinned() {
    assert_eq!(
        LEDGER.len(),
        LEDGER_LEN,
        "the ledger's size is pinned: adding or removing an entry means editing LEDGER_LEN in the same commit"
    );
    assert_eq!(
        AUDITED.len(),
        3,
        "the audited-with-consumer table is pinned too"
    );
    assert_eq!(
        DETECTOR_BLIND.len(),
        16,
        "the detector-blind table is pinned too"
    );
}

#[test]
fn the_scan_reads_the_whole_analysis_surface() {
    let scan = scan_analysis();
    assert_eq!(
        scan.items.len(),
        SCANNED_ITEMS,
        "the scanned item count is pinned: a scanner that stopped matching would make the ledger check vacuous"
    );
    // The count is a hand-maintained literal, so it is a tripwire for a
    // reviewer rather than something this test can derive independently. A
    // "structural" restatement keyed by the same `(path, name)` pair the item
    // set is built from would hold by construction and catch nothing, so the
    // honest guards are the spot checks below (one item of each scanned shape)
    // plus the ledger's own consumer-less verdict.
    // Spot checks, so the count cannot be met by a scanner that reads the wrong
    // things: one item of each scanned shape, including a public field.
    for (path, item) in [
        ("src/analysis/query.rs", "ParseCache"),
        ("src/analysis/query.rs", "resident_bytes"),
        ("src/analysis/ty/interner.rs", "TyInterner"),
        ("src/analysis/module_graph.rs", "Importer.resolved"),
        ("src/analysis/snapshot.rs", "note_module_load_dependency"),
        ("src/analysis/check.rs", "stages"),
        ("src/analysis/semantics/scope.rs", "binder_bundle_of_parsed"),
        // The two items the mis-anchored `cfg(test)` used to blank whole
        // the spot check pins that they stay on the scanned
        // surface, not merely that the count happens to be 1661.
        ("src/analysis/host.rs", "PublicationState"),
        ("src/analysis/host.rs", "with_load_budget"),
    ] {
        assert!(
            scan.items.contains(&(path.to_string(), item.to_string())),
            "{path}:{item} must be in the scanned surface"
        );
    }
    assert!(
        !scan
            .items
            .contains(&("src/analysis/query.rs".to_string(), "entries".to_string())),
        "a private field is not part of the public surface"
    );
}

/// A `#[cfg(test)]` block statement owns only its own block: the statement
/// after it stays visible. These four lines were blanked by a scanner that
/// kept seeking after the block's `}`; they are outside the
/// ledger's analysis root in `dispatch.rs`, so only a direct check catches it.
#[test]
fn a_cfg_test_block_does_not_hide_the_statement_after_it() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // Locate each statement by content, never by absolute line number: another
    // PR inserting a line above it must not fail this guard. The uniqueness
    // assertion is what keeps the needle meaningful.
    for (path, needle) in [
        (
            "src/server/dispatch.rs",
            "if request.method == RELOAD_PROJECT_METHOD {",
        ),
        (
            "src/server/dispatch.rs",
            "if request.method == RUNTIME_STATS_METHOD {",
        ),
        ("src/server/dispatch.rs", "let Some(handler) = handlers"),
        ("src/analysis/host.rs", "self.publication_depth -= 1;"),
    ] {
        let text = fs::read_to_string(root.join(path)).expect("a readable source file");
        let matches: Vec<usize> = text
            .lines()
            .enumerate()
            .filter(|(_, line)| line.trim() == needle)
            .map(|(index, _)| index)
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "{path}: expected exactly one line equal to {needle:?}, found {}; \
             if the line moved or was reformatted update the needle, and if it \
             is genuinely duplicated make the needle unique (do not pin a line \
             number)",
            matches.len()
        );
        let index = matches[0];
        let source_line = text.lines().nth(index).expect("the located line");
        let blanked = arkts_lsp_test_support::source_scan::blank_tests_and_comments(&text);
        let blanked_line = blanked
            .lines()
            .nth(index)
            .expect("blanking preserves the line count");
        assert_eq!(
            blanked_line,
            source_line,
            "{path}:{} {needle:?} must stay visible after a `#[cfg(test)]` block: {blanked_line:?}",
            index + 1
        );
    }
}

#[test]
fn the_scan_is_shared_within_this_binary_and_matches_a_fresh_scan() {
    let first = scan_analysis();
    let second = scan_analysis();
    assert!(
        Arc::ptr_eq(&first, &second),
        "the gates in this binary must receive one memoized scan, not one scan each"
    );
    let fresh = scan_analysis_fresh();
    assert_eq!(
        first.items, fresh.items,
        "the shared surface must equal a scan performed now"
    );
    assert_eq!(
        first.consumer_less, fresh.consumer_less,
        "the shared consumer-less set must equal a scan performed now"
    );
    assert_eq!(
        first.sites, fresh.sites,
        "the shared reference sites must equal a scan performed now"
    );
    assert_eq!(
        first.roots, fresh.roots,
        "the shared roots must equal a scan performed now"
    );
}

#[test]
fn the_shared_scan_revalidates_a_tree_that_changed() {
    let temp = tempfile::tempdir().expect("a temporary crate root");
    let src = temp.path().join("src/analysis");
    fs::create_dir_all(&src).expect("create src/analysis");
    let file = src.join("mod.rs");
    fs::write(&file, "pub fn one() {}\n").expect("write the source");
    let first = scan_analysis_at(temp.path());
    assert_eq!(
        first.items.len(),
        1,
        "one public item in the temporary tree"
    );
    assert!(
        Arc::ptr_eq(&first, &scan_analysis_at(temp.path())),
        "an unchanged tree is one memoized scan"
    );
    fs::write(&file, "pub fn one() {}\npub fn two() {}\n").expect("rewrite the source");
    let changed = scan_analysis_at(temp.path());
    assert!(
        !Arc::ptr_eq(&first, &changed),
        "a changed file must recompute the scan, not serve the cached one"
    );
    assert_eq!(changed.items.len(), 2, "the changed file is read again");
    fs::write(src.join("extra.rs"), "pub fn three() {}\n").expect("add a file");
    let added = scan_analysis_at(temp.path());
    assert!(
        added
            .items
            .contains(&("src/analysis/extra.rs".to_string(), "three".to_string())),
        "a file added after the first scan must be picked up"
    );
    fs::remove_file(src.join("extra.rs")).expect("remove the added file");
    let removed = scan_analysis_at(temp.path());
    assert_eq!(
        removed.items.len(),
        2,
        "a file removed after the first scan must leave it"
    );
}

/// The leaf names `pub_items` really emits for `surface`.
///
/// Tests take their inputs from the generator, never from a hand-written list:
/// the first version of the equivalence test enumerated ASCII names only and so
/// missed the two shapes the generator actually allows.
fn generated_names(surface: &str) -> BTreeSet<String> {
    pub_items(surface)
        .into_iter()
        .map(|(_, item)| item.rsplit('.').next().unwrap_or(&item).to_string())
        .collect()
}

#[test]
fn the_scan_index_and_the_line_predicate_agree_on_generated_names() {
    let surface = "\
pub fn one() {}\n\
pub fn one_two() {}\n\
pub fn café() {}\n\
pub fn shout() {}\n\
pub struct Holder {\n\
    pub r#type: u8,\n\
    pub plain: u8,\n\
}\n";
    let names = generated_names(surface);
    for expected in [
        "one", "one_two", "café", "shout", "Holder", "r#type", "plain",
    ] {
        assert!(
            names.contains(expected),
            "`pub_items` must emit {expected:?}: {names:?}"
        );
    }
    assert!(
        names.iter().any(|name| !indexed_name(name)),
        "the surface must contain a name the byte index cannot spell, or the \
         fallback is not exercised: {names:?}"
    );

    let lines = [
        "let one = two + one_two;",
        "// one in prose",
        "fn one() { one(); }",
        "let caf = one;",
        "one_two(three, four2);",
        "_one one_ 1one one1",
        "one!();",
        "let café = one;",
        "café();",
        "holder.r#type",
        "r#type",
        "plain",
        "r#\"one\"#",
        "",
    ];
    for line in lines {
        for name in &names {
            let by_index = if indexed_name(name) {
                identifier_runs(line).any(|run| run == name)
            } else {
                contains_word(line, name)
            };
            assert_eq!(
                by_index,
                contains_word(line, name),
                "{name:?} in {line:?}: the index (indexed={}) must answer what the \
                 line predicate answers",
                indexed_name(name)
            );
        }
    }
}

#[test]
fn the_scan_sees_unicode_and_raw_identifier_items_as_consumed() {
    let temp = tempfile::tempdir().expect("a temporary crate root");
    let src = temp.path().join("src/analysis");
    fs::create_dir_all(&src).expect("create src/analysis");
    fs::write(
        src.join("mod.rs"),
        "pub fn café() {}\n\
         pub struct Holder {\n\
             pub r#type: u8,\n\
             pub plain: u8,\n\
         }\n\
         pub fn caller(h: Holder) {\n\
             café();\n\
             let _ = h.r#type;\n\
             let _ = h.plain;\n\
         }\n",
    )
    .expect("write the source");
    let scan = scan_analysis_at(temp.path());
    for item in ["café", "Holder.r#type", "Holder.plain"] {
        let key = ("src/analysis/mod.rs".to_string(), item.to_string());
        assert!(
            scan.items.contains(&key),
            "{item} must be part of the surface: {:?}",
            scan.items
        );
        assert!(
            !scan.consumer_less.contains(&key),
            "{item} is called or read by `caller`, so the scan must not report it \
             consumer-less: {:?}",
            scan.consumer_less
        );
    }
}

#[test]
fn the_scan_is_scoped_to_exactly_the_declared_roots() {
    let scan = scan_analysis();
    let declared: BTreeSet<&str> = SCANNED_ROOTS.iter().copied().collect();
    assert_eq!(
        declared.len(),
        SCANNED_ROOTS.len(),
        "SCANNED_ROOTS must not carry duplicate roots"
    );
    let scanned: BTreeSet<&str> = scan.roots.iter().map(String::as_str).collect();
    assert_eq!(
        scanned, declared,
        "the scan must cover exactly SCANNED_ROOTS: a root that stopped \
         matching would shrink the surface silently, and adding one widens \
         SCANNED_ITEMS, whose pin must be re-measured in the same change"
    );
}

#[test]
fn the_scan_ignores_paths_outside_the_declared_roots() {
    assert_eq!(
        scanned_root("src/analysis/query.rs"),
        Some("analysis"),
        "a path under a declared root belongs to the scan"
    );
    for outside in [
        "src/base_db/lib.rs",
        "src/features/navigation/tokens.rs",
        "src/project/discover.rs",
        "src/resolution/sdk.rs",
        "src/server/dispatch.rs",
        "src/syntax/member_head.rs",
        "src/text/backing.rs",
    ] {
        assert_eq!(
            scanned_root(outside),
            None,
            "{outside} is outside SCANNED_ROOTS, so its public items must not \
             change SCANNED_ITEMS"
        );
    }
    // A root is a whole directory component, not a name prefix.
    assert_eq!(
        scanned_root("src/analysis_helpers.rs"),
        None,
        "only `src/<root>/...` matches, not a sibling whose name starts with a root"
    );
    assert_eq!(
        scanned_root("src/analysis_extra/mod.rs"),
        None,
        "only an exact root directory matches"
    );
}

#[test]
fn every_consumer_less_analysis_item_is_ledgered() {
    let scan = scan_analysis();
    let detected: BTreeSet<(String, String)> = scan.consumer_less.iter().cloned().collect();
    let ledgered: BTreeSet<(String, String)> = LEDGER
        .iter()
        .map(|entry| (entry.path.to_string(), entry.item.to_string()))
        .collect();

    let unledgered: Vec<&(String, String)> = detected.difference(&ledgered).collect();
    assert!(
        unledgered.is_empty(),
        "these src/analysis items have no production consumer and no ledger entry: {unledgered:?}\n\
         add an Entry with a reason, and raise LEDGER_LEN"
    );
    let stale: Vec<&(String, String)> = ledgered.difference(&detected).collect();
    assert!(
        stale.is_empty(),
        "these ledger entries are no longer consumer-less (they gained a production consumer, or moved): {stale:?}\n\
         remove the entry and lower LEDGER_LEN"
    );
    assert_eq!(
        ledgered.len(),
        LEDGER_LEN,
        "the ledger must not carry duplicate entries"
    );
}

#[test]
fn every_ledger_entry_names_a_real_analysis_item() {
    let scan = scan_analysis();
    let known: BTreeSet<(String, String)> = scan.items.iter().cloned().collect();
    for entry in LEDGER.iter().chain(AUDITED).chain(DETECTOR_BLIND) {
        assert!(
            known.contains(&(entry.path.to_string(), entry.item.to_string())),
            "{}:{} is not a pub item of src/analysis (renamed or removed?), so this entry is stale",
            entry.path,
            entry.item
        );
        assert!(
            !entry.reason.is_empty(),
            "{}:{} must carry a reason",
            entry.path,
            entry.item
        );
        assert!(
            entry.path.starts_with("src/analysis/") && entry.path.ends_with(".rs"),
            "{}: the ledger is scoped to src/analysis/**",
            entry.path
        );
    }
}

#[test]
fn the_audited_and_blind_items_stay_out_of_the_ledger() {
    let scan = scan_analysis();
    let detected: BTreeSet<(String, String)> = scan.consumer_less.iter().cloned().collect();
    for entry in AUDITED.iter().chain(DETECTOR_BLIND) {
        assert!(
            !detected.contains(&(entry.path.to_string(), entry.item.to_string())),
            "{}:{} is detectable now — move it from {} into LEDGER (or record its consumer)",
            entry.path,
            entry.item,
            if AUDITED.iter().any(|a| std::ptr::eq(a, entry)) {
                "AUDITED"
            } else {
                "DETECTOR_BLIND"
            }
        );
    }
    // The audited entries must genuinely have a production reference: that is
    // the claim their reason makes.
    for entry in AUDITED {
        let references = scan.references_to(entry.path, entry.item);
        assert!(
            !references.is_empty(),
            "{}:{} is recorded as having a production consumer, but the scan finds none",
            entry.path,
            entry.item
        );
    }
}

// ----------------------------------------------------------------- the scan

/// What the scan found: the whole public surface, the consumer-less subset, the
/// reference sites per file, and the declared roots it actually read.
struct Scan {
    items: BTreeSet<(String, String)>,
    consumer_less: BTreeSet<(String, String)>,
    sites: BTreeMap<(String, String), BTreeMap<String, Vec<usize>>>,
    /// The [`SCANNED_ROOTS`] entries that contributed at least one source file.
    roots: BTreeSet<String>,
}

impl Scan {
    /// The files (relative to the crate root) with a reference to `item` of
    /// `path`, excluding the item's own definition line.
    fn references_to(&self, path: &str, item: &str) -> Vec<String> {
        let name = item.rsplit('.').next().unwrap_or(item);
        let Some(sites) = self.sites.get(&(path.to_string(), name.to_string())) else {
            return Vec::new();
        };
        let definition_line = self
            .sites
            .get(&def_key(path))
            .and_then(|sites| sites.get(name))
            .and_then(|lines| lines.first().copied());
        sites
            .iter()
            .filter(|(file, lines)| {
                if **file != path {
                    return true;
                }
                // The defining file counts only through uses other than the
                // definition line itself.
                lines.iter().any(|line| Some(*line) != definition_line)
            })
            .map(|(file, _)| file.clone())
            .collect()
    }
}

/// Scan `src/<root>/**` for each [`SCANNED_ROOTS`] root, referencing the whole
/// `src/**` tree, as described in the module docs.
///
/// The result is memoized per crate root: the gates in this binary
/// ask for the same tree, so the scan runs once and every later caller receives
/// the same [`Arc`]. The memo is keyed by the exact normalized texts it was
/// built from — [`source_code`] returns the same [`Arc`] while a file is
/// unchanged and a different one when it is not — so a changed, added or
/// removed file recomputes the scan instead of serving a stale answer.
fn scan_analysis() -> Arc<Scan> {
    scan_analysis_at(&PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

/// The scan of `root`'s `src/**`, shared inside this process by crate root.
fn scan_analysis_at(root: &Path) -> Arc<Scan> {
    let mut sources = Vec::new();
    collect_rust_files(&root.join("src"), &mut sources);
    sources.sort();
    let texts = source_texts(&sources);
    let mut scans = scans().lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some((cached, scan)) = scans.get(root)
        && cached.len() == texts.len()
        && cached
            .iter()
            .zip(&texts)
            .all(|(cached, text)| Arc::ptr_eq(cached, text))
    {
        return Arc::clone(scan);
    }
    let scan = Arc::new(scan_texts(root, &sources, &texts));
    scans.insert(root.to_path_buf(), (texts, Arc::clone(&scan)));
    scan
}

/// The scan without the memo, for the test that pins the shared answer to a
/// fresh computation.
fn scan_analysis_fresh() -> Scan {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut sources = Vec::new();
    collect_rust_files(&root.join("src"), &mut sources);
    sources.sort();
    let texts = source_texts(&sources);
    scan_texts(&root, &sources, &texts)
}

/// The memo: per crate root, the texts the scan read and the scan they made.
type ScanMemo = BTreeMap<PathBuf, (Vec<Arc<SourceCode>>, Arc<Scan>)>;

fn scans() -> &'static Mutex<ScanMemo> {
    static SCANS: OnceLock<Mutex<ScanMemo>> = OnceLock::new();
    SCANS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// The normalized text of every source, through the process-wide file cache.
fn source_texts(sources: &[PathBuf]) -> Vec<Arc<SourceCode>> {
    sources
        .iter()
        .map(|path| source_code(path).expect("a readable source file"))
        .collect()
}

fn scan_texts(root: &Path, sources: &[PathBuf], texts: &[Arc<SourceCode>]) -> Scan {
    let mut code: BTreeMap<String, String> = BTreeMap::new();
    for (path, text) in sources.iter().zip(texts) {
        let relative = path
            .strip_prefix(root)
            .expect("a path under the crate root")
            .to_string_lossy()
            .replace('\\', "/");
        code.insert(relative, text.code().to_string());
    }

    let mut items = BTreeSet::new();
    let mut definitions: BTreeMap<String, BTreeMap<String, Vec<usize>>> = BTreeMap::new();
    let mut indexed: BTreeSet<String> = BTreeSet::new();
    let mut line_scanned: BTreeSet<String> = BTreeSet::new();
    let mut roots = BTreeSet::new();
    for (path, text) in &code {
        let Some(root) = scanned_root(path) else {
            continue;
        };
        roots.insert(root.to_string());
        for (line, item) in pub_items(text) {
            items.insert((path.clone(), item.clone()));
            let name = item.rsplit('.').next().unwrap_or(&item).to_string();
            if indexed_name(&name) {
                indexed.insert(name.clone());
            } else {
                line_scanned.insert(name.clone());
            }
            definitions
                .entry(path.clone())
                .or_default()
                .entry(name)
                .or_default()
                .push(line);
        }
    }

    // One pass over the whole tree collects every reference site, instead of
    // re-reading every line once per item. For a name spelled
    // entirely in identifier bytes, a line names it exactly when one of the
    // line's maximal ASCII identifier runs equals it; `indexed_name` decides
    // that, and the names it rejects fall back below to the old line predicate.
    //
    // The key is the **`(path, name)` pair**, not the bare name: two items of
    // one file can share a leaf name (an inherent method and the free function
    // beside it, or a method added to a type that already had one), and a
    // name-keyed map would let the later one's sites overwrite the earlier
    // one's — reporting a consumer-less item as consumed, which is the
    // direction that makes this test vacuous rather than red.
    let mut occurrences: BTreeMap<String, BTreeMap<String, Vec<usize>>> = BTreeMap::new();
    for (other, other_text) in &code {
        for (index, line) in other_text.lines().enumerate() {
            let number = index + 1;
            for name in identifier_runs(line) {
                if !indexed.contains(name) {
                    continue;
                }
                let lines = occurrences
                    .entry(name.to_string())
                    .or_default()
                    .entry(other.clone())
                    .or_default();
                // A line that names the same identifier twice is one site.
                if lines.last().copied() != Some(number) {
                    lines.push(number);
                }
            }
        }
    }
    // `pub_items` also emits names the byte index cannot spell: a Unicode
    // identifier (`café`) and an `r#`-prefixed struct field (`r#type`). The
    // index would answer `false` for both and report an item with a real
    // consumer as consumer-less, so they keep the per-line predicate the scan
    // used before. The current corpus has none, which is exactly why the
    // fallback is exercised by `the_scan_sees_unicode_and_raw_identifier_items_as_consumed`
    // rather than by the pinned counts.
    for name in &line_scanned {
        occurrences.insert(name.clone(), matching_lines(&code, name));
    }

    let mut sites: BTreeMap<(String, String), BTreeMap<String, Vec<usize>>> = BTreeMap::new();
    for (path, file_names) in &definitions {
        for (name, lines) in file_names {
            sites
                .entry(def_key(path))
                .or_default()
                .insert(name.clone(), lines.clone());
        }
    }
    for (path, item) in &items {
        let name = item.rsplit('.').next().unwrap_or(item);
        let found = occurrences.get(name).cloned().unwrap_or_default();
        sites.insert((path.clone(), name.to_string()), found);
    }
    let mut consumer_less = BTreeSet::new();
    for (path, item) in &items {
        let name = item.rsplit('.').next().unwrap_or(item);
        let definition = sites
            .get(&def_key(path))
            .and_then(|sites| sites.get(name))
            .and_then(|lines| lines.first().copied());
        let referenced = sites
            .get(&(path.clone(), name.to_string()))
            .is_some_and(|found| {
                found.iter().any(|(file, lines)| {
                    if file != path {
                        return true;
                    }
                    lines.iter().any(|line| Some(*line) != definition)
                })
            });
        if !referenced {
            consumer_less.insert((path.clone(), item.clone()));
        }
    }
    Scan {
        items,
        consumer_less,
        sites,
        roots,
    }
}

/// The maximal runs of ASCII identifier bytes in `line`, in order.
///
/// `is_ident_byte` is the boundary test [`contains_word`] used, so comparing a
/// run with a name has exactly the whole-word semantics the line scan had.
fn identifier_runs(line: &str) -> impl Iterator<Item = &str> + '_ {
    let bytes = line.as_bytes();
    let mut index = 0usize;
    std::iter::from_fn(move || {
        while index < bytes.len() && !is_ident_byte(bytes[index]) {
            index += 1;
        }
        if index == bytes.len() {
            return None;
        }
        let start = index;
        while index < bytes.len() && is_ident_byte(bytes[index]) {
            index += 1;
        }
        Some(&line[start..index])
    })
}

/// Whether the ASCII identifier-run index can answer for `name`.
///
/// `pub_items` does not only emit ASCII identifiers: a Unicode identifier
/// (`café`, because the name split uses `char::is_alphanumeric`) and an
/// `r#`-prefixed struct field (`r#type`, because the field name is taken up to
/// `:`/`,` and `#` is not an identifier byte) are legal. A run can never equal
/// either, so [`indexed_name`] sends them to [`contains_word`] instead; using
/// the index for them would report a consumed item as consumer-less.
fn indexed_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(is_ident_byte)
}

/// The files and line numbers whose text contains `name` as a whole word.
///
/// This is the reference-site answer the scan gave before, kept for
/// the names [`indexed_name`] rejects.
fn matching_lines(code: &BTreeMap<String, String>, name: &str) -> BTreeMap<String, Vec<usize>> {
    let mut found = BTreeMap::new();
    for (other, other_text) in code {
        let lines: Vec<usize> = other_text
            .lines()
            .enumerate()
            .filter(|(_, text)| contains_word(text, name))
            .map(|(index, _)| index + 1)
            .collect();
        if !lines.is_empty() {
            found.insert(other.clone(), lines);
        }
    }
    found
}

/// The [`SCANNED_ROOTS`] entry a crate-relative source path belongs to: the
/// first directory under `src/`. A whole directory component must match, so
/// `src/analysis_extra/` is not part of the `analysis` root.
fn scanned_root(path: &str) -> Option<&'static str> {
    let rest = path.strip_prefix("src/")?;
    let (root, _) = rest.split_once('/')?;
    SCANNED_ROOTS
        .iter()
        .copied()
        .find(|scanned| *scanned == root)
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .expect("a readable directory")
        .map(|entry| entry.expect("a readable entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

/// The `sites` key under which one file's own definition lines live.
fn def_key(path: &str) -> (String, String) {
    (path.to_string(), "#def".to_string())
}

/// The `(definition line, item)` pairs of a source file's `pub` surface.
fn pub_items(text: &str) -> Vec<(usize, String)> {
    const KEYWORDS: [&str; 8] = [
        "fn", "struct", "enum", "trait", "type", "const", "static", "mod",
    ];
    let mut items = Vec::new();
    let mut depth = 0i32;
    let mut current_struct: Option<(String, i32)> = None;
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let opens = line.matches('{').count() as i32;
        let closes = line.matches('}').count() as i32;
        let trimmed = line.trim_start();
        let rest = trimmed
            .strip_prefix("pub(crate) ")
            .or_else(|| trimmed.strip_prefix("pub "));
        let mut matched = false;
        if let Some(rest) = rest {
            let mut tokens: Vec<&str> = rest.split_whitespace().collect();
            if tokens
                .first()
                .is_some_and(|token| matches!(*token, "const" | "unsafe"))
                && tokens.get(1).is_some_and(|token| KEYWORDS.contains(token))
            {
                tokens.remove(0);
            }
            let (keyword, name) = match tokens.as_slice() {
                [keyword, name, ..] if KEYWORDS.contains(keyword) => (*keyword, *name),
                _ => ("", ""),
            };
            let name = name
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                .unwrap_or_default();
            if !name.is_empty() {
                items.push((number, name.to_string()));
                if keyword == "struct" {
                    current_struct = Some((name.to_string(), depth + opens));
                }
                matched = true;
            }
        }
        if !matched
            && let Some(rest) = trimmed.strip_prefix("pub ")
            && let Some((name, _)) = rest.split_once([':', ','])
            && !name.trim().is_empty()
            && !name.contains(' ')
            && let Some((owner, open_depth)) = &current_struct
            && depth >= *open_depth
        {
            items.push((number, format!("{owner}.{}", name.trim())));
        }
        depth += opens - closes;
        if let Some((_, open_depth)) = &current_struct
            && depth < *open_depth
        {
            current_struct = None;
        }
    }
    items
}

/// Whether `text` contains `word` as a whole word (identifier boundaries).
///
/// Retries advance one **character** at a time, not one byte: `at` is a match
/// start and therefore a char boundary, but `at + 1` may fall inside a
/// multibyte character (`("xé", "é")`), and slicing there panicked. Every
/// match of `word` starts on a char boundary, so skipping the whole first
/// character skips only positions that could not have matched anyway; for an
/// ASCII name this is byte-for-byte the old retry.
fn contains_word(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let needle = word.as_bytes();
    let mut start = 0;
    while let Some(found) = text[start..].find(word) {
        let at = start + found;
        let before_ok = at == 0 || !is_ident_byte(bytes[at - 1]);
        let end = at + needle.len();
        let after_ok = end >= bytes.len() || !is_ident_byte(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        start = at + text[at..].chars().next().map_or(1, char::len_utf8);
        if start >= text.len() {
            break;
        }
    }
    false
}

const fn is_ident_byte(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphanumeric()
}

/// `contains_word` answers `bool` for every input; it used to panic when a
/// multibyte name first occurred just after an identifier byte, because the
/// retry advanced one *byte* into the character it had just rejected.
///
/// The expected values are the whole-word semantics, not merely "did not
/// panic": `("xéx", "é")` has identifier bytes on both sides, so it must stay
/// `false` instead of being widened to `true` to dodge the slice panic.
#[test]
fn the_word_predicate_advances_by_characters_and_never_panics() {
    let cases: &[(&str, &str, bool)] = &[
        // The five shapes named in. `" xé "` is not the
        // whitespace case: its `é` sits immediately after `x`, an identifier
        // byte, so the whole-word answer is `false` (the true whitespace
        // shape is `" é "`; the issue's `" xé "` label said otherwise).
        ("xé", "é", false),
        ("é", "é", true),
        ("xéx", "é", false),
        (" xé ", "é", false),
        (" é ", "é", true),
        ("xé", "xé", true),
        // More multibyte boundaries: the retry must stop on the next
        // character start, not inside the rejected match.
        ("xéé", "é", true),
        ("éx", "é", false),
        ("é_", "é", false),
        ("_é", "é", false),
        ("é é", "é", true),
        ("éé", "é", true),
        (" αβ ", "αβ", true),
        ("xαβy", "αβ", false),
        // A multibyte character in the middle of the name, not only at its
        // start or end.
        ("aéa", "aéa", true),
        ("x aéa y", "aéa", true),
        ("xaéa", "aéa", false),
        // Empty and over-long inputs stay answers, not panics.
        ("", "é", false),
        ("é", "", false),
        ("é", "éé", false),
        // ASCII behaviour is the whole-word predicate the scan had before.
        ("one two one_two", "one", true),
        ("one_two", "one", false),
        ("_one", "one", false),
        ("one_", "one", false),
        ("xone", "one", false),
        ("one!", "one", true),
        ("1one", "one", false),
        ("one1", "one", false),
        ("a one b", "one", true),
        ("one", "one", true),
        ("", "one", false),
        ("one", "", false),
        ("one", "one_two", false),
    ];
    for &(text, word, expected) in cases {
        assert_eq!(
            contains_word(text, word),
            expected,
            "contains_word({text:?}, {word:?})"
        );
    }
}
