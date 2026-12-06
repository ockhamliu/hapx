//! Hermetic output-contract tests for the `hdc` mechanism steps of
//! `install`, `run` and the `ui` input actions.
//!
//! A fake `hdc` stands in for a device: it replays the raw lines a real
//! toolchain prints while transferring, installing, starting an ability and
//! injecting input, and it records every invocation. That lets a test assert
//! the caller's stdout and stderr byte for byte — in particular that the
//! device echo is not part of hapx's result — without a device, an SDK or a
//! network.

#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Output},
};

/// The device echo `hdc file send` prints on stdout for a successful upload.
const SEND_LOGS: &str =
    "FileTransfer finish, Size:17523, File count = 1, time:6ms rate:2920.50kB/s\r";
/// The device echo `hdc shell aa start` prints on stdout.
const START_LOGS: &str = "start ability successfully.";
/// The device echo `hdc shell uitest uiInput …` prints on stdout.
const INPUT_LOGS: &str = "No Error";
/// The line the fake device streams while `--follow` replaces the process with
/// `hdc shell hilog`.
const HILOG_LINE: &str = "HILOG app com.example.testapp: hello from the device";

/// A registered toolchain whose `hdc` is a shell script, plus a minimal
/// HarmonyOS project with one installable `entry` module.
struct Fixture {
    /// Held so the temporary toolchain and project stay alive for the run.
    _directory: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
    calls: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let hdc =
            home.join("data/toolchains/api-fake-clt-1/clt/sdk/default/openharmony/toolchains/hdc");
        fs::create_dir_all(hdc.parent().unwrap()).unwrap();
        fs::write(&hdc, FAKE_HDC).unwrap();
        let mut permissions = fs::metadata(&hdc).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&hdc, permissions).unwrap();

        let project = directory.path().join("project");
        write(
            &project.join("build-profile.json5"),
            "{ app: { products: [{ name: 'default' }], buildModeSet: [{ name: 'debug' }, { name: 'release' }] }, modules: [{ name: 'entry', srcPath: './entry' }] }",
        );
        write(
            &project.join("AppScope/app.json5"),
            "{ app: { bundleName: 'com.example.testapp' } }",
        );
        write(
            &project.join("entry/build-profile.json5"),
            "{ targets: [{ name: 'default' }] }",
        );
        write(
            &project.join("entry/src/main/module.json5"),
            "{ module: { type: 'entry', abilities: [{ name: 'EntryAbility' }] } }",
        );
        write(
            &project.join(
                "entry/build/default/intermediates/hap_metadata/default/output_metadata.json",
            ),
            r#"[{"hapName":"entry-default-unsigned.hap","isSigned":false}]"#,
        );
        write(
            &project.join("entry/build/default/outputs/default/entry-default-unsigned.hap"),
            "package fixture",
        );

        Self {
            calls: directory.path().join("hdc-calls.log"),
            _directory: directory,
            home,
            project,
        }
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.run_with(arguments, &[])
    }

    /// Run `hapx` against the fake device and project; `overrides` replace the
    /// defaults and are therefore applied last.
    fn run_with(&self, arguments: &[&str], overrides: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
        command
            .args(["--color", "never"])
            .args(arguments)
            .env("HAPX_HOME", &self.home)
            .env("HAPX_TOOLCHAIN", "api-fake-clt-1")
            .env("OHOS_HDC_SERVER_PORT", "0")
            .env("HAPX_FAKE_HDC_CALLS", &self.calls)
            .current_dir(&self.project);
        for (name, value) in overrides {
            command.env(name, value);
        }
        command.output().expect("hapx should start")
    }

    /// Every argument list the fake tool was invoked with.
    fn calls(&self) -> String {
        fs::read_to_string(&self.calls).unwrap_or_default()
    }

    /// Write the DevEco Studio 26.0 cache the reader consumes and return both
    /// cache paths so a test can prove the selection is read-only.
    fn write_ide_selection(&self) -> (PathBuf, PathBuf) {
        let project_cache = self.project.join(".idea/.deveco/project.cache.json");
        write(
            &project_cache,
            r#"{"CommonInfo":{"project.ide.version":"26.0.0.851","current.select.product":"default","current.select.buildMode":"debug"}}"#,
        );
        let module_cache = self.project.join(".idea/.deveco/module/entry.cache.json");
        write(
            &module_cache,
            r#"{"CommonInfo":{"current.select.target":"default"}}"#,
        );
        (project_cache, module_cache)
    }
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// The effective-selection lines `--verbose` must print for a deployment that
/// skips the build stage.
fn assert_use_ide_selection(diagnostics: &str) {
    for expected in [
        "product default",
        "build mode debug",
        "modules entry@default",
        "source product DevEco Studio selection",
        "source build mode DevEco Studio selection",
        "source modules DevEco Studio selection",
        "ide project cache",
        "ide module target caches",
    ] {
        assert!(
            diagnostics.contains(expected),
            "missing {expected:?} in:\n{diagnostics}"
        );
    }
}

