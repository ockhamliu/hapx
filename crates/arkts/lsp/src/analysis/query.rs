//! Query-level counters: how often each recomputable query in this crate
//! actually ran, and how often a memo answered for it
//! (`R2-QUERY-COUNTER-SEAM`).
//!
//! The counters are a **measurement seam**. No production decision reads a
//! counter, and recording one never changes an answer. The batch that
//! introduced them made one cost observable: a single-file re-diagnosis costs
//! 0.268 ms while a whole-project `Full` run costs 72 ms because every request
//! parses from text again.
//!
//! This module also owns the crate's one **cross-request parse cache**
//! ([`ParseCache`], roadmap `R2-QUERY-CACHE`), because a cached query and a
//! counted query are the same story: a hit is a query the cache answered, and
//! recording it as a hit is what makes the saving visible at the boundary that
//! owns the key. See [the parse cache](#the-parse-cache) below for the key,
//! the bound, the eviction policy and exactly what is and is not attributed.
//!
//! The derived kinds' key/value shape is here too ([`LoweredFile`], task
//! `R2-QUERY-KEY-VALUE-UNIFIED`): a derived query's key **points at the
//! upstream lowering it was computed from** — the `ItemTree`'s key is the parse
//! it lowered, held by identity, so a rebuilt upstream is a different key and a
//! missed revision bump cannot serve a stale lower. Since the memo
//! that files those values is **host-owned** and cross-request: see
//! [`crate::analysis::semantic_cache`].
//!
//! # Executions and hits
//!
//! The two numbers mean exactly this, everywhere in the crate:
//!
//! * an **execution** is that the underlying computation actually ran: text
//!   was parsed, a CST was lowered into an [`ItemTree`], an `ItemTree` was
//!   lowered into a `DefMap`, a `BodyMap` was lowered, or inference ran;
//! * a **hit** is that the same query for the same key was served *without*
//!   re-running that computation — by an in-request memo today, by a
//!   cross-request cache tomorrow.
//!
//! A call that cannot have been cached — a **fresh key**, a query no memo has
//! ever seen — is an execution, never a hit. Recording a hit is the business
//! of the code that owns the memo and knows the key was already covered; the
//! computation itself never records a hit, so a counter cannot claim a saving
//! that did not happen.
//!
//! A **failed** computation still counts as an execution when it started (an
//! unreadable module load, a file the parse config refuses), and a memo that
//! remembers that failure serves every later identical query as a hit: the
//! key was covered, and nothing ran again.
//!
//! # The kinds
//!
//! One variant per real recomputable query, each grounded in the code that
//! implements it:
//!
//! | Kind | Computation | Implementation |
//! | --- | --- | --- |
//! | [`Parse`](QueryKind::Parse) | text → syntax tree + errors | [`crate::syntax::parse_with_config`], called from the snapshot's parse entries: [`AnalysisSnapshot::parse_file`]/[`parse_uri`] (loading, path-keyed, may read through the provider) and [`AnalysisSnapshot::parse_id`] (queries, `FileId`-keyed, published inputs only). `ModuleGraph`, the feature layer, `analysis::check::diagnostics`, `analysis::arkui::arkui_hir_in_file` and the `analysis::infer` snapshot façade all go through one of them |
//! | [`ItemTree`](QueryKind::ItemTree) | CST → ItemTree | [`crate::analysis::item_tree::ItemTree::lower`], reached in production only from the one lowering site ([`LoweredFile::lower_inner`]) |
//! | [`DefMap`](QueryKind::DefMap) | ItemTree → DefMap | [`crate::analysis::def_map::DefMap::lower`], same one site |
//! | [`Body`](QueryKind::Body) | parse output + the file's lowering → body map | [`crate::analysis::body::BodyMap::lower_from`] (the snapshot-less [`lower`](crate::analysis::body::BodyMap::lower) lowers the pair first, through the one site), memoized in the host-owned [`SemanticCache`](crate::analysis::semantic_cache::SemanticCache) since — the third stage of the same per-parse entry the lowering and binder use |
//! | [`Inference`](QueryKind::Inference) | one def's body → inference result | [`crate::analysis::infer::infer_def`] |
//! | [`ModuleGraphLoad`](QueryKind::ModuleGraphLoad) | path → loaded module, memoized per request and shared across requests while the path's parser and overlay identity stays the same | [`crate::analysis::module_graph::ModuleGraph::load`] |
//! | [`ModuleImports`](QueryKind::ModuleImports) | parse output → the file's import bindings alone (no ItemTree, DefMap, binder or scope), memoized per request | [`crate::analysis::module_graph::ModuleGraph::imports_of`] — the planner's read of one check target ([`crate::check::schedule::plan`]), and its only producer |
//! | [`AmbientSites`](QueryKind::AmbientSites) | one ambient name → its published declaration sites, resolved **by name** through the SDK model's own index and memoized per request | [`crate::analysis::module_graph::ModuleGraph::resolve_ambient`] and the entry points that share its per-name memo ([`resolve_ambient_group`](crate::analysis::module_graph::ModuleGraph::resolve_ambient_group), [`resolve_ambient_attribute`](crate::analysis::module_graph::ModuleGraph::resolve_ambient_attribute), [`ambient_names`](crate::analysis::module_graph::ModuleGraph::ambient_names)) |
//! | [`SemanticSummary`](QueryKind::SemanticSummary) | parse output + the file's lowering → the binder bundle a load carries (module scope, class-expression bodies, the namespace/label/brace indexes, the dynamic-import record) | `module_graph::build_binder_bundle`, reached in production only through [`AnalysisSnapshot::semantic_summary_of`](crate::analysis::snapshot::AnalysisSnapshot::semantic_summary_of) |
//! | [`SpecifierResolution`](QueryKind::SpecifierResolution) | importer path + specifier spelling → the ordered entry files, memoized for the revision | [`crate::analysis::module_graph::ModuleGraph::resolve_specifier_entries_from`], served across requests by the snapshot's resolution memo |
//! | [`ArkUiHir`](QueryKind::ArkUiHir) | one parse → the ArkUI component/decorator HIR | [`crate::analysis::arkui::ArkUiHir::lower`], reached through [`AnalysisSnapshot::arkui_hir_of`](crate::analysis::snapshot::AnalysisSnapshot::arkui_hir_of) |
//!
//! Nine kinds can record a hit today. [`Parse`](QueryKind::Parse) is served by
//! the [`ParseCache`] at the snapshot's parse entry point, and **only** there:
//! the counter observes the cache boundary, not every call to
//! [`crate::syntax::parse`]. A call site that parses directly therefore records
//! **neither an execution nor a hit** — it is invisible here — so a `Parse`
//! execution total is a floor on the whole-file parses a request performed,
//! not a census of them. Every feature query that holds a document URI must
//! take the entry;
//! the direct parses that remain are the snapshot-less test helper in
//! `features::navigation::type_syntax` and the non-source-buffer fallback in
//! the outline/folding features, neither of which has a parse key the cache
//! could hold. [`ModuleGraphLoad`](QueryKind::ModuleGraphLoad)
//! is served first by a
//! [`ModuleGraph`](crate::analysis::module_graph::ModuleGraph)'s per-request
//! memo and then by the host's view-scoped full-load cache.
//! [`ModuleImports`](QueryKind::ModuleImports) remains served by its own
//! per-request memo: a repeated ask for the same path is a hit, and the two
//! memos are separate because they answer with different values — a full
//! module load lowers an `ItemTree`, a `DefMap` and a scope, an imports-only
//! load lowers none of them. [`AmbientSites`](QueryKind::AmbientSites) is served by the graph's
//! per-name memo over the SDK model's index, so a repeated ask for the same
//! ambient name is a hit while an unrelated name stays an execution — the
//! counter that makes a single-name query's index access measurable at the
//! boundary that actually resolves the name.
//! [`SpecifierResolution`](QueryKind::SpecifierResolution) is served by the
//! snapshot's own memo: the module graph is per request, but a resolution is a
//! pure function of the frozen inputs, so a second request over the same
//! revision that asks the same importer/spelling pair is a hit instead of a
//! directory-probe sweep.
//! [`ItemTree`](QueryKind::ItemTree) and [`DefMap`](QueryKind::DefMap)
//! are served **together** by the host's semantic cache
//! ([`crate::analysis::semantic_cache::SemanticCache`]): one ask per file and parse
//! lowers the pair, and every later ask for that same parse — a second reader, a
//! second request, a **new snapshot of the same host** — is a hit of both kinds.
//! The binder half of the same summary is counted by
//! [`SemanticSummary`](QueryKind::SemanticSummary), which the same cache serves
//! as its own kind. [`Body`](QueryKind::Body) is the same cache entry's third
//! stage since: a new snapshot of unchanged inputs answers with the
//! body map it already built, and only an edited file's generation rebuilds
//! ( measurement recorded 255 hits / 1 rebuild after a body edit,
//! against 0 hits / 256 executions before). The remaining kind —
//! [`Inference`](QueryKind::Inference) — is still not memoized as a
//! result: an [`InferenceResult`](crate::analysis::infer::InferenceResult)'s
//! [`TyId`](crate::analysis::ty::TyId)s are meaningful only relative to the
//! query's interner, and a cross-interner reuse would fabricate type identity.
//! The check path can nevertheless avoid the work: the dependency-proven
//! type-stage cache answers before `infer_def` is called,
//! so a hit shows **zero** `Inference` executions and no `Inference` hit is
//! invented for a query nobody asked. The per-query count remains the
//! measurement; the follow-up is recorded with it.
//!
//! Because the two memoized layers live at **different** boundaries, a parse
//! hit and a semantic hit are independent facts, and the distinction is
//! observable: the [`ParseCache`] and the semantic cache are both host-owned and
//! outlive the snapshots that consult them, but they are keyed and budgeted
//! separately, so a host whose parse cache evicted an entry re-parses *and*
//! re-summarizes, and one whose parse cache still holds it serves both halves as
//! hits. regression tests pin exactly that over consecutive new
//! snapshots.
//!
//! [`ModuleImports`](QueryKind::ModuleImports) exists so the planner's cost is
//! *attributable*: a planning pass over `N` published targets must show `N`
//! `ModuleImports` executions and **zero** `ItemTree`, `DefMap` and
//! `ModuleGraphLoad` executions. That is what distinguishes "the planner read
//! only the import bindings" from "the planner lowered every target" (the
//! regression `R5-CHECK-PLANNING-LOAD-COST` measured) and from "the planner
//! read nothing at all".
//!
//! # Deliberately not kinds
//!
//! * **IO reads.** A read that reaches the [`LoaderIo`](crate::base_db::LoaderIo)
//!   provider is not a query execution: it is counted separately by
//!   [`AnalysisSnapshot::provider_reads`](crate::analysis::snapshot::AnalysisSnapshot::provider_reads)
//!   and [`ModuleGraph::seam_reads`](crate::analysis::module_graph::ModuleGraph::seam_reads).
//!   The two measurements are independent on purpose — a snapshot's read memo
//!   can serve a second request with no IO while every query in it is still
//!   recomputed.
//! * **The binder and the index passes** (`scope::bind_module`,
//!   `NamespaceIndex`, `LabelIndex`, `link_scopes`): they are part of the same
//!   per-file load bundle as the parse and would be cached or invalidated with
//!   it as one unit, so separate kinds would report numbers no future cache
//!   can move independently.
//! * **The checker walk and the annotation interner** (`ty::type_diagnostics`'
//!   per-def walk, `infer::type_ref_ty`): they are consumers of the lowered
//!   bodies, not separately keyed recomputations. `Inference` counts the
//!   [`infer_def`](crate::analysis::infer::infer_def) calls themselves.
//!
//! # What this seam cannot see
//!
//! A counter is only as good as its recording site, so the gaps are named
//! rather than left implicit:
//!
//! * **every parse reachable from a snapshot goes through a snapshot entry.**
//!   The feature layer (`features::{hover, highlight, resolver,
//!   signature_help, completion}`), `analysis::check::diagnostics`,
//!   `analysis::arkui::arkui_hir_in_file` and the `analysis::infer` snapshot
//!   façade all parse through an [`AnalysisSnapshot`](crate::analysis::snapshot::AnalysisSnapshot)
//!   entry, so their parses are attributed *and* cached, and no feature keeps
//!   an uncounted fallback parse of its own. Exactly two direct
//!   `parse_with_config` calls remain in production code, both named: the
//!   loader's import walk (which runs before the transaction that would
//!   publish the text it parsed, below) and the **snapshot-less kernel
//!   façade** `analysis::infer::expr_type_at`, which takes a source string and
//!   by construction belongs to no snapshot's counters.
//! * **the load path.** `analysis::loader` parses a file to find its import
//!   specifiers while a load walks the module closure, and a load runs outside
//!   any snapshot's query scope: its work is not attributable to a snapshot's
//!   counters, which are created with the snapshot the load produces. That
//!   parse is deliberately **not** cached either — it runs before the
//!   transaction that would publish the text it parsed, so keying it would
//!   require a key that does not exist yet.
//! * **the binder and the index passes**, as above.
//!
//! # The parse cache
//!
//! [`ParseCache`] is the crate's one cross-request cache: a bounded,
//! thread-safe, host-owned memo from a parse key to the parse it produced. It
//! is consulted at exactly one place, [`AnalysisSnapshot::parse_file`], and a
//! hit is recorded there with [`QueryCounters::record_hit`] and never as an
//! execution.
//!
//! ## The key
//!
//! [`ParseKey`] is the conjunction
//!
//! ```text
//! (path identity,
//!  input revision of that path,
//!  open-document file revision of that path,
//!  source-root identity,
//!  the full ParseConfig)
//! ```
//!
//! and the entry additionally retains the **exact text** it parsed, which a
//! lookup compares byte for byte. The revision components are the fast,
//! observably-cheap part of the identity (an edit moves the file revision, a
//! republished file moves the input revision) and the retained text is the
//! proof: a hit is only possible over text equal to the text the entry was
//! built from, so an answer can never come from a different text however the
//! revision counters move. The two revision components are both kept because
//! neither implies the other: a manifest edit can move a file's `ParseConfig`
//! while moving **zero** input revisions and **zero** file revisions (measured
//! in `tests/database/query_cache.rs` and `tests/database/query_counters.rs`), and an open
//! document's file revision can survive a reload after its `ParseConfig` has
//! moved. That is why the `ParseConfig` and the source-root identity are in
//! the key and not derived from it: `ParseConfig::api_level` is unobservable in
//! today's diagnostics, so a cache that dropped it would pass every other test
//! while answering from the wrong parse.
//!
//! ## The bound and the eviction policy
//!
//! The budget is an explicit **byte** budget (roadmap architecture §11.4: all
//! budgets are bytes, not entry counts), [`DEFAULT_PARSE_CACHE_BYTES`] by
//! default, and that constant's documentation derives its value from the
//! measured accounting rather than from taste. Each entry is charged its own
//! accounted size — the retained text, the walked green tree (nodes, child
//! arrays and token values), the walked `Module` outline, the syntax errors and
//! the key — plus a documented allocator margin; `examples/replay_bench.rs`
//! measures the walked accounting against the live-heap delta of the same
//! parse so the number is calibrated rather than asserted. An **incremental**
//! entry is charged its own full text plus every other text generation its
//! tree retains, once per distinct generation: the item generation `splice`
//! minted and any older full-text or item generation a reused subtree still
//! reads. That keeps the "what would dropping the entry release"
//! answer true on both paths; the ordinary whole-file path this bound is sized
//! on charges the one generation its tokens read.
//!
//! ### Two segments, because a sweep and a session are not one access pattern
//!
//! The batch-5 measurement (`R2-QUERY-CACHE-EVICTION-THRASH`) is why this
//! cache is not one LRU list. A single list cannot tell a project-wide sweep
//! from an interactive ask: every swept entry is inserted as *most* recently
//! used, so a sweep over `N` files evicts the working set the next request
//! needs. Measured on a six-target corpus, that was `Parse {6 executions,
//! 0 hits}` across planning *and* the check half; on a 400-file sweep it was a
//! post-sweep single-file ask that re-parsed the file already parsed. The
//! architecture already names the two classes this cache implements (§11.2
//! "完整 CST 默认只常驻打开文件和最近使用的关闭文件"; §11.4's budget table):
//!
//! * the **resident** class — open files, which §11.4 keeps *without*
//!   eviction, plus files whose reuse the session has already demonstrated;
//! * the **evictable** class — closed files' CST, §11.4's byte-budgeted LRU.
//!
//! So [`ParseCache`] holds two segments and admits each entry into one of them
//! ([`CacheTier`]):
//!
//! * [`CacheTier::Protected`] — the interactive class. A parse whose text is
//!   an **open document's overlay** is admitted here ([`AnalysisSnapshot`]
//!   decides that: the client's open set is the client's own statement of the
//!   working set), and a [`CacheTier::Probationary`] entry that is **hit** is
//!   promoted here — reuse is the cache's evidence that a closed file belongs
//!   to the working set too.
//! * [`CacheTier::Probationary`] — the speculative class: everything else,
//!   including every file a load, a planner or a checker reads while sweeping
//!   the project, and including entries inserted through the public
//!   [`ParseCache::insert`].
//!
//! Eviction is deterministic and ordered by segment, not by insertion:
//!
//! 1. the protected segment is capped at three quarters of the budget
//!    ([`PROTECTED_SHARE_DIVISOR`]), so the speculative class always has a
//!    quarter of the budget to work in and the interactive class stays bounded
//!    too; over the cap, the least recently used protected entry is **demoted**
//!    to the speculative segment — it stays resident and keeps answering, it
//!    just becomes evictable;
//! 2. while the resident bytes exceed the budget, the least recently used
//!    **probationary** entry is dropped first, and a protected entry is only
//!    dropped when no probationary entry is left.
//!
//! One retention is **not** the budget's business, because the entry can never
//! answer again: a new **open-document revision** of a `(path, config)` pair
//! supersedes the generation it replaced
//! ([`admit_or_resident`](ParseCache::admit_or_resident)). An edit or a reopen
//! mints a new `file_revision`, the predecessor lookup only ever wants the
//! newest parse of the pair, and the predecessor that edit needed was consumed
//! before the admission — so keeping the old generation would leave one pinned
//! CST per editor round until the byte budget binds (the recorded growth
//! `1051 -> 1101 -> 1151` of ). The published-input generation
//! (`file_revision: None`) is a different class whose key is stable across a
//! close, and it stays. Such a drop shrinks the accounts immediately and is
//! deliberately not counted as a budget eviction.
//!
//! Within a segment the order is strict LRU by a monotonically increasing use
//! tick, so the eviction order is a deterministic function of the access
//! sequence (unique ticks, no tie to break).
//!
//! Every operation above is index-backed: a path's entries live in
//! `by_path`, a source root's in `by_root`, and each segment keeps its entries
//! in tick order (`probationary`/`protected`), so the predecessor lookup and a
//! path invalidation visit only that path's entries, a source-root invalidation
//! only that root's, and picking (or demoting) one victim is one step of the
//! ordered segment rather than a walk of the whole cache. Dropping `k` entries
//! is therefore O(k log C) metadata work, not O(kC), and a lookup never queues
//! behind a whole-table sweep. The indexes are maintained by the same
//! ownership boundary that maintains the byte accounts: every insert, replace,
//! promotion, demotion, removal and clear updates the entry map, the reverse
//! indexes, the segment order and the accounts together. A bulk scan therefore churns
//! through the probationary segment — its own entries, in its own order — and
//! cannot displace what the session has already used, while a closed file with
//! no demonstrated reuse stays evictable exactly as §11.4 intends. The
//! protection is **bounded and budget-relative**: the protected segment may
//! hold at most three quarters of the budget, an entry over that share is
//! demoted (not dropped) before the budget loop runs, and a budget below
//! `4/3 · entry` therefore cannot keep a protected entry through a sweep — it
//! is demoted and the sweep's own insert evicts it. Losing it costs a
//! re-parse, never a different answer; the boundary is pinned by
//! `tests/database/query_cache_policy.rs`.
//!
//! [`AnalysisSnapshot`]: crate::analysis::snapshot::AnalysisSnapshot
//!
//! ## What caching may and may not do
//!
//! * **A hit returns the value the cache already computed; a miss computes it
//!   again from the snapshot's own stable inputs.** There is no approximation
//!   path: the cached value is a whole [`ParseOutput`], and a miss re-runs the
//!   same `parse_with_config` the caller would have run.
//! * **Eviction cannot change an answer.** Dropping an entry can only convert
//!   a hit into an execution, which recomputes the same value; no answer and
//!   no counter other than `Parse`'s two numbers depends on what is resident.
//! * **A negative (absent-file) result is not stored in this cache.** A path
//!   with no text records nothing (no execution, no hit) and inserts nothing:
//!   a cross-snapshot "not there" would freeze a disk state a *new* snapshot
//!   must be free to re-observe, since the snapshot read memo is created per
//!   snapshot precisely so that a miss is read again by the next one. The
//!   repeat probe inside one snapshot is memoized by that read memo, and
//!   `provider_reads()` reports it.
//! * **The cache is host-owned and per host.** Two `AnalysisHost`s share no
//!   entry even when they describe the same project (pinned in
//!   `tests/database/query_cache.rs`); the snapshots a host produces share its one
//!   cache, which is what makes a second request over the same frozen inputs
//!   a hit. `AnalysisHost::set_project`/`reload_project` clear it because
//!   source-root identities are only meaningful inside one project registry.
//! * **Invalidation is explicit where the revision counters would not move:**
//!   publishing or withdrawing a path's text, and moving a source root's
//!   configuration, drop exactly that path's or that root's entries
//!   ([`ParseCache::invalidate_path`], [`ParseCache::invalidate_source_root`]).
//!   This is a memory and hit-rate policy, not a correctness requirement — the
//!   key would already miss — and it can never *add* an answer.
//!
//! [`AnalysisSnapshot::parse_file`]: crate::analysis::snapshot::AnalysisSnapshot::parse_file
//! [`ParseOutput`]: crate::syntax::ParseOutput
//!
//! # Boundaries and residuals
//!
//! The query/loading boundary first, then the residuals that are measured and
//! **not** fixed here:
//!
//! * **`R2-QUERY-CACHE-CHECK-PATH` — closed.** `analysis::check::diagnostics`
//!   parses through [`AnalysisSnapshot::parse_id`], so a diagnostics request
//!   consults and seeds this cache like every other query (pinned: the second
//!   check request is `Parse {0, 1}` over the first's `{1, 0}`, with the two
//!   answers equal).
//! * **the query/loading boundary is what keeps a query IO-free.**
//!   [`AnalysisSnapshot::parse_id`] resolves text from **published inputs
//!   only** (open document, else frozen input) and has no provider fallback;
//!   [`AnalysisSnapshot::parse_file`]/[`parse_uri`] are the *loading* entries
//!   and may read through the snapshot's seam, which
//!   `provider_reads()` reports. A `FileId`-keyed query therefore cannot
//!   reach the filesystem by construction — the R1 invariant
//!   (`tests/database/query_counters.rs::an_unknown_file_id_records_no_query`,
//!   `tests/database/query_cache.rs::query_parses_never_read_the_provider`).
//! * **`R2-QUERY-CACHE-EVICTION-THRASH` (was P2) and
//!   `R2-QUERY-CACHE-DEFAULT-BUDGET` (was P3) — closed here as
//!   `R2-QUERY-CACHE-POLICY`.** Both were the same defect seen from two sides:
//!   one LRU list whose 32 MiB budget held about one measured file. The fix is
//!   the two segments and the re-derived budget documented above; its pins are
//!   `tests/database/query_cache_policy.rs`'s
//!   `a_bulk_scan_does_not_evict_the_interactive_working_set` (a scan over
//!   budget may not evict what was warm before it) and
//!   `the_default_budget_holds_the_measured_six_file_working_set`, and the
//!   measurement harness in the same file prints the counters for the 6-target
//!   and 400-file corpora at the default budget, at an entry-scale budget and
//!   with the cache off.
//!
//!   Measured on a generated 6-file corpus of 6003-line targets (170,318
//!   source bytes each — this is the six-file policy working-set denominator,
//!   **not** the 294,807-byte source total of the 256-file
//!   `pure_parse_corpus`; accounted at 14,878,980 bytes ≈ **87.4 B per source
//!   byte** before E1a, within 7% of the residual's ~82 B per source byte
//!   measured on the ~295 KB target; an entry's exact count moves by the
//!   length of the path its key charges), planning + check in path order,
//!   debug: base (32 MiB) `planning {6,0}`
//!   then `check {6,0}` with `len=2`, `resident_bytes≈29.76 MB`,
//!   `evictions=10`; with the default budget of this commit (256 MiB)
//!   `planning {6,0}` then `check {0,6}` with `len=6`,
//!   `resident_bytes≈89.27 MB`, `evictions=0` — the check half is served
//!   entirely by hits, which is the reuse the residual measured as zero.
//!
//!   The policy test has been re-measured at four points, always on the same
//!   170,318-byte target: **14,878,980 B / 87.4 B per source byte** before E1a,
//!   **13,422,570 B / 78.8** at E1a, **11,571,100 B / 67.9** after E1b
//!   and **10,757,440 B / 63.2** after E1c with /'s generation
//!   charge merged (this HEAD: `capacity_files=24`). At the current rate the
//!   default budget holds **24** such files (`256 MiB / 10,757,440 B = 24.95`,
//!   ≈ 4.1 MB of source); the E1b-era figures were **23** (integer 23, ≈ 3.9 MB),
//!   E1a's **20.0** by division (**integer capacity 19**, ≈ 3.2 MB) and pre-E1a
//!   **18.0** (integer 18, ≈ 3.1 MB). The denominator is the 170,318-byte
//!   policy target; dividing the current 256-file corpus total (10,290,692 B)
//!   by its 294,807 bytes gives 34.91 (the E1a-era 45.5 is both a different
//!   denominator and a stale rate), which must not be quoted here. The `resident_bytes`/counter values in the
//!   paragraph above are the pre-E1a run and stay as the conservative
//!   baseline; the budget conclusion does not move. On a generated 400-file
//!   corpus (43,723,010 accounted bytes in total) base's default keeps only the
//!   306 entries that
//!   fit and the post-sweep ask for the open document is `{1 execution,
//!   0 hits}`; here all 400 entries are resident and the ask is `{0, 1}`.
//!   Under a four-entry budget (436,964 bytes) the same ask is `{1, 0}` at
//!   base and `{0, 1}` here: the sweep's own entries are what the four-entry
//!   budget evicts, because they are probationary and the warm open document
//!   is protected. Both runs' cache-off controls agree with each other
//!   (`planning {6,0}`/`check {6,0}`; `{1, 0}` on the sweep ask; 402
//!   evictions), which is the answer-equivalence half.
//!
//!   What the fix deliberately does **not** change: a sweep over an
//!   entry-scale budget is still a sweep. Files the session has not used are
//!   evictable (§11.4's closed-file class), so
//!   `tests/database/query_cache.rs::an_over_budget_sweep_thrashes_but_answers_identically`
//!   still measures zero hits for a second all-closed-file sweep — that is the
//!   class's contract, not a residual — and the answers stay byte-identical to
//!   a zero-budget run.
//! * **`R5-CHECK-PLANNING-LOAD-COST` (P1, closed by the imports-only load; not
//!   by this cache).** A `CheckSession` planning pass asks for each target
//!   exactly once (measured: one cache entry per target; a replay of the pass
//!   is all hits), so a *single* run has no repeat for this cache to serve, and
//!   the checker's wall clock was unchanged by it (6-file/36,000-line debug
//!   harness, same-machine A/B, reports byte-identical). The regression was
//!   that planning read each target with a **full module load** — parse,
//!   ItemTree, DefMap, binder — while the schedule reads nothing but the
//!   target's import specifiers. The fix is [`QueryKind::ModuleImports`]:
//!   [`crate::analysis::module_graph::ModuleGraph::imports_of`] parses through
//!   this cache's entry point and lowers the import clauses only, and
//!   [`crate::check::schedule::plan`] is its only caller. Planning's own
//!   counters are observable at the planning boundary through
//!   [`crate::check::CheckSession::planning_stat`]; the residual's measurement
//!   and its equivalence evidence live in `tests/checker/planning.rs`.
//!
//!   Whether that shared entry point serves the check half is this cache's
//!   business, and with this commit the answer is yes whenever the project's
//!   parses fit the budget — planning's inserts stay resident and the check
//!   half is `{0, N}` (measured, above). A *shorter* sequence used to measure
//!   the one hit the eviction order happened to leave resident
//!   (`{5 executions, 1 hit}` for a replay that asks the last-planned target
//!   first); with the working set resident that contingency is gone, and a
//!   project that still exceeds the budget falls back to the class rule: the
//!   open documents survive, the swept entries churn.
//!
//! # Contract
//!
//! * Counters are **advisory measurement state**. No production decision —
//!   resolution, diagnostics, navigation, the server — may read them; they
//!   only describe work that already happened.
//! * **Recording must not alter any answer.** `counted` returns its closure's
//!   value unchanged, and a recording call has no other effect.
//! * The **order** in which kinds are recorded, and the order of two records
//!   of one kind, is not part of any contract: a caller may only compare
//!   totals, and only as a measurement.
//! * Counters are per [`AnalysisSnapshot`](crate::analysis::snapshot::AnalysisSnapshot)
//!   (clone-shared, like every other part of a snapshot) and `Send + Sync`, so
//!   the snapshot stays shareable across threads. Recording uses relaxed
//!   atomic operations: a concurrent reader may observe a slightly stale
//!   value, which is harmless for advisory counters and keeps recording off
//!   any lock and out of any answer.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};

