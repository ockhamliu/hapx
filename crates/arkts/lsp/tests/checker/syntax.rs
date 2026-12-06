//! The independent project checker (`CheckSession` + CLI).
//!
//! The checker is the analysis kernel's second consumer beside the LSP
//! adapter: it enumerates the project's
//! published check targets, runs `analysis::diagnostics(FileId, CheckProfile)`
//! per target, sorts the result deterministically, and renders it as
//! `human`/`short`/`json`/`sarif` with stable exit codes. It never starts an LSP
//! session, never fakes a `didOpen`, and never opens a document — every file
//! it reports on is a **closed** published input.
//!
//! Fixtures are hermetic temporary projects written and read on this machine
//! only: no user directory, no network, no DevEco installation.
//! The CLI tests execute the built `arkts_check` binary
//! (`CARGO_BIN_EXE_arkts_check`); the session tests drive
//! [`arkts_lsp::check::CheckSession`] in process.
//!
//! Coverage per the repository test contract:
//! * success — a clean project exits 0 with empty stdout in every format;
//! * boundary — warning-only projects under `--fail-on error`/`warning`, a
//!   budget-truncated load, an empty project, and the SDK/`oh_modules` target
//!   boundary;
//! * failure — a missing or invalid `build-profile.json5`, a nonexistent and a
//!   non-directory project root, a usage error: all exit 2, message on stderr,
//!   empty stdout, no panic;
//! * recovery — damaged inputs still produce diagnostics, byte-identically
//!   twice, never panicking;
//! * closed files only — the session answer equals the `FileId` kernel entry
//!   and planning reads nothing from the provider (the session's own
//!   `provider_reads()` re-snapshots and cannot observe a run);
//! * parse cache — a repeat diagnostics request on one snapshot is served by
//!   the snapshot's parse entry point as a `Parse` hit, not a re-parse;
//! * determinism — repeated runs are byte-identical in all four formats;
//! * SARIF — the machine format agrees with the `arkts-check/1` document item
//!   by item, percent-encodes hostile paths, keeps the UTF-16 column unit, and
//!   fails closed on an incomplete run;
//! * ordering — path, then byte offset, then code, pinned byte for byte;
//! * UTF-16/CRLF — a CJK+emoji fixture pins the exact line/column unit;
//! * profiles — `Full ⊇ Semantic ⊇ SyntaxOnly`, with a semantic-only fixture
//!   that `SyntaxOnly` must exclude.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as kernel_diagnostics};
use arkts_lsp::analysis::diagnostics::Severity;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::query::{QueryKind, QueryStat};
use arkts_lsp::check::{CheckSession, Format, JSON_SCHEMA, render};
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::SdkModel;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::cli::exit_code;
use arkts_lsp_test_support::cli::json_report;
use arkts_lsp_test_support::cli::stderr;
use arkts_lsp_test_support::cli::stdout;

// ---------------------------------------------------------------- fixture

/// `build-profile.json5`: one product, one module under `./entry`.
const BUILD_PROFILE: &str = r#"{
  "app": {
    "products": [
      {
        "name": "default",
        "targetSdkVersion": "6.0.2(22)",
        "compatibleSdkVersion": "6.0.2(22)",
        "runtimeOS": "HarmonyOS"
      }
    ]
  },
  "modules": [
    {
      "name": "entry",
      "srcPath": "./entry",
      "targets": [{ "name": "default", "applyToProducts": ["default"] }]
    }
  ]
}
"#;

/// `entry/src/main/module.json5`.
const MODULE_MANIFEST: &str = r#"{
  "name": "entry",
  "type": "entry",
  "srcEntry": "./ets/entryability/EntryAbility.ets",
  "deviceTypes": ["phone"],
  "deliveryWithInstall": true,
  "installationFree": false
}
"#;

/// `AppScope/app.json5` (optional for discovery, but its absence is a soft
/// project warning, so a fixture that claims to be clean writes it).
const APP_SCOPE: &str = r#"{
  "app": {
    "bundleName": "com.example.check",
    "versionCode": 1,
    "versionName": "1.0.0"
  }
}
"#;

/// `entry/oh-package.json5`: the module's own package manifest.
const OH_PACKAGE: &str = r#"{
  "name": "entry",
  "version": "1.0.0",
  "dependencies": { "simple": "1.0.0" }
}
"#;

/// `entry/oh_modules/.ohpm/lock.json5`: the empty dependency lock a project
/// without installed packages still carries.
const LOCK_FILE: &str = r#"{
  "packages": {}
}
"#;

/// The main page of the fixture project.
const MAIN: &str = "entry/src/main/ets/pages/Index.ets";

/// A clean ArkUI page.
const CLEAN_MAIN: &str = "@Entry\n@Component\nstruct Index {\n  build() {\n  }\n}\n";

/// A page with one lexical/syntax error: TS 1109 anchored on the `;`.
const BROKEN_MAIN: &str = "const broken: number = ;\n";

/// A temporary HarmonyOS project plus an isolated (usually empty) SDK root.
///
/// The fixture writes every manifest `ProjectModel::discover` reads, so a
/// "clean project" in these tests is one with no diagnostics **and** no soft
/// project issue; `a_clean_project_is_checked_from_frozen_inputs` pins that.
/// The SDK root is a separate **empty** tempdir: a missing or empty SDK is the
/// documented "analysis environment unknown" state, in which the API-gated
/// rules stay silent, and the CLI announces it on stderr (see
/// [`empty_sdk_warning`]) instead of claiming the environment is usable. A test
/// must never reach the installed DevEco tree.
struct Fixture {
    project: tempfile::TempDir,
    sdk: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        let fixture = Fixture {
            project: tempfile::tempdir().expect("project tempdir"),
            sdk: tempfile::tempdir().expect("sdk tempdir"),
        };
        fixture.write("build-profile.json5", BUILD_PROFILE);
        fixture.write("AppScope/app.json5", APP_SCOPE);
        fixture.write("entry/src/main/module.json5", MODULE_MANIFEST);
        fixture.write("entry/oh-package.json5", OH_PACKAGE);
        fixture.write("entry/oh_modules/.ohpm/lock.json5", LOCK_FILE);
        fixture
    }

    fn root(&self) -> &Path {
        self.project.path()
    }

    fn sdk_root(&self) -> &Path {
        self.sdk.path()
    }

    /// Write `rel` below the project root, creating parent directories.
    fn write(&self, rel: &str, text: &str) {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture directory");
        }
        std::fs::write(&path, text).expect("write fixture file");
    }

    fn remove(&self, rel: &str) {
        let path = self.root().join(rel);
        std::fs::remove_file(&path)
            .unwrap_or_else(|error| panic!("remove {}: {error}", path.display()));
    }

    /// Write `rel` below the **SDK root** (the analysis environment).
    fn write_sdk(&self, rel: &str, text: &str) {
        let path = self.sdk_root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture directory");
        }
        std::fs::write(&path, text).expect("write fixture file");
    }

    /// An open session over this fixture.
    fn session(&self, profile: CheckProfile, budget: LoadBudget) -> CheckSession {
        CheckSession::new(self.root(), self.sdk_root(), profile, budget)
            .expect("the fixture must be a discoverable project")
    }

    /// The checker binary cargo built for this test.
    ///
    /// The path is resolved at **compile time** (`env!`), which is where cargo
    /// provides it for an integration test of a package with that binary target;
    /// if the CLI target is ever removed this test target stops compiling instead
    /// of silently skipping. A runtime `env::var_os` lookup would instead read
    /// the invoking shell's environment and fail every CLI case with a message
    /// about a missing binary that is not missing.
    fn checker_binary() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_arkts_check"))
    }

    /// A checker invocation rooted at this fixture, run from the project root.
    fn cli(&self) -> Command {
        self.cli_with_roots(self.root(), self.sdk_root())
    }

    /// A checker invocation with explicit roots, run from the project root:
    /// the CLI arguments are **replaced**, never appended (a repeated flag is a
    /// usage error, which is exactly what two of the failure tests assert).
    fn cli_with_roots(&self, project: &Path, sdk: &Path) -> Command {
        let mut command = Command::new(Fixture::checker_binary());
        command
            .arg("--project-root")
            .arg(project)
            .arg("--sdk-root")
            .arg(sdk)
            .current_dir(self.root());
        command
    }

    /// Run the checker with `args` and collect its output.
    fn run(&self, args: &[&str]) -> Output {
        self.cli().args(args).output().expect("run arkts_check")
    }
}

/// The SDK notice this fixture's SDK root earns on stderr.
///
/// The fixture deliberately passes an **empty** tempdir as its SDK root (see
/// [`Fixture`]), and the SDK-availability contract announces that:
/// `is_available()` means "packages were indexed", so a directory that declares
/// no package says so instead of passing as a usable environment. The note is
/// the whole stderr of a run with no project issue; stdout and the exit code
/// are untouched by it (the API-gated rules stay silent, and an absent SDK is
/// the documented "analysis environment unknown" state, not an incomplete
/// read).
fn empty_sdk_warning(fixture: &Fixture) -> String {
    format!(
        "arkts-check: warning: SDK root {} is a directory but declares no SDK package (tried \
         {{openharmony,harmonyos}}/ets and ets below it, and below each child directory); no SDK \
         package was indexed and the API-gated rules stay silent\n",
        fixture.sdk_root().display()
    )
}

