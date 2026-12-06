//! The completion-scale regression entry point, as a Cargo-native target
//!
//! This target drives `examples/completion_scale_bench.rs` with
//! `--layers`/`--out`/`--baseline`/`--fail-on-regression`/`--debug` and
//! classifies the child's exit status (0 agreement, 2 usage or report error,
//! 3 a lost candidate under `--fail-on-regression`). Its pure parsing layer
//! keeps the contract testable:
//!
//! * [`parse`], [`command`] and [`classify`] are pure, so every flag, the
//!   `HAPX_SCALE_LAYERS` selector and the 0/2/3 classification are pinned
//!   against a [`RecordingRunner`] instead of a real build;
//! * [`small_scale_correctness_regression`] runs the measurement library
//!   in-process at a small corpus shape and fails when an oracle answer is lost
//!   or incomplete — this is the default, deterministic regression;
//! * [`generate_completion_scale_report`] is the explicit opt-in measurement:
//!   it drives the real example and writes `target/performance/<run>/`.
//!
//! # Exit codes
//!
//! The Cargo test itself exits 0/1 like every other test; a child's own status
//! is never re-emitted. When the child exits 2 or 3 the failure message carries
//! the real code and says which class it belongs to.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp_test_support::completion_scale::{
    REPORT_SCHEMA, REPORT_VERSION, ScaleSpec, measure_spec,
};

/// The layers the entry point measures when nothing selects others.
const DEFAULT_LAYERS: &str = "1k,4k,10k";

/// The environment selector the example also honours.
const LAYERS_ENV: &str = "HAPX_SCALE_LAYERS";

/// The environment selector for an optional baseline directory.
const BASELINE_ENV: &str = "HAPX_SCALE_BASELINE";

/// The environment selector that turns a lost candidate into a failure.
///
/// This is the reachable input for `--fail-on-regression`: the example exits 3
/// only when it is passed, and this target passes it exactly when this variable
/// is a truthy flag, so a baseline comparison run through `cargo test` fails
/// when the baseline found a candidate the run lost.
const FAIL_ENV: &str = "HAPX_SCALE_FAIL_ON_REGRESSION";

/// The example the report comes from.
const EXAMPLE: &str = "completion_scale_bench";

// --------------------------------------------------------------- the options

/// One run's options, mirroring the benchmark CLI plus `--verbose`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScaleOptions {
    layers: String,
    out: PathBuf,
    baseline: Option<PathBuf>,
    fail_on_regression: bool,
    debug: bool,
    verbose: bool,
}

/// What one argument line asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Parsed {
    /// Run with these options.
    Run(ScaleOptions),
    /// `--help`: print the usage and exit zero.
    Help,
}

/// The usage text, naming every accepted flag.
fn usage() -> String {
    "usage: completion_scale [--layers 1k,4k,10k,50k] [--out DIR] \
     [--baseline DIR|FILE] [--fail-on-regression] [--debug] [--verbose]\n\
     \x20 --layers              comma-separated layers; defaults to HAPX_SCALE_LAYERS or \
     1k,4k,10k\n\
     \x20 --out                 write this run's reports into DIR\n\
     \x20 --baseline            compare against a previous run's report(s)\n\
     \x20 --fail-on-regression  fail when the baseline found a candidate this run lost\n\
     \x20 --debug               build the debug profile (faster to compile, slower to run)\n\
     \x20 --verbose             print the benchmark command before running it"
        .to_owned()
}

