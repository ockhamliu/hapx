#![cfg(debug_assertions)]
//! The stage trace has a consumer.
//!
//!  instrumented the request path — `run_connection_with_stage_trace`
//! hands a [`Tap`](arkts_lsp::trace::Tap) to the dispatch loop, and both pooled
//! executors observe `prepare`/`enqueued`/`start`/`compute_end` around the job —
//! and every one of those sites had **no test behind it**: emptying
//! [`record::stage`](arkts_lsp::trace::record::stage)'s body, deleting an
//! `observe` call, or correlating on the wrong field left the whole suite green,
//! so the latency attribution the baseline reports was built on records nothing
//! proved existed.
//!
//! These tests drive the real instrumented path: a project on disk, a real
//! recorder session writing real JSONL, the real dispatch loop, and the answer
//! the client gets. They assert the **observable records**, never a printout:
//!
//! * a `PooledPrepared` request (`textDocument/definition`) carries exactly six
//!   stage records, one per phase, correlated by request id, method and
//!   revision, in the recorder's own sequence;
//! * a plain `Pooled` request (`textDocument/diagnostic`) carries the same six
//!   through the other executor's own observation sites;
//! * `queue_depth` is at least 1 at `enqueued`, `start` and `compute_end` — the
//!   pool gauge brackets a job from accept to finish, which is finding D2's
//!   ordering, so a stage record is also evidence about the gauge;
//! * a session with no stage tap answers identically and records nothing.
//!
//! Mutation sensitivity: emptying `record::stage` removes every field the
//! assertions below read, so both traced tests go red; deleting either
//! executor's `observe` sites takes the matching test's count from four to
//! three; correlating on a field the record does not carry finds no request at
//! all.

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use serde_json::{Value, json};

use arkts_lsp::ServerConfig;
use arkts_lsp::text::path_to_uri;
use arkts_lsp::trace::{Options, ProjectKey, Session, TapSpec};
use arkts_lsp_test_support::protocol::{
    await_preload, definition_request, did_open, document_diagnostic_request, initialize_request,
    initialized, receive_response, shutdown_session,
};
use lsp_server::{Connection, Message};

/// The page's `helper` use site: `const total = helper;` on the second line,
/// character 14 is the `h`.
const USE_SITE: lsp_types::Position = lsp_types::Position {
    line: 1,
    character: 14,
};
/// The declaration the answer points at: `export const helper = 1;`, character
/// 13 is the `h` of the declared name.
const DECLARATION: lsp_types::Position = lsp_types::Position {
    line: 0,
    character: 13,
};

const PAGE_TEXT: &str = "import { helper } from '../helper';\nconst total = helper;\n";
const HELPER_TEXT: &str = "export const helper = 1;\n";
const BUILD_PROFILE: &str = concat!(
    "{\n  \"modules\": [\n",
    "    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n",
    "  ]\n}\n"
);
const MODULE_MANIFEST: &str = concat!(
    "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n",
    "  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n"
);

/// One project on disk, one recorder session rooted beside it, and the traced
/// server session between them.
struct Traced {
    /// Kept alive for the whole test: the project and the trace live under it.
    _temp: tempfile::TempDir,
    project: PathBuf,
    trace_root: PathBuf,
    key: ProjectKey,
    session: Session,
    client: Connection,
    server: JoinHandle<anyhow::Result<()>>,
}

