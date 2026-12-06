//! End-to-end Zed jump latency and memory attribution harness.
//!
//! Unlike `zed_jump_bench` (which measures the server-side compute window
//! in-process), this harness launches the **real server child** —
//! `hapx serve lsp --experimental`, the only product entry since —
//! the same thing Zed does, and measures:
//!
//! - **client-observed latency**: request frame sent → response frame read,
//!   reported separately from any server-side number;
//! - **server-side stage brackets** reassembled from the debug-build JSONL
//!   protocol trace (`receive → prepare → enqueued → start → compute_end →
//!   write`, plus `deferred` for a request parked on a background preparation,
//!   correlated by request id. A release binary records no trace,
//!   so server-side attribution is only available for debug runs;
//! - **process memory**: RSS of the server child (and its process tree) via
//!   `ps`, sampled around scenarios and through a 100-round soak.
//!
//! Scenarios: cold start (fresh process per
//! sample), warm repeated jump, post-edit jump in a function body,
//! cross-file/cross-module jump under background-diagnostic contention, and
//! a diagnostic-contention run. Contract checks: `textDocument/typeDefinition`
//! must be advertised and answer, cancellation must not corrupt
//! the following answer, and a new session after shutdown must reproduce the
//! last known-good answer (no stale-value reuse).
//!
//! Usage:
//!
//! ```text
//! cargo build -p hapx            # debug: trace-capable
//! cargo build -p hapx --release  # release: latency truth
//! cargo run -p arkts-lsp --example zed_e2e_bench -- \
//!     --binary ../../target/debug/hapx --trace-dir /tmp/trace
//! ```
//!
//! The harness builds the hermetic environment `hapx` discovers
//! ([`HapxSession`]: a project below `--project-path` and a toolchain whose SDK
//! carries only its identity file) and writes the generated corpus into it, so
//! no toolchain store of the developer's is read.
//!
//! Every printed line is `key=value` so the output can be pasted into the
//! baseline report as evidence.
//!
//! The run is **fail-closed**: the contract decisions live in
//! [`arkts_lsp_test_support::bench_contract`] (pure, tested by
//! `tests/architecture/bench_contract.rs`), the harness feeds every observation through
//! them, and the process exits non-zero when any gate is violated — printing
//! one `contract_violation` line per failure before the verdict. A harness
//! that reports an unresolved cross-module scenario and exits 0 would be
//! evidence of nothing.

use std::collections::BTreeMap;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::unbounded;
use lsp_server::{Connection, Message, RequestId};
use serde_json::Value;

use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::bench_contract::{ContractGates, count_cross_targets};
use arkts_lsp_test_support::hapx_session::HapxSession;
use arkts_lsp_test_support::jump_bench::format_ms;
use arkts_lsp_test_support::protocol;
use arkts_lsp_test_support::replay::{Corpus, CorpusSpec};

/// Harness options (argv).
struct Options {
    binary: PathBuf,
    samples: usize,
    cold: usize,
    soak_rounds: usize,
    spec: CorpusSpec,
    trace_dir: Option<PathBuf>,
}

