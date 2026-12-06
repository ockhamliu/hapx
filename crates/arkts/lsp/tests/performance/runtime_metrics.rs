//! The runtime memory-metrics contract.
//!
//! This file is the contract's executable half. It drives the **production**
//! path — the owning modules' own accounting, [`arkts_lsp::metrics::collect`],
//! the server's `arkts/runtimeStats` request and the session's configured
//! level — rather than a mock of it, and it pins the four things the contract
//! promises:
//!
//! 1. **the numbers are the owning modules' numbers** — every basic field is
//!    compared against the accessor that owns it on one frozen fixture, so the
//!    document cannot drift from the state it describes;
//! 2. **reading a metric changes no answer** — provider reads, the parse
//!    cache's entries/bytes/hits/evictions and the parsed allocation itself are
//!    identical before and after a table of snapshots at every level;
//! 3. **`off` reads nothing and `unavailable` is never a zero** — an `off`
//!    document reports every field unavailable with a reason, a level-gated
//!    field names its level, a producer that holds nothing says so, and a
//!    failed OS reading keeps its reason all the way into JSON;
//! 4. **the request is a read-only entry of its own** — `arkts/runtimeStats`
//!    answers the contract document, refuses a nonsense level without taking
//!    the session down, never arms or changes the periodic sampler, and the
//!    session still shuts down cleanly.
//!
//! The fixture is hermetic: a [`MemLoaderIo`] holds the "disk", the project is
//! the shared in-memory ArkUI fixture, and no test reads a developer's DevEco
//! installation or spawns a subprocess.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use arkts_lsp::Level;
use arkts_lsp::ServerConfig;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::query::{ParseCache, ParseKey, ParsedFile, QueryKind};
use arkts_lsp::base_db::{Inputs, MemLoaderIo};
use arkts_lsp::metrics::collect::{
    Gauges, ProcessReading, RequestGauges, assemble, off_reason, read,
};
use arkts_lsp::metrics::contract::{Cost, Metric, Unit};
use arkts_lsp::metrics::proc::{ProcessReader, STD_PROCESS_READER, StdProcessReader};
use arkts_lsp::metrics::{RuntimeStats, now_millis};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{ParseConfig, parse_with_config};
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::arkui::arkui;
use arkts_lsp_test_support::protocol::{
    INITIALIZE_ID, await_preload, initialize_request, initialized, receive_response,
    receive_result, request as protocol_request, shutdown_session, spawn_server_with_io,
};
use arkts_lsp_test_support::sdk_fixture::Materialized;
use arkts_lsp_test_support::snapshot::empty_project;
use lsp_server::Connection;
use serde_json::json;

/// The request method the contract's explicit snapshot uses.
const RUNTIME_STATS_METHOD: &str = "arkts/runtimeStats";

// ------------------------------------------------------------------- fixture

const MAIN: &str = "/metrics/project/entry/src/main/ets/main.ets";
const LIB: &str = "/metrics/project/entry/src/main/ets/lib.ets";

const MAIN_TEXT: &str = "const main: number = 1;\n";
const LIB_TEXT: &str = "export const lib: string = 'x';\n";

/// A host with a parse cache this test controls, two open documents and no
/// project at all.
fn fixture_host() -> (AnalysisHost, Arc<ParseCache>, Arc<MemLoaderIo>) {
    let io = Arc::new(MemLoaderIo::new());
    let cache = Arc::new(ParseCache::new(usize::MAX));
    let mut host = AnalysisHost::with_loader_io(
        empty_project("runtime-metrics"),
        Arc::new(SdkModel::empty()),
        Arc::clone(&io) as Arc<dyn arkts_lsp::base_db::LoaderIo>,
    )
    .with_parse_cache(Arc::clone(&cache));
    host.open(Document::new(path_to_uri(Path::new(MAIN)), 1, MAIN_TEXT));
    host.open(Document::new(path_to_uri(Path::new(LIB)), 2, LIB_TEXT));
    (host, cache, io)
}

/// Insert one real parse for `path` into `cache` under a fresh key.
fn warm_cache(cache: &ParseCache, path: &str, text: &str) {
    let config = ParseConfig::arkts();
    let key = ParseKey {
        path: PathBuf::from(path),
        input_revision: Some(1),
        file_revision: Some(1),
        source_root: None,
        config,
    };
    let parsed = Arc::new(ParsedFile::new(
        Arc::new(parse_with_config(text, config)),
        text.into(),
        Arc::new(key.clone()),
    ));
    cache.insert(key, parsed);
}

fn value_of(document: &RuntimeStats, section: &str, field: &str) -> serde_json::Value {
    let value: serde_json::Value =
        serde_json::from_str(&document.to_json().expect("a document serializes"))
            .expect("the document is JSON");
    value[section][field].clone()
}

fn measured(document: &RuntimeStats, section: &str, field: &str) -> Option<u64> {
    value_of(document, section, field)["value"].as_u64()
}

// ------------------------------------------- 1. the numbers are the owners'

