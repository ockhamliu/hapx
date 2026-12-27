use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use std::sync::Arc;

use crate::analysis::loader::{BatchBudget, LoadBudget};
use crate::metrics::Level;
use crate::metrics::proc::{ProcessReader, ProcessReaderHandle};
use crate::project::environment::{ProjectEnvironmentHandle, ProjectEnvironmentResolver};
use crate::syntax::LanguageMode;
use crate::text::BackingPolicy;

/// How a session looks for the HarmonyOS project it serves.
///
/// The mode decides one thing: whether the session may turn a *workspace* into
/// a project on its own. It never decides whether the session starts — a mode
/// that finds nothing, and [`DiscoveryMode::Explicit`] with no explicit project,
/// both serve the workspace as a **detached** file service. Discovery is a
/// quality-of-answer question, not a startup gate.
///
/// The value is part of the session's configuration, so it is fixed for the
/// life of one process: changing it needs a restart. Workspace *membership* is
/// a separate axis and may still change within a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiscoveryMode {
    /// Bounded downward scan from each workspace root. The default.
    ///
    /// This mode also pairs with **file-driven upward discovery** — locating a
    /// project by walking up from a document; the rule is
    /// [`resolve_file_project`](crate::project::scope::resolve_file_project),
    /// while wiring it into `didOpen`/document requests is the workspace-host
    /// task. The *initial* scope is what this mode's scan resolves,
    /// downward from the roots it was given.
    #[default]
    Auto,
    /// No initial downward scan: only the workspace roots themselves. Recommended
    /// for agents and large trees.
    ///
    /// File-driven resolution is unaffected: it never scans downward, so an
    /// on-demand session resolves a document's project with the same bounded
    /// upward walk (host integration is ).
    OnDemand,
    /// No automatic discovery at all: only the explicitly named
    /// `--project-path` roots. Everything else is served detached.
    Explicit,
}

/// The names [`DiscoveryMode`] uses on a command line and in the discovery log.
///
/// The spelling is the one `--discovery=…` accepts, so the value a user wrote
/// and the value the log echoes are the same token.
impl DiscoveryMode {
    /// The mode's stable command-line/log name.
    pub const fn name(self) -> &'static str {
        match self {
            DiscoveryMode::Auto => "auto",
            DiscoveryMode::OnDemand => "on-demand",
            DiscoveryMode::Explicit => "explicit",
        }
    }

    /// Whether this mode runs the bounded initial downward scan.
    ///
    /// Only [`DiscoveryMode::Auto`] does; `--scan-depth` therefore has no
    /// effect in the other two modes, which the effective-configuration log
    /// states rather than silently ignoring the value.
    pub const fn scans_downward(self) -> bool {
        matches!(self, DiscoveryMode::Auto)
    }

    /// Whether this mode may attach a project the caller did not name.
    pub const fn auto_discovers(self) -> bool {
        !matches!(self, DiscoveryMode::Explicit)
    }
}

impl fmt::Display for DiscoveryMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// Why a `--discovery` value could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryModeError {
    value: String,
}

impl fmt::Display for DiscoveryModeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "`{}` is not a discovery mode; expected one of auto, on-demand, explicit",
            self.value
        )
    }
}

impl std::error::Error for DiscoveryModeError {}

impl std::str::FromStr for DiscoveryMode {
    type Err = DiscoveryModeError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "auto" => Ok(DiscoveryMode::Auto),
            "on-demand" => Ok(DiscoveryMode::OnDemand),
            "explicit" => Ok(DiscoveryMode::Explicit),
            other => Err(DiscoveryModeError {
                value: other.to_string(),
            }),
        }
    }
}

/// The default `--scan-depth`: how deep the initial downward scan descends.
pub const DEFAULT_SCAN_DEPTH: usize = 8;

/// The default `--max-projects`: how many automatically discovered projects
/// one session may load. Explicit projects do not count against it.
pub const DEFAULT_MAX_PROJECTS: usize = 16;

/// Why a [`DiscoveryConfig`] could not be constructed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryConfigError {
    message: String,
}

impl fmt::Display for DiscoveryConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DiscoveryConfigError {}

/// How one session discovers the projects it serves.
///
/// One value owns the whole policy — the mode, the two budgets and the explicit
/// project set — so no consumer can read a mode with a budget that belongs to a
/// different one.
///
/// The value is *resolved* from [`DiscoveryPreferences`]: an explicit CLI
/// parameter first, a client's `initialize` configuration second, built-in
/// defaults last. Resolution happens once, at `initialize`, and the resulting
/// policy is fixed for the life of the process: a workspace may not change the
/// rules it is being discovered under mid-session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryConfig {
    mode: DiscoveryMode,
    scan_depth: usize,
    max_projects: usize,
    explicit_projects: Vec<PathBuf>,
}

impl Default for DiscoveryConfig {
    fn default() -> DiscoveryConfig {
        DiscoveryConfig {
            mode: DiscoveryMode::default(),
            scan_depth: DEFAULT_SCAN_DEPTH,
            max_projects: DEFAULT_MAX_PROJECTS,
            explicit_projects: Vec::new(),
        }
    }
}

impl DiscoveryConfig {
    /// Build a discovery policy, rejecting the invalid values a startup must
    /// refuse rather than approximate.
    ///
    /// `max_projects` must be at least one: an automatic-discovery budget of
    /// zero could never serve a project, and silently loading none would look
    /// exactly like "no project exists here". A caller that wants no automatic
    /// discovery asks for [`DiscoveryMode::Explicit`] with no explicit project
    /// instead — that is a detached file service, not a budget of zero.
    /// `scan_depth` is a count of directory levels, so zero is legal and means
    /// "inspect the workspace root only".
    pub fn new(
        mode: DiscoveryMode,
        scan_depth: usize,
        max_projects: usize,
        explicit_projects: Vec<PathBuf>,
    ) -> Result<DiscoveryConfig, DiscoveryConfigError> {
        if max_projects == 0 {
            return Err(DiscoveryConfigError {
                message: "max-projects must be at least 1; a budget of zero auto-discovered \
                          projects cannot serve any project. Use --discovery=explicit (with no \
                          --project-path) for a detached file service instead"
                    .to_string(),
            });
        }
        Ok(DiscoveryConfig {
            mode,
            scan_depth,
            max_projects,
            explicit_projects,
        })
    }

    /// The effective mode.
    pub fn mode(&self) -> DiscoveryMode {
        self.mode
    }

    /// The downward-scan depth this policy names, whether or not the mode uses
    /// it ([`DiscoveryMode::scans_downward`]).
    pub fn scan_depth(&self) -> usize {
        self.scan_depth
    }

    /// How many automatically discovered projects this session may load.
    pub fn max_projects(&self) -> usize {
        self.max_projects
    }

    /// The explicit project roots, in the order the caller gave them.
    pub fn explicit_projects(&self) -> &[PathBuf] {
        &self.explicit_projects
    }

    /// Whether the caller named at least one explicit project.
    pub fn has_explicit_projects(&self) -> bool {
        !self.explicit_projects.is_empty()
    }

    /// The scan depth that actually applies to `self`, or `None` when the mode
    /// does not scan downward.
    ///
    /// The distinction is what the effective-configuration log prints: an
    /// on-demand session's `--scan-depth` is *inert*, and a log that echoed the
    /// number without saying so would describe a scan that never ran.
    pub fn effective_scan_depth(&self) -> Option<usize> {
        self.mode.scans_downward().then_some(self.scan_depth)
    }
}

/// The discovery values one source supplies, each still optional.
///
/// The precedence rule is "explicit CLI parameter, then client initialization
/// configuration, then built-in default", and it is implemented as a merge of
/// two partial records rather than as one side overwriting the other: a client
/// sets only the values the command line left out. Keeping the fields optional
/// is what makes that possible — a `DiscoveryConfig` has already lost the
/// distinction between "the operator chose 8" and "8 is the default".
///
/// Explicit project paths are not a preference: they are the CLI-only
/// `--project-path` set, carried by [`ServerConfig`] and resolved with the
/// merged preferences.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiscoveryPreferences {
    mode: Option<DiscoveryMode>,
    scan_depth: Option<usize>,
    max_projects: Option<usize>,
}

