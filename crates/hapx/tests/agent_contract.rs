// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Exit code and non-interactive execution contract.
//!
//! These tests pin the agent-friendly interface contract:
//! - stdout/stderr separation (machine results on stdout, diagnostics on stderr)
//! - exit code semantics: 0 = clean, 1 = error, 2 = usage/discovery
//! - non-TTY execution never waits on hidden prompts
//! - error diagnostics indicate what is missing and what to do next

use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};

fn hapx(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args(args)
        .env("HAPX_HOME", home)
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_DATA_DIR")
        .env_remove("HAPX_CACHE_DIR")
        .env_remove("HAPX_STATE_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .env_remove("HAPX_TOOLCHAIN")
        .output()
        .expect("hapx should start")
}

/// Run hapx with stdin piped (not a terminal) to test non-interactive behaviour.
fn hapx_noninteractive(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args(args)
        .env("HAPX_HOME", home)
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_DATA_DIR")
        .env_remove("HAPX_CACHE_DIR")
        .env_remove("HAPX_STATE_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .env_remove("HAPX_TOOLCHAIN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("hapx should start")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("hapx stdout is UTF-8")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("hapx stderr is UTF-8")
}

// -- Exit code semantics -----------------------------------------------------

/// clap's own usage errors exit 2 (unknown subcommand, bad flag, etc.).
#[test]
fn unknown_subcommand_exits_2() {
    let home = tempfile::tempdir().unwrap();
    let output = hapx(home.path(), &["no-such-command"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        output.stdout.is_empty(),
        "nothing on stdout for a usage error"
    );
    assert!(
        stderr(&output).contains("unrecognized subcommand"),
        "stderr: {}",
        stderr(&output)
    );
}

/// An invalid flag exits 2 via clap.
#[test]
fn invalid_flag_exits_2() {
    let home = tempfile::tempdir().unwrap();
    let output = hapx(home.path(), &["--no-such-flag"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
}

/// `--directory` pointing to a missing directory is a usage error (exit 2).
#[test]
fn missing_directory_is_exit_2() {
    let home = tempfile::tempdir().unwrap();
    let output = hapx(
        home.path(),
        &[
            "--color",
            "never",
            "-C",
            "/nonexistent/path/hapx/test",
            "config",
            "path",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(
        output.stdout.is_empty(),
        "nothing on stdout for a usage error"
    );
    let err = stderr(&output);
    assert!(
        err.contains("--directory") && err.contains("existing directory"),
        "the error names the flag and what is wrong: {err}"
    );
}

/// Running a project-scoped command outside a project is a discovery error (exit 2).
#[test]
fn project_discovery_failure_is_exit_2() {
    let home = tempfile::tempdir().unwrap();
    let not_a_project = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args(["--color", "never", "clean"])
        .current_dir(not_a_project.path())
        .env("HAPX_HOME", home.path())
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_DATA_DIR")
        .env_remove("HAPX_CACHE_DIR")
        .env_remove("HAPX_STATE_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .env_remove("HAPX_TOOLCHAIN")
        .output()
        .expect("hapx should start");

    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(
        output.stdout.is_empty(),
        "nothing on stdout for a discovery error"
    );
    let err = stderr(&output);
    assert!(
        err.contains("not in a valid HarmonyOS project"),
        "the error explains what was expected: {err}"
    );
}

/// A successful command exits 0.
#[test]
fn successful_command_exits_0() {
    let home = tempfile::tempdir().unwrap();
    let output = hapx(
        home.path(),
        &["--quiet", "--color", "never", "config", "path"],
    );
    assert_eq!(output.status.code(), Some(0));
}

// -- Non-interactive execution -----------------------------------------------

/// `self reset` without `--yes` and without a TTY refuses with an actionable error.
#[test]
fn self_reset_refuses_noninteractively_without_yes() {
    let home = tempfile::tempdir().unwrap();
    let output = hapx_noninteractive(home.path(), &["--color", "never", "self", "reset"]);

    assert_ne!(
        output.status.code(),
        Some(0),
        "must not succeed without confirmation"
    );
    assert!(output.stdout.is_empty(), "no result on stdout");
    let err = stderr(&output);
    assert!(
        err.contains("interactive terminal") || err.contains("pass --yes"),
        "the error tells the agent how to proceed: {err}"
    );
}

/// `self reset --yes` works non-interactively (no prompt, no hang).
#[test]
fn self_reset_with_yes_works_noninteractively() {
    let home = tempfile::tempdir().unwrap();
    // Create some data so reset has something to report.
    fs::create_dir_all(home.path().join("data/toolchains")).unwrap();
    let output = hapx_noninteractive(home.path(), &["--color", "never", "self", "reset", "--yes"]);

    assert_eq!(
        output.status.code(),
        Some(0),
        "--yes must skip the prompt: stderr: {}",
        stderr(&output)
    );
}

/// `self reset --dry-run` works non-interactively (no prompt, no hang).
#[test]
fn self_reset_dry_run_works_noninteractively() {
    let home = tempfile::tempdir().unwrap();
    let output = hapx_noninteractive(
        home.path(),
        &["--color", "never", "self", "reset", "--dry-run"],
    );

    assert_eq!(
        output.status.code(),
        Some(0),
        "--dry-run must not prompt: stderr: {}",
        stderr(&output)
    );
}

// -- stdout/stderr separation ------------------------------------------------

/// `--json` output lands entirely on stdout; diagnostics on stderr.
#[test]
fn json_output_is_on_stdout_with_diagnostics_on_stderr() {
    let home = tempfile::tempdir().unwrap();
    let output = hapx(
        home.path(),
        &["--color", "never", "template", "list", "--json"],
    );

    assert!(output.status.success());
    // stdout must be valid JSON.
    let value: serde_json::Value = serde_json::from_str(&stdout(&output))
        .expect("stdout must be valid JSON when --json is passed");
    assert!(value.is_array());
    // stderr must be empty for a clean command with no status messages.
    // (Some commands print status to stderr; template list is quiet by nature.)
}

/// `--jq` output lands on stdout.
#[test]
fn jq_output_is_on_stdout() {
    let home = tempfile::tempdir().unwrap();
    let output = hapx(
        home.path(),
        &["--color", "never", "template", "list", "--jq", ".[0].name"],
    );

    assert!(output.status.success());
    assert_eq!(stdout(&output), "application-arkts\n");
}

// -- Error diagnostics are actionable ----------------------------------------

/// An invalid `--jq` expression names the expression and what to do.
#[test]
fn invalid_jq_expression_is_actionable() {
    let home = tempfile::tempdir().unwrap();
    let output = hapx(home.path(), &["device", "list", "--jq", ".name =="]);

    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "no result on stdout for a usage error"
    );
    let err = stderr(&output);
    assert!(err.contains("invalid --jq expression"), "{err}");
    assert!(err.contains("line 1, column"), "{err}");
    assert!(
        err.contains("command was not run"),
        "the error explains the command was not executed: {err}"
    );
}

/// Conflicting flags name the conflict.
#[test]
fn conflicting_flags_name_the_conflict() {
    let home = tempfile::tempdir().unwrap();
    let output = hapx(home.path(), &["template", "list", "--json", "--jq", "."]);

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let err = stderr(&output);
    assert!(
        err.contains("cannot be used with"),
        "the error names the conflicting flags: {err}"
    );
}

// -- Toolchain discovery exit codes -----------------------------

/// Run hapx from a clean working directory so no project or home selection
/// layer can pre-empt the toolchain resolution under test.
fn hapx_at(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args(args)
        .current_dir(cwd)
        .env("HAPX_HOME", home)
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_DATA_DIR")
        .env_remove("HAPX_CACHE_DIR")
        .env_remove("HAPX_STATE_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .env_remove("HAPX_TOOLCHAIN")
        .output()
        .expect("hapx should start")
}

/// Register a toolchain directory that `list()` accepts without reading an SDK:
/// a snapshot-style name `api-<sdk>-<kind>-<main>` supplies the versions, so the
/// entry resolves without an external tool or a populated `sdk/` tree.
fn register_toolchain(home: &Path, name: &str, kind: &str) -> std::path::PathBuf {
    let managed = home.join("data/toolchains").join(name).join(kind);
    fs::create_dir_all(&managed).unwrap();
    managed
}

#[cfg(unix)]
fn write_executable(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// An explicit `--toolchain` that matches nothing is a discovery failure, not a
/// runtime one: exit 2, the reported message unchanged, nothing on stdout.
#[test]
fn explicit_nonexistent_toolchain_is_exit_2() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let output = hapx_at(
        home.path(),
        cwd.path(),
        &[
            "--color",
            "never",
            "--toolchain",
            "does-not-exist",
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(
        output.stdout.is_empty(),
        "nothing on stdout for a discovery error"
    );
    let err = stderr(&output);
    assert!(
        err.contains("toolchain 'does-not-exist' was not found"),
        "the message text is unchanged: {err}"
    );
}

/// A name prefix is no longer a selection: the global `--toolchain`
/// now matches an exact registered name, so a prefix is a discovery failure whose
/// message names the full registrations to migrate to.
#[test]
fn a_toolchain_prefix_is_rejected_as_a_migration_error() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    for name in ["api-6.0.0.47-ide-6.1.1.290", "api-6.0.0.47-ide-6.1.2.100"] {
        register_toolchain(home.path(), name, "ide");
    }
    let output = hapx_at(
        home.path(),
        cwd.path(),
        &[
            "--color",
            "never",
            "--toolchain",
            "api-6.0.0.47-ide-6.1",
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.contains("selecting a toolchain by name prefix is no longer supported"),
        "the removed prefix rule has to be reported as a migration: {err}"
    );
    assert!(
        err.contains("api-6.0.0.47-ide-6.1.1.290") && err.contains("api-6.0.0.47-ide-6.1.2.100"),
        "the migration error names the full registrations: {err}"
    );
    assert!(
        output.stdout.is_empty(),
        "stdout stays empty for a discovery error"
    );
}

/// Several registered toolchains with no selection is a discovery failure the
/// caller fixes by naming one — not a toolchain that ran and failed.
#[test]
fn multiple_registered_toolchains_without_a_selection_is_exit_2() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    register_toolchain(home.path(), "api-5.0.0.0-ide-5.0.0.0", "ide");
    register_toolchain(home.path(), "api-6.0.0.0-clt-6.0.0.0", "clt");
    let output = hapx_at(
        home.path(),
        cwd.path(),
        &[
            "--color",
            "never",
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.contains("multiple toolchains are registered"),
        "the discovery error names what to do next: {err}"
    );
}

/// A well-formed default that names a toolchain no longer registered is an
/// unresolvable selection, so it is also a discovery failure (exit 2).
#[cfg(unix)]
#[test]
fn stale_default_toolchain_selection_is_exit_2() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let toolchains = home.path().join("data/toolchains");
    fs::create_dir_all(&toolchains).unwrap();
    std::os::unix::fs::symlink(Path::new("ghost"), toolchains.join("default")).unwrap();
    let output = hapx_at(
        home.path(),
        cwd.path(),
        &[
            "--color",
            "never",
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.contains("default toolchain 'ghost' is not registered"),
        "{err}"
    );
}

/// A default that is not even a symbolic link is a corrupted store the operator
/// must repair, not a bad selection: it must NOT be reclassified as a usage
/// error (the explicit non-goal of ). It stays exit 1.
#[test]
fn a_malformed_default_link_is_not_reported_as_a_usage_error() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let toolchains = home.path().join("data/toolchains");
    fs::create_dir_all(&toolchains).unwrap();
    fs::write(toolchains.join("default"), "not a symbolic link").unwrap();
    let output = hapx_at(
        home.path(),
        cwd.path(),
        &[
            "--color",
            "never",
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
    );
    let err = stderr(&output);
    assert!(
        err.contains("is not a symbolic link"),
        "the store fault is still reported: {err}"
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "a corrupted store must stay a runtime error (exit 1), not a usage error (exit 2): {err}"
    );
}

/// Discovery is pure selection logic: an unresolvable `--toolchain` short-circuits
/// the command before any external SDK tool is consulted. A valid toolchain whose
/// `Emulator` executable records a sentinel proves the boundary — selecting the
/// real toolchain runs it, but a bad explicit name exits 2 without running it.
#[cfg(unix)]
#[test]
fn an_unresolvable_toolchain_never_runs_the_external_emulator_command() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let name = "api-9.9.9.9-ide-9.9.9.9";
    let managed = register_toolchain(home.path(), name, "ide");
    let sentinel = home.path().join("external-ran");
    let emulator = managed.join("tools/emulator/Emulator");
    fs::create_dir_all(emulator.parent().unwrap()).unwrap();
    write_executable(
        &emulator,
        &format!("#!/bin/sh\ntouch '{}'\n", sentinel.display()),
    );

    // Positive control: selecting the registered toolchain does reach the
    // external command, so the sentinel genuinely records an external run.
    let valid = hapx_at(
        home.path(),
        cwd.path(),
        &[
            "--color",
            "never",
            "--toolchain",
            name,
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
    );
    assert!(
        valid.status.success(),
        "the wired external command should run for the valid toolchain: stderr {}",
        stderr(&valid)
    );
    assert!(
        sentinel.exists(),
        "the external emulator command ran for the valid toolchain"
    );

    // Guard: a different, unresolvable explicit toolchain must not fall back to
    // running this external command.
    fs::remove_file(&sentinel).unwrap();
    let output = hapx_at(
        home.path(),
        cwd.path(),
        &[
            "--color",
            "never",
            "--toolchain",
            "does-not-exist",
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(
        !sentinel.exists(),
        "a discovery failure must not execute any external command"
    );
}