/// Parse `args`, defaulting `--layers` from `env_layers` and requiring `--out`.
///
/// A missing `--out`, an unknown flag or a flag without its value is an error
/// the caller reports as the shell's class 2; `--help` is [`Parsed::Help`].
fn parse(
    args: &[String],
    env_layers: Option<&str>,
    baseline_env: Option<&str>,
) -> Result<Parsed, String> {
    let mut layers: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut baseline: Option<PathBuf> = env_baseline(baseline_env);
    let mut fail_on_regression = false;
    let mut debug = false;
    let mut verbose = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--layers" => layers = Some(take_value(args, &mut index, "--layers")?),
            "--out" => out = Some(PathBuf::from(take_value(args, &mut index, "--out")?)),
            "--baseline" => {
                baseline = Some(PathBuf::from(take_value(args, &mut index, "--baseline")?))
            }
            "--fail-on-regression" => fail_on_regression = true,
            "--debug" => debug = true,
            "--verbose" => verbose = true,
            "--help" | "-h" => return Ok(Parsed::Help),
            other => return Err(format!("unknown argument {other:?}\n{}", usage())),
        }
        index += 1;
    }
    let out = out.ok_or_else(|| format!("--out DIR is required\n{}", usage()))?;
    let layers = layers
        .filter(|layers| !layers.trim().is_empty())
        .or_else(|| {
            env_layers
                .map(str::trim)
                .filter(|layers| !layers.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| DEFAULT_LAYERS.to_owned());
    Ok(Parsed::Run(ScaleOptions {
        layers,
        out,
        baseline,
        fail_on_regression,
        debug,
        verbose,
    }))
}

/// The value of `flag`, taken from `index + 1`.
fn take_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("missing value for {flag}\n{}", usage()))
}

/// Whether an environment value is a truthy switch.
///
/// `1`, `true`, `yes` and `on` (any case, surrounding whitespace ignored) are
/// true; unset, empty, `0`, `false`, `no` and `off` are false. A typo is a
/// false switch rather than a silent `--fail-on-regression`, because a
/// comparison that fails for an unrelated reason is worse than one that does
/// not fail at all — and this input is documented, not guessed.
fn env_flag(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// The baseline an environment variable names, when it is set and non-empty.
fn env_baseline(value: Option<&str>) -> Option<PathBuf> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

// --------------------------------------------------------------- the command

/// One subprocess invocation: the program and its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Invocation {
    program: String,
    args: Vec<String>,
}

impl Invocation {
    /// The command line, quoted for a human.
    fn display(&self) -> String {
        let mut line = self.program.clone();
        for argument in &self.args {
            line.push(' ');
            if argument.contains(' ') {
                line.push('"');
                line.push_str(argument);
                line.push('"');
            } else {
                line.push_str(argument);
            }
        }
        line
    }
}

/// The benchmark command a run executes.
fn command(options: &ScaleOptions) -> Invocation {
    let mut args = vec!["run".to_owned(), "-p".to_owned(), "arkts-lsp".to_owned()];
    if !options.debug {
        args.push("--release".to_owned());
    }
    args.push("--example".to_owned());
    args.push(EXAMPLE.to_owned());
    args.push("--".to_owned());
    args.push("--layers".to_owned());
    args.push(options.layers.clone());
    args.push("--out".to_owned());
    args.push(options.out.display().to_string());
    if let Some(baseline) = &options.baseline {
        args.push("--compare".to_owned());
        args.push(baseline.display().to_string());
    }
    if options.fail_on_regression {
        args.push("--fail-on-regression".to_owned());
    }
    Invocation {
        program: "cargo".to_owned(),
        args,
    }
}

// ---------------------------------------------------------------- the result

/// How the child's exit status classifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// 0: the run agreed with its baseline (or had none).
    Agreement,
    /// 2: a usage or report error.
    Usage,
    /// 3: the baseline found a candidate this run lost.
    Regression,
    /// Any other status.
    Other(i32),
}

/// The benchmark CLI's classification, kept exactly.
fn classify(code: i32) -> Class {
    match code {
        0 => Class::Agreement,
        2 => Class::Usage,
        3 => Class::Regression,
        other => Class::Other(other),
    }
}

// -------------------------------------------------------------- the executor

/// Runs one [`Invocation`] and reports its exit status.
trait Runner {
    fn run(&self, invocation: &Invocation) -> Result<i32, String>;
}

/// The production runner.
struct CargoRunner;

impl Runner for CargoRunner {
    fn run(&self, invocation: &Invocation) -> Result<i32, String> {
        let status = ProcessCommand::new(&invocation.program)
            .args(&invocation.args)
            .status()
            .map_err(|error| format!("running {}: {error}", invocation.display()))?;
        Ok(status.code().unwrap_or(-1))
    }
}

