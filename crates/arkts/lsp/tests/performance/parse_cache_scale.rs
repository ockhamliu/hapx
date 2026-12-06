//! the `ParseCache`'s edit lookup, invalidation and eviction are
//! index-backed, so their **metadata work** is a function of the entries they
//! actually touch and not of the resident population.
//!
//! Every assertion here is on the cache's own deterministic visit counter
//! (`ParseCache::visited_entries`), never on wall-clock time: the counter makes
//! the complexity claim a testable one. The negative control the issue asks for
//! is the shape of the assertions — a predecessor lookup for one path, an
//! invalidation of an unrelated path and an eviction of `k` entries are each
//! pinned to a number that does **not** move when the unrelated population
//! grows from 1k to 4k to 16k to 64k entries. Putting any of those three
//! operations back on the whole-table scan it replaced makes the corresponding
//! assertion grow with the population and fail (the PR records that
//! fail-before run).
//!
//! The 1k and 4k fixtures run under the default `cargo test`; 16k and 64k are
//! selected with `HAPX_PARSE_CACHE_LAYERS=1k,4k,16k,64k`, mirroring the
//! repository's opt-in convention for the heavy scale layers
//! ([`arkts_lsp_test_support::completion_scale`]). The same four layers are
//! reported by `cargo run --example parse_cache_bench`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::query::{CacheTier, ParseCache, ParseKey, ParsedFile, accounted_bytes_of};
use arkts_lsp::base_db::SourceRootId;
use arkts_lsp::syntax::{ParseConfig, parse_with_config};
use arkts_lsp::text::FileText;
use arkts_lsp_test_support::optin;

/// Selects the fixture sizes: 1k and 4k by default, every named layer when the
/// environment asks for more. A typo is a hard error rather than a silent
/// default, exactly like the completion corpus's selector.
const LAYERS_ENV: &str = "HAPX_PARSE_CACHE_LAYERS";
const DEFAULT_LAYERS: [usize; 2] = [1_000, 4_000];

fn selected_layers() -> Vec<usize> {
    let Some(raw) = std::env::var_os(LAYERS_ENV).filter(|value| !value.is_empty()) else {
        return DEFAULT_LAYERS.to_vec();
    };
    let raw = raw.to_string_lossy().into_owned();
    let mut selected = Vec::new();
    for label in raw
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let population = match label {
            "1k" => 1_000,
            "4k" => 4_000,
            "16k" => 16_000,
            "64k" => 64_000,
            other => {
                optin::fail_missing(&format!("unknown layer {other:?} in {LAYERS_ENV}={raw:?}"))
            }
        };
        if !selected.contains(&population) {
            selected.push(population);
        }
    }
    if selected.is_empty() {
        return DEFAULT_LAYERS.to_vec();
    }
    selected
}

/// The text every fixture file holds: small enough that a 64k fixture is
/// affordable, real enough that the parse is a real parse.
const SOURCE: &str = "export const value = 1;\n";

/// One fixture path: eight zero-padded digits, so every population entry has the
/// same length and therefore exactly the same accounted size.
fn population_path(index: usize) -> String {
    format!("/scale/f{index:08}.ets")
}

fn unit(path: &str, root: Option<SourceRootId>) -> (ParseKey, Arc<ParsedFile>) {
    unit_with_text(path, root, SOURCE, None)
}

/// One parse unit; `file_revision` is what makes two keys for one path (the
/// open-document revisions an edit walks through).
fn unit_with_text(
    path: &str,
    root: Option<SourceRootId>,
    source: &str,
    file_revision: Option<u64>,
) -> (ParseKey, Arc<ParsedFile>) {
    let text: Arc<str> = Arc::from(source);
    let key = ParseKey {
        path: PathBuf::from(path),
        input_revision: None,
        file_revision,
        source_root: root,
        config: ParseConfig::arkts(),
    };
    let parsed = Arc::new(ParsedFile::new(
        Arc::new(parse_with_config(&text, key.config)),
        FileText::from(text),
        Arc::new(key.clone()),
    ));
    (key, parsed)
}

/// A cache holding `population` distinct files under one source root, plus two
/// revisions of `/scale/hot.ets` (the edit path: one path, two keys, the later
/// revision the one an edit supersedes) and a non-resident path for the miss
/// cases.
struct Fixture {
    cache: ParseCache,
    hot: Vec<ParseKey>,
    hot_files: Vec<Arc<ParsedFile>>,
    resident_paths: Vec<PathBuf>,
    root: SourceRootId,
    absent: PathBuf,
}

impl Fixture {
    /// A fixture whose budget holds every entry (`usize::MAX`).
    fn new(population: usize) -> Fixture {
        Fixture::fitted(population, usize::MAX)
    }

