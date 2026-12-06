// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The `--perf-record` command-line and lifecycle contract.
//!
//! These tests drive the **real binary** in a temporary directory with a
//! temporary `HAPX_HOME`, so they observe what a user observes: clap's own
//! diagnostics, the exit status, stdout/stderr separation, the ZIP on disk and
//! the manifest inside it. They do not assert wall-clock numbers.
//!
//! The list mirrors the issue's success, boundary, failure and cleanup paths:
//!
//! * a report is written, stdout is untouched, stderr names the absolute path
//!   and whether the capture was complete;
//! * the default name and the startup directory; a relative `--perf-output` and
//!   parent creation; Unicode and spaces in the path;
//! * the bare flag's `cpu,memory` default, deduplication and the explicit
//!   `=value` requirement; a CPU capture on macOS and Linux (a real
//!   multi-threaded `hapx fmt` run whose report must contain stacks and module
//!   mappings) and its honest refusal on platforms without a backend. A Linux
//!   host that refuses both samplers prints `HAPX-SKIP:` and returns instead of
//!   reporting a pass;
//! * every refused shape: unknown/empty kind, non-`.zip`, a directory, an
//!   existing file, an output without `--perf-record`, an unwritable parent;
//! * a business failure keeping its own status while the report is still
//!   written, and an LSP session whose stdout stays protocol-only;
//! * a real `SIGINT` wrapped into an interrupted report (Unix);
//! * no flag → no report and no sampler thread.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

#[cfg(unix)]
use std::io::Write as _;

mod common;

use common::{entries, manifest};

/// The binary under test.
const HAPX: &str = env!("CARGO_BIN_EXE_hapx");