/// A hermetic `hdc`: it replays the raw lines the real tool prints for each
/// mechanism step and records every invocation. Failure modes are selected
/// with `HAPX_FAKE_HDC_*_FAILURE` variables so a test can assert what a
/// failing step reports.
const FAKE_HDC: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$HAPX_FAKE_HDC_CALLS"
case "$*" in
  "list targets")
    printf 'emulator-5554 Connected\n'
    ;;
  *"param get const.product.name"*)
    printf 'TestApp\n'
    ;;
  *"param get ohos.qemu.hvd.name"*)
    printf 'TestPhone\n'
    ;;
  *"param get const.product.devicetype"*)
    printf 'phone\n'
    ;;
  *"param get const.product.software.version"*)
    printf '5.0.0(12)\n'
    ;;
  *"file send"*)
    if [ -n "$HAPX_FAKE_HDC_SEND_FAILURE" ]; then
      printf '%s\n' "$HAPX_FAKE_HDC_SEND_FAILURE"
      printf 'file send failed on the device\n' >&2
      exit 12
    fi
    printf 'FileTransfer finish, Size:17523, File count = 1, time:6ms rate:2920.50kB/s\r\n'
    ;;
  *"bm install"*)
    printf 'install bundle successfully.\n'
    printf '\n__HAPX_INSTALL_STATUS__ 0 0\n'
    ;;
  *"bm uninstall"*)
    printf 'uninstall bundle successfully.\n'
    ;;
  *"aa start"*)
    if [ -n "$HAPX_FAKE_HDC_START_FAILURE" ]; then
      printf 'start ability failed: ability not found\n' >&2
      exit 13
    fi
    printf 'start ability successfully.\n'
    ;;
  *"uitest uiInput"*)
    if [ -n "$HAPX_FAKE_HDC_INPUT_FAILURE" ]; then
      printf '%s\n' "$HAPX_FAKE_HDC_INPUT_FAILURE"
      printf 'uitest uiInput failed on the device\n' >&2
      exit 14
    fi
    printf 'No Error\n'
    ;;
  *"shell pidof"*)
    printf '4321\n'
    ;;
  *"shell hilog"*)
    printf 'HILOG app com.example.testapp: hello from the device\n'
    ;;
esac
exit 0
"#;

