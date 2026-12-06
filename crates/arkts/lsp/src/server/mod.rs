//! Standard LSP adapter (design §10.1, §14, §15 M0/M1): JSON-RPC/LSP type
//! conversion, capability negotiation, and request dispatch. No language
//! logic lives here.

/// Where the session's backing policy is installed and the
/// [`BackedLoader`] proof the dispatch loop requires.
mod backing;
mod capabilities;
/// The LSP 3.17 protocol coverage catalog: the single source of truth for the
/// per-method product status, and the renderer for
/// `docs/verification.md#协议覆盖`. Crate-internal: the catalog has no
/// external consumer, so it stays behind `pub(crate)` like the other server
/// submodules.
pub(crate) mod catalog;
/// The `workspace/executeCommand` command ids and argument schema.
///
/// Public because the `hapx` multi-project broker is the other router of the
/// same commands: it must select an owner with the schema the backend itself
/// parses, not a second copy that can drift.
pub mod commands;
/// The deterministic drift audit over the catalog, the advertised
/// capabilities, the dispatch routes and the recorded test evidence. Test-only
/// like the catalog: it has no runtime consumer and must not ship.
#[cfg(test)]
mod coverage;
mod dispatch;
/// The injected-failure seam the state owner's panic boundary is tested
/// through (design §8.4). Test-only: a production build carries neither this
/// module nor the arming request it serves, for the same reason the panicking
/// test capabilities live behind `cfg(test)`.
#[cfg(test)]
mod fault;
/// Persistent-index observation off the state-owner thread.
mod index_observer;
mod lifecycle;
/// Production per-request terminal counters.
mod outcomes;
mod outgoing;
mod pool;
/// The session's previous semantic-token answers and the `full/delta` and
/// `range` protocol answers built over them.
mod semantic_tokens;
/// The client-controlled `$/setTrace` policy: one session-level
/// decision that every trace emission goes through.
mod trace_policy;
mod warmup;

/// The standard trace levels and the malformed-value error.
///
/// Re-exported for the `hapx` broker, which is a second LSP server on the same
/// protocol and must accept exactly the same `$/setTrace` values. The policy
/// handle itself stays crate-private: a broker forwards the notification to
/// its backend sessions instead of keeping a second policy.
pub use trace_policy::{InvalidTraceValue, TraceLevel};

/// The request pool's own budget arithmetic.
///
/// Re-exported so the cross-slice acceptance harness can re-derive the manifest's
/// queue budgets from the production type instead of copying the numbers: the
/// pin lives in `crates/hapx/tests/cross_slice_acceptance.rs`, and a production
/// change to [`PoolBudget::for_workers`](pool::PoolBudget::for_workers) reddens
/// it rather than letting the manifest and the scheduler disagree in silence.
pub use pool::PoolBudget;
/// The request scheduler itself and the two job classes.
///
/// Re-exported for the same reason [`PoolBudget`] is: the ordinary-CI work gate
/// has to submit one request through the **production** pool and read the
/// production [`TaskPool::task_boundaries`] counter, so "this request crossed
/// one scheduler task and no more" is a gate over the shipped scheduler rather
/// than over a copy of it. Nothing on the answer path reads these exports.
pub use pool::{JobClass, JobKey, PoolStats, TaskPool};
/// The coalesced `workspace/diagnostic/refresh` scheduler.
/// Crate-internal like the catalog: the scheduler is the state owner's private
/// bookkeeping, and its wire behaviour is what the protocol tests measure.
pub(crate) mod refresh;
mod stdio;
/// The bounded LSP frame reader. Re-exported because the hapx
/// broker's client transport and its backend stdout reader are the other two
/// peers of the same protocol and must share this one bound, not carry copies.
pub use stdio::{MAX_FRAME_BYTES, read_message};
mod watcher;

pub use watcher::{
    WatchBatcher, WatchFlush, WatchFlushTrigger, WatchOutcome, WatchPolicy, WatchTick,
    WatcherRegistration, WatcherRegistrationState,
};

/// The proof that a provider passed through
/// [`install_backing`](backing::install_backing). Re-exported so the dispatch
/// module can name it in its signature; the constructor stays private to
/// [`backing`].
pub(crate) use backing::BackedLoader;
use backing::install_backing;

use std::sync::Arc;

use crate::base_db::{FsLoaderIo, LoaderIo};
use crate::config::ServerConfig;

fn validate_server_config(config: &ServerConfig) -> anyhow::Result<()> {
    config.validate_memory_budget().map_err(anyhow::Error::msg)
}