impl DiscoveryPreferences {
    /// Build a preference record from values a caller already parsed.
    ///
    /// Only `max_projects == 0` is rejected here: it can never serve a project,
    /// and silently loading none would look exactly like "no project exists
    /// here". A caller that wants no automatic discovery asks for
    /// [`DiscoveryMode::Explicit`] instead. `scan_depth` counts directory
    /// levels, so zero is legal and means "inspect the workspace root only".
    pub fn new(
        mode: Option<DiscoveryMode>,
        scan_depth: Option<usize>,
        max_projects: Option<usize>,
    ) -> Result<DiscoveryPreferences, DiscoveryConfigError> {
        if max_projects == Some(0) {
            return Err(DiscoveryConfigError {
                message: "max-projects must be at least 1; a budget of zero auto-discovered \
                          projects cannot serve any project. Use --discovery=explicit (with no \
                          --project-path) for a detached file service instead"
                    .to_string(),
            });
        }
        Ok(DiscoveryPreferences {
            mode,
            scan_depth,
            max_projects,
        })
    }

    /// Every value of `config` is supplied (an embedder that hands over a
    /// resolved policy means all of it).
    pub fn from_config(config: &DiscoveryConfig) -> DiscoveryPreferences {
        DiscoveryPreferences {
            mode: Some(config.mode()),
            scan_depth: Some(config.scan_depth()),
            max_projects: Some(config.max_projects()),
        }
    }

    /// Read the discovery preferences a client put in
    /// `initializationOptions.hapx.discovery`.
    ///
    /// The shape is the same three fields LSP editors expose as settings:
    /// `{ "mode": "auto|on-demand|explicit", "scanDepth": 8, "maxProjects": 16 }`.
    /// An absent `hapx.discovery` means "the client expressed no preference".
    /// A present one is validated strictly — an unknown key, a wrong type or an
    /// out-of-range value is an error naming the key, because a typo that is
    /// silently ignored is a discovery rule the user believes they changed.
    pub fn from_initialize_options(
        options: Option<&serde_json::Value>,
    ) -> Result<DiscoveryPreferences, DiscoveryConfigError> {
        // An absent or JSON-null `initializationOptions` is "no preference".
        // A present non-object is a malformed client message, and a scalar
        // `hapx` namespace is a typo in the setting the user meant to change:
        // both are refused instead of being read as "no discovery settings".
        let Some(options) = options else {
            return Ok(DiscoveryPreferences::default());
        };
        if options.is_null() {
            return Ok(DiscoveryPreferences::default());
        }
        if !options.is_object() {
            return Err(DiscoveryConfigError {
                message: "initializationOptions must be an object".to_string(),
            });
        }
        let Some(hapx) = options.get("hapx") else {
            return Ok(DiscoveryPreferences::default());
        };
        if hapx.is_null() {
            return Ok(DiscoveryPreferences::default());
        }
        let Some(hapx) = hapx.as_object() else {
            return Err(DiscoveryConfigError {
                message: "initializationOptions.hapx must be an object".to_string(),
            });
        };
        let Some(discovery) = hapx.get("discovery") else {
            return Ok(DiscoveryPreferences::default());
        };
        let Some(object) = discovery.as_object() else {
            return Err(DiscoveryConfigError {
                message: "initializationOptions.hapx.discovery must be an object with \
                          optional mode, scanDepth and maxProjects fields"
                    .to_string(),
            });
        };
        let mut preferences = DiscoveryPreferences::default();
        for (key, value) in object {
            match key.as_str() {
                "mode" => {
                    let Some(mode) = value.as_str() else {
                        return Err(invalid_client_value(key, "a string"));
                    };
                    preferences.mode = Some(mode.parse::<DiscoveryMode>().map_err(|error| {
                        DiscoveryConfigError {
                            message: format!("initializationOptions.hapx.discovery.mode: {error}"),
                        }
                    })?);
                }
                "scanDepth" => preferences.scan_depth = Some(client_count(key, value)?),
                "maxProjects" => preferences.max_projects = Some(client_count(key, value)?),
                other => {
                    return Err(DiscoveryConfigError {
                        message: format!(
                            "initializationOptions.hapx.discovery.{other} is not a discovery \
                             setting; expected mode, scanDepth or maxProjects"
                        ),
                    });
                }
            }
        }
        // The construction error names the setting but not the configuration
        // path; the other errors above already carry their full path. Add it
        // here so `initialize` can forward the message verbatim.
        DiscoveryPreferences::new(
            preferences.mode,
            preferences.scan_depth,
            preferences.max_projects,
        )
        .map_err(|error| DiscoveryConfigError {
            message: format!("initializationOptions.hapx.discovery: {error}"),
        })
    }

    /// Merge `self` **underneath** `base`: `base` wins field by field, and
    /// `self` supplies only what `base` left unset. Callers pass the
    /// higher-precedence record as `base`, so `client.over(cli)` lets the CLI
    /// pin the fields it named while the client fills the rest — the
    /// "CLI > client > default" rule with no field silently overwritten twice.
    pub fn over(self, base: DiscoveryPreferences) -> DiscoveryPreferences {
        DiscoveryPreferences {
            mode: base.mode.or(self.mode),
            scan_depth: base.scan_depth.or(self.scan_depth),
            max_projects: base.max_projects.or(self.max_projects),
        }
    }

    /// Whether every value is still a built-in default.
    pub fn is_empty(&self) -> bool {
        self.mode.is_none() && self.scan_depth.is_none() && self.max_projects.is_none()
    }

    /// The mode this record names, when it names one.
    pub fn mode(&self) -> Option<DiscoveryMode> {
        self.mode
    }

    /// The scan depth this record names, when it names one.
    pub fn scan_depth(&self) -> Option<usize> {
        self.scan_depth
    }

    /// The project budget this record names, when it names one.
    pub fn max_projects(&self) -> Option<usize> {
        self.max_projects
    }

    /// Resolve a final policy: supplied values win, the rest are the delivery
    /// defaults. Infallible because construction rejects the only value that
    /// could make a policy unusable.
    pub fn resolve(&self, explicit_projects: Vec<PathBuf>) -> DiscoveryConfig {
        DiscoveryConfig {
            mode: self.mode.unwrap_or_default(),
            scan_depth: self.scan_depth.unwrap_or(DEFAULT_SCAN_DEPTH),
            max_projects: self.max_projects.unwrap_or(DEFAULT_MAX_PROJECTS),
            explicit_projects,
        }
    }
}

fn invalid_client_value(key: &str, expected: &str) -> DiscoveryConfigError {
    DiscoveryConfigError {
        message: format!("initializationOptions.hapx.discovery.{key} must be {expected}"),
    }
}

/// A non-negative integer client setting, bounded by `usize`.
fn client_count(key: &str, value: &serde_json::Value) -> Result<usize, DiscoveryConfigError> {
    let number = value
        .as_u64()
        .ok_or_else(|| invalid_client_value(key, "a non-negative integer"))?;
    usize::try_from(number)
        .map_err(|_| invalid_client_value(key, "a value this platform can address"))
}

/// Read the optional `.ets` grammar selection a client put in
/// `initializationOptions.hapx.languageMode`.
///
/// The only accepted values are `arkts` and `ets-static`. Absent, `null` or an
/// absent `hapx` namespace means "the client expressed no preference" so the
/// project's own `arkTSVersion` declaration decides. A present value of another
/// type, or an unknown mode, is an error rather than a silently ignored typo:
/// a client that asked for a mode it did not get would draw the wrong
/// diagnostics.
pub fn language_mode_from_initialize_options(
    options: Option<&serde_json::Value>,
) -> Result<Option<LanguageMode>, String> {
    let Some(options) = options else {
        return Ok(None);
    };
    if options.is_null() {
        return Ok(None);
    }
    if !options.is_object() {
        return Err("initializationOptions must be an object".to_string());
    }
    let Some(hapx) = options.get("hapx") else {
        return Ok(None);
    };
    if hapx.is_null() {
        return Ok(None);
    }
    if !hapx.is_object() {
        return Err("initializationOptions.hapx must be an object".to_string());
    }
    let Some(value) = hapx.get("languageMode") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(mode) = value.as_str() else {
        return Err(
            "initializationOptions.hapx.languageMode must be a string: arkts or ets-static"
                .to_string(),
        );
    };
    match mode.parse::<LanguageMode>() {
        Ok(LanguageMode::ArkTs) => Ok(Some(LanguageMode::ArkTs)),
        Ok(LanguageMode::EtsStatic) => Ok(Some(LanguageMode::EtsStatic)),
        Ok(other) => Err(format!(
            "initializationOptions.hapx.languageMode: `{}` is not an .ets grammar; expected arkts or ets-static",
            other.name()
        )),
        Err(error) => Err(format!("initializationOptions.hapx.languageMode: {error}")),
    }
}

