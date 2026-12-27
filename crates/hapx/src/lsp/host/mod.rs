// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The user-global LSP host: command, endpoint, transport and per-connection
//! standard LSP dispatch.
//!
//! This module delivers the **shared host process**: a foreground
//! `hapx serve lsp-host` process that binds one endpoint, starts exclusively
//! under a per-user lock, publishes a discovery record, accepts several LSP
//! connections and dispatches standard LSP messages per connection. Each
//! connection has its own lifecycle, capabilities, document overlay and
//! request/response id space; one shared, immutable project base view is
//! reused by connections whose workspace resolves the same identity.
//!
//! The host is a native **technical preview**: it serves lifecycle, document
//! sync, pull diagnostics, workspace diagnostics/symbols and definition. It
//! never forwards to an arbitrary other language server and it does not switch
//! the default `hapx serve lsp` DevEco backend.
//!
//! Layers, per `docs/arkts-lsp.md`:
//!
//! - **Host** — this process: one endpoint, one runtime lock, one discovery
//!   record, an accept loop and a clean shutdown.
//! - **ProjectContext** — the shared immutable [`arkts_lsp::shared_host`]
//!   base registry, owned once by the host and reused by each connection.
//! - **ClientSession** — one accepted connection's LSP lifecycle: bounded frame
//!   reader, `initialize`, document/workspace sync, dispatched requests,
//!   server-to-client requests and `shutdown`/`exit`.
//!
//! The endpoint rules are in [`endpoint`], the runtime lock/discovery/cleanup in
//! [`discovery`], the listener/streams in [`transport`], per-connection
//! configuration in [`config`], pure protocol decisions in [`protocol`] and one
//! connection's lifecycle/dispatch in [`session`]. `commands/serve.rs` stays a
//! thin clap adapter; it calls [`serve`] and nothing here knows about global
//! CLI flags, project discovery or request semantics.
//!
//! Each initialized connection may send the optional, read-only
//! `hapx/hostStatus` request. It is the host's only non-standard method: it is
//! not advertised in the capability answer, standard clients never need it, and
//! it only observes the same [`SharedWorkspaceHost::status`] record the host
//! already maintains (`docs/arkts-lsp.md` §6).

pub(crate) mod bridge;
pub(crate) mod client;
pub(crate) mod config;
pub(crate) mod discovery;
pub(crate) mod endpoint;
pub(crate) mod protocol;
pub(crate) mod session;
pub(crate) mod transport;

use std::{
    collections::HashMap,
    io::ErrorKind,
    path::{Path, PathBuf},
    process,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};

use crate::{commands::serve::LspHostArgs, context::Context, output::UsageError, paths::AppPaths};

use self::config::{FilesystemSessionConfig, LocalSessionConfig, SessionConfigFactory};
use self::endpoint::{DEFAULT_SHUTDOWN_TIMEOUT, ResolveRequest, ResolvedHost};
use self::session::ConnectionServices;
use self::transport::{HostListener, HostStream};

pub use self::discovery::{Discovery, read_discovery};
pub use self::endpoint::{
    DEFAULT_TCP_PORT, DISCOVERY_FILE, Endpoint, HostOs, IPC_SOCKET_FILE, LOCK_FILE, Transport,
    default_ipc_endpoint, default_tcp_endpoint, parse_endpoint, parse_span, pipe_name_for_user,
};
pub use arkts_lsp::shared_host::HostBudget;

/// The smallest number of simultaneously open sockets this transport keeps.
///
/// This is a transport liveness bound, not the shared host's resource policy:
/// the connection budget (`[lsp_host] max_connections`, enforced at
/// `initialize`) is the user-facing limit. The listener still refuses past the
/// larger of the two, so a client that never initializes cannot grow the
/// process without bound.
const MIN_TRANSPORT_CONNECTIONS: usize = 64;

/// How often the accept loop wakes to observe shutdown, idle and closed
/// connections. It is not a protocol timeout: a client can stay silent forever.
const ACCEPT_TICK: Duration = Duration::from_millis(20);

