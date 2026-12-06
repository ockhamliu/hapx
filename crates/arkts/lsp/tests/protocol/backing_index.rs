//! Host wiring for the file-backing policy and the persistent index (,
//!  slice 2), observed through the real LSP dispatcher.
//!
//! The three sessions below are the slice's host contract:
//!
//! * **default** — `owned` backing, no mapped generation, index switch off and
//!   no store directory created;
//! * **enabled** — `trusted-files` publishes mapped inputs and reports them,
//!   and the first persistent index starts with an exact rebuild;
//! * **warm** — a second session over the same cache root warm-loads the
//!   generation it did not have to build, and a **corrupt** store is refused
//!   and rebuilt exactly instead of loaded.
//!
//! The fixture is a real temporary project tree read through
//! [`FsLoaderIo`](arkts_lsp::base_db::FsLoaderIo), so the mapped decorator is
//! exercised against real files. Nothing here truncates a mapped file: the
//! `SIGBUS` hazard is documented, not exercised.

use std::path::Path;
use std::sync::Arc;
use std::thread;

use arkts_lsp::ServerConfig;
use arkts_lsp::base_db::FsLoaderIo;
use arkts_lsp::text::BackingPolicy;
use arkts_lsp_test_support::protocol::{
    INITIALIZE_ID, await_preload, initialize_request, initialized, receive_response,
    receive_result, request, shutdown_session, spawn_server_with_io,
};
use arkts_lsp_test_support::replay::{Corpus, CorpusSpec};
use lsp_server::Connection;
use serde_json::{Value, json};

const RUNTIME_STATS_METHOD: &str = "arkts/runtimeStats";

struct Project {
    connection: Connection,
    handle: thread::JoinHandle<anyhow::Result<()>>,
}

impl Project {
    fn start(root: &Path, config: ServerConfig) -> Project {
        let (connection, handle) = spawn_server_with_io(config, Arc::new(FsLoaderIo));
        connection
            .sender
            .send(initialize_request(root))
            .expect("send initialize");
        let response = receive_response(&connection, INITIALIZE_ID);
        assert!(
            response.response_result.is_ok(),
            "initialize answers: {:?}",
            response.response_result
        );
        connection
            .sender
            .send(initialized())
            .expect("send initialized");
        let _ = await_preload(&connection);
        Project { connection, handle }
    }

    /// The stats document, retried until `accept` holds.
    ///
    /// The persistent index is observed off the state-owner thread (issue
    /// so the first observation races the client. The wait is a bounded
    /// test barrier, not a sleep: a published observation makes the predicate
    /// true on the next request.
    fn stats_until(&self, id: i32, accept: impl Fn(&Value) -> bool) -> Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut next = id;
        loop {
            let stats = self.stats(next);
            if accept(&stats) {
                return stats;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the index observation did not finish: {stats}"
            );
            next += 100;
            std::thread::yield_now();
        }
    }

    fn stats(&self, id: i32) -> Value {
        self.connection
            .sender
            .send(request(
                id,
                RUNTIME_STATS_METHOD,
                json!({"level": "detailed"}),
            ))
            .expect("send runtimeStats");
        receive_result(&self.connection, id)
    }

    fn finish(self) {
        shutdown_session(&self.connection);
        let outcome = self.handle.join().expect("the server thread joins");
        assert!(outcome.is_ok(), "the session ends cleanly: {outcome:?}");
    }
}

fn fixture() -> (tempfile::TempDir, tempfile::TempDir) {
    let corpus = Corpus::generate(CorpusSpec {
        modules: 2,
        files_per_module: 3,
        damaged: 0,
    });
    let project = tempfile::TempDir::new().expect("temporary project");
    corpus.write(project.path()).expect("write the project");
    let cache = tempfile::TempDir::new().expect("temporary cache");
    (project, cache)
}

fn config(project: &Path, cache: &Path, mapped: bool, index: bool) -> ServerConfig {
    let config = ServerConfig::new(
        project.to_path_buf(),
        project.join("sdk"),
        cache.to_path_buf(),
    );
    let config = if mapped {
        config.with_backing_policy(BackingPolicy::trusted_files())
    } else {
        config
    };
    config.with_persistent_index(index)
}

#[test]
fn the_default_session_is_owned_and_creates_no_index_store() {
    let (project, cache) = fixture();
    let session = Project::start(
        project.path(),
        config(project.path(), cache.path(), false, false),
    );
    let stats = session.stats(2);
    assert_eq!(stats["backing"]["mode"], json!("owned"));
    assert_eq!(stats["backing"]["mapped_files"]["value"], json!(0));
    assert_eq!(stats["backing"]["mapped_bytes"]["value"], json!(0));
    assert_eq!(stats["index"]["enabled"]["value"], json!(0));
    assert_eq!(stats["index"]["available"]["value"], json!(0));
    assert_eq!(
        stats["index"]["modules"]["availability"],
        json!("unavailable")
    );
    //  attribution is a measured zero when no mechanism ran: the
    // session did not even construct an index, so it must not report the shape
    // as available.
    assert_eq!(stats["index"]["sdk_declaration_inputs"]["value"], json!(0));
    assert_eq!(stats["index"]["index_parse_bytes"]["value"], json!(0));
    assert_eq!(
        stats["index"]["index_parse_bytes"]["availability"],
        json!("measured"),
        "a session with no observation reports a measured zero, not a gap"
    );
    let store = cache.path().join("surface-index");
    assert!(
        !store.exists(),
        "the default switch constructs no index store: {}",
        store.display()
    );
    session.finish();
}