/// Public entry configuration for the language server.
///
/// `hapx serve lsp --experimental` builds one of these from the project and
/// toolchain it discovered; the library API also lets embedders provide the
/// paths directly. See `docs/arkts-lsp-design.md` §10.1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    /// Root of the HarmonyOS project to serve.
    ///
    /// Since this is the **configured workspace root**: the project
    /// the serving command line was pointed at. A client that advertises
    /// `workspaceFolders` (or the deprecated `rootUri`/`rootPath`) supersedes it
    /// for the session's effective workspace, exactly as
    /// [`workspace_roots`](Self::workspace_roots) documents.
    pub project_root: PathBuf,
    /// Root of the selected DevEco SDK; may be missing (`empty` SDK model).
    pub sdk_root: PathBuf,
    /// Cache directory for derived indexes (reserved for persistent caches).
    pub cache_root: PathBuf,
    /// Root of the selected DevEco Studio installation (`Contents`/`ide`): the
    /// directory that holds `tools/` and `plugins/`. `None` means the caller
    /// did not supply one, and the configuration-schema adapter therefore loads
    /// no schema and answers syntax-only for every role.
    ///
    /// This is separate from [`sdk_root`](Self::sdk_root) on purpose. The SDK
    /// tree (`<toolchain>/sdk/default`) holds declarations; the schemas a
    /// configuration document is validated against live under `tools/` and
    /// `plugins/`, and the adapter names those paths relative to this root. It
    /// is never derived from `sdk_root` by walking upwards — guessing a parent
    /// directory is exactly the kind of search the adapter is built to avoid.
    deveco_root: Option<PathBuf>,
    project_environment: Option<ProjectEnvironmentHandle>,
    /// What one project load may read; private so the only way to change it is
    /// [`with_load_budget`](Self::with_load_budget), which keeps `new`'s
    /// signature and every existing construction site intact.
    load_budget: LoadBudget,
    /// How much one *step* of a stepped project build may read, and how many
    /// steps one message may advance it by.
    ///
    /// Private for the same reason `load_budget` is: the two halves are one
    /// policy, and a caller that changed only one of them would have a build
    /// whose per-step cost and per-message progress disagree.
    step_budget: BatchBudget,
    build_steps_per_message: usize,
    /// How often the message loop advances an in-flight project build on its
    /// own, with no client message to drive it.
    ///
    /// Private like the other two build-policy fields: the interval is one
    /// policy with them, and a caller that changed it in isolation would only
    /// be choosing how quickly a silent client's build settles. See
    /// [`with_build_tick`](Self::with_build_tick).
    build_tick: Duration,
    /// The runtime memory-statistics mode of this session.
    ///
    /// Private like the other policy fields: the level and its interval are one
    /// decision (a level with no interval would have to invent one, and an
    /// interval with no level is not a thing the session can act on), so they
    /// are set together through
    /// [`with_memory_stats`](Self::with_memory_stats).
    memory_stats: MemoryStats,
    /// The process-scope reader a memory-statistics snapshot uses, when the
    /// caller installed one.
    ///
    /// `None` — the default, and what every embedder gets — means the library's
    /// standard reader ([`crate::metrics::proc::StdProcessReader`]). `hapx serve
    /// lsp --experimental` installs its platform reader, because the OS and
    /// allocator calls are a process-boundary concern that belongs to the final
    /// binary. Private so the only way to set
    /// it is [`with_process_reader`](Self::with_process_reader), which keeps
    /// `new`'s signature and every existing construction site intact.
    process_reader: Option<ProcessReaderHandle>,
    /// How this session discovers the projects it serves.
    ///
    /// Private like the build policy: the preferences the command line
    /// supplied are set through [`with_discovery_preferences`](Self::with_discovery_preferences),
    /// and the final [`DiscoveryConfig`] is resolved at `initialize` by merging
    /// the client's `initializationOptions.hapx.discovery` underneath them.
    /// Only fields the command line actually named are pinned; the rest are
    /// still open for a client to supply.
    ///
    /// [`with_discovery`](Self::with_discovery) remains the all-fields-pinned
    /// builder for an embedder that hands over a resolved policy.
    discovery: DiscoveryPreferences,
    /// An explicit `.ets` grammar selection for this session, fixed at
    /// `initialize`.
    ///
    /// `None` means the project's `arkTSVersion` declaration decides per
    /// module. A value is the explicit CLI choice (which wins) or the client's
    /// `initializationOptions.hapx.languageMode`; it overrides the project's
    /// inferred mode for every ArkTS source root. Only `arkts` and `ets-static`
    /// are accepted here.
    language_mode: Option<LanguageMode>,
    /// The explicit `--project-path` roots, in the order the caller gave them.
    ///
    /// Separate from the preferences because an explicit project is not a
    /// discovery setting a client may supply: it is the CLI-only, authoritative
    /// project set. Explicit roots do not count against the automatic-discovery
    /// budget and may live outside every workspace root.
    explicit_projects: Vec<PathBuf>,
    /// The workspace roots the serving command line established, used when the
    /// client advertises no workspace of its own.
    ///
    /// `hapx serve lsp --experimental` sets this to the `<directory>` roots it
    /// resolved, and the standalone binary sets it to its `--project-root`; the
    /// language server then prefers the client's `workspaceFolders`, then its
    /// deprecated `rootUri`/`rootPath`, and falls back to this list. A client
    /// that says nothing therefore gets the workspace the command line named —
    /// which is what keeps an existing single-root launch working unchanged.
    workspace_roots: Vec<PathBuf>,
    /// The source-text backing policy of this session.
    ///
    /// Private like the other policy fields: the mode, its byte limit and the
    /// declared immutable roots are one decision, set together through
    /// [`with_backing_policy`](Self::with_backing_policy). The default is
    /// [`BackingPolicy::owned`], which publishes every closed file as an owned
    /// generation exactly as before.
    backing_policy: BackingPolicy,
    /// Bytes of mapped generations the loader may retain between reads (issue
    /// `0` — the default — retains nothing, so a mapping is released
    /// with its last reader and the default session's memory shape is
    /// unchanged.
    backing_cache_bytes: u64,
    /// The accounted-cache envelope of this native LSP session.
    memory_budget: crate::memory_budget::LspMemoryBudget,
    analysis_cache_bytes: Option<usize>,
    /// Whether this session owns a persistent public-surface index (,
    /// slice 2). Default `false`: no store is opened, no generation is loaded
    /// or built, and no index file is written.
    persistent_index: bool,
    /// Whether this session prints the effective discovery configuration and
    /// its outcome to stderr. `hapx serve lsp --verbose` sets it.
    ///
    /// stderr only: stdout belongs to the LSP frames, and the *client* hears
    /// only what it needs to — a detached session's degrade notice, sent as a
    /// `window/logMessage` at `initialize`. The full report is the operator's,
    /// so it stays here.
    verbose: bool,
    /// Where this session records the LSP protocol as JSONL, when the caller
    /// asked for a trace. `None` (the default) records nothing.
    ///
    /// Debug builds only: a release build has neither this field, nor the
    /// builder that sets it, nor the recorder behind it.
    #[cfg(debug_assertions)]
    trace_root: Option<PathBuf>,
}

/// How often the runtime memory-statistics sampler ticks, how deeply it reads
///  and which channel it logs on.
///
/// [`Level::Off`] is the default and the only mode in which no sampler exists at
/// all. The interval is the period between two collections of the same session;
/// the **last** configured interval wins, and the session's first tick is one
/// interval after the session becomes live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryStats {
    level: Level,
    interval: Duration,
    log: MemoryLog,
}

/// The channel a session's periodic memory summary is written to.
///
/// Both channels are rate-limited by the same interval and the same bounded
/// queue; they differ in what one entry carries and who receives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryLog {
    /// The client's LSP log: one bounded summary line per interval as a
    /// `window/logMessage` notification. The default, and what a client sees
    /// without asking for anything else.
    #[default]
    Protocol,
    /// stderr: the same summary line plus the whole structured document as one
    /// JSON line, for a session whose operator asked for the detail
    /// (`--verbose`). stdout is the protocol and never carries either.
    Jsonl,
}

impl MemoryLog {
    /// The stable spelling used in diagnostics and tests.
    pub const fn name(self) -> &'static str {
        match self {
            MemoryLog::Protocol => "protocol",
            MemoryLog::Jsonl => "jsonl",
        }
    }
}