use crate::base_db::SourceRootId;
use crate::metrics::lifecycle::{LifecycleClass, LifecycleGuard};
use crate::syntax::ast::{FunctionSignature, Parameter, TypeParameter};
use crate::syntax::{
    Decorator, GreenElement, GreenNode, Item, Module, ParseConfig, ParseOutput, SyntaxError,
};
use crate::text::FileText;

/// One recomputable query of this crate; see the module documentation for the
/// computation each variant counts and where it is implemented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum QueryKind {
    /// Parse a file's text into a syntax tree (`syntax::parse_with_config`).
    Parse,
    /// Lower a parsed file's CST into an `ItemTree`.
    ItemTree,
    /// Lower an `ItemTree` into a `DefMap`.
    DefMap,
    /// Lower a parsed file into a `BodyMap` over the file's **shared**
    /// lowering: the `ItemTree`/`DefMap` pair is handed in
    /// ([`LoweredFile`]) rather than computed here, and it is counted as
    /// [`ItemTree`](QueryKind::ItemTree) and [`DefMap`](QueryKind::DefMap) at
    /// the boundary that owns its key, never by the body lowering.
    Body,
    /// Infer one def's body (`infer::infer_def`).
    Inference,
    /// The module-graph load of one path, memoized per request and shared
    /// across requests while the path's parser and overlay identity stays the
    /// same (`ModuleGraph::load`).
    ModuleGraphLoad,
    /// A file's import bindings alone, memoized per request
    /// (`ModuleGraph::imports_of`): the import clauses of the file's parse,
    /// without the ItemTree, DefMap, binder or scope a full load lowers.
    ///
    /// Appended last on purpose: a kind's [`index`](Self::index) is its
    /// position in [`ALL`](Self::ALL), so inserting a variant before an
    /// existing one would move the counters of every later kind.
    ModuleImports,
    /// The published ambient declaration sites of **one name**, resolved by
    /// name through the SDK model's own index and memoized per request
    /// (`ModuleGraph::resolve_ambient` and the entry points sharing its memo).
    ///
    /// Appended last for the same positional reason as
    /// [`ModuleImports`](Self::ModuleImports).
    AmbientSites,
    /// The **binder bundle** of one parse: the module scope, the class-expression
    /// bodies and the namespace/label/brace indexes a [`LoadedModule`] carries
    ///
    /// It is a kind of its own because it is a computation of its own: the
    /// lowering kinds above count the `ItemTree`/`DefMap` pair, and this one
    /// counts the binder half, which a host-owned
    /// [`SemanticCache`](crate::analysis::semantic_cache::SemanticCache) builds once
    /// per parse and every later snapshot reuses. Separating them is what makes
    /// "a hot parse hit is not automatically a hot semantic hit" measurable:
    /// before both halves were rebuilt for every new snapshot.
    ///
    /// Appended last for the same positional reason as
    /// [`ModuleImports`](Self::ModuleImports).
    ///
    /// [`LoadedModule`]: crate::analysis::module_graph::LoadedModule
    SemanticSummary,
    /// One module specifier resolution: importer path + spelling → the ordered
    /// entry files, cached for the revision rather than the request
    /// ([`crate::analysis::module_graph::ModuleGraph::resolve_specifier_entries_from`]).
    ///
    /// Appended last for the same positional reason as
    /// [`ModuleImports`](Self::ModuleImports).
    SpecifierResolution,
    /// One parse into the ArkUI component/decorator HIR.
    ///
    /// The HIR is request-local rather than a new cross-request cache. One
    /// diagnostic pipeline lowers it once and hands the same value to every
    /// ArkUI rule, so this counter makes duplicate lowering observable without
    /// retaining a project-sized body of derived data.
    ArkUiHir,
}

