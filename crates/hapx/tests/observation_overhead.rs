//! Observation overhead and object-release regressions.
//!
//! # What runs by default
//!
//! The default `cargo test` runs the deterministic half of this target and takes
//! no measurement that can flake:
//!
//! The deterministic half takes no measurement that can flake:
//!
//! * the same request script through `--memory-stats=off` and `=detailed`
//!   answers byte-identically;
//! * an `off` session answers `arkts/runtimeStats` with an all-`unavailable`
//!   document, delivers no periodic summary and writes no summary line (the
//!   `--verbose` half lives in `lsp_native_process`, not here);
//! * object release and cache steady state are checked in the owning modules
//!   (`AnalysisHost`, the parse cache, the semantic cache), not through RSS;
//! * a failed sampling source is `unavailable` **with its reason** and never
//!   changes an answer; an `off` snapshot does not even call the reader;
//! * the metrics modules spawn no process (source scan), and the harness
//!   contract's rows, debug refusal, parameter errors and default output
//!   directory are pinned. The `#[test]` names are the authority for the
//!   individual pins.
//!
//! # The measurement
//!
//! [`generate_overhead_report`] is `#[ignore]`d and **release-only**: a debug
//! build's timings say nothing about the release binary a user gets, so the
//! generator refuses one by name. It runs one real
//! `hapx serve lsp --experimental` session per row of [`ROWS`] over one shared
//! synthetic corpus, measures a pipelined request batch per round, one
//! `arkts/runtimeStats` read per row at that row's request level, and the
//! process readings the session leaves behind, then writes the record
//! [`arkts_lsp::metrics::overhead`] renders:
//!
//! ```text
//! cargo test --release -p hapx --test observation_overhead -- --ignored --nocapture
//! target/performance/<run>/overhead.json
//! ```
//!
//! The record is evidence, not a gate: nothing in it asserts a wall time, and a
//! cost that moves with the machine is reported as a distribution, never as a
//! pass/fail. Only the explicit object/cache budgets of the time-series report
//!  can fail a comparison.
//!
//! # Environment contract
//!
//! | variable | default | meaning |
//! | --- | --- | --- |
//! | `HAPX_OVERHEAD_DIR` | `<target>/performance/<run>` | where the record goes |
//! | `HAPX_OVERHEAD_RUN` | the start timestamp | the run directory's name |
//! | `HAPX_OVERHEAD_INTERVAL_MS` | `100` | the sampler interval sampling rows run with |
//! | `HAPX_OVERHEAD_ROUNDS` | `5` | measured request rounds per row |
//! | `HAPX_OVERHEAD_SAMPLES` | `5` | `arkts/runtimeStats` reads measured per row |
//! | `HAPX_OVERHEAD_MODULES` | `2` | corpus modules |
//! | `HAPX_OVERHEAD_FILES_PER_MODULE` | `8` | corpus files per module |
//! | `HAPX_OVERHEAD_DAMAGED` | `1` | damaged files planted in the corpus |
//! | `HAPX_OVERHEAD_KEEP_TEMP` | unset | keep the temporary project for inspection |
//! | `HAPX_OVERHEAD_COMMIT` | `unknown` | the commit to record |

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use arkts_lsp::Level;
use arkts_lsp::analysis::check::CheckProfile;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::metrics::collect::{self, RequestGauges};
use arkts_lsp::metrics::overhead::{
    ComponentCost, Environment, Latency, ModeCost, OVERHEAD_FILE, OVERHEAD_REPORT,
    OVERHEAD_SCHEMA_VERSION, OverheadRecord, Workload,
};
use arkts_lsp::metrics::proc::{ProcessReader, StdProcessReader};
use arkts_lsp::metrics::sampler::SamplerGauges;
use arkts_lsp::metrics::summary::{SUMMARY_PREFIX, summary};
use arkts_lsp::metrics::{Accounting, LifecycleClass, Metric, RuntimeStats};
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::hapx_session::HapxSession;
use arkts_lsp_test_support::protocol::{
    SHUTDOWN_ID, did_change, did_open, document_diagnostic_request, exit_notification,
    hover_request, initialize_request, initialized, request, shutdown_request,
};
use arkts_lsp_test_support::replay::{
    Corpus, CorpusSpec, CorpusSummary, diagnose_all, same_results,
};
use lsp_server::Message;
use lsp_types::{Position, TextDocumentContentChangeEvent};

/// How long one expected frame — or the child's exit — is waited for.
const CHILD_WAIT: Duration = Duration::from_secs(180);

/// The documents the measured script opens and queries.
const WORKLOAD_FILES: usize = 4;

/// Requests one measured round sends: one diagnostic and one hover per file.
const REQUESTS_PER_ROUND: u32 = (WORKLOAD_FILES as u32) * 2;

/// The four rows of the comparison, in recording order.
///
/// `deep` is not a session mode: its row runs a `detailed` session and asks for
/// one-shot `deep` snapshots, which is exactly the split defines.
const ROWS: &[Row] = &[
    Row {
        mode: "off",
        session_level: "off",
        request_level: "off",
    },
    Row {
        mode: "basic",
        session_level: "basic",
        request_level: "basic",
    },
    Row {
        mode: "detailed",
        session_level: "detailed",
        request_level: "detailed",
    },
    Row {
        mode: "deep",
        session_level: "detailed",
        request_level: "deep",
    },
];

/// One row: what the session runs at and what its snapshot reads ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Row {
    mode: &'static str,
    session_level: &'static str,
    request_level: &'static str,
}

impl Row {
    /// The `arkts/runtimeStats` request one measurement of this row sends.
    fn stats_request(self, id: i32) -> Message {
        request(
            id,
            "arkts/runtimeStats",
            serde_json::json!({ "level": self.request_level }),
        )
    }
}

// ------------------------------------------------------------- configuration

/// One measurement run's parameters, parsed from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Config {
    dir: PathBuf,
    interval_ms: u64,
    rounds: u32,
    samples: u32,
    spec: CorpusSpec,
    keep_temp: bool,
    commit: String,
}

