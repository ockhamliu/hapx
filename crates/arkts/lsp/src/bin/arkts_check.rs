//! `arkts_check`: the standalone batch checker for a HarmonyOS ArkTS project
//! (`docs/arkts-lsp.md`, `R5-CHECK-SYNTAX`; architecture §13).
//!
//! The checker is the analysis kernel's second consumer beside the LSP
//! server: it enumerates the project's published check targets, diagnoses each
//! **closed** file through `analysis::diagnostics(FileId, CheckProfile)`,
//! sorts the result deterministically, and renders it. It never starts an LSP
//! session, never fakes a `didOpen` and never opens a document.
//!
//! # Usage
//!
//! ```text
//! arkts_check --project-root <DIR> --sdk-root <DIR>
//!             [--profile syntax|semantic|full]
//!             [--format human|short|json|sarif] [--color auto|always|never]
//!             [--fail-on error|warning|none]
//!             [--max-parallel <N>]
//!             [--max-files <N>] [--max-dirs <N>] [--max-rounds <N>]
//! ```
//!
//! | Flag | Meaning |
//! | --- | --- |
//! | `--project-root <DIR>` | HarmonyOS project root (the directory holding `build-profile.json5`). Required. |
//! | `--sdk-root <DIR>` | DevEco SDK root used as analysis environment. Required. Either shape of an installed SDK is accepted: the platform directory (`…/sdk/default`, which holds `openharmony/`, `hms/` and `sdk-pkg.json`) or the directory that contains it (`…/sdk`). A path that is not a directory, or a directory that declares no SDK package below an accepted subroot, is accepted and reported on stderr — the SDK model then holds no package and the API-gated rules stay silent. SDK declarations are **inputs, never check targets**. |
//! | `--profile <P>` | Stage prefix: `syntax` (lexical + syntax, the default and the MVP), `semantic` (+ declaration/binder, import resolution, types), `full` (+ ArkTS restrictions, ArkUI rules). Only `full` reaches the API-gated ArkUI rules (7011/7013/7014); see the SDK contract below. |
//! | `--format <F>` | `human` (the English Cargo/rustc-style block with source excerpt and range, default), `short` (`path:line:column`), `json` (the `arkts-check/1` document; see `check::render`), `sarif` (the SARIF 2.1.0 log a code-scanning platform uploads; see `check::sarif`). |
//! | `--color <C>` | `auto` (default: colour only when stdout is a terminal and `NO_COLOR`/`TERM=dumb` permit it), `always`, or `never`. The library formatter never probes a terminal; this binary resolves the choice from its own stdout. Machine formats ignore it. |
//! | `--fail-on <S>` | `error` (default), `warning`, or `none`: the least severity that makes the run fail. |
//! | `--max-parallel <N>` | How many targets of one module-SCC group may be checked at once (default: the machine's parallelism, capped; `1` is the serial walk; values above the ceiling of 64 are clamped to it, and the clamped value is what the session uses and reports). A resource policy, not a semantic one — the report is byte-identical under every bound. |
//! | `--max-files <N>` | Maximum file reads one project load may perform (default 4096). |
//! | `--max-dirs <N>` | Maximum directory listings one load may perform (default 1024). |
//! | `--max-rounds <N>` | Maximum import-walk rounds one load may perform (default 32). |
//!
//! # The SDK root and the API level
//!
//! The SDK is the analysis environment, not a check target. Both installed
//! shapes work (`--sdk-root …/sdk/default` and `…/sdk`, whose candidate order is
//! documented in `resolution::sdk`), an empty model is announced on stderr with
//! its reason and leaves the exit code alone, and an unreadable API level makes
//! a `full` run incomplete (exit 3, `apiGate: "unknown-level"`) while
//! `syntax`/`semantic` stays complete. The full state table is in
//! `arkts_lsp::check`.
//!
//! # Exit codes (stable contract)
//!
//! | Code | Meaning |
//! | --- | --- |
//! | `0` | the report is complete and holds no diagnostic at or above `--fail-on` |
//! | `1` | the report is complete and holds at least one such diagnostic |
//! | `2` | usage error, or the project could not be discovered (missing or invalid `build-profile.json5`, a module directory that does not exist, a project root that is missing or not a directory). A clear message goes to stderr, stdout stays empty, and nothing panics. |
//! | `3` | reserved: an internal failure, or a run that could not produce a **complete** report — the read budget truncated the load, an enumerated target had no published text, an input read failed, a required project input that exists could not be read or parsed, the run's cancellation token was set before every target was reached, or the active profile reaches an API-gated rule that the SDK supplied no API level for. Any diagnostics found so far are still printed, with a warning on stderr. |
//!
//! # Output
//!
//! stdout carries the rendered report and nothing else. stderr carries the
//! project's soft discovery issues, the incompleteness warnings, and the SDK
//! environment notices (the two reasons the SDK model can hold no package, and
//! an unreadable API level that the active profile does not need). stdout is
//! byte-identical for identical disk state and identical arguments: no
//! timestamps, no absolute paths the user did not type (targets are printed
//! relative to `--project-root`), no map iteration order. Line and column are
//! **1-based**; a column counts **UTF-16 code units**, the unit LSP positions
//! use.
//!
//! # Not implemented yet
//!
//! The registered residuals — no cache/incremental schedule
//! (`R2-QUERY-CACHE`), no watch mode, no SARIF *upload*, cooperative rather
//! than signal-driven cancellation (this binary installs no handler; `hapx
//! check` wires SIGINT), `Semantic`/`Full` maturity
//! (`R5-CHECK-SEMANTIC-MATURITY`) and no real-project run
//! (`R5-CHECK-REAL-PROJECT`) — are documented with their contracts in
//! `arkts_lsp::check`. An incomplete load is never silent in any format: stdout
//! stays the diagnostic list (or a SARIF log with `executionSuccessful: false`),
//! stderr carries the reason, and the exit code is `3`.
//!