fn parse_options() -> Result<Options, String> {
    let mut options = Options {
        binary: PathBuf::new(),
        samples: 30,
        cold: 0,
        soak_rounds: 100,
        spec: CorpusSpec {
            modules: 2,
            files_per_module: 16,
            damaged: CorpusSpec::DEFAULT.damaged,
        },
        trace_dir: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .ok_or_else(|| format!("missing value for {name}"))
        };
        match argument.as_str() {
            "--binary" => options.binary = PathBuf::from(value("--binary")?),
            "--samples" => {
                options.samples = value("--samples")?
                    .parse()
                    .map_err(|_| "invalid --samples".to_string())?;
            }
            "--cold" => {
                options.cold = value("--cold")?
                    .parse()
                    .map_err(|_| "invalid --cold".to_string())?;
            }
            "--soak-rounds" => {
                options.soak_rounds = value("--soak-rounds")?
                    .parse()
                    .map_err(|_| "invalid --soak-rounds".to_string())?;
            }
            "--modules" => {
                options.spec.modules = value("--modules")?
                    .parse()
                    .map_err(|_| "invalid --modules".to_string())?;
            }
            "--files-per-module" => {
                options.spec.files_per_module = value("--files-per-module")?
                    .parse()
                    .map_err(|_| "invalid --files-per-module".to_string())?;
            }
            "--trace-dir" => options.trace_dir = Some(PathBuf::from(value("--trace-dir")?)),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if options.binary.as_os_str().is_empty() {
        return Err("--binary <path> is required (built hapx binary)".to_string());
    }
    if !options.spec.is_valid() {
        return Err("corpus spec is not generatable".to_string());
    }
    if options.samples == 0 {
        return Err("--samples must be at least 1".to_string());
    }
    if options.cold == 0 {
        options.cold = options.samples;
    }
    Ok(options)
}

/// Message-level counters the acceptance list asks for.
#[derive(Default)]
struct Counters {
    notifications: usize,
    server_requests: usize,
    error_responses: usize,
    cancel_sent: usize,
    cancel_answered_normally: usize,
    cancel_refused: usize,
    /// Cancel probes whose **follow-up** request failed: cancellation
    /// poisoned the session, which the acceptance list forbids.
    cancel_follow_up_failed: usize,
    /// Cancelled requests that never came back within the probe window.
    cancel_unanswered: usize,
    retries: usize,
}

/// The real server child plus a client-side `lsp_server::Connection` over
/// its stdio pipes, built the same way `server/stdio.rs` builds the server
/// side: own reader and writer threads, crossbeam channels as the queue.
struct ServerProcess {
    child: Child,
    conn: Connection,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    pid: u32,
}

impl ServerProcess {
    fn launch(session: &HapxSession, binary: &Path, trace_dir: Option<&Path>) -> ServerProcess {
        let mut command = session.command(binary, &[]);
        if let Some(dir) = trace_dir {
            command.arg("--lsp-trace-dir").arg(dir);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("launch the server binary");
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = child.stdout.take().expect("child stdout");
        let pid = child.id();

        let (to_writer, writer_in) = unbounded::<Message>();
        let (reader_out, from_reader) = unbounded::<Message>();

        let writer = std::thread::spawn(move || {
            let mut stdin = stdin;
            for message in writer_in.iter() {
                if message
                    .write(&mut stdin)
                    .and_then(|()| stdin.flush())
                    .is_err()
                {
                    break;
                }
            }
        });
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(message)) = Message::read(&mut reader) {
                if reader_out.send(message).is_err() {
                    break;
                }
            }
        });

        ServerProcess {
            child,
            conn: Connection {
                sender: to_writer,
                receiver: from_reader,
            },
            reader: Some(reader),
            writer: Some(writer),
            pid,
        }
    }

    fn rss_kb(&self) -> Option<u64> {
        let output = Command::new("ps")
            .args(["-o", "rss=", "-p", &self.pid.to_string()])
            .output()
            .ok()?;
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<u64>()
            .ok()
    }

    /// `send` + `wait for the matching Response`; count everything else.
    fn request(&self, message: Message, counters: &mut Counters) -> Option<lsp_server::Response> {
        let id = match &message {
            Message::Request(request) => request.id.clone(),
            _ => panic!("request() called with a non-request"),
        };
        self.conn.sender.send(message).expect("send to server");
        loop {
            match self.conn.receiver.recv() {
                Ok(Message::Response(response)) if response.id == id => return Some(response),
                Ok(Message::Response(_)) => {
                    counters.error_responses += 1;
                }
                Ok(Message::Notification(_)) => {
                    counters.notifications += 1;
                }
                Ok(Message::Request(_)) => {
                    counters.server_requests += 1;
                }
                Err(_) => panic!("server closed the connection"),
            }
        }
    }

    /// Timed `textDocument/definition` round trip: send frame → response
    /// frame, purely client-side. Returns `(latency, result-or-error-code)`.
    fn timed_definition(
        &self,
        id: i32,
        uri: &str,
        position: lsp_types::Position,
        counters: &mut Counters,
    ) -> (Duration, Result<Value, i32>) {
        let started = Instant::now();
        let response = self
            .request(protocol::definition_request(id, uri, position), counters)
            .expect("definition response");
        let latency = started.elapsed();
        (
            latency,
            match response.response_result {
                Ok(result) => Ok(result),
                Err(error) => Err(error.code),
            },
        )
    }

    /// Drive the handshake: initialize → initialized → preload pumps.
    /// Returns the initialize result (for capability checks) and the
    /// initialize round-trip latency.
    fn handshake(&self, root: &Path, counters: &mut Counters) -> (Value, Duration) {
        let started = Instant::now();
        let response = self
            .request(protocol::initialize_request(root), counters)
            .expect("initialize response");
        let latency = started.elapsed();
        let result = response.response_result.expect("initialize succeeded");
        self.conn
            .sender
            .send(protocol::initialized())
            .expect("send initialized");
        let passed = protocol::await_preload(&self.conn);
        counters.notifications += passed.len();
        (result, latency)
    }

    fn open(&self, uri: &str, version: i32, text: &str) {
        self.conn
            .sender
            .send(protocol::did_open(uri, version, text))
            .expect("send didOpen");
    }

    fn change(&self, uri: &str, version: i32, text: &str) {
        self.conn
            .sender
            .send(protocol::did_change(
                uri,
                version,
                vec![lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_string(),
                }],
            ))
            .expect("send didChange");
    }

    fn close(&self, uri: &str) {
        self.conn
            .sender
            .send(protocol::did_close(uri))
            .expect("send didClose");
    }

    /// Warm a target: repeatedly send definition until a non-empty answer,
    /// counting the wait for the stepped project build as retries. The final
    /// timed value excludes the warm-up only for the *last* successful send;
    /// warm-up is used solely before timed samples start.
    fn wait_for_answer(
        &self,
        next_id: &mut i32,
        uri: &str,
        position: lsp_types::Position,
        counters: &mut Counters,
    ) -> Option<Value> {
        for _ in 0..600 {
            let id = *next_id;
            *next_id += 1;
            let (_, outcome) = self.timed_definition(id, uri, position, counters);
            let locations = answer_locations(&outcome);
            if !locations.is_empty() {
                return Some(Value::Array(locations));
            }
            counters.retries += 1;
            std::thread::sleep(Duration::from_millis(25));
        }
        None
    }

    /// Clean shutdown: shutdown → exit → wait, joined transport threads.
    fn shutdown(mut self, counters: &mut Counters) -> ExitStatus {
        self.request(
            protocol::request(90, "shutdown", serde_json::Value::Null),
            counters,
        )
        .expect("shutdown response");
        self.conn
            .sender
            .send(protocol::notify("exit", serde_json::Value::Null))
            .expect("send exit");
        // Crossbeam has no `Sender::close`; drop the only sender so the
        // writer thread's `iter()` terminates. The field cannot be moved out
        // because `ServerProcess` implements `Drop`, so swap in a fresh
        // channel and let the old sender drop with the temporary.
        let (fresh_sender, _fresh_receiver) = unbounded::<Message>();
        drop(std::mem::replace(&mut self.conn.sender, fresh_sender));
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        self.child.wait().expect("server exits after exit")
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        // Only on paths that did not call `shutdown`: never leave a stray
        // server child behind.
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
    }
}