/// A runner that mirrors the example's regression contract exactly.
///
/// `examples/completion_scale_bench.rs` counts a regression as
/// `divergence.baseline_found && !divergence.layer_found`, and exits 3 only
/// when that count is non-zero **and** `--fail-on-regression` was passed;
/// without the flag it prints the divergence and exits 0. The test that uses
/// this computes the count with the real [`ScaleReport::divergences`] over real
/// measured reports, so the fake lies only in *where* the loss came from, never
/// in how it is judged.
struct ExampleContractRunner {
    regressions: usize,
    invocations: RefCell<Vec<Invocation>>,
}

impl ExampleContractRunner {
    /// A runner whose run lost `regressions` baseline candidates.
    fn having_lost(regressions: usize) -> ExampleContractRunner {
        ExampleContractRunner {
            regressions,
            invocations: RefCell::new(Vec::new()),
        }
    }

    /// The invocations it saw, in order.
    fn invocations(&self) -> Vec<Invocation> {
        self.invocations.borrow().clone()
    }
}

impl Runner for ExampleContractRunner {
    fn run(&self, invocation: &Invocation) -> Result<i32, String> {
        self.invocations.borrow_mut().push(invocation.clone());
        let flagged = invocation
            .args
            .iter()
            .any(|argument| argument == "--fail-on-regression");
        Ok(if self.regressions > 0 && flagged {
            3
        } else {
            0
        })
    }
}

/// A runner that records every invocation and replays scripted exit codes.
///
/// This is the recording executor the orchestration is tested through: no
/// build, no example, no real cargo, but the exact command and the exact
/// classification.
#[derive(Default)]
struct RecordingRunner {
    invocations: RefCell<Vec<Invocation>>,
    codes: RefCell<VecDeque<i32>>,
}

impl RecordingRunner {
    /// A runner that answers each invocation with `codes`, in order.
    fn answering(codes: &[i32]) -> RecordingRunner {
        RecordingRunner {
            invocations: RefCell::new(Vec::new()),
            codes: RefCell::new(codes.iter().copied().collect()),
        }
    }

    /// The invocations it saw, in order.
    fn invocations(&self) -> Vec<Invocation> {
        self.invocations.borrow().clone()
    }
}

impl Runner for RecordingRunner {
    fn run(&self, invocation: &Invocation) -> Result<i32, String> {
        self.invocations.borrow_mut().push(invocation.clone());
        Ok(self.codes.borrow_mut().pop_front().unwrap_or(0))
    }
}

/// Execute one run, reporting a child failure with its real code.
///
/// The message distinguishes the two non-zero classes the benchmark CLI
/// defined, and always carries the code, so a bare `1` is never mistaken for a
/// regression.
fn execute<R: Runner>(
    options: &ScaleOptions,
    runner: &R,
    out: &mut dyn Write,
) -> Result<(), String> {
    let invocation = command(options);
    if options.verbose {
        writeln!(out, "completion-scale: {}", invocation.display())
            .map_err(|error| format!("printing the command: {error}"))?;
    }
    let code = runner.run(&invocation)?;
    match classify(code) {
        Class::Agreement => Ok(()),
        Class::Usage => Err(format!(
            "completion-scale: the benchmark reported a usage or report error (exit {code})\n{}",
            invocation.display()
        )),
        Class::Regression => Err(format!(
            "completion-scale: the baseline found a candidate this run lost (exit {code}, \
             --fail-on-regression)\n{}",
            invocation.display()
        )),
        Class::Other(code) => Err(format!(
            "completion-scale: the benchmark exited {code}\n{}",
            invocation.display()
        )),
    }
}

// ---------------------------------------------------------------- the output

/// The options the explicit measurement runs with.
///
/// Extracted so the reachable path — not only the unit tests — is what builds
/// the benchmark command: the generator calls this with the environment's
/// baseline and `HAPX_SCALE_FAIL_ON_REGRESSION`, and the tests call it with the
/// same inputs.
fn measurement_options(
    layers: String,
    out: PathBuf,
    baseline: Option<PathBuf>,
    fail_on_regression: bool,
) -> ScaleOptions {
    ScaleOptions {
        layers,
        out,
        baseline,
        fail_on_regression,
        debug: cfg!(debug_assertions),
        verbose: true,
    }
}

/// The workspace `target` root: `CARGO_TARGET_DIR` when set, else
/// `<repository>/target`.
fn target_root() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join("target")
        })
}