use std::io::{IsTerminal as _, Write};
use std::path::PathBuf;

use clap::Parser;

use arkts_lsp::analysis::check::CheckProfile;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::check::CheckSession;
use arkts_lsp::check::cli::{EXIT_INTERNAL, EXIT_USAGE, FailOn, exit_code, sdk_warnings, warnings};
use arkts_lsp::check::render::{Format, RenderOptions, render_with_options};

/// Batch-check a HarmonyOS ArkTS project without an editor.
#[derive(Debug, clap::Parser)]
#[command(name = "arkts_check", version, about, long_about = None)]
struct Args {
    /// HarmonyOS project root to check (the directory holding `build-profile.json5`).
    #[arg(long, value_hint = clap::ValueHint::DirPath)]
    project_root: PathBuf,

    /// DevEco SDK root used as analysis environment; SDK sources are never check targets.
    #[arg(long, value_hint = clap::ValueHint::DirPath)]
    sdk_root: PathBuf,

    /// Stage prefix to run.
    #[arg(long, value_enum, default_value = "syntax")]
    profile: CheckProfile,

    /// How to render the report.
    #[arg(long, value_enum, default_value = "human")]
    format: Format,

    /// When to colour the human report. `auto` follows the actual stdout
    /// stream (and `NO_COLOR`/`TERM=dumb`); the library never probes a
    /// terminal and never writes one.
    #[arg(long, value_enum, default_value = "auto")]
    color: ColorChoice,

    /// The least diagnostic severity that fails the run.
    #[arg(long, value_enum, default_value = "error")]
    fail_on: FailOn,

    /// How many targets of one module-SCC group may be checked at once
    /// (default: the machine's parallelism, capped; 1 is the serial walk;
    /// values above 64 are clamped to 64).
    #[arg(long)]
    max_parallel: Option<usize>,

    /// Maximum file reads one project load may perform (default 4096).
    #[arg(long)]
    max_files: Option<usize>,

    /// Maximum directory listings one project load may perform (default 1024).
    #[arg(long)]
    max_dirs: Option<usize>,

    /// Maximum import-walk rounds one project load may perform (default 32).
    #[arg(long)]
    max_rounds: Option<usize>,
}

/// The standalone checker's colour policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ColorChoice {
    Auto,
    Always,
    Never,
}

impl ColorChoice {
    /// Resolve the policy against the stream the report is about to be
    /// written to. `auto` is the ordinary terminal check; `always`/`never`
    /// are explicit overrides.
    fn enabled(self) -> bool {
        match self {
            ColorChoice::Always => true,
            ColorChoice::Never => false,
            ColorChoice::Auto => {
                std::io::stdout().is_terminal()
                    && std::env::var_os("NO_COLOR").is_none()
                    && std::env::var("TERM").map_or(true, |term| term != "dumb")
            }
        }
    }
}

impl Args {
    /// The read budget these arguments describe: every flag overrides its own
    /// field and leaves the rest at [`LoadBudget::default`].
    fn budget(&self) -> LoadBudget {
        let defaults = LoadBudget::default();
        LoadBudget {
            max_files: self.max_files.unwrap_or(defaults.max_files),
            max_dirs: self.max_dirs.unwrap_or(defaults.max_dirs),
            max_rounds: self.max_rounds.unwrap_or(defaults.max_rounds),
            ..defaults
        }
    }
}

fn main() {
    // `clap` answers `--help`/`--version` on stdout with exit 0 and every
    // usage error on stderr with exit 2, so argument handling already speaks
    // the documented code for code 2.
    let args = Args::parse();
    let code = run(&args);
    std::process::exit(code);
}

/// One checker run; the exit code the contract assigns to its outcome.
fn run(args: &Args) -> i32 {
    let mut session = match CheckSession::new(
        args.project_root.clone(),
        args.sdk_root.clone(),
        args.profile,
        args.budget(),
    ) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("arkts-check: {error}");
            return EXIT_USAGE;
        }
    };
    for warning in sdk_warnings(&session) {
        eprintln!("arkts-check: warning: {warning}");
    }
    if let Some(bound) = args.max_parallel {
        session = session.with_parallelism(bound);
    }

    let report = session.run();
    let options = RenderOptions {
        color: args.color.enabled(),
        ..RenderOptions::default()
    };
    let text = render_with_options(&report, args.format, &options);
    let mut stdout = std::io::stdout().lock();
    if let Err(error) = stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
    {
        eprintln!("arkts-check: cannot write the report: {error}");
        return EXIT_INTERNAL;
    }
    for warning in warnings(&report) {
        eprintln!("arkts-check: warning: {warning}");
    }
    exit_code(&report, args.fail_on)
}
