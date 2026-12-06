//! Structural guard for the analysis layer's **lowering seam** (task
//! `R2-QUERY-KEY-VALUE-UNIFIED`, workstream A's A5 pin).
//!
//! `R2-QUERY-SEAM-UNIFY` measured one duplicate in this layer: a request that
//! loaded a file and then type-checked it lowered that file's `ItemTree` and
//! `DefMap` **twice**, because `BodyMap::lower_inner` built its own pair while
//! the `LoadedModule` for the same file already held one. The fix made the pair
//! a **value** ([`arkts_lsp::analysis::query::LoweredFile`]) with one
//! constructing site ([`LoweredFile::lower_inner`]) and one memo
//! (the host-owned [`SemanticCache`], asked only through
//! [`AnalysisSnapshot::lowering_of`] for the pair and through
//! [`AnalysisSnapshot::semantic_summary_of`] for the pair **and** the binder
//! bundle a load carries — ), and every other reader takes the pair
//! from there. A convention would decay back; this file pins it.
//!
//! # What is pinned
//!
//! 1. **Every production site that constructs a lowering** — a call to
//!    `ItemTree::lower`/`_counted`, `DefMap::lower`/`_counted`, or a `BodyMap`
//!    lowering entry — is in [`LOWERING_SITES`], and every entry in that ledger
//!    is a site the scan really finds. The comparison is a set equality over
//!    `(call, file, count)`, so a **new** call in an existing file reddens too,
//!    which is exactly the shape the duplicate had: `body.rs` lowering its own
//!    `ItemTree` next to `module_graph.rs`'s.
//! 2. **Every production site that enters the shared lowering** (`.lowering_of(`
//!    and `.semantic_summary_of(`) is in [`LOWERING_ENTRIES`], with the same
//!    equality. This is the "derived lowering can only be entered at its
//!    registered site" half: the snapshot's two methods are the entrances into
//!    the host-owned semantic cache, and the readers that may use them are
//!    enumerated rather than discovered per request.
//! 3. **The host revision moves in one place** ([`REVISION_BUMPS`]): the bare
//!    `self.revision += 1` statements A2 collapsed into `bump_revision` may not
//!    come back.
//!
//! # What the scan measures
//!
//! * scope: every `*.rs` under `src/`, recursively;
//! * **comments and in-file `#[cfg(test)]` modules are stripped first** — a doc
//!   link is not a call, and an in-file unit test that constructs a lowering to
//!   check its semantics is a test consumer, not a production site;
//! * a **site** is one occurrence of the registered call spelling, counted per
//!   file;
//! * string literals are kept, like `tests/architecture/api_ledger.rs`'s scanner: the
//!   spellings this guard registers end in `(` and do not occur in a string in
//!   `src/` today, and a guard that had to parse Rust to be sure would be a
//!   second compiler rather than a pin.
//!
//! # Mutation evidence
//!
//! Reintroducing the duplicate — `LoadedModule::build` lowering its own
//! `ItemTree` from the parse instead of taking the memo's pair — reddens
//! [`every_production_lowering_site_is_registered`] with
//! `unregistered: ItemTree::lower( in src/analysis/module_graph.rs (1 site)`.
//! Deleting one ledger entry reddens the
//! same test from the other direction (`stale: …`), so the equality cannot be
//! satisfied by an allowlist that only grows.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// One registered production site: the call spelling, the file it is allowed
/// in, how many occurrences that file holds, and why they are there.
struct Site {
    /// The call spelling the scan counts, verbatim (including `(`).
    call: &'static str,
    /// Path relative to the crate root, e.g. `src/analysis/query.rs`.
    path: &'static str,
    /// How many occurrences of `call` the file holds in production code.
    sites: usize,
    /// Why this file is allowed to have them.
    reason: &'static str,
}