// --------------------------------------------------- closed files, end to end

/// A project of closed files is diagnosed end to end without the LSP.
///
/// The LSP adapter's URI entry refuses every document the editor has not
/// opened, so a CI run (or any other process without a `didOpen`) cannot ask it
/// "what is wrong with this project?". The checker CLI is that way: it
/// enumerates the project's published check targets, diagnoses each closed file
/// through the `FileId` entry, and reports with a stable exit code.
#[test]
fn a_projects_closed_files_are_checked_end_to_end_without_the_lsp() {
    let fixture = Fixture::new();
    fixture.write(MAIN, BROKEN_MAIN);

    let output = fixture.run(&[]);
    let errors = stderr(&output);
    assert_eq!(
        exit_code(&output),
        1,
        "a project with a syntax error must fail the check\nstderr: {errors}"
    );
    assert_eq!(
        stdout(&output),
        concat!(
            "error[1109]: Expression expected.\n",
            " --> entry/src/main/ets/pages/Index.ets:1:24\n",
            "  |\n",
            "1 | const broken: number = ;\n",
            "  |                        ^\n",
            "  |\n",
        )
    );
    assert_eq!(
        errors,
        empty_sdk_warning(&fixture),
        "a complete run with no project issue warns about the SDK environment and nothing else"
    );
}

// ---------------------------------------------------------------- success

/// A clean project: exit 0 and **empty stdout in every format** (the JSON and
/// SARIF documents are printed only when there is something to report).
///
/// stderr carries the one notice this fixture's environment earns — its SDK
/// root is an empty tempdir — and nothing else: a clean project adds no
/// diagnostic, no project issue and no incompleteness warning.
#[test]
fn a_clean_project_exits_zero_with_empty_output_in_every_format() {
    let fixture = Fixture::new();
    fixture.write(MAIN, CLEAN_MAIN);

    for format in ["human", "short", "json", "sarif"] {
        let output = fixture.run(&["--format", format]);
        assert_eq!(exit_code(&output), 0, "format {format}");
        assert_eq!(stdout(&output), "", "format {format} must print nothing");
        assert_eq!(
            stderr(&output),
            empty_sdk_warning(&fixture),
            "format {format} must warn about the SDK environment and nothing else"
        );
    }
}

/// The session's own end-to-end shape: one clean closed file, one target, one
/// complete report, zero provider reads once the inputs are frozen.
#[test]
fn a_clean_project_is_checked_from_frozen_inputs() {
    let fixture = Fixture::new();
    fixture.write(MAIN, CLEAN_MAIN);

    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();

    assert_eq!(report.targets(), 1);
    assert_eq!(report.checked(), 1);
    assert!(report.is_complete(), "a default budget must not truncate");
    assert!(report.unreadable().is_empty());
    assert_eq!(
        report.issues(),
        &[],
        "the fixture writes every manifest discovery reads"
    );
    assert_eq!(report.diagnostics(), &[]);
    // Two measurements, both real: what planning itself read (the session's
    // `provider_reads()` cannot see a run — it re-snapshots with a fresh read
    // memo — so it would pass however much planning read), and what a *held*
    // snapshot does when a query is repeated on it.
    assert_eq!(
        session.planning_provider_reads(),
        0,
        "planning reads the frozen inputs only"
    );
    let snapshot = session.snapshot();
    let file_id = snapshot
        .file_id_for_path(&fixture.root().join("entry/src/main/ets/pages/Index.ets"))
        .expect("the checked target is interned");
    let reads_before = snapshot.provider_reads();
    let _ = kernel_diagnostics(&snapshot, file_id, CheckProfile::SyntaxOnly);
    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "every answer after the load comes from frozen inputs"
    );
    assert_eq!(
        session.targets(),
        [fixture.root().join("entry/src/main/ets/pages/Index.ets")]
    );
}

/// A closed file with a syntax error is diagnosed through the session, at the
/// documented 1-based UTF-16 line/column.
#[test]
fn a_closed_file_with_a_syntax_error_is_diagnosed() {
    let fixture = Fixture::new();
    fixture.write(MAIN, BROKEN_MAIN);

    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();

    assert_eq!(report.targets(), 1);
    assert_eq!(report.checked(), 1);
    let diagnostics = report.diagnostics();
    assert_eq!(
        diagnostics.len(),
        1,
        "one syntax error expected: {diagnostics:#?}"
    );
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic.path, "entry/src/main/ets/pages/Index.ets");
    assert_eq!(diagnostic.line, 1);
    assert_eq!(diagnostic.column, 24);
    assert_eq!(diagnostic.offset, 23);
    assert_eq!(diagnostic.severity, Severity::Error);
    assert_eq!(diagnostic.code_number(), 1109);
}

// --------------------------------------------------------------- boundary

/// `--fail-on` is a threshold, not a filter: a warning-only project passes
/// under `error`, fails under `warning`, and never fails under `none`.
///
/// The warning is ArkUI 7003 (`mainStructMissingDecorators`, severity 2 in the
/// reference linter), the only warning the `full` profile produces for a
/// struct that has a `build` method but no component decorator while the SDK
/// API level is unknown.
#[test]
fn a_warning_only_project_fails_only_under_fail_on_warning() {
    let fixture = Fixture::new();
    fixture.write(MAIN, "struct Index {\n  build() {\n  }\n}\n");

    let warning = concat!(
        "warning[7003]: Decorator '@Component', '@ComponentV2', or '@CustomDialog' is missing for struct 'Index'.\n",
        " --> entry/src/main/ets/pages/Index.ets:1:8\n",
        "  |\n",
        "1 | struct Index {\n",
        "  |        ^^^^^\n",
        "2 |   build() {\n",
        "  |\n",
    );

    let default = fixture.run(&["--profile", "full"]);
    assert_eq!(
        exit_code(&default),
        0,
        "--fail-on error tolerates a warning"
    );
    assert_eq!(stdout(&default), warning);

    let strict = fixture.run(&["--profile", "full", "--fail-on", "warning"]);
    assert_eq!(exit_code(&strict), 1, "--fail-on warning fails on it");
    assert_eq!(stdout(&strict), warning);

    let lax = fixture.run(&["--profile", "full", "--fail-on", "none"]);
    assert_eq!(exit_code(&lax), 0, "--fail-on none never fails");
    assert_eq!(stdout(&lax), warning);

    let json = fixture.run(&["--profile", "full", "--format", "json"]);
    let report = json_report(&json);
    assert_eq!(report["diagnostics"][0]["severity"], "warning");
    assert_eq!(report["diagnostics"][0]["code"], 7003);
}

/// A load the read budget truncates is reported, never silently clean: exit 3,
/// `"truncated": true`, the unread target named, and a warning on stderr.
#[test]
fn a_budget_truncated_load_is_reported_and_never_reads_as_clean() {
    let fixture = Fixture::new();
    fixture.write(MAIN, CLEAN_MAIN);

    let output = fixture.run(&["--max-files", "0", "--format", "json"]);
    assert_eq!(
        exit_code(&output),
        3,
        "an incomplete report must not share exit 0 with a clean one"
    );
    let report = json_report(&output);
    assert_eq!(report["truncated"], true);
    assert_eq!(report["checked"], 0);
    assert_eq!(report["targets"], 1);
    assert_eq!(
        report["unreadable"],
        serde_json::json!(["entry/src/main/ets/pages/Index.ets"])
    );
    let errors = stderr(&output);
    assert!(
        errors.contains("truncated by the read budget"),
        "stderr must say why the report is incomplete: {errors}"
    );

    // The session agrees, and says the same thing without a process boundary.
    let mut session = fixture.session(
        CheckProfile::SyntaxOnly,
        LoadBudget {
            max_files: 0,
            ..LoadBudget::default()
        },
    );
    let session_report = session.run();
    assert!(session_report.truncated());
    assert!(!session_report.is_complete());
    assert_eq!(session_report.checked(), 0);
    assert_eq!(
        session_report.unreadable(),
        ["entry/src/main/ets/pages/Index.ets"]
    );
}