impl QueryKind {
    /// Every kind, in declaration order. Iterate this rather than listing the
    /// variants at a call site: a new kind must not be forgotten by a report.
    pub const ALL: [QueryKind; 11] = [
        QueryKind::Parse,
        QueryKind::ItemTree,
        QueryKind::DefMap,
        QueryKind::Body,
        QueryKind::Inference,
        QueryKind::ModuleGraphLoad,
        QueryKind::ModuleImports,
        QueryKind::AmbientSites,
        QueryKind::SemanticSummary,
        QueryKind::SpecifierResolution,
        QueryKind::ArkUiHir,
    ];

    /// How many kinds exist ([`ALL`](Self::ALL)'s length).
    pub const COUNT: usize = Self::ALL.len();

    /// This kind's stable index into the counter arrays.
    pub const fn index(self) -> usize {
        self as usize
    }

    /// This kind's stable name, for measurement reports and assertion
    /// messages.
    pub const fn name(self) -> &'static str {
        match self {
            QueryKind::Parse => "parse",
            QueryKind::ItemTree => "item_tree",
            QueryKind::DefMap => "def_map",
            QueryKind::Body => "body",
            QueryKind::Inference => "inference",
            QueryKind::ModuleGraphLoad => "module_graph_load",
            QueryKind::ModuleImports => "module_imports",
            QueryKind::AmbientSites => "ambient_sites",
            QueryKind::SemanticSummary => "semantic_summary",
            QueryKind::SpecifierResolution => "specifier_resolution",
            QueryKind::ArkUiHir => "arkui_hir",
        }
    }
}

/// One kind's counters: how often its computation ran, and how often a memo
/// answered for it instead. Advisory measurement state; see the module
/// documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct QueryStat {
    /// Times the computation actually ran.
    pub executions: usize,
    /// Times the same query for the same key was served without running it.
    pub hits: usize,
}

impl QueryStat {
    /// Both counters at zero.
    pub const ZERO: QueryStat = QueryStat {
        executions: 0,
        hits: 0,
    };

    /// A stat with the two counters spelled out.
    pub const fn new(executions: usize, hits: usize) -> QueryStat {
        QueryStat { executions, hits }
    }
}

/// The query counters of one snapshot: one execution counter and one hit
/// counter per [`QueryKind`], behind interior mutability so an immutable,
/// shared [`AnalysisSnapshot`](crate::analysis::snapshot::AnalysisSnapshot)
/// can record what its queries did.
///
/// `module_frame_builds` is deliberately **not** a [`QueryKind`]: it is not a
/// query of its own but one step of the inference work, and adding a kind
/// would move every later kind's positional counter (see
/// [`QueryKind::ModuleImports`]). It is a private field with an
/// analysis-internal accessor, so it is measurement state for the scale test
/// rather than a new public query surface.
#[derive(Debug)]
pub struct QueryCounters {
    executions: [AtomicUsize; QueryKind::COUNT],
    hits: [AtomicUsize; QueryKind::COUNT],
    /// Full-module loads answered by the host's path-scoped shell cache.
    /// This is distinct from [`hits`](Self::hits): a request-local memo and a
    /// cross-request cache hit both count as [`ModuleGraphLoad`](QueryKind::ModuleGraphLoad)
    /// hits, but only the latter avoids rebuilding the module shell.
    module_graph_cache_hits: AtomicUsize,
    /// How often the module frame was actually built (not served from the
    /// [`BodyMap`](crate::analysis::body::BodyMap) cache) by a counted
    /// inference entry. One pull over one `BodyMap` is expected to build it
    /// once, whatever the def count.
    module_frame_builds: AtomicUsize,
}

impl Default for QueryCounters {
    fn default() -> QueryCounters {
        QueryCounters::new()
    }
}

impl QueryCounters {
    /// All counters at zero.
    pub fn new() -> QueryCounters {
        QueryCounters {
            executions: std::array::from_fn(|_| AtomicUsize::new(0)),
            hits: std::array::from_fn(|_| AtomicUsize::new(0)),
            module_graph_cache_hits: AtomicUsize::new(0),
            module_frame_builds: AtomicUsize::new(0),
        }
    }

    /// Record that the module frame was built from scratch (one execution of
    /// the frame build, not one per def that asks for it).
    ///
    /// Analysis-internal on purpose: the counter is read by the crate's own
    /// scale test, and giving it a public accessor would add an item to the
    /// consumer-less surface `tests/architecture/api_ledger.rs` verifies
    pub(super) fn record_module_frame_build(&self) {
        self.module_frame_builds.fetch_add(1, Ordering::Relaxed);
    }

    /// How often the module frame was built from scratch.
    ///
    /// `cfg(test)` rather than a test-only public item: production never reads
    /// it, and the assertion beside the inference it measures is a crate-internal
    /// unit test.
    #[cfg(test)]
    pub(super) fn module_frame_builds(&self) -> usize {
        self.module_frame_builds.load(Ordering::Relaxed)
    }

    /// Record that `kind`'s computation actually ran (one execution).
    pub fn record_execution(&self, kind: QueryKind) {
        #[cfg(debug_assertions)]
        super::member_candidates::record_request_query(kind, false);
        self.executions[kind.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// Record that `kind`'s query for an already-covered key was served
    /// without running its computation (one hit).
    pub fn record_hit(&self, kind: QueryKind) {
        #[cfg(debug_assertions)]
        super::member_candidates::record_request_query(kind, true);
        self.hits[kind.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// Record one full-module load served by the host's path-scoped shell
    /// cache, separately from request-local [`ModuleGraphLoad`](QueryKind::ModuleGraphLoad)
    /// hits.
    pub fn record_module_graph_cache_hit(&self) {
        self.module_graph_cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one execution of `kind` and run `compute`, returning its value
    /// unchanged: the recording half of the seam, for the many computations
    /// that are not (yet) behind a memo.
    ///
    /// The execution is recorded before `compute` runs, so a computation that
    /// panics after starting still counts as started; see the module
    /// documentation for why that is the honest reading.
    pub fn counted<T>(&self, kind: QueryKind, compute: impl FnOnce() -> T) -> T {
        self.record_execution(kind);
        compute()
    }

    /// How often `kind`'s computation actually ran.
    pub fn executions(&self, kind: QueryKind) -> usize {
        self.executions[kind.index()].load(Ordering::Relaxed)
    }

    /// How often `kind`'s query was served without running its computation.
    pub fn hits(&self, kind: QueryKind) -> usize {
        self.hits[kind.index()].load(Ordering::Relaxed)
    }

    /// How often a request graph reused a module shell from the host cache.
    pub fn module_graph_cache_hits(&self) -> usize {
        self.module_graph_cache_hits.load(Ordering::Relaxed)
    }

    /// Both counters of `kind` as one [`Copy`] value, for reports and exact
    /// assertions.
    pub fn snapshot_of(&self, kind: QueryKind) -> QueryStat {
        QueryStat {
            executions: self.executions(kind),
            hits: self.hits(kind),
        }
    }

    /// Every kind's counters summed: how much of each happened in total.
    /// Only the totals are meaningful — which kind executed which time is a
    /// separate question ([`snapshot_of`](Self::snapshot_of)).
    pub fn total(&self) -> QueryStat {
        QueryKind::ALL
            .iter()
            .fold(QueryStat::ZERO, |mut sum, kind| {
                sum.executions += self.executions(*kind);
                sum.hits += self.hits(*kind);
                sum
            })
    }
}

// ----------------------------------------------------------- the parse cache

/// The identity of one cached parse: everything that can change a file's parse
/// without changing its text, plus the path that names it.
///
/// See the [module documentation](self#the-key) for why every component is
/// here. The value is deliberately **not** `FileId`: a `FileId` is meaningful
/// only inside one snapshot's VFS, while the cache outlives a snapshot, so the
/// key names the file the only way every snapshot agrees on — its path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ParseKey {
    /// The file's path, the stable identity every snapshot agrees on.
    pub path: PathBuf,
    /// The published input revision of that path, when a load published one.
    /// `None` for a path answered by the provider alone.
    pub input_revision: Option<u64>,
    /// The open document's revision, when the path is open. `None` for a
    /// closed file.
    pub file_revision: Option<u64>,
    /// The source root that owns the path, when the plan assigns one. Part of
    /// the key on its own because two roots can resolve to the same
    /// [`ParseConfig`] today and stop doing so tomorrow.
    pub source_root: Option<SourceRootId>,
    /// The **full** parser configuration: language mode, API level and the
    /// syntax feature set.
    pub config: ParseConfig,
}

/// One cached parse and the exact text it was produced from.
#[derive(Debug)]
pub struct ParsedFile {
    /// The parse: shared, immutable, never mutated after insertion.
    pub output: Arc<ParseOutput>,
    /// The **full input identity** this parse was produced under: the key the
    /// cross-request memo of derived semantic summaries is filed by, so a
    /// summary computed from this parse is stored and looked up under exactly
    /// the inputs that produced it.
    ///
    /// No lookup trusts the key alone: the memo compares the [`output`] above
    /// by identity as well, so a cache eviction that re-parses the same inputs
    /// into a new allocation can never hand out a summary built from the old
    /// one. The key is the map's address; the parse is its proof.
    ///
    /// [`output`]: Self::output
    pub key: Arc<ParseKey>,
    /// The text the parse was produced from, retained so a lookup can prove
    /// the text it is about to answer for is the text the entry holds.
    ///
    /// It is the **shared generation** the input published and the loaded
    /// module reads ([`crate::text::FileText`]), not a copy: an entry therefore
    /// holds no text allocation of its own, and compares byte for byte through
    /// the handle on every lookup.
    pub text: FileText,
    /// The lifecycle account of this cache unit.
    ///
    /// `ParsedFile` is never cloned by value, so the guard's final release
    /// fires exactly when the last `Arc<ParsedFile>` drops. The account is
    /// measurement state only and never participates in an answer.
    ///
    /// The field is never read: it exists so its `Drop` runs when the last
    /// owner releases the cache unit, which is precisely and only what a
    /// lifecycle account needs. The lint is a false positive here, so it is
    /// expected rather than silenced.
    #[expect(
        dead_code,
        reason = "the guard is never read; it is held for its Drop, which records the final release"
    )]
    lifecycle: Arc<LifecycleGuard>,
}

impl ParsedFile {
    /// A cache unit over `output` and the text generation it was produced from.
    ///
    /// The one production construction site is
    /// [`AnalysisSnapshot::parse_cached`](crate::analysis::snapshot::AnalysisSnapshot::parse_cached);
    /// tests and examples build entries through this constructor so no caller
    /// can forget the lifecycle account.
    ///
    /// The `key` is the **full input identity** the parse was produced under,
    /// which is what files the derived summary a later request reuses (issue
    /// A caller that builds a unit for measurement rather than for a
    /// snapshot's parse entry still states one: a key is an identity, and a
    /// fabricated measurement identity is honest as long as it is not shared
    /// with a real parse.
    ///
    /// [`AnalysisSnapshot::parse_cached`]: crate::analysis::snapshot::AnalysisSnapshot::parse_cached
    pub fn new(output: Arc<ParseOutput>, text: FileText, key: Arc<ParseKey>) -> ParsedFile {
        ParsedFile {
            output,
            key,
            text,
            lifecycle: LifecycleClass::ParsedFile.track(),
        }
    }
}

/// The default byte budget of [`ParseCache`].
///
/// # How this number is derived
///
/// It is sized from the measured accounting, not from taste. Two populations
/// are involved and their **denominators differ**, so both are named:
///
/// * the **policy-corpus target** is a 6003-line file of **170,318 source
///   bytes** (`tests/database/query_cache_policy.rs` builds six of them). Its
///   accounted size has been measured at four points, always on that same
///   denominator: **14,878,980 B (87.4 B per source byte)** before E1a,
///   **13,422,570 B (78.8)** at E1a, **11,571,100 B (67.9)** after E1b
///   and **10,757,440 B (63.2)** after E1c with /'s generation
///   charge merged into the same walk. The last is the value the current HEAD
///   measures (`source_bytes=170,318`, `bytes_per_source_byte=63.2`,
///   `capacity_files=24`); the earlier three are history, not current rates.
/// * the residual's **~295 KB target** (**294,807 source bytes**, the batch-5
///   shape) measured ~82 B per source byte, i.e. **24.0 MB per file**
///   (decimal MB, ≈ 22.9 MiB).
///
/// The measured working set the residual registers is the six-target
/// planning+check pass. On the policy corpus that is `6 × 14.88 MB ≈ 89.3 MB`
/// before E1a, `6 × 13.42 MB ≈ 80.5 MB` at E1a, `6 × 11.57 MB ≈ 69.4 MB` at
/// E1b, and `6 × 10.76 MB ≈ 64.5 MB` at E1c; at the ~295 KB shape it is
/// `6 × 24.0 MB ≈ 144 MB`. A default that
/// holds the larger pass with a quarter of the budget still free for the open
/// overlay is therefore at least `1.33 × 144 MB = 192 MB`, and the smallest
/// power-of-two MiB budget at or above that is **256 MiB**. At the **current
/// E1c** rate that budget holds ≈ **24** policy-corpus files
/// (`256 MiB / 10,757,440 B = 24.95`; 24 × 170,318 B ≈ 4.1 MB of source).
/// For comparison: the E1b rate divided to **23** files (integer capacity
/// **23**, ≈ 3.9 MB), the E1a rate to **20.0** files (integer capacity
/// **19**, ≈ 3.2 MB), the pre-E1a rate to **18.0** (integer 18, ≈ 3.1 MB),
/// and the 24.0 MB/file shape (decimal MB) to **11.18 ≈ 11**
/// (`256 MiB / 24.0 MB`); reading the same 24.0 as MiB gives
/// `256 / 24 = 10.67`, which is where the old "≈ 10" came from. The earlier
/// text claimed "≈ 10 files (≈ 1.7 MB)" by dividing the MiB budget by the
/// 24.0 MB/file shape and quoting the source size of ten 170,318-byte files,
/// mixing units and the two denominators; corrected the arithmetic and
/// pins the denominator with the rate. `tests/database/query_cache_policy.rs` pins the resulting
/// inequality (`capacity >= 6`) and the rate it rests on.
///
/// That is a *working-set* budget, not a whole-project one: the R5 real
/// project measured 1,304 source files / 5.2 MB, which at the current 63.2 B
/// per source byte (the same 170,318-byte policy-target rate) would be
/// ≈ 329 MB of CST, so architecture §11.2's "a whole many-thousand-file
/// project cannot stay resident" still holds and the two segments decide what
/// survives inside the bound. A host that wants a different point on that
/// curve replaces the cache
/// ([`AnalysisHost::with_parse_cache_budget`], [`ParseCache::new`]).
///
/// # A project that still exceeds it
///
/// Nothing degrades except the hit rate, and nothing about an answer moves:
/// a miss re-runs the same parse the caller would have run, so the cache stays
/// a memo. The class rule decides what is lost — open documents (and entries
/// the session has already hit) are evicted only when no speculative entry can
/// be, so an over-budget sweep churns through its own entries and the
/// interactive working set survives it **within the share cap**: protected
/// entries are capped at three quarters of the budget, an over-share entry is
/// demoted first, and a budget under `4/3 · entry` cannot hold one through a
/// sweep at all. `tests/database/query_cache_policy.rs` pins both halves — the boundary
/// and the demotion — and prints the counters.
///
/// [`AnalysisHost::with_parse_cache_budget`]: crate::analysis::host::AnalysisHost::with_parse_cache_budget
pub const DEFAULT_PARSE_CACHE_BYTES: usize = 256 * 1024 * 1024;

/// The protected segment's share of the budget, as a divisor: the segment is
/// capped at `budget - budget / PROTECTED_SHARE_DIVISOR` (three quarters,
/// rounded up), so the speculative class always keeps at least a quarter of
/// the budget to work in.
///
/// The exact fraction is a policy knob with two measured consequences, both
/// checked in `tests/database/query_cache_policy.rs`: it must be large enough that the
/// interactive working set (the open documents, plus whatever the session has
/// already hit) is not itself evicted by the cap while it fits the budget, and
/// small enough that an over-budget project still caches closed files. A
/// quarter reserved for the speculative class leaves both true for the
/// measured corpora; it is deliberately not `1/2`, which would make the
/// speculative half of a 256 MiB budget smaller than the six-target pass the
/// budget is sized for.
const PROTECTED_SHARE_DIVISOR: usize = 4;

/// Which segment of a [`ParseCache`] an entry was admitted into.
///
/// The two segments are the two classes architecture §11.2/§11.4 names — the
/// resident class (open files, and files whose reuse the session has
/// demonstrated) and the byte-budgeted LRU class (closed files' CST). An
/// entry's segment is a hit-rate decision, decided at admission and moved by
/// exactly two events: a **hit** promotes a probationary entry, and the
/// protected **share** of the budget demotes one when the interactive class
/// has grown past it (see [`ParseCache::admit`]). Nothing about an answer
/// depends on the segment, and no production decision reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheTier {
    /// The interactive class: admitted for an **open document's** parse, or
    /// promoted by a hit. Evicted only when no
    /// [`Probationary`](Self::Probationary) entry can be, and only above the
    /// protected share of the budget.
    Protected,
    /// The speculative class: every closed-file read that has not been reused
    /// (a load, a project-wide sweep, a checker's pass) is admitted here, and
    /// a protected entry the segment's share has outgrown is demoted here.
    /// This is the segment a bulk scan churns through, which is what keeps the
    /// scan from displacing the working set.
    Probationary,
}

/// The O(1) reading of a [`ParseCache`].
///
/// Every field is state the cache already keeps: the entry count and accounted
/// bytes are the eviction policy's own totals, the budget is the configured
/// constant, and hits and evictions are atomic counters. Reading this struct
/// cannot evict, admit, or answer anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseCacheStats {
    /// Resident entries.
    pub entries: usize,
    /// Accounted bytes of the resident entries (the owner's structural estimate,
    /// not an allocator measurement).
    pub accounted_bytes: usize,
    /// The configured byte budget.
    pub budget_bytes: usize,
    /// Lookups answered from a resident entry.
    pub hits: usize,
    /// Entries dropped to stay inside the budget.
    pub evictions: usize,
}