/// Every production site that **constructs** a derived lowering.
///
/// After `R2-QUERY-KEY-VALUE-UNIFIED` there is exactly one: `LoweredFile`'s
/// private `lower_inner`, at the two call spellings the counted and uncounted
/// forms of `ItemTree::lower`/`DefMap::lower` are written with. Every other
/// reader of a file's lowering — the module graph's load, the body lowering,
/// the check pipeline's type stage, the inference façades — takes the pair from
/// the memo or from [`LoweredFile::lower`], which is why no other file appears.
const LOWERING_SITES: &[Site] = &[
    Site {
        call: "ItemTree::lower(",
        path: "src/analysis/query.rs",
        sites: 1,
        reason: "LoweredFile::lower_inner's uncounted branch — the one construction of an ItemTree lowering",
    },
    Site {
        call: "ItemTree::lower_counted(",
        path: "src/analysis/query.rs",
        sites: 1,
        reason: "LoweredFile::lower_inner's counted branch — the same one site, one line above",
    },
    Site {
        call: "DefMap::lower(",
        path: "src/analysis/query.rs",
        sites: 1,
        reason: "LoweredFile::lower_inner — a DefMap may only be lowered from the tree lowered beside it",
    },
    Site {
        call: "DefMap::lower_counted(",
        path: "src/analysis/query.rs",
        sites: 1,
        reason: "LoweredFile::lower_inner's counted branch, one line above the uncounted one",
    },
    Site {
        call: "ItemTree::lower(",
        path: "src/resolution/ambient/scan.rs",
        sites: 1,
        reason: "the SDK ambient surface's re-export table, built while `SdkModel` is constructed — before any `AnalysisSnapshot` exists, so the analysis layer's `LoweredFile`/lowering memo is not reachable from `resolution`. It reuses `ItemTree::lower` deliberately, so the ambient path and `module_graph::resolve_export` follow ONE export table instead of two readers of the same clauses (`R1-AMBIENT-REEXPORT`); no `DefMap` is built there",
    },
    Site {
        call: "pub fn lower_from(",
        path: "src/analysis/body.rs",
        sites: 1,
        reason: "the definition of the counter-free body-lowering entry — the body lowering reads a pair, it never constructs one, so `BodyMap::lower_from` has exactly one definition and it is here",
    },
    Site {
        call: "BodyMap::lower_from(",
        path: "src/analysis/infer.rs",
        sites: 1,
        reason: "type_in_parse's counter-free branch (the snapshot-less kernel façade expr_type_at)",
    },
    Site {
        call: "BodyMap::lower_from(",
        path: "src/analysis/ty/diagnostics/mod.rs",
        sites: 1,
        reason: "type_diagnostics_inner's counter-free branch (the snapshot-less type_diagnostics)",
    },
    Site {
        call: "pub fn lower_counted_from(",
        path: "src/analysis/body.rs",
        sites: 1,
        reason: "the definition of the counted body-lowering entry — one definition, one call spelling",
    },
    Site {
        call: "BodyMap::lower_counted_from(",
        path: "src/analysis/snapshot.rs",
        sites: 1,
        reason: "build_body_map's cold branch, reached by AnalysisSnapshot::body_map_of and type_stage_diagnostics_and_body — the counted body lowering runs exactly where the host-owned body stage owns the key ()",
    },
    Site {
        call: "BodyMap::lower_counted_reusing(",
        path: "src/analysis/snapshot.rs",
        sites: 1,
        reason: "build_body_map's incremental branch: the same body stage, with the previous generation's per-owner reuse source ( slice 1)",
    },
    Site {
        call: "pub fn lower_counted_reusing(",
        path: "src/analysis/body.rs",
        sites: 1,
        reason: "the definition of the per-owner reuse entry — one definition, beside the counted body entry it wraps",
    },
    Site {
        call: "BodyMap::lower(",
        path: "src/analysis/body.rs",
        sites: 0,
        reason: "registered at zero on purpose: BodyMap::lower is the snapshot-less constructor, and no production reader may call it — a snapshot-driven reader has a lowering in hand (R2-QUERY-KEY-VALUE-UNIFIED)",
    },
    Site {
        call: "ItemTree::lower(",
        path: "src/analysis/semantics/scope.rs",
        sites: 0,
        reason: "registered at zero on purpose: the semantic facade () binds a scope from the parse's own clause table and never constructs a lowering; a facade that needs a derived value asks the snapshot's registered entries",
    },
    Site {
        call: "DefMap::lower(",
        path: "src/analysis/semantics/scope.rs",
        sites: 0,
        reason: "registered at zero on purpose: the facade may not lower a file of its own — the DefMap is read from the same snapshot entry as the ItemTree",
    },
    Site {
        call: "BodyMap::lower(",
        path: "src/analysis/semantics/scope.rs",
        sites: 0,
        reason: "registered at zero on purpose: the facade answers scope, not bodies; a body map is only reachable through the snapshot's body entry",
    },
];