impl Config {
    /// Parse the documented variables out of `values`.
    ///
    /// Pure, so the default tests can exercise every rejection without touching
    /// the process environment (which parallel tests share).
    fn parse(values: &BTreeMap<String, String>, default_dir: PathBuf) -> Result<Config, String> {
        let get = |key: &str| values.get(key).map(String::as_str);
        let number = |key: &str, default: u64| -> Result<u64, String> {
            match get(key) {
                None | Some("") => Ok(default),
                Some(text) => text
                    .parse::<u64>()
                    .map_err(|error| format!("{key}={text:?} is not a whole number: {error}")),
            }
        };
        let interval_ms = number("HAPX_OVERHEAD_INTERVAL_MS", 100)?;
        if interval_ms == 0 {
            return Err(
                "HAPX_OVERHEAD_INTERVAL_MS=0 is refused: a sampling loop with no wait is not an \
                 interval"
                    .to_owned(),
            );
        }
        let rounds = number("HAPX_OVERHEAD_ROUNDS", 5)?;
        if rounds == 0 {
            return Err(
                "HAPX_OVERHEAD_ROUNDS=0 is refused: a comparison needs a measured round".to_owned(),
            );
        }
        let samples = number("HAPX_OVERHEAD_SAMPLES", 5)?;
        if samples == 0 {
            return Err(
                "HAPX_OVERHEAD_SAMPLES=0 is refused: a snapshot cost needs a measured read"
                    .to_owned(),
            );
        }
        let modules = number("HAPX_OVERHEAD_MODULES", 2)?;
        let files_per_module = number("HAPX_OVERHEAD_FILES_PER_MODULE", 8)?;
        let damaged = number("HAPX_OVERHEAD_DAMAGED", 1)?;
        let to_usize = |key: &str, value: u64| -> Result<usize, String> {
            usize::try_from(value).map_err(|error| format!("{key}={value} does not fit: {error}"))
        };
        let spec = CorpusSpec {
            modules: to_usize("HAPX_OVERHEAD_MODULES", modules)?,
            files_per_module: to_usize("HAPX_OVERHEAD_FILES_PER_MODULE", files_per_module)?,
            damaged: to_usize("HAPX_OVERHEAD_DAMAGED", damaged)?,
        };
        if !spec.is_valid() {
            return Err(format!(
                "the corpus {}x{} with {damaged} damaged files cannot be generated; \
                 HAPX_OVERHEAD_MODULES, HAPX_OVERHEAD_FILES_PER_MODULE and HAPX_OVERHEAD_DAMAGED \
                 must name a project with at least two undamaged files",
                spec.modules, spec.files_per_module
            ));
        }
        Ok(Config {
            dir: default_dir,
            interval_ms,
            rounds: u32::try_from(rounds).map_err(|error| format!("rounds: {error}"))?,
            samples: u32::try_from(samples).map_err(|error| format!("samples: {error}"))?,
            spec,
            keep_temp: get("HAPX_OVERHEAD_KEEP_TEMP").is_some_and(|text| !text.is_empty()),
            commit: get("HAPX_OVERHEAD_COMMIT").unwrap_or("unknown").to_owned(),
        })
    }

    /// [`parse`](Self::parse) over the process environment and the documented
    /// default directory.
    fn from_env() -> Result<Config, String> {
        let values: BTreeMap<String, String> = std::env::vars().collect();
        let run = run_name(&values, &arkts_lsp::metrics::now_millis().to_string());
        let dir = default_dir(&values, &run);
        Config::parse(&values, dir)
    }

    /// The corpus descriptor an [`OverheadRecord`] records.
    fn descriptor(&self, summary: &CorpusSummary) -> String {
        format!(
            "corpus:{}x{}/damaged={}/files={}/bytes={}",
            self.spec.modules,
            self.spec.files_per_module,
            self.spec.damaged,
            summary.files,
            summary.source_bytes
        )
    }

    /// The interval a row's session runs with; `off` gets none.
    fn interval_for(&self, row: Row) -> u64 {
        if row.session_level == "off" {
            0
        } else {
            self.interval_ms
        }
    }
}

/// The workspace `target` root: `CARGO_TARGET_DIR` when it is set, else the
/// manifest-relative `target` directory.
fn target_root(values: &BTreeMap<String, String>) -> PathBuf {
    values
        .get("CARGO_TARGET_DIR")
        .filter(|text| !text.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join("target")
        })
}

/// The run directory's name: `HAPX_OVERHEAD_RUN` when it is set, else `fallback`.
fn run_name(values: &BTreeMap<String, String>, fallback: &str) -> String {
    values
        .get("HAPX_OVERHEAD_RUN")
        .filter(|text| !text.is_empty())
        .cloned()
        .unwrap_or_else(|| fallback.to_owned())
}

/// The documented default output directory, `<target>/performance/<run>`.
fn default_dir(values: &BTreeMap<String, String>, fallback_run: &str) -> PathBuf {
    target_root(values)
        .join("performance")
        .join(run_name(values, fallback_run))
}

/// Why an optimised build is required, or `Ok` when this one is optimised.
fn require_optimised(debug: bool, profile: &str) -> Result<(), String> {
    if debug {
        return Err(format!(
            "the overhead comparison measures an optimised binary, and this build is {profile}: \
             run `cargo test --release -p hapx --test observation_overhead -- --ignored \
             --nocapture`"
        ));
    }
    Ok(())
}

// --------------------------------------------------------------- the session

/// A real `hapx serve lsp --experimental` child, speaking framed LSP.
///
/// The child is killed on drop, so a panicking script cannot leave a process
/// behind: cleanup is a property of the type, not of the happy path.
struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    frames: Receiver<Message>,
    stderr: Option<std::thread::JoinHandle<String>>,
}

