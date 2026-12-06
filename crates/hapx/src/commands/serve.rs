use anyhow::Result;
use clap::{Args, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

use crate::{
    context::Context,
    lsp::{host, server},
};

pub fn handle(args: ServeArgs, context: &Context) -> Result<()> {
    match args.command {
        ServeCommand::Lsp(args) => server::run_stdio(&args, context),
        ServeCommand::LspHost(args) => host::serve(&args, context),
    }
}

#[derive(Args, Debug)]
pub struct ServeArgs {
    #[command(subcommand)]
    pub command: ServeCommand,
}
#[derive(Subcommand, Debug)]
pub enum ServeCommand {
    Lsp(Box<LspArgs>),
    /// Serve a user-global LSP host over IPC or loopback TCP
    ///
    /// Starts in the foreground, explicitly, and stops with Ctrl-C. One host
    /// serves the current OS user: clients connect to the same endpoint and
    /// their connections are separate sessions. The host does not autostart,
    /// daemonize or install a service. This build is a native technical
    /// preview: each connection gets its own standard LSP lifecycle, document
    /// overlay and request ids, while immutable project bases are shared.
    LspHost(LspHostArgs),
}

/// The `hapx serve lsp-host` command surface.
///
/// Defaults come from `[lsp_host]` in the user configuration when the flag is
/// absent, and from the built-in endpoint after that. `--endpoint` overrides the
/// complete endpoint; its scheme or shape also selects the transport, which is
/// why an explicit `--transport` that disagrees with it is refused rather than
/// ignored.
#[derive(Args, Debug)]
pub struct LspHostArgs {
    /// Transport for the default endpoint: ipc (current user) or tcp (loopback only)
    #[arg(long, value_enum, value_name = "TRANSPORT")]
    pub transport: Option<host::Transport>,

    /// Complete endpoint override: unix:<absolute path>, pipe:<name> or tcp:<loopback-ip>:<port>
    ///
    /// A bare absolute path, a full `\\.\pipe\...` name or `<ip>:<port>` is
    /// accepted too. TCP is loopback-only; the host never falls back to another
    /// port when the requested endpoint is taken.
    #[arg(long, value_name = "ENDPOINT")]
    pub endpoint: Option<String>,

    /// How long a graceful shutdown waits for connected clients (default 5s)
    #[arg(long, value_name = "SPAN", value_parser = host::parse_span)]
    pub shutdown_timeout: Option<Duration>,

    /// Exit after serving at least one client, once no client remains for this span
    ///
    /// Off by default: the host keeps running until interrupted. The clock
    /// starts only after the first client has connected.
    #[arg(long, value_name = "SPAN", value_parser = host::parse_span)]
    pub idle_timeout: Option<Duration>,
}
/// clap value parser for `--max-projects`: an automatic-discovery budget of
/// zero can never serve a project, so it is refused before the session starts
/// rather than silently loading nothing.
fn positive_projects(value: &str) -> Result<usize, String> {
    let count: usize = value
        .parse()
        .map_err(|_| format!("`{value}` is not a non-negative integer"))?;
    if count == 0 {
        return Err(
            "max-projects must be at least 1; use --discovery=explicit (with no --project-path) \
             for a detached file service"
                .to_string(),
        );
    }
    Ok(count)
}

#[derive(Args, Debug)]
pub struct LspArgs {
    /// Accurate HarmonyOS project root; may be repeated. It names the project itself, not a directory to search upward from. When omitted, the working directory is the workspace root and the session discovers projects within it
    #[arg(long = "project-path", value_hint = clap::ValueHint::DirPath)]
    pub project_paths: Vec<PathBuf>,

    /// How the native server discovers projects: `auto` (bounded downward scan from the workspace root), `on-demand` (no downward scan) or `explicit` (only --project-path). Default: auto. A workspace with no project is served as a detached file service either way. A value omitted here may be supplied by the client's initializationOptions.hapx.discovery
    #[arg(long = "discovery", value_name = "MODE")]
    pub discovery: Option<arkts_lsp::DiscoveryMode>,

    /// Native-server initial downward scan depth, in directory levels (0 checks only the workspace root). Default: 8. Inert in the on-demand and explicit modes; a value omitted here may be supplied by initializationOptions.hapx.discovery
    #[arg(long = "scan-depth", value_name = "N")]
    pub scan_depth: Option<usize>,

    /// How many automatically discovered projects one native session may load (default 16; must be at least 1). Explicit --project-path projects do not count against it; a value omitted here may be supplied by initializationOptions.hapx.discovery
    #[arg(long = "max-projects", value_name = "N", value_parser = positive_projects)]
    pub max_projects: Option<usize>,

    /// Run the native Rust ArkTS language server instead of the DevEco broker (technical preview)
    #[arg(long)]
    pub experimental: bool,

    /// Bridge stdio to the current user's shared lsp-host over its default endpoint instead of running a standalone session (requires --experimental)
    ///
    /// The host owns the session, project discovery and document state; this
    /// command forwards standard LSP frames only. It never starts the host and
    /// never falls back to a standalone server. `--discovery`, `--scan-depth`
    /// and `--max-projects` are merged over the client's
    /// `initializationOptions.hapx.discovery` (command line wins).
    #[arg(long, requires = "experimental")]
    pub shared: bool,

    /// Transport for the shared host's default endpoint: ipc (current user) or tcp (loopback only); requires --shared
    #[arg(long, value_enum, value_name = "TRANSPORT", requires = "shared")]
    pub transport: Option<host::Transport>,

    /// Complete endpoint of the shared host; requires --shared
    ///
    /// The same spellings as `hapx serve lsp-host --endpoint`:
    /// `unix:<absolute path>`, `pipe:<name>` or `tcp:<loopback-ip>:<port>`,
    /// plus the bare absolute path, pipe name and `<ip>:<port>` shapes.
    #[arg(long, value_name = "ENDPOINT", requires = "shared")]
    pub endpoint: Option<String>,

    /// Maximum file reads one project load may perform (default 4096)
    #[arg(long, requires = "experimental")]
    pub max_files: Option<usize>,

    /// Maximum directory listings one project load may perform (default 1024)
    #[arg(long, requires = "experimental")]
    pub max_dirs: Option<usize>,

    /// Maximum import-walk rounds one project load may perform (default 32)
    #[arg(long, requires = "experimental")]
    pub max_rounds: Option<usize>,

    /// Provider reads one *step* of a stepped project build may perform (default 4096)
    #[arg(long, requires = "experimental")]
    pub batch_files: Option<usize>,

    /// Project-build steps one message may advance before it is answered (default 8)
    #[arg(
        long,
        value_parser = crate::lsp::native::positive_steps,
        requires = "experimental"
    )]
    pub build_steps: Option<usize>,

    /// Milliseconds between autonomous advances of an in-flight project build (default 25)
    #[arg(
        long,
        value_parser = crate::lsp::native::positive_millis,
        requires = "experimental"
    )]
    pub build_tick_ms: Option<u64>,

    /// Sample the native server's runtime memory statistics: off (default), basic or detailed (requires --experimental)
    #[arg(
        long = "memory-stats",
        value_name = "LEVEL",
        default_value = "off",
        requires = "experimental"
    )]
    pub memory_stats: String,

    /// Sampling interval for --memory-stats, e.g. 500ms, 5s, 2m (default 5s; requires --memory-stats and --experimental)
    #[arg(
        long = "memory-stats-interval",
        value_name = "SPAN",
        requires = "experimental"
    )]
    pub memory_stats_interval: Option<String>,

    /// Source-text backing policy for the native server: owned (default), immutable-generations (requires --backing-root) or trusted-files (requires --experimental)
    #[arg(
        long = "backing-policy",
        value_name = "POLICY",
        default_value = "owned",
        requires = "experimental"
    )]
    pub backing_policy: String,

    /// Host-declared immutable generation root of readable source text (repeatable; required by --backing-policy=immutable-generations). Every root is canonicalized at startup (relative to the current directory, symlinks to their target) and at least one must be the project root or an ancestor, otherwise the invocation is refused before stdio starts (exit 1, no stdout bytes). When the command line names no --project-path, a workspace the client declares in initialize (workspaceFolders/rootUri) is not re-validated: files no root covers are owned and counted as not-an-immutable-generation in arkts/runtimeStats backing.refusals (requires --experimental)
    #[arg(
        long = "backing-root",
        value_name = "DIR",
        value_hint = clap::ValueHint::DirPath,
        requires = "experimental"
    )]
    pub backing_roots: Vec<PathBuf>,

    /// Bytes of mapped text generations the loader may retain between reads (default 0: retain nothing; requires a mapping --backing-policy)
    #[arg(
        long = "backing-cache-bytes",
        value_name = "BYTES",
        default_value_t = 0,
        requires = "experimental"
    )]
    pub backing_cache_bytes: u64,

    /// Accounted cache-memory envelope for one native LSP session. It covers
    /// shared/private input payloads, parse, semantic, inference and member
    /// candidate caches; it is not a process RSS limit. Smaller values trade
    /// recomputation for memory (requires --experimental).
    #[arg(
        long = "max-memory-bytes",
        value_name = "BYTES",
        value_parser = parse_lsp_memory_bytes,
        requires = "experimental",
        conflicts_with = "analysis_cache_bytes"
    )]
    pub max_memory_bytes: Option<usize>,

    /// Session-wide accounted budget for parse, semantic and inference caches.
    /// Zero disables retention and the value cannot exceed the analysis share
    /// of --max-memory-bytes (standalone --experimental only).
    #[arg(
        long,
        value_name = "BYTES",
        requires = "experimental",
        conflicts_with = "shared"
    )]
    pub analysis_cache_bytes: Option<usize>,

    /// Warm-load the persistent public-surface index after the first terminal project publication (startup), rebuild it exactly on any validation failure, and report its shape through arkts/runtimeStats (default off; requires --experimental)
    #[arg(long = "persistent-index", requires = "experimental")]
    pub persistent_index: bool,

    /// Write the LSP protocol trace as JSONL below this directory (debug builds only; the default is <hapx logs>/lsp-trace)
    #[cfg(debug_assertions)]
    #[arg(long = "lsp-trace-dir", value_hint = clap::ValueHint::DirPath)]
    pub lsp_trace_dir: Option<PathBuf>,

    /// Do not write the LSP protocol trace (debug builds only)
    #[cfg(debug_assertions)]
    #[arg(long = "no-lsp-trace")]
    pub no_lsp_trace: bool,
}

fn parse_lsp_memory_bytes(value: &str) -> Result<usize, String> {
    let bytes = value
        .parse::<usize>()
        .map_err(|_| format!("`{value}` is not a positive byte count"))?;
    if bytes < arkts_lsp::MIN_LSP_MEMORY_BYTES {
        return Err(format!(
            "the LSP memory envelope must be at least {} bytes",
            arkts_lsp::MIN_LSP_MEMORY_BYTES
        ));
    }
    Ok(bytes)
}