/// Every production site that enters the **shared** lowering: the snapshot's
/// lowering entry and the summary entry that reaches the same **host-owned**
/// store beside a binder bundle.
///
/// The definition file is `src/analysis/snapshot.rs`; the readers are the
/// module graph's load (a load shares the pair with a later check of the same
/// file) and the two snapshot-driven type pipelines. A further reader is not
/// forbidden — it is a decision that has to be recorded here, which is what
/// keeps "one lowering per file" a fact about the call graph.
const LOWERING_ENTRIES: &[Site] = &[
    Site {
        call: "pub fn lowering_of(",
        path: "src/analysis/snapshot.rs",
        sites: 1,
        reason: "the definition of AnalysisSnapshot::lowering_of — the pair's one entrance, read by the two type pipelines",
    },
    Site {
        call: "pub fn semantic_summary_of(",
        path: "src/analysis/snapshot.rs",
        sites: 1,
        reason: "the definition of AnalysisSnapshot::semantic_summary_of — the same memo's second entrance (), reached by a load because a load needs the binder bundle beside the pair; the pair it returns is the one lowering_of would have returned",
    },
    Site {
        call: ".body_map_of(",
        path: "src/features/hover.rs",
        sites: 1,
        reason: "inherited hover documentation needs the class heritage row (`CustomComponent` for a struct) before it can answer the base member's document; the reader only runs after the declaration's own block has no documentation",
    },
    Site {
        call: ".semantic_summary_of(",
        path: "src/analysis/snapshot.rs",
        sites: 1,
        reason: "binder_scope_of asks the same summary entry for the **binder bundle** (): a facade scope is the module load's `Arc<Scope>`, not a second `bind_module`, so the request reads one lowering and one binder per parse",
    },
    Site {
        call: ".semantic_summary_of(",
        path: "src/analysis/module_graph.rs",
        sites: 1,
        reason: "ModuleGraph::load_uncached takes the pair **and** the binder bundle from the host's summary entry, so a load and a later check of one file still share one lowering ()",
    },
    Site {
        call: ".lowering_of(",
        path: "src/analysis/module_graph.rs",
        sites: 0,
        reason: "registered at zero on purpose: since  a load goes through semantic_summary_of, which reaches the same memo; a direct .lowering_of( here would take the pair without the binder it must build",
    },
    Site {
        call: ".lowering_of(",
        path: "src/analysis/check.rs",
        sites: 1,
        reason: "the check pipeline lowers the struct member bodies shared by SDK exception and unresolved-name diagnostics",
    },
    Site {
        call: ".lowering_of(",
        path: "src/analysis/missing_exports.rs",
        sites: 1,
        reason: "the missing-named-export rule () reads the importer's lowered import/export table in the resolution stage, before the type stage would lower it; it takes the one memoized pair rather than constructing a second ItemTree",
    },
    Site {
        call: ".lowering_of(",
        path: "src/analysis/infer.rs",
        sites: 0,
        reason: "registered at zero on purpose: since  the snapshot-driven inference façade takes the shared body map instead of the pair",
    },
    Site {
        call: "pub fn body_map_of(",
        path: "src/analysis/snapshot.rs",
        sites: 1,
        reason: "the definition of AnalysisSnapshot::body_map_of — the body stage's one entrance into the host-owned semantic cache ()",
    },
    Site {
        call: ".body_map_of(",
        path: "src/analysis/check.rs",
        sites: 0,
        reason: "registered at zero on purpose: since  round 2 the check pipeline enters at type_stage_diagnostics_and_body, which reaches the same body map and then the type-stage cache; the typed restriction () reuses that stage's returned map instead of asking again",
    },
    Site {
        call: "pub fn type_stage_diagnostics_and_body(",
        path: "src/analysis/snapshot.rs",
        sites: 1,
        reason: "the definition of AnalysisSnapshot::type_stage_diagnostics_and_body — the type stage's body-returning entrance, so the typed restriction () shares the map the type answer was built over",
    },
    Site {
        call: ".type_stage_diagnostics_and_body(",
        path: "src/analysis/check.rs",
        sites: 1,
        reason: "the check pipeline's type stage takes the shared body map and the dependency-proven type-stage result, and hands the same map to the typed restriction () so the latter adds no body query ( round 2)",
    },
    Site {
        call: ".body_map_of(",
        path: "src/analysis/infer.rs",
        sites: 2,
        reason: "the snapshot-driven inference façade reads the same shared body map from both surface_type_in_file and expr_type_in_file_inner ()",
    },
    Site {
        call: ".body_map_of(",
        path: "src/analysis/hints/mod.rs",
        sites: 1,
        reason: "the inlay-hint scan () walks the file's bodies to find the declarators and calls its range covers; the type and signature facts themselves come from the shared inference façade, so this reads the same body map once per request instead of lowering a second one",
    },
];