impl Session {
    fn start(session: &HapxSession, root: &Path, row: Row, interval_ms: u64) -> Session {
        // `command_for_project` already spells `serve lsp --experimental`; the
        // only extra arguments are the observation flags. An interval with
        // `off` is refused by the CLI (`off` has no sampler), so it is passed
        // only for a mode that samples.
        let mode_argument = format!("--memory-stats={}", row.session_level);
        let interval_argument = format!("--memory-stats-interval={interval_ms}ms");
        let args: Vec<&str> = if row.session_level == "off" || interval_ms == 0 {
            vec![mode_argument.as_str()]
        } else {
            vec![mode_argument.as_str(), interval_argument.as_str()]
        };
        let mut child = session
            .command_for_project(Path::new(env!("CARGO_BIN_EXE_hapx")), root, &args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the hapx binary starts");
        let stdin = child.stdin.take().expect("the child's stdin pipe");
        let stdout = child.stdout.take().expect("the child's stdout pipe");
        let stderr_pipe = child.stderr.take().expect("the child's stderr pipe");
        let (sender, frames) = channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(message)) = Message::read(&mut reader) {
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            let mut reader = BufReader::new(stderr_pipe);
            let mut line = String::new();
            while std::io::BufRead::read_line(&mut reader, &mut line).is_ok_and(|read| read > 0) {
                text.push_str(&line);
                line.clear();
            }
            text
        });
        Session {
            child,
            stdin: Some(stdin),
            frames,
            stderr: Some(stderr),
        }
    }

    fn send(&mut self, message: &Message) {
        let stdin = self.stdin.as_mut().expect("the child's stdin is open");
        message
            .write(stdin)
            .expect("the request is written to the child");
        stdin.flush().expect("the pipe flushes");
    }

    fn next_frame(&mut self) -> Message {
        match self.frames.recv_timeout(CHILD_WAIT) {
            Ok(message) => message,
            Err(error) => {
                // A child that exited has said why on stderr; include it.
                let stderr = self
                    .stderr
                    .take()
                    .map(|handle| handle.join().unwrap_or_default())
                    .unwrap_or_default();
                let status = self.child.try_wait().ok().flatten();
                panic!(
                    "no frame arrived within {CHILD_WAIT:?}: {error}\nstatus: {status:?}\n\
                     stderr:\n{stderr}"
                )
            }
        }
    }

    /// The response to `id`, discarding the notifications the session
    /// interleaves with it.
    fn expect_response(&mut self, id: i32) -> serde_json::Value {
        loop {
            match self.next_frame() {
                Message::Response(response) if response.id == lsp_server::RequestId::from(id) => {
                    return response
                        .response_result
                        .unwrap_or_else(|error| panic!("request {id} failed: {error:?}"));
                }
                _ => continue,
            }
        }
    }

    /// Send `message` and time the round trip, in nanoseconds.
    fn request(&mut self, id: i32, message: Message) -> (u64, serde_json::Value) {
        let started = Instant::now();
        self.send(&message);
        let value = self.expect_response(id);
        (nanos(started.elapsed()), value)
    }

    /// One explicit `arkts/runtimeStats` read at `level`.
    fn stats(&mut self, id: i32, level: &str) -> (RuntimeStats, serde_json::Value) {
        let (_, value) = self.request(
            id,
            request(
                id,
                "arkts/runtimeStats",
                serde_json::json!({ "level": level }),
            ),
        );
        let stats = RuntimeStats::from_json(&value.to_string())
            .unwrap_or_else(|error| panic!("the document does not parse: {error}\n{value}"));
        (stats, value)
    }

    /// The notifications that arrive within `window`.
    ///
    /// Only safe once every outstanding request has been answered: a frame it
    /// does not collect would be lost, and this helper collects notifications
    /// only.
    fn notifications_for(&mut self, window: Duration) -> Vec<Message> {
        let deadline = Instant::now() + window;
        let mut collected = Vec::new();
        loop {
            let now = Instant::now();
            if now >= deadline {
                return collected;
            }
            match self.frames.recv_timeout(deadline - now) {
                Ok(message) => {
                    if matches!(message, Message::Notification(_)) {
                        collected.push(message);
                    }
                }
                Err(_) => return collected,
            }
        }
    }

    /// `shutdown` + `exit`, then the status and everything on stderr.
    fn finish(mut self) -> (ExitStatus, String) {
        self.send(&shutdown_request());
        let _ = self.expect_response(SHUTDOWN_ID);
        self.send(&exit_notification());
        self.stdin = None;
        let status = self.child.wait().expect("the child is waited for");
        let stderr = self
            .stderr
            .take()
            .map(|handle| handle.join().unwrap_or_default())
            .unwrap_or_default();
        (status, stderr)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // The happy path consumed `stdin`; a panicking script did not.
        self.stdin = None;
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

/// A duration in nanoseconds, saturating rather than wrapping.
fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

// ------------------------------------------------------------------ fixtures

/// A temporary synthetic project and the corpus that describes it.
fn corpus_fixture(spec: CorpusSpec) -> (tempfile::TempDir, Corpus, PathBuf) {
    let corpus = Corpus::generate(spec);
    let temp = tempfile::TempDir::new().expect("a temporary project directory");
    let root = temp.path().to_path_buf();
    corpus
        .write(&root)
        .expect("the synthetic project is written");
    (temp, corpus, root)
}

/// A preloaded host over `root`, optionally with a tiny parse-cache budget.
fn host_over(root: &Path, cache_budget: Option<usize>) -> AnalysisHost {
    let project = Arc::new(ProjectModel::discover(root).expect("discover the project"));
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    if let Some(bytes) = cache_budget {
        host = host.with_parse_cache_budget(bytes);
    }
    let _ = host.preload_project();
    host
}

/// The files the measured script opens: the corpus' first undamaged sources.
fn workload_files(corpus: &Corpus, root: &Path) -> Vec<PathBuf> {
    let spec = corpus.spec();
    let mut files = Vec::new();
    for module in 0..spec.modules {
        for index in 0..spec.files_per_module {
            if corpus.is_damaged(module, index) {
                continue;
            }
            files.push(corpus.source_path(root, module, index));
            if files.len() == WORKLOAD_FILES {
                return files;
            }
        }
    }
    files
}

/// The reading's text, or a panic naming the file.
fn read_text(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Every census class's `instances_live`, summed; `None` when none was read.
fn live_total(stats: &RuntimeStats) -> Option<u64> {
    let mut total = None;
    for class in &stats.lifecycle.classes {
        if class.coverage != "per_instance_census" {
            continue;
        }
        if let Some(live) = class.instances_live.value() {
            total = Some(total.unwrap_or(0) + live);
        }
    }
    total
}

/// The `(entries, accounted_bytes)` a document read from the parse cache.
fn cache_reading(stats: &RuntimeStats) -> (Option<u64>, Option<u64>) {
    (
        stats.parse_cache.entries.value(),
        stats.parse_cache.accounted_bytes.value(),
    )
}

/// Whether `metric` is `unavailable` with a non-empty reason.
fn unavailable(metric: &Metric) -> bool {
    metric.value().is_none()
        && metric
            .reason
            .as_deref()
            .is_some_and(|reason| !reason.is_empty())
}

// ------------------------------------------------------- the default tests

#[test]
fn the_four_rows_are_the_documented_levels() {
    let modes: Vec<&str> = ROWS.iter().map(|row| row.mode).collect();
    assert_eq!(modes, ["off", "basic", "detailed", "deep"]);
    for row in ROWS {
        let session = Level::parse_session(row.session_level)
            .unwrap_or_else(|error| panic!("{}: {error}", row.session_level));
        assert_eq!(session.name(), row.session_level);
        let request = Level::parse_request(row.request_level)
            .unwrap_or_else(|error| panic!("{}: {error}", row.request_level));
        assert_eq!(request.name(), row.request_level);
    }
    // `deep` is a request level, never a session mode.
    assert!(Level::parse_session("deep").is_err());
    assert_eq!(REQUESTS_PER_ROUND, (WORKLOAD_FILES as u32) * 2);
}

#[test]
fn a_debug_build_is_refused_by_the_overhead_generator() {
    let error = require_optimised(true, "debug").expect_err("a debug build is refused");
    assert!(error.contains("release"), "{error}");
    assert!(error.contains("--ignored"), "{error}");
    assert_eq!(require_optimised(false, "release"), Ok(()));
}

#[test]
fn a_bad_parameter_is_refused_with_a_locating_message() {
    let mut values = BTreeMap::new();
    values.insert("CARGO_TARGET_DIR".to_owned(), "/tmp/target".to_owned());
    let dir = default_dir(&values, "run");
    let case = |key: &str, value: &str| {
        let mut values = values.clone();
        values.insert(key.to_owned(), value.to_owned());
        Config::parse(&values, dir.clone()).expect_err("the parameter is refused")
    };
    for (key, value) in [
        ("HAPX_OVERHEAD_ROUNDS", "0"),
        ("HAPX_OVERHEAD_ROUNDS", "many"),
        ("HAPX_OVERHEAD_SAMPLES", "0"),
        ("HAPX_OVERHEAD_INTERVAL_MS", "0"),
        ("HAPX_OVERHEAD_MODULES", "0"),
        ("HAPX_OVERHEAD_FILES_PER_MODULE", "0"),
    ] {
        let error = case(key, value);
        assert!(error.contains(key), "{key}={value}: {error}");
    }
}

#[test]
fn the_default_output_directory_is_below_target_performance() {
    let mut values = BTreeMap::new();
    values.insert("CARGO_TARGET_DIR".to_owned(), "/tmp/hapx-target".to_owned());
    assert_eq!(
        default_dir(&values, "42"),
        PathBuf::from("/tmp/hapx-target/performance/42")
    );
    values.insert("HAPX_OVERHEAD_RUN".to_owned(), "named-run".to_owned());
    assert_eq!(
        default_dir(&values, "42"),
        PathBuf::from("/tmp/hapx-target/performance/named-run")
    );
    values.remove("CARGO_TARGET_DIR");
    values.remove("HAPX_OVERHEAD_RUN");
    let fallback = default_dir(&values, "42");
    assert!(
        fallback.ends_with("performance/42"),
        "{}",
        fallback.display()
    );
    assert!(fallback.is_absolute(), "{}", fallback.display());
    assert_eq!(run_name(&values, "42"), "42");
}

#[test]
fn repeated_snapshot_cycles_leave_no_residue() {
    let spec = CorpusSpec {
        modules: 1,
        files_per_module: 3,
        damaged: 0,
    };
    let (_temp, _corpus, root) = corpus_fixture(spec);
    let host = host_over(&root, None);
    // One warm-up cycle: the first full check admits the corpus into both
    // caches, so the baseline is the steady state, not the cold start.
    drop_and_query(&host);
    let baseline_cache = host.parse_cache().stats();
    let baseline_semantic = host.semantic_cache().stats();

    let mut readings = Vec::new();
    for _ in 0..3 {
        drop_and_query(&host);
        let cache = host.parse_cache().stats();
        let semantic = host.semantic_cache().stats();
        readings.push((
            cache.entries,
            cache.accounted_bytes,
            semantic.entries,
            semantic.resident_bytes,
        ));
    }
    assert_eq!(
        (baseline_cache.entries, baseline_cache.accounted_bytes),
        (readings[0].0, readings[0].1),
        "a taken-and-dropped snapshot leaves the parse cache unchanged: {readings:?}"
    );
    assert_eq!(
        (baseline_semantic.entries, baseline_semantic.resident_bytes),
        (readings[0].2, readings[0].3),
        "a taken-and-dropped snapshot leaves the semantic cache unchanged: {readings:?}"
    );
    assert!(
        readings.windows(2).all(|pair| pair[0] == pair[1]),
        "repeating the cycle reaches a steady state instead of growing: {readings:?}"
    );
}

/// Take one snapshot, run the full check through it, and drop it.
fn drop_and_query(host: &AnalysisHost) {
    let held = host.snapshot();
    let _ = diagnose_all(&held, CheckProfile::Full);
    drop(held);
}

#[test]
fn a_bounded_cache_evicts_instead_of_growing() {
    let spec = CorpusSpec {
        modules: 1,
        files_per_module: 5,
        damaged: 0,
    };
    let (_temp, _corpus, root) = corpus_fixture(spec);
    // A budget far below the corpus, so admitting it evicts rather than grows.
    let host = host_over(&root, Some(256 * 1024));
    let mut rounds = Vec::new();
    for _ in 0..3 {
        // A fresh generation and a full diagnostic pass: the loading path the
        // server takes, over more files than the budget holds.
        let snapshot = host.snapshot();
        let _ = diagnose_all(&snapshot, CheckProfile::Full);
        drop(snapshot);
        let stats = host.parse_cache().stats();
        assert!(
            stats.evictions > 0,
            "the budget is smaller than the admission, so it evicts: {stats:?}"
        );
        rounds.push((stats.entries, stats.accounted_bytes, stats.evictions));
    }
    assert!(
        rounds
            .windows(2)
            .all(|pair| pair[0].0 == pair[1].0 && pair[0].1 == pair[1].1),
        "repeated admissions reach a steady state instead of growing: {rounds:?}"
    );
    let last = host.parse_cache().stats();
    assert!(
        last.entries > 0,
        "the cache holds what fits rather than nothing: {last:?}"
    );
}

#[test]
fn a_failing_process_reader_is_unavailable_and_changes_no_answer() {
    let spec = CorpusSpec {
        modules: 1,
        files_per_module: 3,
        damaged: 0,
    };
    let (_temp, _corpus, root) = corpus_fixture(spec);
    let host = host_over(&root, None);
    let revision = host.revision();
    let before = diagnose_all(&host.snapshot(), CheckProfile::Full);

    let stats = collect::read(
        Level::Detailed,
        &host,
        RequestGauges::new(1, 0, 0),
        &FailingReader,
        1_700_000_000_000,
    );
    assert_eq!(stats.level, Level::Detailed);
    assert!(
        unavailable(&stats.process.rss_bytes),
        "a refused RSS reading is unavailable: {:?}",
        stats.process.rss_bytes
    );
    assert_eq!(
        stats.process.rss_bytes.reason.as_deref(),
        Some(FailingReader::RSS_REASON),
        "the reason names the failure"
    );
    assert!(unavailable(&stats.process.heap_in_use_bytes));
    assert!(
        stats.parse_cache.entries.value().is_some(),
        "the analysis readings are still taken: {:?}",
        stats.parse_cache
    );
    assert!(stats.requests.workers.value().is_some());

    let after = diagnose_all(&host.snapshot(), CheckProfile::Full);
    assert!(
        same_results(&before, &after),
        "a failed process reading changed no answer"
    );
    assert_eq!(host.revision(), revision, "collection commits nothing");
}

#[test]
fn off_reads_nothing_not_even_the_process_reader() {
    let spec = CorpusSpec {
        modules: 1,
        files_per_module: 3,
        damaged: 0,
    };
    let (_temp, _corpus, root) = corpus_fixture(spec);
    let host = host_over(&root, None);
    // `PanicReader` panics on every method: surviving the snapshot is the proof
    // that the `off` path never asks the OS anything.
    let stats = collect::read(
        Level::Off,
        &host,
        RequestGauges::new(1, 0, 0),
        &PanicReader,
        1_700_000_000_000,
    );
    assert_eq!(stats.level, Level::Off);
    for (name, metric) in [
        ("process.pid", &stats.process.pid),
        ("process.rss_bytes", &stats.process.rss_bytes),
        ("parse_cache.entries", &stats.parse_cache.entries),
        ("requests.pending", &stats.requests.pending),
    ] {
        assert!(
            unavailable(metric),
            "{name} is unavailable with a reason at `off`"
        );
    }
    assert!(
        stats
            .lifecycle
            .classes
            .iter()
            .all(|class| unavailable(&class.instances_live)),
        "every lifecycle reading is unavailable at `off`"
    );
}

#[test]
fn statistics_never_change_the_answers() {
    let spec = CorpusSpec {
        modules: 1,
        files_per_module: 3,
        damaged: 0,
    };
    let (_temp, corpus, root) = corpus_fixture(spec);
    let harness = HapxSession::new();
    let files = workload_files(&corpus, &root);
    assert!(files.len() >= 2, "the workload needs two documents");
    let off = answer_script(&harness, &root, &files, ROWS[0]);
    let detailed = answer_script(&harness, &root, &files, ROWS[2]);
    assert_eq!(off.len(), detailed.len());
    for ((method, off_answer), (_, detailed_answer)) in off.iter().zip(detailed.iter()) {
        assert_eq!(
            off_answer, detailed_answer,
            "`{method}` differs between `off` and `detailed`"
        );
    }
    assert!(
        off.iter().any(|(_, answer)| !answer.is_null()),
        "the script produced at least one real answer"
    );
}

/// `off` starts no sampler and still answers: an explicit read is
/// all-`unavailable`, nothing is delivered on the client log channel, and no
/// summary line reaches stderr.
///
/// The session deliberately runs **without** `--verbose`: `--verbose` is what
/// selects the stderr sink (`crates/hapx/src/lsp/native.rs` chooses it for that
/// flag alone), so the stderr assertion below is made on the default profile.
/// The `--verbose` case is a different session and is pinned where it belongs,
/// by `lsp_native_process::verbose_does_not_start_the_sampler`; asserting it
/// again here would be a second, drifting piece of evidence for one
/// requirement.
#[test]
fn off_starts_no_sampler_and_still_answers() {
    let spec = CorpusSpec {
        modules: 1,
        files_per_module: 3,
        damaged: 0,
    };
    let (_temp, corpus, root) = corpus_fixture(spec);
    let harness = HapxSession::new();
    let files = workload_files(&corpus, &root);
    let mut session = Session::start(&harness, &root, ROWS[0], 0);
    session.send(&initialize_request(&root));
    let _ = session.expect_response(1);
    session.send(&initialized());
    let uri = path_to_uri(&files[0]);
    session.send(&did_open(&uri, 1, &read_text(&files[0])));
    let (_, answer) = session.request(2, document_diagnostic_request(2, &uri, None));
    assert!(answer.is_object(), "the session answers: {answer}");

    let (stats, value) = session.stats(3, "off");
    assert_eq!(stats.level, Level::Off);
    assert!(
        unavailable(&stats.process.rss_bytes) && unavailable(&stats.parse_cache.entries),
        "an explicit `off` read is all-unavailable: {value}"
    );

    // The window is *not* a positive observation of absence. `off` constructs
    // no sampler at all (`server/dispatch.rs` builds one only when the level is
    // not `off`), and even a sampling session's first tick is
    // `DEFAULT_MEMORY_STATS_INTERVAL` (5 s) after it starts, so 500 ms could not
    // have observed a tick either way. What this checks is only that nothing was
    // delivered on the channel in that window; the sampler's absence is pinned
    // by that construction gate, by `collect::read(Level::Off)` in
    // `off_reads_nothing_not_even_the_process_reader` above, and by
    // own tests.
    let notifications = session.notifications_for(Duration::from_millis(500));
    for message in &notifications {
        if let Message::Notification(notification) = message
            && notification.method == "window/logMessage"
        {
            let text = notification.params.to_string();
            assert!(
                !text.contains(SUMMARY_PREFIX),
                "`off` emitted a memory summary: {text}"
            );
        }
    }

    let (status, stderr) = session.finish();
    assert!(
        status.success(),
        "the session exits zero: {status:?}\n{stderr}"
    );
    assert!(
        !stderr.contains(SUMMARY_PREFIX),
        "`off` wrote no summary line:\n{stderr}"
    );
}

#[test]
fn repeated_queries_and_edits_keep_objects_bounded_and_release_them() {
    let spec = CorpusSpec {
        modules: 1,
        files_per_module: 3,
        damaged: 0,
    };
    let (_temp, corpus, root) = corpus_fixture(spec);
    let harness = HapxSession::new();
    let files = workload_files(&corpus, &root);
    let mut session = Session::start(&harness, &root, ROWS[2], 500);
    session.send(&initialize_request(&root));
    let _ = session.expect_response(1);
    session.send(&initialized());

    let path = &files[0];
    let uri = path_to_uri(path);
    let first = read_text(path);
    session.send(&did_open(&uri, 1, &first));
    let mut next_id = 10;
    next_id += 1;
    let (_, answer) = session.request(next_id, document_diagnostic_request(next_id, &uri, None));
    assert!(answer.is_object(), "the document is answered: {answer}");

    // Warm up the caches: the first query over each file is the cold one.
    for _ in 0..2 {
        next_id += 1;
        let (_, answer) =
            session.request(next_id, document_diagnostic_request(next_id, &uri, None));
        assert!(answer.is_object(), "the document is answered: {answer}");
    }
    next_id += 1;
    let (before, _) = session.stats(next_id, "detailed");
    for _ in 0..6 {
        next_id += 1;
        let (_, answer) =
            session.request(next_id, document_diagnostic_request(next_id, &uri, None));
        assert!(answer.is_object(), "the document is answered: {answer}");
        next_id += 1;
        let (_, hover) =
            session.request(next_id, hover_request(next_id, &uri, Position::new(0, 0)));
        assert!(
            hover.is_null() || hover.is_object(),
            "hover answers: {hover}"
        );
    }
    next_id += 1;
    let (after, _) = session.stats(next_id, "detailed");
    assert_eq!(
        cache_reading(&before),
        cache_reading(&after),
        "repeated identical queries leave the cache untouched"
    );
    assert_eq!(
        live_total(&before),
        live_total(&after),
        "repeated identical queries leave the live object count untouched: {:?} vs {:?}",
        live_total(&before),
        live_total(&after)
    );

    // Edits: every edit is a new generation, so the cache may admit one parse
    // per edit — never more, and never beyond its own budget.
    let second = format!("{first}\nconst toggled: number = 1;\n");
    let mut version = 1;
    let mut live_census = Vec::new();
    for text in [&second, &first, &second] {
        version += 1;
        session.send(&did_change(
            &uri,
            version,
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.clone(),
            }],
        ));
        next_id += 1;
        let (_, answer) =
            session.request(next_id, document_diagnostic_request(next_id, &uri, None));
        assert!(answer.is_object(), "the edit is answered: {answer}");
        next_id += 1;
        let (stats, _) = session.stats(next_id, "detailed");
        let budget = stats
            .parse_cache
            .budget_bytes
            .value()
            .expect("the cache reports its budget");
        let accounted = stats
            .parse_cache
            .accounted_bytes
            .value()
            .expect("the cache reports its bytes");
        assert!(
            accounted <= budget,
            "the cache stays inside its budget: {accounted} <= {budget}"
        );
        live_census.push(stats);
    }

    // The accounting invariant, per census class, in every reading: a live
    // count is what was created minus what was released, never a residue.
    for stats in &live_census {
        for class in &stats.lifecycle.classes {
            if class.coverage != "per_instance_census" {
                continue;
            }
            let (Some(created), Some(dropped), Some(live)) = (
                class.instances_created.value(),
                class.instances_dropped.value(),
                class.instances_live.value(),
            ) else {
                continue;
            };
            // Both assertions matter: `saturating_sub` alone would answer
            // `0 == 0` and silently accept a census whose releases outran its
            // creations, which is exactly the "no underflow" requirement of
            assert!(
                created >= dropped,
                "{}: created >= dropped ({created} < {dropped})",
                class.class
            );
            assert_eq!(
                created - dropped,
                live,
                "{}: created - dropped == live ({created} - {dropped} != {live})",
                class.class
            );
        }
    }

    // Release: the client's snapshot handles are per request, so the class the
    // server creates one of per snapshot holds a handful, not one per request.
    let last = live_census.last().expect("a measured edit");
    let snapshots = last
        .lifecycle
        .classes
        .iter()
        .find(|class| class.class.ends_with("AnalysisSnapshot"))
        .and_then(|class| class.instances_live.value());
    assert!(
        snapshots.is_some_and(|live| live <= 4),
        "per-request snapshots are released, not accumulated: {snapshots:?} live after {} requests",
        next_id
    );

    let (status, stderr) = session.finish();
    assert!(
        status.success(),
        "the session exits zero: {status:?}\n{stderr}"
    );
}