/// Where one run writes its reports: `<target>/performance/<run>`.
fn report_dir(target: &Path, run: &str) -> PathBuf {
    target.join("performance").join(run)
}

// ------------------------------------------------------------------- tests

#[test]
fn the_default_layers_and_the_environment_selector_are_preserved() {
    let args = vec!["--out".to_owned(), "/tmp/out".to_owned()];
    let Parsed::Run(options) = parse(&args, None, None).expect("parses") else {
        panic!("expected a run");
    };
    assert_eq!(options.layers, DEFAULT_LAYERS);
    assert_eq!(options.out, PathBuf::from("/tmp/out"));
    assert!(options.baseline.is_none());

    let Parsed::Run(options) = parse(&args, Some("4k,10k"), Some("/tmp/baseline")).expect("parses")
    else {
        panic!("expected a run");
    };
    assert_eq!(options.layers, "4k,10k");
    assert_eq!(options.baseline, Some(PathBuf::from("/tmp/baseline")));

    let Parsed::Run(options) = parse(&args, Some("  "), Some(" ")).expect("parses") else {
        panic!("expected a run");
    };
    assert_eq!(options.layers, DEFAULT_LAYERS, "a blank selector is unset");
    assert_eq!(options.baseline, None);
}

#[test]
fn every_flag_reaches_the_benchmark_command() {
    let args = vec![
        "--layers".to_owned(),
        "1k".to_owned(),
        "--out".to_owned(),
        "/tmp/scale head".to_owned(),
        "--baseline".to_owned(),
        "/tmp/scale-baseline".to_owned(),
        "--fail-on-regression".to_owned(),
        "--debug".to_owned(),
        "--verbose".to_owned(),
    ];
    let Parsed::Run(options) = parse(&args, None, None).expect("parses") else {
        panic!("expected a run");
    };
    let invocation = command(&options);
    assert_eq!(invocation.program, "cargo");
    let line = invocation.display();
    assert!(line.contains("run -p arkts-lsp"), "{line}");
    assert!(
        !line.contains("--release"),
        "--debug drops the release profile: {line}"
    );
    assert!(line.contains("--example completion_scale_bench"), "{line}");
    assert!(line.contains("--layers 1k"), "{line}");
    assert!(
        line.contains("--out \"/tmp/scale head\""),
        "a path with a space is quoted: {line}"
    );
    assert!(line.contains("--compare /tmp/scale-baseline"), "{line}");
    assert!(line.contains("--fail-on-regression"), "{line}");

    let args = vec!["--out".to_owned(), "/tmp/out".to_owned()];
    let Parsed::Run(options) = parse(&args, None, None).expect("parses") else {
        panic!("expected a run");
    };
    assert!(
        command(&options).display().contains("--release"),
        "the release profile is the default"
    );
}

#[test]
fn a_usage_error_is_refused_by_name() {
    let missing_out = parse(&[], None, None).expect_err("--out is required");
    assert!(missing_out.contains("--out"), "{missing_out}");
    let unknown = parse(
        &[
            "--out".to_owned(),
            "/tmp/out".to_owned(),
            "--nope".to_owned(),
        ],
        None,
        None,
    )
    .expect_err("an unknown flag is refused");
    assert!(unknown.contains("--nope"), "{unknown}");
    let missing_value = parse(
        &[
            "--out".to_owned(),
            "/tmp/out".to_owned(),
            "--layers".to_owned(),
        ],
        None,
        None,
    )
    .expect_err("a flag without its value is refused");
    assert!(missing_value.contains("--layers"), "{missing_value}");
    assert_eq!(parse(&["--help".to_owned()], None, None), Ok(Parsed::Help));
}