/// The host may move its revision in one place.
///
/// A2 collapsed nine bare `self.revision += 1` statements into
/// `AnalysisHost::bump_revision`, which is where the invariant "every
/// snapshot-visible change moves the revision, and a snapshot pair sharing one
/// revision does not disagree" is now enforced once. The scan is textual, so it
/// sees the *field name* rather than the type: `src/base_db/inputs.rs` holds a
/// `revision` counter of its own (`Inputs`' input-store revision, a different
/// value on a different type) and is registered here for that reason. Every
/// other site is `AnalysisHost`'s, and a new one reddens.
const REVISION_BUMPS: &[Site] = &[
    Site {
        call: "self.revision += 1",
        path: "src/analysis/host.rs",
        sites: 0,
        reason: "registered at zero: the host revision moves through `bump_revision` alone, so a bare increment in this file is the nine-statement shape A2 retired",
    },
    Site {
        call: "self.revision += 1",
        path: "src/base_db/inputs.rs",
        sites: 1,
        reason: "name collision: `Inputs`' own input-store revision counter, not AnalysisHost::revision (the scan sees the field, not the type)",
    },
    Site {
        call: "self.revision += 1",
        path: "src/shared_host/session.rs",
        sites: 1,
        reason: "name collision (): `ClientSession`'s per-connection overlay revision, moved only by `bump_overlay_revision`; it is not `AnalysisHost::revision` (the scan sees the field, not the type)",
    },
];

#[test]
fn every_production_lowering_site_is_registered() {
    assert_ledger_agrees(LOWERING_SITES, LOWERING_CALLS, LOWERING_LEDGER_HINT);
}

#[test]
fn every_production_lowering_entry_is_registered() {
    assert_ledger_agrees(LOWERING_ENTRIES, LOWERING_ENTRY_CALLS, LOWERING_ENTRY_HINT);
}

#[test]
fn the_host_revision_moves_in_one_place() {
    assert_ledger_agrees(REVISION_BUMPS, REVISION_CALLS, REVISION_HINT);
}