/// The interval a session uses when it enables sampling without naming one.
///
/// Five seconds is a starting point, not a measured optimum: it is short enough
/// that an operator watching a session sees a trend during one interaction and
/// long enough that the collection cost is amortized. The contract records the
/// interval in the session summary so a report never has to guess it.
pub const DEFAULT_MEMORY_STATS_INTERVAL: Duration = Duration::from_secs(5);

impl MemoryStats {
    /// The default: off, with the default interval and the protocol log.
    pub const fn off() -> MemoryStats {
        MemoryStats {
            level: Level::Off,
            interval: DEFAULT_MEMORY_STATS_INTERVAL,
            log: MemoryLog::Protocol,
        }
    }

    /// A level and the interval it ticks at, logging on the protocol channel.
    ///
    /// A zero interval is replaced by
    /// [`DEFAULT_MEMORY_STATS_INTERVAL`]: a busy loop of snapshots is never what
    /// a caller means, and the caller who wants one sample per request has the
    /// explicit request for that.
    pub const fn new(level: Level, interval: Duration) -> MemoryStats {
        MemoryStats {
            level,
            interval: if interval.is_zero() {
                DEFAULT_MEMORY_STATS_INTERVAL
            } else {
                interval
            },
            log: MemoryLog::Protocol,
        }
    }

    /// The configured level.
    pub const fn level(&self) -> Level {
        self.level
    }

    /// The configured interval.
    pub const fn interval(&self) -> Duration {
        self.interval
    }

    /// The channel a periodic summary is written to.
    pub const fn log(&self) -> MemoryLog {
        self.log
    }

    /// The same mode, logged on `log`.
    ///
    /// The log channel is not a level: switching it changes where an
    /// already-configured summary goes, never how deeply the collection reads.
    pub const fn with_log(mut self, log: MemoryLog) -> MemoryStats {
        self.log = log;
        self
    }
}

impl Default for MemoryStats {
    fn default() -> MemoryStats {
        MemoryStats::off()
    }
}

impl ServerConfig {
    /// The three explicit roots, with the loader's default read budget.
    pub fn new(project_root: PathBuf, sdk_root: PathBuf, cache_root: PathBuf) -> Self {
        Self {
            workspace_roots: vec![project_root.clone()],
            project_root,
            sdk_root,
            cache_root,
            deveco_root: None,
            project_environment: None,
            load_budget: LoadBudget::default(),
            step_budget: BatchBudget::default(),
            build_steps_per_message: DEFAULT_BUILD_STEPS_PER_MESSAGE,
            build_tick: DEFAULT_BUILD_TICK,
            memory_stats: MemoryStats::off(),
            process_reader: None,
            backing_policy: BackingPolicy::owned(),
            backing_cache_bytes: 0,
            memory_budget: crate::memory_budget::LspMemoryBudget::default(),
            analysis_cache_bytes: None,
            persistent_index: false,
            discovery: DiscoveryPreferences::default(),
            language_mode: None,
            explicit_projects: Vec::new(),
            verbose: false,
            #[cfg(debug_assertions)]
            trace_root: None,
        }
    }

    /// Install the host's per-project toolchain/cache selection boundary.
    pub fn with_project_environment_resolver(
        mut self,
        resolver: Arc<dyn ProjectEnvironmentResolver>,
    ) -> Self {
        self.project_environment = Some(ProjectEnvironmentHandle::new(resolver));
        self
    }

    pub(crate) fn for_project(&self, root: &Path) -> Result<Self, String> {
        let mut config = self.clone();
        config.project_root = root.to_path_buf();
        if let Some(resolver) = &self.project_environment {
            let environment = resolver
                .resolve(root)
                .and_then(|environment| {
                    environment.validate()?;
                    Ok(environment)
                })
                .map_err(|reason| {
                    format!("failed to configure project {}: {reason}", root.display())
                })?;
            config.sdk_root = environment.sdk_root;
            config.cache_root = environment.cache_root;
            config.deveco_root = environment.deveco_root;
        }
        Ok(config)
    }

    /// Pin every discovery value to a resolved policy.
    ///
    /// An embedder that hands over a [`DiscoveryConfig`] means all of it, so
    /// none of it stays open for a client's `initialize` configuration to
    /// override. The command-line adapter uses
    /// [`with_discovery_preferences`](Self::with_discovery_preferences)
    /// instead, because it must remember which flags the operator actually
    /// wrote.
    pub fn with_discovery(mut self, discovery: DiscoveryConfig) -> Self {
        self.discovery = DiscoveryPreferences::from_config(&discovery);
        self.explicit_projects = discovery.explicit_projects().to_vec();
        self
    }

    /// Set the discovery values the command line supplied.
    ///
    /// Only the fields this record names are pinned; the client's
    /// `initializationOptions.hapx.discovery` fills the rest at `initialize`,
    /// and built-in defaults fill whatever neither names.
    pub fn with_discovery_preferences(mut self, preferences: DiscoveryPreferences) -> Self {
        self.discovery = preferences;
        self
    }

    /// Set the explicit `--project-path` roots.
    ///
    /// These are accurate project roots, not search entry points. They are
    /// validated by the discovery module at `initialize`, may live outside
    /// every workspace root, and do not count against the automatic-discovery
    /// budget.
    pub fn with_explicit_projects(mut self, explicit: Vec<PathBuf>) -> Self {
        self.explicit_projects = explicit;
        self
    }

    /// Set the explicit session-wide `.ets` grammar selection.
    ///
    /// `None` lets each module's project `arkTSVersion` declaration decide;
    /// `Some(ets-static)` forces static ETS and `Some(arkts)` forces ordinary
    /// ArkTS 1.1. The CLI sets this before `initialize`; the client's
    /// `initializationOptions.hapx.languageMode` fills it only when the CLI
    /// left it unset, so the command line wins.
    pub fn with_language_mode(mut self, mode: Option<LanguageMode>) -> Self {
        self.language_mode = mode;
        self
    }

    /// The explicit `.ets` grammar selection this session was configured with.
    pub fn language_mode(&self) -> Option<LanguageMode> {
        self.language_mode
    }

    /// The discovery values the command line supplied.
    pub fn discovery_preferences(&self) -> &DiscoveryPreferences {
        &self.discovery
    }

    /// The explicit `--project-path` roots.
    pub fn explicit_projects(&self) -> &[PathBuf] {
        &self.explicit_projects
    }

    /// The policy this session runs under, before a client configuration is
    /// merged in.
    ///
    /// This is the command-line/default half of the precedence rule. The
    /// session's effective policy comes from
    /// [`effective_discovery`](Self::effective_discovery), which puts the
    /// client's preferences underneath it.
    pub fn discovery(&self) -> DiscoveryConfig {
        self.discovery.resolve(self.explicit_projects.clone())
    }

    /// The effective policy once the client's preferences are merged.
    ///
    /// `client` is the record read from
    /// `initializationOptions.hapx.discovery`; a value the command line named
    /// wins, a value it left unset takes the client's, and a value neither
    /// names is the delivery default.
    pub fn effective_discovery(&self, client: &DiscoveryPreferences) -> DiscoveryConfig {
        client
            .clone()
            .over(self.discovery.clone())
            .resolve(self.explicit_projects.clone())
    }

    /// Set the workspace roots the command line established, used when the
    /// client advertises no workspace.
    ///
    /// An empty list means "no fallback root was named"; the server then keeps
    /// [`project_root`](Self::project_root) as the single fallback, so a caller
    /// cannot accidentally erase the root it was started with.
    pub fn with_workspace_roots(mut self, roots: Vec<PathBuf>) -> Self {
        if !roots.is_empty() {
            self.workspace_roots = roots;
        }
        self
    }

    /// The workspace roots used when the client advertises none.
    pub fn workspace_roots(&self) -> &[PathBuf] {
        &self.workspace_roots
    }

    /// Ask this session to print its effective discovery configuration and its
    /// outcome to stderr (debugging aid; stdout is the protocol stream).
    pub fn with_verbose(mut self, verbose: bool) -> Self {
        self.verbose = verbose;
        self
    }

    /// Whether this session prints its discovery configuration to stderr.
    pub fn verbose(&self) -> bool {
        self.verbose
    }