/// The one truncation shape in which `CheckReport::is_complete`'s
/// `!self.truncated` term is the whole account of the incompleteness.
///
/// The `--max-files 0` pin above trips **two** terms at once (the load is
/// truncated *and* the enumerated target is unreadable), so it cannot hold the
/// truncation term to account: a report that lost the term still looks
/// incomplete there. This fixture is the complementary shape. The enumeration
/// walks the source root depth-first and stops the moment the directory budget
/// is spent, so the target list is a prefix of the project's — but every target
/// it did enumerate is read in full: `unreadable` is empty and
/// `checked == targets`, so `!self.truncated` is the only false term.
///
/// Both budgets below are that shape, and they truncate for two different
/// reasons: `3` cuts the **enumeration** (one of the two page directories is
/// never listed), `4` lets the enumeration finish and cuts the **closure** (the
/// `oh_modules` package scan is refused), so the dependency inputs are a prefix
/// while the target set is complete.
///
/// Were the truncation term dropped, this report would claim completeness: the
/// CLI would become exit 0 with empty stdout in all four formats, and the
/// session report would be complete.
#[test]
fn a_directory_budget_truncation_is_incomplete_even_when_every_target_was_read() {
    let fixture = Fixture::new();
    // Two sibling page directories: the walk reaches the second one first
    // (children are visited in sorted order, last first) and runs out of
    // directory budget on the first.
    fixture.write("entry/src/main/ets/pages/p1/one.ets", CLEAN_MAIN);
    fixture.write("entry/src/main/ets/pages/p2/two.ets", CLEAN_MAIN);

    for (max_dirs, targets) in [(3usize, 1usize), (4, 2)] {
        let budget = LoadBudget {
            max_dirs,
            ..LoadBudget::default()
        };
        let mut session = fixture.session(CheckProfile::SyntaxOnly, budget);
        let report = session.run();
        assert!(report.truncated(), "max-dirs {max_dirs} truncates the load");
        assert_eq!(report.targets(), targets, "max-dirs {max_dirs}");
        assert_eq!(
            report.checked(),
            targets,
            "every enumerated target was read, so the unreadable term is not what fails"
        );
        assert!(
            report.unreadable().is_empty(),
            "max-dirs {max_dirs}: {:?}",
            report.unreadable()
        );
        assert!(
            !report.is_complete(),
            "max-dirs {max_dirs}: a truncated load is never complete"
        );

        let truncation = format!(
            "arkts-check: warning: the project load was truncated by the read budget \
             ({targets} of {targets} targets checked); the report is a prefix of the project \
             and must not be read as clean\n"
        );
        let expected_stderr = format!("{}{truncation}", empty_sdk_warning(&fixture));

        for format in ["human", "short", "json", "sarif"] {
            let output = fixture.run(&["--max-dirs", &max_dirs.to_string(), "--format", format]);
            assert_eq!(
                exit_code(&output),
                3,
                "max-dirs {max_dirs}, format {format}: an incomplete report must not share \
                 exit 0 with a clean one\nstderr: {}",
                stderr(&output)
            );
            assert_eq!(
                stderr(&output),
                expected_stderr,
                "max-dirs {max_dirs}, format {format}: the reason must be on stderr"
            );
            if format == "json" {
                let document = json_report(&output);
                assert_eq!(document["truncated"], true);
                assert_eq!(document["targets"], targets);
                assert_eq!(document["checked"], targets);
                assert_eq!(document["unreadable"], serde_json::json!([]));
                assert_eq!(document["diagnostics"], serde_json::json!([]));
            } else if format == "sarif" {
                // The machine format says it in the same terms: an empty
                // `results`, the incompleteness term named in the property bag,
                // and a run that did not succeed.
                let log: serde_json::Value =
                    serde_json::from_str(&stdout(&output)).expect("a SARIF log");
                let run = &log["runs"][0];
                assert_eq!(run["results"], serde_json::json!([]));
                assert_eq!(run["properties"]["truncated"], true);
                assert_eq!(run["properties"]["complete"], false);
                assert_eq!(run["properties"]["targets"], targets);
                assert_eq!(run["properties"]["checked"], targets);
                assert_eq!(run["invocations"][0]["executionSuccessful"], false);
                assert_eq!(
                    run["invocations"][0]["toolExecutionNotifications"]
                        .as_array()
                        .expect("the reason is carried in the log")
                        .len(),
                    1,
                    "the truncation is the only false term"
                );
            } else {
                assert_eq!(
                    stdout(&output),
                    "",
                    "max-dirs {max_dirs}, format {format}: stdout stays the diagnostic list, \
                     so an incomplete run with no diagnostic prints nothing there and is told \
                     apart from a clean one by the exit code"
                );
            }
        }
    }
}

/// A directory enumeration cut by the **page budget** is the same kind of
/// incompleteness as a budget-truncated walk: the source-root enumeration is
/// the stable smallest prefix of the project, the enumerated target is read in
/// full, and the only thing wrong is that the enumeration stopped — so the
/// report is incomplete and the CLI contract answers exit 3.
///
/// Since the seam's `max_dir_entries` is a *page size*, not a
/// per-directory cut: a one-entry page size alone would enumerate both files
/// (in two pages) and be complete. The truncation here is the explicit
/// `max_dir_pages` budget, which is the genuinely unrecoverable bound that
/// replaced the old single-listing one.
#[test]
fn a_seam_truncated_listing_is_incomplete_and_exits_three() {
    let fixture = Fixture::new();
    fixture.write("entry/src/main/ets/alpha.ets", CLEAN_MAIN);
    fixture.write("entry/src/main/ets/beta.ets", CLEAN_MAIN);

    let budget = LoadBudget {
        max_dir_entries: 1,
        max_dir_pages: 1,
        ..LoadBudget::default()
    };
    let mut session = fixture.session(CheckProfile::SyntaxOnly, budget);
    let report = session.run();

    assert!(
        report.truncated(),
        "the enumeration was cut by the page budget"
    );
    assert_eq!(
        report.targets(),
        1,
        "the enumeration is the stable smallest source-file prefix"
    );
    assert_eq!(report.checked(), 1, "the one enumerated target was read");
    assert!(
        report.unreadable().is_empty(),
        "nothing failed to read, so truncation is the only false term"
    );
    assert!(
        !report.is_complete(),
        "a truncated enumeration is never a complete claim"
    );
    assert_eq!(
        arkts_lsp::check::cli::exit_code(&report, arkts_lsp::check::cli::FailOn::Error),
        arkts_lsp::check::cli::EXIT_INTERNAL,
        "the CLI contract answers 3 for an incomplete report"
    );
}

/// A project without a single source file is complete with zero targets — the
/// report says so instead of inventing a diagnostic.
#[test]
fn an_empty_project_is_complete_with_zero_targets() {
    let fixture = Fixture::new();

    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();
    assert_eq!(report.targets(), 0);
    assert_eq!(report.checked(), 0);
    assert!(report.is_complete());
    assert_eq!(report.diagnostics(), &[]);

    let output = fixture.run(&["--format", "json"]);
    assert_eq!(exit_code(&output), 0);
    assert_eq!(stdout(&output), "", "nothing to report, nothing printed");
}

// ------------------------------------------------- targets versus inputs

/// SDK declarations and `oh_modules` sources are analysis inputs, not check
/// targets: both are read (the imports resolve, and the damaged dependency is
/// in the published file table) and neither is ever diagnosed.
///
/// Both imports are *used* in `main.ets` on purpose: the empty semantic report
/// below is the claim being tested, and it would otherwise also carry the
/// declaration stage's unused-import warning for the
/// unreferenced `broken` binding — a different rule with a different owner.
#[test]
fn a_dependency_source_is_an_analysis_input_and_not_a_check_target() {
    let fixture = Fixture::new();
    fixture.write(
        MAIN,
        "import { packed } from 'simple';\n\
         import { broken } from '@ohos.broken';\n\
         const total: number = packed;\n\
         const other: number = broken;\n",
    );
    // A damaged dependency under the module's `oh_modules` root.
    fixture.write(
        "entry/oh_modules/simple/index.ets",
        "export const packed: number = ;\n",
    );
    // A damaged declaration in the SDK tree (the analysis environment).
    fixture.write_sdk(
        "openharmony/ets/api/@ohos.broken.d.ts",
        "declare const broken: number = ;\n",
    );

    // The semantic profile resolves imports, so an unresolved `simple` or
    // `@ohos.broken` would be reported here: the empty result is the proof
    // that both inputs were found and read.
    let mut session = fixture.session(CheckProfile::Semantic, LoadBudget::default());
    let report = session.run();
    let dependency = fixture.root().join("entry/oh_modules/simple/index.ets");

    assert_eq!(
        session.targets(),
        [fixture.root().join(MAIN)],
        "only project sources are targets"
    );
    assert!(
        session.snapshot().known_paths().contains(&dependency),
        "the dependency must still have been read as an analysis input, \
         otherwise this pin is vacuous: {:?}",
        session.snapshot().known_paths()
    );
    assert_eq!(
        report.diagnostics(),
        &[],
        "the damaged dependency and SDK declaration are inputs, never targets"
    );
    assert!(report.is_complete());

    let output = fixture.run(&["--profile", "semantic", "--format", "json"]);
    assert_eq!(exit_code(&output), 0);
    assert_eq!(
        stdout(&output),
        "",
        "a clean project prints nothing even with damaged dependencies"
    );
}