/// The set equality, with a message that names both directions: what the scan
/// found that the ledger does not allow, and what the ledger claims that the
/// scan no longer finds.
fn assert_ledger_agrees(ledger: &[Site], vocabulary: &[&str], hint: &str) {
    let registered = registered(ledger);
    let scanned = scanned(ledger, vocabulary);
    let unregistered: Vec<String> = scanned
        .iter()
        .filter(|(key, count)| registered.get(*key) != Some(*count))
        .map(|(key, count)| format!("{key} ({count} sites)"))
        .collect();
    let stale: Vec<String> = registered
        .iter()
        .filter(|(key, count)| scanned.get(*key) != Some(*count))
        .map(|(key, count)| format!("{key} (the ledger says {count})"))
        .collect();
    assert!(
        unregistered.is_empty() && stale.is_empty(),
        "{hint}\nunregistered: {unregistered:#?}\nstale: {stale:#?}"
    );
}

const LOWERING_LEDGER_HINT: &str = "a production lowering site is not registered (or a ledger entry went \
     stale): constructing a file's ItemTree/DefMap belongs to LoweredFile::lower_inner alone — read \
     the pair from AnalysisSnapshot::lowering_of (memoized per parse) or from LoweredFile::lower, and \
     update LOWERING_SITES deliberately if a new constructor is really wanted";

const LOWERING_ENTRY_HINT: &str = "a production reader of the shared lowering is not registered: the \
     host-owned semantic cache is the one store and lowering_of/semantic_summary_of are its only \
     entrances (R2-QUERY-KEY-VALUE-UNIFIED, host-owned since ) — add the reader to \
     LOWERING_ENTRIES with its reason, or take the pair from the caller instead";

const REVISION_HINT: &str = "the host revision moved outside AnalysisHost::bump_revision: call the \
     helper, or record the new site in REVISION_BUMPS with its reason";

/// The ledger's `(call, file, count)` set. Every entry must carry a reason:
/// this is the same bargain `tests/architecture/api_ledger.rs` makes, so a site cannot be
/// registered without saying why it may exist.
fn registered(ledger: &[Site]) -> BTreeMap<String, usize> {
    let mut registered = BTreeMap::new();
    for site in ledger {
        assert!(
            !site.reason.trim().is_empty(),
            "{} in {} needs a reason",
            site.call,
            site.path
        );
        let key = format!("{} in {}", site.call, site.path);
        let previous = registered.insert(key.clone(), site.sites);
        assert!(
            previous.is_none(),
            "the ledger names `{key}` twice: one entry per (call, file) pair"
        );
    }
    registered
}

/// The **vocabulary** of the lowering seam: every call spelling the scan
/// surveils, held independently of [`LOWERING_SITES`]'s per-file rows.
///
/// This list exists because deriving the vocabulary from the rows is a hole: a
/// scan that only searches the spellings the ledger still names stops searching
/// a spelling the moment its last row is deleted, and the stale check then
/// compares the ledger with itself. Deleting the single `DefMap::lower(` row
/// would leave the guard green even after a real second `DefMap::lower(tree)`
/// was added to `module_graph.rs`. [`every_lowering_call_spelling_is_surveilled`]
/// closes it from both sides: every entry here must have at least one row in
/// [`LOWERING_SITES`], and every row's spelling must be here.
const LOWERING_CALLS: &[&str] = &[
    "ItemTree::lower(",
    "ItemTree::lower_counted(",
    "DefMap::lower(",
    "DefMap::lower_counted(",
    "BodyMap::lower(",
    "BodyMap::lower_from(",
    "BodyMap::lower_counted_from(",
    "BodyMap::lower_counted_reusing(",
    "pub fn lower_from(",
    "pub fn lower_counted_from(",
    "pub fn lower_counted_reusing(",
];

/// The entry ledger's vocabulary: the ways into the shared lowering.
const LOWERING_ENTRY_CALLS: &[&str] = &[
    ".lowering_of(",
    "pub fn lowering_of(",
    ".semantic_summary_of(",
    "pub fn semantic_summary_of(",
    ".body_map_of(",
    "pub fn body_map_of(",
    ".type_stage_diagnostics_and_body(",
    "pub fn type_stage_diagnostics_and_body(",
];