/// Run a stdio LSP session until `exit`. Returns `Ok` on clean shutdown and the
/// session's own error otherwise.
///
/// An `initialize` the server cannot serve is answered with an error response
/// and then reported as `Err` (roadmap R1 `R1-INIT-FAILURE-RESPONSE`). That
/// ends this side of the session, and the client — which is no longer waiting on
/// anything — stops the server or sends `exit`.
///
/// On the way out the transport's **writer** is joined, so every message the
/// session queued is on the wire before this returns — the error response
/// included, which is what makes the failure path a diagnosis rather than a
/// silence. The transport's **reader** is not joined: it may be parked in
/// `read` on a pipe the client keeps open and never writes to, which is exactly
/// the state an early failure leaves behind, and waiting there is a process
/// that neither answers nor exits. See `server::stdio` for the argument and for
/// what detaching the reader costs.
pub fn run_stdio(config: ServerConfig) -> anyhow::Result<()> {
    validate_server_config(&config)?;
    // The recorder is started before the transport exists and shut down after
    // it is gone, so the trace brackets the whole session: initialize, every
    // message, and the `exit` that ends it.
    #[cfg(debug_assertions)]
    let trace = TraceSession::start(&config);
    // the same tap that stamps the transport's receive/write
    // records also reaches the dispatch loop, whose stage records join that
    // one sink. Cloned here so the session closure does not borrow `trace`.
    #[cfg(debug_assertions)]
    let stage_tap = trace.as_ref().map(TraceSession::tap);
    let result = stdio::run_stdio(
        #[cfg(debug_assertions)]
        trace.as_ref().map(TraceSession::tap),
        |connection| {
            run_stdio_session(
                connection,
                config,
                #[cfg(debug_assertions)]
                stage_tap,
            )
        },
    );
    #[cfg(debug_assertions)]
    if let Some(trace) = trace {
        trace.shutdown();
    }
    result
}

/// The stdio session's own entry into the dispatch loop.
///
/// Debug builds hand the session's stage tap to
/// [`run_connection_with_stage_trace`]; a release build has no recorder, and
/// the plain [`run_connection`] is the same call with the stage half compiled
/// out. The split is a thin function rather than two cfg'd closures because
/// `config` is moved into the session exactly once either way.
#[cfg(debug_assertions)]
fn run_stdio_session(
    connection: lsp_server::Connection,
    config: ServerConfig,
    stage_tap: Option<crate::trace::Tap>,
) -> anyhow::Result<()> {
    run_connection_with_stage_trace(connection, config, stage_tap)
}

/// [`run_connection`] for the stdio session: a release build has no trace tap,
/// so the stage half of the session simply is not compiled in.
#[cfg(not(debug_assertions))]
fn run_stdio_session(
    connection: lsp_server::Connection,
    config: ServerConfig,
) -> anyhow::Result<()> {
    run_connection(connection, config)
}

/// The debug-build protocol trace of one [`run_stdio`] session.
///
/// Debug builds only, like the recorder behind it. `hapx serve lsp` passes the
/// trace root through [`ServerConfig::with_trace_root`](crate::ServerConfig::with_trace_root);
/// a session that has none records nothing.
#[cfg(debug_assertions)]
pub(crate) struct TraceSession {
    tap: crate::trace::Tap,
    session: crate::trace::Session,
}

#[cfg(debug_assertions)]
impl TraceSession {
    /// Start recording for `config`, or nothing when it asked for no trace.
    ///
    /// Starting never fails: a root the recorder cannot use disables the
    /// recorder (one stderr line) and the session runs without a trace.
    fn start(config: &ServerConfig) -> Option<TraceSession> {
        let root = config.trace_root()?;
        let session = crate::trace::Session::start(crate::trace::Options::new(root.to_path_buf()));
        let tap = session.tap(crate::trace::TapSpec::Project {
            key: crate::trace::ProjectKey::of(&config.project_root),
            backend: None,
        });
        Some(TraceSession { tap, session })
    }

    /// The transport-facing handle.
    fn tap(&self) -> crate::trace::Tap {
        self.tap.clone()
    }

    /// Drain and close, bounded by the recorder's drain timeout.
    fn shutdown(self) {
        self.session.shutdown();
    }
}

/// Run an LSP session over an existing (typically in-memory) connection,
/// reading project text and listings through the production filesystem
/// provider. Public for protocol tests and embedders; returns `Ok` on clean
/// shutdown.
pub fn run_connection(
    connection: lsp_server::Connection,
    config: ServerConfig,
) -> anyhow::Result<()> {
    run_connection_with_io(connection, config, Arc::new(FsLoaderIo))
}