// ---------------------------------------------------------------- failure

/// A missing `build-profile.json5` is a discovery error: exit 2, the reason on
/// stderr, nothing on stdout.
#[test]
fn a_missing_build_profile_exits_two_with_a_discovery_message() {
    let fixture = Fixture::new();
    fixture.write(MAIN, CLEAN_MAIN);
    fixture.remove("build-profile.json5");

    let output = fixture.run(&[]);
    assert_eq!(exit_code(&output), 2);
    assert_eq!(stdout(&output), "", "exit 2 writes no partial report");
    let errors = stderr(&output);
    assert!(
        errors.contains("cannot discover a HarmonyOS project")
            && errors.contains("missing required file build-profile.json5"),
        "the discovery message must name the missing manifest: {errors}"
    );
}

/// An unparseable `build-profile.json5` is a discovery error too.
#[test]
fn an_invalid_build_profile_exits_two() {
    let fixture = Fixture::new();
    fixture.write("build-profile.json5", "{ \"app\": { \n");

    let output = fixture.run(&[]);
    assert_eq!(exit_code(&output), 2);
    assert_eq!(stdout(&output), "");
    let errors = stderr(&output);
    assert!(
        errors.contains("cannot discover a HarmonyOS project") && errors.contains("JSON5"),
        "the discovery message must say the manifest is invalid: {errors}"
    );
}

/// A project root that does not exist, or that is a file rather than a
/// directory, is a discovery error with a clear detail.
#[test]
fn a_project_root_that_is_missing_or_a_file_exits_two() {
    let fixture = Fixture::new();

    let missing_root = fixture.root().join("nope");
    let missing = fixture
        .cli_with_roots(&missing_root, fixture.sdk_root())
        .output()
        .expect("run arkts_check");
    assert_eq!(exit_code(&missing), 2);
    assert_eq!(stdout(&missing), "");
    assert!(
        stderr(&missing).contains("is unusable"),
        "stderr: {}",
        stderr(&missing)
    );

    let profile_path = fixture.root().join("build-profile.json5");
    let file = fixture
        .cli_with_roots(&profile_path, fixture.sdk_root())
        .output()
        .expect("run arkts_check");
    assert_eq!(exit_code(&file), 2);
    assert_eq!(stdout(&file), "");
    assert!(
        stderr(&file).contains("not a directory"),
        "stderr: {}",
        stderr(&file)
    );
}

/// Argument errors are usage errors: `clap` answers them on stderr with exit 2,
/// the process contract for a native entry point.
#[test]
fn a_usage_error_exits_two_without_output() {
    let fixture = Fixture::new();
    fixture.write(MAIN, CLEAN_MAIN);

    let bad_value = fixture.run(&["--format", "jsonl"]);
    assert_eq!(
        exit_code(&bad_value),
        2,
        "the format list is the checker's own enum, so nothing else is accepted"
    );
    assert_eq!(stdout(&bad_value), "");
    assert!(stderr(&bad_value).contains("--format"));

    let bad_profile = fixture.run(&["--profile", "everything"]);
    assert_eq!(exit_code(&bad_profile), 2);
    assert_eq!(stdout(&bad_profile), "");
    assert!(stderr(&bad_profile).contains("--profile"));

    // The required flags are missing entirely.
    let mut bare = Command::new(Fixture::checker_binary());
    bare.current_dir(fixture.root());
    let missing_flag = bare.output().expect("run arkts_check");
    assert_eq!(exit_code(&missing_flag), 2);
    assert_eq!(stdout(&missing_flag), "");
    assert!(stderr(&missing_flag).contains("--project-root"));
}

// --------------------------------------------------------------- recovery

/// Damaged inputs still produce diagnostics, twice identically, and nothing
/// panics on the way.
#[test]
fn damaged_inputs_still_report_diagnostics_and_never_panic() {
    let fixture = Fixture::new();
    fixture.write(MAIN, BROKEN_MAIN);
    fixture.write(
        "entry/src/main/ets/pages/unterminated.ets",
        "const s = 'abc\n",
    );
    fixture.write("entry/src/main/ets/pages/junk.ets", "}\n}\n");

    let first = fixture.run(&[]);
    assert_eq!(exit_code(&first), 1);
    let report = stdout(&first);
    for path in [
        "entry/src/main/ets/pages/Index.ets",
        "entry/src/main/ets/pages/junk.ets",
        "entry/src/main/ets/pages/unterminated.ets",
    ] {
        assert!(report.contains(path), "missing {path} in:\n{report}");
    }

    let second = fixture.run(&[]);
    assert_eq!(stdout(&second), report, "damaged input stays deterministic");
    let errors = stderr(&first);
    assert!(
        !errors.contains("panicked") && !errors.contains("RUST_BACKTRACE"),
        "the checker must not panic: {errors}"
    );
}

// ------------------------------------------------------------ determinism

/// Identical disk state renders byte-identical stdout **and** stderr in every
/// format, from a different working directory the second time: repeated runs
/// produce exactly the same diagnostics, in the same order.
#[test]
fn repeated_runs_are_byte_identical_in_every_format() {
    let fixture = Fixture::new();
    fixture.write(MAIN, BROKEN_MAIN);
    fixture.write(
        "entry/src/main/ets/pages/other.ets",
        "interface I {\n  x: number;\n  x: string;\n}\n",
    );

    for format in ["human", "short", "json", "sarif"] {
        let args = ["--profile", "semantic", "--format", format];
        let first = fixture.run(&args);
        let second = fixture
            .cli()
            .current_dir(fixture.sdk_root())
            .args(args)
            .output()
            .expect("run arkts_check");
        assert!(
            !stdout(&first).is_empty(),
            "format {format} must have something to compare"
        );
        assert_eq!(stdout(&first), stdout(&second), "format {format} stdout");
        assert_eq!(stderr(&first), stderr(&second), "format {format} stderr");
        assert_eq!(
            exit_code(&first),
            exit_code(&second),
            "format {format} exit"
        );
    }

    // Independent baseline. The loop above is self-consistency: both runs can
    // be identically wrong. These are the fixture's committed answers, written
    // from the two source files rather than captured from a run:
    // * `const broken: number = ;` is TS 1109 on the `;` at 1:24 (byte 23);
    // * `interface I { x: number; x: string; }` reports TS 2300 on **every**
    //   member sharing the name (2:3 and 3:3) and TS 2717 on the later one
    //   (3:3), in the kernel's declaration order.
    let short = fixture.run(&["--profile", "semantic", "--format", "short"]);
    assert_eq!(exit_code(&short), 1);
    assert_eq!(
        stdout(&short),
        "entry/src/main/ets/pages/Index.ets:1:24\n\
         entry/src/main/ets/pages/other.ets:2:3\n\
         entry/src/main/ets/pages/other.ets:3:3\n\
         entry/src/main/ets/pages/other.ets:3:3\n"
    );
    let document = json_report(&fixture.run(&["--profile", "semantic", "--format", "json"]));
    let items: Vec<(u64, u64, u64, u64, &str)> = document["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .map(|diagnostic| {
            (
                diagnostic["code"].as_u64().expect("code"),
                diagnostic["line"].as_u64().expect("line"),
                diagnostic["column"].as_u64().expect("column"),
                diagnostic["offset"].as_u64().expect("offset"),
                diagnostic["severity"].as_str().expect("severity"),
            )
        })
        .collect();
    assert_eq!(
        items,
        vec![
            (1109, 1, 24, 23, "error"),
            (2300, 2, 3, 16, "error"),
            (2300, 3, 3, 29, "error"),
            (2717, 3, 3, 29, "error"),
        ],
        "the JSON document's code/line/column/offset/severity per item"
    );
    let sarif = json_report(&fixture.run(&["--profile", "semantic", "--format", "sarif"]));
    let results = sarif["runs"][0]["results"]
        .as_array()
        .expect("SARIF results");
    assert_eq!(results.len(), 4);
    let rule_ids: Vec<&str> = results
        .iter()
        .map(|result| result["ruleId"].as_str().expect("ruleId"))
        .collect();
    assert_eq!(rule_ids, ["1109", "2300", "2300", "2717"]);
}

// ------------------------------------------------------- closed files only

