// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Experimental native backend for `hapx serve lsp --experimental`.
//!
//! The stable `hapx serve lsp` command keeps running the DevEco
//! `standardIndex.js` multi-project broker (see [`super::server`]). This module
//! is the thin adapter that turns one explicit or discovered HarmonyOS project
//! into an [`arkts_lsp::ServerConfig`] and calls the in-process
//! [`arkts_lsp::run_stdio`]. There is no standalone `arkts-lsp` executable to
//! spawn: hapx links the library as a workspace path dependency,
//! and this module is the one place CLI arguments become a
//! [`arkts_lsp::ServerConfig`].
//!
//! The work is split into three phases:
//!
//! - **discovery** — [`NativeDiscovery`] resolves the workspace root, the
//!   project-scoped toolchain and the cache base. Production reads the
//!   filesystem and the hapx toolchain store; tests inject recording
//!   implementations.
//! - **plan construction** — [`build_plan`] maps an immutable
//!   [`NativeLspRequest`] plus a discovery seam to an immutable
//!   [`NativeLspPlan`]. Every rejected input (an invalid discovery policy, an
//!   explicit workspace root that is not an existing directory, an explicitly
//!   requested missing toolchain, an SDK without its identity file, an
//!   uncreatable cache directory) fails here, *before* the stdio transport
//!   exists, so a bad invocation can never write a partial initialize response.
//!   [`NativeBudgets`] rides along in the request: the read, step and tick
//!   overrides the CLI carries are part of the plan, not a post-hoc tweak.
//! - **execution** — [`run_plan`] builds `arkts_lsp::ServerConfig` and hands
//!   control to `arkts_lsp::run_stdio`, which owns stdout and emits only framed
//!   LSP messages.
//!
//! Everything this module prints goes to stderr; stdout belongs to the
//! language server's protocol frames.
//!
//! # Workspace roots and discovery
//!
//! The plan does not require the workspace to *be* a project. A directory with
//! no `build-profile.json5` is a legal workspace root: `arkts_lsp` serves it as a
//! bounded **detached** file service and reports the degradation, so loose ETS
//! files are editable instead of refused. Which project
//! (if any) a session serves is decided by the LSP `initialize` request against
//! the discovery policy this module prepares — the workspace roots come from the
//! client's `workspaceFolders` (`rootUri`/`rootPath` as the older fallbacks),
//! and only when the client advertises none do the plan's roots apply. The plan
//! carries only the discovery values the command line actually wrote
//! ([`DiscoveryPreferences`]); the client's `initializationOptions.hapx.discovery`
//! fills the rest at `initialize`, with the command line winning.
//!
//! `--project-path` names an **accurate project root**, not a directory to search
//! upward from, and a plain directory passed to it is not rejected here: the
//! server's scope resolution owns that rule and reports it at `initialize`.

use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};
use arkts_lsp::project::environment::{ProjectEnvironment, ProjectEnvironmentResolver};
use arkts_lsp::{DiscoveryMode, DiscoveryPreferences};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Arc;

use std::time::Duration;

use arkts_lsp::MemoryStats;
use arkts_lsp::analysis::loader::{BatchBudget, LoadBudget};

use crate::{
    commands::serve::LspArgs,
    context::Context,
    paths::AppPaths,
    toolchain::{Toolchain, ToolchainStore},
};

/// The directory under the hapx cache that holds native-server state.
const CACHE_NAMESPACE: &str = "arkts-lsp";
/// The per-toolchain SDK identity file whose presence proves an SDK is usable.
const SDK_IDENTITY_FILE: &str = "sdk-pkg.json";
/// The placeholder a startup-summary field prints when the SDK does not
/// declare it.
const UNKNOWN: &str = "unknown";

/// A `--build-steps` value: at least one step, so a build always advances.
///
/// The bound is a usage error rather than a startup panic: a zero step bound is
/// a configuration mistake a client can fix, and refusing the arguments is how
/// the rest of this command line reports one
/// ([`arkts_lsp::ServerConfig::with_step_budget`] keeps its own assertion for
/// embedders who call it directly). The CLI uses this as a clap value parser,
/// so the check happens before plan construction or stdio.
pub(crate) fn positive_steps(value: &str) -> Result<usize, String> {
    let steps: usize = value
        .parse()
        .map_err(|_| format!("`{value}` is not a whole number"))?;
    if steps == 0 {
        return Err("a project build must advance at least one step per message".to_string());
    }
    Ok(steps)
}

/// A `--build-tick-ms` value: at least one millisecond, so the message loop
/// always has a positive wait to arm.
///
/// The same shape as [`positive_steps`], and for the same reason: a zero tick
/// is a configuration mistake, and refusing the arguments is how this command
/// line reports one ([`arkts_lsp::ServerConfig::with_build_tick`] keeps its own
/// assertion for embedders who call it directly).
pub(crate) fn positive_millis(value: &str) -> Result<u64, String> {
    let millis: u64 = value
        .parse()
        .map_err(|_| format!("`{value}` is not a whole number of milliseconds"))?;
    if millis == 0 {
        return Err("a build tick must be at least one millisecond".to_string());
    }
    Ok(millis)
}

/// The load, step and tick overrides `hapx serve lsp` accepts for one
/// experimental native session.
///
/// Every field is `None` when the CLI did not set it, and `None` means "use the
/// library default" — the plan does not restate `LoadBudget::default()` or the
/// library's `DEFAULT_BUILD_STEPS_PER_MESSAGE`/`DEFAULT_BUILD_TICK_MS`, so there
/// is exactly one source for each default. This was the standalone
/// `arkts-lsp` binary's command line until; it moved here because
/// hapx is now the only product entry and [`server_config`] is the one place a
/// [`arkts_lsp::ServerConfig`] is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NativeBudgets {
    /// `--max-files`: file reads one project load may perform.
    pub max_files: Option<usize>,
    /// `--max-dirs`: directory listings one project load may perform.
    pub max_dirs: Option<usize>,
    /// `--max-rounds`: import-walk rounds one project load may perform.
    pub max_rounds: Option<usize>,
    /// `--batch-files`: provider reads one *step* of a stepped build may
    /// perform.
    ///
    /// This is the per-step cost, not the completeness ceiling: the total
    /// [`max_files`](Self::max_files) budget still decides whether the load can
    /// be complete, and a step that spends this much only suspends the build
    /// until the next message advances it.
    pub batch_files: Option<usize>,
    /// `--build-steps`: build steps one message may advance.
    ///
    /// A whole-project request (completion, auto-import) that arrives while a
    /// build is running waits for at most this many steps, then is refused
    /// rather than answered over the previous generation. A zero value is a
    /// usage error; see [`positive_steps`].
    pub build_steps: Option<usize>,
    /// `--build-tick-ms`: milliseconds between autonomous build advances.
    ///
    /// The state owner runs one bounded build step every this many milliseconds
    /// while a build is in flight, so a client that sends nothing after
    /// `initialize` or an explicit reload still gets the build — and the
    /// reload's response — without having to keep talking to the server. A zero
    /// value is a usage error; see [`positive_millis`].
    pub build_tick_ms: Option<u64>,
}

impl NativeBudgets {
    /// The overrides one `hapx serve lsp` invocation carries.
    pub(crate) fn from_args(args: &LspArgs) -> Self {
        Self {
            max_files: args.max_files,
            max_dirs: args.max_dirs,
            max_rounds: args.max_rounds,
            batch_files: args.batch_files,
            build_steps: args.build_steps,
            build_tick_ms: args.build_tick_ms,
        }
    }
}

/// The SDK metadata that identifies the platform a session serves.
///
/// Read from the selected toolchain's `sdk/default/sdk-pkg.json` — the same
/// [`SDK_IDENTITY_FILE`] whose presence [`sdk_root_for`] already requires — so
/// the startup summary reuses the file check that guards plan construction
/// instead of inventing a second discovery path. DevEco owns the file's schema,
/// so every human-readable field is optional; [`identity`](Self::identity) is
/// always a non-empty single token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkMetadata {
    /// `data.apiVersion`, for example `26`.
    pub api_version: Option<String>,
    /// `data.displayName`, for example `HarmonyOS 26.0.0`.
    pub display_name: Option<String>,
    /// The single-token SDK identity: `data.version` (for example `26.0.0.23`),
    /// falling back to `data.platformVersion`, then `data.apiVersion`, then
    /// `unknown`.
    pub identity: String,
}

impl SdkMetadata {
    /// Read and validate the identity file below `sdk_root`.
    ///
    /// Fails when the file cannot be read or parsed. Explicit global selections
    /// are validated before transport startup; project selections are validated
    /// after initialization chooses their owning root.
    fn read(sdk_root: &Path) -> Result<Self> {
        let path = sdk_root.join(SDK_IDENTITY_FILE);
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read the SDK identity file {}", path.display()))?;
        let value: Value = serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in the SDK identity file {}", path.display()))?;
        let data = value.get("data").filter(|data| data.is_object());
        let field = |name: &str| {
            data.and_then(|data| data.get(name))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let api_version = field("apiVersion");
        let display_name = field("displayName");
        let identity = field("version")
            .or_else(|| field("platformVersion"))
            .or_else(|| api_version.clone())
            .unwrap_or_else(|| UNKNOWN.to_owned());
        Ok(Self {
            api_version,
            display_name,
            identity,
        })
    }
}

/// The immutable configuration of one experimental native LSP session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeLspPlan {
    /// Canonical workspace root this session is anchored at.
    ///
    /// It is a HarmonyOS project root when the workspace holds one, and the
    /// working directory (or the first explicit `--project-path`) otherwise —
    /// a workspace with no project manifest is served **detached** (issue
    /// so the plan does not require a project here.
    pub project_root: PathBuf,
    /// The workspace roots the session falls back to when the client
    /// advertises none: the explicit `--project-path` set, or `project_root`.
    pub workspace_roots: Vec<PathBuf>,
    /// The discovery values the command line supplied.
    ///
    /// Only the flags the operator actually wrote are pinned here; the client's
    /// `initializationOptions.hapx.discovery` fills the rest at `initialize`,
    /// and delivery defaults fill whatever neither names.
    pub discovery: DiscoveryPreferences,
    /// The explicit `--project-path` roots the command line supplied.
    ///
    /// They are validated by the shared discovery module at `initialize`
    /// (accurate project roots, not search entry points), may live outside
    /// every workspace root, and do not count against the automatic budget.
    pub explicit_projects: Vec<PathBuf>,
    /// Name of the toolchain selected for `project_root`, absent on an SDK-free session.
    pub toolchain_name: Option<String>,
    /// Root directory of the selected toolchain, absent on an SDK-free session.
    pub toolchain_root: Option<PathBuf>,
    /// The selected toolchain's `sdk/default` platform directory.
    pub sdk_root: PathBuf,
    /// Identity of the SDK at [`sdk_root`](Self::sdk_root), absent without an installation.
    pub sdk: Option<SdkMetadata>,
    /// Isolated per-project cache directory below the hapx cache.
    pub cache_root: PathBuf,
    /// Base cache directory used when a client selects another project root.
    pub cache_base: PathBuf,
    /// The read, step and tick overrides this invocation asked for.
    pub budgets: NativeBudgets,
    /// The native session's runtime memory-statistics mode.
    pub memory_stats: MemoryStats,
    /// The source-text backing policy this session runs under.
    pub backing_policy: arkts_lsp::text::BackingPolicy,
    /// Bytes of mapped generations the loader may retain.
    pub backing_cache_bytes: u64,
    /// Accounted-cache envelope for this native session.
    pub max_memory_bytes: Option<usize>,
    /// Optional per-project analysis cache retention budget.
    pub analysis_cache_bytes: Option<usize>,
    /// Whether this session owns a persistent public-surface index (issue
    /// slice 2).
    pub persistent_index: bool,
    /// Whether the session's discovery decision is echoed on stderr.
    pub verbose: bool,
    /// Global `--lang`, the explicit `.ets` grammar for this session, when named.
    pub language_mode: Option<arkts_lsp::syntax::LanguageMode>,
    /// Where the debug-build protocol trace is written, when it is on.
    ///
    /// Filled in by [`serve`], which owns the hapx path policy; discovery
    /// knows nothing about logging. Debug builds only, like the recorder.
    #[cfg(debug_assertions)]
    pub trace_root: Option<PathBuf>,
}

