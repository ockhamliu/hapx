use std::path::PathBuf;

use clap::{Args, ColorChoice, Parser, Subcommand};
use clap_complete::ArgValueCompleter;

use crate::commands::{
    agent::AgentArgs,
    build::BuildArgs,
    check::CheckArgs,
    code::CodeArgs,
    config::ConfigArgs,
    device::DeviceArgs,
    doc::DocArgs,
    emulator::EmulatorArgs,
    exec::ExecArgs,
    fmt::FmtArgs,
    install::InstallArgs,
    lint::LintArgs,
    metadata::MetadataArgs,
    new::NewArgs,
    run::RunArgs,
    self_command::SelfArgs,
    serve::ServeArgs,
    shellenv::CompletionArgs,
    sync::SyncArgs,
    template::TemplateArgs,
    toolchain::{ToolchainArgs, complete_toolchains},
    ui::UiArgs,
    uninstall::UninstallArgs,
};

#[cfg(debug_assertions)]
use crate::commands::debug::DebugArgs;

/// The `--version` line: the package version **and** the build profile.
///
/// The profile is part of the binary's public identity, not a path guess: the
///  reference-machine harness reads it to refuse a release harness pointed
/// at a debug server. `env!`/`cfg!` keep it a compile-time constant.
pub const VERSION: &str = if cfg!(debug_assertions) {
    concat!(env!("CARGO_PKG_VERSION"), " (debug)")
} else {
    concat!(env!("CARGO_PKG_VERSION"), " (release)")
};

#[derive(Parser, Debug)]
#[command(
    name = "hapx",
    about = "The HarmonyOS app development CLI tool built for you and AI agents.",
    version = VERSION,
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args, Debug, Clone)]
pub struct GlobalArgs {
    /// Print resolved tools and every external command before execution
    #[arg(long, global = true, help_heading = "Output control")]
    pub verbose: bool,
    /// Reduce non-essential output across commands
    #[arg(short, long, global = true, help_heading = "Output control")]
    pub quiet: bool,
    /// Controls when to use color
    #[arg(
        long,
        global = true,
        value_enum,
        default_value_t = ColorChoice::Auto,
        help_heading = "Output control"
    )]
    pub color: ColorChoice,
    /// DevEco Studio or Command Line Tools toolchain, by its exact, case-sensitive registered name (run `hapx toolchain list` for the selectable names)
    #[arg(
        long,
        global = true,
        value_name = "NAME",
        add = ArgValueCompleter::new(complete_toolchains),
        help_heading = "Project and toolchain"
    )]
    pub toolchain: Option<String>,
    // The field is deliberately not named `directory`: `agent skill link` and
    // `agent skill copy` take a *positional* directory, and clap derives both
    // argument ids from the field name. With one shared id the positional value
    // was also adopted as the global working directory, so a relative skill
    // destination was resolved below itself. The user-facing flag
    // and value name are unchanged.
    /// Change to this directory before running the command
    #[arg(
        short = 'C',
        long = "directory",
        global = true,
        value_name = "DIR",
        value_hint = clap::ValueHint::DirPath,
        help_heading = "Project and toolchain"
    )]
    pub change_directory: Option<PathBuf>,
    /// The `.ets` grammar: `ets-static` selects the explicit static ETS mode and `arkts` keeps ordinary ArkTS 1.1. Omitted, each project's `arkTSVersion` declaration decides. Applies to `check`, `code`, `fmt` and the native LSP; other commands accept it but do not parse `.ets`
    #[arg(
        long = "lang",
        global = true,
        value_enum,
        value_name = "LANG",
        help_heading = "Project and toolchain"
    )]
    pub language_mode: Option<LanguageModeChoice>,
    #[command(flatten)]
    pub perf: PerfArgs,
    #[command(flatten)]
    pub proxy: ProxyArgs,
}

/// The explicit `.ets` grammars `hapx --lang` can select.
///
/// Only the ordinary ArkTS grammar and the static ETS opt-in are selectable:
/// TypeScript and JavaScript are decided by the file's own language, never by
/// this flag. `ets-static` is never inferred from the `.ets` extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum LanguageModeChoice {
    #[value(name = "arkts")]
    ArkTs,
    #[value(name = "ets-static")]
    EtsStatic,
}

impl LanguageModeChoice {
    /// The parser mode this choice names.
    pub const fn language_mode(self) -> arkts_lsp::syntax::LanguageMode {
        match self {
            Self::ArkTs => arkts_lsp::syntax::LanguageMode::ArkTs,
            Self::EtsStatic => arkts_lsp::syntax::LanguageMode::EtsStatic,
        }
    }
}

// The on-demand performance-capture flags, shared by every subcommand.
//
// `--perf-record` is opt-in: leaving it out starts no sampler thread, no helper
// process and no report. A bare `--perf-record` selects the documented default
// `cpu,memory`; an explicit selection must use `=`, which is why
// `require_equals` is set — `hapx --perf-record build` must not swallow the
// subcommand as a value. There is deliberately no `default_value`: a default
// would turn capture on for every run.
//
// `--perf-output` names the report **file** only. There is no directory form
// and no path-shape inference: a directory, an empty path and a non-`.zip`
// name are refused. The path depends on `--perf-record`, so clap reports the
// missing flag rather than silently ignoring an output path.
//
// These are advanced options: short help omits them and points at `--help`.
#[derive(Args, Clone, Debug, Default)]
pub struct PerfArgs {
    /// Record a performance report for this run (bare: cpu,memory)
    ///
    /// Opt-in only: omitting it starts no sampler thread, no helper process and
    /// no report. An explicit list must use `=`, so `hapx --perf-record build`
    /// never swallows the subcommand as a value.
    #[arg(
        long = "perf-record",
        global = true,
        value_name = "KINDS",
        value_delimiter = ',',
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "cpu,memory",
        value_enum,
        help_heading = "Performance",
        hide_short_help = true
    )]
    pub perf_record: Option<Vec<PerfKind>>,
    /// Write the performance report to this file (requires --perf-record)
    ///
    /// The report is a ZIP file. A directory, an empty path or a non-`.zip`
    /// name is refused before any work starts; the path cannot be supplied
    /// without `--perf-record`.
    #[arg(
        long = "perf-output",
        global = true,
        value_name = "FILE",
        requires = "perf_record",
        value_hint = clap::ValueHint::FilePath,
        help_heading = "Performance",
        hide_short_help = true
    )]
    pub perf_output: Option<PathBuf>,
}

/// The capture kinds `--perf-record` accepts.
///
/// Ordering is the report's canonical order (`cpu` before `memory`), so a
/// repeated or reordered selection always resolves to the same set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub enum PerfKind {
    Cpu,
    Memory,
}

impl PerfKind {
    /// The stable identifier the report and its messages use.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Memory => "memory",
        }
    }
}

// Proxy selection flags, shared by every subcommand.
//
// `--proxy` applies one HTTP proxy to both HTTP and HTTPS targets; a standard
// `http_proxy`/`https_proxy`/`all_proxy` environment variable can still give
// each protocol its own endpoint when no hapx-level layer is configured. The
// bypass list is always read from `no_proxy`/`NO_PROXY`, never from these
// flags: `--no-proxy` disables proxying entirely instead of adding a bypass.
//
// These are advanced options: short help omits them and points at `--help`.
#[derive(Args, Clone, Default)]
pub struct ProxyArgs {
    /// Proxy URL for network tools, e.g. http://proxy.example:8080
    #[arg(
        long,
        global = true,
        value_name = "URL",
        help_heading = "Network",
        hide_short_help = true
    )]
    pub proxy: Option<String>,
    /// Proxy authentication scheme
    #[arg(
        long = "proxy-auth",
        global = true,
        value_enum,
        value_name = "SCHEME",
        help_heading = "Network",
        hide_short_help = true
    )]
    pub proxy_auth: Option<ProxyAuthChoice>,
    /// Proxy user name
    #[arg(
        long = "proxy-user",
        global = true,
        value_name = "USER",
        help_heading = "Network",
        hide_short_help = true
    )]
    pub proxy_user: Option<String>,
    /// Proxy password (prefer HAPX_PROXY_PASSWORD)
    #[arg(
        long = "proxy-password",
        global = true,
        value_name = "PASSWORD",
        help_heading = "Network",
        hide_short_help = true
    )]
    pub proxy_password: Option<String>,
    /// NTLM domain (requires --proxy-auth ntlm)
    #[arg(
        long = "proxy-domain",
        global = true,
        value_name = "DOMAIN",
        help_heading = "Network",
        hide_short_help = true
    )]
    pub proxy_domain: Option<String>,
    /// Disable all proxying, removing inherited proxy variables from tools
    #[arg(
        long = "no-proxy",
        global = true,
        help_heading = "Network",
        hide_short_help = true
    )]
    pub no_proxy: bool,
}