/// The checker and the kernel agree, file by file: every target is a closed
/// file (never opened), the session's answer is exactly
/// `analysis::diagnostics(snapshot, FileId, profile)` projected to offsets,
/// codes, severities and messages, and diagnosing after the load reads nothing
/// from the provider.
#[test]
fn the_closed_file_answer_equals_the_file_id_kernel_entry() {
    let fixture = Fixture::new();
    fixture.write(MAIN, BROKEN_MAIN);
    fixture.write(
        "entry/src/main/ets/pages/types.ets",
        "const value: number = 'text';\n",
    );

    let mut session = fixture.session(CheckProfile::Semantic, LoadBudget::default());
    let report = session.run();
    assert_eq!(report.targets(), 2);
    assert_eq!(report.checked(), 2);

    let snapshot = session.snapshot();
    for target in session.targets() {
        assert!(
            snapshot.document_by_path(target).is_none(),
            "{} must never have been opened as a document",
            target.display()
        );
        let file_id = snapshot
            .file_id_for_path(target)
            .expect("a checked target is interned");
        let kernel: Vec<(u32, u32, Severity, String)> =
            kernel_diagnostics(&snapshot, file_id, CheckProfile::Semantic)
                .into_iter()
                .map(|diagnostic| {
                    (
                        u32::from(diagnostic.range.start()),
                        diagnostic.code.number(),
                        diagnostic.severity,
                        diagnostic.message,
                    )
                })
                .collect();
        let display = target
            .strip_prefix(fixture.root())
            .expect("target below the project root")
            .to_string_lossy()
            .replace('\\', "/");
        let checked: Vec<(u32, u32, Severity, String)> = report
            .diagnostics()
            .iter()
            .filter(|diagnostic| diagnostic.path == display)
            .map(|diagnostic| {
                (
                    diagnostic.offset,
                    diagnostic.code_number(),
                    diagnostic.severity,
                    diagnostic.message.clone(),
                )
            })
            .collect();
        assert_eq!(
            checked, kernel,
            "the checker's answer for {display} must be the kernel's"
        );
    }

    assert!(
        !report.diagnostics().is_empty(),
        "the fixture must have diagnostics to compare"
    );
    // Planning's own reads (the session accessor cannot observe a run: it
    // re-snapshots), and the memo of the very snapshot the kernel diagnostics
    // above were asked of — a read there would have moved it.
    assert_eq!(
        session.planning_provider_reads(),
        0,
        "planning reads the frozen inputs only"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a preloaded snapshot answers every diagnostic from frozen inputs"
    );
}

/// A diagnostics request is served by the snapshot's **single parse entry
/// point** (`AnalysisSnapshot::parse_id`), so the host's cross-request parse
/// cache answers it rather than the parser running again.
///
/// The measurement is the public counter seam, not a comment: after the run has
/// parsed the target once, a repeat `analysis::check::diagnostics` request for
/// the same `FileId` on the same snapshot records **zero executions and exactly
/// one hit**, and reads nothing from the provider. A check path that calls
/// `parse_with_config` itself can only ever record an execution.
#[test]
fn a_diagnostics_request_is_served_by_the_parse_cache() {
    let fixture = Fixture::new();
    fixture.write(MAIN, BROKEN_MAIN);
    let mut session = fixture.session(CheckProfile::Semantic, LoadBudget::default());
    let report = session.run();
    assert_eq!(report.checked(), 1, "one target, checked");
    assert_eq!(report.diagnostics().len(), 1, "one error to compare");

    let snapshot = session.snapshot();
    let file_id = snapshot
        .file_id_for_path(&session.targets()[0])
        .expect("a checked target is interned");
    let counters = snapshot.query_counters();
    let parse_before = counters.snapshot_of(QueryKind::Parse);
    let reads_before = snapshot.provider_reads();

    let first = kernel_diagnostics(&snapshot, file_id, CheckProfile::Semantic);
    let after_first = counters.snapshot_of(QueryKind::Parse);
    let second = kernel_diagnostics(&snapshot, file_id, CheckProfile::Semantic);
    let after_second = counters.snapshot_of(QueryKind::Parse);

    assert_eq!(
        first, second,
        "one snapshot repeats one answer for one file"
    );
    assert!(!first.is_empty(), "the fixture carries a diagnostic");
    assert_eq!(
        delta(after_first, parse_before),
        QueryStat::new(0, 1),
        "the request after the run is a parse-cache hit, not a re-parse"
    );
    assert_eq!(
        delta(after_second, after_first),
        QueryStat::new(0, 1),
        "and so is every later request on the same snapshot"
    );
    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "a parse answered by the cache reads nothing from the provider"
    );
}

/// The counter delta between two observations of one kind.
fn delta(after: QueryStat, before: QueryStat) -> QueryStat {
    QueryStat::new(
        after.executions - before.executions,
        after.hits - before.hits,
    )
}

// ------------------------------------------------- FileId queries and the load

/// A `FileId`-keyed query on a file with **no published text** refuses — empty
/// answer, no provider read, and no parse recorded at all (a refusal is not a
/// parse, so it fabricates neither an execution nor a hit).
///
/// The file exists on disk and carries a syntax error, so a `parse_id` that
/// fell back to the provider would both move `provider_reads()` and answer with
/// a diagnostic: either observation fails this pin.
///
/// The id is interned through [`AnalysisHost::set_file_source_root`], the
/// public entry loading uses for a file it has discovered but not read ([`MAIN`]
/// is never loaded here, so the host's input table is empty). The companion pin
/// [`a_load_that_publishes_nothing_interns_nothing`] records why the id cannot
/// come from a `CheckSession` with a zero budget.
#[test]
fn a_file_id_query_never_reaches_the_provider_when_nothing_is_published() {
    let fixture = Fixture::new();
    fixture.write(MAIN, BROKEN_MAIN);

    let project = Arc::new(
        ProjectModel::discover_with_error(fixture.root())
            .expect("the fixture must be discoverable"),
    );
    let mut host = AnalysisHost::new(
        project,
        Arc::new(SdkModel::new(fixture.sdk_root().to_path_buf())),
    );
    let path = fixture.root().join(MAIN);
    assert!(
        !host.inputs().is_published_file(&path),
        "nothing has been loaded, so nothing is published"
    );

    let root_id = host
        .snapshot()
        .source_root_for_path(&path)
        .expect("the project's source-root plan knows the page directory");
    let file_id = host.set_file_source_root(&path_to_uri(&path), root_id);

    let snapshot = host.snapshot();
    assert!(
        snapshot.text(file_id).is_none(),
        "an interned file with no published text"
    );
    assert!(
        snapshot.parse_config(file_id).is_some(),
        "the path itself parses — otherwise this pin would not exercise parse_id's text \
         resolution at all"
    );

    let counters = snapshot.query_counters();
    let parse_before = counters.snapshot_of(QueryKind::Parse);
    let executions_before = counters.executions(QueryKind::Parse);
    let reads_before = snapshot.provider_reads();

    let mut probes = 0usize;
    for profile in [
        CheckProfile::SyntaxOnly,
        CheckProfile::Semantic,
        CheckProfile::Full,
    ] {
        assert!(
            kernel_diagnostics(&snapshot, file_id, profile).is_empty(),
            "an unpublished file has no diagnostics to invent"
        );
        probes += 1;
    }
    assert_eq!(probes, 3, "three profiles over one file");
    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "a FileId-keyed query must never read the provider"
    );
    assert_eq!(
        counters.snapshot_of(QueryKind::Parse),
        parse_before,
        "a refusal records nothing: neither an execution nor a hit"
    );
    assert_eq!(counters.executions(QueryKind::Parse), executions_before);
}

/// A `CheckSession` whose budget publishes nothing does not even **intern** its
/// enumerated targets, so no `FileId` exists for them and the report's
/// `unreadable` list is the only record of the files it could not read.
///
/// The last two assertions are the read pins. [`CheckSession::provider_reads`]
/// cannot see a run — it takes a fresh snapshot per call and a snapshot starts
/// with a fresh read memo — so it would stay at zero however much a run read.
/// The planning boundary's own counter is captured on the snapshot the run
/// planned on, so it can move, and the imports-only stat beside it says *why*
/// the read count is zero here: with nothing published, planning resolved
/// nothing, so no imports-only query ran at all.
#[test]
fn a_load_that_publishes_nothing_interns_nothing() {
    let fixture = Fixture::new();
    fixture.write(MAIN, BROKEN_MAIN);
    let budget = LoadBudget {
        max_files: 0,
        ..LoadBudget::default()
    };
    let mut session = fixture.session(CheckProfile::SyntaxOnly, budget);
    let report = session.run();
    assert!(report.truncated());
    assert_eq!(report.targets(), 1, "the target is enumerated");
    assert_eq!(report.checked(), 0);
    assert_eq!(report.unreadable().len(), 1);
    assert_eq!(
        report.unreadable(),
        [MAIN.to_string()],
        "the display path is the record of the file that was not read"
    );
    for path in session.targets() {
        assert!(
            session.file_id_for_path(path).is_none(),
            "a target nothing was published for is not in the file table: {}",
            path.display()
        );
    }
    assert_eq!(
        session.planning_stat(QueryKind::ModuleImports),
        QueryStat::ZERO,
        "a load that published nothing gives planning nothing to read: no target is \
         planned, so no imports-only query runs"
    );
    assert_eq!(
        session.planning_provider_reads(),
        0,
        "planning never reached the provider — and unlike `provider_reads()`, this count \
         is taken on the snapshot the run planned on, so it can move when planning reads"
    );
}

// ---------------------------------------------------------------- ordering