impl NativeLspPlan {
    /// Set the trace root of this session (debug builds only).
    #[cfg(debug_assertions)]
    fn with_trace_root(mut self, root: Option<PathBuf>) -> Self {
        self.trace_root = root;
        self
    }
}

/// One `hapx serve lsp --experimental` invocation, before discovery runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeLspRequest {
    /// Explicit `--project-path` values: accurate project roots, not search
    /// entry points. Any number is accepted; the server's scope resolution
    /// validates each one and serves the first (deterministically ordered) in
    /// this batch.
    pub project_paths: Vec<PathBuf>,
    /// Effective working directory; the workspace root when no explicit project
    /// is given.
    pub cwd: PathBuf,
    /// Global `--toolchain` override, if any.
    pub requested_toolchain: Option<String>,
    /// Read, step and tick overrides from the command line.
    pub budgets: NativeBudgets,
    /// `--memory-stats` / `--memory-stats-interval`, already parsed.
    pub memory_stats: MemoryStats,
    /// `--backing-policy` / `--backing-root`, already parsed.
    pub backing_policy: arkts_lsp::text::BackingPolicy,
    /// `--backing-cache-bytes`.
    pub backing_cache_bytes: u64,
    /// `--max-memory-bytes`, the single accounted-cache envelope.
    pub max_memory_bytes: Option<usize>,
    /// Optional per-project analysis cache retention budget.
    pub analysis_cache_bytes: Option<usize>,
    /// `--persistent-index`.
    pub persistent_index: bool,
    /// `--discovery`: how the session discovers the projects it serves.
    ///
    /// `None` means the flag was not written, so the client's initialization
    /// configuration or the built-in default supplies it.
    pub discovery: Option<DiscoveryMode>,
    /// `--scan-depth`: how deep the initial downward scan descends.
    pub scan_depth: Option<usize>,
    /// `--max-projects`: how many automatically discovered projects may load.
    pub max_projects: Option<usize>,
    /// Whether the session echoes its discovery decision on stderr.
    pub verbose: bool,
    /// Global `--lang`, the explicit `.ets` grammar for this session, when named.
    pub language_mode: Option<arkts_lsp::syntax::LanguageMode>,
}

/// Parse `--backing-policy` / `--backing-root` / `--backing-cache-bytes`
///
/// The default is `owned`, and it is the *unwrapped* loader: an invocation
/// that never names a policy behaves byte-for-byte as before. The other
/// modes wrap the provider in the mapped decorator, so every answer is still
/// the same bytes and only the generation's backing changes.
///
/// `immutable-generations` **requires at least one explicit `--backing-root`**.
/// There is no default: hapx's own `surface-index` store holds shard binaries,
/// not the source text a loader reads, so treating it as a default would be a
/// silent no-op (every project file would fall back to owned). A missing root
/// is refused at startup instead. The root is the host's assertion that the
/// tree is published by complete write + atomic rename; the docs beside the
/// option state the residual `SIGBUS` hazard.
///
/// Every root is canonicalized **once here**, before it enters the
/// [`BackingPolicy`](arkts_lsp::text::BackingPolicy), and an unresolvable root
/// is refused. The policy's own mapping check
/// ([`is_immutable_generation`](arkts_lsp::text::BackingPolicy::is_immutable_generation))
/// is a literal prefix comparison over the loader's absolute path keys, so a
/// raw `.`, `..` or symlink spelling stored in the policy would never match a
/// project file — the startup coverage check would pass (it resolved the root)
/// while the session mapped nothing. One canonical
/// spelling, used by both the check and the mapping, is the fix.
///
/// This is the **CLI** boundary and therefore the only place that resolves
/// roots. The library constructor
/// [`BackingPolicy::immutable_generations`](arkts_lsp::text::BackingPolicy::immutable_generations)
/// stores the caller's paths verbatim; its contract is a canonical absolute
/// path and a non-canonical spelling falls back to owned (documented and
/// tested there, ③).
pub fn parse_backing_policy(
    mode: &str,
    roots: &[PathBuf],
    cache_bytes: u64,
) -> Result<(arkts_lsp::text::BackingPolicy, u64)> {
    let policy = match mode {
        "owned" => {
            if !roots.is_empty() {
                bail!(
                    "--backing-root has no effect with --backing-policy=owned; no path is mapped"
                );
            }
            if cache_bytes != 0 {
                bail!(
                    "--backing-cache-bytes has no effect with --backing-policy=owned; no path is mapped"
                );
            }
            arkts_lsp::text::BackingPolicy::owned()
        }
        "immutable-generations" => {
            if roots.is_empty() {
                bail!(
                    "--backing-policy=immutable-generations requires at least one --backing-root; the root is a host-declared immutable generation tree of readable source text, not hapx's shard store"
                );
            }
            arkts_lsp::text::BackingPolicy::immutable_generations(canonicalize_backing_roots(
                roots,
            )?)
        }
        "trusted-files" => {
            if !roots.is_empty() {
                bail!(
                    "--backing-root is only meaningful with --backing-policy=immutable-generations; trusted-files already covers the whole tree"
                );
            }
            arkts_lsp::text::BackingPolicy::trusted_files()
        }
        other => bail!(
            "unknown backing policy {other:?}; expected one of owned, immutable-generations, trusted-files"
        ),
    };
    Ok((policy, cache_bytes))
}

/// Resolve every declared root to its one canonical spelling.
///
/// This is the only place a `--backing-root` is resolved. The policy stores
/// the result and both consumers — [`validate_backing_roots`] and the loader's
/// `is_immutable_generation` prefix check — read it, so they cannot disagree
/// about what "under this root" means (: the check
/// resolved the root while the mapping did not, and a relative or symlinked
/// root silently mapped nothing).
///
/// A root that does not exist, or is not a directory, is refused instead of
/// being stored with a spelling that cannot match the absolute paths the
/// loader reads. Fail-closed is the same rule as the missing-root and
/// non-covering-root refusals.
fn canonicalize_backing_roots(roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    roots
        .iter()
        .map(|root| {
            let resolved = root.canonicalize().with_context(|| {
                format!(
                    "--backing-root {} cannot be resolved to an existing directory; pass the tree that publishes the project's source text (a relative path is resolved against the current directory)",
                    root.display()
                )
            })?;
            if !resolved.is_dir() {
                bail!(
                    "--backing-root {} is not a directory; an immutable generation root is a tree of readable source text",
                    resolved.display()
                );
            }
            Ok(arkts_lsp::text::normalize_path_spelling(resolved))
        })
        .collect()
}

/// Refuse an `immutable-generations` policy whose roots do not cover the
/// project the session will read.
///
/// That mode maps only paths below a declared root, and the session reads the
/// project root's source text. A root beside the project maps **none** of it,
/// and a root below the project maps only that subtree — files outside it stay
/// owned. Either way the coverage is incomplete: the session still advertises
/// `mode=immutable-generations`, but part or all of the project falls back to
/// owned, so the invocation is a partial or complete no-op that looks like a
/// working configuration. That is the same class of silent no-op as an
/// omitted root
/// and it is refused at startup for the same
/// reason: better an error now than counters the user has to interpret later
///
/// "Covers" is the ancestor relation: the project root must be a root itself or
/// a **descendant** of it. A root that is a child of the project root does not
/// cover it — files outside that subtree would still be owned — and neither
/// does a directory beside the project, such as hapx's own shard store. A root
/// above the project (for example the directory that publishes several
/// projects) is legal and is what makes the policy useful.
///
/// The roots are the policy's stored ones, which
/// [`parse_backing_policy`] already canonicalized; the project root was
/// canonicalized by [`build_plan`]. This function does **not** resolve either
/// side again: the check and the loader's mapping must read the same spelling,
/// or a root the check accepts can still map nothing.
///
/// Only the **startup** project root is checked. A workspace a client declares
/// in `initialize` (`workspaceFolders`/`rootUri`) can lie outside every root;
/// its files then take the owned fallback and are counted as
/// `not-an-immutable-generation` rather than failing the session after the
/// handshake.
fn validate_backing_roots(
    policy: &arkts_lsp::text::BackingPolicy,
    project_root: &Path,
) -> Result<()> {
    if !matches!(
        policy.mode(),
        arkts_lsp::text::MappingMode::ImmutableGenerations
    ) {
        return Ok(());
    }
    let project_root_key = arkts_lsp::text::normalize_path_spelling(project_root);
    if policy
        .immutable_roots()
        .iter()
        .any(|root| project_root_key.starts_with(root))
    {
        return Ok(());
    }
    bail!(
        "--backing-root does not cover the project root {}; \
         --backing-policy=immutable-generations needs at least one root that is \
         the project root or one of its ancestors, otherwise the project's text \
         is not covered (a root beside it maps none of it; a root below it maps \
         only that subtree and leaves the rest owned) (roots: {}); pass the \
         project root itself or an ancestor of it, the host-declared tree that \
         publishes the project's source text",
        project_root.display(),
        policy
            .immutable_roots()
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// The session mode `--memory-stats` selects, plus the interval it samples at.
///
/// The CLI stays a thin adapter: `off`, `basic` and `detailed` are the only
/// spellings a **session** may name (`deep` is requested explicitly with the
/// server's `arkts/runtimeStats` request), and an interval without a level is
/// refused rather than silently ignored — a user who passes one means to
/// observe something.
pub fn parse_memory_stats(level: &str, interval: Option<&str>) -> Result<MemoryStats> {
    let level = arkts_lsp::Level::parse_session(level).map_err(|error| anyhow::anyhow!(error))?;
    let interval = match interval {
        None => None,
        Some(text) => Some(parse_duration(text)?),
    };
    match (level, interval) {
        (arkts_lsp::Level::Off, Some(_)) => bail!(
            "--memory-stats-interval has no effect while --memory-stats is off; pass --memory-stats=basic or --memory-stats=detailed, or drop the interval"
        ),
        (arkts_lsp::Level::Off, None) => Ok(MemoryStats::off()),
        (level, Some(interval)) => Ok(MemoryStats::new(level, interval)),
        (level, None) => Ok(MemoryStats::new(
            level,
            arkts_lsp::DEFAULT_MEMORY_STATS_INTERVAL,
        )),
    }
}

/// Parse a sampling interval such as `500ms`, `5s`, `2m` or `1h`.
///
/// Deliberately tiny and exact: the suffixes are the ones the option documents,
/// an unsuffixed number is refused rather than assumed to be seconds, and a
/// zero interval is refused because a sampling loop with no wait is not an
/// interval. A refusal names the accepted spellings.
pub fn parse_duration(text: &str) -> Result<Duration> {
    let trimmed = text.trim();
    let split = trimmed
        .find(|character: char| !character.is_ascii_digit())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "duration {text:?} has no unit; write it as <number>ms, <number>s, <number>m or <number>h (for example 500ms, 5s, 2m)"
            )
        })?;
    let (digits, unit) = trimmed.split_at(split);
    let value: u64 = digits.parse().map_err(|error| {
        anyhow::anyhow!("duration {text:?} does not start with a whole number: {error}")
    })?;
    let multiplier = match unit.trim() {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        other => {
            bail!(
                "duration {text:?} has an unknown unit {other:?}; expected ms, s, m or h (for example 500ms, 5s, 2m)"
            )
        }
    };
    let millis = value
        .checked_mul(multiplier)
        .ok_or_else(|| anyhow::anyhow!("duration {text:?} overflows the millisecond space"))?;
    if millis == 0 {
        bail!("duration {text:?} is zero; a timeout or interval must be a positive wait");
    }
    Ok(Duration::from_millis(millis))
}