/// Every basic field equals the accessor that owns it, on one frozen fixture.
///
/// This is the contract's "基础字段在同一输入下与业务状态一致" criterion: the
/// document is compared field by field against the production accessors, so a
/// drift is a red test rather than a plausible-looking number.
#[test]
fn basic_fields_are_the_owning_modules_own_numbers() {
    let (host, cache, _io) = fixture_host();
    warm_cache(&cache, MAIN, MAIN_TEXT);
    warm_cache(&cache, LIB, LIB_TEXT);
    // Two lookups for the warm entry: both hit, and the second answers from the
    // same allocation.
    let config = ParseConfig::arkts();
    let key = ParseKey {
        path: PathBuf::from(MAIN),
        input_revision: Some(1),
        file_revision: Some(1),
        source_root: None,
        config,
    };
    let first = cache.get(&key, MAIN_TEXT).expect("the warmed entry hits");
    let second = cache
        .get(&key, MAIN_TEXT)
        .expect("the warmed entry hits again");
    assert!(Arc::ptr_eq(&first, &second));

    let document = read(
        Level::Deep,
        &host,
        RequestGauges::new(4, 0, 0),
        &STD_PROCESS_READER,
        now_millis(),
    );
    let inputs = host.inputs().stats();
    let host_stats = host.metrics_stats();
    let cache_stats = cache.stats();
    let segments = cache.segment_stats();

    assert_eq!(
        measured(&document, "vfs", "known_files"),
        Some(host.vfs().len() as u64)
    );
    assert_eq!(
        measured(&document, "vfs", "uri_bytes"),
        Some(host.vfs().uri_bytes() as u64)
    );
    assert_eq!(
        measured(&document, "vfs", "open_documents"),
        Some(host_stats.open_documents as u64)
    );
    assert_eq!(
        measured(&document, "vfs", "open_document_text_bytes"),
        Some(host_stats.open_document_text_bytes as u64)
    );
    assert_eq!(
        measured(&document, "vfs", "published_files"),
        Some(inputs.files as u64)
    );
    assert_eq!(
        measured(&document, "vfs", "published_file_text_bytes"),
        Some(inputs.text_bytes as u64)
    );
    assert_eq!(
        measured(&document, "vfs", "published_dirs"),
        Some(inputs.dirs as u64)
    );
    assert_eq!(
        measured(&document, "parse_cache", "entries"),
        Some(cache_stats.entries as u64)
    );
    assert_eq!(
        measured(&document, "parse_cache", "accounted_bytes"),
        Some(cache_stats.accounted_bytes as u64)
    );
    assert_eq!(
        measured(&document, "parse_cache", "budget_bytes"),
        Some(cache.budget_bytes() as u64)
    );
    assert_eq!(
        measured(&document, "parse_cache", "hits"),
        Some(cache.hits() as u64)
    );
    assert_eq!(
        measured(&document, "parse_cache", "evictions"),
        Some(cache.evictions() as u64)
    );
    assert_eq!(
        measured(&document, "parse_cache", "protected_entries"),
        Some(segments.protected_entries as u64)
    );
    assert_eq!(
        measured(&document, "parse_cache", "protected_bytes"),
        Some(segments.protected_bytes as u64)
    );
    assert_eq!(
        measured(&document, "parse_cache", "probationary_entries"),
        Some(segments.probationary_entries as u64)
    );
    assert_eq!(
        measured(&document, "analysis", "workspace_index_builds"),
        Some(host.workspace_index_builds() as u64)
    );
    assert_eq!(
        measured(&document, "requests", "workers"),
        Some(4),
        "the pool gauges are the caller's own reading"
    );
    assert_eq!(measured(&document, "requests", "queued"), Some(0));
    assert_eq!(document.revision, host.revision());
    assert!(document.is_consistent());

    // The open-document total is the sum of the open texts, not a constant.
    assert_eq!(
        host_stats.open_document_text_bytes,
        MAIN_TEXT.len() + LIB_TEXT.len()
    );
    // Two hits were counted for the two lookups above; the entry count and the
    // hit count are different facts and neither is derived from the other.
    assert_eq!(cache.hits(), 2);
    assert_eq!(cache_stats.entries, 2);
    // The accounted bytes are an estimate, never an allocator reading.
    assert_eq!(
        value_of(&document, "parse_cache", "accounted_bytes")["quantity"],
        json!("estimated")
    );
}

// ------------------------------------- 2. reading changes no business result

/// A table of snapshots at every level moves no provider read, no cache entry,
/// no counter and no parsed allocation.
///
/// The cache's entries are compared before and after, the provider's own load
/// log is compared before and after, and the parsed `Arc<ParsedFile>` handed
/// back by the cache is compared **by pointer**: if a snapshot had evicted,
/// re-parsed or re-admitted anything, at least one of the three would move.
#[test]
fn a_snapshot_reads_nothing_and_moves_no_business_state() {
    let (host, cache, io) = fixture_host();
    warm_cache(&cache, MAIN, MAIN_TEXT);
    let config = ParseConfig::arkts();
    let key = ParseKey {
        path: PathBuf::from(MAIN),
        input_revision: Some(1),
        file_revision: Some(1),
        source_root: None,
        config,
    };
    let before = cache.get(&key, MAIN_TEXT).expect("warm hit");
    let stats_before = cache.stats();
    let segments_before = cache.segment_stats();
    let reads_before = io.log().len();
    let provider_reads_before = host.snapshot().provider_reads();
    let vfs_before = host.vfs().len();
    let inputs_before = host.inputs().stats();

    for level in [Level::Off, Level::Basic, Level::Detailed, Level::Deep] {
        let document = read(
            level,
            &host,
            RequestGauges::new(2, 5, 1),
            &STD_PROCESS_READER,
            now_millis(),
        );
        assert!(document.is_consistent(), "{level:?}");
        assert_eq!(document.level, level);
    }
    // Reading twice at the deepest level is still a read.
    let _ = read(
        Level::Deep,
        &host,
        RequestGauges::new(2, 5, 1),
        &STD_PROCESS_READER,
        now_millis(),
    );

    assert_eq!(cache.stats(), stats_before, "the cache's totals moved");
    assert_eq!(
        cache.segment_stats(),
        segments_before,
        "the segment split moved"
    );
    assert_eq!(
        io.log().len(),
        reads_before,
        "a snapshot performed a provider read"
    );
    assert_eq!(
        host.snapshot().provider_reads(),
        provider_reads_before,
        "a snapshot performed a provider read"
    );
    assert_eq!(host.vfs().len(), vfs_before, "a snapshot interned a URI");
    assert_eq!(
        host.inputs().stats(),
        inputs_before,
        "a snapshot published an input"
    );
    let after = cache
        .get(&key, MAIN_TEXT)
        .expect("still a hit after the snapshots");
    assert!(
        Arc::ptr_eq(&before, &after),
        "the parsed allocation was replaced"
    );
}