/// The report is a fact of the run: the full half-open range and the source
/// excerpt survive after the file is deleted, because the renderer consumes
/// what the check captured rather than re-reading the disk.
#[test]
fn a_diagnostic_keeps_its_full_range_and_excerpt_after_the_source_is_deleted() {
    let fixture = Fixture::new();
    fixture.write(MAIN, BROKEN_MAIN);
    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();
    let diagnostic = &report.diagnostics()[0];
    let span = diagnostic.span.expect("the kernel range is expressible");
    assert_eq!((span.start.offset, span.end.offset), (23, 24));
    assert_eq!((span.start.line, span.start.column), (1, 24));
    assert_eq!(
        (span.end.line, span.end.column),
        (1, 25),
        "the end is the exclusive UTF-16 position"
    );
    let excerpt = diagnostic
        .excerpt
        .as_ref()
        .expect("the excerpt is captured");
    assert_eq!(excerpt.path(), MAIN);
    assert_eq!(excerpt.line(1), Some("const broken: number = ;"));

    std::fs::remove_file(fixture.root().join(MAIN)).expect("delete the checked source");
    let human = render(&report, Format::Human);
    assert!(
        human.contains("1 | const broken: number = ;"),
        "the block still shows the check-time source: {human}"
    );
    assert!(human.contains("  |                        ^"), "{human}");
}

/// The report order is the documented key — path, then byte offset, then code,
/// then message — pinned byte for byte. The duplicate-member fixture puts two
/// diagnostics on the *same* offset, so the code tiebreak is visible: 2300
/// (`DeclarationDuplicateTypeMember`) is declared before 2717
/// (`TypeSubsequentPropertyMismatch`), which is also the kernel's own
/// `finalize` order.
#[test]
fn the_report_order_is_path_then_offset_then_code() {
    let fixture = Fixture::new();
    fixture.write("entry/src/main/ets/pages/z.ets", "const z: number = ;\n");
    fixture.write(
        "entry/src/main/ets/pages/a.ets",
        "const a: number = ;\nconst b: number = ;\ninterface I {\n  x: number;\n  x: string;\n}\n",
    );

    let output = fixture.run(&["--profile", "semantic", "--format", "short"]);
    assert_eq!(exit_code(&output), 1);
    assert_eq!(
        stdout(&output),
        "entry/src/main/ets/pages/a.ets:1:19\n\
         entry/src/main/ets/pages/a.ets:2:19\n\
         entry/src/main/ets/pages/a.ets:4:3\n\
         entry/src/main/ets/pages/a.ets:5:3\n\
         entry/src/main/ets/pages/a.ets:5:3\n\
         entry/src/main/ets/pages/z.ets:1:19\n"
    );

    let human = stdout(&fixture.run(&["--profile", "semantic"]));
    let first = human.find("error[2300]").expect("2300 is rendered");
    let second = human.find("error[2717]").expect("2717 is rendered");
    assert!(
        first < second,
        "the code tiebreak must follow the kernel's declaration order: {human}"
    );
    assert_eq!(
        human
            .matches("--> entry/src/main/ets/pages/a.ets:5:3")
            .count(),
        2,
        "both diagnostics stay anchored on the same offset: {human}"
    );
}

// -------------------------------------------------------------- UTF-16/CRLF

/// The standalone checker resolves its colour policy from its own stdout and
/// passes it to the shared block formatter, which never probes a terminal.
#[test]
fn the_standalone_checker_colours_the_human_block_when_asked() {
    let fixture = Fixture::new();
    fixture.write(MAIN, BROKEN_MAIN);

    let never = fixture.run(&["--color", "never"]);
    assert_eq!(exit_code(&never), 1);
    assert!(!stdout(&never).contains('\u{1b}'));

    let always = fixture.run(&["--color", "always"]);
    assert_eq!(exit_code(&always), 1);
    assert!(
        stdout(&always).contains("\u{1b}[31m"),
        "{}",
        stdout(&always)
    );
    assert!(
        stdout(&always).contains("\u{1b}[34m"),
        "{}",
        stdout(&always)
    );

    let short = fixture.run(&["--color", "always", "--format", "short"]);
    assert_eq!(exit_code(&short), 1);
    assert!(
        !stdout(&short).contains('\u{1b}'),
        "machine formats stay plain"
    );
}

/// The line/column unit, pinned: **1-based** line, **1-based UTF-16
/// code-unit** column, plus the 0-based byte offset in JSON.
///
/// The fixture's second line holds one CJK character and one emoji before the
/// error, so the three candidate units disagree and the assertion can only
/// pass for UTF-16: the `;` sits at UTF-16 column 43, character column 42,
/// byte column 47, on line 2 (the CRLF line ending must not count as a line).
#[test]
fn crlf_and_cjk_emoji_pin_the_line_and_column_unit() {
    let fixture = Fixture::new();
    // Line 1: `// 前缀 😀` + CRLF (16 bytes). Line 2: one CJK and one emoji
    // before the `;`.
    fixture.write(
        MAIN,
        "// 前缀 😀\r\nconst note = '值😀'; const count: number = ;\r\n",
    );

    let human = fixture.run(&[]);
    assert_eq!(exit_code(&human), 1);
    assert_eq!(
        stdout(&human),
        concat!(
            "error[1109]: Expression expected.\n",
            " --> entry/src/main/ets/pages/Index.ets:2:43\n",
            "  |\n",
            "1 | // 前缀 😀\n",
            "2 | const note = '值😀'; const count: number = ;\n",
            "  |                                            ^\n",
            "  |\n",
        )
    );

    let json = json_report(&fixture.run(&["--format", "json"]));
    let diagnostic = &json["diagnostics"][0];
    assert_eq!(diagnostic["line"], 2);
    assert_eq!(diagnostic["column"], 43, "the column is UTF-16 code units");
    assert_eq!(diagnostic["offset"], 62, "the offset is 0-based bytes");
}

// ------------------------------------------------- file-leading BOM

/// The UTF-8 encoding of U+FEFF, written as `\u{FEFF}` so this test file
/// carries no hidden mark of its own.
const BOM: &str = "\u{FEFF}";

/// A file-leading UTF-8 BOM is an encoding marker, not an illegal character.
///
/// The reproduction in is exactly this: real `.ets` files of the
/// `sample-project` sample open with U+FEFF, hvigor's compiler
/// compiles them, and the checker reported TS 1127 "Invalid character." at
/// 1:1 for each of the three. A marked clean page is therefore a clean page —
/// exit 0 and empty stdout in every format, the same contract an unmarked
/// clean page has.
#[test]
fn a_file_leading_byte_order_mark_is_clean_source() {
    let fixture = Fixture::new();
    fixture.write(MAIN, &format!("{BOM}{CLEAN_MAIN}"));

    for format in ["human", "short", "json", "sarif"] {
        let output = fixture.run(&["--format", format]);
        assert_eq!(exit_code(&output), 0, "format {format}");
        assert_eq!(
            stdout(&output),
            "",
            "format {format}: the mark must add no report"
        );
    }
    assert_eq!(
        stderr(&fixture.run(&[])),
        empty_sdk_warning(&fixture),
        "the mark adds no project issue either"
    );
}

/// Skipping the mark does not move a real diagnostic: the report keeps the
/// byte offset and the UTF-16 column of the text that carries the mark, so an
/// unmarked and a marked copy of the same page differ by exactly the mark —
/// three bytes, one UTF-16 code unit, no line.
///
/// This is the "keep the original text offsets consistent with the UTF-16
/// positions" half of the issue's acceptance: the unmarked twin still reports
/// the `;` at 1:24 / offset 23 (the value the checker's own end-to-end test
/// pins) and the marked one at 1:25 / offset 26.
#[test]
fn a_byte_order_mark_shifts_a_diagnostic_by_the_mark_alone() {
    let fixture = Fixture::new();

    fixture.write(MAIN, BROKEN_MAIN);
    let unmarked = fixture.run(&["--format", "json"]);
    assert_eq!(exit_code(&unmarked), 1);

    fixture.write(MAIN, &format!("{BOM}{BROKEN_MAIN}"));
    let marked = fixture.run(&["--format", "json"]);
    assert_eq!(exit_code(&marked), 1);

    let plain = json_report(&unmarked);
    let shifted = json_report(&marked);
    assert_eq!(plain["diagnostics"].as_array().map(Vec::len), Some(1));
    assert_eq!(shifted["diagnostics"].as_array().map(Vec::len), Some(1));
    let plain = &plain["diagnostics"][0];
    let shifted = &shifted["diagnostics"][0];
    assert_eq!(plain["code"], 1109);
    assert_eq!(shifted["code"], 1109);
    assert_eq!(plain["message"], shifted["message"]);
    assert_eq!(plain["line"], 1);
    assert_eq!(
        shifted["line"], 1,
        "a mark on line 1 must not start a second line"
    );
    assert_eq!(plain["column"], 24, "the unmarked page is unchanged");
    assert_eq!(plain["offset"], 23, "the unmarked page is unchanged");
    assert_eq!(
        shifted["column"], 25,
        "the column counts the mark, as the original text does"
    );
    assert_eq!(
        shifted["offset"], 26,
        "the offset is 23 + the mark's three bytes"
    );
}

