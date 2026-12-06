//! The shared real-session performance driver.
//!
//! The shared machinery for a real `hapx serve lsp --experimental` child: a
//! [`Session`] that owns the process, its frames and its stderr; [`CellSpec`]
//! and [`run_cell`], which time **each request** rather than a round total; and
//! [`environment`], the machine/build facts a report must carry. The memory
//! time series, the observation-overhead modes and the acceptance cells all use
//! it, so they measure the same thing.
//!
//! # What is timed
//!
//! [`Session::request_timed`] brackets one request: the instant before its frame
//! is written to the instant its response frame is read. That is the client-side
//! end-to-end latency an editor feels — transport, queue wait, prepare, compute
//! and write, with no stage instrumented away — and it is what the issue's
//! P95/P99 envelope judges.
//!
//! [`Session::request_batch_timed`] fires a batch before reading any answer, so
//! several requests are in flight at once (what an editor does, and what a
//! saturation scenario needs). Each request's latency is still measured from its
//! own send to its own response.
//!
//! # Per-stage decomposition is a debug-build reading
//!
//! The `receive → prepare → enqueue → start → compute → write` breakdown comes
//! from the protocol trace, and the trace recorder is compiled out of a release
//! build. A release cell therefore reports `stages` as empty and names the
//! reason in `unavailable`: it never reports six zero-millisecond stages.
//!
//! # Failure is a reading, not a panic
//!
//! A session that will not start, an `initialize` that fails and a request that
//! never answers all return `Err(reason)`, and [`run_cell`] turns that reason
//! into an all-`unavailable` [`Measurement`]. The acceptance report must be able
//! to say "this cell did not run", which a panic cannot.
//!
//! # The record names the code that produced it
//!
//! [`harness_commit`] reads the checkout's own HEAD and [`bind_commit`] refuses
//! a caller-supplied `HAPX_ACCEPTANCE_COMMIT` that disagrees with it, so an
//! artifact can never claim a commit the harness does not exist at.

use std::collections::BTreeMap;
use std::io::{BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use lsp_server::{Message, RequestId};

use arkts_lsp::Level;
use arkts_lsp::metrics::RuntimeStats;
use arkts_lsp::metrics::acceptance::{CellDimensions, Measurement, Scenario};
use arkts_lsp::metrics::overhead::{Environment, Latency};

use crate::hapx_session::HapxSession;
use crate::protocol::{
    SHUTDOWN_ID, exit_notification, initialize_request, initialized, request, shutdown_request,
};

/// How long one expected frame — or the child's exit — is waited for.
pub const CHILD_WAIT: Duration = Duration::from_secs(180);

/// The request id the driver's own probes use.
///
/// A scenario's own ids are assigned from [`PROBE_ID_BASE`] upward, so the
/// driver's `arkts/runtimeStats` read can never collide with a request under
/// test.
pub const RUNTIME_STATS_ID: i32 = 1_000_000;
/// The first id a scenario's build closure may use.
pub const PROBE_ID_BASE: i32 = 10;

/// One live `hapx serve lsp --experimental` child.
pub struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    frames: Receiver<Message>,
    stderr: Option<std::thread::JoinHandle<String>>,
}

impl Session {
    /// Start a session over `project`, with `extra_args` after the fixed ones.
    pub fn start(
        binary: &Path,
        environment: &HapxSession,
        project: &Path,
        extra_args: &[&str],
    ) -> Result<Session, String> {
        let mut child = environment
            .command_for_project(binary, project, extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("the hapx binary did not start: {error}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "the child's stdin pipe is missing".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "the child's stdout pipe is missing".to_owned())?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| "the child's stderr pipe is missing".to_owned())?;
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
        Ok(Session {
            child,
            stdin: Some(stdin),
            frames,
            stderr: Some(stderr),
        })
    }

    /// The child's process id, for an RSS reading.
    ///
    /// The reading itself is [`rss_kb`], the one `ps` projection the harness
    /// uses; nothing here samples memory, it only names the process.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The `initialize` handshake, and the `initialized` notification.
    ///
    /// The project is named as a workspace folder, so the server discovers it
    /// exactly as it does for an editor.
    pub fn initialize(&mut self, project: &Path) -> Result<(), String> {
        self.send(&initialize_request(project))?;
        let value = self.expect_response(super::protocol::INITIALIZE_ID, CHILD_WAIT)?;
        if value.get("capabilities").is_none() {
            return Err(format!("initialize answered without capabilities: {value}"));
        }
        self.send(&initialized())
    }

    /// Write one frame.
    pub fn send(&mut self, message: &Message) -> Result<(), String> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "the child's stdin is closed".to_owned())?;
        message
            .write(stdin)
            .map_err(|error| format!("writing to the child failed: {error}"))?;
        stdin
            .flush()
            .map_err(|error| format!("flushing the child's stdin failed: {error}"))
    }