/// Nearest-rank percentile summary of client-side durations.
fn summarize(label: &str, durations: &[Duration]) {
    if durations.is_empty() {
        println!("summary scenario={label} samples=0");
        return;
    }
    let mut sorted = durations.to_vec();
    sorted.sort();
    let rank = |percentile: u32| {
        let index = (usize::try_from(percentile).unwrap() * sorted.len()).div_ceil(100);
        sorted[index.min(sorted.len()) - 1]
    };
    println!(
        "summary scenario={label} samples={} p50_ms={} p95_ms={} p99_ms={} min_ms={} max_ms={}",
        sorted.len(),
        format_ms(rank(50)),
        format_ms(rank(95)),
        format_ms(rank(99)),
        format_ms(sorted[0]),
        format_ms(sorted[sorted.len() - 1]),
    );
}

fn position_at(text: &str, pattern: &str, before: &str) -> lsp_types::Position {
    let found = text
        .find(pattern)
        .unwrap_or_else(|| panic!("pattern {pattern:?} not in the fixture text"));
    let offset = found + before.len();
    let line = text[..offset].matches('\n').count();
    let line_start = text[..offset]
        .rfind('\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    // Every target line in this corpus is ASCII, so a byte column is also a
    // UTF-16 column here; the harness documents that explicitly.
    let character = offset - line_start;
    lsp_types::Position {
        line: u32::try_from(line).unwrap(),
        character: u32::try_from(character).unwrap(),
    }
}

/// The server may answer `textDocument/definition` with a single `Location`
/// object or with a `Location[]` (both are legal in the LSP union); normalize
/// either successful shape into a list of location values.
fn answer_locations(outcome: &Result<Value, i32>) -> Vec<Value> {
    match outcome.as_ref() {
        Ok(Value::Array(locations)) => locations.clone(),
        Ok(location @ Value::Object(_)) => vec![location.clone()],
        _ => Vec::new(),
    }
}

/// One request's stage bracket from the trace (elapsed_ms, session clock).
#[derive(Default)]
struct Bracket {
    receive: Option<f64>,
    prepare: Option<f64>,
    /// The moment the request was parked on a background preparation
    /// Absent for a request whose inputs were already published,
    /// which is why the prepare-wait line below reports only the requests that
    /// actually waited.
    deferred: Option<f64>,
    enqueued: Option<f64>,
    start: Option<f64>,
    compute_end: Option<f64>,
    write: Option<f64>,
}

fn id_key(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Parse every `*.jsonl` under `root` (one subdirectory level) into
/// id-keyed stage brackets. A session writes one file per directory, named
/// `YYYYMMDD-HHmm-<id>.jsonl`; the scanner only needs the extension, so the
/// naming change does not touch it. Requests in this harness are strictly
/// sequenced with globally unique ids, so one bracket per id is exact.
fn parse_trace(root: &Path) -> BTreeMap<String, Bracket> {
    let mut brackets: BTreeMap<String, Bracket> = BTreeMap::new();
    let mut files = Vec::new();
    let mut visit = |directory: &Path, nested: bool| {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && nested {
                if let Ok(inner) = std::fs::read_dir(&path) {
                    for inner in inner.flatten() {
                        let child = inner.path();
                        if child
                            .extension()
                            .is_some_and(|extension| extension == "jsonl")
                        {
                            files.push(child);
                        }
                    }
                }
            } else if path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            {
                files.push(path);
            }
        }
    };
    visit(root, true);
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for line in text.lines() {
            let Ok(record) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let elapsed = record.get("elapsed_ms").and_then(Value::as_f64);
            let Some(elapsed) = elapsed else { continue };
            match record.get("event").and_then(Value::as_str) {
                Some("message")
                    if record.get("direction").and_then(Value::as_str)
                        == Some("client_to_server") =>
                {
                    let message = record.get("message");
                    if let Some(id) = message.and_then(|message| message.get("id"))
                        && message.and_then(|message| message.get("method")).is_some()
                    {
                        brackets.entry(id_key(id)).or_default().receive = Some(elapsed);
                    }
                }
                Some("send")
                    if record.get("direction").and_then(Value::as_str)
                        == Some("server_to_client") =>
                {
                    if let Some(id) = record.get("message").and_then(|message| message.get("id")) {
                        brackets.entry(id_key(id)).or_default().write = Some(elapsed);
                    }
                }
                Some("stage") => {
                    let Some(request) = record.get("request") else {
                        continue;
                    };
                    let bracket = brackets.entry(id_key(request)).or_default();
                    let slot = match record.get("stage").and_then(Value::as_str) {
                        Some("prepare") => &mut bracket.prepare,
                        Some("deferred") => &mut bracket.deferred,
                        Some("enqueued") => &mut bracket.enqueued,
                        Some("start") => &mut bracket.start,
                        Some("compute_end") => &mut bracket.compute_end,
                        _ => continue,
                    };
                    *slot = Some(elapsed);
                }
                _ => {}
            }
        }
    }
    brackets
}