/// A mark must not swallow the character that follows it. A real illegal
/// character keeps its own TS 1127 report, anchored on itself and not on the
/// mark — and the same character in the first position of the unmarked twin is
/// still reported at 1:1, so the fix cannot be a "drop the first character"
/// change that would pass a real error through.
#[test]
fn a_byte_order_mark_does_not_hide_a_real_illegal_character() {
    let fixture = Fixture::new();

    fixture.write(MAIN, "const value = £;\n");
    let unmarked = fixture.run(&["--format", "json"]);
    assert_eq!(exit_code(&unmarked), 1);

    fixture.write(MAIN, &format!("{BOM}const value = £;\n"));
    let marked = fixture.run(&["--format", "json"]);
    assert_eq!(exit_code(&marked), 1);

    for (report, column, offset) in [
        (json_report(&unmarked), 15, 14),
        (json_report(&marked), 16, 17),
    ] {
        let diagnostic = &report["diagnostics"][0];
        assert_eq!(diagnostic["code"], 1127);
        assert_eq!(diagnostic["message"], "Invalid character.");
        assert_eq!(diagnostic["severity"], "error");
        assert_eq!(diagnostic["line"], 1);
        assert_eq!(
            diagnostic["column"], column,
            "1127 anchors on the `£`, not on the mark"
        );
        assert_eq!(diagnostic["offset"], offset);
    }
}

// ---------------------------------------------------------------- profiles

/// `SyntaxOnly` excludes a semantic-only diagnostic, `Semantic` includes it,
/// and `Full` contains `Semantic` — the cumulative stage gates of
/// `CheckProfile`, observed through the checker.
///
/// `types.ets` is the semantic-only probe (a type error with no syntax error).
/// `mixed.ets` shows the parser's recovery boundary: the statement *after* a
/// syntax error is not type-checked, so its second declaration contributes no
/// 2322 — the gates are still strictly cumulative because `Full` adds the
/// ArkUI warning.
#[test]
fn syntax_only_excludes_semantic_diagnostics_and_full_contains_semantic() {
    let fixture = Fixture::new();
    // Types only: a type error and no syntax error.
    fixture.write(
        "entry/src/main/ets/pages/types.ets",
        "const value: number = 'text';\n",
    );
    // Syntax only: a missing expression, no type error.
    fixture.write(MAIN, BROKEN_MAIN);
    // Both, plus the ArkUI warning the full profile adds.
    fixture.write(
        "entry/src/main/ets/pages/mixed.ets",
        "struct Mixed {\n  build() {\n    const broken: number = ;\n    const value: number = 'text';\n  }\n}\n",
    );

    let codes = |profile: CheckProfile| -> Vec<u32> {
        let mut session = fixture.session(profile, LoadBudget::default());
        session
            .run()
            .diagnostics()
            .iter()
            .map(|diagnostic| diagnostic.code_number())
            .collect()
    };
    let syntax = codes(CheckProfile::SyntaxOnly);
    let semantic = codes(CheckProfile::Semantic);
    let full = codes(CheckProfile::Full);

    assert_eq!(
        syntax,
        vec![1109, 1109],
        "SyntaxOnly sees the two missing expressions and nothing else"
    );
    assert_eq!(
        semantic,
        vec![1109, 1109, 2322],
        "Semantic adds the type-only file's 2322"
    );
    assert_eq!(
        full,
        vec![1109, 7003, 1109, 2322],
        "Full adds the ArkUI warning ahead of mixed.ets's later syntax error"
    );

    let set = |codes: &[u32]| {
        codes
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<u32>>()
    };
    assert!(
        set(&syntax).is_subset(&set(&semantic)) && set(&semantic).is_subset(&set(&full)),
        "the profiles are cumulative: SyntaxOnly ⊆ Semantic ⊆ Full"
    );
    assert!(
        set(&syntax) != set(&semantic) && set(&semantic) != set(&full),
        "the fixture must make each gate observable"
    );
}

/// `Semantic`/`Full` report the type stage's **assignment family** (issue
/// end to end through the batch checker, on closed files: a plain `=`
/// whose value does not fit the target's declared type is one 2322 anchored on
/// the target, and a target that can never be written is one 2364 — each with
/// the 1-based, UTF-16 column the CLI contract promises. `SyntaxOnly` reaches
/// neither, because the family is a type-stage rule.
///
/// The expectations are the reference's own (DevEco 26.0.0.821 / TS 4.9.5
/// strict; the probe and its raw output are recorded in
/// `analysis::ty::diagnostics`).
#[test]
fn the_semantic_profile_reports_the_assignment_family() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/ets/pages/Assign.ets",
        "let x: number;\nx = 'a';\n",
    );
    fixture.write(
        "entry/src/main/ets/pages/Target.ets",
        "function f(): number { return 1; }\nf() = 1;\n",
    );

    let output = fixture.run(&["--profile", "semantic", "--format", "json"]);
    assert_eq!(exit_code(&output), 1, "a type diagnostic fails the check");
    let json = json_report(&output);
    let rendered: Vec<(String, u32, u32, u32)> = json["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .map(|diagnostic| {
            (
                diagnostic["path"].as_str().expect("path").to_string(),
                diagnostic["line"].as_u64().expect("line") as u32,
                diagnostic["column"].as_u64().expect("column") as u32,
                diagnostic["code"].as_u64().expect("code") as u32,
            )
        })
        .collect();
    assert_eq!(
        rendered,
        vec![
            (
                "entry/src/main/ets/pages/Assign.ets".to_string(),
                2,
                1,
                2322
            ),
            (
                "entry/src/main/ets/pages/Target.ets".to_string(),
                2,
                1,
                2364
            ),
        ]
    );

    let human = stdout(&fixture.run(&["--profile", "semantic"]));
    assert!(
        human.contains("error[2322]: Type 'string' is not assignable to type 'number'.")
            && human.contains(
                "error[2364]: The left-hand side of an assignment expression must be a variable or a property access."
            ),
        "the human format carries the reference messages: {human}"
    );

    // The parse/binder profile reaches no assignment rule.
    let syntax = fixture.run(&["--profile", "syntax", "--format", "json"]);
    assert_eq!(exit_code(&syntax), 0);
    assert_eq!(stdout(&syntax), "");
}

// ------------------------------------------------------------ honesty pins

/// A project missing its optional manifests still checks, but the soft issues
/// are never silent: they are named on stderr while stdout stays the pure
/// diagnostic list.
#[test]
fn a_project_without_its_optional_manifests_reports_the_issues_on_stderr() {
    let fixture = Fixture::new();
    fixture.write(MAIN, CLEAN_MAIN);
    fixture.remove("entry/oh-package.json5");

    let output = fixture.run(&[]);
    assert_eq!(exit_code(&output), 0);
    assert_eq!(stdout(&output), "");
    let errors = stderr(&output);
    assert!(
        errors.contains("project issue") && errors.contains("oh-package.json5"),
        "stderr must carry the soft discovery issue: {errors}"
    );
}

/// A missing SDK root is accepted as "analysis environment unknown" and
/// announced, because the API-gated rules are silent in that state.
#[test]
fn a_missing_sdk_root_is_announced_and_not_a_discovery_failure() {
    let fixture = Fixture::new();
    fixture.write(MAIN, CLEAN_MAIN);

    let missing_sdk = fixture.root().join("no-sdk");
    let output = fixture
        .cli_with_roots(fixture.root(), &missing_sdk)
        .output()
        .expect("run arkts_check");
    assert_eq!(exit_code(&output), 0);
    assert_eq!(stdout(&output), "");
    assert!(
        stderr(&output).contains("is not a directory"),
        "stderr: {}",
        stderr(&output)
    );
}

/// The four formats render one report: the CLI adds no rendering of its own
/// beyond the documented contract, and an empty report renders empty in all of
/// them.
#[test]
fn every_format_renders_the_same_report() {
    let fixture = Fixture::new();
    fixture.write(MAIN, BROKEN_MAIN);
    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();

    assert_eq!(
        render(&report, Format::Human),
        concat!(
            "error[1109]: Expression expected.\n",
            " --> entry/src/main/ets/pages/Index.ets:1:24\n",
            "  |\n",
            "1 | const broken: number = ;\n",
            "  |                        ^\n",
            "  |\n",
        )
    );
    assert_eq!(
        render(&report, Format::Short),
        "entry/src/main/ets/pages/Index.ets:1:24\n"
    );
    let json = render(&report, Format::Json);
    assert!(
        json.starts_with(&format!("{{\n  \"schema\": \"{JSON_SCHEMA}\",")),
        "the document must open with its schema: {json}"
    );
    assert!(json.ends_with("}\n"), "the document ends with one newline");

    let empty = Fixture::new();
    empty.write(MAIN, CLEAN_MAIN);
    let mut session = empty.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();
    for format in [Format::Human, Format::Short, Format::Json, Format::Sarif] {
        assert_eq!(render(&report, format), "", "format {}", format.as_str());
    }
}

