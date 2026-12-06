// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Process-level tests for `hapx sync` and for `hapx build`'s shared
//! preparation.
//!
//! The toolchain is a registered fake installation under an isolated
//! `HAPX_HOME`: `node`, `ohpm` and `hvigorw.js` are small shell programs that
//! append what they were asked to do to a log and can be made to fail, sleep or
//! create their product. That makes the assertions about the real process
//! boundary — stream routing, exit codes, ordering, short-circuiting and the
//! project lock — instead of about a double inside the library.

#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::Duration,
};

/// The hapx home, the fake toolchain and the project, kept alive together.
///
/// Everything lives inside one temporary directory, so a test leaves nothing
/// behind: the project at `<home>/project`, the external installation at
/// `<home>/external-toolchain`, and its registration under `<home>/data`.
struct Fixture {
    _home: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
    log: PathBuf,
    toolchain_root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        let toolchain = home_path.join("external-toolchain");
        let root = home_path.join("data/toolchains/api-6.0.0.47-ide-6.1.1.290");
        fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&toolchain, root.join("ide")).unwrap();
        fs::create_dir_all(toolchain.join("tools/ohpm/bin")).unwrap();
        fs::create_dir_all(toolchain.join("tools/node/bin")).unwrap();
        fs::create_dir_all(toolchain.join("tools/hvigor/bin")).unwrap();
        let project = home_path.join("project");
        write_fixture_project(&project);

        let fixture = Self {
            home: home_path.clone(),
            project,
            log: home_path.join("sync.log"),
            toolchain_root: toolchain,
            _home: home,
        };
        fixture.write_tool("tools/ohpm/bin/ohpm", OHPM_SCRIPT);
        fixture.write_tool("tools/node/bin/node", NODE_SCRIPT);
        fixture.write_tool("tools/hvigor/bin/hvigorw.js", "// hvigorw.js\n");
        fs::write(&fixture.log, "").unwrap();
        fixture
    }

    fn root(&self) -> &Path {
        &self.toolchain_root
    }

    fn write_tool(&self, relative: &str, contents: &str) {
        let path = self.root().join(relative);
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn remove_tool(&self, relative: &str) {
        fs::remove_file(self.root().join(relative)).unwrap();
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.run_with_env(arguments, &[])
    }

    fn run_with_env(&self, arguments: &[&str], environment: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
        command
            .args(arguments)
            .env("HAPX_HOME", &self.home)
            .env("HAPX_TEST_LOG", &self.log)
            .current_dir(&self.project)
            .stdin(Stdio::null())
            .env_remove("HAPX_TOOLCHAIN")
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_DATA_DIR")
            .env_remove("HAPX_CACHE_DIR")
            .env_remove("HAPX_STATE_DIR")
            .env_remove("HAPX_RUNTIME_DIR");
        for (key, value) in environment {
            command.env(key, value);
        }
        command.output().expect("hapx should start")
    }

    fn spawn_with_env(&self, arguments: &[&str], environment: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
        command
            .args(arguments)
            .env("HAPX_HOME", &self.home)
            .env("HAPX_TEST_LOG", &self.log)
            .current_dir(&self.project)
            .stdin(Stdio::null())
            .env_remove("HAPX_TOOLCHAIN")
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_DATA_DIR")
            .env_remove("HAPX_CACHE_DIR")
            .env_remove("HAPX_STATE_DIR")
            .env_remove("HAPX_RUNTIME_DIR");
        for (key, value) in environment {
            command.env(key, value);
        }
        command
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// The `(phase, tool)` pairs the fake tools recorded, in order.
    fn events(&self) -> Vec<(String, String)> {
        self.log()
            .lines()
            .filter_map(|line| {
                let mut parts = line.strip_prefix("event ")?.split_whitespace();
                Some((parts.next()?.to_owned(), parts.next()?.to_owned()))
            })
            .collect()
    }

    /// The `(phase, pid)` pairs of the installations the fake ohpm ran.
    fn install_events(&self) -> Vec<(String, String)> {
        self.log()
            .lines()
            .filter_map(|line| {
                let mut parts = line.strip_prefix("event ")?.split_whitespace();
                let phase = parts.next()?;
                let tool = parts.next()?;
                if tool != "ohpm" {
                    return None;
                }
                Some((phase.to_owned(), parts.next()?.to_owned()))
            })
            .collect()
    }
}

/// A project with the three inputs preparation requires and no dependencies,
/// so an installation has no product to miss.
fn write_fixture_project(project: &Path) {
    fs::create_dir_all(project.join("hvigor")).unwrap();
    fs::create_dir_all(project.join("entry/src/main")).unwrap();
    fs::write(
        project.join("build-profile.json5"),
        r#"{
            app: {
                products: [{ name: 'default' }, { name: 'tablet' }],
                buildModeSet: [{ name: 'debug' }, { name: 'release' }],
            },
            modules: [{
                name: 'entry',
                srcPath: './entry',
                targets: [{ name: 'default', applyToProducts: ['default'] }],
            }],
        }"#,
    )
    .unwrap();
    fs::write(project.join("hvigor/hvigor-config.json5"), "{}").unwrap();
    fs::write(project.join("oh-package.json5"), "{ name: 'demo' }").unwrap();
    fs::write(
        project.join("entry/build-profile.json5"),
        "{ targets: [{ name: 'default' }] }",
    )
    .unwrap();
    fs::write(
        project.join("entry/src/main/module.json5"),
        "{ module: { type: 'entry' } }",
    )
    .unwrap();
    fs::write(project.join("entry/oh-package.json5"), "{ name: 'entry' }").unwrap();
}