    /// The next frame, whatever it is.
    pub fn next_frame(&mut self, timeout: Duration) -> Result<Message, String> {
        match self.frames.recv_timeout(timeout) {
            Ok(message) => Ok(message),
            Err(error) => {
                let status = self.child.try_wait().ok().flatten();
                let stderr = self.stderr_so_far();
                Err(format!(
                    "no frame arrived within {timeout:?}: {error}; child status {status:?}; \
                     stderr:\n{stderr}"
                ))
            }
        }
    }

    /// The response frame for `id`, preserving protocol error codes.
    pub fn expect_response_frame(
        &mut self,
        id: i32,
        timeout: Duration,
    ) -> Result<lsp_server::Response, String> {
        let expected = RequestId::from(id);
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err("response deadline elapsed".to_owned());
            }
            let message = self.next_frame(deadline.duration_since(now))?;
            if let Message::Response(response) = message
                && response.id == expected
            {
                return Ok(response);
            }
        }
    }

    /// The result for `id`, discarding interleaved notifications.
    pub fn expect_response(
        &mut self,
        id: i32,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        self.expect_response_frame(id, timeout)?
            .response_result
            .map_err(|error| format!("request {id} failed: {error:?}"))
    }

    /// Send `message` and read its response, timing the whole exchange.
    ///
    /// The latency is the client-visible end-to-end wall time: transport in,
    /// whatever the server did, transport out.
    pub fn request_timed(
        &mut self,
        id: i32,
        message: Message,
        timeout: Duration,
    ) -> Result<(u64, serde_json::Value), String> {
        let started = Instant::now();
        self.send(&message)?;
        let value = self.expect_response(id, timeout)?;
        Ok((nanos(started.elapsed()), value))
    }

    /// Fire `batch` before reading any answer, then time each response from its
    /// own send.
    ///
    /// The batch makes requests overlap, which is what an editor actually does
    /// and what a background-saturation scenario needs; each latency is still
    /// attributed to the request that paid it.
    pub fn request_batch_timed(
        &mut self,
        batch: &[(i32, Message)],
        timeout: Duration,
    ) -> Result<Vec<u64>, String> {
        let mut sent = Vec::with_capacity(batch.len());
        for (id, message) in batch {
            let started = Instant::now();
            self.send(message)?;
            sent.push((*id, started));
        }
        let mut pending: BTreeMap<i32, Instant> = sent.into_iter().collect();
        let mut latencies = vec![0; batch.len()];
        let order: Vec<i32> = batch.iter().map(|(id, _)| *id).collect();
        let deadline = Instant::now() + timeout;
        while !pending.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                return Err("response deadline elapsed".to_owned());
            }
            let message = self.next_frame(deadline.duration_since(now))?;
            let Message::Response(response) = message else {
                continue;
            };
            let Ok(id) = response.id.to_string().parse::<i32>() else {
                continue;
            };
            let Some(started) = pending.remove(&id) else {
                continue;
            };
            response
                .response_result
                .map_err(|error| format!("request {id} failed: {error:?}"))?;
            if let Some(slot) = order.iter().position(|candidate| *candidate == id) {
                latencies[slot] = nanos(started.elapsed());
            }
        }
        Ok(latencies)
    }

    /// One `arkts/runtimeStats` document at `level`.
    pub fn runtime_stats(
        &mut self,
        profile: &str,
        level: Level,
        timeout: Duration,
    ) -> Result<(RuntimeStats, serde_json::Value), String> {
        let (_, value) = self.request_timed(
            RUNTIME_STATS_ID,
            request(
                RUNTIME_STATS_ID,
                "arkts/runtimeStats",
                serde_json::json!({ "level": level.name() }),
            ),
            timeout,
        )?;
        let stats = RuntimeStats::from_json(&value.to_string())
            .map_err(|error| format!("the {profile} snapshot does not parse: {error}"))?;
        Ok((stats, value))
    }

    /// Everything the child has written to stderr so far, for a diagnosis.
    ///
    /// Only after the child is gone can this be complete; before that it returns
    /// the empty string, because the reader thread owns the pipe.
    pub fn stderr_so_far(&mut self) -> String {
        if self
            .stderr
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
        {
            return self
                .stderr
                .take()
                .expect("finished reader")
                .join()
                .unwrap_or_default();
        }
        String::new()
    }

    /// `shutdown` + `exit`, then the status and everything on stderr.
    pub fn finish(mut self) -> Result<(ExitStatus, String), String> {
        self.send(&shutdown_request())?;
        let _ = self.expect_response(SHUTDOWN_ID, CHILD_WAIT)?;
        self.send(&exit_notification())?;
        self.stdin = None;
        let deadline = Instant::now() + CHILD_WAIT;
        let status = loop {
            if let Some(status) = self
                .child
                .try_wait()
                .map_err(|error| format!("waiting for the child failed: {error}"))?
            {
                break status;
            }
            if Instant::now() >= deadline {
                return Err("child did not exit after shutdown".to_owned());
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        while self
            .stderr
            .as_ref()
            .is_some_and(|reader| !reader.is_finished())
        {
            if Instant::now() >= deadline {
                return Err("child exited but its stderr did not close".to_owned());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok((status, self.stderr_so_far()))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // The happy path consumed `stdin`; a failed cell did not.
        self.stdin = None;
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

/// The resident set size of one live process in bytes, or `None` when `ps`
/// reports nothing.
///
/// `ps -o rss=` is page-granular and includes mapped file pages and allocator
/// overhead the counting allocator cannot see; that is why a report keeps it
/// beside, never instead of, a live-heap reading.
pub fn rss_of_process(pid: u32) -> Option<u64> {
    let output = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let kilobytes = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(kilobytes.saturating_mul(1024))
}

/// Nanoseconds, saturating rather than wrapping.
pub fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// One cell's parameters: which scenario, which budget profile, which mode, and
/// how many requests to time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellSpec {
    /// The scenario the cell measures.
    pub scenario: Scenario,
    /// The cache/worker profile id it ran under.
    pub profile: String,
    /// The `--memory-stats` mode the session ran with.
    pub mode: String,
    /// The sampler interval, in milliseconds.
    pub interval_ms: u64,
    /// Measured rounds.
    pub rounds: u32,
    /// Requests per measured round.
    pub requests_per_round: u32,
    /// Requests run and discarded before the first measured round.
    pub warmup_requests: u32,
    /// The level the cell's one memory snapshot reads at.
    pub stats_level: Level,
    /// Whether each round fires its whole batch before reading answers.
    pub pipelined: bool,
    /// The worker count the cell pins, or `None` for the product default
    /// (`available_parallelism`).
    ///
    /// The product CLI exposes no worker-budget flag, so the acceptance
    /// harness cannot exercise the frozen 1/2/4/8 comparison; recording the
    /// dimension makes that visible in the artifact instead of implied.
    pub workers: Option<usize>,
    /// Extra native arguments.
    pub extra_args: Vec<String>,
}

impl CellSpec {
    /// A pipelined cell with the frozen repetition.
    pub fn new(scenario: Scenario, profile: &str, mode: &str) -> CellSpec {
        CellSpec {
            scenario,
            profile: profile.to_owned(),
            mode: mode.to_owned(),
            interval_ms: 100,
            rounds: 5,
            requests_per_round: 1_000,
            warmup_requests: 100,
            stats_level: Level::Detailed,
            pipelined: true,
            workers: None,
            extra_args: Vec::new(),
        }
    }

    /// Whether the session should also thread a sampler interval.
    ///
    /// `off` has no sampler, and the CLI refuses an interval without a level, so
    /// the interval is only passed for a mode that samples.
    fn sampler_args(&self, into: &mut Vec<String>) {
        into.push(format!("--memory-stats={}", self.mode));
        if self.mode != "off" {
            into.push(format!("--memory-stats-interval={}ms", self.interval_ms));
        }
        into.extend(self.extra_args.iter().cloned());
    }
}

/// Run one cell through a real session and return its measurement.
///
/// `build(round, index)` produces the request for one measured (or warm-up)
/// request; the caller owns the fixture, the positions and the request method.
///
/// Every failure — a session that will not start, a failed `initialize`, a
/// request that does not answer, a document that does not parse — comes back as
/// an all-`unavailable` [`Measurement`] whose reason names the failure. Nothing
/// panics: the report must be able to record "this cell did not run".
pub fn run_cell(
    binary: &Path,
    environment: &HapxSession,
    project: &Path,
    spec: &CellSpec,
    build: &mut dyn FnMut(u32, u32) -> Message,
) -> Measurement {
    let mut unavailable = BTreeMap::new();
    let mut session = match start(binary, environment, project, spec) {
        Ok(session) => session,
        Err(reason) => {
            unavailable.insert("session".to_owned(), reason);
            return empty_measurement(spec, unavailable);
        }
    };
    if let Err(reason) = session.initialize(project) {
        unavailable.insert("initialize".to_owned(), reason);
        let _ = session.finish();
        return empty_measurement(spec, unavailable);
    }

    let timeout = CHILD_WAIT;
    let mut warmup = 0u32;
    while warmup < spec.warmup_requests {
        let id = PROBE_ID_BASE + i32::try_from(warmup).unwrap_or(0);
        if let Err(reason) = session.request_timed(id, build(0, warmup), timeout) {
            unavailable.insert("warmup".to_owned(), reason);
            let _ = session.finish();
            return empty_measurement(spec, unavailable);
        }
        warmup += 1;
    }

    let mut samples = Vec::with_capacity(
        usize::try_from(spec.rounds.saturating_mul(spec.requests_per_round)).unwrap_or(0),
    );
    let mut rounds_ns = Vec::with_capacity(usize::try_from(spec.rounds).unwrap_or(0));
    for round in 0..spec.rounds {
        let started = Instant::now();
        let outcome = if spec.pipelined {
            let batch: Vec<(i32, Message)> = (0..spec.requests_per_round)
                .map(|index| {
                    let id = PROBE_ID_BASE + i32::try_from(index).unwrap_or(0);
                    (id, build(round, index))
                })
                .collect();
            session.request_batch_timed(&batch, timeout)
        } else {
            let mut latencies =
                Vec::with_capacity(usize::try_from(spec.requests_per_round).unwrap_or(0));
            let mut failure = None;
            for index in 0..spec.requests_per_round {
                let id = PROBE_ID_BASE + i32::try_from(index).unwrap_or(0);
                match session.request_timed(id, build(round, index), timeout) {
                    Ok((latency, _)) => latencies.push(latency),
                    Err(reason) => {
                        failure = Some(reason);
                        break;
                    }
                }
            }
            match failure {
                Some(reason) => Err(reason),
                None => Ok(latencies),
            }
        };
        match outcome {
            Ok(latencies) => {
                rounds_ns.push(nanos(started.elapsed()));
                samples.extend(latencies);
            }
            Err(reason) => {
                unavailable.insert(format!("round_{round}"), reason);
                break;
            }
        }
    }

    let mut memory = None;
    let mut catalog_builds = None;
    match session.runtime_stats(&spec.profile, spec.stats_level, timeout) {
        Ok((stats, _)) => {
            // The cell's own export-catalog count, straight from the session's
            // runtime document. `None` when the document did not
            // measure it, never a fabricated zero: the report must be able to
            // say "this cell did not count it".
            catalog_builds = catalog_builds_of(&stats);
            if catalog_builds.is_none() {
                unavailable.insert(
                    "catalog_builds".to_owned(),
                    "the session's runtime document did not measure \
                     `analysis.export_catalog_builds` (read it at a sampling level that does)"
                        .to_owned(),
                );
            }
            memory = Some(Box::new(stats));
        }
        Err(reason) => {
            unavailable.insert("memory".to_owned(), reason);
            unavailable.insert(
                "catalog_builds".to_owned(),
                "the cell's runtime document could not be read, so no export-catalog count exists"
                    .to_owned(),
            );
        }
    }
    if let Ok((status, stderr)) = session.finish()
        && !status.success()
    {
        unavailable.insert(
            "session_exit".to_owned(),
            format!("the session exited {status}: {stderr}"),
        );
    }

    let stages = if cfg!(debug_assertions) {
        // A debug session records the protocol trace, from which the per-stage
        // decomposition is read; reading it is the caller's business (the trace
        // is per-session JSONL keyed by request id), so the harness reports the
        // stages as present-but-unread rather than inventing six numbers.
        unavailable.insert(
            "stages".to_owned(),
            "the per-stage decomposition is read from the session's protocol trace by \
             `hapx tests/cross_slice_acceptance.rs`; this cell reports the end-to-end series only"
                .to_owned(),
        );
        BTreeMap::new()
    } else {
        unavailable.insert(
            "stages".to_owned(),
            "a release build compiles out the protocol trace recorder, so receive→prepare→\
             enqueue→start→compute→write cannot be decomposed; only the end-to-end series exists"
                .to_owned(),
        );
        BTreeMap::new()
    };

    Measurement {
        scenario: spec.scenario,
        profile: spec.profile.clone(),
        mode: spec.mode.clone(),
        requests: u64::try_from(samples.len()).unwrap_or(u64::MAX),
        latency: Latency::from_samples(&samples),
        // The cell's own runtime document carries the session's export-catalog
        // build total: `run_cell` starts one session per cell, so
        // the total it reads at the end of the cell is the cell's own count.
        catalog_builds,
        stages,
        rounds_ns,
        memory,
        unavailable,
        dimensions: Some(dimensions(spec)),
    }
}

/// The session's export-catalog build total, as the runtime contract's
/// `analysis` section reports it.
///
/// `None` when the document did not measure the field — a level that did not
/// read it, or a document written before the field existed — never a fabricated
/// zero.
pub fn catalog_builds_of(stats: &RuntimeStats) -> Option<u64> {
    stats.analysis.export_catalog_builds.value()
}

/// Start the session a cell needs.
fn start(
    binary: &Path,
    environment: &HapxSession,
    project: &Path,
    spec: &CellSpec,
) -> Result<Session, String> {
    let mut args = Vec::new();
    spec.sampler_args(&mut args);
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    Session::start(binary, environment, project, &borrowed)
}

/// The repetition and worker dimensions a cell ran with, as the record states
/// them.
fn dimensions(spec: &CellSpec) -> CellDimensions {
    CellDimensions {
        rounds: spec.rounds,
        requests_per_round: spec.requests_per_round,
        warmup_requests: spec.warmup_requests,
        workers: spec.workers,
        pipelined: spec.pipelined,
    }
}

/// An all-unavailable measurement for a cell that did not run.
fn empty_measurement(spec: &CellSpec, unavailable: BTreeMap<String, String>) -> Measurement {
    Measurement {
        scenario: spec.scenario,
        profile: spec.profile.clone(),
        mode: spec.mode.clone(),
        requests: 0,
        latency: None,
        catalog_builds: None,
        stages: BTreeMap::new(),
        rounds_ns: Vec::new(),
        memory: None,
        unavailable,
        dimensions: Some(dimensions(spec)),
    }
}

/// The machine and build one record describes.
pub fn environment(commit: &str) -> Environment {
    Environment {
        commit: commit.to_owned(),
        build_profile: if cfg!(debug_assertions) {
            "debug".to_owned()
        } else {
            "release".to_owned()
        },
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        cpus: std::thread::available_parallelism()
            .map(|count| u64::try_from(count.get()).unwrap_or(u64::MAX))
            .unwrap_or(0),
        memory_bytes: physical_memory_bytes(),
    }
}

/// Total physical memory, or `None` where the platform will not say.
///
/// POSIX reads `sysconf(_SC_PHYS_PAGES)` × the page size; Windows asks
/// `GetPhysicallyInstalledSystemMemory`. Both are direct queries and need no
/// subprocess; a refused query is `None`, which the report renders as
/// unavailable rather than as zero bytes.
#[cfg(unix)]
pub fn physical_memory_bytes() -> Option<u64> {
    // SAFETY: both queries are pure reads of process-global constants. They
    // borrow nothing, write nothing and allocate nothing; a failure is the
    // documented `-1`, which the checks below turn into `None`.
    let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if pages <= 0 || page_size <= 0 {
        return None;
    }
    u64::try_from(pages)
        .ok()?
        .checked_mul(u64::try_from(page_size).ok()?)
}

#[cfg(windows)]
pub fn physical_memory_bytes() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::GetPhysicallyInstalledSystemMemory;

    let mut kilobytes = 0u64;
    // SAFETY: the call writes one u64 through the pointer and owns nothing
    // else; a zero return is the documented failure, handled as `None`.
    if unsafe { GetPhysicallyInstalledSystemMemory(&mut kilobytes) } == 0 {
        return None;
    }
    kilobytes.checked_mul(1024)
}

#[cfg(not(any(unix, windows)))]
pub fn physical_memory_bytes() -> Option<u64> {
    None
}

/// The commit the harness itself is built from, as `git rev-parse HEAD` reports
/// it in this checkout, or `None` when git cannot answer.
///
/// The artifact's `environment.commit` must name the code that produced it.
/// Reading it from the checkout the test binary was compiled in is what binds
/// the two together; a caller-supplied value is only *verified* against it
/// ([`bind_commit`]), never trusted on its own.
pub fn harness_commit() -> Option<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let head = String::from_utf8(output.stdout).ok()?;
    let head = head.trim();
    if head.len() < 7 || !head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(head.to_ascii_lowercase())
}

/// The commit an artifact may record, given what the caller asked for and what
/// the harness reports about itself.
///
/// * a caller value that is not a prefix of the harness's own HEAD is refused:
///   the record would claim a commit the harness does not exist at (this is the
///   defect that let an artifact say `afc91494` while the harness existed only
///   at `98c1845a`);
/// * with no caller value the harness's own HEAD is recorded;
/// * when git cannot name HEAD, the caller's value (or `unknown`) is recorded —
///   the caller records that the binding could not be *verified* alongside it.
pub fn bind_commit(requested: Option<&str>, head: Option<&str>) -> Result<String, String> {
    match (requested, head) {
        (Some(requested), Some(head)) => {
            if head.starts_with(&requested.to_ascii_lowercase()) {
                Ok(head.to_owned())
            } else {
                Err(format!(
                    "HAPX_ACCEPTANCE_COMMIT={requested:?} but the harness is at {head}: an \
                     artifact must name the commit it was recorded from, so a mismatched value \
                     is refused rather than written"
                ))
            }
        }
        (None, Some(head)) => Ok(head.to_owned()),
        (Some(requested), None) => Ok(requested.to_owned()),
        (None, None) => Ok("unknown".to_owned()),
    }
}

/// Refuse a measurement that would not mean anything.
///
/// A debug build's timings say nothing about the release binary a user gets, and
/// the issue's envelope is a release envelope: the generator refuses a debug
/// build by name instead of reporting it.
pub fn require_release() -> Result<(), String> {
    if cfg!(debug_assertions) {
        Err(
            "the acceptance report is a release measurement; a debug build's timings say nothing \
             about the binary a user runs (run `cargo test --release -p hapx --test \
             cross_slice_acceptance -- --ignored --nocapture`)"
                .to_owned(),
        )
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_names_the_machine_and_refuses_nothing_it_can_read() {
        let environment = environment("deadbeef");
        assert_eq!(environment.commit, "deadbeef");
        assert_eq!(
            environment.build_profile,
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
        );
        assert!(!environment.os.is_empty());
        assert!(!environment.arch.is_empty());
        if let Some(bytes) = environment.memory_bytes {
            assert!(bytes > 1024 * 1024 * 1024, "a real machine has gigabytes");
        }
    }

    #[test]
    fn the_cell_spec_passes_an_interval_only_to_a_sampling_mode() {
        let mut off = Vec::new();
        CellSpec::new(Scenario::WarmDefinition, "default", "off").sampler_args(&mut off);
        assert_eq!(off, vec!["--memory-stats=off"]);

        let mut detailed = Vec::new();
        let mut spec = CellSpec::new(Scenario::WarmDefinition, "default", "detailed");
        spec.interval_ms = 250;
        spec.extra_args = vec!["--max-files=64".to_owned()];
        spec.sampler_args(&mut detailed);
        assert_eq!(
            detailed,
            vec![
                "--memory-stats=detailed",
                "--memory-stats-interval=250ms",
                "--max-files=64"
            ]
        );
    }

    #[test]
    fn nanos_saturates_rather_than_wrapping() {
        assert_eq!(nanos(Duration::from_nanos(7)), 7);
        assert_eq!(nanos(Duration::from_secs(1)), 1_000_000_000);
    }

    #[test]
    fn a_debug_build_is_refused_by_the_report_generator() {
        let outcome = require_release();
        if cfg!(debug_assertions) {
            let reason = outcome.expect_err("a debug build is refused");
            assert!(reason.contains("--release"), "{reason}");
        } else {
            assert!(outcome.is_ok());
        }
    }

    #[test]
    fn a_caller_commit_is_bound_to_the_harness_and_a_mismatch_is_refused() {
        let head = "98c1845a470a26bc89263b8dcd5426d017ff1c8a";
        assert_eq!(bind_commit(None, Some(head)), Ok(head.to_owned()));
        assert_eq!(
            bind_commit(Some("98c1845a"), Some(head)),
            Ok(head.to_owned())
        );
        assert_eq!(bind_commit(Some(head), Some(head)), Ok(head.to_owned()));
        let reason = bind_commit(Some("afc91494"), Some(head))
            .expect_err("a commit the harness does not exist at is refused");
        assert!(reason.contains("afc91494"), "{reason}");
        assert!(reason.contains("98c1845a"), "{reason}");
        // No git: the caller's value is recorded unverified, never invented.
        assert_eq!(
            bind_commit(Some("deadbeef"), None),
            Ok("deadbeef".to_owned())
        );
        assert_eq!(bind_commit(None, None), Ok("unknown".to_owned()));
    }

    #[test]
    fn the_recorded_dimensions_are_the_cells_own_not_the_frozen_policy() {
        let mut spec = CellSpec::new(Scenario::WarmDefinition, "default", "off");
        spec.rounds = 1;
        spec.requests_per_round = 200;
        spec.warmup_requests = 100;
        spec.workers = Some(4);
        spec.pipelined = false;
        assert_eq!(
            dimensions(&spec),
            CellDimensions {
                rounds: 1,
                requests_per_round: 200,
                warmup_requests: 100,
                workers: Some(4),
                pipelined: false,
            }
        );
        // The shared driver's own default is a batch; a caller that wants an
        // ordinary timed cell (rather than a saturation cell) must turn it off.
        assert!(CellSpec::new(Scenario::WarmDefinition, "default", "off").pipelined);
    }

    #[test]
    fn the_harness_names_its_own_commit_when_git_can() {
        if let Some(head) = harness_commit() {
            assert!(
                head.len() >= 7 && head.chars().all(|character| character.is_ascii_hexdigit()),
                "git rev-parse HEAD must be a hex object name, not {head:?}"
            );
        }
    }
}