/// Print the server-side bracket summary for one scenario's request ids.
fn summarize_brackets(label: &str, ids: &[i32], brackets: &BTreeMap<String, Bracket>) {
    let mut windows = Vec::new();
    let mut waits = Vec::new();
    let mut prepare_waits = Vec::new();
    let mut computes = Vec::new();
    let mut writes = Vec::new();
    let mut complete = 0usize;
    for id in ids {
        let Some(bracket) = brackets.get(&id.to_string()) else {
            continue;
        };
        if let (Some(receive), Some(write)) = (bracket.receive, bracket.write) {
            windows.push(write - receive);
        }
        if let (Some(enqueued), Some(start)) = (bracket.enqueued, bracket.start) {
            waits.push(start - enqueued);
        }
        // The preparation wait: how long a request that needed an unpublished
        // input waited for the background build to publish it.
        // `deferred` is the first dispatch's park and `enqueued` the
        // re-dispatch's seat, so their difference is the wait, not the queue.
        if let (Some(deferred), Some(enqueued)) = (bracket.deferred, bracket.enqueued) {
            prepare_waits.push(enqueued - deferred);
        }
        if let (Some(prepare), Some(compute_end)) = (bracket.prepare, bracket.compute_end) {
            computes.push(compute_end - prepare);
        }
        if let (Some(compute_end), Some(write)) = (bracket.compute_end, bracket.write) {
            writes.push(write - compute_end);
        }
        if bracket.receive.is_some() && bracket.write.is_some() {
            complete += 1;
        }
    }
    let percentiles = |label: &str, values: &mut Vec<f64>| {
        if values.is_empty() {
            return;
        }
        values.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let rank = |percentile: usize| {
            let index = (percentile * values.len()).div_ceil(100);
            values[index.min(values.len()) - 1]
        };
        println!(
            "server_stage scenario={label} measure={measure} samples={} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3}",
            values.len(),
            rank(50),
            rank(95),
            rank(99),
            measure = label,
        );
    };
    println!(
        "server_bracket scenario={label} complete_requests={complete} of {}",
        ids.len()
    );
    percentiles("scenario_receive_to_write", &mut windows);
    percentiles("scenario_queue_wait", &mut waits);
    percentiles("scenario_prepare_wait", &mut prepare_waits);
    percentiles("scenario_prepare_to_compute_end", &mut computes);
    percentiles("scenario_compute_end_to_write", &mut writes);
}