/// The discovery seam between the plan and the host.
///
/// The production implementation ([`FilesystemDiscovery`]) reads the
/// filesystem and the hapx toolchain store; hermetic tests supply fixed values
/// and record what the plan asked for, so plan construction can be exercised
/// without touching a user directory.
pub trait NativeDiscovery {
    /// Resolve the workspace root from the first explicit project path or the
    /// working directory.
    ///
    /// The explicit path is used **as given**: `--project-path` names an
    /// accurate project root, it does not seed an upward search. A path that is
    /// not an existing directory is an error here; a directory that is not
    /// itself a project is **not** — the session serves it detached (issue
    /// and `arkts_lsp`'s scope resolution reports a bad explicit root at
    /// `initialize` rather than this seam second-guessing it.
    fn workspace_root(&self, explicit: Option<&Path>, cwd: &Path) -> Result<PathBuf>;

    /// Resolve an optional toolchain selected for `project_root` (never for the
    /// process working directory, which would lose per-project toolchain
    /// selection).
    fn resolve_toolchain(
        &self,
        requested: Option<&str>,
        project_root: &Path,
    ) -> Result<Option<Toolchain>>;

    /// The base cache directory (`<hapx cache>`), before namespacing.
    fn cache_base(&self) -> Result<PathBuf>;
}

/// Build the immutable plan for one experimental session.
///
/// Fails before any stdio transport is opened for: an invalid discovery value
/// (a zero `--max-projects`, or a mode clap could not have parsed), an
/// explicit workspace root that is not an existing directory, an
/// `immutable-generations` root set that does not cover the resolved project
/// root, an invalid explicit
/// toolchain selection or unreadable registration, an explicitly selected SDK
/// without a readable `sdk-pkg.json`, and an unwritable cache directory.
/// Implicit toolchain selection is deferred until shared workspace discovery
/// chooses the project root from the client initialization parameters.
///
/// It does **not** fail for a workspace with no project manifest: that is a
/// legal detached session, and the plan's workspace root is the
/// directory the session anchors at rather than a project it insists on.
pub fn build_plan(
    request: &NativeLspRequest,
    discovery: &dyn NativeDiscovery,
) -> Result<NativeLspPlan> {
    // The discovery policy is validated before anything else, so an invalid
    // value is refused at startup instead of being approximated by a session
    // that would serve something else. The explicit project set rides along in
    // the same value, so the rule for what an explicit project may be lives
    // only in `arkts_lsp`.
    let preferences =
        DiscoveryPreferences::new(request.discovery, request.scan_depth, request.max_projects)
            .map_err(|error| anyhow::anyhow!("{error}"))?;

    let explicit = request.project_paths.first().map(PathBuf::as_path);
    let workspace_root = discovery.workspace_root(explicit, &request.cwd)?;
    let project_root = workspace_root.canonicalize().with_context(|| {
        format!(
            "failed to resolve the workspace root {}; pass an existing directory with --project-path",
            workspace_root.display()
        )
    })?;

    // The backing roots are checked against the root the session will read,
    // before the toolchain or the cache is touched: a policy that cannot map
    // the project is a rejected invocation, not a session whose reports the
    // user has to interpret.
    validate_backing_roots(&request.backing_policy, &project_root)?;

    let cache_base = discovery.cache_base()?;
    let cache_root = project_cache_root(&cache_base, &project_root);
    let resolved = if request.requested_toolchain.is_some() {
        resolve_project_environment(
            discovery,
            request.requested_toolchain.as_deref(),
            &project_root,
            &cache_base,
        )?
    } else {
        ResolvedProjectEnvironment {
            environment: ProjectEnvironment {
                sdk_root: cache_root.join("sdk-unavailable"),
                deveco_root: None,
                cache_root: cache_root.clone(),
            },
            toolchain_name: None,
            sdk: None,
        }
    };
    let toolchain_name = resolved.toolchain_name;
    let toolchain_root = resolved.environment.deveco_root;
    let sdk_root = resolved.environment.sdk_root;
    let sdk = resolved.sdk;

    fs::create_dir_all(&cache_root).with_context(|| {
        format!(
            "failed to create the language server cache directory {}",
            cache_root.display()
        )
    })?;

    // The roots the session uses only when the client advertises no workspace
    // of its own: the explicit project set when the caller named one, and the
    // anchored root otherwise. The server normalizes them, so a repeated or
    // non-canonical spelling is collapsed there, not here.
    let workspace_roots = if request.project_paths.is_empty() {
        vec![project_root.clone()]
    } else {
        request.project_paths.clone()
    };

    Ok(NativeLspPlan {
        memory_stats: request.memory_stats,
        backing_policy: request.backing_policy.clone(),
        backing_cache_bytes: request.backing_cache_bytes,
        max_memory_bytes: request.max_memory_bytes,
        analysis_cache_bytes: request.analysis_cache_bytes,
        persistent_index: request.persistent_index,
        project_root,
        workspace_roots,
        discovery: preferences,
        explicit_projects: request.project_paths.clone(),
        language_mode: request.language_mode,
        toolchain_name,
        toolchain_root,
        sdk_root,
        sdk,
        cache_root,
        cache_base,
        budgets: request.budgets,
        verbose: request.verbose,
        #[cfg(debug_assertions)]
        trace_root: None,
    })
}

struct ResolvedProjectEnvironment {
    environment: ProjectEnvironment,
    toolchain_name: Option<String>,
    sdk: Option<SdkMetadata>,
}

fn project_cache_root(base: &Path, root: &Path) -> PathBuf {
    base.join(CACHE_NAMESPACE)
        .join(project_key(&arkts_lsp::project::scope::canonical_identity(
            root,
        )))
}

fn resolve_project_environment(
    discovery: &dyn NativeDiscovery,
    requested: Option<&str>,
    root: &Path,
    cache_base: &Path,
) -> Result<ResolvedProjectEnvironment> {
    let cache_root = project_cache_root(cache_base, root);
    let toolchain = discovery.resolve_toolchain(requested, root)?;
    let (toolchain_name, deveco_root, sdk_root, sdk) = match toolchain {
        Some(toolchain) => {
            let sdk_root = toolchain.sdk_root()?;
            let sdk = SdkMetadata::read(&sdk_root)?;
            (
                Some(toolchain.name),
                Some(toolchain.root),
                sdk_root,
                Some(sdk),
            )
        }
        None => (None, None, cache_root.join("sdk-unavailable"), None),
    };
    fs::create_dir_all(&cache_root).with_context(|| {
        format!(
            "failed to create the language server cache directory {}",
            cache_root.display()
        )
    })?;
    Ok(ResolvedProjectEnvironment {
        environment: ProjectEnvironment {
            sdk_root,
            deveco_root,
            cache_root,
        },
        toolchain_name,
        sdk,
    })
}

/// A stable, filesystem-safe cache key for one canonical project path.
///
/// The key is the lowercase hex SHA-256 of the canonical path bytes. It is
/// stable for one project and different for two projects, and it never puts
/// the raw absolute path (or any of its components) into the directory layout.
fn project_key(project_root: &Path) -> String {
    let digest = Sha256::digest(project_root.as_os_str().as_encoded_bytes());
    let mut key = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut key, "{byte:02x}").expect("writing to a String cannot fail");
    }
    key
}

/// Resolve the workspace root from the first explicit path, or `cwd`.
///
/// An explicit path is taken as given — `--project-path` is an accurate project
/// root, not a directory to search upward from (the compatibility change issue
///  calls out) — and only a path that is not an existing directory is
/// rejected. A directory that is not itself a project is a legal detached
/// workspace, so it is *not* rejected here; `arkts_lsp::resolve_scope` owns
/// that rule and reports a bad explicit root at `initialize`.
fn resolve_workspace_root(explicit: Option<&Path>, cwd: &Path) -> Result<PathBuf> {
    match explicit {
        Some(path) if !path.is_dir() => bail!(
            "project path {} is not an existing directory; --project-path names an accurate \
             HarmonyOS project root, not a directory to search",
            path.display()
        ),
        Some(path) => Ok(path.to_path_buf()),
        None => Ok(cwd.to_path_buf()),
    }
}

/// Production discovery: the filesystem plus the hapx toolchain store.
#[derive(Debug)]
struct FilesystemDiscovery {
    store: ToolchainStore,
    paths: AppPaths,
}

impl NativeDiscovery for FilesystemDiscovery {
    fn workspace_root(&self, explicit: Option<&Path>, cwd: &Path) -> Result<PathBuf> {
        resolve_workspace_root(explicit, cwd)
    }

    fn resolve_toolchain(
        &self,
        requested: Option<&str>,
        project_root: &Path,
    ) -> Result<Option<Toolchain>> {
        self.store.resolve_available(requested, project_root)
    }

    fn cache_base(&self) -> Result<PathBuf> {
        Ok(self.paths.cache.clone())
    }
}

#[derive(Debug)]
struct NativeProjectEnvironments {
    discovery: FilesystemDiscovery,
    requested_toolchain: Option<String>,
    cache_base: PathBuf,
}

impl ProjectEnvironmentResolver for NativeProjectEnvironments {
    fn resolve(&self, root: &Path) -> Result<ProjectEnvironment, String> {
        resolve_project_environment(
            &self.discovery,
            self.requested_toolchain.as_deref(),
            root,
            &self.cache_base,
        )
        .map(|resolved| resolved.environment)
        .map_err(|error| format!("{error:#}"))
    }
}