/// The segment split of a [`ParseCache`].
///
/// Reading it walks the resident entry map under the cache's existing lock, so
/// it is O(entries) and the metrics contract reads it only at the detailed
/// level and deeper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseCacheSegmentStats {
    /// Entries in the interactive [`CacheTier::Protected`] segment.
    pub protected_entries: usize,
    /// Accounted bytes of that segment.
    pub protected_bytes: usize,
    /// Entries in the speculative [`CacheTier::Probationary`] segment.
    pub probationary_entries: usize,
}

/// The strong-count totals of the handles one [`ParseCache`] holds (issue
///
/// A **reference count**, not an instance count: the same allocation may be
/// named by a cache entry, a semantic-cache entry and a request's stack, and
/// this sums every owner the walk can see through the cache's handles. Owners
/// of an instance the cache no longer holds are invisible here, so the figure
/// is a lower bound on the process's references to these allocations — never a
/// claim about every handle in the process. O(entries), no allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseCacheReferenceStats {
    /// Summed strong counts of the resident `Arc<ParsedFile>` handles.
    pub parsed_file_refs: usize,
    /// Summed strong counts of the resident `Arc<ParseOutput>` handles.
    pub parse_output_refs: usize,
}

/// The deduplicated CST population reachable from a [`ParseCache`]'s resident
/// parses.
///
/// The deep reading the contract performs only on an explicit `deep` request.
/// It walks every resident entry's green tree on an explicit heap stack and
/// deduplicates **node visits** by arena-slot identity: two entries whose parses
/// share a subtree (incremental reparse's structural reuse) count that subtree's
/// nodes once in [`distinct_nodes`](Self::distinct_nodes), so that field is a
/// population rather than a sum of per-entry walks.
///
/// [`estimated_bytes`](Self::estimated_bytes) is **not** deduplicated: it adds
/// each walked entry's own `GreenNode::retained_bytes()`, so an arena two
/// entries share is charged to both. That is the same convention the cache's
/// own `accounted_bytes` uses ("what would dropping this entry release"), and it
/// is the honest one for a byte figure: this walk can see arena identity, not
/// whether an arena would survive some other entry's drop. It is a structural
/// estimate with the cache's documented margin, never a heap reading, and it can
/// exceed the deduplicated population's cost exactly where entries share
/// storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseCacheCstStats {
    /// Resident entries whose parse this walk entered (after deduplicating two
    /// entries that hold the same `Arc<ParseOutput>`).
    pub walked_entries: usize,
    /// Node visits, counting a shared node once per parent that references it.
    /// This is the "logical" side of the deduplication.
    pub nodes_visited: usize,
    /// Distinct green nodes reachable from the walked parses, by arena-slot
    /// identity, roots included.
    pub distinct_nodes: usize,
    /// Node references observed, plus one per walked root: the logical edge
    /// count of the walked population. It is a reference count, not an
    /// allocation count: a node is one arena slot, and a shared subtree is
    /// referenced once per parent that names it.
    pub node_handles: usize,
    /// Summed child-list lengths over the distinct nodes: the number of stored
    /// 8-byte child references one walk of the population reaches. The
    /// references live in the arena's edge array, whose capacity the
    /// accounting charges separately, so this is the live quantity rather than
    /// a capacity.
    pub container_elements: usize,
    /// Token elements over the distinct nodes.
    pub tokens: usize,
    /// Structural byte estimate: one `retained_bytes()` per walked entry, with
    /// the same documented margin as the cache's own accounting. Not
    /// deduplicated — see the type docs.
    pub estimated_bytes: usize,
}

/// A bounded, thread-safe, host-owned cache from [`ParseKey`] to the parse it
/// produced.
///
/// See the [module documentation](self#the-parse-cache) for the key, the
/// bound, the two segments, the eviction policy, and what caching is allowed
/// to do. Nothing here is an answer: an entry is a memo of a pure function of
/// the snapshot's inputs, and dropping every entry changes only how much work
/// the next request does.
#[derive(Debug)]
pub struct ParseCache {
    budget_bytes: AtomicUsize,
    /// A retired owner can never be re-enabled by a snapshot that outlives its
    /// project slot.
    retired: AtomicBool,
    state: Mutex<CacheState>,
    evictions: AtomicUsize,
    /// Resident entries examined by a lookup, invalidation or eviction decision
    /// Measurement only, and deterministic: a direct lookup
    /// examines at most one entry, an indexed lookup only its own index
    /// bucket's entries, and a removal or demotion exactly the entry it acts
    /// on. The level-gated walk readers
    /// ([`segment_stats`](Self::segment_stats),
    /// [`reference_stats`](Self::reference_stats),
    /// [`cst_stats`](Self::cst_stats), [`holds_parse`](Self::holds_parse)) exist
    /// to walk and are *not* counted here. Nothing reads it outside
    /// measurement, so it cannot change an answer.
    visited: AtomicUsize,
    /// How often the state lock was found **held** when an operation asked for
    /// it. Measurement only: the uncontended path takes the lock
    /// without ever incrementing it.
    ///
    /// The count is **advisory and may slightly overcount a real block**: it is
    /// incremented when `try_lock` reports `WouldBlock`, and the operation then
    /// calls the blocking `lock()` — by which time the holder may already have
    /// released, so the wait was not necessarily a wait. It never undercounts a
    /// lock that was actually contended, and it cannot change an answer.
    lock_waits: AtomicUsize,
    /// Lookups answered from a resident entry. Measurement only, like
    /// [`evictions`](Self::evictions): it is incremented on the hit path of
    /// [`get`](Self::get) and read by the runtime metrics contract (issue
    /// Nothing consults it, so it cannot change what a lookup returns.
    hits: AtomicUsize,
}

impl Default for ParseCache {
    fn default() -> ParseCache {
        ParseCache::new(DEFAULT_PARSE_CACHE_BYTES)
    }
}

#[derive(Debug, Default)]
struct CacheState {
    /// The canonical entry map. Its key is the one `Arc<ParseKey>` allocation
    /// per resident entry, and the reverse indexes below **share that same
    /// `Arc`** in their rows, so an index row costs a refcount — not a second
    /// copy of the path and config.
    entries: HashMap<Arc<ParseKey>, Resident>,
    /// Reverse index: every resident key filed under one path — the
    /// predecessor lookup ([`ParseCache::most_recent_for`]) and
    /// [`ParseCache::invalidate_path`] visit only this bucket.
    ///
    /// The **map key** is a `PathBuf` cloned once per distinct path (the
    /// bucket's identity, matched exactly as the scans it replaces did); only
    /// the `HashSet`'s rows share the entry's `Arc<ParseKey>`. So the index
    /// does not copy a path per row, but it is not true that no path text is
    /// ever copied: each distinct path the cache holds costs one `PathBuf`
    /// here.
    by_path: HashMap<PathBuf, HashSet<Arc<ParseKey>>>,
    /// Reverse index: every resident key whose `source_root` is one root, for
    /// [`ParseCache::invalidate_source_root`].
    by_root: HashMap<SourceRootId, HashSet<Arc<ParseKey>>>,
    /// The [`CacheTier::Probationary`] segment in use-tick order: the first
    /// element is its least recently used entry, so the victim is one step
    /// rather than a scan.
    probationary: BTreeMap<u64, Arc<ParseKey>>,
    /// The [`CacheTier::Protected`] segment in use-tick order, same contract.
    protected_tier: BTreeMap<u64, Arc<ParseKey>>,
    bytes: usize,
    /// Accounted bytes of the [`CacheTier::Protected`] segment alone; the
    /// bound it is checked against is [`ParseCache::protected_cap`].
    protected_bytes: usize,
    /// Monotonic use tick: strictly increasing under the lock, so the least
    /// recently used entry is unique and eviction needs no tie-break.
    clock: u64,
}

#[derive(Debug)]
struct Resident {
    file: Arc<ParsedFile>,
    bytes: usize,
    used: u64,
    tier: CacheTier,
}

impl ParseCache {
    /// A cache bounded to `budget_bytes` accounted bytes. A budget of `0`
    /// caches nothing: every lookup misses and every insert is evicted
    /// immediately, which is what makes "cache on" versus "cache off" a
    /// byte-budget difference rather than a second code path.
    pub fn new(budget_bytes: usize) -> ParseCache {
        ParseCache {
            budget_bytes: AtomicUsize::new(budget_bytes),
            retired: AtomicBool::new(false),
            state: Mutex::new(CacheState::default()),
            evictions: AtomicUsize::new(0),
            hits: AtomicUsize::new(0),
            visited: AtomicUsize::new(0),
            lock_waits: AtomicUsize::new(0),
        }
    }

    /// [`DEFAULT_PARSE_CACHE_BYTES`].
    pub fn with_default_budget() -> ParseCache {
        ParseCache::default()
    }