    /// A fixture with an explicit budget, for the eviction boundary.
    fn fitted(population: usize, budget: usize) -> Fixture {
        let root = SourceRootId::from_raw(11);
        let cache = ParseCache::new(budget);
        let mut resident_paths = Vec::with_capacity(population);
        for index in 0..population {
            let path = population_path(index);
            let (key, file) = unit(&path, Some(root));
            cache.insert(key, file);
            resident_paths.push(PathBuf::from(path));
        }
        let mut hot = Vec::with_capacity(2);
        let mut hot_files = Vec::with_capacity(2);
        for revision in 1..=2u64 {
            let (key, file) = unit_with_text("/scale/hot.ets", Some(root), SOURCE, Some(revision));
            cache.insert(key.clone(), Arc::clone(&file));
            hot.push(key);
            hot_files.push(file);
        }
        Fixture {
            cache,
            hot,
            hot_files,
            resident_paths,
            root,
            absent: PathBuf::from("/scale/never-parsed.ets"),
        }
    }

    fn hot_path(&self) -> &Path {
        &self.hot[0].path
    }
}

/// The predecessor lookup visits that path's entries and nothing else: two
/// revisions of one path are two visits, an absent path is zero, and neither
/// number moves with the unrelated population. It also still answers with the
/// most recently **used** of that path's revisions.
#[test]
fn the_predecessor_lookup_visits_only_its_own_path() {
    for population in selected_layers() {
        let fixture = Fixture::new(population);
        // Touch the older revision so "most recently used" is not "most
        // recently inserted": a hit moves it ahead of the later revision.
        assert!(fixture.cache.get(&fixture.hot[0], SOURCE).is_some());
        let before = fixture.cache.visited_entries();
        let predecessor = fixture
            .cache
            .most_recent_for(fixture.hot_path(), ParseConfig::arkts())
            .expect("the hot path is resident");
        let visits = fixture.cache.visited_entries() - before;
        assert_eq!(
            visits, 2,
            "n={population}: the hot path has two revisions, so the lookup visits two entries"
        );
        assert!(
            Arc::ptr_eq(&predecessor, &fixture.hot_files[0]),
            "n={population}: the lookup must answer the most recently used revision"
        );

        let before = fixture.cache.visited_entries();
        assert!(
            fixture
                .cache
                .most_recent_for(&fixture.absent, ParseConfig::arkts())
                .is_none()
        );
        assert_eq!(
            fixture.cache.visited_entries() - before,
            0,
            "n={population}: an absent path visits nothing"
        );
        println!(
            "parse_cache_predecessor n={population} visits_present={visits} visits_absent=0 resident={}",
            fixture.cache.len()
        );
    }
}

/// Invalidating one path — or an absent one — visits only that path's entries,
/// and a path's other configurations survive.
#[test]
fn invalidating_a_path_visits_only_that_path() {
    for population in selected_layers() {
        let fixture = Fixture::new(population);
        let before = fixture.cache.visited_entries();
        assert_eq!(fixture.cache.invalidate_path(&fixture.absent), 0);
        assert_eq!(
            fixture.cache.visited_entries() - before,
            0,
            "n={population}: an absent path's invalidation visits nothing"
        );

        let before = fixture.cache.visited_entries();
        assert_eq!(fixture.cache.invalidate_path(fixture.hot_path()), 2);
        let visits = fixture.cache.visited_entries() - before;
        assert_eq!(
            visits, 2,
            "n={population}: dropping the hot path's two revisions visits two entries"
        );
        assert!(
            !fixture.cache.holds_path(fixture.hot_path()),
            "n={population}: the invalidated path is gone"
        );
        assert_eq!(
            fixture
                .cache
                .most_recent_for(&fixture.resident_paths[0], ParseConfig::arkts())
                .map(|file| file.text.text().to_owned()),
            Some(SOURCE.to_owned()),
            "n={population}: an unrelated path survives"
        );
        println!(
            "parse_cache_invalidate n={population} visits_present={visits} visits_absent=0 resident={}",
            fixture.cache.len()
        );
    }
}

/// Evicting `k` entries costs `k` visits — one per entry actually dropped —
/// whatever the cache holds, and the same `k` at every population because the
/// fixture's entries are identical in size and the off-budget entry is the same
/// entry. This is the O(kC) → O(k log C) claim's deterministic pin.
#[test]
fn eviction_visits_follow_the_evicted_count_not_the_population() {
    // The population entries all have the same path length and the same text,
    // so one probe's accounted size is every one of their sizes.
    let (probe, probe_file) = unit(&population_path(0), Some(SourceRootId::from_raw(11)));
    let entry_bytes = accounted_bytes_of(&probe, &probe_file);
    assert!(entry_bytes > 0);
    // The off-budget entry is fixed: a long source, so it can only fit by
    // evicting several population entries.
    let big_source = format!("export const big = \"{}\";\n", "x".repeat(200_000));

    let mut evicted_per_layer = Vec::new();
    for population in selected_layers() {
        let fixture = Fixture::fitted(population, entry_bytes * population);
        let fill = fixture.cache.len();
        assert_eq!(
            fill, population,
            "the fitted budget must hold exactly the population"
        );
        let before = fixture.cache.visited_entries();
        let (big, big_file) =
            unit_with_text("/scale/big.ets", Some(fixture.root), &big_source, None);
        fixture.cache.admit(big, big_file, CacheTier::Probationary);
        let dropped = fill + 1 - fixture.cache.len();
        let visits = fixture.cache.visited_entries() - before;
        assert!(
            dropped >= 2,
            "n={population}: the off-budget entry must evict several entries, dropped={dropped}"
        );
        assert_eq!(
            visits, dropped,
            "n={population}: evicting {dropped} entries costs one visit each, not a walk per victim"
        );
        evicted_per_layer.push(dropped);
        println!(
            "parse_cache_eviction n={population} fill={fill} evicted={dropped} visits={visits}"
        );
    }
    if let Some(first) = evicted_per_layer.first() {
        assert!(
            evicted_per_layer.iter().all(|dropped| dropped == first),
            "the evicted count is a size fact, not a population fact: {evicted_per_layer:?}"
        );
    }
}