#[test]
fn mapped_backing_and_persistent_index_are_wired_through_the_session() {
    let (project, cache) = fixture();
    let session = Project::start(
        project.path(),
        config(project.path(), cache.path(), true, true),
    );
    let stats = session.stats_until(2, |stats| {
        stats["index"]["available"]["value"] == json!(1)
            && stats["index"]["rebuilds"]["value"] == json!(1)
    });
    assert_eq!(stats["backing"]["mode"], json!("trusted-files"));
    let mapped_files = stats["backing"]["mapped_files"]["value"]
        .as_u64()
        .expect("detailed reads the table walk");
    assert!(mapped_files > 0, "the session mapped real files: {stats}");
    assert!(stats["backing"]["mapped_bytes"]["value"].as_u64().unwrap() > 0);
    assert_eq!(stats["index"]["enabled"]["value"], json!(1));
    assert_eq!(stats["index"]["available"]["value"], json!(1));
    assert_eq!(
        stats["index"]["rebuilds"]["value"],
        json!(1),
        "the first session has no generation to warm: {stats}"
    );
    assert!(
        stats["index"]["modules"]["value"].as_u64().unwrap() > 0,
        "{stats}"
    );
    assert_eq!(
        stats["index"]["unusable"]["value"],
        json!(1),
        "the missing store is a counted refusal"
    );
    // The corpus has no SDK declarations, so the attribution is a measured
    // zero — the index's own cost is its shards, not a parse it did not do.
    assert_eq!(stats["index"]["sdk_declaration_inputs"]["value"], json!(0));
    assert_eq!(stats["index"]["index_parse_bytes"]["value"], json!(0));
    assert_eq!(
        stats["index"]["index_parse_bytes"]["quantity"],
        json!("estimated"),
        "the byte figure is the parse cache's structural estimate: {stats}"
    );
    session.finish();

    let store = cache.path().join("surface-index");
    assert!(store.is_dir(), "the first session published a store");

    // A second session over the same cache root warms the generation instead
    // of rebuilding it. The store is unchanged and still validates.
    let warm = Project::start(
        project.path(),
        config(project.path(), cache.path(), true, true),
    );
    let warm_stats = warm.stats_until(3, |stats| {
        stats["index"]["available"]["value"] == json!(1)
            && stats["index"]["warm_hits"]["value"].as_u64().unwrap_or(0) >= 1
    });
    assert_eq!(warm_stats["index"]["enabled"]["value"], json!(1));
    assert_eq!(warm_stats["index"]["available"]["value"], json!(1));
    assert!(
        warm_stats["index"]["warm_hits"]["value"].as_u64().unwrap() >= 1,
        "the second session warm-loaded: {warm_stats}"
    );
    assert_eq!(
        warm_stats["index"]["rebuilds"]["value"],
        json!(0),
        "a usable generation is not rebuilt: {warm_stats}"
    );
    // A warm load parses no declaration, so it charges no declaration input in
    // this process — the attribution is never carried across sessions.
    assert_eq!(
        warm_stats["index"]["sdk_declaration_inputs"]["value"],
        json!(0),
        "{warm_stats}"
    );
    assert_eq!(warm_stats["index"]["index_parse_bytes"]["value"], json!(0));
    warm.finish();

    // Corrupt one shard, then start again: validation refuses the generation
    // and the session rebuilds it exactly rather than answering from a
    // partially trusted store.
    let generation = std::fs::read_dir(&store)
        .expect("read the store")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.is_dir())
        .expect("the store holds a generation");
    let shard = std::fs::read_dir(&generation)
        .expect("read the generation")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("shard-"))
        })
        .expect("the generation holds a shard");
    std::fs::write(&shard, b"corrupt").expect("corrupt the shard");

    let repaired = Project::start(
        project.path(),
        config(project.path(), cache.path(), true, true),
    );
    let repaired_stats = repaired.stats_until(4, |stats| {
        stats["index"]["available"]["value"] == json!(1)
            && stats["index"]["unusable"]["value"].as_u64().unwrap_or(0) >= 1
            && stats["index"]["rebuilds"]["value"].as_u64().unwrap_or(0) >= 1
    });
    assert_eq!(
        repaired_stats["index"]["available"]["value"],
        json!(1),
        "the rebuild produced a usable generation: {repaired_stats}"
    );
    assert!(
        repaired_stats["index"]["unusable"]["value"]
            .as_u64()
            .unwrap()
            >= 1,
        "the corrupt load is counted: {repaired_stats}"
    );
    assert!(
        repaired_stats["index"]["rebuilds"]["value"]
            .as_u64()
            .unwrap()
            >= 1,
        "the corrupt generation is rebuilt exactly: {repaired_stats}"
    );
    repaired.finish();
}