/// The two authentication schemes the command line accepts.
///
/// `Basic` travels in the proxy URL each tool receives. `Ntlm` cannot: it is a
/// connection-oriented challenge-response, so hapx runs a loopback forwarder
/// and gives tools its anonymous URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ProxyAuthChoice {
    Basic,
    Ntlm,
}

/// Debug output never carries a proxy password or a credential-bearing URL.
impl std::fmt::Debug for ProxyArgs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProxyArgs")
            .field("proxy", &self.proxy.as_ref().map(|_| "<configured>"))
            .field("proxy_auth", &self.proxy_auth)
            .field(
                "proxy_user",
                &self.proxy_user.as_ref().map(|_| "<configured>"),
            )
            .field(
                "proxy_password",
                &self.proxy_password.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "proxy_domain",
                &self.proxy_domain.as_ref().map(|_| "<configured>"),
            )
            .field("no_proxy", &self.no_proxy)
            .finish()
    }
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Build a HarmonyOS project
    Build(BuildArgs),
    /// Install the project's dependencies and synchronize its build
    /// configuration, without compiling
    ///
    /// A run executes the selected toolchain's own `ohpm install --all` and
    /// Hvigor `--sync`, in that order, and then verifies the required project
    /// inputs and the products it can observe. Success means the dependencies
    /// are installed and the build configuration is synchronized; it is **not**
    /// a compilation result and does not claim the project builds.
    ///
    /// `--product`, `--modules` and `--build-mode` are the same engineering
    /// selection `hapx build` accepts, with the same defaults and validation.
    /// The official installation and synchronization are project-wide:
    /// `--modules` narrows what a later compilation prepares and builds, not
    /// what `ohpm install --all` installs or what Hvigor synchronizes.
    ///
    /// This command writes. It may use the network, run package/build scripts,
    /// write tool-managed artifacts and update the project's lockfile. It does
    /// not delete `oh_modules`, lockfiles, caches, sources or an external
    /// toolchain, it never assembles or packages, and a failed or cancelled run
    /// exits non-zero so a retry starts from the tools' own state.
    Sync(SyncArgs),
    /// Clean project build outputs
    Clean,
    /// Read, persist or locate hapx configuration
    Config(ConfigArgs),
    /// Inspect and reset hapx's local application data
    #[command(name = "self")]
    SelfManagement(SelfArgs),
    /// Build, deploy, and run selected modules on a connected device
    Run(RunArgs),
    /// Build and install selected modules without starting an Ability
    Install(InstallArgs),
    /// Uninstall an application or selected modules from a connected device
    Uninstall(UninstallArgs),
    /// Manage connected devices
    Device(DeviceArgs),
    /// Manage emulator instances
    Emulator(EmulatorArgs),
    /// Inspect and control the device UI
    Ui(UiArgs),
    /// Manage DevEco Studio and Command Line Tools toolchains
    Toolchain(ToolchainArgs),
    /// Run a toolchain tool, forwarding arguments unchanged
    Exec(ExecArgs),
    /// Format HarmonyOS source and configuration in place
    ///
    /// By default this writes. `--check` reports differences without writing
    /// and exits 1 when any file would change; `--list-different` prints the
    /// stable project-relative paths and implies check.
    ///
    /// Selection follows: `--project-path DIR` or upward discovery
    /// from the effective working directory (after `-C`), `--modules` by
    /// build-profile name (comma-separated or repeated), `--all`, or explicit
    /// PATH values relative to the effective working directory. There is no
    /// style-file discovery and no `--config`; the verified backends supply
    /// their corpus-fixed defaults.
    ///
    /// Exit codes: 0 clean/success, 1 check differences or a read/format/write
    /// failure, 2 usage error. A run validates every candidate before writing
    /// the first file; a write failure reports the written and not-written sets.
    Fmt(FmtArgs),
    /// Scaffold a new HarmonyOS application project
    New(NewArgs),
    /// Inspect bundled project templates
    Template(TemplateArgs),
    /// Manage integrations with AI coding agents
    Agent(AgentArgs),
    /// Run the code linter
    Lint(LintArgs),
    /// Check the selected project context with the in-process native analysis
    ///
    /// The check runs the self-developed configuration/ArkTS analysis as a
    /// library, sharing its parser and diagnostics with the LSP. It never runs
    /// `ohpm`, Hvigor, `node`, `java` or a compiler, and never starts an LSP
    /// server. `--product`, `--modules` and `--build-mode` are the shared build
    /// selection (defaults: `default`, that product's effective modules,
    /// `debug`), so the check and the build cannot disagree about what was
    /// selected. It installs nothing: `--registry` belongs to dependency
    /// preparation and is accepted only to be refused with a usage error.
    ///
    /// Exit 0 means "the run completed within the implemented scope and found
    /// no diagnostic at or above `--fail-on`" (default `error`). It is not a
    /// claim that the project compiles: the JSON/SARIF document lists the
    /// unsupported capabilities. A missing SDK still produces configuration
    /// and syntax diagnostics, but the run is incomplete (exit 3) because the
    /// SDK-dependent rules did not run.
    ///
    /// The analysis target set is the native core's project-wide scope:
    /// `--product` and `--modules` are validated and reported, but they do not
    /// yet narrow which source files are diagnosed, so an error in another
    /// product's exclusive source can still fail the run.
    ///
    /// Exit codes: 0 complete and no policy failure, 1 complete and at least
    /// one diagnostic reached `--fail-on`, 2 usage/discovery/selection error
    /// (nothing ran), 3 incomplete (cancelled, missing/unknown SDK, a failed
    /// input read, a required project input that could not be read/parsed, or a
    /// skipped stage).
    ///
    /// The former analysis stage-prefix and loader-budget options remain
    /// removed: the stage prefix is fixed to the broadest implemented set and
    /// the loader budget is internal policy. See `docs/commands.md#check` for the
    /// contract and migration; use `arkts_check` for the low-level analysis
    /// stages.
    ///
    /// Progress is reported on stderr and follows the run's real phases:
    /// `Initializing`, `Loading project`, `Planning checks (N targets)`,
    /// `Checking targets N/M` and `Finalizing results` on a terminal, or
    /// bounded plain-text phase lines under `--verbose` on a non-TTY.
    /// `--quiet` suppresses progress and streaming. Human output streams each
    /// completed file's block to stdout while the run proceeds; the final
    /// rendering contains only the diagnostics the stream did not deliver, so
    /// every diagnostic appears once. `--stream-diagnostics` is a
    /// compatibility alias and changes nothing. A machine format's stdout is
    /// exactly its document, byte-identical with or without progress.
    ///
    /// `--watch` is opt-in and reuses the one-shot native plan and in-process
    /// analysis for every round; no external tool runs. `--json` becomes the
    /// versioned `hapx-check-watch/2` event stream (each round's `result` is a
    /// `hapx-check/3` document, and `--jq` filters events), and `--sarif` is
    /// refused because a watch cannot produce one complete SARIF log. A
    /// failed or incomplete round keeps watching; Ctrl-C stops the run and
    /// exits 3.
    ///
    /// A run installs a cooperative Ctrl-C handler: the first Ctrl-C stops the
    /// check at its next checkpoint and exits 3 rather than dying mid-report.
    /// The handler is one signal wide, so a second Ctrl-C reaches the default
    /// disposition and terminates the process.
    Check(CheckArgs),
    /// Query source declarations through the language analysis
    ///
    /// Five queries share one output contract: `hover`, `definition`,
    /// `references`, `symbols` and `symbol`. The first three target a file
    /// position (`FILE --at LINE:COL`, 1-based lines and columns counted in
    /// Unicode scalar values) or one declaration named with `--symbol NAME`;
    /// the two forms are mutually exclusive. A name target is exact, reuses the
    /// declaration index and accepts the same `--file`, `--module`, `--kind`,
    /// `--owner` and `--scope` constraints; zero or several matches answer the
    /// candidate list instead of choosing one. `symbols` takes a file;
    /// `symbol NAME` searches declarations project-wide (exact by default,
    /// project source scope by default, with `--kind`, `--file`, `--module`,
    /// `--owner`, `--scope` and `--fuzzy` as explicit filters).
    ///
    /// The default backend starts one temporary DevEco `standardIndex.js`
    /// session, opens the target file, asks the query and stops the session
    /// again. `--experimental` instead queries the in-process native analysis
    /// over a frozen snapshot; it never falls back to the other backend.
    /// `--symbol` requires `--experimental` because the declaration resolution
    /// and the query must read the same snapshot; the DevEco backend answers
    /// `unsupported` for it. `--content-stdin` overlays the file content once
    /// without writing it.
    ///
    /// `--json` emits the versioned `hapx-code-query/1` document and `--jq`
    /// filters it; stdout carries only the result, while warnings, verbose
    /// command lines and external-server stderr stay on stderr.
    ///
    /// Exit codes: 0 complete answer (including an explicit empty answer), 1
    /// incomplete or cancelled answer, 2 usage/discovery/position error with
    /// nothing on stdout, 3 unsupported, timed-out or failed backend.
    ///
    /// Example: `hapx code definition entry/src/main/ets/pages/Index.ets --at 3:14`
    Code(CodeArgs),
    /// Describe a HarmonyOS project as stable JSON, offline
    ///
    /// The document is projected from project manifests, local lock documents
    /// and installed oh_modules; no toolchain, SDK, device or network is
    /// required, and nothing is installed, updated or written. JSON is the
    /// default and only format; `--jq` filters the complete document and
    /// `--pretty` switches the default compact line to an indented one. The
    /// default run adds the offline local dependency graph (`resolve`), exits 1
    /// but still prints the complete JSON when that graph is incomplete, and
    /// `--require-complete` turns incompleteness into a stdout-empty failure.
    /// `--no-deps` keeps the phase-1 document (`resolve: null`) and never reads
    /// a lock file or oh_modules.
    ///
    /// Example: hapx metadata --jq '.resolve | {complete, issues}'
    Metadata(MetadataArgs),
    /// Browse, fetch, synchronize, and search HarmonyOS documentation
    Doc(DocArgs),
    /// Host bundled auxiliary protocol servers
    Serve(ServeArgs),
    /// Emit dynamic shell completion registration code
    Shellenv(CompletionArgs),
    /// Debug hapx itself over standard protocols (debug builds only)
    ///
    /// This command, its arguments, its completion candidates and its dispatch
    /// are compiled only when `debug_assertions` is on. A release binary has no
    /// `debug` subcommand at all.
    #[cfg(debug_assertions)]
    Debug(DebugArgs),
}