    /// Record the LSP protocol as JSONL below `root` for the life of this
    /// server, or record nothing when `root` is `None` (debug builds only).
    ///
    /// The caller owns the path policy: `hapx serve lsp` passes
    /// `<hapx logs>/lsp-trace` unless the user disabled the trace or overrode
    /// the directory with `--lsp-trace-dir`. The
    /// root is a *trace* root, not a session directory — the recorder creates
    /// one directory per project below it. A root that cannot be created does
    /// not fail the session: the recorder reports once on stderr, disables
    /// itself, and the server keeps answering.
    #[cfg(debug_assertions)]
    pub fn with_trace_root(mut self, root: Option<PathBuf>) -> Self {
        self.trace_root = root;
        self
    }

    /// The trace root this session records into, if any (debug builds only).
    #[cfg(debug_assertions)]
    pub fn trace_root(&self) -> Option<&std::path::Path> {
        self.trace_root.as_deref()
    }

    /// Supply the DevEco Studio root the configuration-schema adapter reads
    /// from.
    ///
    /// `hapx serve lsp --experimental` passes the toolchain root it already
    /// discovered, so the adapter never searches for one. An embedder that
    /// omits it gets no schema at all — the honest state, not an approximate
    /// one.
    pub fn with_deveco_root(mut self, root: Option<PathBuf>) -> Self {
        self.deveco_root = root;
        self
    }

    /// The DevEco Studio root the configuration-schema adapter reads from, when
    /// the caller supplied one.
    pub fn deveco_root(&self) -> Option<&std::path::Path> {
        self.deveco_root.as_deref()
    }

    /// Replace the read budget every project load of this server uses (roadmap
    /// R1 `R1-POLICY-RESIDUALS`, the load-budget entry).
    ///
    /// The initialize preload and every `arkts/reloadProject` forward this
    /// value to
    /// [`AnalysisHost::with_load_budget`](crate::analysis::host::AnalysisHost::with_load_budget),
    /// so a server embedding a very large tree can bound what one load reads.
    /// A budget the walk cannot satisfy truncates the load instead of failing
    /// it: the handshake still completes, and
    /// [`InputCompleteness::truncated`](crate::analysis::snapshot::InputCompleteness::truncated)
    /// reports the shortfall rather than hiding it.
    pub fn with_load_budget(mut self, budget: LoadBudget) -> Self {
        self.load_budget = budget;
        self
    }

    /// The read budget this server's project loads use.
    pub fn load_budget(&self) -> LoadBudget {
        self.load_budget
    }

    /// Replace how much one step of a stepped project build may read, and how
    /// many steps one message may advance it by.
    ///
    /// These two are one policy. [`step_budget`](Self::step_budget) is what one
    /// `step_project_build` call costs in provider reads, so it is what bounds
    /// how long one message can occupy the state owner;
    /// [`build_steps_per_message`](Self::build_steps_per_message) is how many of
    /// those a single message may run, so it is what bounds how long a request
    /// that *waits* for a build can wait. A test that wants a genuinely
    /// multi-message build over a small fixture shrinks both.
    ///
    /// `steps` must be at least 1: a bound of zero would let a request neither
    /// wait nor make progress, so every whole-project answer during a build
    /// would be refused no matter how small the project.
    pub fn with_step_budget(mut self, budget: BatchBudget, steps: usize) -> Self {
        assert!(
            steps >= 1,
            "a build must advance at least one step per message, or nothing ever finishes"
        );
        self.step_budget = budget;
        self.build_steps_per_message = steps;
        self
    }

    /// The per-step read budget a stepped build uses.
    pub fn step_budget(&self) -> BatchBudget {
        self.step_budget
    }

    /// How many build steps one message advances before it is answered.
    pub fn build_steps_per_message(&self) -> usize {
        self.build_steps_per_message
    }

    /// Replace how often the message loop advances an in-flight project build
    /// on its own, with no client message to drive it.
    ///
    /// The loop cannot advance a build only from inbound messages. The
    /// `workspace/didChangeWatchedFiles` branch never reaches `handle_message`
    /// — it enqueues into the watcher policy and starts the next iteration —
    /// and a client that sends nothing at all after `initialize` or
    /// `arkts/reloadProject` would leave the build suspended forever with its
    /// reload response owed. So while a build is in flight the loop waits at
    /// most this long before running **one** bounded build step, then re-checks
    /// inbound messages. The interval is the wait between steps, not the work
    /// one step may do: that bound is still [`step_budget`](Self::step_budget).
    ///
    /// A tick must be non-zero: a zero interval would leave the loop with no
    /// wait of its own to take and make its receive a spin.
    pub fn with_build_tick(mut self, tick: Duration) -> Self {
        assert!(
            !tick.is_zero(),
            "a build tick must be a positive interval, or the loop cannot wait on it"
        );
        self.build_tick = tick;
        self
    }

    /// The interval the message loop advances an in-flight build on.
    pub fn build_tick(&self) -> Duration {
        self.build_tick
    }

    /// Enable runtime memory statistics with `memory_stats`.
    ///
    /// [`Level::Off`] is the default and the only setting under which the
    /// session builds no sampler: no worker thread, no timer, no queue and no
    /// sink. A non-zero level builds exactly one sampler, and the state owner
    /// hands it one document per interval (an interval of zero is replaced by
    /// [`DEFAULT_MEMORY_STATS_INTERVAL`]).
    ///
    /// The level is a **read cost**, not a verbosity: `basic` reads only
    /// owner-accounted O(1) state plus one RSS system call, `detailed` adds the
    /// parse cache's O(entries) segment split, one allocator call and the
    /// counted-heap readings. `deep` is deliberately not a session mode — it is
    /// requested explicitly with the `arkts/runtimeStats` request, which is not
    /// on any request hot path.
    ///
    /// [`MemoryStats::log`] chooses the channel the periodic summary goes to;
    /// it changes nothing about what is read.
    pub fn with_memory_stats(mut self, memory_stats: MemoryStats) -> Self {
        self.memory_stats = memory_stats;
        self
    }

    /// The session's memory-statistics mode, off by default.
    pub fn memory_stats(&self) -> MemoryStats {
        self.memory_stats
    }

    /// Install the process-scope reader a memory-statistics snapshot uses.
    ///
    /// Called by the final binary, which owns the platform's foreign calls; see
    /// [`crate::metrics::proc`] for why the seam exists and what the library's
    /// default provides. A session that installs none is not degraded
    /// silently: the document reports the missing reading as `unavailable` with
    /// the reason the reader gives.
    pub fn with_process_reader(mut self, reader: Arc<dyn ProcessReader>) -> Self {
        self.process_reader = Some(ProcessReaderHandle::new(reader));
        self
    }

    /// The installed process-scope reader, or `None` for the library default.
    pub fn process_reader(&self) -> Option<&dyn ProcessReader> {
        self.process_reader
            .as_ref()
            .map(ProcessReaderHandle::reader)
    }

    /// Select the source-text backing policy of this session.
    ///
    /// [`BackingPolicy::owned`] is the default and leaves the loader unwrapped:
    /// every closed file is read into an owned generation exactly as it was
    /// before. A policy that maps wraps the session's provider in
    /// [`MappedLoaderIo`](crate::base_db::MappedLoaderIo), so the answer every
    /// query reads is still the same bytes; only the generation's backing and
    /// the accounting change.
    ///
    /// The value is fixed for the process. The host documents the residual
    /// `SIGBUS` hazard of `trusted-files` beside the option
    /// (`docs/arkts-lsp-design.md`).
    ///
    /// # The policy is stored verbatim
    ///
    /// This builder never canonicalizes the policy's immutable roots. A root
    /// passed to [`BackingPolicy::immutable_generations`] must already be a
    /// canonical absolute path (resolve `.`, `..` and symlinks with the
    /// standard library's path canonicalization): the loader matches roots with
    /// a literal `Path::starts_with` against absolute path keys, so a relative
    /// or symlinked spelling matches nothing and every file falls back to
    /// owned, counted as `not-an-immutable-generation` in the runtime
    /// statistics.
    /// `hapx serve lsp --backing-root` resolves and refuses bad roots at its
    /// startup boundary; this builder has no error channel, so its contract is
    /// documented and pinned by a test instead.
    pub fn with_backing_policy(mut self, policy: BackingPolicy) -> Self {
        self.backing_policy = policy;
        self
    }

    /// The source-text backing policy this session runs under.
    pub fn backing_policy(&self) -> &BackingPolicy {
        &self.backing_policy
    }