/// A snapshot does not change what a query answers.
///
/// The parse cache answers the same allocation, the open overlay holds the same
/// documents and the host's revision is unmoved after every level has been
/// collected, which is the strongest observable form of "统计不改变业务结果".
#[test]
fn a_snapshot_does_not_change_a_query_answer() {
    let (host, cache, _io) = fixture_host();
    warm_cache(&cache, MAIN, MAIN_TEXT);
    let revision_before = host.revision();
    let document_before = host
        .document(&path_to_uri(Path::new(MAIN)))
        .expect("the open document is held")
        .doc
        .text()
        .to_owned();

    for level in [Level::Basic, Level::Detailed, Level::Deep] {
        let _ = read(
            level,
            &host,
            RequestGauges::new(1, 0, 0),
            &STD_PROCESS_READER,
            now_millis(),
        );
    }

    assert_eq!(
        host.revision(),
        revision_before,
        "a snapshot moved the revision"
    );
    assert_eq!(
        host.document(&path_to_uri(Path::new(MAIN)))
            .expect("the document is still open")
            .doc
            .text(),
        document_before,
        "a snapshot changed the open overlay"
    );
}

// --------------------------------- 3. off, level gating and honest unavailability

/// `off` reports every field as unavailable, with a reason on each, and reads
/// nothing at all — including a host whose cache is populated.
#[test]
fn off_reads_nothing_and_is_never_a_zero() {
    let (host, cache, io) = fixture_host();
    warm_cache(&cache, MAIN, MAIN_TEXT);
    let stats_before = cache.stats();
    let reads_before = io.log().len();

    let document = read(
        Level::Off,
        &host,
        RequestGauges::new(4, 3, 2),
        &STD_PROCESS_READER,
        now_millis(),
    );
    assert_eq!(document.level, Level::Off);
    assert!(document.consistency.producers.is_empty());
    for (section, field) in [
        ("vfs", "known_files"),
        ("vfs", "open_documents"),
        ("parse_cache", "entries"),
        ("parse_cache", "hits"),
        ("analysis", "workspace_index_builds"),
        ("requests", "workers"),
        ("requests", "pending"),
        ("process", "rss_bytes"),
    ] {
        let value = value_of(&document, section, field);
        assert_eq!(
            value["availability"],
            json!("unavailable"),
            "{section}.{field} at off: {value}"
        );
        assert_eq!(value["value"], serde_json::Value::Null, "{section}.{field}");
        let reason = value["reason"].as_str().expect("a reason");
        assert_eq!(reason, off_reason(), "{section}.{field}");
    }
    assert_eq!(cache.stats(), stats_before);
    assert_eq!(io.log().len(), reads_before);
}

/// A level-gated field names the level it needed; it is never reported as a
/// zero the caller could mistake for a measurement.
#[test]
fn a_level_gated_field_names_the_level_it_needed() {
    let (host, cache, _io) = fixture_host();
    warm_cache(&cache, MAIN, MAIN_TEXT);
    let basic = read(
        Level::Basic,
        &host,
        RequestGauges::new(1, 0, 0),
        &STD_PROCESS_READER,
        now_millis(),
    );
    let detailed = read(
        Level::Detailed,
        &host,
        RequestGauges::new(1, 0, 0),
        &STD_PROCESS_READER,
        now_millis(),
    );
    let deep = read(
        Level::Deep,
        &host,
        RequestGauges::new(1, 0, 0),
        &STD_PROCESS_READER,
        now_millis(),
    );

    let gated = value_of(&basic, "parse_cache", "protected_entries");
    assert_eq!(gated["availability"], json!("unavailable"));
    assert!(
        gated["reason"].as_str().unwrap().contains("`basic`"),
        "{gated}"
    );
    assert!(measured(&detailed, "parse_cache", "protected_entries").is_some());
    assert!(measured(&deep, "vfs", "uri_bytes").is_some());
    assert!(measured(&basic, "vfs", "uri_bytes").is_none());
    assert!(
        value_of(&basic, "vfs", "uri_bytes")["reason"]
            .as_str()
            .unwrap()
            .contains("`deep`")
    );
}

/// The capacity-in-entries field is undefined at every level and says so.
#[test]
fn an_undefined_field_is_unavailable_at_every_level() {
    let (host, cache, _io) = fixture_host();
    warm_cache(&cache, MAIN, MAIN_TEXT);
    for level in [Level::Off, Level::Basic, Level::Detailed, Level::Deep] {
        let document = read(
            level,
            &host,
            RequestGauges::new(1, 0, 0),
            &STD_PROCESS_READER,
            now_millis(),
        );
        let value = value_of(&document, "parse_cache", "capacity_entries");
        assert_eq!(value["availability"], json!("unavailable"), "{level:?}");
        let reason = value["reason"].as_str().unwrap();
        if level == Level::Off {
            // At `off` every field carries the same reason: nothing was read.
            assert_eq!(reason, off_reason(), "{value}");
        } else {
            assert!(reason.contains("undefined"), "{level:?}: {value}");
        }
    }
}

/// A failed OS/allocator reading becomes an `unavailable` with its reason, in
/// JSON, and no other field is disturbed.
#[test]
fn a_failed_process_reading_keeps_its_reason_into_json() {
    let mut gauges = Gauges::unread(now_millis(), 0);
    gauges.process = ProcessReading {
        pid: std::process::id(),
        rss: Err("proc_pidinfo(PROC_PIDTASKINFO) returned 0 bytes, expected 232".to_owned()),
        heap_in_use: Err("mallinfo2 is unavailable on this libc".to_owned()),
        heap_tracked_live: Err("this process registered no counting global allocator".to_owned()),
        heap_tracked_peak: Err("this process registered no counting global allocator".to_owned()),
    };
    let document = assemble(Level::Detailed, gauges);
    let rss = value_of(&document, "process", "rss_bytes");
    assert_eq!(rss["availability"], json!("unavailable"));
    assert_eq!(rss["value"], serde_json::Value::Null);
    assert!(rss["reason"].as_str().unwrap().contains("returned 0 bytes"));
    assert!(
        value_of(&document, "process", "heap_in_use_bytes")["reason"]
            .as_str()
            .unwrap()
            .contains("mallinfo2")
    );
    // The rest of the document is unaffected by the failed reading.
    assert!(measured(&document, "parse_cache", "entries").is_some());
    assert!(document.is_consistent());
}