/// Run `hapx` in `directory` with a private home, non-interactive and uncoloured.
fn run(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(HAPX)
        .args(arguments)
        .env("HAPX_HOME", directory.join("home"))
        .current_dir(directory)
        .stdin(Stdio::null())
        .env_remove("HAPX_TOOLCHAIN")
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_DATA_DIR")
        .env_remove("HAPX_CACHE_DIR")
        .env_remove("HAPX_STATE_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .output()
        .expect("hapx starts")
}

/// The command every test uses as its measurable business run.
const BUSINESS: &[&str] = &["config", "path"];

/// The same business command with the capture flags first.
fn with_capture(output: &Path, kinds: &str, business: &[&str]) -> Vec<String> {
    let mut arguments = vec![
        "--color".to_owned(),
        "never".to_owned(),
        format!("--perf-record={kinds}"),
        "--perf-output".to_owned(),
        output.display().to_string(),
    ];
    arguments.extend(business.iter().map(|argument| (*argument).to_owned()));
    arguments
}

fn run_owned(directory: &Path, arguments: &[String]) -> Output {
    let borrowed = arguments.iter().map(String::as_str).collect::<Vec<&str>>();
    run(directory, &borrowed)
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn completed_report_path(output: &Output) -> PathBuf {
    let note = stderr(output);
    let path = note
        .lines()
        .find_map(|line| {
            line.strip_prefix("perf report: ")
                .and_then(|line| line.strip_suffix(" (complete)"))
        })
        .unwrap_or_else(|| panic!("missing complete report note: {note}"));
    let path = PathBuf::from(path);
    assert!(path.is_absolute(), "report path must be absolute: {note}");
    path
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn a_capture_writes_the_report_and_leaves_stdout_to_the_command() {
    let directory = tempfile::tempdir().unwrap();
    let report = directory.path().join("report.zip");
    let arguments = with_capture(&report, "memory", BUSINESS);
    let output = run_owned(directory.path(), &arguments);

    assert!(output.status.success(), "{}", stderr(&output));
    // stdout is exactly what the command always prints: the capture note is on
    // stderr, where it cannot corrupt a piped protocol.
    assert_eq!(
        stdout(&output),
        format!(
            "{}\n",
            directory
                .path()
                .join("home")
                .join("config")
                .join("config.toml")
                .display()
        )
    );
    let note = stderr(&output);
    assert!(
        note.contains(&report.display().to_string()),
        "the note names the absolute path: {note}"
    );
    assert!(
        note.contains("(complete)"),
        "the note states completeness: {note}"
    );

    let entries = entries(&report);
    assert_eq!(
        entries.keys().cloned().collect::<Vec<String>>(),
        [
            "README.md",
            "manifest.json",
            "memory-samples.csv",
            "timeline.json"
        ]
    );
    let manifest = manifest(&report);
    assert_eq!(manifest["schema"], "hapx-perf/2");
    assert_eq!(
        manifest["capture"]["requested"],
        serde_json::json!(["memory"])
    );
    assert_eq!(manifest["capture"]["complete"], true);
    assert_eq!(manifest["end"]["reason"], "completed");
    assert_eq!(manifest["end"]["exit_code"], 0);
    assert_eq!(manifest["coverage"]["cpu_stacks"], false);
    // The report never carries the working directory or the output path.
    let rendered = serde_json::to_string(&manifest).unwrap();
    assert!(
        !rendered.contains(&directory.path().display().to_string()),
        "the manifest leaks a path: {rendered}"
    );
}

#[test]
fn the_default_report_lands_in_the_startup_directory() {
    let directory = tempfile::tempdir().unwrap();
    let output = run(
        directory.path(),
        &["--color", "never", "--perf-record=memory", "config", "path"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let reports = fs::read_dir(directory.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("hapx-perf-") && name.ends_with(".zip"))
        .collect::<Vec<_>>();
    assert_eq!(reports.len(), 1, "one default report: {reports:?}");
    let name = &reports[0];
    // `hapx-perf-<YYYYMMDD>T<hhmmss>.<mmm><+hhmm>-<pid>.zip`
    let expected_prefix = "hapx-perf-";
    assert!(name.starts_with(expected_prefix), "{name}");
    assert!(
        name[expected_prefix.len()..].contains('T') && name.contains('.'),
        "the name carries a time with milliseconds: {name}"
    );
    let report = directory.path().join(name);
    assert_eq!(
        completed_report_path(&output).canonicalize().unwrap(),
        report.canonicalize().unwrap()
    );
    assert_eq!(manifest(&report)["end"]["reason"], "completed");
}

#[cfg(target_os = "macos")]
#[test]
fn a_bare_flag_captures_cpu_and_memory_stacks() {
    let directory = tempfile::tempdir().unwrap();
    let output = run(
        directory.path(),
        &["--color", "never", "--perf-record", "config", "path"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).ends_with("config/config.toml\n"));
    let note = stderr(&output);
    assert!(note.contains("(complete)"), "the note is honest: {note}");

    let report = fs::read_dir(directory.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|extension| extension == "zip"))
        .expect("the default report exists");
    let manifest = manifest(&report);
    assert_eq!(
        manifest["capture"]["requested"],
        serde_json::json!(["cpu", "memory"])
    );
    assert_eq!(
        manifest["capture"]["enabled"],
        serde_json::json!(["cpu", "memory"])
    );
    assert_eq!(manifest["capture"]["complete"], true);
    assert!(
        manifest["capture"]["cpu"]["samples"].as_u64().unwrap() > 0,
        "{manifest}"
    );
    assert!(entries(&report).contains_key("cpu-samples.json"));
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[test]
fn the_bare_flag_refuses_cpu_without_faking_it() {
    let directory = tempfile::tempdir().unwrap();
    let output = run(
        directory.path(),
        &["--color", "never", "--perf-record", "config", "path"],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert_eq!(stdout(&output), "", "the command never ran");
    let note = stderr(&output);
    assert!(note.contains("did not run"), "{note}");
    assert!(
        note.contains("CPU stack sampling is implemented for macOS and Linux"),
        "{note}"
    );
    assert!(note.contains("--perf-record=memory"), "{note}");
}

#[cfg(target_os = "macos")]
#[test]
fn a_cpu_capture_records_thread_stacks_without_memory() {
    let directory = tempfile::tempdir().unwrap();
    let report = directory.path().join("cpu.zip");
    let arguments = with_capture(&report, "cpu", BUSINESS);
    let output = run_owned(directory.path(), &arguments);
    assert!(output.status.success(), "{}", stderr(&output));
    let manifest = manifest(&report);
    assert_eq!(manifest["schema"], "hapx-perf/2");
    assert_eq!(manifest["capture"]["enabled"], serde_json::json!(["cpu"]));
    assert_eq!(manifest["coverage"]["cpu_stacks"], true);
    assert!(entries(&report).contains_key("cpu-samples.json"));
    assert!(!entries(&report).contains_key("memory-samples.csv"));
}

/// Whether this Linux host permits a CPU capture. A refusal is an honest skip
/// with the repository's marker; it is never reported as a passing capture.
#[cfg(target_os = "linux")]
fn linux_cpu_capture_available(directory: &Path) -> bool {
    let probe = directory.join("capability-probe.zip");
    let output = run(
        directory,
        &[
            "--color",
            "never",
            "--perf-record=cpu",
            "--perf-output",
            probe.to_str().unwrap(),
            "config",
            "path",
        ],
    );
    if output.status.code() == Some(2) && stderr(&output).contains("cannot be captured") {
        eprintln!(
            "HAPX-SKIP: Linux CPU sampling is unavailable in this environment: {}",
            stderr(&output).trim()
        );
        return false;
    }
    assert!(
        output.status.success(),
        "the CPU capability probe did not fail cleanly: {}",
        stderr(&output)
    );
    let _ = fs::remove_file(&probe);
    true
}

/// A real Linux capture over a CPU-bound, multi-threaded `hapx fmt` run.
///
/// The workload parses and formats hundreds of ArkTS documents through the
/// rayon pool, so the sampler sees more than one thread when the host has more
/// than one CPU. The test asserts what the report actually recorded; when the
/// kernel or container refuses both backends it prints `HAPX-SKIP` and returns.
#[cfg(target_os = "linux")]
#[test]
fn a_linux_cpu_capture_collects_thread_stacks_with_module_mappings() {
    let directory = tempfile::tempdir().unwrap();
    if !linux_cpu_capture_available(directory.path()) {
        return;
    }

    // A Hermetic HarmonyOS project with enough formatting work to outlast
    // several 50 ms sampler ticks.
    let project = directory.path().join("project");
    let sources = project.join("entry/src/main/ets");
    fs::create_dir_all(&sources).unwrap();
    fs::write(
        project.join("build-profile.json5"),
        "{ modules: [ { name: 'entry', srcPath: './entry' } ] }\n",
    )
    .unwrap();
    fs::write(project.join("oh-package.json5"), "{name:'perf-fixture'}\n").unwrap();
    let body = (0..40)
        .map(|index| {
            format!(
                "const value{index}   =   {index};\nfunction f{index}(a:number){{return a+{index};}}\n"
            )
        })
        .collect::<String>();
    for index in 0..400 {
        fs::write(
            sources.join(format!("File{index}.ets")),
            format!("{body}const end{index}={index};\n"),
        )
        .unwrap();
    }

    let report = directory.path().join("cpu.zip");
    let output = run(
        directory.path(),
        &[
            "--color",
            "never",
            "--perf-record=cpu",
            "--perf-output",
            report.to_str().unwrap(),
            "fmt",
            "--all",
            "--project-path",
            project.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));

    let manifest = manifest(&report);
    assert_eq!(manifest["schema"], "hapx-perf/2");
    assert_eq!(manifest["capture"]["enabled"], serde_json::json!(["cpu"]));
    assert_eq!(manifest["capture"]["complete"], true);
    let cpu = &manifest["capture"]["cpu"];
    assert!(
        cpu["backend"].as_str().is_some_and(|name| !name.is_empty()),
        "the report names the backend: {cpu}"
    );
    assert!(
        cpu["source"].as_str().is_some_and(|name| !name.is_empty()),
        "the report names the source: {cpu}"
    );
    assert!(
        cpu["samples"].as_u64().unwrap() > 0,
        "the capture recorded at least one stack: {cpu}"
    );
    assert!(
        cpu["frames"].as_u64().unwrap() > 0,
        "the capture recorded at least one frame: {cpu}"
    );
    let modules = cpu["modules"].as_array().unwrap();
    assert!(!modules.is_empty(), "module mappings are recorded: {cpu}");
    let hapx = modules
        .iter()
        .find(|module| module["file_name"] == "hapx")
        .or_else(|| modules.first())
        .expect("a module");
    assert!(
        hapx["build_id"]
            .as_str()
            .is_some_and(|build_id| build_id.len() >= 8),
        "the main module carries its ELF build-id: {hapx}"
    );

    let entries = entries(&report);
    let cpu_entry = entries
        .get("cpu-samples.json")
        .expect("the capture wrote cpu-samples.json");
    let samples: serde_json::Value = serde_json::from_str(cpu_entry).unwrap();
    let stacks = samples["stacks"].as_array().unwrap();
    assert!(!stacks.is_empty(), "cpu-samples.json carries stacks");
    assert!(
        stacks.iter().all(|stack| {
            stack["stack"]
                .as_array()
                .is_some_and(|frames| !frames.is_empty())
        }),
        "every recorded stack has at least one frame"
    );
    let threads = stacks
        .iter()
        .filter_map(|stack| stack["thread_id"].as_u64())
        .collect::<std::collections::BTreeSet<_>>();
    eprintln!(
        "linux cpu capture: {} stacks from {} thread(s), backend {}",
        stacks.len(),
        threads.len(),
        cpu["backend"].as_str().unwrap_or("unknown")
    );
    if std::thread::available_parallelism().map_or(1, |count| count.get()) > 1 {
        assert!(
            threads.len() >= 2,
            "a multi-CPU host should sample more than one thread: {threads:?}"
        );
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[test]
fn a_written_selection_with_cpu_fails_before_the_command_runs() {
    let directory = tempfile::tempdir().unwrap();
    for kinds in ["cpu", "cpu,memory"] {
        let report = directory.path().join("report.zip");
        let arguments = with_capture(&report, kinds, BUSINESS);
        let output = run_owned(directory.path(), &arguments);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{kinds}: {}",
            stderr(&output)
        );
        assert_eq!(stdout(&output), "", "{kinds}: the command never ran");
        let text = stderr(&output);
        assert!(text.contains("did not run"), "{kinds}: {text}");
        assert!(
            text.contains("--perf-record=memory"),
            "{kinds}: it suggests the alternative: {text}"
        );
        assert!(!report.exists());
    }
}

#[test]
fn an_unknown_or_empty_kind_is_a_usage_error() {
    let directory = tempfile::tempdir().unwrap();
    for value in ["bogus", "", "cpu,gpu", "cpu,"] {
        let output = run(
            directory.path(),
            &[
                "--color",
                "never",
                &format!("--perf-record={value}"),
                "config",
                "path",
            ],
        );
        assert_eq!(
            output.status.code(),
            Some(2),
            "{value:?}: {}",
            stderr(&output)
        );
        assert_eq!(stdout(&output), "", "{value:?} never ran the command");
        // clap reports a rejected value as `invalid value`, and an empty value
        // as `a value is required`; both are the refusal this contract wants.
        let text = stderr(&output);
        assert!(
            text.contains("invalid value") || text.contains("a value is required"),
            "{value:?}: {text}"
        );
    }
}

#[test]
fn a_repeated_kind_is_deduplicated() {
    let directory = tempfile::tempdir().unwrap();
    let report = directory.path().join("report.zip");
    let output = run_owned(
        directory.path(),
        &[
            "--color".to_owned(),
            "never".to_owned(),
            "--perf-record=memory".to_owned(),
            "--perf-record=memory".to_owned(),
            "--perf-output".to_owned(),
            report.display().to_string(),
            "config".to_owned(),
            "path".to_owned(),
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let manifest = manifest(&report);
    assert_eq!(
        manifest["capture"]["requested"],
        serde_json::json!(["memory"])
    );
    assert_eq!(
        manifest["capture"]["enabled"],
        serde_json::json!(["memory"])
    );
}

#[test]
fn a_value_after_the_flag_is_not_swallowed() {
    let directory = tempfile::tempdir().unwrap();
    let output = run(
        directory.path(),
        &[
            "--color",
            "never",
            "--perf-record",
            "memory",
            "config",
            "path",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let text = stderr(&output);
    assert!(
        text.contains("unrecognized subcommand") && text.contains("memory"),
        "an explicit selection needs `=`: {text}"
    );
}

#[test]
fn an_output_path_requires_the_record_flag() {
    let directory = tempfile::tempdir().unwrap();
    let output = run(
        directory.path(),
        &[
            "--color",
            "never",
            "--perf-output",
            "report.zip",
            "config",
            "path",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert!(
        stderr(&output).contains("--perf-record"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_non_zip_directory_or_existing_path_is_refused_before_the_command() {
    let directory = tempfile::tempdir().unwrap();
    let existing = directory.path().join("existing.zip");
    fs::write(&existing, b"mine").unwrap();
    let directory_path = directory.path().join("reports.zip");
    fs::create_dir(&directory_path).unwrap();
    let blocker = directory.path().join("blocker");
    fs::write(&blocker, b"not a directory").unwrap();

    for (value, expected) in [
        ("report.txt", ".zip"),
        ("", "empty value"),
        ("reports/", "file path"),
        ("report.zip/.", "file path"),
        ("report.zip/./.", "file path"),
        ("report.zip/..", "file path"),
        (existing.to_str().unwrap(), "never overwrites"),
        (directory_path.to_str().unwrap(), "directory"),
        (
            blocker.join("report.zip").to_str().unwrap(),
            "cannot create",
        ),
    ] {
        let output = run(
            directory.path(),
            &[
                "--color",
                "never",
                "--perf-record=memory",
                "--perf-output",
                value,
                "config",
                "path",
            ],
        );
        assert_eq!(
            output.status.code(),
            Some(2),
            "{value:?}: {}",
            stderr(&output)
        );
        assert_eq!(stdout(&output), "", "{value:?} never ran the command");
        let text = stderr(&output);
        // An empty `--perf-output ""` is refused by clap before our own
        // resolver sees it; both messages are refusals.
        assert!(
            text.contains(expected) || text.contains("a value is required"),
            "{value:?} -> {text}"
        );
    }
    assert_eq!(
        fs::read(&existing).unwrap(),
        b"mine",
        "the file is untouched"
    );
}

#[test]
fn a_relative_path_creates_its_parents() {
    let directory = tempfile::tempdir().unwrap();
    let output = run(
        directory.path(),
        &[
            "--color",
            "never",
            "--perf-record=memory",
            "--perf-output",
            "nested/deeper/report.zip",
            "config",
            "path",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report = directory.path().join("nested/deeper/report.zip");
    assert!(report.is_file());
    assert_eq!(
        completed_report_path(&output).canonicalize().unwrap(),
        report.canonicalize().unwrap()
    );
}

/// `--perf-output` and the default name resolve against the directory the
/// process started in, which `-C` changes only for the command itself.
#[test]
fn the_report_path_uses_the_startup_directory_not_the_moved_one() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("project");
    fs::create_dir(&target).unwrap();

    let relative = run(
        directory.path(),
        &[
            "--color",
            "never",
            "-C",
            target.to_str().unwrap(),
            "--perf-record=memory",
            "--perf-output",
            "relative.zip",
            "config",
            "path",
        ],
    );
    assert!(relative.status.success(), "{}", stderr(&relative));
    assert!(
        directory.path().join("relative.zip").is_file(),
        "a relative path resolves against the startup directory"
    );
    assert!(!target.join("relative.zip").exists());

    let default = run(
        directory.path(),
        &[
            "--color",
            "never",
            "-C",
            target.to_str().unwrap(),
            "--perf-record=memory",
            "config",
            "path",
        ],
    );
    assert!(default.status.success(), "{}", stderr(&default));
    assert!(
        fs::read_dir(directory.path())
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with("hapx-perf-")),
        "the default report lands in the startup directory"
    );
    assert!(
        fs::read_dir(&target)
            .unwrap()
            .filter_map(Result::ok)
            .all(|entry| !entry.file_name().to_string_lossy().ends_with(".zip")),
        "the moved-to directory holds no report"
    );
}

/// The documented `--perf-output ./reports/slow-build.zip` form is a relative
/// path, not a directory shape.
#[test]
fn a_dot_prefixed_relative_path_is_accepted() {
    let directory = tempfile::tempdir().unwrap();
    let output = run(
        directory.path(),
        &[
            "--color",
            "never",
            "--perf-record=memory",
            "--perf-output",
            "./reports/slow-build.zip",
            "config",
            "path",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report = directory.path().join("reports/slow-build.zip");
    assert!(report.is_file());
    assert!(stderr(&output).contains("slow-build.zip"));
    assert_eq!(manifest(&report)["end"]["reason"], "completed");
}

#[test]
fn a_unicode_path_with_spaces_round_trips() {
    let directory = tempfile::tempdir().unwrap();
    let report = directory.path().join("性能 报告/慢 构建.zip");
    let arguments = with_capture(&report, "memory", BUSINESS);
    let output = run_owned(directory.path(), &arguments);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(entries(&report).len(), 4);
    assert!(
        stderr(&output).contains("慢 构建.zip"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_business_failure_keeps_its_status_and_still_reports() {
    let directory = tempfile::tempdir().unwrap();
    let report = directory.path().join("report.zip");
    let arguments = with_capture(&report, "memory", &["build"]);
    let output = run_owned(directory.path(), &arguments);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert!(report.is_file(), "the report is still written");
    let manifest = manifest(&report);
    assert_eq!(manifest["end"]["reason"], "business_error");
    assert_eq!(manifest["end"]["exit_code"], 2);
    assert!(stderr(&output).contains("valid HarmonyOS project"));
}

#[test]
fn an_lsp_session_keeps_stdout_protocol_only() {
    let directory = tempfile::tempdir().unwrap();
    let report = directory.path().join("report.zip");
    // No initialize request: the server refuses and exits non-zero, which is a
    // business failure the capture must record without writing a byte to stdout.
    let output = Command::new(HAPX)
        .args([
            "--color",
            "never",
            "--perf-record=memory",
            "--perf-output",
            report.to_str().unwrap(),
            "serve",
            "lsp",
        ])
        .env("HAPX_HOME", directory.path().join("home"))
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("hapx starts");
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(stdout(&output), "", "stdout carries no capture text");
    assert!(
        stderr(&output).contains("initialize"),
        "{}",
        stderr(&output)
    );
    assert!(stderr(&output).contains(&report.display().to_string()));
    let manifest = manifest(&report);
    assert_eq!(manifest["end"]["reason"], "business_error");
    assert_eq!(manifest["end"]["exit_code"], 1);
}

#[test]
fn no_flag_writes_no_report() {
    let directory = tempfile::tempdir().unwrap();
    let output = run(directory.path(), &["--color", "never", "config", "path"]);
    assert!(output.status.success());
    assert!(stderr(&output).is_empty(), "{}", stderr(&output));
    let reports = fs::read_dir(directory.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".zip"))
        .collect::<Vec<_>>();
    assert!(
        reports.is_empty(),
        "no report without the flag: {reports:?}"
    );
}

/// A real `SIGINT` during a real LSP session produces an interrupted report and
/// the shell still sees the signal.
///
/// The `initialize` round trip is the readiness signal: it proves the process is
/// inside the command, which is after the capture installed its handler. No
/// sleep decides the outcome.
#[cfg(unix)]
#[test]
fn a_real_sigint_is_wrapped_into_a_report() {
    use std::{
        io::{BufRead as _, BufReader, Read as _},
        os::unix::process::ExitStatusExt as _,
    };

    let directory = tempfile::tempdir().unwrap();
    let report = directory.path().join("report.zip");
    let mut child = Command::new(HAPX)
        .args([
            "--color",
            "never",
            "--perf-record=memory",
            "--perf-output",
            report.to_str().unwrap(),
            "serve",
            "lsp",
        ])
        .env("HAPX_HOME", directory.path().join("home"))
        .current_dir(directory.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("hapx starts");

    let mut stdin = child.stdin.take().expect("stdin is piped");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"processId":null,"rootUri":null,"capabilities":{}}}"#;
    write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    stdin.flush().unwrap();

    // Read the response headers, then its body: the server is answering, so the
    // capture is active and the handler is installed.
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0, "a response line");
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length:") {
            length = value.trim().parse().expect("a numeric content length");
        }
    }
    let mut response = vec![0u8; length];
    stdout.read_exact(&mut response).expect("the response body");
    assert!(
        String::from_utf8_lossy(&response).contains("jsonrpc"),
        "the session is a live JSON-RPC server"
    );

    // SAFETY: the child is a process this test started and owns.
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    let status = child.wait().expect("the child is reaped");
    assert_eq!(
        status.signal(),
        Some(libc::SIGINT),
        "the capture re-raises the signal so the shell sees 130"
    );

    let manifest = manifest(&report);
    assert_eq!(manifest["end"]["reason"], "interrupted");
    assert_eq!(manifest["end"]["signal"], "SIGINT");
    assert!(manifest["end"]["exit_code"].is_null());
}

/// A capture interleaved with a second one on the same file cannot overwrite the
/// first, whichever one publishes first.
/// Two **sequential** runs with one custom path: the second is refused at
/// preflight, so the first report is never replaced. (The publish-time race
/// between two writers is covered by
/// `perf::tests::two_concurrent_publications_cannot_both_win`.)
#[test]
fn two_runs_never_share_one_custom_report_path() {
    let directory = tempfile::tempdir().unwrap();
    let report = directory.path().join("report.zip");
    let first = run_owned(directory.path(), &with_capture(&report, "memory", BUSINESS));
    assert!(first.status.success(), "{}", stderr(&first));
    let first_bytes = fs::read(&report).unwrap();

    let second = run_owned(directory.path(), &with_capture(&report, "memory", BUSINESS));
    assert_eq!(second.status.code(), Some(2), "{}", stderr(&second));
    assert!(
        stderr(&second).contains("never overwrites"),
        "{}",
        stderr(&second)
    );
    assert_eq!(
        fs::read(&report).unwrap(),
        first_bytes,
        "the report is intact"
    );
}

/// The sampler's temporary file never outlives a successful publication.
#[test]
fn a_successful_capture_leaves_no_temporary_files() {
    let directory = tempfile::tempdir().unwrap();
    let report = directory.path().join("reports/report.zip");
    let arguments = with_capture(&report, "memory", BUSINESS);
    let output = run_owned(directory.path(), &arguments);
    assert!(output.status.success(), "{}", stderr(&output));
    let leftovers = fs::read_dir(report.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".part-") || name.contains("probe"))
        .collect::<Vec<_>>();
    assert!(leftovers.is_empty(), "no temporary files: {leftovers:?}");
}

/// `--perf-output` is accepted after the subcommand too, because both flags are
/// global.
#[test]
fn the_flags_are_accepted_after_the_subcommand() {
    let directory = tempfile::tempdir().unwrap();
    let report = directory.path().join("late.zip");
    let output = run_owned(
        directory.path(),
        &[
            "--color".to_owned(),
            "never".to_owned(),
            "config".to_owned(),
            "path".to_owned(),
            "--perf-record=memory".to_owned(),
            "--perf-output".to_owned(),
            report.display().to_string(),
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(report.is_file());
    assert!(stderr(&output).contains(report.to_str().unwrap()));
}

#[cfg(unix)]
#[test]
fn a_symlinked_startup_directory_reports_the_same_output_identity() {
    let directory = tempfile::tempdir().unwrap();
    let actual = directory.path().join("actual space Ω");
    fs::create_dir(&actual).unwrap();
    let alias = directory.path().join("alias");
    std::os::unix::fs::symlink(&actual, &alias).unwrap();
    let output = run(
        &alias,
        &[
            "--color",
            "never",
            "--perf-record=memory",
            "--perf-output",
            "nested/report.zip",
            "config",
            "path",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report = actual.join("nested/report.zip");
    assert_eq!(
        completed_report_path(&output).canonicalize().unwrap(),
        report.canonicalize().unwrap()
    );
    assert_eq!(manifest(&report)["end"]["reason"], "completed");
}