fn main() {
    let options = match parse_options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };

    let binary = std::path::absolute(&options.binary).expect("--binary path");
    let helps = Command::new(&binary)
        .args(["serve", "lsp", "--help"])
        .output()
        .expect("run `hapx serve lsp --help`");
    let help_text = String::from_utf8_lossy(&helps.stdout);
    let trace_capable = help_text.contains("--lsp-trace-dir");
    let digest = Command::new("shasum")
        .args(["-a", "256", &binary.display().to_string()])
        .output()
        .ok()
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .next()
                .unwrap_or("unknown")
                .to_string()
        })
        .unwrap_or_else(|| "unknown".to_string());
    println!("info server_binary={}", binary.display());
    println!("info server_binary_sha256={digest}");
    println!(
        "info server_profile={}",
        if trace_capable { "debug" } else { "release" }
    );
    println!(
        "info cores={}",
        std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(0)
    );
    println!(
        "info os={} arch={}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!(
        "info samples={} cold={} soak_rounds={}",
        options.samples, options.cold, options.soak_rounds
    );

    if !trace_capable && options.trace_dir.is_some() {
        eprintln!(
            "a release binary rejects --lsp-trace-dir; use a debug build for stage attribution"
        );
        std::process::exit(2);
    }

    let corpus = Corpus::generate(options.spec);
    let summary = corpus.summary();
    println!(
        "info corpus_files={} corpus_damaged={} corpus_source_bytes={}",
        summary.files, summary.damaged, summary.source_bytes
    );

    let tempdir = tempfile::TempDir::new().expect("temporary project directory");
    // The hermetic environment hapx discovers: a project below `--project-path`
    // and a registered toolchain whose SDK holds only its identity file, so the
    // measurement never reads a developer's toolchain store.
    let session = HapxSession::new();
    let root = session.project_root.clone();
    corpus.write(&root).expect("write the synthetic project");

    let trace_run = if trace_capable {
        let dir = options
            .trace_dir
            .clone()
            .unwrap_or_else(|| tempdir.path().join("trace"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the trace directory");
        Some(dir)
    } else {
        None
    };

    // ids are globally unique so trace brackets map one request to one id.
    let mut next_id: i32 = 100;
    let mut counters = Counters::default();
    // Every contract decision of the run lands here; the process exits
    // non-zero when any gate is violated.
    let mut gates = ContractGates::new();

    // ---- primary session ------------------------------------------------
    let primary = ServerProcess::launch(&session, &binary, trace_run.as_deref());
    println!("proc pid={} ppid={}", primary.pid, std::process::id());
    let (initialize_result, initialize_ms) = primary.handshake(&root, &mut counters);
    println!(
        "phase=initialize client_ms={} rss_kb={:?}",
        format_ms(initialize_ms),
        primary.rss_kb()
    );

    let warm_text = corpus.text(0, 1);
    let warm_uri = path_to_uri(&corpus.source_path(&root, 0, 1));
    primary.open(&warm_uri, 1, warm_text);

    // Capability contract: typeDefinition is served and must be advertised.
    let capabilities = initialize_result
        .get("capabilities")
        .cloned()
        .unwrap_or(Value::Null);
    let advertised = capabilities.get("typeDefinitionProvider").is_some();
    println!("contract typedefinition_advertised={advertised}");
    gates.type_definition_advertised(advertised);

    // Warm-up (not timed): wait out the stepped project build. The target is
    // the import specifier, the same answerable first-identifier selection
    // `zed_jump_bench` uses; the interface name in an `implements` clause is a
    // known-unanswered syntax position and must not be used here.
    let warm_position = position_at(warm_text, "import { Widget_0_000 }", "import { ");
    let warm_answer =
        primary.wait_for_answer(&mut next_id, &warm_uri, warm_position, &mut counters);
    gates.warm_target(warm_answer.is_some(), counters.retries);
    let Some(last_warm_answer) = warm_answer else {
        // Nothing measured after this is evidence: every scenario would be
        // summarizing the empty. Name the gate and fail closed.
        eprintln!("the warm target never produced a definition; aborting");
        exit_verdict(&gates);
    };
    println!(
        "phase=warmup ready_retries={} rss_kb={:?}",
        counters.retries,
        primary.rss_kb()
    );

    let mut warm_latencies = Vec::new();
    let mut warm_ids = Vec::new();
    let mut body_latencies = Vec::new();
    let mut body_ids = Vec::new();
    let mut cross_latencies = Vec::new();
    let mut cross_ids = Vec::new();
    let mut contention_latencies = Vec::new();
    let mut contention_ids = Vec::new();

    // ---- scenario: warm repeated jump (same target, same session) -------
    for sample in 0..options.samples {
        let id = next_id;
        next_id += 1;
        let (latency, _) = primary.timed_definition(id, &warm_uri, warm_position, &mut counters);
        warm_latencies.push(latency);
        warm_ids.push(id);
        if sample % 7 == 6 {
            // Cancellation probe: cancel a fresh request immediately after
            // sending it, then verify the next request answers normally.
            let cancelled_id = next_id;
            next_id += 1;
            primary
                .conn
                .sender
                .send(protocol::definition_request(
                    cancelled_id,
                    &warm_uri,
                    warm_position,
                ))
                .expect("send cancel-probe request");
            primary
                .conn
                .sender
                .send(protocol::cancel_request(cancelled_id))
                .expect("send $/cancelRequest");
            counters.cancel_sent += 1;
            // Drain until the cancelled request's own response arrives; the
            // server either answers normally or refuses with a cancellation
            // error code — both are recorded, neither may poison the session.
            loop {
                let Ok(message) = primary
                    .conn
                    .receiver
                    .recv_timeout(std::time::Duration::from_secs(5))
                else {
                    // A cancelled request that never came back is a failure,
                    // not an abort: count it and let the cancellation gate
                    // carry the verdict at the end of the run.
                    counters.cancel_unanswered += 1;
                    break;
                };
                match message {
                    Message::Response(response) if response.id == RequestId::from(cancelled_id) => {
                        match response.response_result {
                            Ok(_) => counters.cancel_answered_normally += 1,
                            Err(_) => counters.cancel_refused += 1,
                        }
                        break;
                    }
                    Message::Response(_) => counters.error_responses += 1,
                    Message::Notification(_) => counters.notifications += 1,
                    Message::Request(_) => counters.server_requests += 1,
                }
            }
            warmup_check_next(
                &primary,
                &mut next_id,
                &warm_uri,
                warm_position,
                &mut counters,
            );
        }
    }
    summarize("warm", &warm_latencies);
    gates.scenario_samples("warm", warm_latencies.len(), options.samples);
    gates.cancellation(
        counters.cancel_sent,
        counters.cancel_follow_up_failed,
        counters.cancel_unanswered,
    );

    // ---- scenario: post-edit jump in a function body ---------------------
    let body_position = position_at(warm_text, "new Widget_0_000(", "new ");
    let mut edited = warm_text.to_string();
    for round in 0..options.samples {
        let version = i32::try_from(2 + round).expect("sample count fits in i32");
        edited.push_str(&format!("// edit {round}\n"));
        primary.change(&warm_uri, version, &edited);
        let id = next_id;
        next_id += 1;
        let (latency, _) = primary.timed_definition(id, &warm_uri, body_position, &mut counters);
        body_latencies.push(latency);
        body_ids.push(id);
    }
    summarize("post_edit", &body_latencies);
    gates.scenario_samples("post_edit", body_latencies.len(), options.samples);

    // ---- scenario: cross-file / cross-module jump ------------------------
    let cross_text = corpus.text(1, 0);
    let cross_uri = path_to_uri(&corpus.source_path(&root, 1, 0));
    primary.open(&cross_uri, 1, cross_text);
    let cross_position = position_at(cross_text, "import { BasePart", "import { ");
    let mut cross_samples: Vec<Vec<Value>> = Vec::new();
    for _ in 0..options.samples {
        let id = next_id;
        next_id += 1;
        let (latency, outcome) =
            primary.timed_definition(id, &cross_uri, cross_position, &mut counters);
        cross_latencies.push(latency);
        cross_ids.push(id);
        cross_samples.push(answer_locations(&outcome));
    }
    // The decision is the shared, tested predicate — the harness does not
    // spell it out again here (, finding D1: the inline copy was a
    // print-only check nothing could break).
    let cross_targets = count_cross_targets(&cross_samples, &warm_uri);
    summarize("cross_file", &cross_latencies);
    println!(
        "contract cross_file_resolved_samples={cross_targets} of {}",
        options.samples
    );
    gates.scenario_samples("cross_file", cross_latencies.len(), options.samples);
    gates.cross_file_resolved(cross_targets, options.samples);

    // ---- scenario: background-diagnostic contention ----------------------
    for round in 0..options.samples {
        let diagnostic_id = next_id;
        next_id += 1;
        let definition_id = next_id;
        next_id += 1;
        // Two requests in flight at once: the definition queues behind the
        // diagnostic (both are pooled work), which is the contention the
        // acceptance list asks about.
        primary
            .conn
            .sender
            .send(protocol::document_diagnostic_request(
                diagnostic_id,
                &warm_uri,
                None,
            ))
            .expect("send diagnostic");
        let started = Instant::now();
        primary
            .conn
            .sender
            .send(protocol::definition_request(
                definition_id,
                &warm_uri,
                warm_position,
            ))
            .expect("send definition");
        let mut definition_latency = None;
        for _ in 0..2 {
            match primary.conn.receiver.recv() {
                Ok(Message::Response(response)) => {
                    let expected = lsp_server::RequestId::from(definition_id);
                    if response.id == expected {
                        definition_latency = Some(started.elapsed());
                    }
                    if response.response_result.is_err() {
                        counters.error_responses += 1;
                    }
                }
                Ok(Message::Notification(_)) => counters.notifications += 1,
                Ok(Message::Request(_)) => counters.server_requests += 1,
                Err(_) => panic!("server closed during contention"),
            }
        }
        if let Some(latency) = definition_latency {
            contention_latencies.push(latency);
            contention_ids.push(definition_id);
        } else {
            eprintln!("contention round {round}: definition response missing");
        }
    }
    summarize("diagnostic_contention", &contention_latencies);
    gates.scenario_samples(
        "diagnostic_contention",
        contention_latencies.len(),
        options.samples,
    );
    gates.contention_responses(contention_latencies.len(), options.samples);

    // ---- contract: typeDefinition answer ----------------------------------
    let id = next_id;
    next_id += 1;
    let refusal = primary.timed_definition(id, &warm_uri, warm_position, &mut counters);
    drop(refusal);
    let type_definition = primary.request(
        protocol::request(
            id,
            "textDocument/typeDefinition",
            lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: protocol::uri(&warm_uri),
                },
                position: warm_position,
            },
        ),
        &mut counters,
    );
    let error_code = type_definition
        .and_then(|response| response.response_result.err())
        .map(|error| error.code);
    match error_code {
        Some(code) => println!("contract typedefinition_answered=false error_code={code}"),
        None => println!("contract typedefinition_answered=true"),
    }
    gates.type_definition_answered(error_code);

    // ---- scenario: 100-round edit -> jump -> close soak -------------------
    let mut soak_rss: Vec<u64> = Vec::new();
    let mut soak_failures = 0usize;
    for round in 0..options.soak_rounds {
        let version = 1000 + round as i32;
        edited.push_str("// soak\n");
        primary.change(&warm_uri, version, &edited);
        let id = next_id;
        next_id += 1;
        let (_latency, outcome) =
            primary.timed_definition(id, &warm_uri, warm_position, &mut counters);
        if answer_locations(&outcome).is_empty() {
            soak_failures += 1;
        }
        primary.close(&warm_uri);
        primary.open(&warm_uri, version + 1, &edited);
        if (round % 10 == 0 || round + 1 == options.soak_rounds)
            && let Some(rss) = primary.rss_kb()
        {
            soak_rss.push(rss);
            println!(
                "soak round={} rss_kb={rss} failures={soak_failures}",
                round + 1
            );
        }
    }

    // ---- contract: 100-round edit -> jump -> close soak -------------------
    gates.soak(soak_failures, options.soak_rounds);

    // ---- cleanup: shutdown, exit status, no stale reuse after reload -----
    let status = primary.shutdown(&mut counters);
    gates.clean_shutdown(status.success(), status.code());
    println!(
        "phase=shutdown success={} exit_code={:?} notifications={} server_requests={} error_responses={} cancel_sent={} cancel_answered_normally={} cancel_refused={} cancel_follow_up_failed={} cancel_unanswered={} retries={}",
        status.success(),
        status.code(),
        counters.notifications,
        counters.server_requests,
        counters.error_responses,
        counters.cancel_sent,
        counters.cancel_answered_normally,
        counters.cancel_refused,
        counters.cancel_follow_up_failed,
        counters.cancel_unanswered,
        counters.retries,
    );

    let mut verification_counters = Counters::default();
    let verifier = ServerProcess::launch(&session, &binary, None);
    verifier.handshake(&root, &mut verification_counters);
    verifier.open(&warm_uri, 1, &edited);
    let reload_position_target = warm_position;
    let answer = verifier.wait_for_answer(
        &mut next_id,
        &warm_uri,
        reload_position_target,
        &mut verification_counters,
    );
    let reproduced = answer == Some(last_warm_answer);
    println!("contract no_stale_reuse_after_reload={reproduced} (answers-equal)");
    gates.reload_answer(reproduced);
    verifier.shutdown(&mut verification_counters);

    // ---- scenario: cold start (fresh process per sample) ------------------
    let mut cold_ready = Vec::new();
    let mut cold_jump = Vec::new();
    let mut cold_rss = Vec::new();
    for _ in 0..options.cold {
        let cold = ServerProcess::launch(&session, &binary, None);
        let started = Instant::now();
        let mut local = Counters::default();
        cold.handshake(&root, &mut local);
        cold_ready.push(started.elapsed());
        cold.open(&warm_uri, 1, warm_text);
        let jump_started = Instant::now();
        // `wait_for_answer` retries internally while the stepped project build
        // resolves the target; the timed window covers warm-up + final hop,
        // matching what a cold Zed window observes for its first jump.
        cold.wait_for_answer(&mut next_id, &warm_uri, warm_position, &mut local);
        cold_jump.push(jump_started.elapsed());
        if let Some(rss) = cold.rss_kb() {
            cold_rss.push(rss);
        }
        cold.shutdown(&mut local);
    }
    summarize("cold_initialize", &cold_ready);
    summarize("cold_first_jump", &cold_jump);
    if !cold_rss.is_empty() {
        cold_rss.sort();
        let middle = cold_rss[cold_rss.len() / 2];
        println!(
            "cold rss_at_ready_kb min={} p50={middle} max={} samples={}",
            cold_rss[0],
            cold_rss[cold_rss.len() - 1],
            cold_rss.len()
        );
    }

    // ---- server-side stage brackets from the trace ------------------------
    if let Some(dir) = &trace_run {
        // Give the writer thread a moment to flush the final records.
        std::thread::sleep(Duration::from_millis(300));
        let brackets = parse_trace(dir);
        println!("trace records_ids={} dir={}", brackets.len(), dir.display());
        summarize_brackets("warm", &warm_ids, &brackets);
        summarize_brackets("post_edit", &body_ids, &brackets);
        summarize_brackets("cross_file", &cross_ids, &brackets);
        summarize_brackets("diagnostic_contention", &contention_ids, &brackets);
    } else {
        println!("trace unavailable=release-binary-records-no-stage-brackets");
    }

    // ---- verdict: every gate, then the fail-closed exit ------------------
    exit_verdict(&gates);
}

/// Print the run's contract verdict and exit accordingly: `0` when every
/// gate passed, `1` when any is violated — one `contract_violation` line
/// naming each failed gate first (, finding D1: a print-only check
/// that always exits 0 is not a check).
fn exit_verdict(gates: &ContractGates) -> ! {
    for line in gates.report_lines() {
        println!("{line}");
    }
    println!("{}", gates.status_line());
    if gates.is_clean() {
        std::process::exit(0);
    }
    std::process::exit(1);
}

/// After cancelling a request, the next request must answer normally; this
/// probe keeps the harness honest about cancellation not poisoning state.
/// The verdict feeds the cancellation gate (`cancel_follow_up_failed`), not
/// the cancelled request's own outcome counters.
fn warmup_check_next(
    server: &ServerProcess,
    next_id: &mut i32,
    uri: &str,
    position: lsp_types::Position,
    counters: &mut Counters,
) {
    let id = *next_id;
    *next_id += 1;
    let (_, outcome) = server.timed_definition(id, uri, position, counters);
    if outcome.is_err() {
        counters.cancel_follow_up_failed += 1;
    }
}