/// The lifecycle options of one host process.
#[derive(Clone, Debug)]
pub struct HostOptions {
    /// How long a shutdown waits for connected clients to leave.
    pub shutdown_timeout: Duration,
    /// Exit after the host served at least one client and then had none for
    /// this long. `None` keeps running until interrupted.
    pub idle_timeout: Option<Duration>,
    /// Print abnormal connection closes and startup details to stderr.
    pub verbose: bool,
    /// Observe the process SIGINT flag installed by `hapx check`'s owner
    /// ([`crate::interrupt`]). Tests leave this off so an unrelated test that
    /// raises SIGINT cannot stop their host.
    pub watch_interrupt: bool,
    /// The host-wide resource envelope: initialized connections,
    /// load concurrency, automatic project contexts and the shared-input cache
    /// byte ceiling, plus the per-registry base budget.
    pub budget: arkts_lsp::shared_host::HostBudget,
}

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            idle_timeout: None,
            verbose: false,
            watch_interrupt: false,
            budget: arkts_lsp::shared_host::HostBudget::default(),
        }
    }
}

/// The host-level facts every connection can report in `hapx/hostStatus`.
///
/// A connection knows its own session but not which process serves it, when
/// that process bound its endpoint or which transport the client used. These
/// facts are process constants, so they are captured once and cloned into each
/// connection instead of being asked of the session.
#[derive(Clone, Debug)]
pub(crate) struct HostFacts {
    pub pid: u32,
    pub started: Instant,
    pub endpoint: String,
    pub transport: &'static str,
}

/// Why a host's accept loop ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownReason {
    /// A caller set the stop flag.
    Stopped,
    /// The process observed its cooperative SIGINT flag.
    Interrupted,
    /// The idle timeout expired after the last client left.
    Idle,
}

impl ShutdownReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Interrupted => "interrupted",
            Self::Idle => "idle-timeout",
        }
    }
}

/// What one host run observed; tests assert the counts instead of timing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostReport {
    pub connections: u64,
    pub reason: ShutdownReason,
    /// Whether every connection thread ended and the host state lock was
    /// collected inside the shutdown budget. `false` means the host stopped
    /// waiting; the process still releases its endpoint and discovery record,
    /// but an abandoned worker may still hold a derived snapshot (reported
    /// below) and an in-progress load may still own the host lock.
    pub shutdown_complete: bool,
    /// Connections this host closed over its life, including the ones the
    /// shutdown collected after the join budget.
    pub sessions_released: usize,
    /// Bases the registry released over the host's life, including the ones
    /// this shutdown collected.
    pub contexts_released: usize,
    /// Per-context watcher subscriptions that stopped with their last
    /// subscriber over the host's life.
    pub watchers_stopped: usize,
    /// Cache-owned payload bytes the shutdown reclaimed.
    pub cache_owned_bytes_released: usize,
    /// Derived snapshots an abandoned worker still held after the budget.
    pub inflight_snapshots: usize,
    /// Their logical input text bytes (separate from cache ownership).
    pub inflight_snapshot_bytes: usize,
}

/// A bound, exclusively owned host.
///
/// [`Self::start`] performs every fallible setup step (runtime directory, lock,
/// stale-endpoint policy, bind, discovery record) before returning, so a host
/// that exists is one a client can already reach. Dropping it unlinks its IPC
/// socket and discovery record and releases the lock.
///
/// Field order is the drop order that matters: close the listener, unlink the
/// socket, remove the discovery record, then release the lock last.
pub struct HostServer {
    listener: HostListener,
    _socket: Option<discovery::SocketPathGuard>,
    _discovery: discovery::DiscoveryGuard,
    lock: discovery::HostLock,
    endpoint: Endpoint,
    runtime: PathBuf,
    started: Instant,
    options: HostOptions,
    config: Arc<dyn SessionConfigFactory>,
}