#[test]
fn install_stdout_is_hapx_output_only_and_the_transfer_progress_stays_hidden() {
    let fixture = Fixture::new();
    let output = fixture.run(&[
        "install",
        "--modules",
        "entry",
        "--device",
        "emulator-5554",
        "--skip-build",
    ]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    let diagnostics = stderr(&output);
    assert!(
        diagnostics.contains("Installed com.example.testapp on emulator-5554"),
        "{diagnostics}"
    );
    assert!(!diagnostics.contains("FileTransfer"), "{diagnostics}");
    let calls = fixture.calls();
    assert_eq!(calls.lines().count(), 3, "{calls}");
    assert!(calls.contains("file send"), "{calls}");
    assert!(calls.contains("shell bm install"), "{calls}");
}

#[test]
fn install_verbose_forwards_the_transfer_progress_to_stderr() {
    let fixture = Fixture::new();
    let output = fixture.run(&[
        "--verbose",
        "install",
        "--modules",
        "entry",
        "--device",
        "emulator-5554",
        "--skip-build",
    ]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    let diagnostics = stderr(&output);
    assert!(diagnostics.contains(SEND_LOGS.trim()), "{diagnostics}");
    assert!(diagnostics.contains("file send"), "{diagnostics}");
}

/// Without the build stage, `--verbose` still has to explain which product,
/// build mode and modules were used for artifact lookup and deployment.
#[test]
fn install_use_ide_skip_build_reports_the_effective_selection() {
    let fixture = Fixture::new();
    let (project_cache, module_cache) = fixture.write_ide_selection();
    let project_before = fs::read(&project_cache).unwrap();
    let module_before = fs::read(&module_cache).unwrap();

    let output = fixture.run(&[
        "--verbose",
        "install",
        "--use-ide",
        "--device",
        "emulator-5554",
        "--skip-build",
    ]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_use_ide_selection(&stderr(&output));
    let calls = fixture.calls();
    assert!(
        calls.contains("entry/build/default/outputs/default/entry-default-unsigned.hap"),
        "{calls}"
    );
    assert_eq!(fs::read(project_cache).unwrap(), project_before);
    assert_eq!(fs::read(module_cache).unwrap(), module_before);
}

/// A broken IDE cache must stop before the first device command; no build and
/// no deployment may run on a selection that could not be read.
#[test]
fn install_use_ide_fails_before_any_device_call() {
    let fixture = Fixture::new();
    write(
        &fixture.project.join(".idea/.deveco/project.cache.json"),
        "{ not json",
    );

    let output = fixture.run(&[
        "install",
        "--use-ide",
        "--device",
        "emulator-5554",
        "--skip-build",
    ]);

    assert!(!output.status.success());
    assert_eq!(stdout(&output), "");
    let diagnostics = stderr(&output);
    assert!(diagnostics.contains("is not valid JSON"), "{diagnostics}");
    assert!(diagnostics.contains("project.cache.json"), "{diagnostics}");
    assert_eq!(fixture.calls(), "");
}

#[test]
fn install_failure_keeps_the_tool_diagnostic_and_cleans_the_remote_directory() {
    let fixture = Fixture::new();
    let output = fixture.run_with(
        &[
            "install",
            "--modules",
            "entry",
            "--device",
            "emulator-5554",
            "--skip-build",
        ],
        &[(
            "HAPX_FAKE_HDC_SEND_FAILURE",
            "FileTransfer failed: connection reset",
        )],
    );

    assert!(!output.status.success());
    assert_eq!(stdout(&output), "");
    let diagnostics = stderr(&output);
    assert!(
        diagnostics.contains("FileTransfer failed: connection reset"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("file send failed on the device"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("status 12"), "{diagnostics}");
    assert!(
        fixture.calls().contains("shell rm -f"),
        "{}",
        fixture.calls()
    );
}

#[test]
fn run_stdout_is_hapx_output_only_and_the_device_echo_stays_hidden() {
    let fixture = Fixture::new();
    let output = fixture.run(&[
        "run",
        "--modules",
        "entry",
        "--ability",
        "EntryAbility",
        "--device",
        "emulator-5554",
        "--skip-build",
    ]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    let diagnostics = stderr(&output);
    assert!(
        diagnostics.contains("Started com.example.testapp on emulator-5554"),
        "{diagnostics}"
    );
    assert!(!diagnostics.contains("FileTransfer"), "{diagnostics}");
    assert!(
        !diagnostics.contains("start ability successfully."),
        "{diagnostics}"
    );
    let calls = fixture.calls();
    assert_eq!(calls.lines().count(), 4, "{calls}");
    assert!(calls.contains("shell aa start"), "{calls}");
}

#[test]
fn run_verbose_forwards_both_mechanism_steps_to_stderr() {
    let fixture = Fixture::new();
    let output = fixture.run(&[
        "--verbose",
        "run",
        "--modules",
        "entry",
        "--ability",
        "EntryAbility",
        "--device",
        "emulator-5554",
        "--skip-build",
    ]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    let diagnostics = stderr(&output);
    assert!(diagnostics.contains(SEND_LOGS.trim()), "{diagnostics}");
    assert!(diagnostics.contains(START_LOGS), "{diagnostics}");
}

/// `run --skip-build` uses the same IDE selection for artifact lookup and
/// launch, so its verbose account has to name that selection too.
#[test]
fn run_use_ide_skip_build_reports_the_effective_selection() {
    let fixture = Fixture::new();
    let (project_cache, module_cache) = fixture.write_ide_selection();
    let project_before = fs::read(&project_cache).unwrap();
    let module_before = fs::read(&module_cache).unwrap();

    let output = fixture.run(&[
        "--verbose",
        "run",
        "--use-ide",
        "--ability",
        "EntryAbility",
        "--device",
        "emulator-5554",
        "--skip-build",
    ]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_use_ide_selection(&stderr(&output));
    let calls = fixture.calls();
    assert!(
        calls.contains("entry/build/default/outputs/default/entry-default-unsigned.hap"),
        "{calls}"
    );
    assert!(calls.contains("shell aa start"), "{calls}");
    assert_eq!(fs::read(project_cache).unwrap(), project_before);
    assert_eq!(fs::read(module_cache).unwrap(), module_before);
}

#[test]
fn run_follow_keeps_the_hilog_stream_on_stdout() {
    let fixture = Fixture::new();
    let output = fixture.run(&[
        "run",
        "--modules",
        "entry",
        "--ability",
        "EntryAbility",
        "--device",
        "emulator-5554",
        "--skip-build",
        "--follow",
    ]);

    assert!(output.status.success(), "{}", stderr(&output));
    let result = stdout(&output);
    assert!(result.contains(HILOG_LINE), "{result}");
    // The hilog passthrough is unchanged: only the streaming line reaches
    // stdout, never the transfer or `aa start` echo that preceded it.
    assert!(!result.contains("FileTransfer"), "{result}");
    assert!(!result.contains(START_LOGS), "{result}");
    assert!(
        stderr(&output).contains("Started com.example.testapp on emulator-5554"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn run_failure_keeps_the_ability_start_diagnostic() {
    let fixture = Fixture::new();
    let output = fixture.run_with(
        &[
            "run",
            "--modules",
            "entry",
            "--ability",
            "EntryAbility",
            "--device",
            "emulator-5554",
            "--skip-build",
        ],
        &[("HAPX_FAKE_HDC_START_FAILURE", "1")],
    );

    assert!(!output.status.success());
    assert_eq!(stdout(&output), "");
    let diagnostics = stderr(&output);
    assert!(
        diagnostics.contains("start ability failed: ability not found"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("status 13"), "{diagnostics}");
    assert!(
        !diagnostics.contains("Started com.example.testapp"),
        "{diagnostics}"
    );
}

#[test]
fn ui_input_actions_keep_the_device_echo_out_of_both_streams() {
    let fixture = Fixture::new();
    let output = fixture.run(&["ui", "click", "100", "100", "--device", "emulator-5554"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "");
    let calls = fixture.calls();
    assert!(calls.contains("uitest uiInput click 100 100"), "{calls}");
}

#[test]
fn ui_input_verbose_forwards_the_device_echo_to_stderr() {
    let fixture = Fixture::new();
    let output = fixture.run(&[
        "--verbose",
        "ui",
        "click",
        "100",
        "100",
        "--device",
        "emulator-5554",
    ]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    let diagnostics = stderr(&output);
    assert!(diagnostics.contains(INPUT_LOGS), "{diagnostics}");
    assert!(
        diagnostics.contains("uitest uiInput click 100 100"),
        "{diagnostics}"
    );
}

#[test]
fn ui_input_failure_keeps_the_device_diagnostic() {
    let fixture = Fixture::new();
    let output = fixture.run_with(
        &[
            "ui",
            "swipe",
            "1",
            "2",
            "3",
            "4",
            "--device",
            "emulator-5554",
        ],
        &[(
            "HAPX_FAKE_HDC_INPUT_FAILURE",
            "uiInput failed: touch rejected",
        )],
    );

    assert!(!output.status.success());
    assert_eq!(stdout(&output), "");
    let diagnostics = stderr(&output);
    assert!(
        diagnostics.contains("uiInput failed: touch rejected"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("uitest uiInput failed on the device"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("status 14"), "{diagnostics}");
}

#[test]
fn exec_hdc_keeps_the_raw_passthrough() {
    let fixture = Fixture::new();
    let output = fixture.run(&["exec", "hdc", "list", "targets"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "emulator-5554 Connected\n");
}