/// [`run_connection`] with an explicit [`LoaderIo`] provider.
///
/// The server preloads the project through this provider (roadmap R1
/// `R1-SERVER-PRELOAD`), so a hermetic or recording provider observes every
/// read the server performs — which is what a protocol test needs to measure
/// "the query read nothing" instead of assuming it.
///
/// An `initialize` the server cannot serve (malformed params, a project it
/// cannot discover) is answered with an error response carrying the reason,
/// and only then does this function return that reason as `Err` (roadmap R1
/// `R1-INIT-FAILURE-RESPONSE`): the client is never left waiting on an
/// unanswered `initialize`.
pub fn run_connection_with_io(
    connection: lsp_server::Connection,
    config: ServerConfig,
    loader_io: Arc<dyn LoaderIo>,
) -> anyhow::Result<()> {
    run_connection_with_io_and_policy(connection, config, loader_io, WatchPolicy::default())
}

/// [`run_connection_with_io`] with an explicit watcher policy.
///
/// The policy is the bounded watcher contract
/// ([`WatchPolicy`](crate::server::WatchPolicy)): a debounce deadline, a cap on
/// distinct pending paths and a cap on cap-sized flushes before the policy
/// degrades. Production uses [`WatchPolicy::default`]; a hermetic test injects
/// a small one so a storm reaches the cap without sending thousands of events.
pub fn run_connection_with_io_and_policy(
    connection: lsp_server::Connection,
    config: ServerConfig,
    loader_io: Arc<dyn LoaderIo>,
    policy: WatchPolicy,
) -> anyhow::Result<()> {
    validate_server_config(&config)?;
    let loader_io = install_backing(&config, loader_io);
    dispatch::run(
        connection.into(),
        config,
        loader_io,
        policy,
        #[cfg(debug_assertions)]
        None,
    )
}

/// [`run_connection`] with the session's **stage tap**.
///
/// Debug builds only, like the trace recorder: the stdio session that started
/// one hands its tap to the dispatch loop, and every pooled request the session
/// answers then carries `prepare`/`enqueued`/`start`/`compute_end` records in
/// the same JSONL sink as the transport's receive/write records — correlated
/// by request id, method, revision and queue depth — so an offline report can
/// attribute a server window to a phase. A session with no tap (any other
/// entry point, or `--no-lsp-trace`) records nothing and pays nothing.
#[cfg(debug_assertions)]
pub fn run_connection_with_stage_trace(
    connection: lsp_server::Connection,
    config: ServerConfig,
    stage_tap: Option<crate::trace::Tap>,
) -> anyhow::Result<()> {
    validate_server_config(&config)?;
    // The debug stdio path installs the same backing decorator as the release
    // path. This call is the fix for the bypass where only the release entry
    // wrapped the provider.
    let loader_io = install_backing(&config, Arc::new(FsLoaderIo));
    dispatch::run(
        connection.into(),
        config,
        loader_io,
        WatchPolicy::default(),
        stage_tap,
    )
}

/// The production [`WatchTick`](crate::server::WatchTick) clock: monotonic
/// milliseconds since the session began.
///
/// The batcher never reads this itself; the message loop reads it once per
/// iteration and passes the tick in, which is what keeps the policy pure over
/// injected time.
#[derive(Debug, Clone, Copy)]
pub struct MonotonicClock {
    start: std::time::Instant,
}

impl MonotonicClock {
    /// A clock whose origin is now.
    pub fn new() -> MonotonicClock {
        MonotonicClock {
            start: std::time::Instant::now(),
        }
    }

    /// The milliseconds elapsed since the origin, saturating rather than
    /// wrapping: a session cannot outlive `u64` milliseconds of monotonic time.
    pub fn now(&self) -> WatchTick {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

impl Default for MonotonicClock {
    fn default() -> MonotonicClock {
        MonotonicClock::new()
    }
}

#[cfg(test)]
mod config_boundary_tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn an_invalid_memory_envelope_returns_before_dispatch() {
        let (server, _client) = lsp_server::Connection::memory();
        let config = ServerConfig::new(
            PathBuf::from("/invalid-memory/project"),
            PathBuf::from("/invalid-memory/sdk"),
            PathBuf::from("/invalid-memory/cache"),
        )
        .with_max_memory_bytes(crate::memory_budget::MIN_LSP_MEMORY_BYTES - 1);

        let error = run_connection(server, config)
            .expect_err("an invalid envelope is an initialization error");
        let message = error.to_string();
        assert!(message.contains("--max-memory-bytes"), "{message}");
        assert!(message.contains("max_memory_bytes"), "{message}");
    }
}