impl HostServer {
    /// Bind `endpoint` in the user runtime directory and publish it.
    pub fn start(endpoint: Endpoint, runtime: &Path, options: HostOptions) -> Result<Self> {
        // Re-validate a caller-constructed endpoint: the public API must not be
        // a way to bypass the CLI's loopback/platform/limit rules.
        endpoint.validate(HostOs::current())?;
        if options.shutdown_timeout.is_zero() {
            anyhow::bail!("the shutdown timeout must be a positive duration");
        }
        if options
            .idle_timeout
            .is_some_and(|timeout| timeout.is_zero())
        {
            anyhow::bail!("the idle timeout must be a positive duration");
        }
        options
            .budget
            .validate()
            .map_err(|error| anyhow::anyhow!(error))?;
        discovery::ensure_runtime_dir(runtime)?;
        let lock = discovery::HostLock::acquire(runtime)?;
        discovery::prepare_ipc_endpoint(&endpoint)?;
        let listener = HostListener::bind(&endpoint)?;
        let endpoint = listener.local_endpoint()?;
        // Only a path this host just bound may be unlinked on exit.
        let socket = match &endpoint {
            Endpoint::Unix(path) => Some(discovery::SocketPathGuard::new(path.clone())),
            Endpoint::Pipe(_) | Endpoint::Tcp(_) => None,
        };
        let record = Discovery {
            schema: endpoint::DISCOVERY_SCHEMA,
            endpoint: endpoint.canonical()?,
            transport: endpoint.transport().as_str().to_owned(),
            pid: process::id(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            started: discovery::started_at_seconds(),
        };
        discovery::write_discovery(runtime, &record)?;
        let discovery_guard = discovery::DiscoveryGuard::new(runtime, &record);
        Ok(Self {
            listener,
            _socket: socket,
            _discovery: discovery_guard,
            lock,
            endpoint,
            runtime: runtime.to_path_buf(),
            started: Instant::now(),
            options,
            config: Arc::new(LocalSessionConfig::new(runtime.to_path_buf(), runtime)),
        })
    }

    /// The endpoint actually bound (`:0` already resolved to its port).
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The user runtime directory this host owns.
    pub fn runtime(&self) -> &Path {
        &self.runtime
    }

    /// The startup lock path, for verbose output and tests.
    pub fn lock_path(&self) -> PathBuf {
        self.lock.path().to_path_buf()
    }

    /// Resolve each connection's [`arkts_lsp::ServerConfig`] with `config`.
    ///
    /// The library default is a hermetic local configuration (host-owned empty
    /// SDK/cache directories). `hapx serve lsp-host` installs the filesystem
    /// adapter that reuses the native server's existing toolchain discovery.
    pub(crate) fn with_session_config(mut self, config: Arc<dyn SessionConfigFactory>) -> Self {
        self.config = config;
        self
    }

    /// Serve until `stop` is set, SIGINT is observed (when enabled) or the idle
    /// timeout expires, then close every connection within the shutdown budget.
    pub fn run(self, stop: &AtomicBool) -> Result<HostReport> {
        self.listener
            .set_nonblocking(true)
            .context("cannot make the lsp-host listener non-blocking")?;
        let (closed_tx, closed_rx) = crossbeam_channel::unbounded::<()>();
        let registry: Arc<Mutex<HashMap<u64, HostStream>>> = Arc::new(Mutex::new(HashMap::new()));
        let next_connection = AtomicU64::new(0);
        let shared = Arc::new(Mutex::new(
            arkts_lsp::shared_host::SharedWorkspaceHost::with_host_budget(self.options.budget),
        ));
        let transport_cap = self
            .options
            .budget
            .max_connections
            .max(MIN_TRANSPORT_CONNECTIONS);
        let config = Arc::clone(&self.config);
        let host_facts = HostFacts {
            pid: process::id(),
            started: self.started,
            endpoint: self.endpoint.display(),
            transport: self.endpoint.transport().as_str(),
        };
        let mut handles: Vec<JoinHandle<()>> = Vec::new();
        let mut active = 0usize;
        let mut ever_connected = false;
        let mut last_closed: Option<Instant> = None;
        let mut connections = 0u64;

        let reason = loop {
            if stop.load(Ordering::SeqCst) {
                break ShutdownReason::Stopped;
            }
            if self.options.watch_interrupt && crate::interrupt::interrupted() {
                break ShutdownReason::Interrupted;
            }
            match self.listener.accept() {
                Ok(stream) => {
                    if active >= transport_cap {
                        if self.options.verbose {
                            eprintln!(
                                "lsp-host: refusing a connection: {transport_cap} sockets are \
                                 already open (connection budget {})",
                                self.options.budget.max_connections
                            );
                        }
                        drop(stream);
                    } else {
                        let id = next_connection.fetch_add(1, Ordering::SeqCst);
                        let stream_for_peer = stream.peer();
                        if self.options.verbose
                            && let Some(peer) = stream_for_peer
                        {
                            eprintln!("lsp-host: accepted connection {id} from {peer}");
                        }
                        if let Ok(clone) = stream.try_clone() {
                            registry.lock().expect("registry lock").insert(id, clone);
                        }
                        let verbose = self.options.verbose;
                        let shutdown_timeout = self.options.shutdown_timeout;
                        let closed_tx = closed_tx.clone();
                        let registry = Arc::clone(&registry);
                        let services = ConnectionServices {
                            shared: Arc::clone(&shared),
                            config: Arc::clone(&config),
                            host: host_facts.clone(),
                            verbose,
                            shutdown_timeout,
                        };
                        let handle = thread::Builder::new()
                            .name(format!("hapx-lsp-host-{id}"))
                            .spawn(move || {
                                if let Err(error) = session::serve_connection(stream, id, services)
                                    && verbose
                                {
                                    eprintln!(
                                        "lsp-host: connection {id} ended with an error: {error:#}"
                                    );
                                }
                                registry.lock().expect("registry lock").remove(&id);
                                let _ = closed_tx.send(());
                            })
                            .context("cannot start an lsp-host connection thread")?;
                        handles.push(handle);
                        active += 1;
                        ever_connected = true;
                        connections += 1;
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => {
                    // The listener is unusable, so stop the sessions it already
                    // accepted before reporting the error: an accept failure is
                    // rare and must not leave readers blocked forever.
                    for stream in registry.lock().expect("registry lock").values() {
                        let _ = stream.shutdown();
                    }
                    return Err(error)
                        .context("the lsp-host listener stopped accepting connections");
                }
            }
            while closed_rx.try_recv().is_ok() {
                active = active.saturating_sub(1);
                last_closed = Some(Instant::now());
            }
            if let Some(idle) = self.options.idle_timeout
                && ever_connected
                && active == 0
                && last_closed.is_none_or(|closed| closed.elapsed() >= idle)
            {
                break ShutdownReason::Idle;
            }
            thread::sleep(ACCEPT_TICK);
        };

        // Close every connection from the accept loop's side. A session
        // blocked on a client read (or a slow write) wakes immediately instead
        // of holding the process open.
        for stream in registry.lock().expect("registry lock").values() {
            let _ = stream.shutdown();
        }
        let deadline = Instant::now() + self.options.shutdown_timeout;
        let mut shutdown_complete = true;
        for handle in handles {
            while !handle.is_finished() {
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                // The budget expired: stop waiting, but still release the
                // host-owned resources below. The abandoned worker observes
                // its cancellation token and drops its snapshot lease.
                shutdown_complete = false;
            }
        }
        // The connections have closed (cancelling their jobs, overlays and
        // context references). Release what the host still owns: watcher
        // subscriptions, resident bases and the shared-input cache. The
        // endpoint, discovery record and lock are dropped with `self` after
        // this returns, in that order and while the startup lock is still held.
        // The join deadline above does not cover waiting for the host state
        // lock: a project load may still hold it while it finishes (or ignores
        // cancellation). Spend only the remaining shutdown budget on that
        // wait, and report an incomplete shutdown instead of hanging past it.
        let shutdown = match shutdown_shared_within(&shared, deadline) {
            Some(shutdown) => shutdown,
            None => {
                shutdown_complete = false;
                Default::default()
            }
        };

        Ok(HostReport {
            connections,
            reason,
            shutdown_complete,
            sessions_released: shutdown.sessions,
            contexts_released: shutdown.contexts_released,
            watchers_stopped: shutdown.watchers_stopped,
            cache_owned_bytes_released: shutdown.cache_owned_bytes_released,
            inflight_snapshots: shutdown.inflight_snapshots,
            inflight_snapshot_bytes: shutdown.inflight_snapshot_bytes,
        })
    }
}

/// The endpoint a host binds and a client connects to, with the paths that
/// supplied it.
pub(crate) struct UserEndpoint {
    pub resolved: ResolvedHost,
    pub paths: AppPaths,
    /// The host-wide resource envelope parsed from the same `[lsp_host]`
    /// configuration. `serve lsp --shared` ignores it (the host enforces it),
    /// but both entry points still validate the file identically.
    pub budget: HostBudget,
}

/// Resolve the current user's shared endpoint from the same inputs everywhere.
///
/// `hapx serve lsp-host` and `hapx serve lsp --shared` must agree on the
/// endpoint, so both call this one function: the same `[lsp_host]`
/// configuration, the same command-line precedence and the same platform
/// validation. A client therefore never needs a concrete path or port.
pub(crate) fn resolve_user_endpoint(
    transport: Option<Transport>,
    endpoint: Option<&str>,
) -> Result<UserEndpoint> {
    let paths = AppPaths::discover()?;
    let config = self::endpoint::load_file_config(&paths)
        .map_err(|error| UsageError(format!("invalid [lsp_host] configuration: {error:#}")))?;
    let os = HostOs::current();
    let user = if os == HostOs::Windows {
        current_user_name()?
    } else {
        String::new()
    };
    let resolved = self::endpoint::resolve(
        ResolveRequest {
            transport,
            endpoint,
        },
        &config,
        &paths.runtime,
        os,
        &user,
    )
    .map_err(|error| anyhow::Error::new(UsageError(format!("{error:#}"))))?;
    let budget = config
        .host_budget()
        .map_err(|error| UsageError(format!("invalid [lsp_host] configuration: {error}")))?;
    Ok(UserEndpoint {
        resolved,
        paths,
        budget,
    })
}

/// Release the shared host's resources within `deadline`.
///
/// `None` means another thread still held the host state lock when the
/// shutdown budget expired (a load may not observe cancellation); the caller
/// records an incomplete shutdown and still drops the endpoint guards.
fn shutdown_shared_within(
    shared: &Arc<Mutex<arkts_lsp::shared_host::SharedWorkspaceHost>>,
    deadline: Instant,
) -> Option<arkts_lsp::shared_host::HostShutdownReport> {
    loop {
        match shared.try_lock() {
            Ok(mut host) => return Some(host.shutdown()),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                return Some(poisoned.into_inner().shutdown());
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

/// `hapx serve lsp-host`: resolve the endpoint, start the host and block until
/// it stops.
///
/// Argument and configuration errors are [`UsageError`]s (exit 2); bind,
/// permission and existing-host failures are ordinary errors (exit 1). This is
/// the only place the command line and the user configuration meet, which keeps
/// the transport and endpoint modules free of CLI types.
pub(crate) fn serve(args: &LspHostArgs, context: &Context) -> Result<()> {
    let UserEndpoint {
        resolved,
        paths,
        budget,
    } = resolve_user_endpoint(args.transport, args.endpoint.as_deref())?;
    let options = HostOptions {
        shutdown_timeout: args.shutdown_timeout.unwrap_or(DEFAULT_SHUTDOWN_TIMEOUT),
        idle_timeout: args.idle_timeout,
        verbose: context.verbose,
        watch_interrupt: true,
        budget,
    };
    if context.verbose {
        verbose_plan(&resolved, &paths, args);
        eprintln!(
            "lsp-host: budgets: connections {}; concurrent loads {}; automatic projects {}; \
             process accounted-cache bytes {}; shared cache bytes {}; bases {} / {} input bytes",
            budget.max_connections,
            budget.max_concurrent_loads,
            budget.max_auto_projects,
            budget.accounted_cache_bytes,
            budget.cache_bytes,
            budget.bases.max_bases,
            budget.bases.max_input_bytes
        );
    }
    let server = HostServer::start(resolved.endpoint.clone(), &paths.runtime, options)?
        .with_session_config(Arc::new(FilesystemSessionConfig::new(
            paths.clone(),
            context.requested_toolchain.clone(),
            context.verbose,
            context.language_mode,
        )));
    if !context.quiet {
        eprintln!(
            "lsp-host: listening on {} (pid {})",
            server.endpoint().display(),
            process::id()
        );
        eprintln!(
            "lsp-host: native technical preview: per-connection LSP dispatch, shared project bases, \
             per-connection document overlays"
        );
        if context.verbose {
            eprintln!(
                "lsp-host: runtime {}; discovery {}",
                server.runtime().display(),
                server.runtime().join(DISCOVERY_FILE).display()
            );
        }
    }
    if !crate::interrupt::install() && context.verbose {
        eprintln!("lsp-host: cooperative SIGINT is unavailable on this platform");
    }
    let stop = AtomicBool::new(false);
    let report = server.run(&stop)?;
    if !context.quiet {
        eprintln!(
            "lsp-host: stopped ({}, {} connection(s) served)",
            report.reason.as_str(),
            report.connections
        );
    }
    Ok(())
}

fn verbose_plan(resolved: &ResolvedHost, paths: &AppPaths, args: &LspHostArgs) {
    eprintln!(
        "lsp-host: transport {} ({})",
        resolved.transport.as_str(),
        resolved.transport_source.as_str()
    );
    eprintln!(
        "lsp-host: endpoint {} ({})",
        resolved.endpoint.display(),
        resolved.endpoint_source.as_str()
    );
    eprintln!("lsp-host: configured runtime {}", paths.runtime.display());
    if let Some(timeout) = args.idle_timeout {
        eprintln!("lsp-host: idle timeout {}", format_duration(timeout));
    }
    eprintln!(
        "lsp-host: shutdown timeout {}",
        format_duration(args.shutdown_timeout.unwrap_or(DEFAULT_SHUTDOWN_TIMEOUT))
    );
}

fn format_duration(duration: Duration) -> String {
    if duration.subsec_millis() == 0 && duration.as_secs().is_multiple_of(60) {
        format!("{}m", duration.as_secs() / 60)
    } else if duration.subsec_millis() == 0 {
        format!("{}s", duration.as_secs())
    } else {
        format!("{}ms", duration.as_millis())
    }
}

/// The current Windows account name used by the named-pipe endpoint.
///
/// `USERNAME` is the account's logon name and is what the documented
/// `\\.\pipe\hapx-lsp-host-<user>` contract means; the pipe's default DACL,
/// not this string, is what keeps other accounts out.
fn current_user_name() -> Result<String> {
    #[cfg(windows)]
    {
        std::env::var("USERNAME")
            .context("could not determine the current Windows user name for the lsp-host pipe")
    }
    #[cfg(not(windows))]
    {
        Ok(String::new())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn the_shutdown_lock_wait_is_bounded_by_the_remaining_budget() {
        let shared = Arc::new(Mutex::new(
            arkts_lsp::shared_host::SharedWorkspaceHost::new(),
        ));
        let guard = shared.lock().expect("hold the host state lock");
        let started = Instant::now();
        assert!(
            shutdown_shared_within(&shared, Instant::now() + Duration::from_millis(40)).is_none(),
            "a held lock must not be waited for past the budget"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the wait stayed inside the budget"
        );
        drop(guard);
        assert!(
            shutdown_shared_within(&shared, Instant::now() + Duration::from_secs(1)).is_some(),
            "the released lock lets shutdown collect the host"
        );
    }
}