#[test]
fn the_metrics_modules_never_spawn_a_process() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../arkts/lsp/src/metrics");
    let mut files = 0;
    let mut violations = Vec::new();
    for entry in fs::read_dir(&dir).unwrap_or_else(|error| panic!("{}: {error}", dir.display())) {
        let path = entry.expect("a metrics entry").path();
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        files += 1;
        let text = fs::read_to_string(&path).expect("a metrics source");
        for (index, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            for forbidden in [
                "Command::new",
                "process::Command",
                "vm_stat",
                "tasklist",
                "ps -o",
                "top -l",
            ] {
                if code.contains(forbidden) {
                    violations.push(format!("{}:{}: {code}", path.display(), index + 1));
                }
            }
            // `std::process::id()` is the process's own id, not a subprocess.
            if code.contains("std::process") && !code.contains("std::process::id") {
                violations.push(format!("{}:{}: {code}", path.display(), index + 1));
            }
        }
    }
    assert!(
        files >= 9,
        "the scan found {files} metrics sources; it must cover the whole module"
    );
    assert!(
        violations.is_empty(),
        "the metrics modules must use OS APIs, not subprocesses: {violations:?}"
    );
}

// ------------------------------------------------------ the answer-free tests

/// The answers `script` produces: a warm-up round, then one measured round.
fn answer_script(
    harness: &HapxSession,
    root: &Path,
    files: &[PathBuf],
    row: Row,
) -> Vec<(String, serde_json::Value)> {
    let mut session = Session::start(harness, root, row, 0);
    session.send(&initialize_request(root));
    let _ = session.expect_response(1);
    session.send(&initialized());
    let mut opened = Vec::new();
    for path in files {
        let uri = path_to_uri(path);
        session.send(&did_open(&uri, 1, &read_text(path)));
        opened.push(uri);
    }
    let mut next_id = 10;
    // Two identical rounds: the first absorbs the load, the second is compared.
    let mut answers = Vec::new();
    for round in 0..2 {
        let mut round_answers = Vec::new();
        for (index, uri) in opened.iter().enumerate() {
            next_id += 1;
            let id = next_id;
            let (_, answer) = session.request(id, document_diagnostic_request(id, uri, None));
            round_answers.push((format!("round{round}/diagnostics:{index}"), answer));
            next_id += 1;
            let id = next_id;
            let (_, answer) = session.request(id, hover_request(id, uri, Position::new(0, 0)));
            round_answers.push((format!("round{round}/hover:{index}"), answer));
        }
        if round == 1 {
            answers = round_answers;
        }
    }
    let (status, stderr) = session.finish();
    assert!(
        status.success(),
        "the {row:?} session exits zero: {status:?}\n{stderr}"
    );
    for (method, _) in &answers {
        assert!(!method.is_empty());
    }
    answers
}