    /// Retain at most `bytes` of mapped generations between reads.
    ///
    /// `0` (the default) retains nothing. A non-zero budget only matters when
    /// [`backing_policy`](Self::backing_policy) maps; it changes recomputation,
    /// never an answer.
    pub fn with_backing_cache_bytes(mut self, bytes: u64) -> Self {
        self.backing_cache_bytes = bytes;
        self
    }

    /// The mapped-generation retention budget.
    pub fn backing_cache_bytes(&self) -> u64 {
        self.backing_cache_bytes
    }

    /// Replace the session's accounted-cache envelope.
    ///
    /// This changes retention only. A smaller envelope can increase
    /// recomputation and latency, but every feature keeps the same answer.
    /// Invalid envelopes are rejected before the server starts by
    /// [`validate_memory_budget`](Self::validate_memory_budget).
    pub fn with_memory_budget(mut self, budget: crate::memory_budget::LspMemoryBudget) -> Self {
        self.memory_budget = budget;
        self
    }

    /// Set the accounted-cache envelope from a user-supplied byte count.
    pub fn with_max_memory_bytes(self, bytes: usize) -> Self {
        self.with_memory_budget(crate::memory_budget::LspMemoryBudget::balanced(bytes))
    }

    /// The effective accounted-cache envelope.
    pub const fn memory_budget(&self) -> crate::memory_budget::LspMemoryBudget {
        match self.analysis_cache_bytes {
            Some(bytes) => self.memory_budget.with_analysis_cache_bytes(bytes),
            None => self.memory_budget,
        }
    }

    /// Validate the accounted-cache envelope before a session admits input.
    ///
    /// The command-line parser and `[lsp_host]` parser call the same contract
    /// earlier. This check is the last boundary for embedders that construct a
    /// [`ServerConfig`] directly, and it returns an initialization error rather
    /// than allowing a session to start with a private-input partition too
    /// small to answer useful requests.
    pub fn validate_memory_budget(&self) -> Result<(), String> {
        let budget = self.memory_budget();
        if budget.total_bytes() < crate::memory_budget::MIN_LSP_MEMORY_BYTES {
            return Err(format!(
                "the LSP memory envelope must be at least {} bytes; raise \
                 `--max-memory-bytes` or `[lsp_host] max_memory_bytes`",
                crate::memory_budget::MIN_LSP_MEMORY_BYTES
            ));
        }
        if budget
            .accounted_partition_bytes()
            .saturating_add(budget.unassigned_bytes())
            != budget.total_bytes()
        {
            return Err(
                "the LSP memory envelope partitions do not sum to the configured total".to_string(),
            );
        }
        Ok(())
    }

    /// Override the combined per-project analysis cache retention budget.
    /// Zero disables retention. `None` uses the analysis share of
    /// [`memory_budget`](Self::memory_budget). A non-zero override is clamped to
    /// that share, so it cannot push the session past its memory envelope.
    pub fn with_analysis_cache_bytes(mut self, bytes: Option<usize>) -> Self {
        self.analysis_cache_bytes = bytes;
        self
    }

    /// Enable the persistent public-surface index for this session (,
    /// slice 2).
    ///
    /// Off by default, and the default is structural: with `false` the session
    /// builds no index object, opens no store and performs no warm load. When
    /// on, the first successful project publication warms the store under
    /// [`persistent_index_root`](Self::persistent_index_root), and any
    /// validation failure rebuilds the generation from source exactly.
    pub fn with_persistent_index(mut self, enabled: bool) -> Self {
        self.persistent_index = enabled;
        self
    }

    /// Whether this session owns a persistent index.
    pub fn persistent_index(&self) -> bool {
        self.persistent_index
    }

    /// The store directory the persistent index uses: `surface-index` below
    /// [`cache_root`](Self::cache_root).
    ///
    /// One directory per session cache root, so two projects that share a
    /// cache never share a generation, and the path is derived from the cache
    /// the caller already owns rather than from a second option.
    pub fn persistent_index_root(&self) -> PathBuf {
        self.cache_root.join("surface-index")
    }
}

/// How many project-build steps one message advances by default.
///
/// Large enough that an ordinary project finishes inside the message that first
/// notices the build, and small enough that a pathologically large one cannot
/// hold the state owner for long. The wait a whole-project request pays is this
/// many [`BatchBudget`]s of provider reads.
pub const DEFAULT_BUILD_STEPS_PER_MESSAGE: usize = 8;

/// How long the message loop waits between autonomous build ticks:
/// [`DEFAULT_BUILD_TICK_MS`] milliseconds.
///
/// The delivery value. A silent client's build settles in one tick per
/// [`BatchBudget::default`] of provider reads, which is what makes a reload
/// answered without the client having to send anything after it; the interval
/// is deliberately shorter than the watcher policy's 75 ms debounce, so a build
/// in flight is never the activity the loop is slowest to return to, and long
/// enough that a build does not spin the receive.
pub const DEFAULT_BUILD_TICK: Duration = Duration::from_millis(DEFAULT_BUILD_TICK_MS);

/// [`DEFAULT_BUILD_TICK`] in milliseconds, and the unit the CLI flag uses
/// (`hapx serve lsp --build-tick-ms`,
/// `crates/hapx/src/lsp/native.rs::server_config`).
pub const DEFAULT_BUILD_TICK_MS: u64 = 25;

#[cfg(test)]
mod tests {
    use super::*;

    fn roots() -> (PathBuf, PathBuf, PathBuf) {
        (
            PathBuf::from("/workspace/app"),
            PathBuf::from("/opt/deveco/sdk"),
            PathBuf::from("/tmp/arkts-lsp"),
        )
    }

    #[test]
    fn the_load_budget_defaults_and_is_replaceable() {
        let (project_root, sdk_root, cache_root) = roots();
        let config = ServerConfig::new(project_root.clone(), sdk_root.clone(), cache_root.clone());
        assert_eq!(
            config.load_budget(),
            LoadBudget::default(),
            "a config that never set a budget uses the loader's default"
        );

        let budget = LoadBudget {
            max_files: 0,
            max_dirs: 3,
            max_rounds: 5,
            ..LoadBudget::default()
        };
        let bounded = config.with_load_budget(budget);
        assert_eq!(bounded.load_budget(), budget);
        assert_eq!(
            bounded,
            ServerConfig {
                project_root,
                sdk_root,
                cache_root,
                deveco_root: None,
                project_environment: None,
                load_budget: budget,
                step_budget: BatchBudget::default(),
                build_steps_per_message: DEFAULT_BUILD_STEPS_PER_MESSAGE,
                build_tick: DEFAULT_BUILD_TICK,
                memory_stats: MemoryStats::off(),
                process_reader: None,
                backing_policy: BackingPolicy::owned(),
                backing_cache_bytes: 0,
                memory_budget: crate::memory_budget::LspMemoryBudget::default(),
                analysis_cache_bytes: None,
                persistent_index: false,
                discovery: DiscoveryPreferences::default(),
                language_mode: None,
                explicit_projects: Vec::new(),
                workspace_roots: vec![PathBuf::from("/workspace/app")],
                verbose: false,
                #[cfg(debug_assertions)]
                trace_root: None,
            },
            "the budget is the only field the builder moves"
        );
    }

    #[test]
    fn the_session_memory_envelope_is_one_exact_partition_and_can_be_lowered() {
        let (project_root, sdk_root, cache_root) = roots();
        let default = ServerConfig::new(project_root, sdk_root, cache_root);
        assert_eq!(
            default.memory_budget(),
            crate::memory_budget::LspMemoryBudget::default()
        );
        assert_eq!(
            default.memory_budget().accounted_partition_bytes(),
            crate::memory_budget::DEFAULT_LSP_MEMORY_BYTES
        );

        let small = default.clone().with_max_memory_bytes(256 * 1024 * 1024);
        assert_eq!(small.memory_budget().total_bytes(), 256 * 1024 * 1024);
        assert_eq!(
            small.memory_budget().accounted_partition_bytes(),
            256 * 1024 * 1024
        );
        assert!(
            small.memory_budget().parse_cache_bytes() < default.memory_budget().parse_cache_bytes()
        );
        assert!(
            small.memory_budget().member_candidates_bytes()
                < default.memory_budget().member_candidates_bytes()
        );
    }