/// The empty cache and the budget-0 cache are the boundary: nothing is
/// visited, nothing is answered, and nothing is left behind.
#[test]
fn an_empty_cache_visits_nothing_and_a_zero_budget_keeps_nothing() {
    let cache = ParseCache::new(usize::MAX);
    let absent = Path::new("/scale/never-parsed.ets");
    assert!(
        cache
            .most_recent_for(absent, ParseConfig::arkts())
            .is_none()
    );
    assert_eq!(cache.invalidate_path(absent), 0);
    assert_eq!(cache.invalidate_source_root(SourceRootId::from_raw(3)), 0);
    assert_eq!(cache.visited_entries(), 0);
    assert_eq!(cache.len(), 0);
    assert_eq!(cache.protected_len(), 0);
    assert_eq!(cache.probationary_len(), 0);

    let cache = ParseCache::new(0);
    let root = SourceRootId::from_raw(3);
    let (key, file) = unit("/scale/a.ets", Some(root));
    cache.insert(key.clone(), file);
    assert_eq!(cache.len(), 0);
    assert_eq!(cache.protected_len() + cache.probationary_len(), 0);
    assert!(cache.get(&key, SOURCE).is_none());
    assert!(
        cache
            .most_recent_for(&key.path, ParseConfig::arkts())
            .is_none()
    );
    assert_eq!(cache.invalidate_path(&key.path), 0);
    assert_eq!(cache.invalidate_source_root(root), 0);
}

/// Concurrent replacement and invalidation leave no orphan index row: every
/// mutation runs the cache's own index invariants (a `debug_assert` in test
/// builds), and the answers after the dust settles are exactly the ones the
/// surviving entries deserve.
#[test]
fn concurrent_replacement_and_invalidation_keep_the_indexes_exact() {
    let cache = Arc::new(ParseCache::new(usize::MAX));
    let root = SourceRootId::from_raw(5);
    let paths: Vec<String> = (0..64)
        .map(|index| format!("/scale/c{index:04}.ets"))
        .collect();
    let workers: Vec<_> = (0..4)
        .map(|worker| {
            let cache = Arc::clone(&cache);
            let paths = paths.clone();
            std::thread::spawn(move || {
                for round in 0..8 {
                    for (index, path) in paths.iter().enumerate() {
                        if (index + worker + round) % 3 == 0 {
                            cache.invalidate_path(Path::new(path));
                        } else {
                            let (key, file) = unit(path, Some(root));
                            cache.insert(key, file);
                        }
                    }
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().expect("no worker panics");
    }

    // Every path's index row and its entry agree, whichever way the race left
    // it: `holds_path` reads the path index, `most_recent_for` walks it.
    for path in &paths {
        let resident = cache.holds_path(Path::new(path));
        let found = cache
            .most_recent_for(Path::new(path), ParseConfig::arkts())
            .is_some();
        assert_eq!(
            resident, found,
            "{path}: the index and the entry map must agree"
        );
    }

    let survivors = cache.len();
    let dropped: usize = paths
        .iter()
        .map(|path| cache.invalidate_path(Path::new(path)))
        .sum();
    assert_eq!(
        dropped, survivors,
        "dropping every path drops exactly the survivors"
    );
    assert_eq!(cache.len(), 0, "every path was invalidated");
    assert!(!cache.holds_path(Path::new(&paths[0])));
    cache.clear();
    assert_eq!(cache.len(), 0);
    assert_eq!(cache.protected_len() + cache.probationary_len(), 0);
}

/// A parse the cache evicted is still valid for whoever holds it: eviction
/// changes what the next request recomputes, never an answer already handed
/// out, and the cache can prove it no longer pins it.
#[test]
fn an_evicted_parse_stays_valid_for_its_holder() {
    let cache = ParseCache::new(usize::MAX);
    let (key, file) = unit("/scale/held.ets", Some(SourceRootId::from_raw(9)));
    let output = Arc::clone(&file.output);
    cache.insert(key.clone(), Arc::clone(&file));
    assert!(cache.holds_parse(&output));
    cache.clear();
    assert!(!cache.holds_parse(&output), "the cache no longer holds it");
    assert_eq!(file.text.text(), SOURCE, "the holder still reads its text");
    assert!(
        Arc::strong_count(&output) >= 1,
        "the holder still owns its parse"
    );
    assert!(cache.get(&key, SOURCE).is_none(), "and a lookup misses");
}