/// The revision ledger's vocabulary: the increment A2 collapsed.
const REVISION_CALLS: &[&str] = &["self.revision += 1"];

/// What the scan really finds for the seam's vocabulary.
///
/// The vocabulary is [`LOWERING_CALLS`], not the ledger's rows, so deleting a
/// row cannot retire its spelling from surveillance. A registered spelling ends
/// in `(`, which is what makes it a call.
///
/// Every ledgered file is reported **zero included**, so `sites: 0` is a
/// prohibition on that file rather than a hole in the set: a registered call
/// that appears in a second file is reported too (unregistered), and a file
/// that stopped containing a registered call reddens instead of quietly leaving
/// the set.
fn scanned(ledger: &[Site], vocabulary: &[&str]) -> BTreeMap<String, usize> {
    let sources = production_code();
    let mut found: BTreeMap<String, usize> = BTreeMap::new();
    for site in ledger {
        let count = sources
            .get(site.path)
            .map(|text| text.matches(site.call).count())
            .unwrap_or(0);
        found.insert(format!("{} in {}", site.call, site.path), count);
    }
    for call in vocabulary {
        for (path, text) in &sources {
            let count = text.matches(call).count();
            let key = format!("{call} in {path}");
            if count > 0 && !found.contains_key(&key) {
                found.insert(key, count);
            }
        }
    }
    found
}

/// Every ledger's **vocabulary** is pinned independently of its per-file rows.
///
/// A spelling that no row registers is a hole in the surveillance; a row whose
/// spelling left the vocabulary would be searched only by itself. With the
/// vocabulary derived from the rows, deleting the single `DefMap::lower(` row
/// would retire that spelling from the scan, and a real second
/// `DefMap::lower(tree)` in `module_graph.rs` would then stay green.
#[test]
fn every_ledger_vocabulary_is_surveilled() {
    for (name, ledger, vocabulary) in [
        ("LOWERING_SITES", LOWERING_SITES, LOWERING_CALLS),
        ("LOWERING_ENTRIES", LOWERING_ENTRIES, LOWERING_ENTRY_CALLS),
        ("REVISION_BUMPS", REVISION_BUMPS, REVISION_CALLS),
    ] {
        let mut registered: Vec<&str> = ledger.iter().map(|site| site.call).collect();
        registered.sort_unstable();
        registered.dedup();
        let mut vocabulary = vocabulary.to_vec();
        vocabulary.sort_unstable();
        let unregistered: Vec<&&str> = vocabulary
            .iter()
            .filter(|call| !registered.contains(*call))
            .collect();
        let unlisted: Vec<&&str> = registered
            .iter()
            .filter(|call| !vocabulary.contains(call))
            .collect();
        assert!(
            unregistered.is_empty() && unlisted.is_empty(),
            "{name}'s vocabulary and its rows must name the same call spellings: a \
             spelling with no row is not surveilled, and a row outside the vocabulary \
             is searched only by itself.\nunregistered: {unregistered:#?}\nunlisted: {unlisted:#?}"
        );
    }
}

/// Every `src/**.rs` file, comments and in-file `#[cfg(test)]` modules removed.
fn production_code() -> BTreeMap<String, String> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rust_files(&root.join("src"), &mut files);
    files.sort();
    files
        .into_iter()
        .filter_map(|path| {
            let relative = path
                .strip_prefix(&root)
                .expect("a path under the crate root")
                .to_string_lossy()
                .replace('\\', "/");
            // The shared scanner (`R2-TEST-SOURCE-SCAN-SHARED`) behind the
            // process-wide read cache: this guard, the structure
            // guard, the API ledger and the layer guard all normalize source
            // the same way, and one test process reads each file once. A file
            // that cannot be read is still skipped, as before.
            let source = arkts_lsp_test_support::source_scan::source_code(&path).ok()?;
            Some((relative, source.code().to_string()))
        })
        .collect()
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}