    #[test]
    fn a_session_envelope_below_the_useful_floor_is_a_diagnostic_error() {
        let (project_root, sdk_root, cache_root) = roots();
        let config = ServerConfig::new(project_root, sdk_root, cache_root)
            .with_max_memory_bytes(crate::memory_budget::MIN_LSP_MEMORY_BYTES - 1);
        let error = config
            .validate_memory_budget()
            .expect_err("an unusably small envelope is refused");
        assert!(error.contains("--max-memory-bytes"), "{error}");
        assert!(error.contains("max_memory_bytes"), "{error}");
    }

    /// The backing policy is stored verbatim: this builder has no startup
    /// boundary to canonicalize or refuse at, so its contract is the caller's
    /// canonical absolute paths.
    #[test]
    fn with_backing_policy_stores_roots_verbatim_and_requires_canonical_paths() {
        use crate::text::{BackingDecision, OwnedReason};

        let (project_root, sdk_root, cache_root) = roots();
        let source = project_root.join("entry/src/main/ets/pages/Index.ets");

        let literal = ServerConfig::new(project_root.clone(), sdk_root.clone(), cache_root.clone())
            .with_backing_policy(BackingPolicy::immutable_generations([PathBuf::from(".")]));
        assert_eq!(
            literal.backing_policy().immutable_roots(),
            [PathBuf::from(".")],
            "the builder must not rewrite the caller's spelling"
        );
        assert_eq!(
            literal.backing_policy().decide(&source),
            BackingDecision::Owned(OwnedReason::NotAnImmutableGeneration),
            "a relative root cannot match the loader's absolute path keys"
        );

        let canonical =
            ServerConfig::new(project_root.clone(), sdk_root.clone(), cache_root.clone())
                .with_backing_policy(BackingPolicy::immutable_generations([project_root.clone()]));
        assert_eq!(
            canonical.backing_policy().decide(&source),
            BackingDecision::Map,
            "the canonical absolute root is the documented contract"
        );

        #[cfg(unix)]
        {
            let temp = tempfile::tempdir().expect("temporary directory");
            let real = temp.path().join("real");
            std::fs::create_dir(&real).expect("create the canonical directory");
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&real, &link).expect("create the symlink");
            let linked = ServerConfig::new(real.clone(), sdk_root, cache_root)
                .with_backing_policy(BackingPolicy::immutable_generations([link]));
            assert_eq!(
                linked
                    .backing_policy()
                    .decide(&real.join("entry/src/main/ets/pages/Index.ets")),
                BackingDecision::Owned(OwnedReason::NotAnImmutableGeneration),
                "a symlink spelling is not the canonical target the loader sees"
            );
        }
    }

    /// The process-scope reader is a configuration input with a documented
    /// default, and a session that installs none is not silently degraded: the
    /// document says which reading is missing and why.
    #[test]
    fn the_process_reader_is_optional_and_installed_explicitly() {
        let (project_root, sdk_root, cache_root) = roots();
        let config = ServerConfig::new(project_root, sdk_root, cache_root);
        assert!(
            config.process_reader().is_none(),
            "the default is the library's standard reader, not an installed one"
        );

        #[derive(Debug)]
        struct FixedReader;
        impl crate::metrics::proc::ProcessReader for FixedReader {
            fn pid(&self) -> u32 {
                7
            }
            fn rss_bytes(&self) -> Result<u64, String> {
                Ok(4096)
            }
            fn heap_in_use_bytes(&self) -> Result<u64, String> {
                Err("no allocator statistics".to_owned())
            }
        }

        let installed = config.clone().with_process_reader(Arc::new(FixedReader));
        let reader = installed.process_reader().expect("a reader is installed");
        assert_eq!(reader.pid(), 7);
        assert_eq!(reader.rss_bytes(), Ok(4096));
        assert!(reader.heap_in_use_bytes().is_err());
        // A clone carries the same reader; a fresh configuration carries none.
        assert_eq!(installed.clone(), installed);
        assert_ne!(installed, config);
    }

    /// The stepped-build policy is one pair, set together, and a zero step
    /// bound is rejected rather than silently making every build unfinishable
    #[test]
    fn the_step_budget_is_one_policy() {
        let (project_root, sdk_root, cache_root) = roots();
        let config = ServerConfig::new(project_root, sdk_root, cache_root);
        assert_eq!(config.step_budget(), BatchBudget::default());
        assert_eq!(
            config.build_steps_per_message(),
            DEFAULT_BUILD_STEPS_PER_MESSAGE
        );

        let tiny = BatchBudget {
            files: 1,
            dirs: 1,
            bytes: 1,
        };
        let bounded = config.with_step_budget(tiny, 1);
        assert_eq!(bounded.step_budget(), tiny);
        assert_eq!(bounded.build_steps_per_message(), 1);

        let panicked = std::panic::catch_unwind(|| {
            ServerConfig::new(
                PathBuf::from("/workspace/app"),
                PathBuf::from("/opt/deveco/sdk"),
                PathBuf::from("/tmp/arkts-lsp"),
            )
            .with_step_budget(tiny, 0)
        });
        assert!(
            panicked.is_err(),
            "a zero step bound is rejected: nothing would ever finish"
        );
    }

    /// The autonomous build tick defaults to the delivery interval, is
    /// replaceable, and a zero interval is rejected rather than leaving the
    /// loop with no wait of its own.
    #[test]
    fn the_build_tick_defaults_and_is_replaceable() {
        let (project_root, sdk_root, cache_root) = roots();
        let config = ServerConfig::new(project_root, sdk_root, cache_root);
        assert_eq!(config.build_tick(), DEFAULT_BUILD_TICK);

        let custom = config.with_build_tick(Duration::from_millis(3));
        assert_eq!(custom.build_tick(), Duration::from_millis(3));

        let panicked = std::panic::catch_unwind(|| {
            ServerConfig::new(
                PathBuf::from("/workspace/app"),
                PathBuf::from("/opt/deveco/sdk"),
                PathBuf::from("/tmp/arkts-lsp"),
            )
            .with_build_tick(Duration::ZERO)
        });
        assert!(
            panicked.is_err(),
            "a zero tick is rejected: the loop would have no wait to take"
        );
    }

    #[test]
    fn the_deveco_root_is_absent_until_it_is_supplied() {
        let (project_root, sdk_root, cache_root) = roots();
        let config = ServerConfig::new(project_root, sdk_root, cache_root);
        assert_eq!(
            config.deveco_root(),
            None,
            "no schema root means no schema, not a guessed one"
        );

        let with_root = config.with_deveco_root(Some(PathBuf::from("/opt/deveco/ide")));
        assert_eq!(
            with_root.deveco_root(),
            Some(std::path::Path::new("/opt/deveco/ide"))
        );
        assert_eq!(
            with_root.with_deveco_root(None).deveco_root(),
            None,
            "the root can be taken away again"
        );
    }

    /// The discovery policy defaults to the delivery values and is replaceable
    /// as one value.
    #[test]
    fn the_discovery_policy_defaults_and_is_replaceable() {
        let (project_root, sdk_root, cache_root) = roots();
        let config = ServerConfig::new(project_root.clone(), sdk_root, cache_root);

        assert_eq!(config.discovery().mode(), DiscoveryMode::Auto);
        assert_eq!(config.discovery().scan_depth(), DEFAULT_SCAN_DEPTH);
        assert_eq!(config.discovery().max_projects(), DEFAULT_MAX_PROJECTS);
        assert!(config.discovery().explicit_projects().is_empty());
        assert_eq!(config.workspace_roots(), [project_root]);
        assert!(!config.verbose());

        let discovery = DiscoveryConfig::new(
            DiscoveryMode::Explicit,
            3,
            4,
            vec![PathBuf::from("/w/one"), PathBuf::from("/w/two")],
        )
        .unwrap();
        let replaced = config
            .with_discovery(discovery.clone())
            .with_workspace_roots(vec![PathBuf::from("/w")])
            .with_verbose(true);
        assert_eq!(replaced.discovery(), discovery);
        assert_eq!(replaced.workspace_roots(), [PathBuf::from("/w")]);
        assert!(replaced.verbose());
        assert!(replaced.discovery().has_explicit_projects());
    }

    /// An empty workspace-root list does not erase the root the config was
    /// built with, so no caller can leave a session rootless by accident.
    #[test]
    fn an_empty_workspace_root_list_keeps_the_configured_root() {
        let (project_root, sdk_root, cache_root) = roots();
        let config = ServerConfig::new(project_root.clone(), sdk_root, cache_root)
            .with_workspace_roots(Vec::new());
        assert_eq!(config.workspace_roots(), [project_root]);
    }

    /// A client's initialization configuration supplies only the values the
    /// command line left unset; the command line always wins.
    #[test]
    fn client_preferences_fill_only_what_the_command_line_left_unset() {
        let client = DiscoveryPreferences::from_initialize_options(Some(&serde_json::json!({
            "hapx": { "discovery": { "mode": "explicit", "scanDepth": 2, "maxProjects": 4 } }
        })))
        .unwrap();
        assert_eq!(client.mode(), Some(DiscoveryMode::Explicit));
        assert_eq!(client.scan_depth(), Some(2));
        assert_eq!(client.max_projects(), Some(4));

        // The command line named the mode only: the client's budgets apply.
        let cli = DiscoveryPreferences::new(Some(DiscoveryMode::OnDemand), None, None).unwrap();
        let (project_root, sdk_root, cache_root) = roots();
        let config = ServerConfig::new(project_root, sdk_root, cache_root)
            .with_discovery_preferences(cli)
            .with_explicit_projects(vec![PathBuf::from("/w/app")]);
        let effective = config.effective_discovery(&client);
        assert_eq!(effective.mode(), DiscoveryMode::OnDemand, "CLI wins");
        assert_eq!(effective.scan_depth(), 2, "client fills the depth");
        assert_eq!(effective.max_projects(), 4, "client fills the budget");
        assert_eq!(
            effective.explicit_projects(),
            [PathBuf::from("/w/app")],
            "explicit roots are CLI-only and always carried"
        );

        // Nothing from either source: the delivery defaults apply.
        let empty = ServerConfig::new(
            PathBuf::from("/w"),
            PathBuf::from("/s"),
            PathBuf::from("/c"),
        )
        .effective_discovery(&DiscoveryPreferences::default());
        assert_eq!(empty.mode(), DiscoveryMode::Auto);
        assert_eq!(empty.scan_depth(), DEFAULT_SCAN_DEPTH);
        assert_eq!(empty.max_projects(), DEFAULT_MAX_PROJECTS);
    }

    /// A client configuration is validated strictly: a typo must be an error,
    /// not a silently ignored setting.
    #[test]
    fn a_client_discovery_configuration_is_validated() {
        for (options, needle) in [
            (
                serde_json::json!({ "hapx": { "discovery": { "mode": "sometimes" } } }),
                "not a discovery mode",
            ),
            (
                serde_json::json!({ "hapx": { "discovery": { "scanDepth": -1 } } }),
                "scanDepth",
            ),
            (
                serde_json::json!({ "hapx": { "discovery": { "maxProjects": 0 } } }),
                "max-projects",
            ),
            (
                serde_json::json!({ "hapx": { "discovery": { "scan_dept": 4 } } }),
                "scan_dept",
            ),
            (
                serde_json::json!({ "hapx": { "discovery": 4 } }),
                "must be an object",
            ),
            (
                serde_json::json!(4),
                "initializationOptions must be an object",
            ),
            (
                serde_json::json!({ "hapx": 4 }),
                "initializationOptions.hapx must be an object",
            ),
        ] {
            let error = DiscoveryPreferences::from_initialize_options(Some(&options))
                .unwrap_err()
                .to_string();
            assert!(error.contains(needle), "{needle:?} missing from {error}");

            // A server must refuse the value at `initialize`, not guess.
            let (project_root, sdk_root, cache_root) = roots();
            let config = ServerConfig::new(project_root, sdk_root, cache_root);
            assert!(
                config.discovery_preferences().is_empty(),
                "no preference is invented from an invalid client value"
            );
        }

        // An absent, JSON-null or foreign namespace is not a preference at all.
        for options in [
            None,
            Some(serde_json::json!(null)),
            Some(serde_json::json!({ "hapx": {} })),
            Some(serde_json::json!({ "hapx": null })),
            Some(serde_json::json!({ "other": { "discovery": {} } })),
        ] {
            assert!(
                DiscoveryPreferences::from_initialize_options(options.as_ref())
                    .unwrap()
                    .is_empty()
            );
        }
    }

    /// A zero automatic-discovery budget is refused at construction: silently
    /// loading no project would be indistinguishable from "no project here".
    #[test]
    fn a_zero_project_budget_is_refused() {
        let error = DiscoveryConfig::new(DiscoveryMode::Auto, DEFAULT_SCAN_DEPTH, 0, Vec::new())
            .unwrap_err()
            .to_string();
        assert!(error.contains("max-projects"), "{error}");
        assert!(error.contains("explicit"), "{error}");

        assert!(
            DiscoveryConfig::new(DiscoveryMode::Auto, 0, 1, Vec::new()).is_ok(),
            "a scan depth of zero is legal: it inspects the workspace root only"
        );
    }

    /// The mode's command-line spelling round-trips, and an unknown value is
    /// refused with the accepted set named.
    #[test]
    fn discovery_modes_round_trip_their_names() {
        for mode in [
            DiscoveryMode::Auto,
            DiscoveryMode::OnDemand,
            DiscoveryMode::Explicit,
        ] {
            assert_eq!(mode.name().parse::<DiscoveryMode>().unwrap(), mode);
        }
        let error = "sometimes"
            .parse::<DiscoveryMode>()
            .unwrap_err()
            .to_string();
        assert!(error.contains("on-demand"), "{error}");
    }

    /// Only `auto` scans downward, so only `auto` has an effective scan depth:
    /// the other modes report the inert value rather than pretending to use it.
    #[test]
    fn only_auto_has_an_effective_scan_depth() {
        let auto = DiscoveryConfig::new(DiscoveryMode::Auto, 5, 2, Vec::new()).unwrap();
        assert_eq!(auto.effective_scan_depth(), Some(5));
        assert!(auto.mode().scans_downward());
        assert!(auto.mode().auto_discovers());

        for mode in [DiscoveryMode::OnDemand, DiscoveryMode::Explicit] {
            let config = DiscoveryConfig::new(mode, 5, 2, Vec::new()).unwrap();
            assert_eq!(config.effective_scan_depth(), None, "{mode}");
            assert_eq!(mode.auto_discovers(), mode != DiscoveryMode::Explicit);
        }
    }

    #[test]
    fn initialize_language_mode_is_optional_and_strictly_read() {
        use serde_json::json;

        assert_eq!(language_mode_from_initialize_options(None), Ok(None));
        assert_eq!(
            language_mode_from_initialize_options(Some(&json!(null))),
            Ok(None)
        );
        assert_eq!(
            language_mode_from_initialize_options(Some(&json!({ "capabilities": {} }))),
            Ok(None)
        );
        assert_eq!(
            language_mode_from_initialize_options(Some(&json!({
                "hapx": { "languageMode": "ets-static" }
            }))),
            Ok(Some(LanguageMode::EtsStatic))
        );
        assert_eq!(
            language_mode_from_initialize_options(Some(&json!({
                "hapx": { "languageMode": "arkts" }
            }))),
            Ok(Some(LanguageMode::ArkTs))
        );
        assert_eq!(
            language_mode_from_initialize_options(Some(&json!({
                "hapx": { "languageMode": null }
            }))),
            Ok(None)
        );
        assert!(
            language_mode_from_initialize_options(Some(&json!({
                "hapx": { "languageMode": "ets" }
            })))
            .is_err(),
            "an unknown mode is refused, not silently ignored"
        );
        assert!(
            language_mode_from_initialize_options(Some(&json!({
                "hapx": { "languageMode": "typescript" }
            })))
            .is_err(),
            "this option selects the `.ets` grammar only"
        );
        assert!(
            language_mode_from_initialize_options(Some(&json!({
                "hapx": { "languageMode": 1 }
            })))
            .is_err()
        );
        assert!(
            language_mode_from_initialize_options(Some(&json!({
                "hapx": { "languageMode": "ets-static" },
                "editor": true
            })))
            .is_ok(),
            "unrelated initialize options stay untouched"
        );
    }

    #[test]
    fn an_explicit_language_mode_is_part_of_the_session_configuration() {
        let config = ServerConfig::new(
            PathBuf::from("/workspace/app"),
            PathBuf::from("/sdk"),
            PathBuf::from("/cache"),
        );
        assert_eq!(config.language_mode(), None);
        let config = config.with_language_mode(Some(LanguageMode::EtsStatic));
        assert_eq!(config.language_mode(), Some(LanguageMode::EtsStatic));
        let config = config.with_language_mode(Some(LanguageMode::ArkTs));
        assert_eq!(config.language_mode(), Some(LanguageMode::ArkTs));
    }
}