#[derive(Args, Debug, Clone, Default)]
pub struct JsonArgs {
    /// Output the complete structured result as JSON
    #[arg(long, conflicts_with = "jq", help_heading = "Output control")]
    pub json: bool,
    /// Filter the complete structured result with a jq expression
    #[arg(
        long,
        value_name = "EXPR",
        conflicts_with = "json",
        value_parser = crate::output::validate_jq_expression,
        help_heading = "Output control"
    )]
    pub jq: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{
        device::{DeviceArgs, DeviceCommand},
        doc::{DocArgs, DocCommand, DocSyncArgs, DocSyncCommand, DocSyncContentArgs},
        emulator::{
            BootMode, EmulatorArgs, EmulatorCommand, EmulatorCreateArgs, EmulatorImageArgs,
            EmulatorImageCommand, EmulatorRemoveArgs, EmulatorStartArgs, ImageVersionArgs,
        },
        run::RunArgs,
        serve::{LspArgs, ServeArgs, ServeCommand},
        toolchain::{SaveScope, ToolchainArgs, ToolchainCommand, ToolchainUseArgs},
        uninstall::UninstallArgs,
    };
    use clap::{CommandFactory, error::ErrorKind};

    #[test]
    fn the_version_line_reports_the_build_profile() {
        let command = Cli::command();
        assert_eq!(command.get_version(), Some(VERSION));
        let profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        let expected = format!("{} ({profile})", env!("CARGO_PKG_VERSION"));
        assert_eq!(command.get_version(), Some(expected.as_str()));
    }

    #[test]
    fn fmt_registers_the_selection_flags_and_rejects_ambiguous_ranges() {
        let cli = Cli::try_parse_from([
            "hapx",
            "fmt",
            "--project-path",
            "/tmp/project",
            "--modules",
            "entry,shared",
            "--check",
            "--list-different",
            "--verbose",
        ])
        .unwrap();
        match cli.command {
            Command::Fmt(args) => {
                assert_eq!(args.project_path, Some(PathBuf::from("/tmp/project")));
                assert_eq!(args.modules, ["entry", "shared"]);
                assert!(args.check && args.list_different);
                assert!(args.paths.is_empty());
            }
            other => panic!("expected fmt, got {other:?}"),
        }

        for words in [
            &["hapx", "fmt", "src", "--modules", "entry"][..],
            &["hapx", "fmt", "src", "--all"][..],
            &["hapx", "fmt", "--modules", "entry", "--all"][..],
        ] {
            let error = Cli::try_parse_from(words).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{words:?}");
        }
    }

    #[test]
    fn preparation_commands_accept_registry_overrides() {
        for command in ["build", "sync", "install", "run"] {
            let cli = Cli::try_parse_from([
                "hapx",
                command,
                "--registry",
                "https://registry.example/ohpm/",
            ])
            .unwrap();
            let registry = match cli.command {
                Command::Build(args) => args.dependency.registry,
                Command::Sync(args) => args.dependency.registry,
                Command::Install(args) => args.dependency.registry,
                Command::Run(args) => args.dependency.registry,
                _ => unreachable!(),
            };
            assert_eq!(registry.as_deref(), Some("https://registry.example/ohpm/"));
            for value in ["", "https://", "file:///tmp/packages"] {
                assert!(Cli::try_parse_from(["hapx", command, "--registry", value]).is_err());
            }
        }
    }

    /// `check` flattens the dependency-preparation group only so it can refuse
    /// `--registry` with its documented message; it installs no dependencies and
    /// never gains that ability from the shared selection. The integration test
    /// pins the exit code and message.
    #[test]
    fn check_parses_the_shared_registry_flag_but_the_command_rejects_it() {
        let cli = Cli::try_parse_from([
            "hapx",
            "check",
            "--registry",
            "https://registry.example/ohpm/",
        ])
        .unwrap();
        let Command::Check(args) = cli.command else {
            panic!("check parses");
        };
        assert_eq!(
            args.dependency.registry.as_deref(),
            Some("https://registry.example/ohpm/")
        );
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn sync_parses_the_same_selection_with_the_same_defaults_as_build() {
        let defaults = Cli::try_parse_from(["hapx", "sync"]).unwrap();
        let Command::Sync(crate::commands::sync::SyncArgs { selection, .. }) = defaults.command
        else {
            panic!("expected `sync`");
        };
        assert_eq!(selection.product, None);
        assert_eq!(selection.build_mode, None);
        assert!(selection.modules.is_empty());

        let explicit = Cli::try_parse_from([
            "hapx",
            "sync",
            "--product",
            "tablet",
            "--modules",
            "entry@default",
            "shared",
            "--build-mode",
            "release",
        ])
        .unwrap();
        let Command::Sync(crate::commands::sync::SyncArgs { selection, .. }) = explicit.command
        else {
            panic!("expected `sync`");
        };
        assert_eq!(selection.product.as_deref(), Some("tablet"));
        assert_eq!(selection.build_mode.as_deref(), Some("release"));
        assert_eq!(selection.modules, ["entry@default", "shared"]);

        // The global toolchain/directory/log options work after the command too.
        let global = Cli::try_parse_from([
            "hapx",
            "sync",
            "--toolchain",
            "api-6.0-ide-6.1.1.290",
            "-C",
            "/tmp/demo",
            "--verbose",
            "--quiet",
        ])
        .unwrap();
        assert_eq!(
            global.global.toolchain.as_deref(),
            Some("api-6.0-ide-6.1.1.290")
        );
        assert_eq!(
            global.global.change_directory,
            Some(PathBuf::from("/tmp/demo"))
        );
        assert!(global.global.verbose && global.global.quiet);
    }

    /// `build` and `sync` must not drift on the engineering selection: the same
    /// long names, the same defaults and the same value arity. A second
    /// definition would pass its own tests and fail this one.
    #[test]
    fn build_and_sync_share_one_selection_definition() {
        fn selection_arguments(
            command: &clap::Command,
        ) -> Vec<(String, Vec<String>, Option<usize>)> {
            ["product", "modules", "build_mode"]
                .iter()
                .map(|id| {
                    let argument = command
                        .get_arguments()
                        .find(|argument| argument.get_id() == *id)
                        .unwrap_or_else(|| panic!("{id} is missing from {}", command.get_name()));
                    (
                        argument
                            .get_long()
                            .unwrap_or_else(|| panic!("{id} has no long flag"))
                            .to_owned(),
                        argument
                            .get_default_values()
                            .iter()
                            .map(|value| value.to_string_lossy().into_owned())
                            .collect(),
                        argument.get_num_args().map(|range| range.min_values()),
                    )
                })
                .collect()
        }

        let mut command = Cli::command();
        command.build();
        let build = command
            .get_subcommands()
            .find(|candidate| candidate.get_name() == "build")
            .expect("build is a top-level command");
        let sync = command
            .get_subcommands()
            .find(|candidate| candidate.get_name() == "sync")
            .expect("sync is a top-level command");

        assert_eq!(selection_arguments(build), selection_arguments(sync));
        assert_eq!(
            selection_arguments(build),
            [
                ("product".to_owned(), Vec::new(), Some(1)),
                ("modules".to_owned(), Vec::new(), Some(1)),
                ("build-mode".to_owned(), Vec::new(), Some(1)),
            ],
            "defaults belong to the resolver, not to either parser"
        );
    }

    #[test]
    fn sync_offers_the_shared_completion_candidates() {
        let mut command = Cli::command();
        command.build();
        let candidates = clap_complete::engine::complete(
            &mut command,
            ["hapx", "sync", "--product", ""]
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect(),
            3,
            None,
        )
        .unwrap();
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.get_value() == "default"),
            "the product completer is the one build uses"
        );

        let mut command = Cli::command();
        command.build();
        let candidates = clap_complete::engine::complete(
            &mut command,
            ["hapx", "sync", "--build-mode", ""]
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect(),
            3,
            None,
        )
        .unwrap();
        let values = candidates
            .iter()
            .map(|candidate| candidate.get_value().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(
            values.is_empty(),
            "outside a project there is no declared buildModeSet, and the completer \
             must not invent debug/release: {values:?}"
        );
    }

    #[test]
    fn json_and_jq_are_available_on_every_structured_output_command() {
        fn collect(command: &clap::Command, path: &str, paths: &mut Vec<String>) {
            assert!(
                command
                    .get_arguments()
                    .all(|argument| argument.get_id() != "format" && argument.get_id() != "csv"),
                "legacy output flag remains on {path}"
            );
            if command
                .get_arguments()
                .any(|argument| argument.get_id() == "json")
            {
                assert!(
                    command
                        .get_arguments()
                        .any(|argument| argument.get_id() == "jq"),
                    "--jq is missing on {path}"
                );
                paths.push(path.to_owned());
            }
            for subcommand in command.get_subcommands() {
                collect(
                    subcommand,
                    &format!("{path} {}", subcommand.get_name()),
                    paths,
                );
            }
        }

        let mut command = Cli::command();
        command.build();
        let mut paths = Vec::new();
        collect(&command, "hapx", &mut paths);
        assert_eq!(
            paths,
            [
                "hapx self paths",
                "hapx self version",
                "hapx device list",
                "hapx device view",
                "hapx emulator list",
                "hapx emulator image list",
                "hapx ui layout",
                "hapx ui window list",
                "hapx toolchain list",
                "hapx toolchain view",
                "hapx toolchain current",
                "hapx toolchain component list",
                "hapx toolchain component view",
                "hapx toolchain component check",
                "hapx template list",
                "hapx lint",
                "hapx check",
                "hapx code hover",
                "hapx code definition",
                "hapx code references",
                "hapx code symbols",
                "hapx code symbol",
                "hapx code completion",
                "hapx code rename",
                "hapx metadata",
                "hapx doc ls",
                "hapx doc tree",
                "hapx doc info",
                "hapx doc search",
            ]
        );
    }

    #[test]
    fn top_level_command_surface_is_stable() {
        let command = Cli::command();
        let names = command
            .get_subcommands()
            .map(clap::Command::get_name)
            .collect::<Vec<_>>();
        let mut expected = vec![
            "build",
            "sync",
            "clean",
            "config",
            "self",
            "run",
            "install",
            "uninstall",
            "device",
            "emulator",
            "ui",
            "toolchain",
            "exec",
            "fmt",
            "new",
            "template",
            "agent",
            "lint",
            "check",
            "code",
            "metadata",
            "doc",
            "serve",
            "shellenv",
        ];
        // The debug command is part of the debug build's surface and absent
        // from a release build's; the assertion follows the compile mode
        // instead of being weakened to a subset check.
        if cfg!(debug_assertions) {
            expected.push("debug");
        }
        assert_eq!(names, expected);
    }

    #[test]
    fn template_list_supports_structured_output_and_new_requires_an_app_name() {
        let cli = Cli::try_parse_from(["hapx", "template", "list", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Template(TemplateArgs {
                command: crate::commands::template::TemplateCommand::List(JsonArgs {
                    json: true,
                    jq: None
                })
            })
        ));

        assert_eq!(
            Cli::try_parse_from(["hapx", "template", "list", "--json", "name"])
                .unwrap_err()
                .kind(),
            ErrorKind::UnknownArgument
        );
        assert_eq!(
            Cli::try_parse_from(["hapx", "template", "list", "--json", "--jq", "."])
                .unwrap_err()
                .kind(),
            ErrorKind::ArgumentConflict
        );

        assert_eq!(
            Cli::try_parse_from(["hapx", "new"]).unwrap_err().kind(),
            ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            Cli::try_parse_from(["hapx", "new", "--list-templates"])
                .unwrap_err()
                .kind(),
            ErrorKind::UnknownArgument
        );
    }

    #[test]
    fn new_rejects_empty_and_whitespace_app_names() {
        for app_name in ["", "   ", "\t"] {
            let error = Cli::try_parse_from(["hapx", "new", "--app-name", app_name]).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ValueValidation);
            assert!(
                error.to_string().contains("app name must not be empty"),
                "unexpected message for {app_name:?}: {error}"
            );
        }
    }

    #[test]
    fn storage_paths_are_nested_under_self() {
        let cli = Cli::try_parse_from(["hapx", "self", "paths", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::SelfManagement(SelfArgs {
                command: crate::commands::self_command::SelfCommand::Paths(JsonArgs {
                    json: true,
                    jq: None
                })
            })
        ));
        assert_eq!(
            Cli::try_parse_from(["hapx", "config", "paths"])
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidSubcommand
        );
        assert_eq!(
            Cli::try_parse_from(["hapx", "paths"]).unwrap_err().kind(),
            ErrorKind::InvalidSubcommand
        );
    }

    #[test]
    fn doc_sync_requires_an_explicit_scope_and_rejects_update() {
        let catalog = Cli::try_parse_from(["hapx", "doc", "sync", "catalog"]).unwrap();
        assert!(matches!(
            catalog.command,
            Command::Doc(DocArgs {
                command: DocCommand::Sync(DocSyncArgs {
                    command: DocSyncCommand::Catalog
                })
            })
        ));

        let content = Cli::try_parse_from([
            "hapx",
            "doc",
            "sync",
            "content",
            "--concurrency",
            "16",
            "--force",
        ])
        .unwrap();
        assert!(matches!(
            content.command,
            Command::Doc(DocArgs {
                command: DocCommand::Sync(DocSyncArgs {
                    command: DocSyncCommand::Content(DocSyncContentArgs {
                        concurrency: 16,
                        force: true
                    })
                })
            })
        ));

        assert_eq!(
            Cli::try_parse_from(["hapx", "doc", "sync"])
                .unwrap_err()
                .kind(),
            ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        );
        assert_eq!(
            Cli::try_parse_from(["hapx", "doc", "update"])
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidSubcommand
        );
        assert_eq!(
            Cli::try_parse_from(["hapx", "doc", "sync", "content", "--concurrency", "0",])
                .unwrap_err()
                .kind(),
            ErrorKind::ValueValidation
        );
    }

    #[test]
    fn run_accepts_an_omitted_ability_and_rejects_removed_options() {
        assert!(Cli::try_parse_from(["hapx", "run"]).is_ok());
        for option in ["--apply", "--hotreload", "--hotreload-apply"] {
            assert_eq!(
                Cli::try_parse_from(["hapx", "run", option, "value"])
                    .unwrap_err()
                    .kind(),
                ErrorKind::UnknownArgument,
                "removed option {option} produced an unexpected error"
            );
        }
    }

    #[test]
    fn run_accepts_reinstall_instead_of_uninstall() {
        let cli = Cli::try_parse_from(["hapx", "run", "--reinstall"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Run(RunArgs {
                reinstall: true,
                ..
            })
        ));
        assert_eq!(
            Cli::try_parse_from(["hapx", "run", "--uninstall"])
                .unwrap_err()
                .kind(),
            ErrorKind::UnknownArgument
        );
    }

    #[test]
    fn emulator_create_and_start_accept_snapshot_parameters() {
        // --enable-snapshot is tri-state: bare, explicit false, or omitted.
        let bare = Cli::try_parse_from([
            "hapx",
            "emulator",
            "create",
            "phone",
            "--device-type",
            "phone",
            "--os-version",
            "6.0",
            "--enable-snapshot",
        ])
        .unwrap();
        assert!(matches!(
            bare.command,
            Command::Emulator(EmulatorArgs {
                command: EmulatorCommand::Create(EmulatorCreateArgs {
                    enable_snapshot: Some(true),
                    ..
                }),
                ..
            })
        ));

        let explicit_false = Cli::try_parse_from([
            "hapx",
            "emulator",
            "create",
            "phone",
            "--device-type",
            "phone",
            "--os-version",
            "6.0",
            "--enable-snapshot=false",
        ])
        .unwrap();
        assert!(matches!(
            explicit_false.command,
            Command::Emulator(EmulatorArgs {
                command: EmulatorCommand::Create(EmulatorCreateArgs {
                    enable_snapshot: Some(false),
                    ..
                }),
                ..
            })
        ));

        let omitted = Cli::try_parse_from([
            "hapx",
            "emulator",
            "create",
            "phone",
            "--device-type",
            "phone",
            "--os-version",
            "6.0",
        ])
        .unwrap();
        assert!(matches!(
            omitted.command,
            Command::Emulator(EmulatorArgs {
                command: EmulatorCommand::Create(EmulatorCreateArgs {
                    enable_snapshot: None,
                    ..
                }),
                ..
            })
        ));

        // start --boot-mode wipe-data parses (and reset is removed).
        let start =
            Cli::try_parse_from(["hapx", "emulator", "start", "--boot-mode", "wipe-data"]).unwrap();
        assert!(matches!(
            start.command,
            Command::Emulator(EmulatorArgs {
                command: EmulatorCommand::Start(EmulatorStartArgs {
                    boot_mode: Some(BootMode::WipeData),
                    ..
                }),
                ..
            })
        ));
        assert!(
            Cli::try_parse_from(["hapx", "emulator", "start", "--boot-mode", "reset"]).is_err()
        );
    }

    #[test]
    fn emulator_start_accepts_agreements_only_when_asked() {
        for (arguments, expected) in [
            (vec!["hapx", "emulator", "start", "phone"], false),
            (
                vec!["hapx", "emulator", "start", "phone", "--accept-agreements"],
                true,
            ),
        ] {
            let cli = Cli::try_parse_from(arguments).unwrap();
            let Command::Emulator(EmulatorArgs {
                command: EmulatorCommand::Start(args),
            }) = cli.command
            else {
                panic!("expected emulator start");
            };
            assert_eq!(args.accept_agreements, expected);
        }
    }

    #[test]
    fn emulator_image_download_accepts_agreements_only_when_asked() {
        let default = Cli::try_parse_from([
            "hapx",
            "emulator",
            "image",
            "download",
            "--device-type",
            "phone",
            "--os-version",
            "6.1.0.126",
        ])
        .unwrap();
        assert!(matches!(
            default.command,
            Command::Emulator(EmulatorArgs {
                command: EmulatorCommand::Image(EmulatorImageArgs {
                    command: EmulatorImageCommand::Download(ImageVersionArgs {
                        accept_agreements: false,
                        force: false,
                        ..
                    })
                })
            })
        ));

        let accepted = Cli::try_parse_from([
            "hapx",
            "emulator",
            "image",
            "download",
            "--device-type",
            "phone",
            "--os-version",
            "6.1.0.126",
            "--accept-agreements",
        ])
        .unwrap();
        assert!(matches!(
            accepted.command,
            Command::Emulator(EmulatorArgs {
                command: EmulatorCommand::Image(EmulatorImageArgs {
                    command: EmulatorImageCommand::Download(ImageVersionArgs {
                        accept_agreements: true,
                        ..
                    })
                })
            })
        ));
    }

    #[test]
    fn emulator_remove_matches_image_remove_and_rejects_delete() {
        let cli = Cli::try_parse_from(["hapx", "emulator", "remove", "phone"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Emulator(EmulatorArgs {
                command: EmulatorCommand::Remove(EmulatorRemoveArgs { name }),
            }) if name == "phone"
        ));
        assert_eq!(
            Cli::try_parse_from(["hapx", "emulator", "delete", "phone"])
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidSubcommand
        );

        assert!(
            Cli::try_parse_from([
                "hapx",
                "emulator",
                "image",
                "remove",
                "--device-type",
                "phone",
                "--os-version",
                "6.0",
            ])
            .is_ok()
        );
    }

    #[test]
    fn emulator_license_subcommands_are_rejected() {
        // The removed `license` entry point must be rejected by clap itself,
        // instead of reaching the external Emulator as an unknown option.
        let cases: [&[&str]; 3] = [
            &["hapx", "emulator", "license"],
            &["hapx", "emulator", "license", "view"],
            &["hapx", "emulator", "license", "accept"],
        ];
        for args in cases {
            assert_eq!(
                Cli::try_parse_from(args.iter().copied())
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidSubcommand,
                "{args:?} must be rejected by clap"
            );
        }

        let mut command = Cli::command();
        command.build();
        let emulator = command
            .get_subcommands()
            .find(|candidate| candidate.get_name() == "emulator")
            .expect("emulator is a top-level command");
        assert_eq!(
            emulator
                .get_subcommands()
                .map(clap::Command::get_name)
                .collect::<Vec<_>>(),
            [
                "list",
                "start",
                "stop",
                "create",
                "remove",
                "image",
                "shake",
                "power",
                "rotate",
                "volume",
                "fold",
                "battery",
                "geolocation",
                "scene",
                "sensor"
            ]
        );
    }

    #[test]
    fn quiet_is_accepted_after_install_arguments() {
        let cli = Cli::try_parse_from(["hapx", "install", "--modules", "phone", "-q"])
            .expect("global quiet option should be accepted after install arguments");
        assert!(cli.global.quiet);
    }

    #[test]
    fn uninstall_accepts_multiple_modules() {
        let cli = Cli::try_parse_from([
            "hapx",
            "uninstall",
            "com.example.demo",
            "--modules",
            "feature_a",
            "feature_b",
            "--keep-data",
            "--device",
            "device-1",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Uninstall(UninstallArgs {
                bundle_name: Some(bundle_name),
                modules,
                device: Some(device),
                keep_data: true,
            }) if bundle_name == "com.example.demo"
                && modules == ["feature_a", "feature_b"]
                && device == "device-1"
        ));
    }

    #[test]
    fn directory_is_global_and_project_is_removed() {
        let before = Cli::try_parse_from(["hapx", "-C", "/tmp/demo/entry", "install"])
            .expect("install should allow its module to be inferred");
        assert_eq!(
            before.global.change_directory,
            Some(PathBuf::from("/tmp/demo/entry"))
        );

        let after = Cli::try_parse_from(["hapx", "build", "--directory", "/tmp/demo"]).unwrap();
        assert_eq!(
            after.global.change_directory,
            Some(PathBuf::from("/tmp/demo"))
        );
        assert!(Cli::try_parse_from(["hapx", "--project", "/tmp/demo", "build"]).is_err());
    }

    #[test]
    fn a_skill_positional_directory_is_not_adopted_as_the_global_directory() {
        let cli = Cli::try_parse_from(["hapx", "agent", "skill", "link", "relative/skills"])
            .expect("the relative skill directory parses");
        assert_eq!(
            cli.global.change_directory, None,
            "the positional target must not become the process working directory"
        );
        match cli.command {
            Command::Agent(args) => match args.command {
                crate::commands::agent::AgentCommand::Skill(skill) => match skill.command {
                    crate::commands::agent::SkillCommand::Link(link) => {
                        assert_eq!(link.directory, PathBuf::from("relative/skills"));
                    }
                    other => panic!("expected link, got {other:?}"),
                },
            },
            other => panic!("expected agent, got {other:?}"),
        }
    }

    #[test]
    fn dynamic_engine_completes_json_and_jq_flags() {
        let mut command = Cli::command();
        command.build();
        let candidates = clap_complete::engine::complete(
            &mut command,
            ["hapx", "emulator", "image", "list", "--j"]
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect(),
            4,
            None,
        )
        .unwrap();
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.get_value() == "--json")
        );
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.get_value() == "--jq")
        );
    }

    #[test]
    fn doc_path_completion_offers_root_category_ids() {
        let directory = tempfile::tempdir().unwrap();
        let mut paths = crate::paths::AppPaths::discover().unwrap();
        paths.data = directory.path().to_path_buf();
        crate::paths::set_test_paths(paths);
        let catalog = crate::doc_index::catalog_path().unwrap();
        std::fs::create_dir_all(catalog.parent().unwrap()).unwrap();
        std::fs::write(
            catalog,
            r#"{"c":[{"s":"docs-test","t":"Test","r":{"n":"Test","k":[
                {"n":"Install","u":"https://example.com/install.md"}
            ]}}]}"#,
        )
        .unwrap();
        let mut command = Cli::command();
        command.build();
        let candidates = clap_complete::engine::complete(
            &mut command,
            ["hapx", "doc", "ls", ""]
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect(),
            3,
            None,
        )
        .unwrap();
        let mut values: Vec<String> = candidates
            .iter()
            .map(|candidate| candidate.get_value().to_string_lossy().into_owned())
            .collect();
        // An empty token also completes global option flags; the positional
        // completer contributes the numeric category ids.
        values.retain(|value| value.chars().all(|character| character.is_ascii_digit()));
        assert_eq!(values, ["1"]);
    }

    #[test]
    fn format_is_replaced_by_json_for_structured_output() {
        assert!(Cli::try_parse_from(["hapx", "device", "list", "--format", "json"]).is_err());
        let cli = Cli::try_parse_from(["hapx", "device", "list", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Device(DeviceArgs {
                command: DeviceCommand::List(JsonArgs {
                    json: true,
                    jq: None
                })
            })
        ));

        assert!(Cli::try_parse_from(["hapx", "lint", "--csv"]).is_err());
        let cli = Cli::try_parse_from(["hapx", "lint", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Lint(LintArgs {
                json: JsonArgs {
                    json: true,
                    jq: None
                },
                ..
            })
        ));
    }

    #[test]
    fn toolchain_save_scope_defaults_to_user_project_and_accepts_legacy_aliases() {
        let cli = Cli::try_parse_from(["hapx", "toolchain", "use", "api-6.0", "--save"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Toolchain(ToolchainArgs {
                command: ToolchainCommand::Use(ToolchainUseArgs {
                    save: Some(SaveScope::UserProject),
                    ..
                }),
                ..
            })
        ));

        let cli = Cli::try_parse_from([
            "hapx",
            "toolchain",
            "use",
            "api-6.0",
            "--save",
            "local-config",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Toolchain(ToolchainArgs {
                command: ToolchainCommand::Use(ToolchainUseArgs {
                    save: Some(SaveScope::ProjectLocal),
                    ..
                }),
                ..
            })
        ));
    }

    #[test]
    fn toolchain_components_only_accept_ide_clt_and_jre() {
        for name in ["ide", "clt", "jre"] {
            assert!(
                Cli::try_parse_from([
                    "hapx",
                    "toolchain",
                    "component",
                    "view",
                    name,
                    "--toolchain",
                    "api-6.0"
                ])
                .is_ok(),
                "supported component {name} was rejected"
            );
        }
        for name in ["sdk", "node", "ohpm"] {
            assert!(
                Cli::try_parse_from([
                    "hapx",
                    "toolchain",
                    "component",
                    "view",
                    name,
                    "--toolchain",
                    "api-6.0"
                ])
                .is_err(),
                "unsupported component {name} was accepted"
            );
        }
    }

    #[test]
    fn exec_hdc_forwards_help_flags_instead_of_consuming_them() {
        for arguments in [
            vec!["hapx", "exec", "hdc", "--help"],
            vec!["hapx", "exec", "hdc", "shell", "-h"],
            vec!["hapx", "exec", "hdc", "-t", "device-1", "list targets"],
            vec!["hapx", "exec", "hdc", "shell", "hilog", "-w"],
        ] {
            assert!(Cli::try_parse_from(arguments).is_ok());
        }
    }

    #[test]
    fn serve_lsp_experimental_flag_parses_and_defaults_off() {
        fn lsp_args(cli: Cli) -> LspArgs {
            match cli.command {
                Command::Serve(ServeArgs {
                    command: ServeCommand::Lsp(args),
                }) => *args,
                other => panic!("expected `serve lsp`, parsed {other:?}"),
            }
        }

        let plain = lsp_args(Cli::try_parse_from(["hapx", "serve", "lsp"]).unwrap());
        assert!(!plain.experimental, "the broker stays the default backend");
        assert!(plain.project_paths.is_empty());

        let experimental =
            lsp_args(Cli::try_parse_from(["hapx", "serve", "lsp", "--experimental"]).unwrap());
        assert!(experimental.experimental);
        assert!(experimental.project_paths.is_empty());

        let single = lsp_args(
            Cli::try_parse_from([
                "hapx",
                "serve",
                "lsp",
                "--experimental",
                "--project-path",
                "demo",
            ])
            .unwrap(),
        );
        assert!(single.experimental);
        assert_eq!(single.project_paths, [PathBuf::from("demo")]);

        // Repeated paths parse in order; the native plan accepts any number
        // and hands the whole set to the server's discovery policy (issue
        // so the parse layer must not silently drop or reorder them.
        let repeated = lsp_args(
            Cli::try_parse_from([
                "hapx",
                "serve",
                "lsp",
                "--project-path",
                "one",
                "--project-path",
                "two",
            ])
            .unwrap(),
        );
        assert!(!repeated.experimental);
        assert_eq!(
            repeated.project_paths,
            [PathBuf::from("one"), PathBuf::from("two")]
        );
    }

    #[test]
    fn serve_lsp_shared_flags_require_the_native_preview_and_each_other() {
        fn lsp_args(cli: Cli) -> LspArgs {
            match cli.command {
                Command::Serve(ServeArgs {
                    command: ServeCommand::Lsp(args),
                }) => *args,
                other => panic!("expected `serve lsp`, parsed {other:?}"),
            }
        }

        let plain = lsp_args(Cli::try_parse_from(["hapx", "serve", "lsp"]).unwrap());
        assert!(!plain.shared);
        assert_eq!(plain.transport, None);
        assert_eq!(plain.endpoint, None);

        let shared = lsp_args(
            Cli::try_parse_from(["hapx", "serve", "lsp", "--experimental", "--shared"]).unwrap(),
        );
        assert!(shared.shared);
        assert_eq!(shared.transport, None);
        assert_eq!(shared.endpoint, None);

        // The shared backend is the native preview: without the explicit
        // opt-in clap refuses before either backend can be selected.
        let missing = Cli::try_parse_from(["hapx", "serve", "lsp", "--shared"]).unwrap_err();
        assert!(missing.to_string().contains("--experimental"), "{missing}");

        let selected = lsp_args(
            Cli::try_parse_from([
                "hapx",
                "serve",
                "lsp",
                "--experimental",
                "--shared",
                "--transport",
                "tcp",
                "--endpoint",
                "tcp:127.0.0.1:9300",
            ])
            .unwrap(),
        );
        assert_eq!(selected.transport, Some(crate::lsp::host::Transport::Tcp));
        assert_eq!(selected.endpoint.as_deref(), Some("tcp:127.0.0.1:9300"));

        // Endpoint selection belongs to the bridge; a standalone session must
        // not accept and ignore it.
        for arguments in [
            &["hapx", "serve", "lsp", "--transport", "tcp"][..],
            &["hapx", "serve", "lsp", "--endpoint", "tcp:127.0.0.1:9300"][..],
        ] {
            let error = Cli::try_parse_from(arguments).unwrap_err();
            assert!(error.to_string().contains("--shared"), "{error}");
        }
    }

    #[test]
    fn serve_lsp_discovery_flags_parse_and_default() {
        fn lsp_args(cli: Cli) -> LspArgs {
            match cli.command {
                Command::Serve(ServeArgs {
                    command: ServeCommand::Lsp(args),
                }) => *args,
                other => panic!("expected `serve lsp`, parsed {other:?}"),
            }
        }

        let default = lsp_args(Cli::try_parse_from(["hapx", "serve", "lsp"]).unwrap());
        // Unset stays `None`: the built-in default is resolved later, only
        // after a client's initialization configuration has had its chance
        assert_eq!(default.discovery, None);
        assert_eq!(default.scan_depth, None);
        assert_eq!(default.max_projects, None);

        let configured = lsp_args(
            Cli::try_parse_from([
                "hapx",
                "serve",
                "lsp",
                "--discovery",
                "explicit",
                "--scan-depth",
                "0",
                "--max-projects",
                "3",
            ])
            .unwrap(),
        );
        assert_eq!(
            configured.discovery,
            Some(arkts_lsp::DiscoveryMode::Explicit)
        );
        assert_eq!(configured.scan_depth, Some(0));
        assert_eq!(configured.max_projects, Some(3));

        // A non-numeric or negative depth is a clap parse error, so the value
        // is refused before the server ever starts. A discovery mode outside
        // the three accepted spellings is refused the same way.
        assert!(Cli::try_parse_from(["hapx", "serve", "lsp", "--scan-depth", "-1"]).is_err());
        assert!(Cli::try_parse_from(["hapx", "serve", "lsp", "--scan-depth", "deep"]).is_err());
        assert!(Cli::try_parse_from(["hapx", "serve", "lsp", "--discovery", "sometimes"]).is_err());
        assert!(Cli::try_parse_from(["hapx", "serve", "lsp", "--max-projects", "many"]).is_err());
        // A zero budget can never serve a project; it is a startup error even
        // though the broker ignores the value.
        let zero =
            Cli::try_parse_from(["hapx", "serve", "lsp", "--max-projects", "0"]).unwrap_err();
        assert!(
            zero.to_string().contains("max-projects must be at least 1"),
            "{zero}"
        );
        // There is no `--workspace-path`: the LSP workspace is the client's
        // workspaceFolders/rootUri/rootPath, with the process `cwd` as the
        // compatibility fallback.
        assert_eq!(
            Cli::try_parse_from(["hapx", "serve", "lsp", "--workspace-path", "/w"])
                .unwrap_err()
                .kind(),
            ErrorKind::UnknownArgument
        );
    }

    #[test]
    fn serve_lsp_rejects_removed_language_selectors_and_engine_switching() {
        assert!(Cli::try_parse_from(["hapx", "serve", "lsp"]).is_ok());
        assert!(Cli::try_parse_from(["hapx", "serve", "lsp", "--project-path", "demo"]).is_ok());
        for option in ["--arkts", "--cpp", "--engine"] {
            let mut arguments = vec!["hapx", "serve", "lsp", option];
            if option == "--engine" {
                arguments.push("rust");
            }
            assert_eq!(
                Cli::try_parse_from(arguments).unwrap_err().kind(),
                ErrorKind::UnknownArgument,
                "removed option {option} produced an unexpected error"
            );
        }
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_lsp_parses_the_explicit_plan_flags_and_refuses_invalid_values() {
        let cli = Cli::try_parse_from([
            "hapx",
            "debug",
            "lsp",
            "--project",
            "demo",
            "--file",
            "a.ets",
            "--point",
            "dir:name/b.ets:2:3",
            "--at",
            "18:26",
            "--at",
            "19:1",
            "--method",
            "textDocument/hover",
            "--method",
            "textDocument/references?includeDeclaration=false",
            "--mode",
            "compare",
            "--edit-plan",
            "prefix",
            "--output",
            "report.jsonl",
            "--server",
            "/tmp/hapx",
            "--server-profile",
            "debug",
            "--timeout-ms",
            "250",
            "--budget-requests",
            "10",
            "--budget-files",
            "2",
            "--shard",
            "2/3",
            "--max-response-bytes",
            "1024",
            "--seed",
            "7",
        ])
        .unwrap();
        let Command::Debug(DebugArgs {
            command: crate::commands::debug::DebugCommand::Lsp(args),
        }) = cli.command
        else {
            panic!("expected `debug lsp`");
        };
        assert_eq!(args.project, PathBuf::from("demo"));
        assert_eq!(args.files, [PathBuf::from("a.ets")]);
        assert_eq!(
            args.points,
            [hapx_debug::coords::SourcePoint::new(
                "dir:name/b.ets",
                hapx_debug::coords::SourcePosition::new(2, 3)
            )]
        );
        assert_eq!(
            args.at,
            [
                hapx_debug::coords::SourcePosition::new(18, 26),
                hapx_debug::coords::SourcePosition::new(19, 1)
            ]
        );
        assert_eq!(args.methods.len(), 2);
        assert!(matches!(
            args.mode,
            crate::commands::debug::ModeArg::Compare
        ));
        assert!(matches!(
            args.edit_plan,
            crate::commands::debug::EditPlanArg::Prefix
        ));
        assert_eq!(
            args.server_profile as i32,
            crate::commands::debug::ProfileArg::Debug as i32
        );
        assert_eq!(args.timeout_ms, 250);
        assert_eq!(args.budget_requests, Some(10));
        assert_eq!(args.budget_files, Some(2));
        assert_eq!(
            args.shard,
            hapx_debug::jsonl::ShardRecord { index: 2, count: 3 }
        );
        assert_eq!(args.max_response_bytes, 1024);
        assert_eq!(args.seed, 7);

        // The value-less --compare alias still parses and maps to compare mode.
        let cli = Cli::try_parse_from([
            "hapx",
            "debug",
            "lsp",
            "--project",
            "demo",
            "--file",
            "a.ets",
            "--at",
            "1:1",
            "--compare",
        ])
        .unwrap();
        let Command::Debug(DebugArgs {
            command: crate::commands::debug::DebugCommand::Lsp(args),
        }) = cli.command
        else {
            panic!("expected `debug lsp`");
        };
        assert!(args.compare);
        assert!(matches!(args.mode, crate::commands::debug::ModeArg::Native));

        // Removed scan flags are still parsed so the run can name the
        // replacement before any service starts.
        let cli = Cli::try_parse_from([
            "hapx",
            "debug",
            "lsp",
            "--project",
            "demo",
            "--scan",
            "anchors",
            "--include",
            "src/**",
            "--exclude",
            "src/generated/**",
        ])
        .unwrap();
        let Command::Debug(DebugArgs {
            command: crate::commands::debug::DebugCommand::Lsp(args),
        }) = cli.command
        else {
            panic!("expected `debug lsp`");
        };
        assert_eq!(args.scan.as_deref(), Some("anchors"));
        assert_eq!(args.include, ["src/**"]);
        assert_eq!(args.exclude, ["src/generated/**"]);

        for arguments in [
            vec!["hapx", "debug", "lsp", "--project", "demo", "--at", "0:1"],
            vec!["hapx", "debug", "lsp", "--project", "demo", "--at", "1:1"],
            vec![
                "hapx",
                "debug",
                "lsp",
                "--project",
                "demo",
                "--point",
                "a.ets:1",
            ],
            vec![
                "hapx",
                "debug",
                "lsp",
                "--project",
                "demo",
                "--point",
                "a.ets:0:1",
            ],
            vec![
                "hapx",
                "debug",
                "lsp",
                "--project",
                "demo",
                "--mode",
                "dual",
            ],
            vec![
                "hapx",
                "debug",
                "lsp",
                "--project",
                "demo",
                "--mode",
                "compare",
                "--compare",
            ],
            vec![
                "hapx",
                "debug",
                "lsp",
                "--project",
                "demo",
                "--edit-plan",
                "full",
            ],
            vec!["hapx", "debug", "lsp", "--project", "demo", "--resume"],
            vec![
                "hapx",
                "debug",
                "lsp",
                "--project",
                "demo",
                "--shard",
                "4/3",
            ],
            vec![
                "hapx",
                "debug",
                "lsp",
                "--project",
                "demo",
                "--timeout-ms",
                "0",
            ],
            vec!["hapx", "debug", "lsp", "--project", "demo", "--compare=yes"],
        ] {
            assert!(
                Cli::try_parse_from(arguments.clone()).is_err(),
                "accepted invalid arguments: {arguments:?}"
            );
        }
    }

    #[cfg(not(debug_assertions))]
    #[test]
    fn release_has_no_debug_command_or_arguments() {
        let command = Cli::command();
        assert!(
            command
                .get_subcommands()
                .all(|subcommand| subcommand.get_name() != "debug"),
            "a release build registers no debug command"
        );
        assert_eq!(
            Cli::try_parse_from(["hapx", "debug", "lsp", "--project", "demo"])
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidSubcommand
        );
    }

    #[test]
    fn log_is_no_longer_a_command() {
        // Device logs are read through `hapx exec hdc shell hilog`; the removed
        // command must be rejected as an unknown subcommand, including its old
        // options, rather than silently parsed.
        for arguments in [
            vec!["hapx", "log"],
            vec!["hapx", "log", "--follow"],
            vec!["hapx", "log", "--from", "2026-08-28"],
        ] {
            assert_eq!(
                Cli::try_parse_from(arguments.clone()).unwrap_err().kind(),
                ErrorKind::InvalidSubcommand,
                "the removed command parsed: {arguments:?}"
            );
        }
    }

    // ---- shared project-selection contract -------------------------

    /// The five project commands, and the command-specific meaning of their
    /// shared `--modules` value.
    const PROJECT_COMMANDS: [(&str, &str); 5] = [
        ("build", "Modules to compile"),
        ("sync", "Modules to select while synchronizing"),
        ("check", "Modules to analyse"),
        ("install", "Modules to install"),
        ("run", "Modules to deploy"),
    ];

    fn selection_of(command: Command) -> (Option<String>, Vec<String>, Option<String>) {
        match command {
            Command::Build(args) => (
                args.selection.product,
                args.selection.modules,
                args.selection.build_mode,
            ),
            Command::Sync(args) => (
                args.selection.product,
                args.selection.modules,
                args.selection.build_mode,
            ),
            Command::Check(args) => (
                args.selection.product,
                args.selection.modules,
                args.selection.build_mode,
            ),
            Command::Install(args) => (
                args.selection.product,
                args.selection.modules,
                args.selection.build_mode,
            ),
            Command::Run(args) => (
                args.selection.product,
                args.selection.modules,
                args.selection.build_mode,
            ),
            other => panic!("expected a project command, got {other:?}"),
        }
    }

    /// One parser contract for all five commands: the same defaults, the same
    /// explicit syntax and the same cardinality. Deployment inference and the
    /// analysis scope are tested by their owning modules, not here.
    #[test]
    fn the_five_project_commands_share_one_selection_contract() {
        for (command, _) in PROJECT_COMMANDS {
            let defaults = selection_of(
                Cli::try_parse_from(["hapx", command])
                    .unwrap_or_else(|error| panic!("{command} defaults: {error}"))
                    .command,
            );
            assert_eq!(
                defaults,
                (None, Vec::new(), None),
                "{command} leaves defaults to the one resolver"
            );

            let explicit = selection_of(
                Cli::try_parse_from([
                    "hapx",
                    command,
                    "--product",
                    "tablet",
                    "--modules",
                    "entry@default,shared",
                    "--modules",
                    "feature",
                    "--build-mode",
                    "release",
                ])
                .unwrap_or_else(|error| panic!("{command} explicit selection: {error}"))
                .command,
            );
            assert_eq!(explicit.0.as_deref(), Some("tablet"), "{command} product");
            assert_eq!(
                explicit.1,
                ["entry@default,shared", "feature"],
                "{command} keeps repeated --modules values in order; the plan splits the comma list"
            );
            assert_eq!(
                explicit.2.as_deref(),
                Some("release"),
                "{command} build mode"
            );

            // Global options keep working on either side of the subcommand.
            for argv in [
                vec!["hapx", "-C", "/tmp/demo", "--verbose", command],
                vec!["hapx", command, "-C", "/tmp/demo", "--verbose"],
            ] {
                let cli = Cli::try_parse_from(&argv)
                    .unwrap_or_else(|error| panic!("{command} global position {argv:?}: {error}"));
                assert_eq!(
                    cli.global.change_directory,
                    Some(PathBuf::from("/tmp/demo")),
                    "{argv:?}"
                );
                assert!(cli.global.verbose, "{argv:?}");
            }

            // `--modules` still needs at least one value.
            assert_eq!(
                Cli::try_parse_from(["hapx", command, "--modules"])
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidValue,
                "{command} accepts an empty --modules list"
            );
        }
    }

    /// `--use-ide` belongs to the commands that compile or deploy. `sync` and
    /// `check` share the selection struct but must not gain the switch.
    #[test]
    fn only_build_run_and_install_expose_use_ide() {
        for (command, _) in PROJECT_COMMANDS {
            let parsed = Cli::try_parse_from(["hapx", command, "--use-ide"]);
            let expected = matches!(command, "build" | "run" | "install");
            assert_eq!(
                parsed.is_ok(),
                expected,
                "{command} --use-ide support differs from the command matrix"
            );
        }

        for command in ["build", "run", "install"] {
            let cli = Cli::try_parse_from(["hapx", command, "--use-ide"])
                .unwrap_or_else(|error| panic!("{command}: {error}"));
            let enabled = match cli.command {
                Command::Build(args) => args.ide.use_ide,
                Command::Run(args) => args.ide.use_ide,
                Command::Install(args) => args.ide.use_ide,
                other => panic!("expected a build command, got {other:?}"),
            };
            assert!(enabled, "{command} parsed --use-ide but did not set it");
        }
    }

    fn subcommand_help(command: &str, long: bool) -> String {
        let mut root = Cli::command();
        root.build();
        let subcommand = root
            .find_subcommand_mut(command)
            .unwrap_or_else(|| panic!("{command} is a subcommand"));
        let rendered = if long {
            subcommand.render_long_help()
        } else {
            subcommand.render_help()
        };
        rendered.to_string()
    }

    /// Short help keeps the common options and hides the advanced network and
    /// performance groups behind the explicit `--help` discovery hint.
    #[test]
    fn help_groups_by_purpose_and_hides_advanced_options_from_short_help() {
        let top_short = Cli::command().render_help().to_string();
        assert!(
            top_short.starts_with("The HarmonyOS app development CLI tool"),
            "the top-level about is not the proxy group's doc: {top_short}"
        );
        assert!(!top_short.contains("Proxy selection flags"), "{top_short}");
        assert!(!top_short.contains("--proxy"), "{top_short}");
        assert!(!top_short.contains("--perf-record"), "{top_short}");
        assert!(
            top_short.contains("see more with '--help'"),
            "short help has no advanced-option discovery hint: {top_short}"
        );
        let top_long = Cli::command().render_long_help().to_string();
        for flag in ["--proxy", "--perf-record", "--perf-output", "--toolchain"] {
            assert!(top_long.contains(flag), "long help lost {flag}: {top_long}");
        }

        for (command, _) in PROJECT_COMMANDS {
            let short = subcommand_help(command, false);
            let long = subcommand_help(command, true);
            for heading in [
                "Engineering selection",
                "Dependency preparation",
                "Output control",
                "Project and toolchain",
            ] {
                assert!(
                    short.contains(&format!("{heading}:")),
                    "{command} short help lacks {heading}: {short}"
                );
            }
            assert!(
                long.contains("Network:") && long.contains("Performance:"),
                "{command} long help lacks the advanced groups: {long}"
            );
            assert!(
                !short.contains("--proxy") && !short.contains("--perf-record"),
                "{command} short help advertises an advanced option: {short}"
            );
            assert!(
                short.contains("see more with '--help'"),
                "{command} short help has no discovery hint: {short}"
            );
            // Advanced options are not lost from long help, and every option
            // the short help shows is still there.
            for flag in ["--product", "--modules", "--build-mode", "--registry"] {
                assert!(short.contains(flag), "{command} short help lacks {flag}");
                assert!(long.contains(flag), "{command} long help lost {flag}");
            }
            if command == "check" {
                assert!(
                    long.contains("installs nothing"),
                    "check's long help must state why it refuses --registry: {long}"
                );
            }
        }

        for (command, heading) in [("install", "Device and run"), ("run", "Device and run")] {
            assert!(
                subcommand_help(command, false).contains(&format!("{heading}:")),
                "{command} short help lacks {heading}"
            );
        }
        assert!(
            subcommand_help("check", false).contains("Analysis scope:"),
            "check short help lacks its scope group"
        );
    }

    /// The shared fields' help stays command-accurate: `install`/`run` must not
    /// describe compilation or analysis, and `build`/`sync` must not describe
    /// deployment.
    #[test]
    fn the_five_commands_keep_their_command_specific_modules_help() {
        for (command, expected) in PROJECT_COMMANDS {
            let short = subcommand_help(command, false);
            assert!(
                short.contains(expected),
                "{command} lost its modules help ({expected}): {short}"
            );
            for foreign in [
                "Modules to compile",
                "Modules to analyse",
                "Modules to deploy",
            ] {
                if foreign != expected {
                    assert!(
                        !short.contains(foreign),
                        "{command} describes another command's selection ({foreign}): {short}"
                    );
                }
            }
        }
    }

    /// The shared defaults, completers and arity are one definition; a second
    /// declaration would pass its own tests and fail this one.
    #[test]
    fn the_five_commands_offer_the_same_selection_completions() {
        fn candidates(command: &str, flag: &str) -> Vec<String> {
            let mut root = Cli::command();
            root.build();
            clap_complete::engine::complete(
                &mut root,
                ["hapx", command, flag, ""]
                    .into_iter()
                    .map(std::ffi::OsString::from)
                    .collect(),
                3,
                None,
            )
            .unwrap()
            .iter()
            .map(|candidate| candidate.get_value().to_string_lossy().into_owned())
            .collect()
        }

        let expected_products = candidates("build", "--product");
        let expected_modes = candidates("build", "--build-mode");
        assert!(expected_products.contains(&"default".to_owned()));
        assert!(
            expected_modes.is_empty(),
            "build-mode completion is the project's declared vocabulary only: {expected_modes:?}"
        );
        for (command, _) in PROJECT_COMMANDS {
            assert_eq!(
                candidates(command, "--product"),
                expected_products,
                "{command}"
            );
            assert_eq!(
                candidates(command, "--build-mode"),
                expected_modes,
                "{command}"
            );
        }
    }
}