    /// The configured byte budget.
    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes.load(Ordering::Relaxed)
    }

    /// Replace the retention budget and evict immediately if it shrank.
    ///
    /// A shared session may divide this partition differently as project
    /// slots appear or retire. Existing snapshots keep this same cache Arc, so
    /// lowering admission must reach them rather than leave the old ceiling
    /// resident.
    pub fn set_budget_bytes(&self, budget_bytes: usize) {
        let mut state = self.lock();
        if self.retired.load(Ordering::Acquire) {
            return;
        }
        self.budget_bytes.store(budget_bytes, Ordering::Relaxed);
        let evicted = self.enforce(&mut state);
        drop(state);
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
        }
    }

    /// Permanently disable this cache owner and release every resident entry.
    ///
    /// Retained snapshots keep the same cache allocation, so a late lookup or
    /// an old test-only budget setter from another thread must not revive it.
    pub(crate) fn retire(&self) {
        let mut state = self.lock();
        self.retired.store(true, Ordering::Release);
        self.budget_bytes.store(0, Ordering::Release);
        let evicted = self.enforce(&mut state);
        drop(state);
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
        }
    }

    /// Accounted bytes of every resident entry.
    ///
    /// **Documented limit:** the accounting walks the entry's
    /// `ParseKey`, `Resident`, retained text and parse output
    /// ([`accounted_bytes`](Self::accounted_bytes)'s walk), and it does **not**
    /// count the three auxiliary structures the index-backed cache adds — the
    /// `entries` map's own overhead, the `by_path`/`by_root` buckets (their
    /// `PathBuf` keys and the `Arc<ParseKey>` rows) and the two segment
    /// `BTreeMap`s. Those bytes are covered by the measured 25% allocator margin
    /// ([`ACCOUNTING_MARGIN_DIVISOR`]) for the repository's corpora, and
    /// `tests/query_cache.rs`'s accounting pin is unchanged by.
    /// Charging the index rows exactly would change the `resident_bytes`
    /// contract (and that pin), so it belongs in a separate issue.
    pub fn resident_bytes(&self) -> usize {
        self.lock().bytes
    }

    /// How many entries are resident.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Whether no entry is resident.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many entries have been evicted for the budget since this cache was
    /// created. Measurement only.
    pub fn evictions(&self) -> usize {
        self.evictions.load(Ordering::Relaxed)
    }

    /// How many lookups have been answered from a resident entry since this
    /// cache was created. Measurement only.
    ///
    /// Counted only where a value is actually returned, so a lookup that finds
    /// the key but whose retained text does not match the caller's text is a
    /// miss here as it is for the caller.
    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }

    /// Resident entries examined by a lookup, invalidation or eviction
    /// decision since this cache was created. Measurement only.
    ///
    /// The count is the cache's own work metric, for the scale report and for
    /// the complexity pins in `tests/performance/parse_cache_scale.rs`: an indexed
    /// predecessor lookup or path invalidation visits only that path's entries,
    /// a source-root invalidation only that root's, and dropping `k` entries
    /// visits exactly `k`. See the field's documentation for what is and is not
    /// counted.
    pub fn visited_entries(&self) -> usize {
        self.visited.load(Ordering::Relaxed)
    }

    /// How often the state lock was found held since this cache was created
    /// Measurement only.
    ///
    /// It is an **advisory contention signal, not an exact block count**: the
    /// counter is incremented when `try_lock` reports `WouldBlock` and the
    /// operation then waits on the blocking `lock()`, so a holder that releases
    /// in that window still counts here. It is used to compare configurations
    /// (workers, corpus sizes) under the same measurement, never as a
    /// correctness input or a precise wait duration.
    pub fn lock_waits(&self) -> usize {
        self.lock_waits.load(Ordering::Relaxed)
    }

    /// The O(1) half of the runtime metrics contract: entry count,
    /// accounted bytes, the byte budget, hits and evictions.
    ///
    /// Each field is already-accounted state: two `AtomicUsize` loads and — for
    /// the first three — one short lock on [`CacheState`], whose byte total and
    /// entry count the eviction policy maintains. The call performs no walk and
    /// no allocation, and its only lock is the cache's existing one. The
    /// per-segment counts, which do walk the entry map, are
    /// [`segment_stats`](Self::segment_stats) and are read only at the detailed
    /// level.
    pub fn stats(&self) -> ParseCacheStats {
        let state = self.lock();
        ParseCacheStats {
            entries: state.entries.len(),
            accounted_bytes: state.bytes,
            budget_bytes: self.budget_bytes(),
            hits: self.hits.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }

    /// The segment split of the resident entries: how many are in each tier and
    /// what the protected tier holds.
    ///
    /// All three fields are maintained by the policy: the counts are the
    /// lengths of the two segment orders and `protected_bytes` is the byte
    /// account, so this is an O(1) read under the cache's own lock with no walk
    /// and no allocation (; the counts used to walk the map, which is
    /// why the metrics contract still reads them only at the detailed level and
    /// deeper — the level is a sampling decision, not a cost one).
    ///
    /// The lock is held for the whole read, so the two counts and the byte
    /// figure describe one state of the map even though the caller may not
    /// compare them against the O(1) [`stats`](Self::stats) reading taken
    /// separately: a snapshot is a sequence of atomic reads, not a transaction
    /// (see [`crate::metrics::Consistency`]).
    pub fn segment_stats(&self) -> ParseCacheSegmentStats {
        let state = self.lock();
        ParseCacheSegmentStats {
            protected_entries: state.protected_tier.len(),
            protected_bytes: state.protected_bytes,
            probationary_entries: state.probationary.len(),
        }
    }

    /// Whether any entry is resident for `path`, whatever its revisions or
    /// config. Measurement only, for invalidation pins.
    pub fn holds_path(&self, path: &Path) -> bool {
        self.lock().by_path.contains_key(path)
    }

    /// The strong-count totals of the handles this cache holds.
    ///
    /// O(entries), no allocation, under the cache's own lock. The contract
    /// reads it only at the deep level: it is the "references" notion beside
    /// the entry count ("logical entries") and the lifecycle census
    /// ("underlying instances").
    pub fn reference_stats(&self) -> ParseCacheReferenceStats {
        let state = self.lock();
        let mut stats = ParseCacheReferenceStats {
            parsed_file_refs: 0,
            parse_output_refs: 0,
        };
        for entry in state.entries.values() {
            stats.parsed_file_refs += Arc::strong_count(&entry.file);
            stats.parse_output_refs += Arc::strong_count(&entry.file.output);
        }
        stats
    }

    /// The deduplicated CST population of the resident parses.
    ///
    /// **Deep only.** It walks every resident entry's green tree on an explicit
    /// heap stack, deduplicating nodes by allocation identity, and holds the
    /// cache's lock for the whole walk. It allocates two pointer sets (the
    /// walked outputs and the distinct nodes), which is exactly why no periodic
    /// level performs it: a `basic` or `detailed` sample reads owned counters
    /// only. It performs no query, admits nothing and changes no entry.
    ///
    /// A shared node is counted once in
    /// [`distinct_nodes`](ParseCacheCstStats::distinct_nodes) and once per
    /// referencing parent in [`nodes_visited`](ParseCacheCstStats::nodes_visited),
    /// so the two numbers together are the evidence that the walk does not
    /// double-count structural reuse. The walk is acyclic by construction: a
    /// green tree has no parent pointers.
    pub fn cst_stats(&self) -> ParseCacheCstStats {
        let state = self.lock();
        let mut walked_outputs: HashSet<*const ParseOutput> = HashSet::new();
        let mut distinct_nodes: HashSet<(usize, u32)> = HashSet::new();
        let mut stats = ParseCacheCstStats {
            walked_entries: 0,
            nodes_visited: 0,
            distinct_nodes: 0,
            node_handles: 0,
            container_elements: 0,
            tokens: 0,
            estimated_bytes: 0,
        };
        for entry in state.entries.values() {
            if !walked_outputs.insert(Arc::as_ptr(&entry.file.output)) {
                // Two keys can name one parse; the second entry must not
                // re-charge its tree.
                continue;
            }
            stats.walked_entries += 1;
            // The root handle is part of `ParseOutput`; one handle per walked
            // root is the owning parse's own reference.
            stats.nodes_visited += 1;
            stats.distinct_nodes += 1;
            stats.node_handles += 1;
            let root = entry.file.output.green.clone();
            // Charge the tree's storage once per walked parse: the arena list
            // and, per arena, the node, token and child arrays. The pre-arena
            // walk charged one child allocation per node; the layout no longer
            // has per-node allocations at all.
            stats.estimated_bytes += std::mem::size_of::<GreenNode>() + root.retained_bytes();
            let mut stack: Vec<GreenNode> = vec![root];
            while let Some(node) = stack.pop() {
                stats.container_elements += node.children().len();
                for child in node.children() {
                    match child {
                        GreenElement::Node(child) => {
                            stats.nodes_visited += 1;
                            stats.node_handles += 1;
                            if distinct_nodes.insert(child.identity()) {
                                stats.distinct_nodes += 1;
                                stack.push(child);
                            }
                        }
                        GreenElement::Token(_token) => {
                            stats.tokens += 1;
                            // A token owns no text: it stores a range bound to
                            // the generation it was cut from, and it is one
                            // record in its arena's token array, which the
                            // entry's `retained_bytes` charges through the
                            // arena walk above. Text generations are outside
                            // this census on purpose — it counts the
                            // deduplicated CST structure, not text — while the
                            // entry accounting charges every generation a parse
                            // retains, including the incremental path's item
                            // and reused older generations
                        }
                    }
                }
            }
        }
        stats.estimated_bytes += stats.estimated_bytes / ACCOUNTING_MARGIN_DIVISOR;
        stats
    }

    /// The most recently **used** parse this cache holds for `path` under
    /// `config`, whatever revisions that entry was admitted under.
    ///
    /// This is the predecessor an incremental reparse needs
    /// ([`crate::syntax::incremental`]): an edit moves the file's revision, so
    /// the parse the edit supersedes is under a *different* key, and a lookup by
    /// the new key can never name it. "Most recently used" is the entry a
    /// session has just been editing, which is the one an edit supersedes.
    ///
    /// It is a **hint**, never an answer: the caller must prove the entry's
    /// retained text is the text its edit was applied to, and a miss here (the
    /// entry was evicted, or was admitted under another config) only means the
    /// next parse is a whole-file one. `config` is part of the filter because
    /// two parses of one path under two configurations are not each other's
    /// predecessor.
    pub fn most_recent_for(&self, path: &Path, config: ParseConfig) -> Option<Arc<ParsedFile>> {
        let state = self.lock();
        let candidates = state.by_path.get(path)?;
        let mut best: Option<(&Arc<ParseKey>, &Resident)> = None;
        for key in candidates {
            let Some(entry) = state.entries.get(key) else {
                continue;
            };
            self.note_visits(1);
            if key.config != config {
                continue;
            }
            // Ticks are unique, so `>` and `max_by_key` agree; the index makes
            // the candidate set exactly this path's entries.
            if best.is_none_or(|(_, previous)| entry.used > previous.used) {
                best = Some((key, entry));
            }
        }
        best.map(|(_, entry)| entry.file.clone())
    }

    /// Accounted bytes of the [`CacheTier::Protected`] segment alone.
    /// Measurement only.
    pub fn protected_bytes(&self) -> usize {
        self.lock().protected_bytes
    }

    /// How many entries are in the [`CacheTier::Protected`] segment.
    /// Measurement only.
    pub fn protected_len(&self) -> usize {
        self.lock().protected_tier.len()
    }

    /// How many entries are in the [`CacheTier::Probationary`] segment.
    /// Measurement only.
    pub fn probationary_len(&self) -> usize {
        self.lock().probationary.len()
    }

    /// The byte cap of the [`CacheTier::Protected`] segment for this cache
    /// (see [`PROTECTED_SHARE_DIVISOR`]). Measurement only.
    pub fn protected_cap(&self) -> usize {
        Self::protected_cap_for(self.budget_bytes())
    }

    fn protected_cap_for(budget_bytes: usize) -> usize {
        budget_bytes - budget_bytes / PROTECTED_SHARE_DIVISOR
    }

    /// The cached parse for `key`, when one is resident **and** was produced
    /// from exactly `text`. A resident entry for the same key over different
    /// text is a miss: the text is the authority, the key is the fast path.
    ///
    /// A hit on a [`CacheTier::Probationary`] entry promotes it to
    /// [`CacheTier::Protected`]: reuse is the evidence that a closed file
    /// belongs to the working set, and the promotion is what makes the second
    /// ask of a file protect it from every later sweep. Promotion can push the
    /// protected segment over its cap, so it enforces the cap like an insert
    /// does.
    pub fn get(&self, key: &ParseKey, text: &str) -> Option<Arc<ParsedFile>> {
        let mut state = self.lock();
        let (stored_key, resident) = state.entries.get_key_value(key)?;
        self.note_visits(1);
        // The text is the authority; a resident entry over different text is a
        // miss and moves nothing (not even its tick), exactly as before.
        if resident.file.text.text() != text {
            return None;
        }
        let file = resident.file.clone();
        let stored_key = stored_key.clone();
        let old_used = resident.used;
        let old_tier = resident.tier;
        let bytes = resident.bytes;
        self.hits.fetch_add(1, Ordering::Relaxed);
        state.clock += 1;
        let used = state.clock;
        // The entry moves to the back of its segment's order (and to the
        // protected segment): the old row is dropped, the new one added. An
        // entry that was already protected moves no bytes.
        Self::tier_map_mut(&mut state, old_tier).remove(&old_used);
        if let Some(entry) = state.entries.get_mut(&stored_key) {
            entry.used = used;
            entry.tier = CacheTier::Protected;
        }
        Self::tier_map_mut(&mut state, CacheTier::Protected).insert(used, stored_key);
        if old_tier == CacheTier::Probationary {
            state.protected_bytes += bytes;
        }
        let evicted = self.enforce(&mut state);
        Self::assert_partitioned(&state);
        drop(state);
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
        }
        Some(file)
    }

    /// Insert (or replace) the parse for `key` in the
    /// [`CacheTier::Probationary`] segment and evict until both bounds hold.
    ///
    /// Probationary is the conservative admission: the entry is the first
    /// thing the next over-budget sweep evicts. [`admit`](Self::admit) is the
    /// entry point that says "this parse is the interactive working set".
    pub fn insert(&self, key: ParseKey, file: Arc<ParsedFile>) {
        self.admit(key, file, CacheTier::Probationary);
    }

    /// Insert (or replace) the parse for `key` into `tier` and evict until
    /// both bounds hold: the protected segment's share, then the total byte
    /// budget, probationary entries before protected ones (see the
    /// [module documentation](self#the-bound-and-the-eviction-policy)).
    ///
    /// `tier` is a hit-rate decision and can never change an answer: the entry
    /// is the same memo whichever segment holds it, and an eviction from
    /// either segment only makes the next ask recompute what a miss computes.
    ///
    /// This call **replaces** whatever entry the key held; it is the seeding and
    /// test entry point. The parse boundary uses
    /// [`admit_or_resident`](Self::admit_or_resident), which keeps one
    /// allocation per key under racing first asks.
    pub fn admit(&self, key: ParseKey, file: Arc<ParsedFile>, tier: CacheTier) {
        if self.budget_bytes() == 0 {
            return;
        }
        let key = Arc::new(key);
        let mut state = self.lock();
        if self.retired.load(Ordering::Acquire) || self.budget_bytes() == 0 {
            return;
        }
        let evicted = self.admit_locked(&mut state, &key, file, tier);
        drop(state);
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
        }
    }

    /// Admit `file` under `key`, or hand back the **resident** allocation when
    /// the cache already holds one for that key over the same text.
    ///
    /// This is the entry point the parse boundary uses, and the check and the
    /// insertion happen under **one** lock acquisition, so exactly one racer can
    /// win: several workers may miss [`get`](Self::get) together and each parse
    /// its own allocation, but the first one to arrive here is the one retained
    /// and every later racer is handed that same `Arc<ParsedFile>` back instead
    /// of installing a second allocation.
    ///
    /// That is what makes the caches above agree on one generation. The
    /// host-owned semantic cache is keyed on this parse by **identity** as well
    /// as by key ([`SemanticCache`](crate::analysis::semantic_cache::SemanticCache)),
    /// so if the duplicate parses of one get-then-insert race were each
    /// retained in turn, the loser's lowering could be filed last and the
    /// sequential ask after the race would re-lower the allocation the cache
    /// actually kept. One key names one allocation while it is resident, and
    /// every reader lowers that one.
    ///
    /// The text stays the authority, exactly as in [`get`](Self::get): an
    /// existing entry over **different** text is replaced rather than handed
    /// out, so a key that outlives its text cannot pin the stale one. The
    /// resident entry's recency is moved to now — it answered this ask — but its
    /// segment is left to the [`get`](Self::get) hit's promotion decision: an
    /// admission is not a lookup hit and must not fabricate one.
    ///
    /// # One overlay generation per `(path, config)`
    ///
    /// Admitting an entry that names an **open document** revision also drops
    /// every other resident open-document generation of the same `(path,
    /// config)` (['`superseded_overlays`](Self::superseded_overlays)). An edit
    /// or a reopen is a new `file_revision`, and the generation it replaced can
    /// never be asked for again: the predecessor lookup wants the *newest* parse
    /// of the pair, and an edit consumes that predecessor before this admission.
    /// Keeping it would leave one pinned CST per editor round, bounded only by
    /// the byte budget — exactly the growth measured
    /// (`1051 -> 1101 -> 1151` over three 50-round blocks of the shared 1k
    /// corpus). The published-input generation (`file_revision: None`) is a
    /// different class whose key is stable across a close, so it is left alone;
    /// superseded generations are not counted as budget
    /// [`evictions`](Self::evictions), which stay the budget's own signal. The
    /// doomed overlays are dropped **before** the admission's bound check, so
    /// the old and new generations are never charged together during
    /// enforcement (a transient double charge that could evict an unrelated
    /// entry the steady state fits).
    pub fn admit_or_resident(
        &self,
        key: ParseKey,
        file: Arc<ParsedFile>,
        tier: CacheTier,
    ) -> Arc<ParsedFile> {
        if self.budget_bytes() == 0 {
            return file;
        }
        let key = Arc::new(key);
        let mut state = self.lock();
        if self.retired.load(Ordering::Acquire) || self.budget_bytes() == 0 {
            return file;
        }
        let resident = state
            .entries
            .get(&key)
            .filter(|entry| entry.file.text.text() == file.text.text())
            .map(|entry| (entry.file.clone(), entry.used, entry.tier));
        if let Some((resident, old_used, entry_tier)) = resident {
            self.note_visits(1);
            state.clock += 1;
            let used = state.clock;
            Self::tier_map_mut(&mut state, entry_tier).remove(&old_used);
            if let Some(entry) = state.entries.get_mut(&key) {
                entry.used = used;
            }
            Self::tier_map_mut(&mut state, entry_tier).insert(used, key.clone());
            return resident;
        }
        // Drop the superseded overlay generations **before** the admission's
        // bound check. They can never answer again, and leaving them in the
        // byte account while `admit_locked` enforces the budget would count
        // both generations at once: a transient overage could evict an
        // unrelated entry (or the published-input parse) that the permanent
        // set fits comfortably. The steady-state byte account is unchanged,
        // but the eviction count and the final resident set can differ exactly
        // at the budget boundary: restoring the old order in the bounded test
        // below measures `evictions=2` and only the new overlay left, while
        // this order measures `evictions=0` and keeps the published input.
        for doomed in Self::superseded_overlays(&state, &key) {
            self.remove(&mut state, &doomed);
        }
        let evicted = self.admit_locked(&mut state, &key, file.clone(), tier);
        drop(state);
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
        }
        file
    }

    /// The other resident open-document generations of `key`'s `(path,
    /// config)`: exactly the entries [`admit_or_resident`](Self::admit_or_resident)
    /// drops when it admits a new overlay revision of that pair.
    ///
    /// The bucket's iteration order is arbitrary, and the removals are
    /// independent, so the order does not matter. A value-equal key is the entry
    /// just admitted, not a superseded one.
    fn superseded_overlays(state: &CacheState, key: &ParseKey) -> Vec<Arc<ParseKey>> {
        let Some(bucket) = state.by_path.get(&key.path) else {
            return Vec::new();
        };
        bucket
            .iter()
            .filter(|resident| {
                resident.as_ref() != key
                    && resident.config == key.config
                    && resident.file_revision.is_some()
            })
            .cloned()
            .collect()
    }

    /// The admission body: replace whatever the key held, file the new entry
    /// into the reverse indexes and its segment order, then enforce both bounds.
    /// The caller holds the state lock and owns the eviction bookkeeping.
    fn admit_locked(
        &self,
        state: &mut CacheState,
        key: &Arc<ParseKey>,
        file: Arc<ParsedFile>,
        tier: CacheTier,
    ) -> usize {
        let bytes = accounted_bytes(key, &file);
        if let Some((previous_key, previous)) = state.entries.remove_entry(key) {
            Self::unindex(state, &previous_key, previous.used, previous.tier);
            Self::refund(state, &previous);
        }
        state.clock += 1;
        let used = state.clock;
        state.bytes += bytes;
        if tier == CacheTier::Protected {
            state.protected_bytes += bytes;
        }
        state.entries.insert(
            key.clone(),
            Resident {
                file,
                bytes,
                used,
                tier,
            },
        );
        Self::index(state, key, used, tier);
        let evicted = self.enforce(state);
        Self::assert_partitioned(state);
        evicted
    }

    /// Bring `state` back inside both bounds and return how many entries were
    /// dropped.
    ///
    /// The order is the policy: the protected segment's share first (so the
    /// interactive class can never fill the whole budget), then the total
    /// budget, dropping **every** probationary candidate before the first
    /// protected one (so a sweep's own entries are what a sweep loses).
    ///
    /// Over the share, a protected entry is **demoted**, not dropped: it stays
    /// resident and keeps answering, it simply becomes evictable. Dropping it
    /// instead would make a single entry larger than the protected share
    /// uncacheable even while it fits the whole budget — the one case where
    /// the share would cost a real hit rather than an ordering.
    fn enforce(&self, state: &mut CacheState) -> usize {
        let mut evicted = 0;
        let budget_bytes = self.budget_bytes();
        let cap = Self::protected_cap_for(budget_bytes);
        while state.protected_bytes > cap {
            let Some(victim) = Self::victim(state, CacheTier::Protected) else {
                break;
            };
            let Some((used, bytes)) = state
                .entries
                .get(&victim)
                .map(|entry| (entry.used, entry.bytes))
            else {
                break;
            };
            self.note_visits(1);
            state.protected_tier.remove(&used);
            if let Some(entry) = state.entries.get_mut(&victim) {
                entry.tier = CacheTier::Probationary;
            }
            state.probationary.insert(used, victim);
            state.protected_bytes -= bytes;
        }
        while state.bytes > budget_bytes {
            let victim = Self::victim(state, CacheTier::Probationary)
                .or_else(|| Self::victim(state, CacheTier::Protected));
            let Some(victim) = victim else {
                break;
            };
            evicted += self.remove(state, &victim);
        }
        evicted
    }

    /// The least recently used entry of `tier`, or `None` when that segment is
    /// empty: the first row of that segment's tick order — one step, not a
    /// scan.
    fn victim(state: &CacheState, tier: CacheTier) -> Option<Arc<ParseKey>> {
        Self::tier_map(state, tier).values().next().cloned()
    }

    /// Drop one resident entry, its index rows and its segment order, and
    /// refund its bytes to both accounts.
    fn remove(&self, state: &mut CacheState, key: &ParseKey) -> usize {
        match state.entries.remove_entry(key) {
            Some((stored, entry)) => {
                self.note_visits(1);
                Self::unindex(state, &stored, entry.used, entry.tier);
                Self::refund(state, &entry);
                Self::assert_partitioned(state);
                1
            }
            None => 0,
        }
    }

    /// The invariant every mutation leaves behind: each resident entry is in
    /// exactly one segment order.
    ///
    /// Two length reads, debug-only, so the production build carries no check
    /// and no hot path pays for it. It is asserted on every path that changes
    /// the entry set — admission (`get`/`admit`), removal (`remove`, and
    /// through it `invalidate_path`/`invalidate_source_root`) and `clear` — so a
    /// future mutation that forgets one of the four structures fails in debug
    /// builds rather than drifting silently. The O(C) cross-check of the two
    /// reverse indexes and their buckets lives in the tests
    /// (`tests/parse_cache_scale.rs`), where a walk is affordable.
    fn assert_partitioned(state: &CacheState) {
        debug_assert_eq!(
            state.entries.len(),
            state.probationary.len() + state.protected_tier.len(),
            "every resident entry is in exactly one segment order"
        );
    }

    /// Refund one removed entry's bytes.
    fn refund(state: &mut CacheState, entry: &Resident) {
        state.bytes -= entry.bytes;
        if entry.tier == CacheTier::Protected {
            state.protected_bytes -= entry.bytes;
        }
    }

    /// Whether any resident entry holds `parse` by identity.
    ///
    /// Measurement only, for the derived-memory report: a parse the cache still
    /// holds is inside [`resident_bytes`](Self::resident_bytes), so a pin of it
    /// held elsewhere is *not* additional retention; a parse the cache has
    /// evicted is.
    pub fn holds_parse(&self, parse: &Arc<ParseOutput>) -> bool {
        self.lock()
            .entries
            .values()
            .any(|entry| Arc::ptr_eq(&entry.file.output, parse))
    }

    /// Drop every entry for `path` — every revision and every config. Returns
    /// how many entries were dropped.
    pub fn invalidate_path(&self, path: &Path) -> usize {
        let mut state = self.lock();
        let doomed: Vec<Arc<ParseKey>> = match state.by_path.get(path) {
            Some(bucket) => bucket.iter().cloned().collect(),
            None => Vec::new(),
        };
        self.drop_entries(&mut state, &doomed)
    }

    /// Drop every entry whose key names `root`. Returns how many were dropped.
    pub fn invalidate_source_root(&self, root: SourceRootId) -> usize {
        let mut state = self.lock();
        let doomed: Vec<Arc<ParseKey>> = match state.by_root.get(&root) {
            Some(bucket) => bucket.iter().cloned().collect(),
            None => Vec::new(),
        };
        self.drop_entries(&mut state, &doomed)
    }

    /// Drop every entry.
    pub fn clear(&self) {
        let mut state = self.lock();
        state.entries.clear();
        state.by_path.clear();
        state.by_root.clear();
        state.probationary.clear();
        state.protected_tier.clear();
        state.bytes = 0;
        state.protected_bytes = 0;
        Self::assert_partitioned(&state);
    }

    fn drop_entries(&self, state: &mut CacheState, doomed: &[Arc<ParseKey>]) -> usize {
        let mut dropped = 0;
        for key in doomed {
            if state.entries.contains_key(key.as_ref()) {
                dropped += self.remove(state, key);
            }
        }
        dropped
    }

    /// Lock the state, recovering from a poisoned lock: the state is a plain
    /// memo of pure computations, so a panic in another thread cannot make it
    /// inconsistent, and refusing every later query because of one would turn
    /// a cache into an outage.
    fn lock(&self) -> std::sync::MutexGuard<'_, CacheState> {
        match self.state.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => {
                // Counted, then waited for. The
                // uncontended path never reaches this arm.
                self.lock_waits.fetch_add(1, Ordering::Relaxed);
                #[cfg(debug_assertions)]
                let started = std::time::Instant::now();
                let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                // A request-attributed wait is a stage of its own, measured
                // from the failed try-lock to the acquisition and never folded
                // into prepare/compute. No scope means this lock
                // is not on a request's compute path, so nothing is recorded.
                #[cfg(debug_assertions)]
                crate::trace::note_lock_wait(started.elapsed());
                guard
            }
        }
    }

    /// One measurement visit per examined resident entry.
    fn note_visits(&self, count: usize) {
        if count > 0 {
            self.visited.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// File one entry into the reverse indexes and its segment order.
    fn index(state: &mut CacheState, key: &Arc<ParseKey>, used: u64, tier: CacheTier) {
        state
            .by_path
            .entry(key.path.clone())
            .or_default()
            .insert(key.clone());
        if let Some(root) = key.source_root {
            state.by_root.entry(root).or_default().insert(key.clone());
        }
        Self::tier_map_mut(state, tier).insert(used, key.clone());
    }

    /// Remove one entry's index rows and segment order (the caller has already
    /// taken the entry out of, or is about to move it within, the entry map).
    fn unindex(state: &mut CacheState, key: &Arc<ParseKey>, used: u64, tier: CacheTier) {
        let empty_path = match state.by_path.get_mut(&key.path) {
            Some(bucket) => {
                bucket.remove(key);
                bucket.is_empty()
            }
            None => false,
        };
        if empty_path {
            state.by_path.remove(&key.path);
        }
        if let Some(root) = key.source_root {
            let empty_root = match state.by_root.get_mut(&root) {
                Some(bucket) => {
                    bucket.remove(key);
                    bucket.is_empty()
                }
                None => false,
            };
            if empty_root {
                state.by_root.remove(&root);
            }
        }
        Self::tier_map_mut(state, tier).remove(&used);
    }

    /// The segment order of `tier`, for the immutable victim step.
    fn tier_map(state: &CacheState, tier: CacheTier) -> &BTreeMap<u64, Arc<ParseKey>> {
        match tier {
            CacheTier::Protected => &state.protected_tier,
            CacheTier::Probationary => &state.probationary,
        }
    }

    /// The segment order of `tier`, for maintenance.
    fn tier_map_mut(state: &mut CacheState, tier: CacheTier) -> &mut BTreeMap<u64, Arc<ParseKey>> {
        match tier {
            CacheTier::Protected => &mut state.protected_tier,
            CacheTier::Probationary => &mut state.probationary,
        }
    }
}

/// One entry's accounted size, for the calibration measurement in
/// `examples/replay_bench.rs`: the same number [`ParseCache`] charges an entry,
/// exposed so a report can print it beside the live-heap delta of the same
/// parse instead of asserting the bound.
pub fn accounted_bytes_of(key: &ParseKey, file: &ParsedFile) -> usize {
    accounted_bytes(key, file)
}

/// One entry's accounted size: key + retained text generations + walked parse
/// + a documented allocator margin.
///
/// The entry's own text is charged even though it is a **shared generation**
/// ([`FileText`]): the entry keeps the allocation alive, and the accounting
/// answers "what would dropping every entry release", which is why charging the
/// cache's whole retention is the conservative direction. An incremental entry
/// additionally retains the item generation `splice` minted and the older
/// generations its reused subtrees still read; those are charged once per
/// distinct generation, so the old
/// full text is not counted zero times merely because a token rather than the
/// entry holds it. What the number is *not* is a claim that the cache allocated
/// those bytes — the input store may hold the same generation, and the memory
/// baseline reports the shared text separately ([`SemanticCache::pinned_parse_bytes`](crate::analysis::semantic_cache::SemanticCache::pinned_parse_bytes) and the document/input
/// shares).
fn accounted_bytes(key: &ParseKey, file: &ParsedFile) -> usize {
    let walked = std::mem::size_of::<ParseKey>()
        + allocation(key.path.as_os_str().len())
        + std::mem::size_of::<Resident>()
        + allocation(file.text.len())
        + retained_generation_bytes(&file.output, &file.text)
        + output_bytes(&file.output);
    walked + walked / ACCOUNTING_MARGIN_DIVISOR
}

/// Payload bytes of the text generations an incremental parse retains
/// **besides** the entry's own full text.
///
/// A whole-file parse's every token reads the entry's own generation, so this
/// is zero for it. `splice` differs in two ways: the item it reparsed was
/// parsed from its own `item_text`, so the spliced node's tokens read that
/// **item generation** rather than the entry's text; and every reused sibling
/// subtree keeps the generation it was cut from — usually the superseded full
/// text, or an older item generation when a subtree survived several edits.
/// The entry keeps all of them alive, so it is charged each distinct
/// generation's payload once. Identity is the backing allocation
/// ([`FileText::shares_text_with`], the only generation identity the handle
/// exposes), and the charge is refunded with the entry. When two entries'
/// trees reach the same generation (an overlay and the published-input entry,
/// or two keys over one parse), each entry is charged it — the same
/// conservative convention the walked green subtrees already use — so the
/// total is an upper bound on what dropping the whole cache frees, never an
/// under-count.
///
/// The alternative the issue also allows — a superseded entry keeping its
/// charge until the last holder releases — has no observable last holder here:
/// the generations are held by token clones, not by the entry, so there is no
/// handle to watch. Charging the surviving entry is decidable from its tree
/// and testable byte for byte.
fn retained_generation_bytes(parsed: &ParseOutput, own_text: &FileText) -> usize {
    // Token generations are `arkts-syntax` handles, not this
    // crate's `FileText`: the parse binds every token to the syntax crate's
    // generation, which is the same allocation/mapping the entry's `FileText`
    // holds. Identity is still the allocation — `shares_text_with_generation`
    // asks the entry's own handle whether it reads that generation — so the
    // accounting below is unchanged.
    let mut retained: Vec<arkts_syntax::text::FileText> = Vec::new();
    let mut stack: Vec<GreenNode> = vec![parsed.green.clone()];
    while let Some(node) = stack.pop() {
        for child in node.children() {
            match child {
                GreenElement::Node(child) => stack.push(child),
                GreenElement::Token(token) => {
                    let generation = token.text_generation();
                    if own_text.shares_text_with_generation(generation)
                        || retained
                            .iter()
                            .any(|seen| seen.shares_text_with(generation))
                    {
                        continue;
                    }
                    retained.push(generation.clone());
                }
            }
        }
    }
    retained
        .iter()
        .map(|generation| allocation(generation.len()))
        .sum()
}

/// The allocator margin over the structurally walked bytes, in percent-style
/// divisor form: accounted = walked + walked / 4 (a 25% margin).
///
/// The walk enumerates the green tree (`GreenNode::retained_bytes`: the
/// `Arc<GreenTree>` block, the arena list, and per arena the `Arc<GreenArena>`
/// block plus its node, token and child arrays at capacity), the `Module`
/// outline (items, members, decorators, names, signatures) and the syntax
/// errors, and charges each `Arc`/`Vec`/`String` its allocation header. A token
/// owns no text: it is one record in its arena's token array, and on the
/// ordinary whole-file path it borrows the generation the entry already charges
/// through [`ParsedFile::text`]. On the incremental path the walk also charges,
/// once per distinct generation, the item generation `splice` minted and every
/// older generation a reused subtree keeps alive
/// before that fix those bytes
/// were retained but counted zero times.
/// What it cannot see is the allocator's own size-class rounding and any field
/// the walk does not name, so the margin is measured rather than guessed:
/// `examples/replay_bench.rs` (phase `parse_cache_accounting`) prints the
/// walked accounting beside the live-heap delta of the same parses, and
/// `tests/database/query_cache.rs` pins that the accounting is at least the measured
/// heap for its corpus.
pub(crate) const ACCOUNTING_MARGIN_DIVISOR: usize = 4;

/// Bytes one allocation of `payload` bytes costs: the payload plus the header
/// a boxed slice / `Arc` / `String` carries.
pub(crate) fn allocation(payload: usize) -> usize {
    payload + 2 * std::mem::size_of::<usize>()
}

pub(crate) fn output_bytes(parsed: &ParseOutput) -> usize {
    std::mem::size_of::<ParseOutput>()
        + green_bytes(&parsed.green)
        + module_bytes(&parsed.module)
        + allocation(parsed.errors.capacity() * std::mem::size_of::<SyntaxError>())
        + parsed
            .errors
            .iter()
            .map(|error| allocation(error.message.capacity()))
            .sum::<usize>()
}

/// Walk a green tree on an explicit stack: the crate's deep trees make a
/// recursive walk a stack-overflow waiting to happen (see `syntax::green`).
fn green_bytes(root: &GreenNode) -> usize {
    // `retained_bytes` is the tree's own allocation-payload sum: the
    // `Arc<GreenTree>` block, the arena list, and per arena its `Arc` block and
    // three arrays. Token records borrow the generation the entry already
    // charges and own no text.
    root.retained_bytes()
}

fn module_bytes(module: &Module) -> usize {
    let mut bytes = std::mem::size_of::<Module>()
        + allocation(module.items.capacity() * std::mem::size_of::<Item>())
        + allocation(module.folds.capacity() * std::mem::size_of::<crate::text::TextRange>());
    let mut stack: Vec<&Item> = module.items.iter().collect();
    while let Some(item) = stack.pop() {
        bytes += std::mem::size_of::<Item>()
            + allocation(item.members.capacity() * std::mem::size_of::<Item>())
            + allocation(item.decorators.capacity() * std::mem::size_of::<Decorator>())
            + allocation(item.import_names.capacity() * std::mem::size_of::<String>())
            + allocation(item.export_names.capacity() * std::mem::size_of::<String>())
            + item
                .name
                .as_ref()
                .map_or(0, |name| allocation(name.capacity()))
            + item
                .module_specifier
                .as_ref()
                .map_or(0, |specifier| allocation(specifier.capacity()))
            + item.signature.as_ref().map_or(0, signature_bytes);
        for decorator in &item.decorators {
            bytes += allocation(decorator.name.capacity());
        }
        for name in item.import_names.iter().chain(item.export_names.iter()) {
            bytes += allocation(name.capacity());
        }
        stack.extend(item.members.iter());
    }
    bytes
}

fn signature_bytes(signature: &FunctionSignature) -> usize {
    let mut bytes = std::mem::size_of::<FunctionSignature>()
        + allocation(signature.parameters.capacity() * std::mem::size_of::<Parameter>())
        + allocation(signature.type_parameters.capacity() * std::mem::size_of::<TypeParameter>());
    for parameter in &signature.parameters {
        bytes += std::mem::size_of::<Parameter>()
            + allocation(
                parameter.binding_targets.capacity()
                    * std::mem::size_of::<(String, crate::text::TextRange)>(),
            )
            + parameter
                .binding
                .name
                .as_ref()
                .map_or(0, |name| allocation(name.capacity()));
        for (target, _) in &parameter.binding_targets {
            bytes += allocation(target.capacity());
        }
    }
    for parameter in &signature.type_parameters {
        bytes += std::mem::size_of::<TypeParameter>() + allocation(parameter.name.capacity());
    }
    bytes
}

/// One file's lowering, computed together and never separated: the `ItemTree`
/// lowered from the parse and the `DefMap` lowered from that very tree.
///
/// # Why the pair is one value
///
/// `R2-QUERY-KEY-VALUE-UNIFIED` gives the derived queries their keys by making
/// each key **point at the upstream lowering it was computed from**:
///
/// | Query | Key | Value |
/// | --- | --- | --- |
/// | [`Parse`](QueryKind::Parse) | [`ParseKey`] (path, input/file revisions, source root, config, and the retained text as proof) | [`ParsedFile`] |
/// | [`ItemTree`](QueryKind::ItemTree) | the parse, by identity (the semantic cache's identity check) | [`tree`](LoweredFile::tree) |
/// | [`DefMap`](QueryKind::DefMap) | [`tree`](LoweredFile::tree) — the `ItemTree`, by identity | [`def_map`](LoweredFile::def_map) |
/// | [`Body`](QueryKind::Body) | the file's lowering (this value) + the parse it lowers over | [`BodyMap`](crate::analysis::body::BodyMap) |
/// | [`Inference`](QueryKind::Inference) | — (execution-only, see below) | [`InferenceResult`](crate::analysis::infer::InferenceResult) |
///
/// The `DefMap` is not stored behind a key of its own because the pair is built
/// in **one** place ([`LoweredFile::lower_inner`]) and is immutable afterwards:
/// a `DefMap` can never be handed out for a tree other than the one it was
/// lowered from, so the identity of its key is the `Arc<ItemTree>` beside it.
/// The value is shared (`Arc`) by every reader of the parse — the module-graph
/// load and the type pipeline — so a file is lowered once per parse and **not
/// once per reader** in the steady state. That is what
/// `R2-QUERY-KEY-VALUE-UNIFIED` fixed: a load followed by a check of the same
/// file used to lower that file's `ItemTree` and `DefMap` twice. Since issue
///  the value is filed in the **host-owned**
/// [`SemanticCache`](crate::analysis::semantic_cache::SemanticCache), whose stage is
/// a `OnceLock`: racing askers of one key merge into **one** build (the loser
/// blocks on the cell and receives the winner's `Arc`), so the old cold-key
/// race — two threads both missing the get-then-insert pair and both lowering —
/// is gone, and
/// `tests/database/semantic_reuse.rs::concurrent_first_asks_build_one_summary` pins it.
/// The one case that still lowers a parse again is budget **eviction**: a host
/// that lowers more parse bytes than its semantic budget holds drops the least
/// recently used entry, and a later ask for that parse lowers it again — an
/// execution the counters report, never a stale hit.
/// "Once per parse" is still a *steady-state* statement rather than an
/// exactly-once guarantee — an evicted entry is re-lowered — so do not cite
/// this sentence for an exactly-once assertion.
///
/// # `Body` is memoized; `Inference` is not
///
/// * **`Body`** is the third stage of the host-owned
///   [`SemanticCache`](crate::analysis::semantic_cache::SemanticCache) entry since
///   keyed by this file's parse identity (the same key as this
///   value) and re-checked by pointer, it is rebuilt exactly when the parse is,
///   and every reader of one generation shares one map
///   ([`AnalysisSnapshot::body_map_of`](crate::analysis::snapshot::AnalysisSnapshot::body_map_of)).
///   The invalidation boundary is therefore the file generation: a body edit
///   rebuilds that file's map and leaves every other file's map the allocation
///   it already was. A finer per-top-level-item reuse would need its own
///   content-addressed key and a range-rebasing proof; it is deliberately not
///   claimed here, and the measured follow-up is in.
/// * **`InferenceResult`** is not memoized, and this is a decision rather than
///   a gap: an [`InferenceResult`](crate::analysis::infer::InferenceResult)
///   holds [`TyId`](crate::analysis::ty::TyId)s that are meaningful **only
///   relative to the [`TyInterner`](crate::analysis::ty::TyInterner) that
///   produced them**, and `infer_def` takes that interner from its caller (both
///   production callers build a fresh one per request). A memo keyed on the
///   interner would therefore never hit, and one that reused a result across
///   interners would answer with ids that name different types — a cache that
///   caches something other than what its name says. The check path's
///   dependency-proven type-stage cache avoids the call
///   entirely for a stage that read no external input, but it stores the
///   stage's diagnostics, not a type result. Memoizing inference honestly means
///   memoizing `(InferenceResult, TyInterner)` under a key that includes the
///   whole visible surface, which is a query-design change and not a seam
///   cleanup.
///
/// [`BodyMap`]: crate::analysis::body::BodyMap
/// [`TyId`]: crate::analysis::ty::TyId
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoweredFile {
    tree: Arc<crate::analysis::item_tree::ItemTree>,
    def_map: Arc<crate::analysis::def_map::DefMap>,
    /// The lifecycle account of this lowering.
    ///
    /// `LoweredFile` derives `Clone`, which shares the account instead of
    /// counting a second instance: one lowering is lowered once and every
    /// reader of it holds the same underlying `ItemTree`/`DefMap` pair. The
    /// account is measurement state, so it never participates in equality
    /// ([`LifecycleGuard`] compares equal to itself by contract).
    lifecycle: Arc<LifecycleGuard>,
}

impl LoweredFile {
    /// The crate's one **snapshot-less** lowering site: lower `parsed` into an
    /// `ItemTree` and then that tree into a `DefMap`, counting nothing.
    ///
    /// Used by the entries that have no snapshot to key against
    /// (`BodyMap::lower`, `analysis::infer::expr_type_at`). A snapshot-driven
    /// reader does not come through here: it asks
    /// [`AnalysisSnapshot::lowering_of`](crate::analysis::snapshot::AnalysisSnapshot::lowering_of)
    /// (or the body stage above it,
    /// [`body_map_of`](crate::analysis::snapshot::AnalysisSnapshot::body_map_of)),
    /// which memoizes the same computation in the host's
    /// [`SemanticCache`](crate::analysis::semantic_cache::SemanticCache).
    pub fn lower(parsed: &ParseOutput) -> LoweredFile {
        LoweredFile::lower_inner(parsed, None)
    }

    /// [`lower`](Self::lower) as one counted execution of
    /// [`QueryKind::ItemTree`] and one of [`QueryKind::DefMap`]: the host-owned
    /// [`SemanticCache`](crate::analysis::semantic_cache::SemanticCache) calls this on
    /// a miss (through the closure
    /// [`AnalysisSnapshot::lowering_of`](crate::analysis::snapshot::AnalysisSnapshot::lowering_of)
    /// hands it), so the two counters report the lowering that actually ran.
    ///
    /// Recording is advisory measurement state and cannot change the value
    /// (see the [module documentation](self#contract)).
    pub fn lower_counted(parsed: &ParseOutput, counters: &QueryCounters) -> LoweredFile {
        LoweredFile::lower_inner(parsed, Some(counters))
    }

    fn lower_inner(parsed: &ParseOutput, counters: Option<&QueryCounters>) -> LoweredFile {
        let tree = match counters {
            Some(counters) => crate::analysis::item_tree::ItemTree::lower_counted(parsed, counters),
            None => crate::analysis::item_tree::ItemTree::lower(parsed),
        };
        let def_map = match counters {
            Some(counters) => crate::analysis::def_map::DefMap::lower_counted(&tree, counters),
            None => crate::analysis::def_map::DefMap::lower(&tree),
        };
        LoweredFile {
            tree: Arc::new(tree),
            def_map: Arc::new(def_map),
            lifecycle: LifecycleClass::LoweredFile.track(),
        }
    }

    /// The file's `ItemTree`, shared with every reader of the same parse.
    pub fn tree(&self) -> &Arc<crate::analysis::item_tree::ItemTree> {
        &self.tree
    }

    /// The `DefMap` lowered from [`tree`](Self::tree), shared with every
    /// reader of the same parse.
    pub fn def_map(&self) -> &Arc<crate::analysis::def_map::DefMap> {
        &self.def_map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One synthetic parse unit for `path` under `config` and `source_root`.
    fn unit(
        path: &str,
        config: ParseConfig,
        source_root: Option<SourceRootId>,
    ) -> (ParseKey, Arc<ParsedFile>) {
        let text: Arc<str> = Arc::from("export const value = 1;");
        let key = ParseKey {
            path: PathBuf::from(path),
            input_revision: None,
            file_revision: None,
            source_root,
            config,
        };
        let parsed = Arc::new(ParsedFile::new(
            Arc::new(crate::syntax::parse_with_config(&text, config)),
            text.into(),
            Arc::new(key.clone()),
        ));
        (key, parsed)
    }

    /// The index invariants must hold after every mutation: every
    /// resident entry has exactly one path row, one root row and one segment
    /// row pointing at it, the segment rows partition the entry map, the byte
    /// accounts agree with the entries, and no index row outlives its entry.
    fn assert_indexes_consistent(cache: &ParseCache) {
        let state = cache.lock();
        assert_eq!(
            state.entries.len(),
            state.probationary.len() + state.protected_tier.len(),
            "the segment orders must partition the entry map"
        );
        let mut protected_bytes = 0;
        for (key, entry) in &state.entries {
            assert!(
                state
                    .by_path
                    .get(&key.path)
                    .is_some_and(|bucket| bucket.contains(key)),
                "no path row for {key:?}"
            );
            match key.source_root {
                Some(root) => assert!(
                    state
                        .by_root
                        .get(&root)
                        .is_some_and(|bucket| bucket.contains(key)),
                    "no root row for {key:?}"
                ),
                None => assert!(
                    state.by_root.values().all(|bucket| !bucket.contains(key)),
                    "an entry without a source root has a root row"
                ),
            }
            let order = match entry.tier {
                CacheTier::Protected => &state.protected_tier,
                CacheTier::Probationary => &state.probationary,
            };
            assert_eq!(
                order.get(&entry.used),
                Some(key),
                "the segment row does not point at its entry"
            );
            if entry.tier == CacheTier::Protected {
                protected_bytes += entry.bytes;
            }
        }
        let path_rows: usize = state.by_path.values().map(HashSet::len).sum();
        assert_eq!(path_rows, state.entries.len(), "orphan path rows");
        let root_rows: usize = state.by_root.values().map(HashSet::len).sum();
        let rooted_entries = state
            .entries
            .keys()
            .filter(|key| key.source_root.is_some())
            .count();
        assert_eq!(root_rows, rooted_entries, "orphan root rows");
        assert_eq!(
            protected_bytes, state.protected_bytes,
            "the protected byte account must equal its entries"
        );
    }

    #[test]
    fn the_reverse_indexes_hold_exactly_the_resident_entries() {
        let cache = ParseCache::new(usize::MAX);
        let root = SourceRootId::from_raw(7);
        let (first, first_file) = unit("/scale/a.ets", ParseConfig::arkts(), Some(root));
        let (second, second_file) = unit("/scale/a.ets", ParseConfig::typescript(), Some(root));
        let (third, third_file) = unit("/scale/b.ets", ParseConfig::arkts(), None);
        cache.admit(first.clone(), first_file, CacheTier::Probationary);
        cache.admit(second.clone(), second_file, CacheTier::Probationary);
        cache.admit(third.clone(), third_file, CacheTier::Protected);
        assert_indexes_consistent(&cache);
        assert!(cache.holds_path(Path::new("/scale/a.ets")));
        assert!(!cache.holds_path(Path::new("/scale/missing.ets")));

        // A hit moves the entry within its segment and (from probationary)
        // promotes it; the rows follow.
        assert!(cache.get(&second, "export const value = 1;").is_some());
        assert_indexes_consistent(&cache);
        assert_eq!(cache.protected_len(), 2);
        assert_eq!(cache.probationary_len(), 1);

        // Invalidation through the index drops exactly that path's rows.
        assert_eq!(cache.invalidate_path(Path::new("/scale/a.ets")), 2);
        assert_indexes_consistent(&cache);
        assert_eq!(cache.invalidate_path(Path::new("/scale/a.ets")), 0);
        assert!(
            cache
                .most_recent_for(Path::new("/scale/a.ets"), ParseConfig::arkts())
                .is_none()
        );
        assert!(
            cache
                .most_recent_for(Path::new("/scale/b.ets"), ParseConfig::arkts())
                .is_some()
        );

        // The root index follows the surviving rooted entry.
        assert_eq!(cache.invalidate_source_root(root), 0);
        cache.admit(
            first,
            unit("/scale/a.ets", ParseConfig::arkts(), Some(root)).1,
            CacheTier::Probationary,
        );
        assert_indexes_consistent(&cache);
        assert_eq!(cache.invalidate_source_root(root), 1);
        assert_indexes_consistent(&cache);

        cache.clear();
        assert_indexes_consistent(&cache);
        assert_eq!(cache.len(), 0);
        assert!(!cache.holds_path(Path::new("/scale/b.ets")));
    }

    #[test]
    fn replacing_a_key_refiles_its_rows_without_orphans() {
        let cache = ParseCache::new(usize::MAX);
        let (key, file) = unit("/scale/a.ets", ParseConfig::arkts(), None);
        cache.admit(key.clone(), file, CacheTier::Probationary);
        let (_, replacement) = unit("/scale/a.ets", ParseConfig::arkts(), None);
        cache.admit(key.clone(), replacement, CacheTier::Protected);
        assert_eq!(cache.len(), 1);
        assert!(!cache.is_empty());
        assert_indexes_consistent(&cache);
        assert_eq!(cache.protected_len(), 1);
        assert_eq!(cache.probationary_len(), 0);
    }

    #[test]
    fn a_zero_budget_keeps_no_rows_and_bounds_hold() {
        let cache = ParseCache::new(0);
        let (key, file) = unit("/scale/a.ets", ParseConfig::arkts(), None);
        let before = cache.visited_entries();
        cache.admit(key.clone(), file, CacheTier::Protected);
        assert_eq!(cache.len(), 0);
        // A zero budget skips admission entirely: there is no resident entry
        // to demote, remove or inspect for eviction.
        assert_eq!(
            cache.visited_entries() - before,
            0,
            "a zero budget performs no eviction-policy walk"
        );
        assert_indexes_consistent(&cache);
        assert!(cache.get(&key, "export const value = 1;").is_none());
        assert_eq!(cache.invalidate_path(Path::new("/scale/a.ets")), 0);
        assert!(
            cache
                .most_recent_for(Path::new("/scale/a.ets"), ParseConfig::arkts())
                .is_none()
        );
    }

    #[test]
    fn an_oversized_entry_costs_one_removal_visit_whatever_the_cache_holds() {
        let (probe, probe_file) = unit("/scale/probe.ets", ParseConfig::arkts(), None);
        let one = accounted_bytes(&probe, &probe_file);
        for population in [1usize, 8, 64] {
            let cache = ParseCache::new(one * population / 2);
            for index in 0..population {
                let (key, file) = unit(
                    &format!("/scale/f{index:04}.ets"),
                    ParseConfig::arkts(),
                    None,
                );
                cache.admit(key, file, CacheTier::Probationary);
            }
            let before = cache.visited_entries();
            let (big, big_file) = unit("/scale/big.ets", ParseConfig::arkts(), None);
            cache.admit(big, big_file, CacheTier::Probationary);
            let removed = population / 2 + 1;
            assert!(
                cache.visited_entries() - before <= removed + 1,
                "evicting {removed} of {population} entries must cost O(k) visits, not O(kC)"
            );
            assert_indexes_consistent(&cache);
        }
    }

    /// The lock-wait counter is deterministic from inside the crate: hold the
    /// state lock, let another thread reach a cache method, watch its wait
    /// appear, then release. The waiter's `try_lock` cannot succeed while the
    /// guard is held, so the wait is not a scheduling guess.
    #[test]
    fn a_wait_is_counted_only_while_the_state_lock_is_held() {
        let trace_dir = tempfile::tempdir().expect("a trace dir");
        let session = crate::trace::Session::start(crate::trace::Options::new(
            trace_dir.path().to_path_buf(),
        ));
        let tap = session.tap(crate::trace::TapSpec::Common);

        let cache = Arc::new(ParseCache::new(usize::MAX));
        assert_eq!(cache.lock_waits(), 0);
        let guard = cache.lock();
        let started = Arc::new(std::sync::Barrier::new(2));
        let worker = {
            let cache = Arc::clone(&cache);
            let started = Arc::clone(&started);
            std::thread::spawn(move || {
                started.wait();
                // The scope is per worker thread, exactly as the pool installs
                // it around one request's compute.
                let _scope = crate::trace::install_lock_wait_scope(crate::trace::LockWaitScope {
                    tap,
                    request: serde_json::json!(7),
                    method: "textDocument/completion",
                    revision: 3,
                    queue_depth: 1,
                    class: "interactive",
                    temperature: "hot",
                    gate: None,
                });
                // Returns once the guard is released and it has counted its
                // wait; the value read is irrelevant to the assertion.
                cache.len()
            })
        };
        started.wait();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while cache.lock_waits() == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the blocked lookup never recorded its wait"
            );
            std::thread::yield_now();
        }
        drop(guard);
        worker.join().expect("no worker panics");
        assert_eq!(cache.lock_waits(), 1);

        session.shutdown();
        let mut records = String::new();
        for entry in std::fs::read_dir(trace_dir.path()).expect("the trace root") {
            let entry = entry.expect("a trace entry");
            let path = entry.path();
            if path.is_dir() {
                for nested in std::fs::read_dir(&path).expect("a trace sink") {
                    let nested = nested.expect("a trace file");
                    if nested.path().extension().is_some_and(|ext| ext == "jsonl") {
                        records.push_str(&std::fs::read_to_string(nested.path()).expect("read"));
                    }
                }
            }
        }
        let lock_wait = records
            .lines()
            .find(|line| line.contains("\"stage\":\"lock_wait\""))
            .expect("the wait is recorded as its own stage");
        assert!(
            lock_wait.contains("\"elapsed_us\""),
            "the wait carries its measured duration: {lock_wait}"
        );
        assert!(
            lock_wait.contains("\"class\":\"interactive\"")
                && lock_wait.contains("\"temperature\":\"hot\""),
            "the wait is attributed to the requesting class/temperature: {lock_wait}"
        );
    }

    #[test]
    fn every_kind_has_a_distinct_index_and_name() {
        for (expected, kind) in QueryKind::ALL.iter().enumerate() {
            assert_eq!(kind.index(), expected, "{}", kind.name());
            assert!(!kind.name().is_empty());
        }
    }

    #[test]
    fn counters_start_at_zero_and_stay_per_kind() {
        let counters = QueryCounters::new();
        assert_eq!(counters.total(), QueryStat::ZERO);
        counters.record_execution(QueryKind::Parse);
        counters.record_hit(QueryKind::ItemTree);
        assert_eq!(counters.snapshot_of(QueryKind::Parse), QueryStat::new(1, 0));
        assert_eq!(
            counters.snapshot_of(QueryKind::ItemTree),
            QueryStat::new(0, 1)
        );
        assert_eq!(counters.snapshot_of(QueryKind::DefMap), QueryStat::ZERO);
        assert_eq!(counters.total(), QueryStat::new(1, 1));
    }

    /// A racing duplicate parse of one key is **not** a second generation: the
    /// first admitted allocation is retained and handed to every racer, so the
    /// readers above this cache cannot disagree about which parse is resident
    ///
    /// This is the discriminating shape of the defect: with the replacing
    /// [`admit`](ParseCache::admit) the two callers left with two different
    /// allocations for one key, and the later one became the entry.
    #[test]
    fn a_racing_duplicate_parse_is_not_a_second_generation() {
        let cache = ParseCache::new(usize::MAX);
        let (key, first) = unit("/race/admit.ets", ParseConfig::arkts(), None);
        let (_same_key, second) = unit("/race/admit.ets", ParseConfig::arkts(), None);
        assert!(
            !Arc::ptr_eq(&first.output, &second.output),
            "the fixture races two allocations for one equal key"
        );

        let kept = cache.admit_or_resident(key.clone(), first, CacheTier::Probationary);
        let raced = cache.admit_or_resident(key.clone(), second, CacheTier::Probationary);

        assert!(
            Arc::ptr_eq(&kept, &raced),
            "both racers are handed the one allocation the cache retained"
        );
        assert_eq!(cache.len(), 1, "one key, one entry");
        let resident = cache
            .get(&key, kept.text.text())
            .expect("the entry resident");
        assert!(Arc::ptr_eq(&resident, &kept));
        assert_indexes_consistent(&cache);
    }

    /// The text stays the authority on the admission path too: an equal-key
    /// entry over other text is replaced rather than handed back, so a key that
    /// outlives its text cannot pin the stale parse.
    #[test]
    fn an_equal_key_over_new_text_is_replaced_not_handed_back() {
        let cache = ParseCache::new(usize::MAX);
        let (key, first) = unit("/race/text.ets", ParseConfig::arkts(), None);
        let kept = cache.admit_or_resident(key.clone(), first, CacheTier::Probationary);

        let text: Arc<str> = Arc::from("export const value = 2;");
        let replacement = Arc::new(ParsedFile::new(
            Arc::new(crate::syntax::parse_with_config(&text, key.config)),
            text.into(),
            Arc::new(key.clone()),
        ));
        let admitted =
            cache.admit_or_resident(key.clone(), replacement.clone(), CacheTier::Probationary);

        assert!(
            Arc::ptr_eq(&admitted, &replacement),
            "different text under one key is a new generation, not a resident hit"
        );
        assert!(
            !Arc::ptr_eq(&admitted, &kept),
            "the stale parse is not handed out"
        );
        let resident = cache.get(&key, admitted.text.text()).expect("resident");
        assert!(Arc::ptr_eq(&resident, &admitted));
        assert_indexes_consistent(&cache);
    }

    #[test]
    fn lowering_the_budget_evicts_existing_entries_immediately() {
        let cache = ParseCache::new(usize::MAX);
        let (key, file) = unit("/budget/shrink.ets", ParseConfig::arkts(), None);
        cache.insert(key.clone(), file);
        assert!(cache.resident_bytes() > 0);

        cache.set_budget_bytes(0);
        assert_eq!(cache.budget_bytes(), 0);
        assert_eq!(cache.resident_bytes(), 0);
        assert!(cache.get(&key, "export const value = 1;").is_none());
    }

    #[test]
    fn a_retired_cache_cannot_be_revived_by_a_retained_owner() {
        let cache = ParseCache::new(usize::MAX);
        let (key, file) = unit("/budget/retired.ets", ParseConfig::arkts(), None);
        cache.insert(key.clone(), file);
        assert!(cache.resident_bytes() > 0);

        cache.retire();
        assert_eq!(cache.budget_bytes(), 0);
        assert_eq!(cache.resident_bytes(), 0);

        cache.set_budget_bytes(usize::MAX);
        let (_, replacement) = unit("/budget/retired.ets", ParseConfig::arkts(), None);
        cache.insert(key.clone(), replacement);
        assert_eq!(cache.budget_bytes(), 0);
        assert_eq!(cache.resident_bytes(), 0);
        assert!(cache.get(&key, "export const value = 1;").is_none());
    }

    /// Threads that each built their own allocation for one key all leave with
    /// the same one, whichever won the admission race.
    #[test]
    fn concurrent_admissions_of_one_key_agree_on_one_allocation() {
        const THREADS: usize = 4;
        let cache = Arc::new(ParseCache::new(usize::MAX));
        let barrier = Arc::new(std::sync::Barrier::new(THREADS));
        let mut handles = Vec::new();
        for _ in 0..THREADS {
            let cache = Arc::clone(&cache);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let (key, file) = unit("/race/threads.ets", ParseConfig::arkts(), None);
                barrier.wait();
                cache.admit_or_resident(key, file, CacheTier::Probationary)
            }));
        }
        let admitted: Vec<Arc<ParsedFile>> = handles
            .into_iter()
            .map(|handle| handle.join().expect("no thread panics"))
            .collect();
        for other in &admitted[1..] {
            assert!(
                Arc::ptr_eq(&admitted[0], other),
                "every racer leaves with the retained allocation"
            );
        }
        assert_eq!(cache.len(), 1, "the race leaves one entry");
        assert_indexes_consistent(&cache);
    }

    /// One synthetic parse unit for `path` at **overlay revision**
    /// `file_revision`, with `text` as its retained source: the open-document
    /// class whose generations [`ParseCache::admit_or_resident`] supersedes one
    /// at a time.
    fn overlay(
        path: &str,
        config: ParseConfig,
        file_revision: u64,
        text: &str,
    ) -> (ParseKey, Arc<ParsedFile>) {
        let text: Arc<str> = Arc::from(text);
        let key = ParseKey {
            path: PathBuf::from(path),
            input_revision: None,
            file_revision: Some(file_revision),
            source_root: None,
            config,
        };
        let parsed = Arc::new(ParsedFile::new(
            Arc::new(crate::syntax::parse_with_config(&text, config)),
            text.into(),
            Arc::new(key.clone()),
        ));
        (key, parsed)
    }

    /// A new open-document revision supersedes the generation it replaced, so a
    /// session's resident parses stay flat across editor rounds instead of
    /// accumulating one pinned CST per round.
    #[test]
    fn a_new_overlay_revision_supersedes_the_generation_it_replaced() {
        let cache = ParseCache::new(usize::MAX);
        let config = ParseConfig::arkts();
        let (input_key, input_file) = unit("/edit/a.ets", config, None);
        let (first_key, first_file) = overlay("/edit/a.ets", config, 1, "export const a = 1;\n");
        let (second_key, second_file) = overlay("/edit/a.ets", config, 2, "export const a = 2;\n");

        cache.admit_or_resident(input_key.clone(), input_file, CacheTier::Probationary);
        cache.admit_or_resident(first_key.clone(), first_file, CacheTier::Probationary);
        assert_eq!(
            cache.len(),
            2,
            "the published input and one open overlay coexist"
        );
        cache.admit_or_resident(second_key.clone(), second_file, CacheTier::Probationary);

        assert_eq!(
            cache.len(),
            2,
            "the edit left one overlay generation, not two"
        );
        assert!(
            cache.get(&first_key, "export const a = 1;\n").is_none(),
            "the superseded overlay revision is no longer resident"
        );
        assert!(
            cache.get(&second_key, "export const a = 2;\n").is_some(),
            "the newest overlay revision answers"
        );
        assert!(
            cache.get(&input_key, "export const value = 1;").is_some(),
            "the published-input generation is a different class and stays"
        );
        assert_indexes_consistent(&cache);
    }

    /// The incremental accounting charges every **distinct** retained text
    /// generation exactly once and the entry's own generation zero times
    /// The tree here is a parse of one generation
    /// with a subtree of another generation spliced in — exactly the shape
    /// `splice` produces — so the charge is asserted byte for byte instead of
    /// through a tolerance.
    #[test]
    fn retained_generations_are_charged_once_each_excluding_the_own_text() {
        let config = ParseConfig::arkts();
        let own = FileText::from("export const a = 1;\nexport const b = 2;\n");
        let other = FileText::from("export const c = 3;\n");
        let third = FileText::from("export const d = 4;\n");
        let own_output = crate::syntax::parse_file_with_config(&own, config);
        let other_output = crate::syntax::parse_file_with_config(&other, config);

        // The tree the splice produces: the old root's node children with one
        // slot re-pointed at a subtree from another parse. `with_children` is
        // the public way to build that shape; the imported subtree is copied
        // into the new arena, and the copy keeps the same text generation.
        let mut children: Vec<GreenNode> = own_output
            .green
            .children()
            .into_iter()
            .filter_map(|child| match child {
                GreenElement::Node(node) => Some(node),
                GreenElement::Token(_) => None,
            })
            .collect();
        let last = children.len() - 1;
        let GreenElement::Node(spliced) = other_output.green.children().at(0) else {
            panic!("the other parse holds a declaration");
        };
        children[last] = spliced.clone();
        let mut combined = own_output.clone();
        combined.green = GreenNode::with_children(crate::syntax::SyntaxKind::SourceFile, children);

        assert_eq!(
            retained_generation_bytes(&combined, &own),
            allocation(other.len()),
            "one reused generation is charged once, and the own text not at all"
        );
        assert_eq!(
            retained_generation_bytes(&combined, &third),
            allocation(own.len()) + allocation(other.len()),
            "when neither generation is the entry's own, both are retained"
        );

        let mut duplicated: Vec<GreenNode> = combined
            .green
            .children()
            .into_iter()
            .filter_map(|child| match child {
                GreenElement::Node(node) => Some(node),
                GreenElement::Token(_) => None,
            })
            .collect();
        duplicated.push(spliced);
        let mut combined = combined;
        combined.green =
            GreenNode::with_children(crate::syntax::SyntaxKind::SourceFile, duplicated);
        assert_eq!(
            retained_generation_bytes(&combined, &own),
            allocation(other.len()),
            "two subtrees reading one generation are charged once, not per parent"
        );
    }

    /// A superseded overlay is dropped **before** the admission's bound check,
    /// so the transient old+new total cannot evict an unrelated entry that the
    /// permanent set fits.
    #[test]
    fn a_superseded_overlay_does_not_inflate_the_admission_bound() {
        let config = ParseConfig::arkts();
        let (input_key, input_file) = unit("/edit/transient.ets", config, None);
        let small = "export const a = 1;\n";
        let mut large = String::new();
        for index in 0..64 {
            large.push_str(&format!("export const value_{index} = {index};\n"));
        }
        let (first_key, first_file) = overlay("/edit/transient.ets", config, 1, small);
        let (second_key, second_file) = overlay("/edit/transient.ets", config, 2, &large);
        let input_bytes = accounted_bytes_of(&input_key, &input_file);
        let first_bytes = accounted_bytes_of(&first_key, &first_file);
        let second_bytes = accounted_bytes_of(&second_key, &second_file);
        assert!(
            first_bytes < second_bytes,
            "the superseded revision must be the smaller one for the bound to bite"
        );

        // The permanent set (input + newest overlay) fits exactly; the
        // transient set (input + old + new) does not.
        let cache = ParseCache::new(input_bytes + second_bytes);
        cache.admit_or_resident(input_key.clone(), input_file, CacheTier::Probationary);
        cache.admit_or_resident(first_key.clone(), first_file, CacheTier::Probationary);
        cache.admit_or_resident(second_key.clone(), second_file, CacheTier::Probationary);

        assert_eq!(
            cache.evictions(),
            0,
            "the superseded overlay was refunded before the bound was enforced"
        );
        assert_eq!(cache.len(), 2, "published input and the newest overlay");
        assert!(
            cache.get(&input_key, "export const value = 1;").is_some(),
            "the transient old+new total must not evict the published input"
        );
        assert!(cache.get(&first_key, small).is_none());
        assert!(cache.get(&second_key, &large).is_some());
        assert_eq!(cache.resident_bytes(), input_bytes + second_bytes);
        assert_indexes_consistent(&cache);
    }

    /// A generation under **another config** is not the same pair, so it is not
    /// superseded: the predecessor lookup is per `(path, config)`, and a config
    /// move has to be able to reach its own newest parse.
    #[test]
    fn an_overlay_revision_only_supersedes_its_own_config() {
        let cache = ParseCache::new(usize::MAX);
        let (arkts_key, arkts_file) =
            overlay("/edit/b.ets", ParseConfig::arkts(), 1, "const a = 1;\n");
        let (typescript_key, typescript_file) = overlay(
            "/edit/b.ets",
            ParseConfig::typescript(),
            1,
            "const a = 1;\n",
        );
        let (newer_arkts_key, newer_arkts_file) =
            overlay("/edit/b.ets", ParseConfig::arkts(), 2, "const a = 2;\n");

        cache.admit_or_resident(arkts_key.clone(), arkts_file, CacheTier::Probationary);
        cache.admit_or_resident(
            typescript_key.clone(),
            typescript_file,
            CacheTier::Probationary,
        );
        cache.admit_or_resident(
            newer_arkts_key.clone(),
            newer_arkts_file,
            CacheTier::Probationary,
        );

        assert_eq!(cache.len(), 2, "one generation per config");
        assert!(cache.get(&arkts_key, "const a = 1;\n").is_none());
        assert!(
            cache.get(&typescript_key, "const a = 1;\n").is_some(),
            "the other config's generation is untouched"
        );
        assert!(cache.get(&newer_arkts_key, "const a = 2;\n").is_some());
        assert_indexes_consistent(&cache);
    }
}