/// A reader that refuses both readings, for the failure path.
#[derive(Debug)]
struct FailingReader;

impl FailingReader {
    /// The reason every reading returns.
    const RSS_REASON: &'static str = "the process reader refused this run";
}

impl ProcessReader for FailingReader {
    fn pid(&self) -> u32 {
        4242
    }

    fn rss_bytes(&self) -> Result<u64, String> {
        Err(Self::RSS_REASON.to_owned())
    }

    fn heap_in_use_bytes(&self) -> Result<u64, String> {
        Err("the allocator refused this run".to_owned())
    }
}

/// A reader that panics on any call: the `off` path must never touch it.
#[derive(Debug)]
struct PanicReader;

impl ProcessReader for PanicReader {
    fn pid(&self) -> u32 {
        panic!("`off` read the process id")
    }

    fn rss_bytes(&self) -> Result<u64, String> {
        panic!("`off` read the process RSS")
    }

    fn heap_in_use_bytes(&self) -> Result<u64, String> {
        panic!("`off` read the allocator's statistics")
    }
}

// ------------------------------------------------------------- the generator

/// Generate the four-mode overhead record.
#[test]
#[ignore = "non-CI measurement harness: run explicitly with --release --ignored to generate the record"]
fn generate_overhead_report() {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    require_optimised(cfg!(debug_assertions), profile)
        .unwrap_or_else(|error| panic!("the overhead comparison is refused: {error}"));
    let config = Config::from_env()
        .unwrap_or_else(|error| panic!("the overhead parameters are invalid: {error}"));
    let (temp, corpus, root) = corpus_fixture(config.spec);
    let summary = corpus.summary();
    let descriptor = config.descriptor(&summary);
    let files = workload_files(&corpus, &root);
    assert_eq!(
        files.len(),
        WORKLOAD_FILES,
        "the corpus must supply every measured document"
    );
    let harness = HapxSession::new();
    let probe = host_over(&root, None);

    let mut modes = Vec::new();
    let mut document = None;
    for row in ROWS {
        let (mode, stats) = measure_row(&harness, &root, &files, *row, &config);
        if document.is_none() {
            document = Some(stats);
        }
        modes.push(mode);
    }
    let document = document.expect("at least one measured row");

    let cpus = std::thread::available_parallelism()
        .map(|count| u64::try_from(count.get()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    let record = OverheadRecord {
        schema_version: OVERHEAD_SCHEMA_VERSION,
        report: OVERHEAD_REPORT.to_owned(),
        environment: Environment {
            commit: config.commit.clone(),
            build_profile: profile.to_owned(),
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            cpus,
            memory_bytes: arkts_lsp_test_support::performance::physical_memory_bytes(),
        },
        workload: Workload::new(
            &descriptor,
            u64::try_from(summary.files).unwrap_or(u64::MAX),
            u64::try_from(summary.damaged).unwrap_or(u64::MAX),
            u64::try_from(summary.source_bytes).unwrap_or(u64::MAX),
        ),
        repetitions: config.rounds,
        requests_per_round: REQUESTS_PER_ROUND,
        interval_ms: config.interval_ms,
        modes,
        components: component_costs(&document, &probe),
        unavailable: BTreeMap::new(),
        notes: vec![
            "one real hapx serve lsp --experimental session per row over one shared corpus; the \
             workload, the script and the repetitions are identical across rows"
                .to_owned(),
            "latency is per-request completion time while the round's requests were in flight \
             together, so it includes queueing behind the rest of the round — that is the \
             concurrency the comparison is about"
                .to_owned(),
            "`deep` is a request level, not a session mode: its row runs a detailed session and \
             measures one-shot deep snapshots; the contract does not put a deep read on a \
             request path"
                .to_owned(),
            "the process readings are the hapx process (all subsystems), not the language \
             server's own objects"
                .to_owned(),
            "row `off` reads no memory statistics; its memory column is an explicit detailed \
             request taken at the end of the session, which the contract always allows"
                .to_owned(),
            "component costs are measured in this harness process, which links the same \
             optimised library: they price the accounting path, not a session's throughput"
                .to_owned(),
            "`collect.off` is the cost of assembling the all-unavailable document an explicit \
             `off` request returns; no sampler exists at `off`, so nothing pays it periodically"
                .to_owned(),
            "wall time, RSS and heap move with the machine and its load: this is one machine, \
             one run, and no number here is a pass/fail threshold"
                .to_owned(),
        ],
    };
    for mode in &record.modes {
        assert!(
            mode.latency
                .is_some_and(|latency| latency.count == mode.requests),
            "every row measured its requests: {mode:?}"
        );
        assert!(
            mode.sampling.is_some(),
            "every row measured its snapshot read: {mode:?}"
        );
        assert_eq!(mode.rounds_ns.len(), config.rounds as usize);
    }
    let path = write_record(&record, &config.dir)
        .unwrap_or_else(|error| panic!("the record is written: {error}"));
    println!("record: {}", path.display());
    println!("{}", record.table());
    if config.keep_temp {
        let kept = temp.keep();
        println!("corpus kept: {}", kept.display());
    }
}

/// Measure one row: its rounds, its snapshot reads and its memory.
fn measure_row(
    harness: &HapxSession,
    root: &Path,
    files: &[PathBuf],
    row: Row,
    config: &Config,
) -> (ModeCost, RuntimeStats) {
    let mut session = Session::start(harness, root, row, config.interval_for(row));
    session.send(&initialize_request(root));
    let _ = session.expect_response(1);
    session.send(&initialized());
    let mut opened = Vec::new();
    for path in files {
        let uri = path_to_uri(path);
        session.send(&did_open(&uri, 1, &read_text(path)));
        opened.push(uri);
    }
    let mut next_id = 100;
    // Warm-up: the load, and the first parse, are not part of the measurement.
    for _ in 0..2 {
        for uri in &opened {
            next_id += 1;
            let (_, answer) =
                session.request(next_id, document_diagnostic_request(next_id, uri, None));
            assert!(answer.is_object(), "the load is answered: {answer}");
        }
    }

    let mut latencies = Vec::new();
    let mut rounds_ns = Vec::new();
    for _ in 0..config.rounds {
        let started = Instant::now();
        let mut sends = BTreeMap::new();
        for uri in &opened {
            next_id += 1;
            let id = next_id;
            session.send(&document_diagnostic_request(id, uri, None));
            sends.insert(id, Instant::now());
            next_id += 1;
            let id = next_id;
            session.send(&hover_request(id, uri, Position::new(0, 0)));
            sends.insert(id, Instant::now());
        }
        while !sends.is_empty() {
            match session.next_frame() {
                Message::Response(response) => {
                    let Some(id) = sends
                        .keys()
                        .copied()
                        .find(|&id| response.id == lsp_server::RequestId::from(id))
                    else {
                        panic!("a response for an id this round did not send: {response:?}");
                    };
                    let Some(sent_at) = sends.remove(&id) else {
                        continue;
                    };
                    let _ = response
                        .response_result
                        .unwrap_or_else(|error| panic!("request {id} failed: {error:?}"));
                    latencies.push(nanos(sent_at.elapsed()));
                }
                Message::Notification(_) => continue,
                other => panic!("unexpected frame while measuring: {other:?}"),
            }
        }
        rounds_ns.push(nanos(started.elapsed()));
    }

    let mut sampling_ns = Vec::new();
    for _ in 0..config.samples {
        next_id += 1;
        let (elapsed, _) = session.request(next_id, row.stats_request(next_id));
        sampling_ns.push(elapsed);
    }

    // One explicit `detailed` read, whatever the row: an explicit request is
    // always allowed, and it is the only way an `off` session has memory to
    // report at all.
    next_id += 1;
    let (document, _) = session.stats(next_id, "detailed");
    let (status, stderr) = session.finish();
    assert!(
        status.success(),
        "the {} session exits zero: {status:?}\n{stderr}",
        row.mode
    );

    let mut unavailable = BTreeMap::new();
    for (field, metric) in [
        ("process.rss_bytes", &document.process.rss_bytes),
        (
            "process.heap_in_use_bytes",
            &document.process.heap_in_use_bytes,
        ),
        (
            "process.heap_tracked_live_bytes",
            &document.process.heap_tracked_live_bytes,
        ),
    ] {
        if let Some(reason) = metric.reason.as_deref()
            && metric.value().is_none()
        {
            unavailable.insert(field.to_owned(), reason.to_owned());
        }
    }
    if Latency::from_samples(&sampling_ns).is_none() {
        unavailable.insert(
            "sampling".to_owned(),
            "the row measured no snapshot read".to_owned(),
        );
    }
    let mode = ModeCost {
        mode: row.mode.to_owned(),
        session_level: row.session_level.to_owned(),
        request_level: row.request_level.to_owned(),
        requests: u64::from(REQUESTS_PER_ROUND) * u64::from(config.rounds),
        rounds_ns,
        latency: Latency::from_samples(&latencies),
        sampling: Latency::from_samples(&sampling_ns),
        rss_bytes: document.process.rss_bytes.value(),
        heap_in_use_bytes: document.process.heap_in_use_bytes.value(),
        heap_tracked_live_bytes: document.process.heap_tracked_live_bytes.value(),
        unavailable,
    };
    (mode, document)
}

/// The accounting path's component costs, measured in this process.
///
/// Each cost is the fastest of [`BATCHES`] batches of [`ITERATIONS`]
/// operations: a minimum is the least noise-sensitive estimator of a pure
/// operation's CPU cost, and a batch is timed as a whole so the timer's
/// resolution never dominates.
fn component_costs(document: &RuntimeStats, host: &AnalysisHost) -> Vec<ComponentCost> {
    const BATCHES: usize = 10;
    const ITERATIONS: u64 = 5_000;
    let mut costs = Vec::new();
    let mut record = |name: &str, unit: &str, mut operation: Box<dyn FnMut()>| {
        let mut best = u64::MAX;
        for _ in 0..BATCHES {
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                operation();
            }
            best = best.min(nanos(started.elapsed()));
        }
        costs.push(ComponentCost {
            name: name.to_owned(),
            unit: format!("{unit} (fastest of {BATCHES} batches of {ITERATIONS})"),
            iterations: ITERATIONS,
            total_ns: best,
        });
    };

    record(
        "summary",
        "one summarised document",
        Box::new(move || {
            std::hint::black_box(summary(
                document,
                SamplerGauges {
                    written: 0,
                    dropped: 0,
                },
            ));
        }),
    );

    let account = Accounting::new();
    record(
        "counted allocator",
        "one grow+shrink pair",
        Box::new(move || {
            // Without `black_box` the optimiser removes a local atomic whose
            // value nothing reads, and the "measurement" becomes zero.
            std::hint::black_box(&account).grow(64);
            std::hint::black_box(&account).shrink(64);
        }),
    );

    record(
        "lifecycle guard",
        "one guard create+drop",
        Box::new(|| {
            drop(LifecycleClass::AnalysisSnapshot.account().track());
        }),
    );

    // The sampler's own per-tick cost, without the protocol round trip: the
    // production `collect::read` against a real host, once per level.
    let reader = StdProcessReader;
    let pool = RequestGauges::new(1, 0, 0);
    for level in [Level::Off, Level::Basic, Level::Detailed, Level::Deep] {
        record(
            &format!("collect.{}", level.name()),
            "one snapshot read",
            Box::new(move || {
                std::hint::black_box(collect::read(level, host, pool, &reader, 1));
            }),
        );
    }
    costs
}

/// Write the record below `dir`; the IO boundary of this target.
fn write_record(record: &OverheadRecord, dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let path = dir.join(OVERHEAD_FILE);
    let text = record
        .json()
        .map_err(|error| format!("{OVERHEAD_FILE}: {error}"))?;
    fs::write(&path, text).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(path)
}