/// Run `hapx serve lsp --experimental` end to end.
///
/// The plan is built first, so a rejected invocation — including an invalid
/// `--discovery`/`--scan-depth`/`--max-projects` — returns a non-zero status
/// before stdout carries a byte. The one-line [`startup_summary`] always goes
/// to stderr — never stdout, which belongs to the protocol frames — and
/// `--verbose` adds the resolved workspace roots and cache path; the session
/// itself prints its own discovery decision from `initialize` on.
pub(crate) fn serve(args: &LspArgs, context: &Context) -> Result<()> {
    let paths = AppPaths::discover()?;
    let (backing_policy, backing_cache_bytes) = parse_backing_policy(
        &args.backing_policy,
        &args.backing_roots,
        args.backing_cache_bytes,
    )?;
    // The trace root is hapx's own path policy, so it is resolved here, before
    // `paths` moves into the discovery seam, and never guessed by the server.
    #[cfg(debug_assertions)]
    let trace_root = crate::lsp::trace::trace_root(&paths, args);
    let store = ToolchainStore::open()?;
    let discovery = FilesystemDiscovery { store, paths };
    // `--verbose` keeps its existing meaning — it controls the
    // detail of what an already-enabled session prints. Here that detail is the
    // log channel, and the choice is exclusive: a verbose session writes the
    // summary and the structured document to stderr (two lines per interval)
    // and sends the client **no summary** `window/logMessage` — the session's
    // own dispatch warnings still travel on that channel; a non-verbose session
    // sends the summary to the client's log instead ( records this in
    // the metrics document's §5). It never enables a level and never deepens a
    // read.
    let memory_stats =
        parse_memory_stats(&args.memory_stats, args.memory_stats_interval.as_deref())?.with_log(
            if context.verbose {
                arkts_lsp::MemoryLog::Jsonl
            } else {
                arkts_lsp::MemoryLog::Protocol
            },
        );
    // `--discovery` is a typed clap value now, so an unknown
    // spelling is a command-line parse error before this function runs, and a
    // value left unset stays `None` for the client's initialization
    // configuration to fill at `initialize`.
    let request = NativeLspRequest {
        project_paths: args.project_paths.clone(),
        cwd: context.cwd.clone(),
        requested_toolchain: crate::toolchain::global_selection(
            context.requested_toolchain.as_deref(),
        ),
        budgets: NativeBudgets::from_args(args),
        memory_stats,
        backing_policy,
        backing_cache_bytes,
        max_memory_bytes: args.max_memory_bytes,
        analysis_cache_bytes: args.analysis_cache_bytes,
        persistent_index: args.persistent_index,
        discovery: args.discovery,
        scan_depth: args.scan_depth,
        max_projects: args.max_projects,
        verbose: context.verbose,
        language_mode: context.language_mode,
    };
    let plan = build_plan(&request, &discovery)?;
    #[cfg(debug_assertions)]
    let plan = plan.with_trace_root(trace_root);

    anstream::eprintln!("{}", startup_summary(&plan));
    if context.verbose {
        anstream::eprintln!("{:>10} native arkts-lsp (experimental)", "Running");
        anstream::eprintln!("{:>10} project {}", "Detail", plan.project_root.display());
        anstream::eprintln!(
            "{:>10} workspaces {}",
            "Detail",
            plan.workspace_roots
                .iter()
                .map(|root| root.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        anstream::eprintln!("{:>10} sdk {}", "Detail", plan.sdk_root.display());
        anstream::eprintln!("{:>10} cache {}", "Detail", plan.cache_root.display());
    }

    let resolver = Arc::new(NativeProjectEnvironments {
        discovery,
        requested_toolchain: request.requested_toolchain,
        cache_base: plan.cache_base.clone(),
    });
    run_plan(plan, resolver)
}

/// Resolve the native session configuration for one shared-host connection.
///
/// The shared host receives its workspace from `initialize`, so the native
/// plan is built at that point with the connection's first workspace root as
/// the anchor. Toolchain discovery, cache namespacing and the per-project
/// environment resolver are the same owner the single-connection
/// `hapx serve lsp --experimental` path uses; this adapter adds no second
/// configuration parser.
///
/// A connection with no workspace root never loads a project, so the caller
/// passes a harmless anchor (the user data directory) rather than the host's
/// working directory. The returned configuration is still a valid detached
/// session because the shared host is given the same empty root list.
pub(crate) fn host_session_config(
    root: &Path,
    paths: AppPaths,
    requested_toolchain: Option<String>,
    verbose: bool,
    max_memory_bytes: Option<usize>,
    language_mode: Option<arkts_lsp::syntax::LanguageMode>,
) -> Result<arkts_lsp::ServerConfig> {
    let store = ToolchainStore::open()?;
    let discovery = FilesystemDiscovery { store, paths };
    let request = NativeLspRequest {
        project_paths: Vec::new(),
        cwd: root.to_path_buf(),
        requested_toolchain,
        budgets: NativeBudgets::default(),
        memory_stats: MemoryStats::default(),
        backing_policy: arkts_lsp::text::BackingPolicy::default(),
        backing_cache_bytes: 0,
        max_memory_bytes,
        analysis_cache_bytes: None,
        persistent_index: false,
        discovery: None,
        scan_depth: None,
        max_projects: None,
        verbose,
        language_mode,
    };
    let plan = build_plan(&request, &discovery)?;
    let resolver = Arc::new(NativeProjectEnvironments {
        discovery,
        requested_toolchain: request.requested_toolchain,
        cache_base: plan.cache_base.clone(),
    });
    Ok(server_config(&plan).with_project_environment_resolver(resolver))
}

/// The startup summary `hapx serve lsp --experimental` writes to stderr once
/// the plan is built and before the session starts.
///
/// One line of `|`-separated `key=value` fields, in a stable order, so both a
/// user and a test can search for one token at a time:
///
/// ```text
/// hapx-lsp startup | backend=native-experimental | hapx-version=<hapx version> | arkts-lsp-version=<crate>+<build id> | build-id=<build id> | memory-stats=<off|basic|detailed> | memory-stats-interval=<ms>ms | memory-stats-log=<protocol|jsonl> | project-root=<canonical root> | toolchain=<name> | toolchain-root=<root> | sdk-root=<root> | sdk-api-version=<api|unknown> | sdk-display-name=<display|unknown> | sdk-identity=<identity>
/// ```
///
/// `arkts-lsp-version` is exactly the `serverInfo.version` the same session
/// answers `initialize` with, so a pasted log identifies the running build
/// unambiguously; the project, toolchain and SDK fields identify the
/// environment it selected. Nothing on this line is written to stdout.
fn startup_summary(plan: &NativeLspPlan) -> String {
    let pending = "pending-initialize";

    format!(
        "hapx-lsp startup | backend=native-experimental | hapx-version={} | arkts-lsp-version={} | build-id={} | max-memory-bytes={} | memory-stats={} | memory-stats-interval={}ms | memory-stats-log={} | backing-policy={} | backing-cache-bytes={} | persistent-index={} | project-root={} | toolchain={} | toolchain-root={} | sdk-root={} | sdk-api-version={} | sdk-display-name={} | sdk-identity={}",
        env!("CARGO_PKG_VERSION"),
        arkts_lsp::build_version(),
        arkts_lsp::build_id(),
        plan.max_memory_bytes
            .unwrap_or(arkts_lsp::DEFAULT_LSP_MEMORY_BYTES),
        plan.memory_stats.level().name(),
        plan.memory_stats.interval().as_millis(),
        plan.memory_stats.log().name(),
        plan.backing_policy.mode().name(),
        plan.backing_cache_bytes,
        if plan.persistent_index { "on" } else { "off" },
        plan.project_root.display(),
        plan.toolchain_name.as_deref().unwrap_or(pending),
        plan.toolchain_root
            .as_ref()
            .map(|root| root.display().to_string())
            .unwrap_or_else(|| pending.to_owned()),
        if plan.toolchain_name.is_none() {
            pending.to_owned()
        } else {
            plan.sdk_root.display().to_string()
        },
        plan.sdk
            .as_ref()
            .and_then(|sdk| sdk.api_version.as_deref())
            .unwrap_or(UNKNOWN),
        plan.sdk
            .as_ref()
            .and_then(|sdk| sdk.display_name.as_deref())
            .unwrap_or(UNKNOWN),
        plan.sdk
            .as_ref()
            .map(|sdk| sdk.identity.as_str())
            .unwrap_or(pending),
    )
}

/// Execute an already-validated plan.
///
/// The native server's own error is returned unchanged, so it becomes hapx's
/// non-zero exit status and its diagnosis stays intact on stderr.
pub(crate) fn run_plan(
    plan: NativeLspPlan,
    resolver: Arc<dyn ProjectEnvironmentResolver>,
) -> Result<()> {
    arkts_lsp::run_stdio(server_config(&plan).with_project_environment_resolver(resolver))
}

/// The server configuration for one plan.
///
/// The discovered toolchain root is passed on as the DevEco root: it is the
/// directory holding `tools/` and `plugins/`, which is where the
/// configuration-schema adapter reads its verified schemas from. The adapter
/// names those paths itself and never searches for a root, so this is the only
/// place an explicitly selected root enters the initial configuration. The
/// project environment resolver replaces these paths after shared discovery
/// selects a project. `sdk_root` is a separate tree, never a schema root.
///
/// The read, step and tick overrides are applied only when the command line
/// actually carried one, so the unchanged invocation keeps answering with the
/// library's own defaults (`LoadBudget::default()`,
/// `DEFAULT_BUILD_STEPS_PER_MESSAGE`, `DEFAULT_BUILD_TICK_MS`) instead of a
/// second copy of them declared here.
///
/// The discovery values the command line supplied are forwarded as preferences
/// together with the explicit project set and the roots the
/// session falls back to when the client advertises no workspace of its own.
/// The session merges the client's initialization configuration underneath
/// them and decides which project it serves; this adapter does not resolve the
/// policy to defaults early, or a client value would have nothing left to fill.
pub(crate) fn server_config(plan: &NativeLspPlan) -> arkts_lsp::ServerConfig {
    let mut config = arkts_lsp::ServerConfig::new(
        plan.project_root.clone(),
        plan.sdk_root.clone(),
        plan.cache_root.clone(),
    )
    .with_deveco_root(plan.toolchain_root.clone())
    .with_discovery_preferences(plan.discovery.clone())
    .with_explicit_projects(plan.explicit_projects.clone())
    .with_workspace_roots(plan.workspace_roots.clone())
    .with_language_mode(plan.language_mode)
    .with_verbose(plan.verbose)
    .with_memory_stats(plan.memory_stats)
    .with_backing_policy(plan.backing_policy.clone())
    .with_backing_cache_bytes(plan.backing_cache_bytes)
    .with_analysis_cache_bytes(plan.analysis_cache_bytes)
    .with_persistent_index(plan.persistent_index)
    // The platform's own process readings: the OS and allocator calls belong to
    // this binary, and the session's documents carry them with the process
    // scope.
    .with_process_reader(std::sync::Arc::new(
        crate::lsp::process_memory::PlatformProcessReader,
    ));
    if let Some(bytes) = plan.max_memory_bytes {
        config = config.with_max_memory_bytes(bytes);
    }
    let budgets = plan.budgets;
    if budgets.max_files.is_some() || budgets.max_dirs.is_some() || budgets.max_rounds.is_some() {
        let defaults = LoadBudget::default();
        config = config.with_load_budget(LoadBudget {
            max_files: budgets.max_files.unwrap_or(defaults.max_files),
            max_dirs: budgets.max_dirs.unwrap_or(defaults.max_dirs),
            max_rounds: budgets.max_rounds.unwrap_or(defaults.max_rounds),
            ..defaults
        });
    }
    if budgets.batch_files.is_some() || budgets.build_steps.is_some() {
        let defaults = BatchBudget::default();
        config = config.with_step_budget(
            BatchBudget {
                files: budgets.batch_files.unwrap_or(defaults.files),
                ..defaults
            },
            budgets
                .build_steps
                .unwrap_or(arkts_lsp::config::DEFAULT_BUILD_STEPS_PER_MESSAGE),
        );
    }
    if let Some(millis) = budgets.build_tick_ms {
        config = config.with_build_tick(std::time::Duration::from_millis(millis));
    }
    // The recorder itself is compiled out of a release build, so neither the
    // option nor the field exists there.
    #[cfg(debug_assertions)]
    let config = config.with_trace_root(plan.trace_root.clone());
    config
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        fs,
        path::{Path, PathBuf},
    };

    use super::*;
    use clap::Parser as _;

    /// A [`Toolchain`] whose `root` is `root`; call [`write_sdk`] to make it a
    /// valid SDK tree.
    fn fake_toolchain(root: &Path, name: &str) -> Toolchain {
        Toolchain {
            kind: "ide".to_owned(),
            main: "1.0".to_owned(),
            name: name.to_owned(),
            root: root.to_path_buf(),
            sdk: "6.0".to_owned(),
            status: "ok".to_owned(),
        }
    }

    /// Lay down `<root>/sdk/default/sdk-pkg.json`, the identity file a plan
    /// requires before it will start the native server. It declares the fields
    /// a real installed SDK declares, so the plan's SDK metadata and the
    /// startup summary are exercised with a faithful shape.
    fn write_sdk(toolchain_root: &Path) {
        let sdk = toolchain_root.join("sdk/default");
        fs::create_dir_all(&sdk).unwrap();
        fs::write(
            sdk.join("sdk-pkg.json"),
            r#"{ "data": { "version": "6.0.0.1", "apiVersion": "6.0", "displayName": "Hermetic 6.0.0", "platformVersion": "6.0.0" } }"#,
        )
        .unwrap();
    }

    /// A Hermetic discovery: fixed answers, plus call records so a test can
    /// prove the plan did (or did not) consult a seam.
    #[derive(Default)]
    struct FakeDiscovery {
        project_root: Option<PathBuf>,
        project_error: Option<String>,
        toolchain: Option<Toolchain>,
        toolchain_error: Option<String>,
        cache_base: Option<PathBuf>,
        cache_error: Option<String>,
        project_calls: Cell<usize>,
        toolchain_roots: RefCell<Vec<PathBuf>>,
    }

    impl NativeDiscovery for FakeDiscovery {
        fn workspace_root(&self, explicit: Option<&Path>, cwd: &Path) -> Result<PathBuf> {
            self.project_calls.set(self.project_calls.get() + 1);
            assert!(
                explicit.is_some() || cwd.is_absolute(),
                "the plan always forwards an absolute working directory"
            );
            match (&self.project_root, &self.project_error) {
                (Some(root), _) => Ok(root.clone()),
                (None, Some(error)) => Err(anyhow::anyhow!(error.clone())),
                (None, None) => panic!("FakeDiscovery has no workspace-root answer"),
            }
        }

        fn resolve_toolchain(
            &self,
            _requested: Option<&str>,
            project_root: &Path,
        ) -> Result<Option<Toolchain>> {
            self.toolchain_roots
                .borrow_mut()
                .push(project_root.to_path_buf());
            match (&self.toolchain, &self.toolchain_error) {
                (Some(toolchain), _) => Ok(Some(toolchain.clone())),
                (None, Some(error)) => Err(anyhow::anyhow!(error.clone())),
                (None, None) => Ok(None),
            }
        }

        fn cache_base(&self) -> Result<PathBuf> {
            match (&self.cache_base, &self.cache_error) {
                (Some(base), _) => Ok(base.clone()),
                (None, Some(error)) => Err(anyhow::anyhow!(error.clone())),
                (None, None) => panic!("FakeDiscovery has no cache answer"),
            }
        }
    }

    fn request(project_paths: Vec<PathBuf>, cwd: &Path) -> NativeLspRequest {
        NativeLspRequest {
            project_paths,
            cwd: cwd.to_path_buf(),
            requested_toolchain: None,
            budgets: NativeBudgets::default(),
            memory_stats: MemoryStats::off(),
            backing_policy: arkts_lsp::text::BackingPolicy::owned(),
            backing_cache_bytes: 0,
            max_memory_bytes: None,
            analysis_cache_bytes: None,
            persistent_index: false,
            discovery: None,
            scan_depth: None,
            max_projects: None,
            verbose: false,
            language_mode: None,
        }
    }

    fn explicit_sdk_request(project_paths: Vec<PathBuf>, cwd: &Path) -> NativeLspRequest {
        NativeLspRequest {
            requested_toolchain: Some("api-6.0".to_owned()),
            ..request(project_paths, cwd)
        }
    }

    #[test]
    fn implicit_sdk_resolution_uses_the_selected_root_after_initialize() {
        let startup = tempfile::tempdir().unwrap();
        let selected = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let toolchain = tempfile::tempdir().unwrap();
        write_sdk(toolchain.path());
        let discovery = FakeDiscovery {
            project_root: Some(startup.path().to_path_buf()),
            toolchain: Some(fake_toolchain(toolchain.path(), "api-6.0")),
            cache_base: Some(cache.path().to_path_buf()),
            ..FakeDiscovery::default()
        };
        let plan = build_plan(&request(Vec::new(), startup.path()), &discovery).unwrap();
        assert!(discovery.toolchain_roots.borrow().is_empty());
        assert!(plan.sdk.is_none());
        let resolved =
            resolve_project_environment(&discovery, None, selected.path(), cache.path()).unwrap();
        assert_eq!(
            discovery.toolchain_roots.borrow().as_slice(),
            [selected.path()]
        );
        assert_eq!(
            resolved.environment.sdk_root,
            toolchain.path().join("sdk/default")
        );
        assert_ne!(resolved.environment.cache_root, plan.cache_root);
    }

    #[test]
    fn a_workspace_without_an_sdk_builds_an_honest_detached_plan() {
        let workspace = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let discovery = FakeDiscovery {
            project_root: Some(workspace.path().to_path_buf()),
            cache_base: Some(cache.path().to_path_buf()),
            ..FakeDiscovery::default()
        };
        let plan = build_plan(&request(Vec::new(), workspace.path()), &discovery).unwrap();
        assert!(plan.toolchain_name.is_none());
        assert!(plan.toolchain_root.is_none());
        assert!(plan.sdk.is_none());
        assert!(!plan.sdk_root.exists(), "an absent SDK is never installed");
        let config = server_config(&plan);
        assert!(config.deveco_root().is_none());
        assert_eq!(config.sdk_root, plan.sdk_root);
        let summary = startup_summary(&plan);
        assert!(
            summary.contains("toolchain=pending-initialize"),
            "{summary}"
        );
        assert!(
            summary.contains("sdk-identity=pending-initialize"),
            "{summary}"
        );

        use arkts_lsp_test_support::protocol::{
            did_open, notify, receive_response, request as protocol_request, shutdown_session,
            spawn_server_with_io, uri_of,
        };
        let (client, thread) = spawn_server_with_io(
            config,
            std::sync::Arc::new(arkts_lsp::base_db::MemLoaderIo::new()),
        );
        client
            .sender
            .send(protocol_request(
                1,
                "initialize",
                serde_json::json!({
                    "capabilities": {},
                    "workspaceFolders": [{"uri": uri_of(workspace.path()), "name": "loose"}]
                }),
            ))
            .unwrap();
        let response = receive_response(&client, 1).response_result.unwrap();
        assert!(response.get("capabilities").is_some());
        client
            .sender
            .send(notify("initialized", serde_json::json!({})))
            .unwrap();
        let file = workspace.path().join("loose.ets");
        client
            .sender
            .send(did_open(uri_of(&file).as_str(), 1, "const local = 1;"))
            .unwrap();
        client
            .sender
            .send(protocol_request(
                2,
                "textDocument/documentSymbol",
                serde_json::json!({
                    "textDocument": {"uri": uri_of(&file)}
                }),
            ))
            .unwrap();
        let symbols = receive_response(&client, 2).response_result.unwrap();
        assert!(
            symbols
                .as_array()
                .is_some_and(|symbols| !symbols.is_empty()),
            "{symbols}"
        );
        shutdown_session(&client);
        thread.join().unwrap().unwrap();
    }

    #[test]
    fn explicit_override_resolves_the_toolchain_for_the_startup_project() {
        let toolchain_root = tempfile::tempdir().unwrap();
        write_sdk(toolchain_root.path());
        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();

        let discovery = FakeDiscovery {
            project_root: Some(project.path().to_path_buf()),
            toolchain: Some(fake_toolchain(toolchain_root.path(), "api-6.0")),
            cache_base: Some(cache.path().to_path_buf()),
            ..FakeDiscovery::default()
        };
        let plan = build_plan(
            &explicit_sdk_request(vec![project.path().to_path_buf()], cache.path()),
            &discovery,
        )
        .unwrap();

        assert_eq!(
            plan.project_root,
            project.path().canonicalize().unwrap(),
            "the plan canonicalizes the project root once"
        );
        assert_eq!(
            plan.sdk_root,
            toolchain_root.path().join("sdk/default"),
            "the SDK is the selected toolchain's platform directory"
        );
        assert_eq!(
            discovery.toolchain_roots.borrow().as_slice(),
            [project.path().canonicalize().unwrap()],
            "the toolchain is resolved for the project root, not the process cwd"
        );
        assert!(plan.cache_root.is_dir());
    }

    #[test]
    fn plan_discovers_the_project_from_the_working_directory_when_no_path_is_given() {
        let toolchain_root = tempfile::tempdir().unwrap();
        write_sdk(toolchain_root.path());
        let cwd = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();

        let discovery = FakeDiscovery {
            project_root: Some(project.path().to_path_buf()),
            toolchain: Some(fake_toolchain(toolchain_root.path(), "api-6.0")),
            cache_base: Some(cache.path().to_path_buf()),
            ..FakeDiscovery::default()
        };
        let plan = build_plan(&request(Vec::new(), cwd.path()), &discovery).unwrap();

        assert_eq!(plan.project_root, project.path().canonicalize().unwrap());
        assert_eq!(discovery.project_calls.get(), 1);
    }

    /// Several explicit project roots are accepted: the plan hands the whole
    /// set to the discovery policy, and the first is the workspace root this
    /// plan anchors at. Nothing is rejected before discovery
    /// because of a count.
    #[test]
    fn plan_accepts_several_explicit_projects_and_hands_them_to_the_policy() {
        let toolchain_root = tempfile::tempdir().unwrap();
        write_sdk(toolchain_root.path());
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();

        let discovery = FakeDiscovery {
            project_root: Some(first.path().to_path_buf()),
            toolchain: Some(fake_toolchain(toolchain_root.path(), "api-6.0")),
            cache_base: Some(cache.path().to_path_buf()),
            ..FakeDiscovery::default()
        };
        let plan = build_plan(
            &request(
                vec![first.path().to_path_buf(), second.path().to_path_buf()],
                cache.path(),
            ),
            &discovery,
        )
        .unwrap();

        assert_eq!(
            plan.explicit_projects,
            [first.path().to_path_buf(), second.path().to_path_buf()],
            "every explicit path reaches the discovery policy, in order"
        );
        assert_eq!(
            plan.workspace_roots,
            [first.path().to_path_buf(), second.path().to_path_buf()],
            "the client-less fallback roots are the explicit set"
        );
        assert_eq!(discovery.project_calls.get(), 1);
    }

    /// An invalid policy is refused before any discovery or stdio, so a budget
    /// of zero can never run as "no project found".
    #[test]
    fn plan_refuses_an_invalid_discovery_budget_before_discovery() {
        let discovery = FakeDiscovery::default();
        let mut request = request(Vec::new(), Path::new("/workspace"));
        request.max_projects = Some(0);
        let error = build_plan(&request, &discovery).unwrap_err().to_string();

        assert!(error.contains("max-projects must be at least 1"), "{error}");
        assert_eq!(
            discovery.project_calls.get(),
            0,
            "an invalid policy is refused before any discovery or stdio"
        );
    }

    /// The mode and both budgets the caller chose are the ones the session
    /// runs under: the plan is a verbatim carrier, not a re-defaulter.
    #[test]
    fn plan_carries_the_discovery_mode_and_budgets() {
        let toolchain_root = tempfile::tempdir().unwrap();
        write_sdk(toolchain_root.path());
        let workspace = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let discovery = FakeDiscovery {
            project_root: Some(workspace.path().to_path_buf()),
            toolchain: Some(fake_toolchain(toolchain_root.path(), "api-6.0")),
            cache_base: Some(cache.path().to_path_buf()),
            ..FakeDiscovery::default()
        };

        let mut request = request(Vec::new(), workspace.path());
        request.discovery = Some(DiscoveryMode::Explicit);
        request.scan_depth = Some(0);
        request.max_projects = Some(3);
        request.verbose = true;
        let plan = build_plan(&request, &discovery).unwrap();

        assert_eq!(plan.discovery.mode(), Some(DiscoveryMode::Explicit));
        assert_eq!(plan.discovery.scan_depth(), Some(0));
        assert_eq!(plan.discovery.max_projects(), Some(3));
        assert!(plan.verbose, "--verbose reaches the server's own log");
        assert!(
            plan.explicit_projects.is_empty(),
            "`--discovery=explicit` with no --project-path is a detached session, not an error"
        );
    }

    #[test]
    fn plan_propagates_a_missing_project_error() {
        let discovery = FakeDiscovery {
            project_error: Some("not in a valid HarmonyOS project".to_owned()),
            ..FakeDiscovery::default()
        };
        #[cfg(unix)]
        let cwd = Path::new("/nowhere");
        #[cfg(windows)]
        let cwd = Path::new(r"C:\nowhere");
        let error = build_plan(&request(Vec::new(), cwd), &discovery)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("not in a valid HarmonyOS project"),
            "{error}"
        );
    }

    #[test]
    fn plan_reports_a_missing_sdk_with_the_toolchain_name_and_path() {
        let toolchain_root = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let discovery = FakeDiscovery {
            project_root: Some(project.path().to_path_buf()),
            toolchain: Some(fake_toolchain(toolchain_root.path(), "api-6.0")),
            cache_base: Some(cache.path().to_path_buf()),
            ..FakeDiscovery::default()
        };
        let error = build_plan(&explicit_sdk_request(Vec::new(), cache.path()), &discovery)
            .unwrap_err()
            .to_string();

        assert!(error.contains("api-6.0"), "{error}");
        assert!(error.replace('\\', "/").contains("sdk/default"), "{error}");
        assert!(error.contains("reinstall DevEco Studio"), "{error}");
    }

    #[test]
    fn plan_reports_an_sdk_without_its_identity_file() {
        let toolchain_root = tempfile::tempdir().unwrap();
        fs::create_dir_all(toolchain_root.path().join("sdk/default")).unwrap();
        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let discovery = FakeDiscovery {
            project_root: Some(project.path().to_path_buf()),
            toolchain: Some(fake_toolchain(toolchain_root.path(), "api-6.0")),
            cache_base: Some(cache.path().to_path_buf()),
            ..FakeDiscovery::default()
        };
        let error = build_plan(&explicit_sdk_request(Vec::new(), cache.path()), &discovery)
            .unwrap_err()
            .to_string();

        assert!(error.contains("api-6.0"), "{error}");
        assert!(error.contains("sdk-pkg.json"), "{error}");
        assert!(error.contains("incomplete"), "{error}");
    }

    #[test]
    fn cache_roots_are_isolated_and_hide_the_project_path() {
        let toolchain_root = tempfile::tempdir().unwrap();
        write_sdk(toolchain_root.path());
        let cache = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();

        let mut discovery = FakeDiscovery {
            toolchain: Some(fake_toolchain(toolchain_root.path(), "api-6.0")),
            cache_base: Some(cache.path().to_path_buf()),
            ..FakeDiscovery::default()
        };

        discovery.project_root = Some(first.path().to_path_buf());
        let first_plan = build_plan(&request(Vec::new(), cache.path()), &discovery).unwrap();
        discovery.project_root = Some(second.path().to_path_buf());
        let second_plan = build_plan(&request(Vec::new(), cache.path()), &discovery).unwrap();

        assert_ne!(
            first_plan.cache_root, second_plan.cache_root,
            "different projects must not share a cache directory"
        );
        assert!(
            first_plan
                .cache_root
                .starts_with(cache.path().join("arkts-lsp")),
            "the cache lives under the hapx cache namespace"
        );
        let key = first_plan
            .cache_root
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(key.len(), 64, "the key is a full SHA-256 digest: {key}");
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()), "{key}");
        assert!(
            !first_plan
                .cache_root
                .to_string_lossy()
                .contains(first.path().file_name().unwrap().to_str().unwrap()),
            "no raw path component may appear in the cache layout"
        );

        // The same project resolves to the same key on a second plan.
        discovery.project_root = Some(first.path().to_path_buf());
        let repeated = build_plan(&request(Vec::new(), cache.path()), &discovery).unwrap();
        assert_eq!(repeated.cache_root, first_plan.cache_root);
    }

    #[test]
    fn plan_reports_a_cache_directory_it_cannot_create() {
        let toolchain_root = tempfile::tempdir().unwrap();
        write_sdk(toolchain_root.path());
        let project = tempfile::tempdir().unwrap();
        let cache_parent = tempfile::tempdir().unwrap();
        let cache_file = cache_parent.path().join("cache");
        fs::write(&cache_file, "not a directory").unwrap();

        let discovery = FakeDiscovery {
            project_root: Some(project.path().to_path_buf()),
            toolchain: Some(fake_toolchain(toolchain_root.path(), "api-6.0")),
            cache_base: Some(cache_file.clone()),
            ..FakeDiscovery::default()
        };
        let error = build_plan(&request(Vec::new(), project.path()), &discovery)
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("cache directory"),
            "the error must name the cache step: {error}"
        );
        assert!(
            error.contains(&cache_file.display().to_string()),
            "the error must include the checked path: {error}"
        );
    }

    #[test]
    fn production_discovery_rejects_a_missing_explicit_path() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        let error = resolve_workspace_root(Some(&missing), directory.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("not an existing directory"), "{error}");
        assert!(error.contains("missing"), "{error}");
    }

    /// A directory that is not a project is a legal workspace root (issue
    /// the native server serves it **detached**, so this seam returns it
    /// unchanged rather than searching upward or refusing the run.
    #[test]
    fn production_discovery_takes_a_plain_directory_as_the_workspace_root() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_workspace_root(Some(directory.path()), directory.path()).unwrap(),
            directory.path(),
            "an explicit non-project directory is a detached workspace, not an error"
        );
        assert_eq!(
            resolve_workspace_root(None, directory.path()).unwrap(),
            directory.path(),
            "the working directory is the workspace root when no path is given"
        );
    }

    /// `--project-path` names the project itself: a subdirectory is used **as
    /// given**, never searched upward from — the compatibility change issue
    ///  calls out. The working directory is likewise taken as given; the
    /// server's discovery policy, not this seam, decides what is a project.
    #[test]
    fn production_discovery_uses_a_path_as_given() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("app");
        let nested = project.join("entry/src/main/ets");
        fs::create_dir_all(&nested).unwrap();
        fs::write(project.join("build-profile.json5"), "{ modules: [] }").unwrap();

        assert_eq!(
            resolve_workspace_root(Some(&nested), directory.path()).unwrap(),
            nested,
            "an explicit path is not a search entry point"
        );
        assert_eq!(
            resolve_workspace_root(None, &nested).unwrap(),
            nested,
            "the working directory is the workspace root when no path is given"
        );
    }

    /// A plan carries the toolchain and SDK identity the startup summary needs,
    /// so the summary is a pure projection of the validated plan.
    fn plan_with_sdk() -> (tempfile::TempDir, tempfile::TempDir, NativeLspPlan) {
        plan_with_budgets(NativeBudgets::default())
    }

    /// A plan for a hermetic SDK tree with the given CLI budget overrides.
    fn plan_with_budgets(
        budgets: NativeBudgets,
    ) -> (tempfile::TempDir, tempfile::TempDir, NativeLspPlan) {
        let toolchain_root = tempfile::tempdir().unwrap();
        write_sdk(toolchain_root.path());
        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let discovery = FakeDiscovery {
            project_root: Some(project.path().to_path_buf()),
            toolchain: Some(fake_toolchain(toolchain_root.path(), "api-6.0")),
            cache_base: Some(cache.path().to_path_buf()),
            ..FakeDiscovery::default()
        };
        let request = NativeLspRequest {
            budgets,
            ..explicit_sdk_request(Vec::new(), cache.path())
        };
        let plan = build_plan(&request, &discovery).unwrap();
        (toolchain_root, project, plan)
    }

    /// `hapx serve lsp` as clap sees it, flattened so a test parses an argument
    /// vector exactly the way the real command does — including the
    /// cross-option rules (`requires`) that a hand-built `LspArgs` literal
    /// would bypass.
    #[derive(clap::Parser, Debug)]
    struct LspCli {
        #[command(flatten)]
        lsp: LspArgs,
    }

    /// Parse `argv` after the program name, as `hapx serve lsp` would.
    fn parse_lsp(argv: &[&str]) -> Result<LspArgs, clap::Error> {
        LspCli::try_parse_from(std::iter::once("hapx-serve-lsp").chain(argv.iter().copied()))
            .map(|cli| cli.lsp)
    }

    #[test]
    fn plan_records_the_toolchain_and_sdk_identity() {
        let (toolchain_root, _project, plan) = plan_with_sdk();

        assert_eq!(plan.toolchain_name.as_deref(), Some("api-6.0"));
        assert_eq!(plan.toolchain_root.as_deref(), Some(toolchain_root.path()));
        assert_eq!(
            plan.sdk.as_ref().unwrap().api_version.as_deref(),
            Some("6.0")
        );
        assert_eq!(
            plan.sdk.as_ref().unwrap().display_name.as_deref(),
            Some("Hermetic 6.0.0")
        );
        assert_eq!(plan.sdk.as_ref().unwrap().identity, "6.0.0.1");
    }

    #[test]
    fn sdk_identity_falls_back_through_the_version_fields() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SDK_IDENTITY_FILE);
        let read = |json: &str| {
            fs::write(&path, json).unwrap();
            SdkMetadata::read(directory.path()).unwrap().identity
        };

        assert_eq!(
            read(
                r#"{"data":{"version":"26.0.0.23","platformVersion":"26.0.0","apiVersion":"26"}}"#
            ),
            "26.0.0.23"
        );
        assert_eq!(
            read(r#"{"data":{"platformVersion":"26.0.0","apiVersion":"26"}}"#),
            "26.0.0"
        );
        assert_eq!(read(r#"{"data":{"apiVersion":"26"}}"#), "26");
        assert_eq!(read(r#"{"data":{}}"#), UNKNOWN);
    }

    #[test]
    fn sdk_metadata_ignores_blank_and_non_string_fields() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join(SDK_IDENTITY_FILE),
            r#"{"data":{"apiVersion":26,"displayName":"  ","version":" 7.0 "}}"#,
        )
        .unwrap();

        let metadata = SdkMetadata::read(directory.path()).unwrap();
        assert_eq!(
            metadata.api_version, None,
            "a non-string apiVersion is treated as absent"
        );
        assert_eq!(
            metadata.display_name, None,
            "a blank display name is absent"
        );
        assert_eq!(metadata.identity, "7.0", "the identity is trimmed");
    }

    #[test]
    fn plan_reports_an_sdk_identity_file_that_is_not_json() {
        let toolchain_root = tempfile::tempdir().unwrap();
        let sdk = toolchain_root.path().join("sdk/default");
        fs::create_dir_all(&sdk).unwrap();
        fs::write(sdk.join(SDK_IDENTITY_FILE), "not json").unwrap();
        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let discovery = FakeDiscovery {
            project_root: Some(project.path().to_path_buf()),
            toolchain: Some(fake_toolchain(toolchain_root.path(), "api-6.0")),
            cache_base: Some(cache.path().to_path_buf()),
            ..FakeDiscovery::default()
        };

        let error = build_plan(&explicit_sdk_request(Vec::new(), cache.path()), &discovery)
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid JSON"), "{error}");
        assert!(error.contains(SDK_IDENTITY_FILE), "{error}");
    }

    #[test]
    fn the_startup_summary_is_one_line_that_identifies_the_whole_session() {
        let (toolchain_root, _project, plan) = plan_with_sdk();
        let summary = startup_summary(&plan);

        assert!(!summary.contains('\n'), "one line: {summary}");
        assert!(summary.starts_with("hapx-lsp startup | "), "{summary}");
        let expected = vec![
            "backend=native-experimental".to_owned(),
            format!("hapx-version={}", env!("CARGO_PKG_VERSION")),
            format!("arkts-lsp-version={}", arkts_lsp::build_version()),
            format!("build-id={}", arkts_lsp::build_id()),
            format!("max-memory-bytes={}", arkts_lsp::DEFAULT_LSP_MEMORY_BYTES),
            format!("project-root={}", plan.project_root.display()),
            "toolchain=api-6.0".to_owned(),
            format!("toolchain-root={}", toolchain_root.path().display()),
            format!("sdk-root={}", plan.sdk_root.display()),
            "sdk-api-version=6.0".to_owned(),
            "sdk-display-name=Hermetic 6.0.0".to_owned(),
            "sdk-identity=6.0.0.1".to_owned(),
            // the memory-statistics mode is part of the session
            // identity, so a report never has to guess whether sampling was on.
            "memory-stats=off".to_owned(),
            format!(
                "memory-stats-interval={}ms",
                arkts_lsp::DEFAULT_MEMORY_STATS_INTERVAL.as_millis()
            ),
            // both host switches are part of the session
            // identity, so a log never has to guess them.
            "backing-policy=owned".to_owned(),
            "backing-cache-bytes=0".to_owned(),
            "persistent-index=off".to_owned(),
        ];
        for needle in expected {
            assert!(summary.contains(&needle), "missing {needle:?} in {summary}");
        }
    }

    /// The session's memory-statistics mode is a level plus an interval, and the
    /// CLI spellings are the three session modes only.
    #[test]
    fn the_memory_stats_mode_parses_the_session_spellings() {
        let off = parse_memory_stats("off", None).expect("off parses");
        assert_eq!(off.level(), arkts_lsp::Level::Off);
        assert_eq!(off.interval(), arkts_lsp::DEFAULT_MEMORY_STATS_INTERVAL);

        let basic = parse_memory_stats("basic", None).expect("basic parses");
        assert_eq!(basic.level(), arkts_lsp::Level::Basic);
        assert_eq!(basic.interval(), arkts_lsp::DEFAULT_MEMORY_STATS_INTERVAL);

        let detailed = parse_memory_stats("detailed", Some("250ms")).expect("detailed parses");
        assert_eq!(detailed.level(), arkts_lsp::Level::Detailed);
        assert_eq!(detailed.interval(), Duration::from_millis(250));

        // `deep` is an explicit request level, never a session mode.
        let deep = parse_memory_stats("deep", None).expect_err("deep is not a session mode");
        assert!(
            deep.to_string().contains("unknown memory-stats level"),
            "{deep}"
        );

        // An interval without a level is refused rather than silently ignored.
        let interval_only =
            parse_memory_stats("off", Some("5s")).expect_err("an interval needs a level");
        assert!(
            interval_only.to_string().contains("--memory-stats=basic"),
            "{interval_only}"
        );
    }

    /// The backing policy has three spellings, one default; an immutable
    /// root is explicit, canonicalized once, and every combination that would
    /// be silently inert is refused.
    #[test]
    fn the_backing_policy_parses_its_spellings_and_refuses_inert_options() {
        let root = tempfile::tempdir().unwrap();
        let root = arkts_lsp::text::normalize_path_spelling(root.path().canonicalize().unwrap());

        let (owned, cache) = parse_backing_policy("owned", &[], 0).expect("the default parses");
        assert_eq!(owned, arkts_lsp::text::BackingPolicy::owned());
        assert_eq!(cache, 0);

        let (trusted, _) =
            parse_backing_policy("trusted-files", &[], 4096).expect("trusted-files parses");
        assert_eq!(trusted.mode().name(), "trusted-files");

        // `immutable-generations` has **no** default root: hapx's own index
        // store holds shard binaries, not readable source text, so silently
        // guessing it would map nothing.
        let missing = parse_backing_policy("immutable-generations", &[], 0)
            .expect_err("an immutable policy without a root is refused");
        assert!(
            missing
                .to_string()
                .contains("requires at least one --backing-root"),
            "{missing}"
        );
        assert!(missing.to_string().contains("shard"), "{missing}");

        // The policy stores the canonical spelling, not the spelling the caller
        // typed: the loader's mapping check is a literal prefix comparison, so
        // `root/../root`, a symlink or `.` must be resolved before it is stored
        let spelled = root
            .join("..")
            .join(root.file_name().expect("the tempdir path has a file name"));
        let (rooted, _) =
            parse_backing_policy("immutable-generations", std::slice::from_ref(&spelled), 0)
                .expect("an explicit root parses");
        assert_eq!(rooted.mode().name(), "immutable-generations");
        assert_eq!(
            rooted.immutable_roots(),
            std::slice::from_ref(&root),
            "{spelled:?} is stored as its canonical spelling"
        );

        // A root that cannot be resolved, or that is not a directory, is a
        // startup error rather than a policy that can never map anything.
        let nowhere = root.join("does-not-exist");
        let unresolved = parse_backing_policy("immutable-generations", &[nowhere], 0)
            .expect_err("an unresolvable root is refused");
        assert!(
            unresolved.to_string().contains("cannot be resolved"),
            "{unresolved}"
        );
        let file = root.join("file.txt");
        fs::write(&file, "x").unwrap();
        let not_a_directory = parse_backing_policy("immutable-generations", &[file], 0)
            .expect_err("a file is not an immutable generation root");
        assert!(
            not_a_directory.to_string().contains("is not a directory"),
            "{not_a_directory}"
        );

        for (mode, roots, cache) in [
            ("owned", vec![root.clone()], 0),
            ("owned", Vec::new(), 1),
            ("trusted-files", vec![root.clone()], 0),
        ] {
            let error =
                parse_backing_policy(mode, &roots, cache).expect_err("an inert option is refused");
            assert!(
                error.to_string().contains("--backing-"),
                "{mode} {roots:?} {cache}: {error}"
            );
        }
        let unknown =
            parse_backing_policy("mapped-ish", &[], 0).expect_err("an unknown policy is refused");
        assert!(unknown.to_string().contains("expected one of"), "{unknown}");
    }

    /// `immutable-generations` is only accepted when a declared root covers the
    /// project root: the project root itself or one of its ancestors. A root
    /// beside it maps none of the project, and a root below it covers only that
    /// subtree and leaves the rest owned, so both are incomplete coverage
    #[test]
    fn an_immutable_backing_root_must_cover_the_project_root() {
        let project = tempfile::tempdir().unwrap();
        let project_root =
            arkts_lsp::text::normalize_path_spelling(project.path().canonicalize().unwrap());
        let ancestor = project_root.parent().expect("the tempdir has a parent");
        let own =
            |roots: Vec<PathBuf>| arkts_lsp::text::BackingPolicy::immutable_generations(roots);

        // The project root itself, and any ancestor, are the two legal shapes.
        validate_backing_roots(&own(vec![project_root.clone()]), &project_root)
            .expect("the project root covers itself");
        validate_backing_roots(&own(vec![ancestor.to_path_buf()]), &project_root)
            .expect("an ancestor of the project root covers it");

        // A directory beside the project (hapx's own store lives there) does
        // not, and neither does a descendant of the project root.
        let beside = tempfile::tempdir().unwrap();
        let error = validate_backing_roots(&own(vec![beside.path().to_path_buf()]), &project_root)
            .expect_err("a root beside the project maps nothing");
        assert!(
            error
                .to_string()
                .contains("does not cover the project root"),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains(&project_root.display().to_string()),
            "the refusal names the project root: {error}"
        );
        assert!(
            validate_backing_roots(&own(vec![project_root.join("entry")]), &project_root).is_err(),
            "a root inside the project does not cover it"
        );

        // The other modes are not subject to the rule: they map (or refuse to
        // map) independently of any root.
        validate_backing_roots(&arkts_lsp::text::BackingPolicy::owned(), &project_root)
            .expect("owned has no roots to check");
        validate_backing_roots(
            &arkts_lsp::text::BackingPolicy::trusted_files(),
            &project_root,
        )
        .expect("trusted-files has no roots to check");
    }

    /// A plan whose immutable roots do not cover the resolved project is
    /// refused before the toolchain, the SDK or the cache directory are
    /// consulted, so a bad invocation exits before stdout carries a byte
    #[test]
    fn build_plan_refuses_immutable_roots_that_do_not_cover_the_project() {
        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let beside = tempfile::tempdir().unwrap();
        let discovery = FakeDiscovery {
            project_root: Some(project.path().to_path_buf()),
            cache_base: Some(cache.path().to_path_buf()),
            ..FakeDiscovery::default()
        };
        let mut request = request(vec![project.path().to_path_buf()], cache.path());
        request.backing_policy =
            arkts_lsp::text::BackingPolicy::immutable_generations([beside.path().to_path_buf()]);

        let error = build_plan(&request, &discovery).expect_err("the plan is refused");
        assert!(
            error
                .to_string()
                .contains("does not cover the project root"),
            "{error}"
        );
        assert!(
            discovery.toolchain_roots.borrow().is_empty(),
            "the root check runs before toolchain resolution"
        );

        // The project root itself is accepted, and the plan carries the policy.
        request.backing_policy = arkts_lsp::text::BackingPolicy::immutable_generations([
            arkts_lsp::text::normalize_path_spelling(project.path().canonicalize().unwrap()),
        ]);
        let plan = build_plan(&request, &discovery).expect("a covering root builds a plan");
        assert_eq!(plan.backing_policy.mode().name(), "immutable-generations");
    }

    /// The CLI carries both host switches into the library configuration
    /// and the default is the pre-change shape.
    #[test]
    fn the_session_config_carries_the_backing_and_index_switches() {
        let (_toolchain_root, _project, plan) = plan_with_sdk();
        let default = server_config(&plan);
        assert_eq!(default.backing_policy().mode().name(), "owned");
        assert_eq!(default.backing_cache_bytes(), 0);
        assert!(!default.persistent_index());

        let mut plan = plan;
        plan.backing_policy = arkts_lsp::text::BackingPolicy::trusted_files();
        plan.backing_cache_bytes = 8192;
        plan.persistent_index = true;
        let config = server_config(&plan);
        assert_eq!(config.backing_policy().mode().name(), "trusted-files");
        assert_eq!(config.backing_cache_bytes(), 8192);
        assert!(config.persistent_index());
        assert_eq!(
            config.persistent_index_root(),
            plan.cache_root.join("surface-index")
        );
    }

    /// The native-only switches are refused without `--experimental`, exactly
    /// like the other native options; the default invocation stays valid.
    #[test]
    fn the_native_backing_and_index_options_require_the_experimental_backend() {
        let args = parse_lsp(&[]).expect("the default invocation parses");
        assert_eq!(args.backing_policy, "owned");
        assert!(args.backing_roots.is_empty());
        assert_eq!(args.backing_cache_bytes, 0);
        assert!(!args.persistent_index);

        let args = parse_lsp(&[
            "--experimental",
            "--backing-policy",
            "trusted-files",
            "--backing-cache-bytes",
            "1024",
            "--persistent-index",
        ])
        .expect("the native switches parse");
        assert_eq!(args.backing_policy, "trusted-files");
        assert_eq!(args.backing_cache_bytes, 1024);
        assert!(args.persistent_index);

        for argv in [
            vec!["--backing-policy", "trusted-files"],
            vec!["--persistent-index"],
            vec![
                "--backing-policy",
                "immutable-generations",
                "--backing-root",
                "/tmp/x",
            ],
        ] {
            let error = parse_lsp(&argv).expect_err("the broker does not accept native options");
            assert!(
                error.to_string().contains("--experimental"),
                "{argv:?}: {error}"
            );
        }
    }

    /// The interval spellings the option documents, and the ones it refuses.
    #[test]
    fn the_sampling_interval_parses_only_the_documented_units() {
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("5s").unwrap(), Duration::from_secs(5));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3_600));
        assert_eq!(parse_duration(" 30s ").unwrap(), Duration::from_secs(30));

        // An unsuffixed number is not assumed to be seconds.
        let unsuffixed = parse_duration("5").expect_err("a bare number has no unit");
        assert!(
            unsuffixed.to_string().contains("has no unit"),
            "{unsuffixed}"
        );
        let unknown = parse_duration("5fortnights").expect_err("an unknown unit is refused");
        assert!(unknown.to_string().contains("unknown unit"), "{unknown}");
        let zero = parse_duration("0s").expect_err("a zero interval is a spin, not a wait");
        assert!(zero.to_string().contains("is zero"), "{zero}");
        let overflow = parse_duration("18446744073709551615h")
            .expect_err("an overflowing interval is refused");
        assert!(overflow.to_string().contains("overflows"), "{overflow}");
    }

    /// A session started with a level reports it in the summary, so the same
    /// binary's modes are distinguishable in a log.
    #[test]
    fn the_startup_summary_names_a_non_default_memory_stats_mode() {
        let (_toolchain_root, _project, mut plan) = plan_with_sdk();
        plan.memory_stats =
            arkts_lsp::MemoryStats::new(arkts_lsp::Level::Detailed, Duration::from_millis(750));
        let summary = startup_summary(&plan);
        assert!(summary.contains("memory-stats=detailed"), "{summary}");
        assert!(summary.contains("memory-stats-interval=750ms"), "{summary}");
        assert!(
            summary.contains("memory-stats-log=protocol"),
            "the default channel is named: {summary}"
        );
        let config = server_config(&plan);
        assert_eq!(config.memory_stats().level(), arkts_lsp::Level::Detailed);
        assert_eq!(config.memory_stats().interval(), Duration::from_millis(750));
    }

    #[test]
    fn the_session_config_carries_the_toolchain_root_as_the_deveco_root() {
        let (toolchain_root, _project, plan) = plan_with_sdk();

        let config = server_config(&plan);
        assert_eq!(config.project_root, plan.project_root);
        assert_eq!(config.sdk_root, plan.sdk_root);
        assert_eq!(config.cache_root, plan.cache_root);
        // The toolchain root is the `Contents`/`ide` directory: it holds the
        // `tools/` and `plugins/` trees the configuration-schema adapter names,
        // and it is passed explicitly rather than derived from `sdk_root`.
        assert_eq!(
            config.deveco_root(),
            Some(toolchain_root.path()),
            "the discovered toolchain root is the only schema root the adapter sees"
        );
        assert_ne!(
            config.deveco_root(),
            Some(config.sdk_root.as_path()),
            "the SDK tree is not the DevEco root"
        );
    }

    /// The discovery policy and the fallback workspace roots reach the session
    /// verbatim: the adapter forwards them, it does not re-derive
    /// or re-decide them.
    #[test]
    fn the_session_config_carries_the_discovery_policy_and_workspace_roots() {
        let toolchain_root = tempfile::tempdir().unwrap();
        write_sdk(toolchain_root.path());
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let discovery = FakeDiscovery {
            project_root: Some(first.path().to_path_buf()),
            toolchain: Some(fake_toolchain(toolchain_root.path(), "api-6.0")),
            cache_base: Some(cache.path().to_path_buf()),
            ..FakeDiscovery::default()
        };

        let mut request = request(
            vec![first.path().to_path_buf(), second.path().to_path_buf()],
            cache.path(),
        );
        request.discovery = Some(DiscoveryMode::OnDemand);
        request.scan_depth = Some(3);
        request.max_projects = Some(5);
        request.verbose = true;
        let plan = build_plan(&request, &discovery).unwrap();

        let config = server_config(&plan);
        assert_eq!(config.discovery_preferences(), &plan.discovery);
        assert_eq!(config.discovery().mode(), DiscoveryMode::OnDemand);
        assert_eq!(config.discovery().scan_depth(), 3);
        assert_eq!(config.discovery().max_projects(), 5);
        assert_eq!(
            config.discovery().explicit_projects(),
            [first.path().to_path_buf(), second.path().to_path_buf()]
        );
        assert_eq!(config.workspace_roots(), plan.workspace_roots.as_slice());
        assert!(config.verbose(), "--verbose reaches the session's own log");
    }

    #[test]
    fn the_startup_summary_marks_missing_sdk_metadata_as_unknown() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join(SDK_IDENTITY_FILE), r#"{"data":{}}"#).unwrap();
        let metadata = SdkMetadata::read(directory.path()).unwrap();
        assert_eq!(metadata.identity, UNKNOWN);
        assert!(metadata.api_version.is_none());
        assert!(metadata.display_name.is_none());
    }

    // ---------------------------------------------------------------------
    // The command line of `hapx serve lsp`
    //
    // These lived in `crates/arkts/lsp/src/main.rs` and drove the removed
    // standalone `arkts-lsp` binary. The options themselves moved to hapx, so
    // the configuration assertions moved with them: a plan's `NativeBudgets`
    // set to nothing must reproduce the library defaults exactly, and each flag
    // must move only its own field.
    // ---------------------------------------------------------------------

    /// With no budget flag the session must be configured exactly as before the
    /// flags existed: `LoadBudget::default()`, `BatchBudget::default()`, the
    /// default steps per message and the default tick. Nothing here restates a
    /// default, so the assertion is a real equality against the library's.
    #[test]
    fn the_budget_flags_default_to_the_library_configuration() {
        let args = parse_lsp(&["--experimental"]).unwrap();
        assert_eq!(NativeBudgets::from_args(&args), NativeBudgets::default());

        let (_toolchain, _project, plan) = plan_with_budgets(NativeBudgets::from_args(&args));
        let config = server_config(&plan);
        assert_eq!(config.load_budget(), LoadBudget::default());
        assert_eq!(config.step_budget(), BatchBudget::default());
        assert_eq!(
            config.build_steps_per_message(),
            arkts_lsp::config::DEFAULT_BUILD_STEPS_PER_MESSAGE
        );
        assert_eq!(
            config.build_tick(),
            std::time::Duration::from_millis(arkts_lsp::config::DEFAULT_BUILD_TICK_MS)
        );
        assert_eq!(
            config.memory_budget(),
            arkts_lsp::LspMemoryBudget::default()
        );
    }

    #[test]
    fn the_memory_flag_sets_one_bounded_session_envelope() {
        let args = parse_lsp(&["--experimental", "--max-memory-bytes", "268435456"]).unwrap();
        assert_eq!(args.max_memory_bytes, Some(256 * 1024 * 1024));

        let (_toolchain, _project, mut plan) = plan_with_budgets(NativeBudgets::from_args(&args));
        plan.max_memory_bytes = args.max_memory_bytes;
        let config = server_config(&plan);
        assert_eq!(
            config.memory_budget(),
            arkts_lsp::LspMemoryBudget::balanced(256 * 1024 * 1024)
        );
        assert_eq!(
            config.memory_budget().accounted_partition_bytes(),
            256 * 1024 * 1024
        );
    }

    #[test]
    fn the_memory_flag_rejects_a_budget_too_small_to_read_a_project() {
        let error = parse_lsp(&[
            "--experimental",
            "--max-memory-bytes",
            &(arkts_lsp::MIN_LSP_MEMORY_BYTES - 1).to_string(),
        ])
        .expect_err("a budget below the minimum is a usage error");
        assert!(
            error
                .to_string()
                .contains("memory envelope must be at least")
        );
    }

    /// Each flag overrides its own field and leaves the rest where they were;
    /// `--max-files 0` is a legal budget (a load that may read nothing), not a
    /// usage error.
    #[test]
    fn each_budget_flag_overrides_only_its_own_field() {
        let args = parse_lsp(&[
            "--experimental",
            "--max-files",
            "0",
            "--max-dirs",
            "8",
            "--max-rounds",
            "2",
            "--batch-files",
            "3",
            "--build-steps",
            "5",
            "--build-tick-ms",
            "3",
        ])
        .unwrap();
        let budgets = NativeBudgets::from_args(&args);
        let (_toolchain, _project, plan) = plan_with_budgets(budgets);
        let config = server_config(&plan);

        assert_eq!(
            config.load_budget(),
            LoadBudget {
                max_files: 0,
                max_dirs: 8,
                max_rounds: 2,
                ..LoadBudget::default()
            },
            "each flag overrides its own field and leaves the rest at the default"
        );
        assert_eq!(config.step_budget().files, 3);
        assert_eq!(
            config.step_budget().dirs,
            BatchBudget::default().dirs,
            "an unset batch field keeps the library default"
        );
        assert_eq!(config.build_steps_per_message(), 5);
        assert_eq!(config.build_tick(), std::time::Duration::from_millis(3));
    }

    /// A zero step bound or a zero tick is refused as a usage error rather than
    /// leaving the message loop with nothing to advance or no positive wait to
    /// arm.
    #[test]
    fn a_zero_step_or_tick_bound_is_a_usage_error() {
        for argv in [
            vec!["--experimental", "--build-steps", "0"],
            vec!["--experimental", "--build-tick-ms", "0"],
        ] {
            let error = parse_lsp(&argv)
                .expect_err("a zero bound is refused")
                .to_string();
            assert!(
                error.contains("at least one"),
                "the refusal names the bound: {error}"
            );
        }
        assert!(
            parse_lsp(&["--experimental", "--build-steps", "1"]).is_ok(),
            "one step is the smallest legal bound"
        );
        assert!(
            parse_lsp(&["--experimental", "--build-tick-ms", "1"]).is_ok(),
            "one millisecond is the smallest legal tick"
        );
    }

    /// The overrides tune the native backend, so asking for one without
    /// `--experimental` is refused instead of being silently ignored by the
    /// DevEco broker.
    #[test]
    fn the_budget_flags_require_the_experimental_backend() {
        for flag in [
            "--max-files",
            "--max-dirs",
            "--max-rounds",
            "--batch-files",
            "--build-steps",
            "--build-tick-ms",
        ] {
            let error = parse_lsp(&[flag, "1"])
                .expect_err("a budget flag without --experimental is refused")
                .to_string();
            assert!(
                error.contains("--experimental"),
                "{flag} must point at --experimental: {error}"
            );
        }
    }
}