const OHPM_SCRIPT: &str = r#"#!/bin/sh
log="${HAPX_TEST_LOG:?}"
printf 'event start ohpm %s cwd=%s args=%s\n' "$$" "$PWD" "$*" >> "$log"
printf 'ohpm progress: installing dependencies\n'
if [ -n "${HAPX_TEST_OHPM_CREATE:-}" ]; then
  mkdir -p "$HAPX_TEST_OHPM_CREATE"
fi
if [ -n "${HAPX_TEST_OHPM_PARTIAL:-}" ]; then
  printf 'partial' > "$HAPX_TEST_OHPM_PARTIAL"
fi
if [ -n "${HAPX_TEST_OHPM_SLEEP_MS:-}" ]; then
  sleep "$(awk "BEGIN { print $HAPX_TEST_OHPM_SLEEP_MS / 1000 }")"
fi
printf 'event end ohpm %s\n' "$$" >> "$log"
exit "${HAPX_TEST_OHPM_EXIT:-0}"
"#;

const NODE_SCRIPT: &str = r#"#!/bin/sh
log="${HAPX_TEST_LOG:?}"
hvigor="$1"
shift
case " $* " in
  *" --sync "*)
    printf 'event start sync %s cwd=%s args=%s\n' "$$" "$PWD" "$*" >> "$log"
    printf 'sync progress: synchronizing the build configuration\n'
    if [ -n "${HAPX_TEST_SYNC_CREATE:-}" ]; then
      mkdir -p "$HAPX_TEST_SYNC_CREATE"
    fi
    printf 'event end sync %s args=%s\n' "$$" "$*" >> "$log"
    exit "${HAPX_TEST_SYNC_EXIT:-0}"
    ;;
  *)
    printf 'event start assemble %s args=%s\n' "$$" "$*" >> "$log"
    printf 'assemble progress\n'
    printf 'event end assemble %s\n' "$$" >> "$log"
    exit "${HAPX_TEST_ASSEMBLE_EXIT:-0}"
    ;;
esac
"#;