impl Traced {
    /// Start the recorder and a server session that hands its tap to the
    /// dispatch loop — the production wiring of
    /// [`run_stdio`](arkts_lsp::server::run_stdio), minus the stdio transport.
    ///
    /// `stage_tap` is the seam under test: `Some` is the instrumented session,
    /// `None` is every other entry point.
    fn start(stage_tap: bool) -> Traced {
        let temp = tempfile::tempdir().expect("a tempdir for the project and the trace");
        let project = temp.path().join("project");
        write_project(&project);
        let trace_root = temp.path().join("lsp-trace");
        let key = ProjectKey::of(&project);
        let session = Session::start(Options::new(trace_root.clone()));
        let tap = stage_tap.then(|| {
            session.tap(TapSpec::Project {
                key: key.clone(),
                backend: None,
            })
        });
        let config = ServerConfig::new(
            project.clone(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let (server, client) = Connection::memory();
        let handle = std::thread::spawn(move || {
            arkts_lsp::server::run_connection_with_stage_trace(server, config, tap)
        });
        Traced {
            _temp: temp,
            project,
            trace_root,
            key,
            session,
            client,
            server: handle,
        }
    }

    /// The handshake, plus the pumps that let the stepped preload finish, so
    /// every request below is answered over a published snapshot.
    fn handshake(&self) {
        self.client
            .sender
            .send(initialize_request(&self.project))
            .expect("send initialize");
        receive_response(&self.client, 1);
        self.client
            .sender
            .send(initialized())
            .expect("send initialized");
        await_preload(&self.client);
    }

    /// Open the page the way an editor does.
    fn open_page(&self) -> String {
        let page = self.project.join("entry/src/main/ets/pages/Index.ets");
        let page_uri = path_to_uri(&page);
        self.client
            .sender
            .send(did_open(&page_uri, 1, PAGE_TEXT))
            .expect("send didOpen");
        page_uri
    }

    /// Send `message` and return the result of the response to `id`.
    fn ask(&self, message: Message, id: i32) -> Value {
        self.client.sender.send(message).expect("send a request");
        receive_response(&self.client, id)
            .response_result
            .expect("the request is answered, not rejected")
    }

    /// End the session, join the server, drain the recorder, and return every
    /// line it wrote.
    ///
    /// The order matters and is the recorder's own contract: the dispatch loop
    /// records `enqueued` on the state-owner thread, so the session has to be
    /// joined **before** the recorder is shut down or that record would be
    /// dropped by design; and the drain is bounded, so the file is only complete
    /// once [`Session::shutdown`] has returned.
    fn finish(self) -> Vec<Value> {
        shutdown_session(&self.client);
        self.server
            .join()
            .expect("the server thread does not panic")
            .expect("a clean shutdown");
        self.session.shutdown();
        read_records(&self.trace_root)
    }
}

/// A HarmonyOS-style project with one cross-file use site, written for real:
/// the traced entry point reads through the production filesystem provider, and
/// the recorder writes through the real one.
fn write_project(root: &Path) {
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("source root");
    std::fs::write(root.join("build-profile.json5"), BUILD_PROFILE).expect("build profile");
    std::fs::write(root.join("entry/src/main/module.json5"), MODULE_MANIFEST)
        .expect("module manifest");
    std::fs::write(ets.join("pages/Index.ets"), PAGE_TEXT).expect("page");
    std::fs::write(ets.join("helper.ets"), HELPER_TEXT).expect("helper");
}

/// Every JSONL line the session wrote below `root`, in `seq` order.
///
/// Which files are the recorder's is not a rule this test invents: it asks
/// [`managed_file`](arkts_lsp::trace::managed_file), the same recogniser the
/// recorder itself uses to decide what to rotate and prune.
fn read_records(root: &Path) -> Vec<Value> {
    let mut files = Vec::new();
    collect_records(root, &mut files);
    let mut lines: Vec<Value> = files
        .iter()
        .flat_map(|file| {
            let text = std::fs::read_to_string(file).expect("a readable trace file");
            text.lines()
                .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
                .collect::<Vec<Value>>()
        })
        .collect();
    lines.sort_by_key(|line| line["seq"].as_u64().expect("every line is stamped"));
    lines
}

fn collect_records(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let entry = entry.expect("a readable directory entry");
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let managed = arkts_lsp::trace::managed_file(&name);
        if path.is_dir() {
            collect_records(&path, out);
        } else if let Some(parsed) = managed {
            // The current layout is one file per session:
            // `YYYYMMDD-HHmm-<32 lowercase hex>.jsonl`, never a legacy bucket
            // or a `.pN` shard.
            assert_eq!(
                name.len(),
                "YYYYMMDD-HHmm-".len() + 32 + ".jsonl".len(),
                "the trace file follows the current name: {name}"
            );
            assert_eq!(parsed.shard, 0, "no size shard: {name}");
            assert_eq!(parsed.session.len(), 32, "a 128-bit identity: {name}");
            out.push(path);
        }
    }
}

/// The stage records of one request id, in the order the recorder wrote them.
fn stages_of(lines: &[Value], request: i32) -> Vec<Value> {
    lines
        .iter()
        .filter(|line| line["event"] == json!("stage") && line["request"] == json!(request))
        .cloned()
        .collect()
}

/// The one record of `stage` for `request`, failing with every stage the session
/// actually recorded when there is not exactly one.
fn only_stage(lines: &[Value], request: i32, stage: &str) -> Value {
    let matched: Vec<Value> = stages_of(lines, request)
        .into_iter()
        .filter(|line| line["stage"] == json!(stage))
        .collect();
    assert_eq!(
        matched.len(),
        1,
        "exactly one `{stage}` record for request {request}; the session recorded: {:?}",
        stages_of(lines, request)
            .iter()
            .map(|line| line["stage"].as_str().unwrap_or("?"))
            .collect::<Vec<_>>()
    );
    matched.into_iter().next().expect("one match")
}

/// The position of `stage` in the request's own record sequence.
fn stage_index(stages: &[Value], stage: &str) -> usize {
    stages
        .iter()
        .position(|line| line["stage"] == json!(stage))
        .unwrap_or_else(|| panic!("a `{stage}` stage record: {stages:#?}"))
}

/// The instrumented half of a `PooledPrepared` request, observed from the other
/// side of the wire.
///
/// Definition is the request an editor sends on a click, and the one
/// measures, so its four phases are the baseline's attribution. This is the test
/// that makes the instrumentation load-bearing: the records are asserted as
/// data, with their correlation fields, their order, and the queue depth the
/// gauge reported at each observation.
#[test]
fn a_pooled_prepared_request_records_six_correlated_stage_phases() {
    let traced = Traced::start(true);
    traced.handshake();
    let page_uri = traced.open_page();

    let answer = traced.ask(definition_request(7, &page_uri, USE_SITE), 7);
    // `textDocument/definition` answers the array shape for every non-empty
    // result, one location included: the reference server's declaration-target
    // identity (`document_definition` in `features/routing.rs`).
    let locations: Vec<lsp_types::Location> =
        serde_json::from_value(answer).expect("the definition answers a location array");
    assert_eq!(locations.len(), 1, "one declaration token");
    assert_eq!(
        locations[0].range.start, DECLARATION,
        "the request whose stages are read below is the one that answered"
    );
    let project_dir = traced.key.directory.clone();

    let lines = traced.finish();
    let stages = stages_of(&lines, 7);
    assert_eq!(
        stages.len(),
        6,
        "prepare, enqueued, start, compute_end and the serialize pair, once each: {stages:#?}"
    );

    for stage in [
        "prepare",
        "enqueued",
        "start",
        "compute_end",
        "serialize_start",
        "serialize_end",
    ] {
        let record = only_stage(&lines, 7, stage);
        assert_eq!(record["event"], json!("stage"), "{stage}");
        assert_eq!(record["stage"], json!(stage));
        assert_eq!(
            record["request"],
            json!(7),
            "{stage} is correlated by the wire request id"
        );
        assert_eq!(
            record["method"],
            json!("textDocument/definition"),
            "{stage} names the method it belongs to"
        );
        assert!(
            record["revision"].is_number(),
            "{stage} carries the revision the answer keys on: {record:#?}"
        );
        assert!(
            record["queue_depth"].is_number(),
            "{stage} carries the pool gauge as observed: {record:#?}"
        );
        assert!(
            record["elapsed_ms"].is_number(),
            "{stage} is stamped with session-relative time: {record:#?}"
        );
        assert_eq!(
            record["scope"],
            json!("project"),
            "{stage} lands in the project's own sink"
        );
        assert_eq!(
            record["project"],
            json!(project_dir),
            "{stage} names the project the tap was opened for"
        );
        assert_eq!(
            record["class"],
            json!("interactive"),
            "{stage} names the queue class the request belongs to"
        );
        assert_eq!(
            record["temperature"],
            json!("hot"),
            "{stage} names the temperature at request entry: {record:#?}"
        );
    }

    // One revision for all four phases: the observer freezes it where the
    // snapshot was captured, so a report can group the phases of one request
    // without re-deriving them from the clock.
    let revision = only_stage(&lines, 7, "prepare")["revision"].clone();
    for stage in [
        "enqueued",
        "start",
        "compute_end",
        "serialize_start",
        "serialize_end",
    ] {
        assert_eq!(
            only_stage(&lines, 7, stage)["revision"],
            revision,
            "`{stage}` carries the revision `prepare` did"
        );
    }

    // The gauge brackets the job (finding D2): from the moment the request was
    // accepted until its work finished, this job's own count is in the number.
    for stage in [
        "enqueued",
        "start",
        "compute_end",
        "serialize_start",
        "serialize_end",
    ] {
        let depth = only_stage(&lines, 7, stage)["queue_depth"]
            .as_u64()
            .expect("a number");
        assert!(
            depth >= 1,
            "`{stage}` must count the job it describes; the gauge read {depth}"
        );
    }

    // The order the recorder wrote them in. Only the two same-thread pairs are
    // promised — `enqueued` is recorded by the state owner after `spawn`
    // returns, while the worker may already have recorded `start`, and no phase
    // boundary is a clock order — but within a thread the queue is FIFO.
    let prepare = stage_index(&stages, "prepare");
    let enqueued = stage_index(&stages, "enqueued");
    let start = stage_index(&stages, "start");
    let compute_end = stage_index(&stages, "compute_end");
    assert!(prepare < enqueued, "prepare precedes enqueued: {stages:#?}");
    assert!(start < compute_end, "start precedes compute_end");
    assert!(
        compute_end < stage_index(&stages, "serialize_start"),
        "the answer exists before the response is projected: {stages:#?}"
    );
    assert!(
        stage_index(&stages, "serialize_start") < stage_index(&stages, "serialize_end"),
        "the response half is FIFO on the worker"
    );
    let elapsed = |stage: &str| {
        only_stage(&lines, 7, stage)["elapsed_ms"]
            .as_u64()
            .expect("ms")
    };
    assert!(
        elapsed("prepare") <= elapsed("enqueued"),
        "the state-owner half is monotonic"
    );
    assert!(
        elapsed("start") <= elapsed("compute_end"),
        "the worker half is monotonic"
    );
}

/// The other executor's own observation sites.
///
/// `Pooled` and `PooledPrepared` instrument their halves independently, so the
/// plain pooled path needs its own consumer: drop one of its `observe` calls and
/// only this test goes red.
#[test]
fn a_plain_pooled_request_records_the_same_six_phases() {
    let traced = Traced::start(true);
    traced.handshake();
    let page_uri = traced.open_page();

    traced.ask(document_diagnostic_request(8, &page_uri, None), 8);

    let lines = traced.finish();
    let stages = stages_of(&lines, 8);
    assert_eq!(
        stages.len(),
        6,
        "the pooled executor records prepare, enqueued, start, compute_end and the serialize pair: {stages:#?}"
    );
    for stage in [
        "prepare",
        "enqueued",
        "start",
        "compute_end",
        "serialize_start",
        "serialize_end",
    ] {
        let record = only_stage(&lines, 8, stage);
        assert_eq!(record["event"], json!("stage"), "{stage}");
        assert_eq!(
            record["method"],
            json!("textDocument/diagnostic"),
            "{stage}"
        );
        assert_eq!(record["request"], json!(8), "{stage}");
    }
    assert!(
        stage_index(&stages, "prepare") < stage_index(&stages, "enqueued"),
        "prepare precedes enqueued: {stages:#?}"
    );
    assert!(
        stage_index(&stages, "start") < stage_index(&stages, "compute_end"),
        "start precedes compute_end"
    );
    assert!(
        stage_index(&stages, "compute_end") < stage_index(&stages, "serialize_start"),
        "the answer exists before the response is projected"
    );
}

/// The tap is the whole instrument: a session started without one answers the
/// identical request and leaves the recorder with nothing to write.
///
/// This is the other half of finding D3's claim — the production entries that
/// pass `None` (`run_connection`, `run_connection_with_io`) must not pay for the
/// trace, and must not leak records into a session that asked for none.
#[test]
fn a_session_without_a_stage_tap_answers_identically_and_records_nothing() {
    let traced = Traced::start(false);
    traced.handshake();
    let page_uri = traced.open_page();

    let answer = traced.ask(definition_request(7, &page_uri, USE_SITE), 7);
    // The array shape is the protocol identity (see the pooled test above).
    let locations: Vec<lsp_types::Location> =
        serde_json::from_value(answer).expect("the same answer without a tap");
    assert_eq!(locations.len(), 1, "the answer is identical");
    assert_eq!(
        locations[0].range.start, DECLARATION,
        "the answer is identical"
    );

    let lines = traced.finish();
    assert!(
        lines.iter().all(|line| line["event"] != json!("stage")),
        "an untapped session records no stage phase: {lines:#?}"
    );
    assert_eq!(
        lines.len(),
        0,
        "and it creates no trace file at all: {lines:#?}"
    );
}