#[test]
fn the_exit_codes_keep_the_benchmark_classification() {
    assert_eq!(classify(0), Class::Agreement);
    assert_eq!(classify(2), Class::Usage);
    assert_eq!(classify(3), Class::Regression);
    assert_eq!(classify(1), Class::Other(1));

    let options = ScaleOptions {
        layers: DEFAULT_LAYERS.to_owned(),
        out: PathBuf::from("/tmp/out"),
        baseline: None,
        fail_on_regression: false,
        debug: false,
        verbose: false,
    };
    let runner = RecordingRunner::answering(&[0]);
    let mut sink = Vec::new();
    assert_eq!(execute(&options, &runner, &mut sink), Ok(()));
    assert_eq!(runner.invocations().len(), 1);

    let runner = RecordingRunner::answering(&[2]);
    let error = execute(&options, &runner, &mut Vec::new()).expect_err("usage is a failure");
    assert!(error.contains("exit 2"), "{error}");

    let runner = RecordingRunner::answering(&[3]);
    let error = execute(&options, &runner, &mut Vec::new()).expect_err("a regression is a failure");
    assert!(error.contains("exit 3"), "{error}");
    assert!(error.contains("lost"), "{error}");

    let runner = RecordingRunner::answering(&[1]);
    let error = execute(&options, &runner, &mut Vec::new()).expect_err("a non-zero exit fails");
    assert!(error.contains("exited 1"), "{error}");
}

#[test]
fn verbose_prints_the_real_command() {
    let options = ScaleOptions {
        layers: "1k".to_owned(),
        out: PathBuf::from("/tmp/out"),
        baseline: Some(PathBuf::from("/tmp/base")),
        fail_on_regression: true,
        debug: false,
        verbose: true,
    };
    let runner = RecordingRunner::answering(&[0]);
    let mut printed = Vec::new();
    execute(&options, &runner, &mut printed).expect("the run succeeds");
    let printed = String::from_utf8(printed).expect("utf-8");
    assert!(
        printed.contains("--example completion_scale_bench"),
        "{printed}"
    );
    assert!(printed.contains("--compare /tmp/base"), "{printed}");

    let quiet = ScaleOptions {
        verbose: false,
        ..options
    };
    let runner = RecordingRunner::answering(&[0]);
    let mut printed = Vec::new();
    execute(&quiet, &runner, &mut printed).expect("the run succeeds");
    assert!(
        printed.is_empty(),
        "a quiet run prints nothing: {printed:?}"
    );
}

#[test]
fn the_report_directory_is_below_target_performance() {
    assert_eq!(
        report_dir(Path::new("/tmp/target"), "42"),
        PathBuf::from("/tmp/target/performance/42")
    );
    let root = target_root();
    assert!(root.is_absolute(), "{}", root.display());
}

#[test]
fn the_fail_on_regression_input_is_reachable_and_reaches_the_command() {
    assert!(env_flag(Some("1")));
    assert!(env_flag(Some("true")));
    assert!(env_flag(Some(" YES ")));
    assert!(!env_flag(None));
    assert!(!env_flag(Some("")));
    assert!(!env_flag(Some("0")));
    assert!(!env_flag(Some("false")));
    assert!(!env_flag(Some("maybe")));

    // The generator's own builder is the reachable path: with the flag set it
    // must pass `--fail-on-regression` to the example, and without it must not.
    let out = PathBuf::from("/tmp/out");
    let baseline = Some(PathBuf::from("/tmp/baseline"));
    let flagged = measurement_options(
        DEFAULT_LAYERS.to_owned(),
        out.clone(),
        baseline.clone(),
        true,
    );
    assert!(flagged.fail_on_regression);
    assert!(command(&flagged).display().contains("--fail-on-regression"));

    let quiet = measurement_options(DEFAULT_LAYERS.to_owned(), out, baseline, false);
    assert!(!quiet.fail_on_regression);
    assert!(!command(&quiet).display().contains("--fail-on-regression"));
}