#[test]
fn sync_installs_then_synchronizes_and_keeps_stdout_clean() {
    let fixture = Fixture::new();

    let output = fixture.run(&["--color", "never", "sync"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "sync has no result document, and tool progress must not reach stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("ohpm progress: installing dependencies"),
        "{stderr}"
    );
    assert!(
        stderr.contains("sync progress: synchronizing the build configuration"),
        "progress belongs on stderr: {stderr}"
    );
    assert!(stderr.contains("Syncing"), "{stderr}");
    assert!(stderr.contains("Synced"), "{stderr}");
    assert!(
        stderr.contains("this is not a compilation result"),
        "a sync success may not claim a compilation: {stderr}"
    );

    let events = fixture.events();
    assert_eq!(
        events,
        [
            ("start".to_owned(), "ohpm".to_owned()),
            ("end".to_owned(), "ohpm".to_owned()),
            ("start".to_owned(), "sync".to_owned()),
            ("end".to_owned(), "sync".to_owned()),
        ],
        "the log must show one installation and one synchronization"
    );
    assert!(fixture.log().contains("args=install --all"));
    assert!(
        fixture
            .log()
            .contains("args=--sync -p product=default -p buildMode=debug")
    );
    assert!(fixture.log().contains(&format!(
        "cwd={}",
        fixture.project.canonicalize().unwrap().display()
    )));
    assert!(
        !fixture.log().contains("assemble start"),
        "sync must not assemble"
    );
}

#[test]
fn verbose_prints_every_external_command_and_the_effective_context() {
    let fixture = Fixture::new();

    let output = fixture.run(&["--color", "never", "--verbose", "sync"]);

    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    for expected in [
        "Running",
        "ohpm install --all",
        "hvigorw.js --sync",
        "-p product=default",
        "-p buildMode=debug",
        "install scope project-wide",
        "sync scope project-wide",
        "toolchain api-6.0.0.47-ide-6.1.1.290",
        "DEVECO_SDK_HOME=",
        "JAVA_HOME=",
        "required input",
    ] {
        assert!(
            stderr.contains(expected),
            "missing {expected:?} in:\n{stderr}"
        );
    }
    assert!(
        !stderr.contains("compilation result") || stderr.contains("not a compilation result"),
        "verbose output must keep the success scope honest"
    );
}

#[test]
fn build_runs_the_shared_preparation_and_then_assembles() {
    let fixture = Fixture::new();

    let output = fixture.run(&["--color", "never", "build"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fixture.events(),
        [
            ("start".to_owned(), "ohpm".to_owned()),
            ("end".to_owned(), "ohpm".to_owned()),
            ("start".to_owned(), "sync".to_owned()),
            ("end".to_owned(), "sync".to_owned()),
            ("start".to_owned(), "assemble".to_owned()),
            ("end".to_owned(), "assemble".to_owned()),
        ],
        "build prepares with the shared pipeline and only then assembles"
    );
    assert!(fixture.log().contains("args=assembleHap"));
    assert!(fixture.log().contains("--mode module"));
}

/// Process-level `--use-ide` contract: the real binary reads the DevEco cache,
/// resolves the saved product/mode/target once, and passes that selection to
/// every hvigor stage. The fixture is hermetic; no real IDE or network runs.
#[test]
fn build_use_ide_reads_the_saved_selection_and_reports_its_source() {
    let fixture = Fixture::new();
    fs::write(
        fixture.project.join("build-profile.json5"),
        r#"{
            app: {
                products: [{ name: 'default' }, { name: 'tablet' }],
                buildModeSet: [{ name: 'debug' }, { name: 'release' }],
            },
            modules: [{
                name: 'entry',
                srcPath: './entry',
                targets: [
                    { name: 'default', applyToProducts: ['default'] },
                    { name: 'tablet', applyToProducts: ['tablet'] },
                ],
            }],
        }"#,
    )
    .unwrap();
    let project_cache = fixture.project.join(".idea/.deveco/project.cache.json");
    fs::create_dir_all(project_cache.parent().unwrap()).unwrap();
    fs::write(
        &project_cache,
        r#"{"CommonInfo":{"project.ide.version":"26.0.0.851","current.select.product":"tablet","current.select.buildMode":"release"}}"#,
    )
    .unwrap();
    let module_cache = fixture
        .project
        .join(".idea/.deveco/module/entry.cache.json");
    fs::create_dir_all(module_cache.parent().unwrap()).unwrap();
    fs::write(
        &module_cache,
        r#"{"CommonInfo":{"current.select.target":"tablet"}}"#,
    )
    .unwrap();
    let project_before = fs::read(&project_cache).unwrap();
    let module_before = fs::read(&module_cache).unwrap();

    let output = fixture.run(&["--color", "never", "--verbose", "build", "--use-ide"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let log = fixture.log();
    for expected in [
        "-p module=entry@tablet",
        "-p product=tablet",
        "-p buildMode=release",
    ] {
        assert!(log.contains(expected), "missing {expected:?} in:\n{log}");
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    for expected in [
        "source product DevEco Studio selection",
        "source build mode DevEco Studio selection",
        "source modules DevEco Studio selection",
        "ide project cache",
        "project.cache.json",
    ] {
        assert!(
            stderr.contains(expected),
            "missing {expected:?} in:\n{stderr}"
        );
    }
    assert_eq!(fs::read(&project_cache).unwrap(), project_before);
    assert_eq!(fs::read(&module_cache).unwrap(), module_before);
}

#[test]
fn a_failed_installation_stops_the_synchronization_and_the_build() {
    let fixture = Fixture::new();

    let output = fixture.run_with_env(
        &["--color", "never", "build"],
        &[("HAPX_TEST_OHPM_EXIT", "1")],
    );

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("preparation failed at the install stage"),
        "{stderr}"
    );
    assert!(stderr.contains("ohpm failed with status"), "{stderr}");
    assert_eq!(
        fixture.events(),
        [
            ("start".to_owned(), "ohpm".to_owned()),
            ("end".to_owned(), "ohpm".to_owned()),
        ],
        "a failed installation must not reach synchronization or assembly"
    );
}

#[test]
fn a_failed_sync_stops_the_build_before_assemble_and_sync_alone_stops_after_sync() {
    let fixture = Fixture::new();

    let output = fixture.run_with_env(
        &["--color", "never", "build"],
        &[("HAPX_TEST_SYNC_EXIT", "1")],
    );

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("preparation failed at the sync stage"),
        "{stderr}"
    );
    assert!(stderr.contains("hvigor failed with status"), "{stderr}");
    assert!(
        !fixture.log().contains("assemble start"),
        "assembly must not run after a failed preparation: {}",
        fixture.log()
    );

    // The standalone command reports the same failure shape and exits non-zero.
    let sync = fixture.run_with_env(
        &["--color", "never", "sync"],
        &[("HAPX_TEST_SYNC_EXIT", "1")],
    );
    assert!(!sync.status.success());
    assert!(String::from_utf8_lossy(&sync.stderr).contains("preparation failed at the sync stage"));
}

#[test]
fn a_missing_tool_fails_the_stage_without_claiming_success() {
    let fixture = Fixture::new();
    fixture.remove_tool("tools/ohpm/bin/ohpm");

    let output = fixture.run(&["--color", "never", "sync"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("preparation failed at the install stage"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("Synced"),
        "a missing tool must not print the success status: {stderr}"
    );
}

#[test]
fn a_repeat_sync_runs_the_official_tools_again_and_a_changed_selection_is_reflected() {
    let fixture = Fixture::new();

    let installations = |fixture: &Fixture| {
        fixture
            .events()
            .iter()
            .filter(|(phase, tool)| phase == "start" && tool == "ohpm")
            .count()
    };

    assert!(fixture.run(&["--color", "never", "sync"]).status.success());
    assert!(fixture.run(&["--color", "never", "sync"]).status.success());
    assert_eq!(
        installations(&fixture),
        2,
        "a repeat run prepares again instead of reusing a success marker: {}",
        fixture.log()
    );

    let changed = fixture.run_with_env(
        &["--color", "never", "sync", "--modules", "entry@default"],
        &[("HAPX_TEST_SYNC_CREATE", ".hvigor")],
    );
    assert!(changed.status.success());
    assert_eq!(
        installations(&fixture),
        3,
        "a changed selection is a fresh preparation: {}",
        fixture.log()
    );
    assert!(fixture.log().contains("args=install --all"));
}

#[test]
fn a_failure_keeps_user_files_and_a_retry_succeeds() {
    let fixture = Fixture::new();
    fs::write(
        fixture.project.join("oh-package-lock.json5"),
        "{ 'keep': '1' }",
    )
    .unwrap();
    fs::create_dir_all(fixture.project.join("oh_modules/user")).unwrap();
    fs::write(fixture.project.join("oh_modules/user/keep.txt"), "keep").unwrap();
    fs::create_dir_all(fixture.project.join(".hvigor/cache")).unwrap();
    fs::write(fixture.project.join(".hvigor/cache/keep"), "keep").unwrap();
    fs::write(fixture.project.join("entry/src/main/keep.ets"), "keep").unwrap();
    let partial = fixture.project.join("oh_modules/partial");
    fs::write(&partial, "partial product").unwrap();

    let written_by_the_tool = fixture.project.join("oh_modules/partial-output");
    let failed = fixture.run_with_env(
        &["--color", "never", "sync"],
        &[
            ("HAPX_TEST_SYNC_EXIT", "1"),
            (
                "HAPX_TEST_OHPM_PARTIAL",
                written_by_the_tool.to_str().unwrap(),
            ),
        ],
    );
    assert!(!failed.status.success());
    for kept in [
        "oh-package-lock.json5",
        "oh_modules/user/keep.txt",
        ".hvigor/cache/keep",
        "entry/src/main/keep.ets",
        "oh_modules/partial",
        "oh_modules/partial-output",
    ] {
        assert!(
            fixture.project.join(kept).exists(),
            "a failed preparation deleted {kept}"
        );
    }

    let retried = fixture.run_with_env(
        &["--color", "never", "sync"],
        &[("HAPX_TEST_SYNC_CREATE", ".hvigor")],
    );
    assert!(
        retried.status.success(),
        "{}",
        String::from_utf8_lossy(&retried.stderr)
    );
    assert!(fixture.project.join("entry/src/main/keep.ets").is_file());
}

#[test]
fn a_cancelled_tool_exits_non_zero_and_can_be_retried() {
    let fixture = Fixture::new();

    let cancelled = fixture.run_with_env(
        &["--color", "never", "sync"],
        &[("HAPX_TEST_OHPM_EXIT", "130")],
    );
    assert_eq!(cancelled.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&cancelled.stderr);
    assert!(
        stderr.contains("preparation failed at the install stage"),
        "{stderr}"
    );
    assert!(stderr.contains("(cancelled)"), "{stderr}");
    assert!(!stderr.contains("Synced"), "{stderr}");

    assert!(fixture.run(&["--color", "never", "sync"]).status.success());
}

#[test]
fn sync_from_a_module_subdirectory_uses_the_project_root() {
    let fixture = Fixture::new();
    let nested = fixture.project.join("entry/src/main/ets/pages");
    fs::create_dir_all(&nested).unwrap();

    let output = fixture.run(&["--color", "never", "-C", nested.to_str().unwrap(), "sync"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(fixture.log().contains(&format!(
        "cwd={}",
        fixture.project.canonicalize().unwrap().display()
    )));
    assert!(fixture.log().contains("args=install --all"));
}

#[test]
fn quiet_hides_successful_progress_but_never_a_failure() {
    let fixture = Fixture::new();

    let quiet = fixture.run(&["--color", "never", "--quiet", "sync"]);
    assert!(quiet.status.success());
    let stderr = String::from_utf8_lossy(&quiet.stderr);
    assert!(
        !stderr.contains("ohpm progress"),
        "--quiet must not print successful tool progress: {stderr}"
    );

    let failed = fixture.run_with_env(
        &["--color", "never", "--quiet", "sync"],
        &[("HAPX_TEST_OHPM_EXIT", "1")],
    );
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("preparation failed at the install stage"),
        "--quiet must not swallow the failure: {stderr}"
    );
}

#[test]
fn a_changed_configuration_or_lockfile_is_prepared_again() {
    let fixture = Fixture::new();
    assert!(fixture.run(&["--color", "never", "sync"]).status.success());

    // A changed lockfile and Hvigor configuration are the next run's inputs;
    // nothing about the first success is reused.
    fs::write(
        fixture.project.join("oh-package-lock.json5"),
        "{ 'changed': '1.0.0' }",
    )
    .unwrap();
    fs::write(
        fixture.project.join("hvigor/hvigor-config.json5"),
        "{ modelVersion: '5.0.0' }",
    )
    .unwrap();
    let changed = fixture.run(&["--color", "never", "sync"]);
    assert!(changed.status.success());
    assert_eq!(
        fixture
            .events()
            .iter()
            .filter(|(phase, tool)| phase == "start" && tool == "ohpm")
            .count(),
        2,
        "a changed lockfile or configuration is a fresh preparation: {}",
        fixture.log()
    );
    assert!(
        fixture.project.join("oh-package-lock.json5").is_file(),
        "the tool's lockfile is the user's and is not deleted"
    );
}

#[test]
fn concurrent_preparation_of_the_same_project_is_serialized() {
    let fixture = Fixture::new();
    let environment = [("HAPX_TEST_OHPM_SLEEP_MS", "600")];

    let mut first = fixture
        .spawn_with_env(&["--color", "never", "sync"], &environment)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Give the first process time to take the project lock; the second then has
    // to wait instead of running its installation concurrently.
    thread::sleep(Duration::from_millis(150));
    let second = fixture
        .spawn_with_env(&["--color", "never", "sync"], &environment)
        .output()
        .unwrap();
    let first = first.wait().unwrap();

    assert!(first.success());
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );

    let events = fixture.install_events();
    assert_eq!(
        events
            .iter()
            .map(|(phase, _)| phase.as_str())
            .collect::<Vec<_>>(),
        ["start", "end", "start", "end"],
        "the two preparations overlapped instead of being serialized: {:?}",
        fixture.log()
    );
    assert_eq!(
        events[0].1, events[1].1,
        "the first start belongs to the first end"
    );
    assert_eq!(events[2].1, events[3].1);
}

#[test]
fn sync_accepts_the_shared_selection_flags_and_rejects_an_unknown_product() {
    let fixture = Fixture::new();

    let accepted = fixture.run(&[
        "--color",
        "never",
        "sync",
        "--product",
        "tablet",
        "--build-mode",
        "release",
        "--modules",
        "entry@default",
    ]);
    // The selection itself is valid; the target is rejected because it is not
    // bound to the tablet product, which is the pre-side-effect validation.
    assert!(!accepted.status.success());
    let stderr = String::from_utf8_lossy(&accepted.stderr);
    assert!(
        stderr.contains("does not apply to product 'tablet'"),
        "{stderr}"
    );
    assert!(
        fixture.log().is_empty(),
        "a rejected selection must not start a tool: {}",
        fixture.log()
    );

    let unknown = fixture.run(&["--color", "never", "sync", "--product", "missing"]);
    assert!(!unknown.status.success());
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("product 'missing' was not found"),
        "{}",
        String::from_utf8_lossy(&unknown.stderr)
    );
    assert!(fixture.log().is_empty());
}

#[test]
fn build_and_sync_apply_registry_configuration_and_cli_overrides() {
    for command in ["build", "sync"] {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.home.join("config")).unwrap();
        fs::create_dir_all(fixture.project.join(".hapx")).unwrap();
        let paths = [
            fixture.home.join("config/config.toml"),
            fixture.project.join(".hapx/config.toml"),
            fixture.project.join(".hapx/config.local.toml"),
        ];
        for (path, registry) in paths.iter().zip([
            "https://global.example/ohpm/",
            "https://shared.example/ohpm/",
            "https://local.example/ohpm/",
        ]) {
            let contents = format!("[ohpm]\nregistry = '{registry}'\n");
            fs::write(path, &contents).unwrap();
            fs::write(&fixture.log, "").unwrap();
            let output = fixture.run(&[command]);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                fixture
                    .log()
                    .contains(&format!("args=install --all --registry {registry}"))
            );
            assert_eq!(fs::read_to_string(path).unwrap(), contents);
        }
        fs::write(&paths[2], "[ohpm]\nregistry = 42\n").unwrap();
        fs::write(&fixture.log, "").unwrap();
        let output = fixture.run(&[command, "--registry", "https://cli.example/ohpm/"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            fixture
                .log()
                .contains("args=install --all --registry https://cli.example/ohpm/")
        );
        fs::write(&fixture.log, "").unwrap();
        let output = fixture.run(&[command]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("ohpm.registry"));
        assert!(
            fixture.log().is_empty(),
            "invalid configuration must fail before execution"
        );
    }
}

#[test]
fn persisted_user_project_registry_is_consumed_by_sync() {
    let fixture = Fixture::new();
    let output = fixture.run(&[
        "config",
        "set",
        "ohpm.registry",
        "https://persisted.example/ohpm/",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = fixture.run(&["sync"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        fixture
            .log()
            .contains("args=install --all --registry https://persisted.example/ohpm/")
    );
}