/// The counted-heap readings are a third quantity, separated from RSS and from
/// the allocator's own statistics — and this test binary registered no counting
/// allocator, so they are `unavailable` with a reason, never a zero (issue
#[test]
fn the_counted_heap_reading_is_separate_and_never_invented() {
    let (host, _cache, _io) = fixture_host();
    let document = read(
        Level::Detailed,
        &host,
        RequestGauges::new(1, 0, 0),
        &STD_PROCESS_READER,
        now_millis(),
    );
    for field in [
        "rss_bytes",
        "heap_in_use_bytes",
        "heap_tracked_live_bytes",
        "heap_tracked_peak_bytes",
    ] {
        let value = value_of(&document, "process", field);
        assert!(value.is_object(), "process.{field} is a field: {value}");
    }
    let rss = value_of(&document, "process", "rss_bytes");
    let in_use = value_of(&document, "process", "heap_in_use_bytes");
    let live = value_of(&document, "process", "heap_tracked_live_bytes");
    let peak = value_of(&document, "process", "heap_tracked_peak_bytes");
    // Three readings, three sources and three scopes: none is a restatement of
    // another, so a consumer cannot mistake one for another.
    assert_ne!(live["source"], rss["source"]);
    assert_ne!(live["source"], in_use["source"]);
    assert_ne!(live["scope"], rss["scope"]);
    assert_ne!(live["scope"], in_use["scope"]);
    assert_ne!(peak["source"], live["source"]);
    assert_ne!(peak["scope"], live["scope"]);
    // Nothing in this process registered the counting allocator, so the reading
    // is a reason…
    for (field, value) in [
        ("heap_tracked_live_bytes", &live),
        ("heap_tracked_peak_bytes", &peak),
    ] {
        assert_eq!(
            value["availability"],
            json!("unavailable"),
            "process.{field}: {value}"
        );
        assert_eq!(value["value"], serde_json::Value::Null, "{field}");
        assert!(
            value["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("registered no counting global allocator")),
            "process.{field}: {value}"
        );
    }
    // …and the peak refuses the per-request reading in its own scope string.
    assert!(
        peak["scope"]
            .as_str()
            .is_some_and(|scope| scope.contains("never one request's peak")),
        "{peak}"
    );
    assert!(document.is_consistent());
}

/// `basic` reads RSS and the owner-accounted fields but no heap reading at all,
/// and the level-gating reason names the level that would.
#[test]
fn basic_gates_every_heap_reading_including_the_counted_one() {
    let (host, _cache, _io) = fixture_host();
    let document = read(
        Level::Basic,
        &host,
        RequestGauges::new(1, 0, 0),
        &STD_PROCESS_READER,
        now_millis(),
    );
    // RSS is read at `basic`; on a platform whose standard reader has no
    // reading it is the reader's refusal, not the level's, so this asserts the
    // *gate* rather than a value.
    let rss = value_of(&document, "process", "rss_bytes");
    assert!(
        !rss["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("not read at memory-stats level")),
        "`basic` does attempt the RSS read: {rss}"
    );
    for field in [
        "heap_in_use_bytes",
        "heap_tracked_live_bytes",
        "heap_tracked_peak_bytes",
    ] {
        let value = value_of(&document, "process", field);
        assert_eq!(value["availability"], json!("unavailable"), "{field}");
        assert!(
            value["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("`detailed`")),
            "process.{field} names the level it needs: {value}"
        );
    }
}

// ----------------------------------------------------------- boundary cases

/// An empty host reports measured zeroes, not unavailability: "the process
/// really holds none" and "nobody looked" are different answers.
#[test]
fn an_empty_host_reports_measured_zeroes() {
    let host = AnalysisHost::new(empty_project("empty"), Arc::new(SdkModel::empty()));
    let document = read(
        Level::Basic,
        &host,
        RequestGauges::new(1, 0, 0),
        &STD_PROCESS_READER,
        now_millis(),
    );
    for (section, field) in [
        ("vfs", "known_files"),
        ("vfs", "open_documents"),
        ("vfs", "published_files"),
        ("parse_cache", "entries"),
        ("parse_cache", "hits"),
        ("analysis", "workspace_index_builds"),
        ("requests", "pending"),
    ] {
        let value = value_of(&document, section, field);
        assert_eq!(
            value["availability"],
            json!("measured"),
            "{section}.{field}: {value}"
        );
        assert_eq!(value["value"], json!(0), "{section}.{field}: {value}");
    }
    // No workspace index was ever built, so its fields are genuinely absent —
    // with a reason that says the snapshot refused to build one.
    let index = value_of(&document, "analysis", "workspace_index");
    assert_eq!(index["files"]["availability"], json!("unavailable"));
    assert!(
        index["files"]["reason"]
            .as_str()
            .unwrap()
            .contains("never builds")
    );
}

/// Two published inputs that share one `Arc<str>` are each charged their own
/// slot length, and the document's scope says so — the dedup policy is explicit
/// rather than implied.
#[test]
fn shared_text_is_charged_per_slot_and_the_scope_says_so() {
    let shared: Arc<str> = Arc::from("export const shared: number = 1;\n");
    let mut inputs = Inputs::new();
    assert!(inputs.set_file(Path::new("/p/a.ets"), Arc::clone(&shared), None, None));
    assert!(inputs.set_file(Path::new("/p/b.ets"), Arc::clone(&shared), None, None));
    let stats = inputs.stats();
    assert_eq!(stats.files, 2);
    assert_eq!(
        stats.text_bytes,
        2 * shared.len(),
        "each slot is charged its own length"
    );
    // Replacing one slot's text moves the total by exactly the difference.
    assert!(inputs.set_file(Path::new("/p/b.ets"), Arc::from("x"), None, None));
    assert_eq!(inputs.stats().text_bytes, shared.len() + 1);
    // Withdrawing a slot refunds exactly its charge and cannot go negative.
    assert!(inputs.set_absent_file(Path::new("/p/a.ets")));
    assert_eq!(inputs.stats().text_bytes, 1);
    assert!(
        !inputs.set_absent_file(Path::new("/p/a.ets")),
        "a repeat absence changed nothing, so it reports so"
    );
    assert_eq!(
        inputs.stats().text_bytes,
        1,
        "a repeat absence refunds nothing"
    );
    // A new absence record is a store change, but it held no text to refund.
    assert!(inputs.set_absent_file(Path::new("/p/never.ets")));
    assert_eq!(inputs.stats().text_bytes, 1);
    assert_eq!(inputs.stats().absent_files, 2);
}

/// Large counts survive the JSON round trip at every level.
#[test]
fn large_counts_round_trip_through_json() {
    for level in [Level::Basic, Level::Detailed, Level::Deep] {
        let mut gauges = Gauges::unread(now_millis(), 0);
        gauges.vfs_known_files = usize::MAX;
        gauges.inputs.text_bytes = usize::MAX;
        gauges.parse_cache.accounted_bytes = usize::MAX;
        gauges.host.open_document_text_bytes = usize::MAX;
        let document = assemble(level, gauges);
        assert_eq!(measured(&document, "vfs", "known_files"), Some(u64::MAX));
        let json = document.to_json().expect("serializes");
        let parsed = RuntimeStats::from_json(&json).expect("deserializes");
        assert_eq!(parsed, document);
        assert!(parsed.is_consistent());
    }
}

/// Concurrent snapshots are each internally consistent, and the shared cache
/// they read is unchanged by all of them together.
#[test]
fn concurrent_snapshots_are_each_consistent_and_move_nothing() {
    let (host, cache, _io) = fixture_host();
    for index in 0..8 {
        warm_cache(&cache, &format!("/p/f{index}.ets"), MAIN_TEXT);
    }
    let stats_before = cache.stats();
    // The host is not `Sync`, so the shared state under test is the cache and
    // the assembled document; each thread builds its own `Gauges` from the
    // shared cache's O(1) reading, which is exactly what the sampler does.
    let ports: Vec<_> = (0..4)
        .map(|_| {
            let cache = Arc::clone(&cache);
            thread::spawn(move || {
                let mut documents = Vec::new();
                for _ in 0..25 {
                    let stats = cache.stats();
                    let segments = cache.segment_stats();
                    let mut gauges = Gauges::unread(now_millis(), 0);
                    gauges.parse_cache = stats;
                    gauges.parse_cache_segments = Some(segments);
                    let document = assemble(Level::Deep, gauges);
                    assert!(document.is_consistent());
                    documents.push(document);
                }
                documents
            })
        })
        .collect();
    for port in ports {
        let documents = port.join().expect("a snapshot thread panicked");
        assert_eq!(documents.len(), 25);
    }
    assert_eq!(
        cache.stats(),
        stats_before,
        "concurrent reads moved the cache"
    );
    // `host` is only here so the fixture's shapes are the production ones.
    assert!(host.vfs().len() >= 2, "the fixture interns its documents");
}

// ----------------------------------------- 4. the explicit request, over LSP

struct Harness {
    connection: Connection,
    handle: thread::JoinHandle<anyhow::Result<()>>,
    _fixture: Materialized,
}

impl Harness {
    /// Start a hermetic native session, optionally with a periodic level.
    fn start(memory_stats: Option<(Level, Duration)>) -> Harness {
        let fixture = arkui()
            .materialize()
            .expect("the ArkUI fixture materializes");
        let io = fixture.mem_io();
        let config = ServerConfig::new(
            fixture.project_root.clone(),
            fixture.sdk_root.clone(),
            fixture.cache_root.clone(),
        );
        let config = match memory_stats {
            Some((level, interval)) => {
                config.with_memory_stats(arkts_lsp::MemoryStats::new(level, interval))
            }
            None => config,
        };
        let (connection, handle) = spawn_server_with_io(config, io);
        connection
            .sender
            .send(initialize_request(&fixture.project_root))
            .expect("send initialize");
        let response = receive_response(&connection, INITIALIZE_ID);
        assert!(
            response.response_result.is_ok(),
            "initialize answers capabilities: {:?}",
            response.response_result
        );
        connection
            .sender
            .send(initialized())
            .expect("send initialized");
        let _ = await_preload(&connection);
        Harness {
            connection,
            handle,
            _fixture: fixture,
        }
    }

    fn stats(&self, id: i32, params: serde_json::Value) -> serde_json::Value {
        self.connection
            .sender
            .send(protocol_request(id, RUNTIME_STATS_METHOD, params))
            .expect("send the runtime-stats request");
        receive_result(&self.connection, id)
    }

    fn finish(self) {
        shutdown_session(&self.connection);
        let outcome = self.handle.join().expect("the server thread joins");
        assert!(outcome.is_ok(), "the session ends cleanly: {outcome:?}");
    }
}

/// The request answers the full contract document through the real dispatcher.
#[test]
fn the_runtime_stats_request_answers_the_contract_document() {
    let harness = Harness::start(None);
    let document = harness.stats(2, serde_json::Value::Null);
    assert_eq!(document["schema_version"], json!(1));
    // The session is off, so an explicit request reads at basic.
    assert_eq!(document["level"], json!("basic"));
    assert!(document["timestamp_ms"].as_u64().unwrap() > 1_577_836_800_000);
    assert!(document["revision"].as_u64().is_some());
    assert_eq!(
        document["consistency"]["atomicity"],
        json!("per_producer_atomic_sequence")
    );
    for section in ["vfs", "parse_cache", "analysis", "requests", "process"] {
        assert!(document[section].is_object(), "{section}: {document}");
    }
    // The pool is real: the session built one, so the gauge is a measurement.
    assert!(
        document["requests"]["workers"]["value"].as_u64().unwrap() >= 1,
        "{document}"
    );
    assert_eq!(
        document["requests"]["queued"]["availability"],
        json!("measured")
    );
    // The preload published the fixture's files, so the inputs section is a
    // real count rather than an empty host.
    assert!(
        document["vfs"]["published_files"]["value"]
            .as_u64()
            .unwrap()
            > 0,
        "{document}"
    );
    // RSS is either measured or honestly unavailable on this platform.
    let rss = &document["process"]["rss_bytes"];
    match rss["availability"].as_str().unwrap() {
        "measured" => assert!(rss["value"].as_u64().unwrap() > 0, "{rss}"),
        "unavailable" => assert!(!rss["reason"].as_str().unwrap().is_empty(), "{rss}"),
        other => panic!("unknown availability {other:?}"),
    }
    harness.finish();
}

/// The default session reports the pre-/ shape: `owned` backing with
/// no mapped generation, and the persistent-index switch off with no mechanism.
#[test]
fn the_default_session_reports_owned_backing_and_index_off() {
    let harness = Harness::start(None);
    let document = harness.stats(2, json!({"level": "detailed"}));
    assert_eq!(document["backing"]["mode"], json!("owned"));
    assert_eq!(
        document["backing"]["mapped_files"]["value"],
        json!(0),
        "an owned session maps nothing: {document}"
    );
    assert_eq!(
        document["backing"]["mapped_bytes"]["value"],
        json!(0),
        "an owned session has no mapped bytes: {document}"
    );
    assert!(
        document["backing"]["owned_files"]["value"]
            .as_u64()
            .unwrap()
            > 0,
        "the fixture published files: {document}"
    );
    assert_eq!(document["index"]["enabled"]["value"], json!(0));
    assert_eq!(document["index"]["available"]["value"], json!(0));
    assert_eq!(
        document["index"]["modules"]["availability"],
        json!("unavailable")
    );
    harness.finish();
}

/// `deep` is requestable, and requesting it never changes the session's level.
#[test]
fn deep_is_a_request_level_not_a_session_mode() {
    let harness = Harness::start(Some((Level::Basic, Duration::from_millis(50))));
    let from_session = harness.stats(2, serde_json::Value::Null);
    assert_eq!(from_session["level"], json!("basic"));
    let deep = harness.stats(3, json!({"level": "deep"}));
    assert_eq!(deep["level"], json!("deep"));
    assert_eq!(
        deep["vfs"]["uri_bytes"]["availability"],
        json!("measured"),
        "a deep request reads the interner"
    );
    // The explicit request did not re-arm or deepen the periodic sampler.
    let again = harness.stats(4, serde_json::Value::Null);
    assert_eq!(again["level"], json!("basic"));
    // A `detailed` request is also accepted.
    let detailed = harness.stats(5, json!({"level": "detailed"}));
    assert_eq!(detailed["level"], json!("detailed"));
    harness.finish();
}

/// A nonsense level is refused with `InvalidParams` and the session keeps
/// serving; an explicit `off` answers the contract's off document.
#[test]
fn an_invalid_level_is_refused_and_the_session_keeps_serving() {
    let harness = Harness::start(None);
    harness
        .connection
        .sender
        .send(protocol_request(
            2,
            RUNTIME_STATS_METHOD,
            json!({"level": "shallow"}),
        ))
        .expect("send");
    let response = receive_response(&harness.connection, 2);
    let error = response
        .response_result
        .expect_err("a nonsense level must be refused");
    assert!(
        error.message.contains("unknown memory-stats level"),
        "{error:?}"
    );

    // `off` is accepted and answers the contract's off document: the same
    // shape with every field unavailable and a reason. It is the definition of
    // what a session at `off` reports, not an error.
    let off = harness.stats(3, json!({"level": "off"}));
    assert_eq!(off["level"], json!("off"));
    assert!(
        off["consistency"]["producers"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    for (section, field) in [
        ("vfs", "known_files"),
        ("parse_cache", "entries"),
        ("requests", "pending"),
        ("process", "rss_bytes"),
    ] {
        assert_eq!(
            off[section][field]["availability"],
            json!("unavailable"),
            "{section}.{field}"
        );
        assert_eq!(off[section][field]["value"], serde_json::Value::Null);
        assert!(off[section][field]["reason"].is_string());
    }

    harness
        .connection
        .sender
        .send(protocol_request(
            4,
            RUNTIME_STATS_METHOD,
            json!({"level": 7}),
        ))
        .expect("send");
    let response = receive_response(&harness.connection, 4);
    assert!(response.response_result.is_err(), "{response:?}");

    // The session is still alive and still answers.
    let document = harness.stats(5, serde_json::Value::Null);
    assert_eq!(document["schema_version"], json!(1));
    harness.finish();
}

/// A session with a periodic level answers requests too, and everything it
/// answers is read-only; the session then shuts down cleanly, which is the
/// sampler worker's and the sink's cleanup path.
#[test]
fn a_sampling_session_answers_requests_and_cleans_up() {
    let harness = Harness::start(Some((Level::Detailed, Duration::from_millis(20))));
    let first = harness.stats(2, serde_json::Value::Null);
    let second = harness.stats(3, serde_json::Value::Null);
    assert_eq!(first["level"], json!("detailed"));
    assert_eq!(second["level"], json!("detailed"));
    // Repeated requests do not leak counters into each other: the session's
    // parse cache counters move only because real work moved them.
    assert!(first["parse_cache"]["hits"].is_object());
    harness.finish();
}

/// A level-gated document built by hand at the boundary: every level produces
/// the same field set, so a consumer never has to special-case a level.
#[test]
fn every_level_has_the_same_document_shape() {
    let mut fragments = Vec::new();
    for level in [Level::Off, Level::Basic, Level::Detailed, Level::Deep] {
        let document = assemble(level, Gauges::unread(now_millis(), 0));
        let value: serde_json::Value = serde_json::from_str(&document.to_json().unwrap()).unwrap();
        let sections: Vec<&String> = value.as_object().unwrap().keys().collect();
        fragments.push(format!("{sections:?}"));
        // schema_version, level, timestamp_ms, revision, consistency, vfs,
        // parse_cache, semantic_cache, backing, index, diagnostics,
        // request_outcomes, analysis, lifecycle, requests, process.
        assert_eq!(sections.len(), 16, "{level:?}: {sections:?}");
    }
    assert!(
        fragments.windows(2).all(|pair| pair[0] == pair[1]),
        "the field set must not depend on the level: {fragments:?}"
    );
}

/// The semantic-cache section's numbers are the **cache's own** numbers (issue
/// and the section is part of the same envelope: measured at `Basic` and
/// deeper, every field unavailable with a reason at `Off`.
///
/// The fixture drives the real entry points — a published file, a module-graph
/// load through one snapshot, and a second load through a new snapshot that the
/// outer module cache answers — so the numbers compared here are ones
/// production work produced, not seeded state.
#[test]
fn semantic_fields_are_the_caches_own_numbers() {
    let (mut host, _cache, io) = fixture_host();
    io.add_file(MAIN, MAIN_TEXT).add_file(LIB, LIB_TEXT);
    host.load_reachable(&[PathBuf::from(MAIN)]);
    let snapshot = host.snapshot();
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    assert!(graph.load(Path::new(MAIN)).is_some(), "the file loads");
    let again = host.snapshot();
    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&again);
    assert!(
        graph.load(Path::new(MAIN)).is_some(),
        "the second load hits"
    );
    assert_eq!(
        again.query_executions(QueryKind::ModuleGraphLoad),
        0,
        "the second snapshot adds no module build"
    );
    assert_eq!(
        again.query_hits(QueryKind::ModuleGraphLoad),
        1,
        "the host-owned module cache answers the second request"
    );

    let document = read(
        Level::Deep,
        &host,
        RequestGauges::new(1, 0, 0),
        &STD_PROCESS_READER,
        now_millis(),
    );
    let stats = host.semantic_cache().stats();
    for (field, value) in [
        ("entries", stats.entries),
        ("accounted_bytes", stats.resident_bytes),
        ("budget_bytes", stats.budget_bytes),
        ("pinned_parse_bytes", stats.pinned_parse_bytes),
        ("lowering_hits", stats.lowering_hits),
        ("lowering_builds", stats.lowering_builds),
        ("lowering_joined", stats.lowering_joined),
        ("binder_hits", stats.binder_hits),
        ("binder_builds", stats.binder_builds),
        ("body_hits", stats.body_hits),
        ("body_builds", stats.body_builds),
        ("body_joined", stats.body_joined),
        ("body_bytes", stats.body_bytes),
        ("type_diagnostics_hits", stats.type_diagnostics_hits),
        ("type_diagnostics_builds", stats.type_diagnostics_builds),
        (
            "type_diagnostics_uncacheable",
            stats.type_diagnostics_uncacheable,
        ),
        ("diagnostics_bytes", stats.diagnostics_bytes),
        ("private_builds", stats.private_builds),
        ("evictions", stats.evictions),
        ("superseded", stats.superseded),
        ("owner_hir_reuse_attempts", stats.owner_hir_reuse_attempts),
        ("owner_hir_hits", stats.owner_hir_hits),
        ("owner_hir_misses", stats.owner_hir_misses),
        ("owner_hir_fallbacks", stats.owner_hir_fallbacks),
        ("owner_hir_reuse_bytes", stats.owner_hir_reuse_bytes),
        ("owner_hir_reuse_entries", stats.owner_hir_reuse_entries),
        ("owner_hir_reuse_evictions", stats.owner_hir_reuse_evictions),
        (
            "owner_hir_reuse_superseded",
            stats.owner_hir_reuse_superseded,
        ),
    ] {
        assert_eq!(
            measured(&document, "semantic_cache", field),
            Some(value as u64),
            "semantic_cache.{field} is the cache's own number"
        );
    }
    assert_eq!(
        (stats.lowering_builds, stats.binder_builds),
        (1, 1),
        "the first module load built one lowering and binder"
    );
    assert_eq!(
        (stats.lowering_hits, stats.binder_hits),
        (0, 0),
        "the outer module cache answers before semantic work is asked again"
    );

    // The off document reports the same **shape** with every field unavailable,
    // never a zero that would claim a reading nobody took.
    let off = assemble(Level::Off, Gauges::unread(now_millis(), 0));
    for field in [
        "entries",
        "accounted_bytes",
        "budget_bytes",
        "pinned_parse_bytes",
        "lowering_hits",
        "lowering_builds",
        "lowering_joined",
        "binder_hits",
        "binder_builds",
        "body_hits",
        "body_builds",
        "body_joined",
        "body_bytes",
        "type_diagnostics_hits",
        "type_diagnostics_builds",
        "type_diagnostics_uncacheable",
        "diagnostics_bytes",
        "private_builds",
        "evictions",
        "superseded",
        "owner_hir_reuse_attempts",
        "owner_hir_hits",
        "owner_hir_misses",
        "owner_hir_fallbacks",
        "owner_hir_reuse_bytes",
        "owner_hir_reuse_entries",
        "owner_hir_reuse_evictions",
        "owner_hir_reuse_superseded",
    ] {
        let value = value_of(&off, "semantic_cache", field);
        assert_eq!(
            value["availability"], "unavailable",
            "semantic_cache.{field} at Off"
        );
        assert!(value["reason"].is_string(), "and it says why");
        assert!(value["value"].is_null(), "and carries no value");
    }
}

/// The lifecycle section's numbers are the owning modules' numbers (issue
/// every measured field is compared against the accessor that owns it on
/// one frozen fixture, and the fields the host cannot enumerate carry a reason
/// instead of a fabricated zero.
#[test]
fn lifecycle_fields_are_the_owning_modules_own_numbers() {
    use arkts_lsp::metrics::lifecycle::LifecycleClass;

    let (host, cache, _io) = fixture_host();
    warm_cache(&cache, MAIN, MAIN_TEXT);
    warm_cache(&cache, LIB, LIB_TEXT);

    let document = read(
        Level::Deep,
        &host,
        RequestGauges::new(4, 0, 0),
        &STD_PROCESS_READER,
        now_millis(),
    );
    let value: serde_json::Value =
        serde_json::from_str(&document.to_json().expect("a document serializes"))
            .expect("the document is JSON");
    let classes = value["lifecycle"]["classes"]
        .as_array()
        .expect("the lifecycle section is a class list");
    let expected: Vec<&str> = LifecycleClass::ALL
        .iter()
        .map(|class| class.name())
        .collect();
    let names: Vec<&str> = classes
        .iter()
        .map(|entry| entry["class"].as_str().expect("a class name"))
        .collect();
    assert_eq!(names, expected);

    let entry = |class: LifecycleClass| {
        classes
            .iter()
            .find(|entry| entry["class"] == class.name())
            .unwrap_or_else(|| panic!("{} is in the class list", class.name()))
            .clone()
    };
    let cache_stats = cache.stats();
    let refs = cache.reference_stats();
    let cst = cache.cst_stats();

    let parsed_file = entry(LifecycleClass::ParsedFile);
    assert_eq!(
        parsed_file["logical_entries"]["value"].as_u64(),
        Some(cache_stats.entries as u64)
    );
    assert_eq!(
        parsed_file["held_by_cache"]["value"].as_u64(),
        Some(cache_stats.entries as u64)
    );
    assert_eq!(
        parsed_file["references"]["value"].as_u64(),
        Some(refs.parsed_file_refs as u64)
    );
    // The census is process-wide, so this document's `instances_live` is not
    // frozen for the rest of the test: a sibling test in this binary may
    // release a parse between the read and the assertion. What is
    // deterministic is that the census cannot be below what this fixture's
    // cache provably holds, and that every cache-owned gauge above is exactly
    // the cache's own number. `tests/performance/object_lifecycle.rs` pins the census
    // itself, inside its own serialized window.
    assert!(
        parsed_file["instances_live"]["value"]
            .as_u64()
            .is_some_and(|live| live >= cache_stats.entries as u64),
        "the census counts at least the entries the cache holds: {parsed_file}"
    );

    let parse_output = entry(LifecycleClass::ParseOutput);
    assert_eq!(
        parse_output["references"]["value"].as_u64(),
        Some(refs.parse_output_refs as u64)
    );
    assert_eq!(
        parse_output["accounted_bytes"]["value"].as_u64(),
        Some(cache_stats.accounted_bytes as u64)
    );

    let green = entry(LifecycleClass::GreenNode);
    assert_eq!(
        green["instances_live"]["value"].as_u64(),
        Some(cst.distinct_nodes as u64)
    );
    assert_eq!(
        green["logical_entries"]["value"].as_u64(),
        Some(cst.nodes_visited as u64)
    );
    assert_eq!(
        green["references"]["value"].as_u64(),
        Some(cst.node_handles as u64)
    );
    assert_eq!(green["coverage"], "reachable_structural_estimate");

    // No published-inputs view is held, so the snapshot-owned readings say so
    // rather than reporting a zero.
    for class in [LifecycleClass::ParseOutput, LifecycleClass::LoweredFile] {
        let field = &entry(class)["held_by_snapshot"];
        assert_eq!(field["value"], serde_json::Value::Null, "{class:?}");
        assert!(
            field["reason"]
                .as_str()
                .expect("a reason")
                .contains("no published-inputs snapshot"),
            "{class:?}: {field}"
        );
    }
}

/// The two section builders agree on the level contract: a level that does not
/// read a lifecycle traversal names the level it needed, and the `basic`
/// session never performs the deep walk.
#[test]
fn a_lifecycle_traversal_is_gated_and_basic_never_walks_the_tree() {
    use arkts_lsp::metrics::lifecycle::LifecycleClass;

    let (host, cache, _io) = fixture_host();
    warm_cache(&cache, MAIN, MAIN_TEXT);
    let basic = read(
        Level::Basic,
        &host,
        RequestGauges::new(4, 0, 0),
        &STD_PROCESS_READER,
        now_millis(),
    );
    let value: serde_json::Value =
        serde_json::from_str(&basic.to_json().expect("serializes")).expect("JSON");
    let green = value["lifecycle"]["classes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["class"] == LifecycleClass::GreenNode.name())
        .expect("the green-node class is always present")
        .clone();
    assert_eq!(green["instances_live"]["value"], serde_json::Value::Null);
    assert!(
        green["instances_live"]["reason"]
            .as_str()
            .expect("a reason")
            .contains("`deep`"),
        "{green}"
    );
}

/// A session that installs its own process reader gets exactly that reader's
/// readings — and a reading it refuses is a reason, never a zero.
#[test]
fn an_installed_process_reader_is_the_one_that_is_read() {
    #[derive(Debug)]
    struct FixedReader {
        rss: Result<u64, String>,
        heap: Result<u64, String>,
    }
    impl ProcessReader for FixedReader {
        fn pid(&self) -> u32 {
            4242
        }
        fn rss_bytes(&self) -> Result<u64, String> {
            self.rss.clone()
        }
        fn heap_in_use_bytes(&self) -> Result<u64, String> {
            self.heap.clone()
        }
    }

    let reader = FixedReader {
        rss: Ok(7 * 1024 * 1024),
        heap: Err("this session has no allocator statistics".to_owned()),
    };
    let (host, _cache, _io) = fixture_host();
    let document = read(
        Level::Detailed,
        &host,
        RequestGauges::new(1, 0, 0),
        &reader,
        now_millis(),
    );
    assert_eq!(measured(&document, "process", "pid"), Some(4242));
    assert_eq!(
        measured(&document, "process", "rss_bytes"),
        Some(7 * 1024 * 1024),
        "the installed reader's reading is the one reported"
    );
    assert_eq!(
        value_of(&document, "process", "heap_in_use_bytes")["reason"],
        json!("this session has no allocator statistics"),
        "a refusal keeps the reader's own reason"
    );
    assert!(document.is_consistent());

    // The library default reads what the standard library can and refuses the
    // rest, naming what would provide it.
    let default = read(
        Level::Detailed,
        &host,
        RequestGauges::new(1, 0, 0),
        &StdProcessReader,
        now_millis(),
    );
    assert_eq!(
        measured(&default, "process", "pid"),
        Some(std::process::id() as u64)
    );
    match default.process.heap_in_use_bytes.value() {
        Some(_) => panic!("the standard reader provides no allocator reading"),
        None => assert!(
            default
                .process
                .heap_in_use_bytes
                .reason
                .as_deref()
                .unwrap()
                .contains("platform call"),
            "{:?}",
            default.process.heap_in_use_bytes
        ),
    }
}

/// A metric built through the public constructors can never carry both a value
/// and a reason, or neither.
#[test]
fn the_metric_constructors_keep_the_envelope_consistent() {
    let measured = Metric::measured(
        3,
        Unit::Count,
        arkts_lsp::metrics::Quantity::Measured,
        "s",
        "scope",
        Cost::Constant,
    );
    assert!(measured.is_consistent());
    let missing = Metric::unavailable("nope", Unit::Bytes, "s", "scope", Cost::Syscall);
    assert!(missing.is_consistent());
    assert_ne!(measured.availability, missing.availability);
}