#[test]
fn a_real_lost_candidate_fails_only_when_the_flag_is_set() {
    // A real measured report, then one oracle row marked unfound: the loss is
    // judged by the production `divergences` and by the example's own
    // `baseline_found && !layer_found` rule, not by a hand-written predicate.
    let spec = ScaleSpec {
        files: 480,
        modules: 8,
        dirs_per_module: 5,
        probes: true,
        sdk: true,
    };
    let (_fixture, baseline) = measure_spec("loss-baseline", spec, LoadBudget::default());
    let mut layer = baseline.clone();
    let row = layer
        .oracle
        .first_mut()
        .expect("the measurement produced oracle rows");
    assert!(row.found, "a healthy layer finds every planted candidate");
    row.found = false;
    let divergences = layer.divergences(&baseline);
    let regressions = divergences
        .iter()
        .filter(|divergence| divergence.baseline_found && !divergence.layer_found)
        .count();
    assert_eq!(
        regressions, 1,
        "the production comparison judges the row a lost candidate: {divergences:?}"
    );

    let out = PathBuf::from("/tmp/out");
    let baseline_path = Some(PathBuf::from("/tmp/baseline"));
    let runner = ExampleContractRunner::having_lost(regressions);

    let quiet = measurement_options("1k".to_owned(), out.clone(), baseline_path.clone(), false);
    let mut printed = Vec::new();
    assert_eq!(
        execute(&quiet, &runner, &mut printed),
        Ok(()),
        "without the input the divergence is printed and the target passes"
    );
    assert!(
        !String::from_utf8_lossy(&printed).contains("--fail-on-regression"),
        "a quiet comparison does not ask the example to fail"
    );

    let flagged = measurement_options("1k".to_owned(), out, baseline_path, true);
    let error = execute(&flagged, &runner, &mut Vec::new())
        .expect_err("with the input set, the same lost candidate fails the target");
    assert!(error.contains("exit 3"), "{error}");
    assert!(error.contains("lost"), "{error}");
    let invocation = &runner.invocations()[1];
    assert!(
        invocation
            .args
            .iter()
            .any(|argument| argument == "--fail-on-regression"),
        "the flag reached the example: {invocation:?}"
    );
}

/// The default, deterministic regression: a small probe corpus, measured
/// in-process, whose every oracle answer must be found and complete.
#[test]
fn small_scale_correctness_regression() {
    // The real hermetic layers' geometry (8 modules, 5 group directories each)
    // at the smallest file count that keeps every planted probe slot and the
    // SDK ambient surface complete.
    let spec = ScaleSpec {
        files: 480,
        modules: 8,
        dirs_per_module: 5,
        probes: true,
        sdk: true,
    };
    assert!(
        spec.is_valid(),
        "the regression corpus shape is generatable: {spec:?}"
    );
    let (_fixture, report) = measure_spec("regression", spec, LoadBudget::default());
    assert_eq!(report.schema, REPORT_SCHEMA);
    assert_eq!(report.version, REPORT_VERSION);
    assert_eq!(
        report.query_provider_reads, 0,
        "a hermetic layer answers from published inputs only"
    );
    assert!(!report.oracle.is_empty(), "the oracle produced answers");
    // `found` is the regression verdict: a row's candidate must be present in
    // the answer. `complete`/`isIncomplete` is recorded per row rather than
    // used as a verdict (the example documents the same rule), so it is not
    // asserted here; the completeness facts that are invariants are.
    let lost: Vec<&str> = report
        .oracle
        .iter()
        .filter(|answer| !answer.found)
        .map(|answer| answer.marker.as_str())
        .collect();
    assert!(
        lost.is_empty(),
        "the completion oracle lost candidates: {lost:?}"
    );
    assert!(report.completeness.project_inputs_complete);
    assert!(report.completeness.catalog_complete);
    assert!(report.completeness.module_list_complete);
    assert!(!report.oracle.iter().any(|answer| answer.items == 0));
}

/// Explicit opt-in: measure the real layers and write
/// `target/performance/<run>/`.
#[test]
#[ignore = "显式运行性能测量并生成报告"]
fn generate_completion_scale_report() {
    let layers = std::env::var(LAYERS_ENV).unwrap_or_else(|_| DEFAULT_LAYERS.to_owned());
    let baseline = env_baseline(std::env::var(BASELINE_ENV).ok().as_deref());
    let fail_on_regression = env_flag(std::env::var(FAIL_ENV).ok().as_deref());
    let run = arkts_lsp::metrics::now_millis().to_string();
    let out = report_dir(&target_root(), &run);
    let options = measurement_options(layers.clone(), out.clone(), baseline, fail_on_regression);
    let mut stdout = std::io::stdout();
    execute(&options, &CargoRunner, &mut stdout).unwrap_or_else(|error| panic!("{error}"));
    for layer in layers
        .split(',')
        .map(str::trim)
        .filter(|layer| !layer.is_empty())
    {
        let report = out.join(format!("{layer}.json"));
        assert!(
            report.is_file(),
            "the report for layer {layer} is written at {}",
            report.display()
        );
    }
    println!("completion-scale reports: {}", out.display());
}