// -------------------------------------------------------------------- SARIF

/// `--format sarif` writes a SARIF 2.1.0 log whose every item matches the
/// `arkts-check/1` document the same run writes with `--format json`.
///
/// This is the cross-format contract the issue asks for, checked where it is
/// falsifiable: two processes over the same fixture, compared item by item —
/// rule id ↔ `code`, level ↔ `severity`, `ruleIndex` ↔ the descriptor it
/// points at, region ↔ `line`/`column`, and the URI ↔ the project-root relative
/// path the JSON document carries. The renderer has no rule catalogue of its
/// own, so a rule that exists in one document and not the other would be a real
/// divergence, and a mapping typed twice is where one would come from.
#[test]
fn the_sarif_log_matches_the_json_document_item_by_item() {
    let fixture = Fixture::new();
    fixture.write(MAIN, BROKEN_MAIN);
    fixture.write(
        "entry/src/main/ets/pages/other.ets",
        "interface I {\n  x: number;\n  x: string;\n}\n",
    );
    // A path with a space and a non-ASCII name, so the URI in the log is not
    // the path in the document.
    fixture.write(
        "entry/src/main/ets/pages/my pages/页面.ets",
        "const s = ;\n",
    );

    let json: serde_json::Value =
        serde_json::from_str(&stdout(&fixture.run(&["--format", "json"]))).expect("the document");
    let log: serde_json::Value =
        serde_json::from_str(&stdout(&fixture.run(&["--format", "sarif"]))).expect("the log");

    assert_eq!(log["version"], "2.1.0");
    assert_eq!(
        log["$schema"],
        arkts_lsp::check::SARIF_SCHEMA,
        "the log names the specification's schema"
    );
    let run = &log["runs"][0];
    assert_eq!(run["columnKind"], "utf16CodeUnits");
    assert_eq!(run["properties"]["complete"], true);

    let diagnostics = json["diagnostics"].as_array().expect("the document's list");
    let results = run["results"].as_array().expect("the log's list");
    assert_eq!(
        results.len(),
        diagnostics.len(),
        "every diagnostic is reported once, in both documents"
    );

    for (result, diagnostic) in results.iter().zip(diagnostics) {
        assert_eq!(
            result["properties"]["code"].to_string(),
            diagnostic["code"].to_string(),
            "the rule id is the numeric code"
        );
        assert_eq!(
            result["ruleId"].as_str().expect("a rule id is a string"),
            diagnostic["code"].to_string(),
            "ruleId is the code, so a CI allowlist keyed on it is the same key"
        );
        assert_eq!(result["message"]["text"], diagnostic["message"]);
        assert_eq!(result["properties"]["severity"], diagnostic["severity"]);
        assert_eq!(result["properties"]["path"], diagnostic["path"]);
        assert_eq!(
            result["properties"]["offset"].to_string(),
            diagnostic["offset"].to_string()
        );
        let region = &result["locations"][0]["physicalLocation"]["region"];
        assert_eq!(
            region["startLine"].to_string(),
            diagnostic["line"].to_string()
        );
        assert_eq!(
            region["startColumn"].to_string(),
            diagnostic["column"].to_string(),
            "the column unit is UTF-16 in both documents"
        );

        // The URI is the percent-encoded relative path, and the rule
        // cross-reference names the result's own descriptor.
        let uri = result["locations"][0]["physicalLocation"]["artifactLocation"]["uri"]
            .as_str()
            .expect("the uri is a string");
        assert!(!uri.contains(' '), "a URI carries no space: {uri}");
        let descriptor = &run["tool"]["driver"]["rules"]
            [result["ruleIndex"].as_u64().expect("an index") as usize];
        assert_eq!(descriptor["id"], result["ruleId"]);
        assert!(descriptor["name"].is_string(), "{descriptor}");
    }

    // The space and the non-ASCII name really were encoded, so the test above
    // compared two spellings rather than the same string twice.
    let encoded = results
        .iter()
        .filter_map(|result| {
            result["locations"][0]["physicalLocation"]["artifactLocation"]["uri"].as_str()
        })
        .find(|uri| uri.contains("%20"))
        .expect("the fixture path with a space is percent-encoded");
    assert!(
        encoded.contains("%E9%A1%B5%E9%9D%A2"),
        "the non-ASCII name is percent-encoded too: {encoded}"
    );

    // The completeness facts the JSON document states under its own names are
    // the same facts, under the same names.
    for field in [
        "profile",
        "targets",
        "checked",
        "truncated",
        "loadFailures",
        "apiGate",
        "cancelled",
    ] {
        assert_eq!(run["properties"][field], json[field], "{field}");
    }
    assert_eq!(run["properties"]["unreadable"], json["unreadable"]);
    assert_eq!(run["properties"]["projectIssues"], json["projectIssues"]);
}

/// A path with an emoji in it keeps its UTF-16 column: the emoji is one code
/// point and two code units, so a renderer that counted code points or bytes
/// would land on a different column than the JSON document.
#[test]
fn a_multi_byte_name_does_not_shift_the_column_of_the_diagnostic_after_it() {
    let fixture = Fixture::new();
    // `const s = ""; const t = ;` — the emoji is on line 1, the diagnostic on
    // line 2, so the column difference is the whole point.
    fixture.write(
        "entry/src/main/ets/pages/页面.ets",
        "const emoji = \"🦀\";\nconst t = ;\n",
    );

    let json: serde_json::Value =
        serde_json::from_str(&stdout(&fixture.run(&["--format", "json"]))).expect("the document");
    let log: serde_json::Value =
        serde_json::from_str(&stdout(&fixture.run(&["--format", "sarif"]))).expect("the log");

    let diagnostic = json["diagnostics"]
        .as_array()
        .expect("one list")
        .first()
        .expect("the fixture has one diagnostic");
    assert_eq!(diagnostic["line"], 2);
    assert_eq!(diagnostic["column"], 11);

    let result = &log["runs"][0]["results"][0];
    assert_eq!(
        result["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
        "entry/src/main/ets/pages/%E9%A1%B5%E9%9D%A2.ets"
    );
    let region = &result["locations"][0]["physicalLocation"]["region"];
    assert_eq!(region["startLine"], 2);
    assert_eq!(region["startColumn"], 11, "UTF-16 code units, as declared");
}

/// An incomplete run is never presented as a successful one, in the machine
/// format either: the log still prints, says it did not succeed, and lists the
/// reason, while the exit code stays the checker's own.
#[test]
fn an_incomplete_run_says_so_in_the_log_and_still_exits_three() {
    let fixture = Fixture::new();
    fixture.write(MAIN, BROKEN_MAIN);

    let output = fixture.run(&["--format", "sarif", "--max-files", "0"]);
    assert_eq!(
        exit_code(&output),
        3,
        "the rendering does not move the process status\nstderr: {}",
        stderr(&output)
    );
    let log: serde_json::Value =
        serde_json::from_str(&stdout(&output)).expect("an incomplete run still writes its log");
    let run = &log["runs"][0];
    assert_eq!(run["invocations"][0]["executionSuccessful"], false);
    assert_eq!(run["properties"]["complete"], false);
    let reasons = run["invocations"][0]["toolExecutionNotifications"]
        .as_array()
        .expect("the reasons are in the log");
    assert!(!reasons.is_empty(), "a failing flag names why: {log}");
    // Whatever the run could not finish, it still reports what it found.
    assert_eq!(run["results"].as_array().map(Vec::len), Some(0));

    // The log and stderr carry the same reasons, written once: the log reuses
    // the checker's own account of an incomplete run rather than a second set
    // of sentences. stderr's first line is this fixture's SDK environment
    // notice, which is about the environment rather than about the run; the
    // rest is the run's own account.
    let human = stderr(&fixture.run(&["--format", "human", "--max-files", "0"]));
    let about_the_run = human
        .strip_prefix(empty_sdk_warning(&fixture).as_str())
        .expect("the SDK environment notice comes first");
    let accounted: Vec<&str> = about_the_run
        .lines()
        .map(|line| line.trim_start_matches("arkts-check: warning: "))
        .collect();
    assert_eq!(
        accounted.len(),
        reasons.len(),
        "the log carries exactly the reasons stderr prints about the run: {accounted:?}"
    );
    for reason in accounted {
        assert!(
            stderr(&output).contains(reason),
            "the same run's stderr carries it too: {reason}"
        );
        assert!(
            reasons
                .iter()
                .any(|notification| notification["message"]["text"]
                    .as_str()
                    .is_some_and(|text| text == reason)),
            "and the log names it: {log}"
        );
    }
}