#[cfg(test)]
mod proxy_cli_tests {
    use super::*;

    #[test]
    fn proxy_flags_are_accepted_before_and_after_the_subcommand() {
        for argv in [
            vec!["hapx", "--proxy", "http://proxy:8080", "build"],
            vec!["hapx", "build", "--proxy", "http://proxy:8080"],
        ] {
            let cli = Cli::try_parse_from(&argv).expect("global proxy flag parses");
            assert_eq!(
                cli.global.proxy.proxy.as_deref(),
                Some("http://proxy:8080"),
                "{argv:?}"
            );
        }

        let cli = Cli::try_parse_from([
            "hapx",
            "build",
            "--proxy",
            "http://proxy:8080",
            "--proxy-auth",
            "ntlm",
            "--proxy-user",
            "proxy-user",
            "--proxy-password",
            "secret",
            "--proxy-domain",
            "CORP",
        ])
        .unwrap();
        assert_eq!(cli.global.proxy.proxy_auth, Some(ProxyAuthChoice::Ntlm));
        assert_eq!(cli.global.proxy.proxy_domain.as_deref(), Some("CORP"));

        let cli = Cli::try_parse_from(["hapx", "--no-proxy", "build"]).unwrap();
        assert!(cli.global.proxy.no_proxy);
    }

    #[test]
    fn debug_output_redacts_proxy_credentials() {
        let cli = Cli::try_parse_from([
            "hapx",
            "--proxy",
            "http://user:sample-secret@proxy:8080",
            "--proxy-password",
            "flag-secret",
            "build",
        ])
        .unwrap();
        let debug = format!("{:?}", cli.global.proxy);
        assert!(!debug.contains("sample-secret"), "{debug}");
        assert!(!debug.contains("flag-secret"), "{debug}");
        assert!(!format!("{:?}", cli.global).contains("flag-secret"));
    }
}
