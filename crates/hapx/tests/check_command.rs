// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx check` end-to-end: the in-process native contract, the streams and the
//! fixtures.
//!
//! Every fixture is hermetic: a temporary HarmonyOS project, an isolated home
//! (so no real toolchain is discovered) and a synthetic SDK tree. The suite
//! proves the properties the command promises:
//!
//! * **no external process** — `PATH` is prefixed with executable guards that
//!   would record any `ohpm`/Hvigor/`node`/`java` invocation; the recording log
//!   must not exist after a run, including a failing and a missing-SDK run;
//! * **no project writes** — a recursive `(path, bytes)` snapshot of the
//!   project before and after a run is identical, and no `build`, `.hvigor`,
//!   `oh_modules` or lock file appears;
//! * **shared selection** — product, module@target, build mode and the module
//!   subdirectory rule appear in the document exactly as `build` resolves them;
//! * **honest completeness** — a missing SDK still reports the diagnostics it
//!   could produce and exits `3`, never `0`, under every `--fail-on` policy;
//! * **one result model** — human/short/json/jq/SARIF agree with the exit code.

use std::{
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError, channel},
    thread,
    time::{Duration, Instant},
};

use arkts_lsp::analysis::check::CHECK_STRATEGY_REVISION;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

const BUILD_PROFILE: &str = r#"{
  "app": {
    "products": [
      { "name": "default", "compileSdkVersion": "5.0.0(12)", "compatibleSdkVersion": "5.0.0(12)" },
      { "name": "tablet" }
    ],
    "buildModeSet": [
      { "name": "debug" },
      { "name": "release" }
    ]
  },
  "modules": [
    {
      "name": "entry",
      "srcPath": "./entry",
      "targets": [
        { "name": "default", "applyToProducts": ["default", "tablet"] },
        { "name": "tablet", "applyToProducts": ["tablet"] }
      ]
    },
    {
      "name": "shared",
      "srcPath": "./shared",
      "targets": [{ "name": "default", "applyToProducts": ["default", "tablet"] }]
    },
    {
      "name": "tablet_only",
      "srcPath": "./tablet_only",
      "targets": [{ "name": "default", "applyToProducts": ["tablet"] }]
    }
  ]
}
"#;

const APP_SCOPE: &str = r#"{
  "app": {
    "bundleName": "com.example.check",
    "versionCode": 1,
    "versionName": "1.0.0"
  }
}
"#;

const ROOT_PACKAGE: &str = r#"{
  "name": "check-fixture",
  "version": "1.0.0",
  "dependencies": {}
}
"#;

/// A clean ArkUI page: decorated, so the API-gated `struct-missing-decorator`
/// rules have nothing to say about it.
const CLEAN_SOURCE: &str = "@Entry\n@Component\nstruct Index {\n  build() {\n  }\n}\n";

/// A source the native syntax stage reports (a missing initializer expression).
const BROKEN_SOURCE: &str = "const broken: number = ;\n";

/// One `sdk-pkg.json` document, in the schema the installed SDK uses.
fn sdk_pkg() -> String {
    r#"{"meta":{"version":"1.0.0"},"data":{"apiVersion":"26","platformVersion":"26.0.0"}}"#
        .to_owned()
}

/// Guard executables that record any invocation. The check must never run one.
const PROCESS_GUARD: &str = r#"#!/bin/sh
log="${HAPX_TEST_PROCESS_LOG:-/dev/null}"
printf '%s %s\n' "$(basename "$0")" "$*" >> "$log"
exit 97
"#;

/// One hermetic project + isolated home + synthetic SDK fixture.
struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let fixture = Self { root };
        fs::create_dir_all(fixture.home()).unwrap();
        fixture.write_project();
        fixture.write_sdk("sdk");
        fixture.write_process_guards();
        fixture
    }

    fn root_path(&self) -> &Path {
        self.root.path()
    }

    fn home(&self) -> PathBuf {
        self.root_path().join("home")
    }

    fn project(&self) -> PathBuf {
        self.root_path().join("project")
    }

    fn sdk(&self) -> PathBuf {
        self.root_path().join("sdk")
    }

    fn process_log(&self) -> PathBuf {
        self.root_path().join("process.log")
    }

    fn guards(&self) -> PathBuf {
        self.root_path().join("guards")
    }

    fn write_project(&self) {
        let project = self.project();
        fs::create_dir_all(project.join("AppScope")).unwrap();
        fs::write(project.join("build-profile.json5"), BUILD_PROFILE).unwrap();
        fs::write(project.join("AppScope/app.json5"), APP_SCOPE).unwrap();
        fs::write(project.join("oh-package.json5"), ROOT_PACKAGE).unwrap();
        for (name, kind, source) in [
            ("entry", "entry", CLEAN_SOURCE),
            ("shared", "har", CLEAN_SOURCE),
            ("tablet_only", "har", CLEAN_SOURCE),
        ] {
            let main = project.join(name).join("src/main");
            fs::create_dir_all(main.join("ets/pages")).unwrap();
            fs::write(
                main.join("module.json5"),
                format!("{{ module: {{ name: '{name}', type: '{kind}' }} }}"),
            )
            .unwrap();
            fs::write(main.join("ets/pages/Index.ets"), source).unwrap();
            fs::write(
                project.join(name).join("oh-package.json5"),
                format!("{{ name: '{name}', version: '1.0.0', dependencies: {{}} }}"),
            )
            .unwrap();
            fs::create_dir_all(project.join(name).join("oh_modules/.ohpm")).unwrap();
            fs::write(
                project.join(name).join("oh_modules/.ohpm/lock.json5"),
                "{ packages: {} }",
            )
            .unwrap();
        }
    }

    /// A synthetic installed SDK tree: `sdk-pkg.json` plus declarations in the
    /// three ambient areas the SDK model enumerates (`api`, `component`,
    /// `api/global`), at the platform-directory shape the checker accepts. The
    /// two extra areas matter to: a tree that leaves one of them
    /// unlistable has an *incomplete* ambient surface, so the unresolved-name
    /// rule would fail closed and a 2304 fixture could never report.
    fn write_sdk(&self, relative: &str) {
        let sdk = self.root_path().join(relative);
        for area in ["openharmony/ets/api", "openharmony/ets/component"] {
            fs::create_dir_all(sdk.join(area)).unwrap();
        }
        fs::create_dir_all(sdk.join("openharmony/ets/api/global")).unwrap();
        fs::write(sdk.join("sdk-pkg.json"), sdk_pkg()).unwrap();
        fs::write(
            sdk.join("openharmony/ets/api/@ohos.fixture.d.ts"),
            "declare const example: number;\n",
        )
        .unwrap();
        fs::write(
            sdk.join("openharmony/ets/component/fixture.d.ts"),
            "declare const FixtureComponent: number;\n",
        )
        .unwrap();
        fs::write(
            sdk.join("openharmony/ets/api/global/fixture.d.ts"),
            "declare const fixtureGlobal: number;\n",
        )
        .unwrap();
    }

    /// Register a synthetic toolchain under the isolated home. With `with_sdk`
    /// it is a valid installation (its SDK is read without any executable);
    /// without it, the registration exists but its SDK is missing.
    fn write_toolchain(&self, with_sdk: bool) {
        let ide = self.home().join("data/toolchains/api-6.0.0.1-ide-1.0/ide");
        fs::create_dir_all(&ide).unwrap();
        if with_sdk {
            self.write_sdk("home/data/toolchains/api-6.0.0.1-ide-1.0/ide/sdk/default");
        }
    }

    fn write_process_guards(&self) {
        for name in ["ohpm", "node", "hvigorw", "java", "hvigorw.js"] {
            write_executable(&self.guards().join(name), PROCESS_GUARD);
        }
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.project().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[cfg(unix)]
    fn write_bytes(&self, relative: &str, bytes: &[u8]) {
        let path = self.project().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn break_source(&self) {
        self.write("entry/src/main/ets/pages/Index.ets", BROKEN_SOURCE);
    }

    /// A module manifest that exists but is not valid JSON5.
    #[cfg(unix)]
    fn break_required_manifest(&self) {
        self.write("entry/src/main/module.json5", "{ module: ");
    }

    /// An error in a module that the `default` product does not select.
    #[cfg(unix)]
    fn break_tablet_only(&self) {
        self.write("tablet_only/src/main/ets/pages/Index.ets", BROKEN_SOURCE);
    }

    /// Make a directory unreadable for the duration of the guard, restoring it
    /// on drop so the temporary tree can be cleaned up.
    #[cfg(unix)]
    fn make_unreadable(&self, relative: &str) -> UnreadableDir {
        let path = self.project().join(relative);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        UnreadableDir { path }
    }

    fn run<I, S>(&self, args: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.run_in(&self.project(), args)
    }

    fn run_in<I, S>(&self, cwd: &Path, args: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command_in(cwd, args)
            .output()
            .expect("hapx should start")
    }

    /// The child command this fixture runs, configured exactly like
    /// [`run_in`](Self::run_in) but without starting it, for tests that need
    /// to control the child's stdio.
    fn command_in<I, S>(&self, cwd: &Path, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let path = format!(
            "{}:{}",
            self.guards().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
        command
            .args(args)
            .current_dir(cwd)
            .env("HOME", self.home())
            .env("HAPX_HOME", self.home())
            .env("PATH", path)
            .env("HAPX_TEST_PROCESS_LOG", self.process_log())
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_DATA_DIR")
            .env_remove("HAPX_CACHE_DIR")
            .env_remove("HAPX_STATE_DIR")
            .env_remove("HAPX_RUNTIME_DIR")
            .env_remove("HAPX_TOOLCHAIN")
            .env_remove("HAPX_DEVECO_ROOT")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XDG_STATE_HOME");
        command
    }

    fn process_log_lines(&self) -> Vec<String> {
        fs::read_to_string(self.process_log())
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// Restores a directory's permissions when the test ends.
#[cfg(unix)]
struct UnreadableDir {
    path: PathBuf,
}

#[cfg(unix)]
impl Drop for UnreadableDir {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o755));
    }
}

fn write_executable(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("hapx stdout is UTF-8")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("hapx stderr is UTF-8")
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_str(&stdout(output)).unwrap_or_else(|error| {
        panic!(
            "stdout is not one JSON document: {error}\n{}",
            stdout(output)
        )
    })
}

/// A recursive `(relative path, bytes)` snapshot of a directory tree.
#[cfg(unix)]
fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(root: &Path, directory: &Path, entries: &mut Vec<(PathBuf, Vec<u8>)>) {
        let mut children = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        children.sort();
        for child in children {
            if child.is_dir() {
                walk(root, &child, entries);
            } else {
                let relative = child.strip_prefix(root).unwrap().to_path_buf();
                entries.push((relative, fs::read(&child).unwrap()));
            }
        }
    }

    let mut entries = Vec::new();
    walk(root, root, &mut entries);
    entries
}

/// A running `check --watch` process whose JSON event lines are read on a
/// thread, so the test never sleeps on a fixed delay.
struct WatchProcess {
    child: Child,
    events: Receiver<String>,
    reader: Option<thread::JoinHandle<()>>,
}

impl WatchProcess {
    fn wait_for(
        &self,
        matcher: impl Fn(&serde_json::Value) -> bool,
        timeout: Duration,
    ) -> serde_json::Value {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!("no matching watch event within {timeout:?}");
            }
            match self.events.recv_timeout(remaining) {
                Ok(line) => {
                    let event: serde_json::Value = serde_json::from_str(&line)
                        .unwrap_or_else(|error| panic!("watch line is not JSON: {error}\n{line}"));
                    if matcher(&event) {
                        return event;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    panic!("no matching watch event within {timeout:?}")
                }
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("the watch process stopped before the expected event")
                }
            }
        }
    }
}

impl Drop for WatchProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Fixture {
    fn watch<'a>(&self, args: impl IntoIterator<Item = &'a str>) -> WatchProcess {
        let path = format!(
            "{}:{}",
            self.guards().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut child = Command::new(env!("CARGO_BIN_EXE_hapx"))
            .args(args)
            .current_dir(self.project())
            .env("HOME", self.home())
            .env("HAPX_HOME", self.home())
            .env("PATH", path)
            .env("HAPX_TEST_PROCESS_LOG", self.process_log())
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_DATA_DIR")
            .env_remove("HAPX_CACHE_DIR")
            .env_remove("HAPX_STATE_DIR")
            .env_remove("HAPX_RUNTIME_DIR")
            .env_remove("HAPX_TOOLCHAIN")
            .env_remove("HAPX_DEVECO_ROOT")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XDG_STATE_HOME")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("hapx watch should start");
        let stdout = child.stdout.take().expect("piped stdout");
        let (sender, events) = channel();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout)
                .lines()
                .map_while(std::result::Result::ok)
            {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        WatchProcess {
            child,
            events,
            reader: Some(reader),
        }
    }
}

#[test]
fn watch_rechecks_a_changed_dependency_and_matches_a_one_shot_check() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/oh-package.json5",
        "{ name: 'entry', version: '1.0.0', dependencies: { dep: '1.0.0' } }",
    );
    fixture.write(
        "entry/src/main/ets/pages/Index.ets",
        "import { value } from 'dep';\nconst text: string = value;\n",
    );
    fixture.write(
        "oh_modules/dep/oh-package.json5",
        "{ name: 'dep', version: '1.0.0', types: 'index.d.ts' }",
    );
    fixture.write(
        "oh_modules/dep/index.d.ts",
        "export declare const value: string;\n",
    );
    let sdk = fixture.sdk();

    let watch = fixture.watch([
        "check",
        "--watch",
        "--json",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    let first = watch.wait_for(
        |event| event["event"] == "round-complete" && event["generation"] == 1,
        Duration::from_secs(30),
    );
    assert_eq!(first["result"]["outcome"], "success");

    // The install lock is a dependency-change signal the loader reads.
    fixture.write(
        "entry/oh_modules/.ohpm/lock.json5",
        "{ packages: { dep: '1.0.0' } }",
    );
    let lock_start = watch.wait_for(
        |event| event["event"] == "round-start" && event["generation"] == 2,
        Duration::from_secs(15),
    );
    assert_eq!(lock_start["trigger"], "changes");
    assert!(lock_start["changed"].as_u64().unwrap() >= 1);
    watch.wait_for(
        |event| event["event"] == "round-complete" && event["generation"] == 2,
        Duration::from_secs(30),
    );

    // The loader reads installed declarations. Changing only that file, with no
    // source or root-manifest edit, must start the next round.
    fixture.write(
        "oh_modules/dep/index.d.ts",
        "export declare const value: number;\n",
    );
    let third_start = watch.wait_for(
        |event| event["event"] == "round-start" && event["generation"] == 3,
        Duration::from_secs(15),
    );
    assert_eq!(third_start["trigger"], "changes");
    watch.wait_for(
        |event| event["event"] == "round-complete" && event["generation"] == 3,
        Duration::from_secs(30),
    );

    // A package manifest is another loader input: breaking it must produce the
    // same diagnostic a fresh one-shot check reports for the same disk state.
    fixture.write("oh_modules/dep/oh-package.json5", "{ \"name\": ");
    let fourth_start = watch.wait_for(
        |event| event["event"] == "round-start" && event["generation"] == 4,
        Duration::from_secs(15),
    );
    assert_eq!(fourth_start["trigger"], "changes");
    let fourth = watch.wait_for(
        |event| event["event"] == "round-failed" && event["generation"] == 4,
        Duration::from_secs(30),
    );
    let one_shot = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);
    let one_shot = json(&one_shot);
    assert_eq!(fourth["result"]["diagnostics"], one_shot["diagnostics"]);
    assert_eq!(fourth["result"]["outcome"], one_shot["outcome"]);
    assert!(
        fourth["result"]["diagnostics"]
            .as_array()
            .is_some_and(|diagnostics| !diagnostics.is_empty()),
        "the changed package manifest must be visible to the loader: {fourth}"
    );
    assert!(
        fixture.process_log_lines().is_empty(),
        "watch must not start an external tool: {:?}",
        fixture.process_log_lines()
    );
}

#[test]
fn watch_rechecks_an_external_file_dependency() {
    let fixture = Fixture::new();
    let external = fixture.root_path().join("external/lib");
    fs::create_dir_all(&external).unwrap();
    fs::write(
        external.join("oh-package.json5"),
        "{ name: 'local', version: '1.0.0', types: 'index.d.ts' }",
    )
    .unwrap();
    fs::write(
        external.join("index.d.ts"),
        "export declare const value: string;\n",
    )
    .unwrap();
    fixture.write(
        "entry/oh-package.json5",
        "{ name: 'entry', version: '1.0.0', dependencies: { local: 'file:../../external/lib' } }",
    );
    fixture.write(
        "entry/src/main/ets/pages/Index.ets",
        "import { value } from 'local';\nconst text: string = value;\n",
    );
    let sdk = fixture.sdk();
    let watch = fixture.watch([
        "check",
        "--watch",
        "--json",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    watch.wait_for(
        |event| {
            event["generation"] == 1
                && ["round-complete", "round-failed", "round-incomplete"]
                    .contains(&event["event"].as_str().unwrap_or_default())
        },
        Duration::from_secs(30),
    );

    // The dependency is outside the project root, so only the registered
    // `file:` root can deliver this event.
    fs::write(
        external.join("index.d.ts"),
        "export declare const value: number;\n",
    )
    .unwrap();
    let start = watch.wait_for(
        |event| event["event"] == "round-start" && event["generation"] == 2,
        Duration::from_secs(15),
    );
    assert_eq!(start["trigger"], "changes");
    watch.wait_for(
        |event| {
            event["generation"] == 2
                && ["round-complete", "round-failed", "round-incomplete"]
                    .contains(&event["event"].as_str().unwrap_or_default())
        },
        Duration::from_secs(30),
    );
}

#[cfg(unix)]
#[test]
fn watch_rechecks_a_symlinked_dependency_target() {
    let fixture = Fixture::new();
    let external = fixture.root_path().join("external/linked");
    fs::create_dir_all(&external).unwrap();
    fs::write(
        external.join("oh-package.json5"),
        "{ name: 'linked', version: '1.0.0', types: 'index.d.ts' }",
    )
    .unwrap();
    fs::write(
        external.join("index.d.ts"),
        "export declare const value: string;\n",
    )
    .unwrap();
    fs::create_dir_all(fixture.project().join("oh_modules")).unwrap();
    std::os::unix::fs::symlink(&external, fixture.project().join("oh_modules/linked")).unwrap();
    fixture.write(
        "entry/oh-package.json5",
        "{ name: 'entry', version: '1.0.0', dependencies: { linked: '1.0.0' } }",
    );
    fixture.write(
        "entry/src/main/ets/pages/Index.ets",
        "import { value } from 'linked';\nconst text: string = value;\n",
    );
    let sdk = fixture.sdk();
    let watch = fixture.watch([
        "check",
        "--watch",
        "--json",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    watch.wait_for(
        |event| {
            event["generation"] == 1
                && ["round-complete", "round-failed", "round-incomplete"]
                    .contains(&event["event"].as_str().unwrap_or_default())
        },
        Duration::from_secs(30),
    );

    // The package is reachable only through the oh_modules symlink; the watch
    // must subscribe its canonical target, not just the lexical project tree.
    fs::write(
        external.join("index.d.ts"),
        "export declare const value: number;\n",
    )
    .unwrap();
    let start = watch.wait_for(
        |event| event["event"] == "round-start" && event["generation"] == 2,
        Duration::from_secs(15),
    );
    assert_eq!(start["trigger"], "changes");
    watch.wait_for(
        |event| {
            event["generation"] == 2
                && ["round-complete", "round-failed", "round-incomplete"]
                    .contains(&event["event"].as_str().unwrap_or_default())
        },
        Duration::from_secs(30),
    );
}

#[test]
fn help_names_the_native_contract_and_hides_the_analysis_knobs() {
    let fixture = Fixture::new();
    let output = fixture.run(["check", "--help"]);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let help = stdout(&output);
    for needle in [
        "--product",
        "--modules",
        "--build-mode",
        "--sdk-root",
        "--fail-on",
        "--json",
        "--short",
        "--sarif",
        "--max-parallel",
        "--watch",
        "--stream-diagnostics",
        "hapx-check-watch/2",
        "in-process",
        "docs/commands.md#check",
        "arkts_check",
    ] {
        assert!(help.contains(needle), "missing {needle:?} in:\n{help}");
    }
    for removed in [
        "--profile",
        "--max-files",
        "--max-dirs",
        "--max-dir-entries",
        "--max-dir-pages",
        "--max-rounds",
    ] {
        assert!(
            !help.contains(removed),
            "the public help still exposes {removed:?}:\n{help}"
        );
    }
}

#[test]
#[cfg(unix)]
fn the_removed_flags_are_usage_errors() {
    let fixture = Fixture::new();
    for removed in [
        ["--profile", "full"],
        ["--max-files", "1"],
        ["--max-dirs", "1"],
        ["--max-dir-entries", "1"],
        ["--max-dir-pages", "1"],
        ["--max-rounds", "1"],
    ] {
        let output = fixture.run(["--color", "never", "check", removed[0], removed[1]]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "args {removed:?}\nstderr: {}",
            stderr(&output)
        );
        assert!(
            output.stdout.is_empty(),
            "args {removed:?}: stdout must stay empty"
        );
        assert!(
            stderr(&output).contains(removed[0]),
            "args {removed:?}: the error must name the removed flag\n{}",
            stderr(&output)
        );
    }
    assert!(
        fixture.process_log_lines().is_empty(),
        "a usage error must not run an external tool"
    );
}

#[test]
#[cfg(unix)]
fn a_clean_project_is_checked_in_process_without_spawning_a_tool_or_writing() {
    let fixture = Fixture::new();
    let before = snapshot(&fixture.project());
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        output.stdout.is_empty(),
        "the human format prints no diagnostics for a clean run: {}",
        stdout(&output)
    );
    assert!(
        fixture.process_log_lines().is_empty(),
        "check ran an external tool: {:?}",
        fixture.process_log_lines()
    );
    assert_eq!(
        snapshot(&fixture.project()),
        before,
        "check wrote to the project"
    );
    for output_directory in ["build", ".hvigor", "oh_modules/build"] {
        assert!(
            !fixture.project().join(output_directory).exists(),
            "check created {output_directory}"
        );
    }
}

#[test]
#[cfg(unix)]
fn a_syntax_error_fails_with_one_diagnostic_under_the_default_policy() {
    let fixture = Fixture::new();
    fixture.break_source();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert!(
        report.contains("entry/src/main/ets/pages/Index.ets:1:"),
        "the diagnostic is anchored on the source: {report}"
    );
    assert!(
        fixture.process_log_lines().is_empty(),
        "check ran an external tool: {:?}",
        fixture.process_log_lines()
    );

    let none = fixture.run([
        "--color",
        "never",
        "check",
        "--fail-on",
        "none",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(
        none.status.code(),
        Some(0),
        "--fail-on none accepts a complete run: {}",
        stderr(&none)
    );
}

/// **: a local relative import of a missing named export is an
/// error.** This is the `hapx check` half of the differential false
/// negative (`import-missing-named-export`): the pipeline reports TS 2305's
/// message with the imported-name anchor as code 4007, the default
/// `--fail-on error` turns it into exit `1`, and human/short/JSON/SARIF all
/// carry the same record.
#[test]
fn a_missing_named_export_is_an_error_in_every_rendering() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();
    let sdk = sdk.to_str().unwrap();
    fixture.write(
        "entry/src/main/ets/pages/util.ets",
        "export const present: number = 1;\n",
    );
    fixture.write(
        "entry/src/main/ets/pages/Index.ets",
        "import { absent } from './util';\nexport const use = absent;\n",
    );

    let human = fixture.run(["--color", "never", "check", "--sdk-root", sdk]);
    assert_eq!(human.status.code(), Some(1), "stderr: {}", stderr(&human));
    let report = stdout(&human);
    assert!(
        report.contains("entry/src/main/ets/pages/Index.ets:1:10"),
        "the diagnostic is anchored on the imported name: {report}"
    );
    assert!(
        report.contains("Module '\"./util\"' has no exported member 'absent'."),
        "the reference message is kept: {report}"
    );

    let output = fixture.run(["check", "--json", "--sdk-root", sdk]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "failed");
    assert_eq!(document["completeness"]["complete"], true);
    let diagnostics = document["diagnostics"].as_array().unwrap();
    let diagnostic = diagnostics
        .iter()
        .find(|diagnostic| diagnostic["code"] == 4007)
        .unwrap_or_else(|| panic!("the missing named export is code 4007: {document}"));
    assert_eq!(diagnostic["severity"], "error");
    assert_eq!(diagnostic["path"], "entry/src/main/ets/pages/Index.ets");
    assert_eq!(diagnostic["line"], 1);
    assert_eq!(diagnostic["column"], 10);
    assert_eq!(
        diagnostic["message"],
        "Module '\"./util\"' has no exported member 'absent'."
    );

    let short = fixture.run(["check", "--short", "--sdk-root", sdk]);
    assert_eq!(short.status.code(), Some(1), "stderr: {}", stderr(&short));
    assert!(
        stdout(&short).starts_with("entry/src/main/ets/pages/Index.ets:1:10"),
        "short prints the same anchor: {}",
        stdout(&short)
    );

    let sarif = fixture.run(["check", "--sarif", "--sdk-root", sdk]);
    assert_eq!(sarif.status.code(), Some(1), "stderr: {}", stderr(&sarif));
    let document = json(&sarif);
    let results = document["runs"][0]["results"].as_array().unwrap();
    let result = results
        .iter()
        .find(|result| result["ruleId"] == "4007")
        .unwrap_or_else(|| panic!("the SARIF log carries rule 4007: {document}"));
    assert_eq!(result["level"], "error");
    assert_eq!(
        result["message"]["text"],
        "Module '\"./util\"' has no exported member 'absent'."
    );

    let none = fixture.run([
        "--color",
        "never",
        "check",
        "--fail-on",
        "none",
        "--sdk-root",
        sdk,
    ]);
    assert_eq!(
        none.status.code(),
        Some(0),
        "--fail-on none accepts the complete run while keeping the report: {}",
        stderr(&none)
    );

    assert!(
        fixture.process_log_lines().is_empty(),
        "check ran an external tool: {:?}",
        fixture.process_log_lines()
    );
}

/// **: an object literal with no explicit class/interface context is
/// an error.** This is the `hapx check` half of the differential false
/// negative (`arkts-object-literal`): the shared restriction stage reports the
/// reference's `arkts-no-untyped-obj-literals` message (code `6004`) at the
/// literal's `{`, exit `1` under the default `--fail-on error`, and every
/// rendering carries the same record. The typed negative control stays clean.
#[test]
fn an_untyped_object_literal_is_an_error_in_every_rendering() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();
    let sdk = sdk.to_str().unwrap();
    fixture.write(
        "entry/src/main/ets/pages/Index.ets",
        "interface Sample { value: number; }\nconst untyped = { value: 1 };\n",
    );

    let message = "Object literal must correspond to some explicitly declared class or interface (arkts-no-untyped-obj-literals)";

    let human = fixture.run(["--color", "never", "check", "--sdk-root", sdk]);
    assert_eq!(human.status.code(), Some(1), "stderr: {}", stderr(&human));
    let report = stdout(&human);
    assert!(
        report.contains("entry/src/main/ets/pages/Index.ets:2:17"),
        "the diagnostic is anchored on the literal's brace: {report}"
    );
    assert!(
        report.contains(message),
        "the reference message is kept: {report}"
    );
    assert!(
        report.contains("[6004]"),
        "the rule code is rendered: {report}"
    );

    let output = fixture.run(["check", "--json", "--sdk-root", sdk]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "failed");
    assert_eq!(document["completeness"]["complete"], true);
    let diagnostics = document["diagnostics"].as_array().unwrap();
    let diagnostic = diagnostics
        .iter()
        .find(|diagnostic| diagnostic["code"] == 6004)
        .unwrap_or_else(|| panic!("the untyped literal is code 6004: {document}"));
    assert_eq!(diagnostic["severity"], "error");
    assert_eq!(diagnostic["path"], "entry/src/main/ets/pages/Index.ets");
    assert_eq!(diagnostic["line"], 2);
    assert_eq!(diagnostic["column"], 17);
    assert_eq!(diagnostic["message"], message);
    assert_eq!(diagnostic["source"], "arkts");

    let short = fixture.run(["check", "--short", "--sdk-root", sdk]);
    assert_eq!(short.status.code(), Some(1), "stderr: {}", stderr(&short));
    assert!(
        stdout(&short).starts_with("entry/src/main/ets/pages/Index.ets:2:17"),
        "short prints the same anchor: {}",
        stdout(&short)
    );

    let sarif = fixture.run(["check", "--sarif", "--sdk-root", sdk]);
    assert_eq!(sarif.status.code(), Some(1), "stderr: {}", stderr(&sarif));
    let document = json(&sarif);
    let results = document["runs"][0]["results"].as_array().unwrap();
    let result = results
        .iter()
        .find(|result| result["ruleId"] == "6004")
        .unwrap_or_else(|| panic!("the SARIF log carries rule 6004: {document}"));
    assert_eq!(result["level"], "error");
    assert_eq!(result["message"]["text"], message);

    let none = fixture.run([
        "--color",
        "never",
        "check",
        "--fail-on",
        "none",
        "--sdk-root",
        sdk,
    ]);
    assert_eq!(
        none.status.code(),
        Some(0),
        "--fail-on none accepts the complete run while keeping the report: {}",
        stderr(&none)
    );
    assert!(
        stdout(&none).contains(message),
        "--fail-on none keeps the diagnostic: {}",
        stdout(&none)
    );

    let clean = Fixture::new();
    let clean_sdk = clean.sdk();
    clean.write(
        "entry/src/main/ets/pages/Index.ets",
        "interface Sample { value: number; }\nconst typed: Sample = { value: 1 };\n",
    );
    let typed = clean.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        clean_sdk.to_str().unwrap(),
    ]);
    assert_eq!(typed.status.code(), Some(0), "stderr: {}", stderr(&typed));
    assert!(
        stdout(&typed).is_empty(),
        "a typed object literal prints no diagnostics: {}",
        stdout(&typed)
    );

    assert!(
        fixture.process_log_lines().is_empty(),
        "check ran an external tool: {:?}",
        fixture.process_log_lines()
    );
}

/// An untyped literal is a diagnostic, not a completeness claim: a run that
/// could not examine everything it claims (here, a missing SDK) stays
/// `incomplete`/exit `3` under every `--fail-on`, including `none`, and still
/// carries the 6004 it produced.
#[test]
fn an_untyped_literal_keeps_an_incomplete_run_incomplete() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/ets/pages/Index.ets",
        "interface Sample { value: number; }\nconst untyped = { value: 1 };\n",
    );
    fixture.write_toolchain(false);

    let output = fixture.run(["check", "--json", "--fail-on", "none"]);
    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "incomplete");
    assert_eq!(document["completeness"]["complete"], false);
    assert!(
        document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["code"] == 6004),
        "the incomplete run keeps the diagnostic it produced: {document}"
    );
    assert!(
        fixture.process_log_lines().is_empty(),
        "check ran an external tool: {:?}",
        fixture.process_log_lines()
    );
}

/// The negative control for the matrix: a local import of a published name
/// keeps `hapx check` silent and exit `0`.
#[test]
fn a_published_named_export_keeps_check_clean() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();
    fixture.write(
        "entry/src/main/ets/pages/util.ets",
        "export const present: number = 1;\n",
    );
    fixture.write(
        "entry/src/main/ets/pages/Index.ets",
        "import { present } from './util';\nexport const use = present;\n",
    );

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).is_empty(),
        "a legal local import prints no diagnostics: {}",
        stdout(&output)
    );
}

/// **: the default human format is an English Cargo-style block.**
///
/// The block carries the severity and stable code, the exact project-relative
/// location, the line-number gutter, the source line kept at check time and
/// the exact UTF-16 range under it. It is text, not colour: a redirected
/// stdout keeps every arrow, gutter, number and caret.
#[test]
#[cfg(unix)]
fn the_human_block_carries_severity_location_source_and_the_exact_range() {
    let fixture = Fixture::new();
    fixture.break_source();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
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
    assert!(
        !stdout(&output).contains('\u{1b}'),
        "--color never must not emit ANSI"
    );
}

/// ** review defect: long-line clipping must keep the span.**
///
/// A 194-cell line whose error is at column 94 used to clip to the first
/// `width - 3` cells, leaving the `;` behind the ellipsis; the real CLI path
/// must now paint the semicolon and put the caret under it.
#[test]
#[cfg(unix)]
fn a_diagnostic_near_the_right_edge_of_a_long_line_stays_visible() {
    let fixture = Fixture::new();
    let long = format!(
        "const broken: number = {};{}\n",
        " ".repeat(70),
        "y".repeat(100)
    );
    fixture.write("entry/src/main/ets/pages/Index.ets", &long);
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let report = stdout(&output);
    let source_line = report
        .lines()
        .find(|line| line.starts_with("1 | "))
        .unwrap_or_else(|| panic!("no source line: {report}"));
    assert!(
        source_line.contains(';'),
        "the diagnostic span is hidden: {report}"
    );
    let underline = report
        .lines()
        .find(|line| line.contains('^') && line.contains('|'))
        .unwrap_or_else(|| panic!("no underline: {report}"));
    assert_eq!(
        source_line.find(';'),
        underline.find('^'),
        "the caret must point at the semicolon: {report}"
    );
}

/// Colour is a property of the actual stdout stream, not of stderr or of the
/// machine format. `auto` on a pipe and `never` are byte-identical; `always`
/// adds the severity/path styles while keeping the same text.
#[test]
#[cfg(unix)]
fn color_policy_is_stdout_local_and_machine_formats_stay_plain() {
    let fixture = Fixture::new();
    fixture.break_source();
    let sdk = fixture.sdk();
    let sdk = sdk.to_str().unwrap();

    let never = fixture.run(["--color", "never", "check", "--sdk-root", sdk]);
    let auto = fixture.run(["--color", "auto", "check", "--sdk-root", sdk]);
    assert_eq!(never.status.code(), Some(1));
    assert_eq!(auto.status.code(), Some(1));
    assert_eq!(
        stdout(&never),
        stdout(&auto),
        "auto on a redirected stdout is never"
    );
    assert!(!stdout(&auto).contains('\u{1b}'));

    let always = fixture.run(["--color", "always", "check", "--sdk-root", sdk]);
    assert_eq!(always.status.code(), Some(1));
    assert!(
        stdout(&always).contains("\u{1b}[31m") && stdout(&always).contains("\u{1b}[34m"),
        "error title and path/gutter take their own colours: {:?}",
        stdout(&always)
    );
    // The text is the same once the SGR sequences are removed.
    let plain = strip_ansi(&stdout(&always));
    assert_eq!(plain, stdout(&never));

    let document_output = fixture.run(["--color", "always", "check", "--json", "--sdk-root", sdk]);
    assert!(
        !stdout(&document_output).contains('\u{1b}'),
        "the JSON document is pure data: {}",
        stdout(&document_output)
    );
    let document = json(&document_output);
    assert!(document["diagnostics"][0].get("excerpt").is_none());
    assert!(document["diagnostics"][0].get("span").is_none());
}

/// `--quiet` suppresses operation feedback, never a requested diagnostic:
/// the block still reaches stdout while stderr carries no progress line.
#[test]
#[cfg(unix)]
fn quiet_keeps_the_human_block_and_drops_progress() {
    let fixture = Fixture::new();
    fixture.break_source();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--quiet",
        "--color",
        "never",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(stdout(&output).starts_with("error[1109]: Expression expected."));
    assert!(
        !stderr(&output).contains("Checking project"),
        "quiet suppresses progress: {}",
        stderr(&output)
    );
}

/// A warning uses the same block shape and the warning severity label; the
/// reported column is unambiguous without colour.
#[test]
#[cfg(unix)]
fn a_warning_renders_its_own_block() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/ets/pages/Index.ets",
        "@Component\n@Observed\nstruct Index {\n  build() {\n  }\n}\n",
    );
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert!(report.starts_with("warning["), "{report}");
    assert!(report.contains("invalid decorator"), "{report}");
    assert!(
        report.contains("--> entry/src/main/ets/pages/Index.ets:2:1"),
        "{report}"
    );
    assert!(report.contains("2 | @Observed"), "{report}");
    assert!(report.contains("  | ^^^^^^^^^"), "{report}");
    assert!(!report.contains('\u{1b}'));
}

#[cfg(unix)]
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        if chars.next() != Some('[') {
            continue;
        }
        for next in chars.by_ref() {
            if next.is_ascii_alphabetic() {
                break;
            }
        }
    }
    out
}

/// **: the closed-file check carries the shared TS 2304 report.**
/// This is the `hapx check` half of the didOpen/didChange parity tests in
/// `crates/arkts/lsp/tests/analysis/unresolved_names.rs`: the report appears
/// with the reference message, a change repairs it, and a further change
/// re-introduces it. The `🚧` prefix keeps the UTF-16 column distinct from the
/// byte offset, so the assertion cannot pass on a byte column by accident.
#[test]
fn a_closed_file_2304_report_appears_is_repaired_and_reintroduced() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();
    let broken = "export const banner = \"\u{1F6A7}\" + missingOperand;\n";
    let fixed = "export const banner = \"\u{1F6A7}\" + 1;\n";
    let page = "entry/src/main/ets/pages/Index.ets";
    fixture.write(page, broken);

    let run = || {
        fixture.run([
            "--color",
            "never",
            "check",
            "--json",
            "--sdk-root",
            sdk.to_str().unwrap(),
        ])
    };

    let output = run();
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(
        document["policy"]["strategyRevision"], CHECK_STRATEGY_REVISION,
        "the document stamps the shared pipeline revision"
    );
    assert!(
        document["policy"]["strategyRevision"]
            .as_str()
            .unwrap()
            .contains("unresolved-names"),
        "the revision names the rule this pipeline now carries: {document}"
    );
    let found = document["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|diagnostic| diagnostic["code"].as_u64() == Some(2304))
        .collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "one 2304 report per site: {document}");
    let diagnostic = found[0];
    assert_eq!(
        diagnostic["message"], "Cannot find name 'missingOperand'.",
        "the reference message"
    );
    assert_eq!(diagnostic["line"], 1);
    let byte_offset = broken.find("missingOperand").unwrap();
    assert_eq!(
        diagnostic["offset"], byte_offset,
        "the offset is the byte anchor"
    );
    let utf16_column = broken[..byte_offset]
        .chars()
        .map(char::len_utf16)
        .sum::<usize>()
        + 1;
    assert_eq!(
        diagnostic["column"], utf16_column,
        "the column is one-based UTF-16, not the byte column"
    );
    assert_ne!(
        utf16_column,
        byte_offset + 1,
        "the astral prefix keeps the UTF-16 and byte columns apart"
    );

    // Repair: the closed file is re-read and the report disappears.
    fixture.write(page, fixed);
    let output = run();
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert!(
        document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .all(|diagnostic| diagnostic["code"].as_u64() != Some(2304)),
        "the repaired file carries no 2304: {document}"
    );
    assert_eq!(document["outcome"], "success");

    // Re-introduce: the same report comes back at the same anchor.
    fixture.write(page, broken);
    let output = run();
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let document = json(&output);
    let found = document["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|diagnostic| diagnostic["code"].as_u64() == Some(2304))
        .collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "re-introduced exactly once: {document}");
    assert_eq!(found[0]["message"], "Cannot find name 'missingOperand'.");
    assert_eq!(found[0]["column"], utf16_column);
}

/// **Contract.** Two pages that call ArkUI structs (a same-file
/// component from `build`, and a component imported from the other page) are
/// legal component construction: the closed-file check exits `0` and reports no
/// 2348. Before the fix the same-file call produced
/// `Value of type 'typeof InlineCard' is not callable`.
#[test]
fn arkui_struct_component_calls_between_pages_are_not_2348() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();
    fixture.write(
        "entry/src/main/ets/pages/DetailPage.ets",
        "import { InlineCard } from './Index';\n\
         @Component\n\
         export struct DetailPage {\n\
           build() {\n\
             Column() {\n\
               InlineCard()\n\
             }\n\
           }\n\
         }\n",
    );
    fixture.write(
        "entry/src/main/ets/pages/Index.ets",
        "import { DetailPage } from './DetailPage';\n\
         @Component\n\
         export struct InlineCard {\n\
           build() {\n\
             Text('card')\n\
           }\n\
         }\n\
         @Entry\n\
         @Component\n\
         struct Index {\n\
           build() {\n\
             Column() {\n\
               InlineCard()\n\
               DetailPage()\n\
             }\n\
           }\n\
         }\n",
    );

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--json",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "success");
    assert_eq!(document["completeness"]["complete"], true);
    let diagnostics = document["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic["code"].as_u64() != Some(2348)),
        "legal ArkUI struct calls carry no 2348: {document}"
    );
    assert!(diagnostics.is_empty(), "{document}");
}

/// **Contract.** The struct exception never relaxes the
/// real class-value rule: a page that calls `class Plain {}` still exits `1`
/// with exactly one 2348, even while a struct call beside it stays silent.
#[test]
fn a_real_class_value_call_in_a_page_still_reports_2348() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();
    fixture.write(
        "entry/src/main/ets/pages/Index.ets",
        "@Component\n\
         struct InlineCard {\n\
           build() {\n\
             Text('card')\n\
           }\n\
         }\n\
         class Plain {}\n\
         @Entry\n\
         @Component\n\
         struct Index {\n\
           build() {\n\
             Column() {\n\
               InlineCard()\n\
             }\n\
           }\n\
         }\n\
         Plain();\n",
    );

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--json",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "failed");
    let found = document["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|diagnostic| diagnostic["code"].as_u64() == Some(2348))
        .collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "exactly the class value: {document}");
    assert_eq!(
        found[0]["message"],
        "Value of type 'typeof Plain' is not callable. Did you mean to include 'new'?"
    );
}

#[test]
#[cfg(unix)]
fn a_registered_toolchain_sdk_is_read_without_any_executable() {
    let fixture = Fixture::new();
    fixture.write_toolchain(true);

    let output = fixture.run(["--color", "never", "check", "--json"]);

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["context"]["sdk"]["status"], "resolved");
    assert_eq!(
        document["context"]["sdk"]["toolchain"]["name"],
        "api-6.0.0.1-ide-1.0"
    );
    assert!(
        fixture.process_log_lines().is_empty(),
        "reading the SDK ran an external tool: {:?}",
        fixture.process_log_lines()
    );
}

#[test]
#[cfg(unix)]
fn a_registered_toolchain_without_an_sdk_is_incomplete_and_keeps_diagnostics() {
    let fixture = Fixture::new();
    fixture.break_source();
    fixture.write_toolchain(false);

    let output = fixture.run(["--color", "never", "check"]);

    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("entry/src/main/ets/pages/Index.ets:1:"),
        "an incomplete run keeps the diagnostics it produced: {}",
        stdout(&output)
    );
    let errors = stderr(&output);
    assert!(errors.contains("SDK is missing"), "{errors}");
    assert!(
        errors.contains("SDK-dependent rules did not run"),
        "{errors}"
    );
    assert!(
        fixture.process_log_lines().is_empty(),
        "check ran an external tool: {:?}",
        fixture.process_log_lines()
    );
}

#[test]
#[cfg(unix)]
fn a_missing_sdk_cannot_be_turned_into_success_by_fail_on_none() {
    let fixture = Fixture::new();
    fixture.break_source();
    fixture.write_toolchain(false);

    for policy in ["error", "warning", "none"] {
        let output = fixture.run(["--color", "never", "check", "--fail-on", policy]);
        assert_eq!(
            output.status.code(),
            Some(3),
            "--fail-on {policy} must not turn an incomplete run into success\n{}",
            stderr(&output)
        );
    }
}

#[test]
#[cfg(unix)]
fn a_missing_sdk_root_directory_is_missing_not_a_panic_and_keeps_diagnostics() {
    let fixture = Fixture::new();
    fixture.break_source();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--json",
        "--sdk-root",
        "/nonexistent/hapx-check-sdk",
    ]);

    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["context"]["sdk"]["status"], "missing");
    assert_eq!(document["completeness"]["complete"], false);
    assert_eq!(document["outcome"], "incomplete");
    assert!(
        !document["diagnostics"].as_array().unwrap().is_empty(),
        "the syntax diagnostic survives the missing SDK: {document}"
    );
}

#[test]
fn a_missing_compatible_sdk_is_an_error_and_recovers_when_restored() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();
    let missing = BUILD_PROFILE.replace(", \"compatibleSdkVersion\": \"5.0.0(12)\"", "");
    fixture.write("build-profile.json5", &missing);
    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert!(
        document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| {
                diagnostic["path"] == "build-profile.json5"
                    && diagnostic["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("compatible-sdk-version-required"))
            }),
        "{document}"
    );
    fixture.write("build-profile.json5", BUILD_PROFILE);
    let repaired = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);
    assert_eq!(repaired.status.code(), Some(0), "{}", stderr(&repaired));
}

#[test]
fn the_json_document_is_hapx_check_3_without_compile_or_preparation() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["schema"], "hapx-check/3");
    assert_eq!(document["backend"], "arkts-native");
    assert_eq!(document["policy"]["failOn"], "error");
    assert_eq!(document["policy"]["analysisProfile"], "full");
    assert_eq!(document["context"]["product"], "default");
    assert_eq!(document["context"]["buildMode"], "debug");
    assert_eq!(
        document["context"]["modules"],
        serde_json::json!(["entry", "shared"])
    );
    assert_eq!(document["context"]["sdk"]["status"], "resolved");
    assert_eq!(document["coverage"]["apiGate"], "applied");
    assert_eq!(document["coverage"]["targets"], 2);
    assert_eq!(
        document["coverage"]["analysisModules"],
        serde_json::json!(["entry", "shared"]),
        "the selected modules are the analysed scope"
    );
    assert!(
        document["coverage"]["stages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stage| stage["name"] == "arkui"),
        "{document}"
    );
    assert_eq!(document["completeness"]["complete"], true);
    assert_eq!(document["outcome"], "success");
    assert!(
        document.get("compile").is_none() && document.get("preparation").is_none(),
        "hapx-check/3 must not carry the removed compile/preparation facts: {document}"
    );
    assert!(
        !document["unsupported"].as_array().unwrap().is_empty(),
        "the document states what the check does not prove: {document}"
    );
}

#[test]
fn jq_filters_the_same_json_document() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();
    let sdk = sdk.to_str().unwrap();

    let output = fixture.run(["check", "--jq", ".context.sdk.status", "--sdk-root", sdk]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output).trim(), "resolved");

    let output = fixture.run(["check", "--jq", ".outcome", "--sdk-root", sdk]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output).trim(), "success");
}

#[test]
fn short_and_sarif_agree_with_the_exit_code() {
    let fixture = Fixture::new();
    fixture.break_source();
    let sdk = fixture.sdk();
    let sdk = sdk.to_str().unwrap();

    let short = fixture.run(["check", "--short", "--sdk-root", sdk]);
    assert_eq!(short.status.code(), Some(1), "stderr: {}", stderr(&short));
    assert!(
        stdout(&short).starts_with("entry/src/main/ets/pages/Index.ets:1:"),
        "short prints locations only: {}",
        stdout(&short)
    );

    let sarif = fixture.run(["check", "--sarif", "--sdk-root", sdk]);
    assert_eq!(sarif.status.code(), Some(1), "stderr: {}", stderr(&sarif));
    let document = json(&sarif);
    assert_eq!(document["version"], "2.1.0");
    assert_eq!(document["runs"][0]["properties"]["schema"], "hapx-check/3");
    assert_eq!(
        document["runs"][0]["invocations"][0]["executionSuccessful"],
        false
    );
    assert!(
        !document["runs"][0]["results"]
            .as_array()
            .unwrap()
            .is_empty(),
        "the SARIF log carries the diagnostic"
    );
}

#[test]
fn an_incomplete_run_is_unsuccessful_sarif_with_a_reason_notification() {
    let fixture = Fixture::new();
    fixture.write_toolchain(false);

    let output = fixture.run(["check", "--sarif"]);
    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(
        document["runs"][0]["invocations"][0]["executionSuccessful"],
        false
    );
    let notifications = document["runs"][0]["invocations"][0]["toolExecutionNotifications"]
        .as_array()
        .unwrap();
    assert!(
        notifications
            .iter()
            .any(|notification| notification["message"]["text"]
                .as_str()
                .unwrap()
                .contains("incomplete")),
        "the incomplete reason is a SARIF notification: {document}"
    );
}

#[test]
fn selection_matches_the_shared_build_selection_and_rejects_invalid_input() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();
    let sdk = sdk.to_str().unwrap();

    let output = fixture.run([
        "check",
        "--json",
        "--product",
        "tablet",
        "--modules",
        "entry@tablet",
        "--build-mode",
        "release",
        "--sdk-root",
        sdk,
    ]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["context"]["product"], "tablet");
    assert_eq!(document["context"]["buildMode"], "release");
    assert_eq!(
        document["context"]["modules"],
        serde_json::json!(["entry@tablet"])
    );

    let output = fixture.run(["check", "--json", "--sdk-root", sdk]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(
        document["context"]["modules"],
        serde_json::json!(["entry", "shared"]),
        "the implicit selection is the product's effective module set"
    );

    let output = fixture.run(["check", "--product", "missing", "--sdk-root", sdk]);
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("product 'missing' was not found"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_module_subdirectory_infers_the_module_like_build() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();
    let nested = fixture.project().join("entry/src/main");

    let output = fixture.run_in(
        &nested,
        ["check", "--json", "--sdk-root", sdk.to_str().unwrap()],
    );

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(
        document["context"]["modules"],
        serde_json::json!(["entry"]),
        "the working directory selects its module"
    );
}

#[test]
fn verbose_describes_the_in_process_plan_without_analysis_knobs() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "check",
        "--verbose",
        "--max-parallel",
        "100000",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let details = stderr(&output);
    assert!(details.contains("backend arkts-native"), "{details}");
    assert!(details.contains("starts no external process"), "{details}");
    assert!(details.contains("analysis parallelism 64"), "{details}");
    assert!(!details.contains("parallelism 100000"), "{details}");
    for removed in ["max-files", "max-dirs", "profile syntax"] {
        assert!(!details.contains(removed), "{details}");
    }
    assert!(
        fixture.process_log_lines().is_empty(),
        "check ran an external tool: {:?}",
        fixture.process_log_lines()
    );
}

#[test]
#[cfg(unix)]
fn check_rejects_the_registry_flag_it_cannot_honour() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--registry",
        "https://registry.example/ohpm/",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(output.stdout.is_empty(), "stdout: {}", stdout(&output));
    let errors = stderr(&output);
    assert!(errors.contains("--registry"), "{errors}");
    assert!(errors.contains("installs nothing"), "{errors}");
    assert!(
        fixture.process_log_lines().is_empty(),
        "a rejected flag must not run a tool: {:?}",
        fixture.process_log_lines()
    );
}

#[test]
#[cfg(unix)]
fn an_unreadable_source_directory_is_incomplete_and_keeps_the_diagnostics_it_has() {
    let fixture = Fixture::new();
    fixture.break_source();
    fixture.write("entry/src/main/ets/secret/Index.ets", BROKEN_SOURCE);
    let secret = fixture.make_unreadable("entry/src/main/ets/secret");
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--json",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "incomplete");
    assert_eq!(document["completeness"]["complete"], false);
    assert!(
        document["coverage"]["inputFailures"].as_u64().unwrap() >= 1,
        "the unreadable directory is an input read failure: {document}"
    );
    assert!(
        !document["diagnostics"].as_array().unwrap().is_empty(),
        "the diagnostics from the readable sources are kept: {document}"
    );
    assert!(
        stderr(&output).contains("input read(s) failed"),
        "the incomplete reason names the read failure: {}",
        stderr(&output)
    );

    let none = fixture.run([
        "--color",
        "never",
        "check",
        "--fail-on",
        "none",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(
        none.status.code(),
        Some(3),
        "--fail-on none cannot make an incomplete run success: {}",
        stderr(&none)
    );
    drop(secret);
}

#[test]
#[cfg(unix)]
fn an_unreadable_oh_modules_declaration_is_incomplete_under_fail_on_none() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/oh-package.json5",
        "{ name: 'entry', version: '1.0.0', dependencies: { badpkg: '1.0.0' } }",
    );
    fixture.write_bytes(
        "entry/oh_modules/badpkg/index.d.ets",
        &[0xff, 0xfe, 0x80, 0x00],
    );
    fixture.write(
        "entry/src/main/ets/pages/Index.ets",
        "import 'badpkg';\n@Entry\n@Component\nstruct Index {\n  build() {\n  }\n}\n",
    );
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--fail-on",
        "none",
        "--json",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "incomplete");
    assert_eq!(document["completeness"]["complete"], false);
    assert!(
        document["coverage"]["inputFailures"].as_u64().unwrap() >= 1,
        "the invalid UTF-8 declaration is an input read failure: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_required_manifest_that_cannot_be_parsed_is_incomplete_and_names_the_file() {
    let fixture = Fixture::new();
    fixture.break_source();
    fixture.break_required_manifest();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--json",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "incomplete");
    assert_eq!(document["completeness"]["complete"], false);
    assert!(
        !document["diagnostics"].as_array().unwrap().is_empty(),
        "the ArkTS diagnostics are still reported: {document}"
    );
    assert!(
        document["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue.as_str().unwrap().contains("module.json5")),
        "the document names the broken input: {document}"
    );
    let errors = stderr(&output);
    assert!(errors.contains("module.json5"), "{errors}");
    assert!(errors.contains("required project input"), "{errors}");
    assert!(
        errors.contains("project model is incomplete"),
        "the incomplete reason is explicit: {errors}"
    );
}

#[test]
#[cfg(unix)]
fn another_products_exclusive_error_is_excluded_and_returns_when_selected() {
    let fixture = Fixture::new();
    fixture.break_tablet_only();
    let sdk = fixture.sdk();

    let clean = fixture.run([
        "--color",
        "never",
        "check",
        "--json",
        "--product",
        "default",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(clean.status.code(), Some(0), "stderr: {}", stderr(&clean));
    let document = json(&clean);
    assert_eq!(
        document["context"]["modules"],
        serde_json::json!(["entry", "shared"]),
        "the selected product's effective module set is reported"
    );
    assert_eq!(document["coverage"]["targets"], 2);
    assert_eq!(
        document["coverage"]["analysisModules"],
        serde_json::json!(["entry", "shared"])
    );
    assert!(
        !document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"]
                .as_str()
                .unwrap()
                .starts_with("tablet_only/")),
        "the unselected product's exclusive source is not analysed: {document}"
    );

    let selected = fixture.run([
        "--color",
        "never",
        "check",
        "--json",
        "--product",
        "tablet",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(
        selected.status.code(),
        Some(1),
        "stderr: {}",
        stderr(&selected)
    );
    let document = json(&selected);
    assert_eq!(
        document["context"]["modules"],
        serde_json::json!(["entry", "shared", "tablet_only"])
    );
    assert_eq!(document["coverage"]["targets"], 3);
    assert!(
        document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"]
                .as_str()
                .unwrap()
                .starts_with("tablet_only/")),
        "the selected product's exclusive error is analysed: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_broken_build_profile_stops_in_the_plan_phase_and_names_the_input() {
    let fixture = Fixture::new();
    fixture.write("build-profile.json5", "{ modules: [");
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--json",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(output.stdout.is_empty(), "stdout: {}", stdout(&output));
    let errors = stderr(&output);
    assert!(errors.contains("build-profile.json5"), "{errors}");
    assert!(
        fixture.process_log_lines().is_empty(),
        "a plan failure must not run a tool: {:?}",
        fixture.process_log_lines()
    );
}

#[test]
#[cfg(unix)]
fn a_broken_module_package_manifest_is_incomplete() {
    let fixture = Fixture::new();
    fixture.break_source();
    fixture.write("entry/oh-package.json5", "{ name: ");
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--json",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "incomplete");
    assert_eq!(document["completeness"]["complete"], false);
    let errors = stderr(&output);
    assert!(errors.contains("oh-package.json5"), "{errors}");
    assert!(errors.contains("required project input"), "{errors}");
}

#[test]
#[cfg(unix)]
fn a_broken_root_package_stops_in_the_plan_phase_and_names_the_input() {
    let fixture = Fixture::new();
    fixture.write("oh-package.json5", "{ name: ");
    let sdk = fixture.sdk();

    for explicit in [false, true] {
        let mut args = vec![
            "--color",
            "never",
            "check",
            "--json",
            "--sdk-root",
            sdk.to_str().unwrap(),
        ];
        let project = fixture.project();
        let project_text = project.to_string_lossy().into_owned();
        let cwd = if explicit {
            args.extend(["--project-path", project_text.as_str()]);
            fixture.root_path().to_path_buf()
        } else {
            project
        };
        let output = fixture.run_in(&cwd, args);

        assert_eq!(
            output.status.code(),
            Some(2),
            "explicit={explicit} stderr: {}",
            stderr(&output)
        );
        assert!(output.stdout.is_empty(), "stdout: {}", stdout(&output));
        let errors = stderr(&output);
        assert!(errors.contains("root oh-package.json5"), "{errors}");
        assert!(errors.contains("could not be parsed"), "{errors}");
    }
    assert!(
        fixture.process_log_lines().is_empty(),
        "a plan failure must not run a tool: {:?}",
        fixture.process_log_lines()
    );
}

#[test]
#[cfg(unix)]
fn a_missing_root_package_is_allowed_and_the_run_is_clean() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.project().join("oh-package.json5")).unwrap();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--json",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "success");
    assert_eq!(document["completeness"]["complete"], true);
}

#[test]
#[cfg(unix)]
fn an_unreadable_root_package_stops_in_the_plan_phase_with_exit_two() {
    let fixture = Fixture::new();
    let guard = fixture.make_unreadable("oh-package.json5");
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--json",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(output.stdout.is_empty(), "stdout: {}", stdout(&output));
    let errors = stderr(&output);
    assert!(errors.contains("root oh-package.json5"), "{errors}");
    assert!(errors.contains("could not be read"), "{errors}");
    drop(guard);
}

#[test]
#[cfg(unix)]
fn a_config_syntax_error_is_a_diagnostic_in_every_rendering() {
    let fixture = Fixture::new();
    fixture.write("entry/build-profile.json5", "{ modules: [");
    let sdk = fixture.sdk();
    let sdk_text = sdk.to_str().unwrap();

    let human = fixture.run(["--color", "never", "check", "--sdk-root", sdk_text]);
    assert_eq!(human.status.code(), Some(1), "{}", stderr(&human));
    let report = stdout(&human);
    assert!(
        report.contains("entry/build-profile.json5:1:"),
        "the module build-profile is anchored: {report}"
    );
    assert!(
        report.contains("[config.json5-"),
        "the config rule id is rendered: {report}"
    );
    assert!(
        report.contains("1 | { modules: ["),
        "the configuration block carries its check-time source: {report}"
    );
    assert!(
        report.contains('^'),
        "the config range is underlined: {report}"
    );
    assert!(
        !report.contains("source excerpt unavailable"),
        "the configuration excerpt is captured: {report}"
    );

    let short = fixture.run(["check", "--short", "--sdk-root", sdk_text]);
    assert_eq!(short.status.code(), Some(1));
    assert!(
        stdout(&short).starts_with("entry/build-profile.json5:1:"),
        "{}",
        stdout(&short)
    );

    let json_output = fixture.run(["check", "--json", "--sdk-root", sdk_text]);
    assert_eq!(json_output.status.code(), Some(1));
    let document = json(&json_output);
    assert_eq!(document["schema"], "hapx-check/3");
    let diagnostic = &document["diagnostics"][0];
    assert_eq!(diagnostic["path"], "entry/build-profile.json5");
    assert_eq!(diagnostic["source"], "json5");
    assert!(
        diagnostic["rule"]
            .as_str()
            .unwrap()
            .starts_with("config.json5-"),
        "{document}"
    );
    assert!(
        diagnostic.get("code").is_none(),
        "config codes are strings, not fake numeric codes: {document}"
    );
    assert!(
        document["coverage"]["config"]["files"].as_u64().unwrap() >= 1,
        "{document}"
    );
    assert_eq!(
        document["coverage"]["config"]["schema"], false,
        "an explicit --sdk-root has no toolchain schema registry: {document}"
    );

    let sarif_output = fixture.run(["check", "--sarif", "--sdk-root", sdk_text]);
    assert_eq!(sarif_output.status.code(), Some(1));
    let sarif = json(&sarif_output);
    let result = &sarif["runs"][0]["results"][0];
    assert!(
        result["ruleId"]
            .as_str()
            .unwrap()
            .starts_with("config.json5-"),
        "{sarif}"
    );
    assert_eq!(result["level"], "error");

    let jq = fixture.run([
        "check",
        "--jq",
        ".diagnostics[0].rule",
        "--sdk-root",
        sdk_text,
    ]);
    assert_eq!(jq.status.code(), Some(1));
    assert!(stdout(&jq).trim().starts_with("config.json5-"));

    let none = fixture.run([
        "check",
        "--fail-on",
        "none",
        "--json",
        "--sdk-root",
        sdk_text,
    ]);
    assert_eq!(none.status.code(), Some(0), "{}", stderr(&none));
    let document = json(&none);
    assert_eq!(document["outcome"], "success");
    assert!(
        !document["diagnostics"].as_array().unwrap().is_empty(),
        "--fail-on none keeps the config diagnostic: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_missing_config_path_target_is_a_diagnostic() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/module.json5",
        "{ module: { name: 'entry', type: 'entry', srcEntry: './ets/missing.ets' } }",
    );
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["diagnostics"][0]["source"], "path");
    assert_eq!(document["diagnostics"][0]["rule"], "config.path-missing");
    assert_eq!(
        document["diagnostics"][0]["path"],
        "entry/src/main/module.json5"
    );
}

#[test]
#[cfg(unix)]
fn an_unreadable_required_config_is_incomplete_and_not_double_reported() {
    let fixture = Fixture::new();
    fixture.break_source();
    fixture.write(
        "entry/src/main/module.json5",
        "{ module: { name: 'entry', type: 'entry' } }",
    );
    let guard = fixture.make_unreadable("entry/src/main/module.json5");
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "incomplete");
    assert_eq!(document["completeness"]["complete"], false);
    assert!(
        !document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"]
                == "entry/src/main/resources/base/element/string.json"),
        "the unreadable required input is not re-emitted as a diagnostic: {document}"
    );
    assert!(
        document["coverage"]["config"]["files"].as_u64().unwrap() >= 1,
        "the other descriptors still ran: {document}"
    );
    drop(guard);
}

#[test]
#[cfg(unix)]
fn root_tool_configuration_documents_are_diagnosed() {
    let fixture = Fixture::new();
    fixture.write("hvigor/hvigor-config.json5", "{");
    fixture.write("code-linter.json5", "{");
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    let diagnostics = document["diagnostics"].as_array().unwrap();
    for path in ["hvigor/hvigor-config.json5", "code-linter.json5"] {
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic["path"] == path && diagnostic["source"] == "json5"
            }),
            "the {path} descriptor is diagnosed: {document}"
        );
    }
}

#[test]
#[cfg(unix)]
fn missing_optional_descriptors_warn_without_failing() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "success");
    assert_eq!(document["completeness"]["complete"], true);
    assert_eq!(
        document["coverage"]["config"]["files"], 7,
        "only the selected scope's descriptors are counted (3 root + 2 module manifests + 2 module packages): {document}"
    );
    assert_eq!(document["issues"], serde_json::json!([]));
    let errors = stderr(&output);
    for path in [
        "entry/build-profile.json5",
        "hvigor/hvigor-config.json5",
        "code-linter.json5",
    ] {
        assert!(
            errors.contains(&format!("missing optional file {path}")),
            "the absent optional descriptor is reported: {errors}"
        );
    }
}

#[test]
fn human_project_warnings_use_the_diagnostic_heading() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();
    let path = "entry/oh_modules/.ohpm/lock.json5";
    fs::remove_file(fixture.project().join(path)).unwrap();

    let output = fixture.run([
        "check",
        "--color",
        "never",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    let errors = stderr(&output);

    assert_eq!(output.status.code(), Some(0), "{errors}");
    assert!(
        errors
            .lines()
            .any(|line| line == format!("warning: missing optional file {path}")),
        "{errors}"
    );
}

#[test]
#[cfg(unix)]
fn a_broken_resource_element_is_a_configuration_diagnostic() {
    let fixture = Fixture::new();
    fixture.write("entry/src/main/resources/base/element/string.json", "{");
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert!(
        document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"]
                == "entry/src/main/resources/base/element/string.json"
                && diagnostic["source"] == "json5"),
        "the element JSON5 error is diagnosed: {document}"
    );
    assert!(
        document["coverage"]["config"]["files"].as_u64().unwrap() >= 1,
        "resource config documents count toward coverage: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_main_pages_entry_without_a_source_file_is_diagnosed() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/resources/base/profile/main_pages.json",
        r#"{ "src": ["pages/Missing"] }"#,
    );
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert!(
        document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"]
                == "entry/src/main/resources/base/profile/main_pages.json"
                && diagnostic["rule"] == "config.main-pages-missing"),
        "the missing page is named: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_missing_main_pages_profile_warns_without_failing() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/resources/base/element/string.json",
        r#"{ "string": [{ "name": "ok", "value": "ok" }] }"#,
    );
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "success");
    assert!(
        stderr(&output).contains(
            "missing optional file entry/src/main/resources/base/profile/main_pages.json"
        ),
        "{}",
        stderr(&output)
    );
    assert!(
        document["coverage"]["config"]["files"].as_u64().unwrap() >= 1,
        "the element resource is covered: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_missing_resource_reference_is_a_diagnostic() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/resources/base/element/string.json",
        r#"{ "string": [{ "name": "ok", "value": "$string:missing" }] }"#,
    );
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert!(
        document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"]
                == "entry/src/main/resources/base/element/string.json"
                && diagnostic["source"] == "resource"
                && diagnostic["rule"].as_str().unwrap().starts_with("config.")),
        "the missing media reference is diagnosed: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_duplicate_resource_name_is_a_diagnostic() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/resources/base/element/string.json",
        r#"{ "string": [{ "name": "dup", "value": "a" }, { "name": "dup", "value": "b" }] }"#,
    );
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert!(
        document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"]
                == "entry/src/main/resources/base/element/string.json"
                && diagnostic["rule"] == "config.resource-duplicate"),
        "the duplicate declaration is diagnosed: {document}"
    );
}

#[test]
#[cfg(unix)]
fn invalid_profile_payload_and_backup_documents_are_diagnosed() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/resources/base/profile/backup_config.json",
        "{",
    );
    fixture.write(
        "entry/src/main/resources/base/profile/custom_payload.json",
        "{",
    );
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    for path in [
        "entry/src/main/resources/base/profile/backup_config.json",
        "entry/src/main/resources/base/profile/custom_payload.json",
    ] {
        assert!(
            document["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| diagnostic["path"] == path && diagnostic["source"] == "json5"),
            "the profile document is diagnosed: {document}"
        );
    }
}

#[test]
#[cfg(unix)]
fn a_placeholder_signing_config_without_a_signing_section_is_clean() {
    let fixture = Fixture::new();
    fixture.write(
        "build-profile.json5",
        r#"{ app: { products: [{ name: 'default', signingConfig: 'default', compileSdkVersion: '5.0.0(12)', compatibleSdkVersion: '5.0.0(12)' }], buildModeSet: [{ name: 'debug' }] }, modules: [{ name: 'entry', srcPath: './entry', targets: [{ name: 'default' }] }, { name: 'shared', srcPath: './shared', targets: [{ name: 'default' }] }, { name: 'tablet_only', srcPath: './tablet_only', targets: [{ name: 'default' }] }] }"#,
    );
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "success");
    assert!(
        !document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["rule"] == "config.project-name-unknown"),
        "a debug project without a signing section is not a signing error: {document}"
    );
}

#[test]
#[cfg(unix)]
fn an_unknown_signing_config_in_a_populated_section_is_a_diagnostic() {
    let fixture = Fixture::new();
    fixture.write(
        "build-profile.json5",
        r#"{ app: { signingConfigs: [{ name: 'release' }], products: [{ name: 'default', signingConfig: 'missing' }], buildModeSet: [{ name: 'debug' }] }, modules: [{ name: 'entry', srcPath: './entry', targets: [{ name: 'default' }] }, { name: 'shared', srcPath: './shared', targets: [{ name: 'default' }] }, { name: 'tablet_only', srcPath: './tablet_only', targets: [{ name: 'default' }] }] }"#,
    );
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert!(
        document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |diagnostic| diagnostic["rule"] == "config.project-name-unknown"
                    && diagnostic["path"] == "build-profile.json5"
            ),
        "a dangling signing reference in a populated section is still reported: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_cross_file_duplicate_is_reported_only_on_the_duplicating_file() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/resources/base/element/string.json",
        r#"{ "string": [{ "name": "dup", "value": "a" }] }"#,
    );
    fixture.write(
        "entry/src/main/resources/base/element/string_extra.json",
        r#"{ "string": [{ "name": "dup", "value": "b" }] }"#,
    );
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    let paths: Vec<&str> = document["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|diagnostic| diagnostic["rule"] == "config.resource-duplicate")
        .filter_map(|diagnostic| diagnostic["path"].as_str())
        .collect();
    assert_eq!(
        paths,
        vec!["entry/src/main/resources/base/element/string_extra.json"],
        "only the file that introduces the duplicate reports it: {document}"
    );
}

// ------------------------------- streaming diagnostics

/// The default human run streams a completed file's block to stdout and the
/// final rendering does not print it again. stderr keeps progress and the
/// failure summary; it carries no block.
#[test]
#[cfg(unix)]
fn human_output_streams_to_stdout_without_a_flag_and_never_repeats() {
    let fixture = Fixture::new();
    fixture.break_source();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));

    let report = stdout(&output);
    assert_eq!(
        report
            .matches("--> entry/src/main/ets/pages/Index.ets:1:24")
            .count(),
        1,
        "the streamed block appears exactly once: {report}"
    );
    assert!(
        report.contains("error[1109]: Expression expected."),
        "{report}"
    );
    assert!(
        report.contains("1 | const broken: number = ;"),
        "the block carries the check-time excerpt: {report}"
    );
    assert!(
        report.contains('^'),
        "the block underlines the range: {report}"
    );

    let errors = stderr(&output);
    assert!(
        !errors.contains("--> entry/src/main/ets/pages/Index.ets"),
        "the block is stdout's, not a stderr preview: {errors}"
    );
    assert!(
        errors.contains("1 diagnostic(s) at or above --fail-on error"),
        "the failure summary stays on stderr: {errors}"
    );
    assert!(
        fixture.process_log_lines().is_empty(),
        "check ran an external tool: {:?}",
        fixture.process_log_lines()
    );
}

/// The stream is really live: the first block reaches the child's stdout while
/// the run is still checking the second target. Both targets are large so the
/// second one cannot finish before the first block is read; `--max-parallel 1`
/// keeps one target in flight.
#[test]
#[cfg(unix)]
fn a_streamed_block_is_written_before_the_run_finishes() {
    let fixture = Fixture::new();
    let large = |name: &str| {
        let mut source = String::from(BROKEN_SOURCE);
        for index in 0..60_000 {
            source.push_str(&format!("const {name}{index} = 1;\n"));
        }
        source
    };
    fixture.write("entry/src/main/ets/pages/Index.ets", &large("entry"));
    fixture.write("shared/src/main/ets/pages/Index.ets", &large("shared"));
    let sdk = fixture.sdk();

    let mut child = fixture
        .command_in(
            &fixture.project(),
            [
                "--color",
                "never",
                "check",
                "--max-parallel",
                "1",
                "--sdk-root",
                sdk.to_str().unwrap(),
            ],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("hapx should start");
    let stdout = child.stdout.take().expect("stdout is piped");
    let (sender, receiver) = channel();
    let reader = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if sender.send(line.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // Read until the first streamed block's anchor arrives. A collect-at-end
    // implementation delivers it only when the run exits, which is exactly the
    // case the liveness window below rejects.
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut seen_anchor = false;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match receiver.recv_timeout(remaining) {
            Ok(line) => {
                if line.contains("--> ") {
                    seen_anchor = true;
                    break;
                }
            }
            Err(_) => break,
        }
    }
    assert!(
        seen_anchor,
        "the first completed file's block reaches stdout while the run is live"
    );
    // The load-bearing assertion: the second target's block must not be
    // available in the next second. Streaming writes it only when that group
    // finishes (seconds later, because the groups run one at a time under
    // `--max-parallel 1`); a collect-at-end implementation writes both blocks
    // back-to-back, so its second anchor arrives immediately. The child-alive
    // check below is supplementary: a collect-at-end run exits right after the
    // write, so that check alone is a teardown race.
    let window = Instant::now() + Duration::from_secs(1);
    let mut second_anchor = false;
    while let Some(remaining) = window.checked_duration_since(Instant::now()) {
        match receiver.recv_timeout(remaining) {
            Ok(line) => {
                if line.contains("--> ") {
                    second_anchor = true;
                    break;
                }
            }
            Err(_) => break,
        }
    }
    assert!(
        !second_anchor,
        "the second target's block arrived in the liveness window: output was collected at the end instead of streamed while checking"
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "the block was written before the run finished, not collected at the end"
    );

    // The second target is still being checked; the early read has proven the
    // liveness property, so stop the run instead of paying for it.
    drop(receiver);
    child.kill().expect("the child stops");
    child.wait().expect("the child is reaped");
    reader.join().expect("the stdout reader exits");
}

/// `--stream-diagnostics` stays a usage error for the formats that have no
/// human blocks, and for `--watch`.
#[test]
fn stream_diagnostics_stays_a_usage_error_for_machine_formats_and_watch() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk().to_str().unwrap().to_owned();

    for args in [
        vec![
            "check",
            "--json",
            "--stream-diagnostics",
            "--sdk-root",
            &sdk,
        ],
        vec![
            "check",
            "--jq",
            ".outcome",
            "--stream-diagnostics",
            "--sdk-root",
            &sdk,
        ],
        vec![
            "check",
            "--sarif",
            "--stream-diagnostics",
            "--sdk-root",
            &sdk,
        ],
        vec![
            "check",
            "--short",
            "--stream-diagnostics",
            "--sdk-root",
            &sdk,
        ],
        vec![
            "check",
            "--watch",
            "--stream-diagnostics",
            "--sdk-root",
            &sdk,
        ],
    ] {
        let output = fixture.run(args.clone());
        let errors = stderr(&output);
        assert_eq!(
            output.status.code(),
            Some(2),
            "stderr: {errors} for {args:?}"
        );
        assert!(output.stdout.is_empty(), "stdout: {}", stdout(&output));
        assert!(errors.contains("--stream-diagnostics"), "{errors}");
    }
    assert!(fixture.process_log_lines().is_empty());
}

/// `--stream-diagnostics` is a compatibility alias: a human run produces the
/// same bytes with or without it.
#[test]
#[cfg(unix)]
fn stream_diagnostics_is_a_compatibility_alias_for_human_output() {
    let fixture = Fixture::new();
    fixture.break_source();
    let sdk = fixture.sdk();
    let sdk = sdk.to_str().unwrap();

    let default = fixture.run(["--color", "never", "check", "--sdk-root", sdk]);
    let aliased = fixture.run([
        "--color",
        "never",
        "check",
        "--stream-diagnostics",
        "--sdk-root",
        sdk,
    ]);
    assert_eq!(default.status.code(), Some(1));
    assert_eq!(aliased.status.code(), Some(1));
    assert_eq!(stdout(&default), stdout(&aliased));
    assert_eq!(stderr(&default), stderr(&aliased));
}

/// Several completed files stream once each; the final rendering does not
/// repeat their blocks.
#[test]
#[cfg(unix)]
fn every_completed_file_streams_once() {
    let fixture = Fixture::new();
    fixture.break_source();
    fixture.write("shared/src/main/ets/pages/Index.ets", BROKEN_SOURCE);
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert_eq!(
        report.matches("--> ").count(),
        2,
        "one block per broken file: {report}"
    );
    for path in [
        "entry/src/main/ets/pages/Index.ets",
        "shared/src/main/ets/pages/Index.ets",
    ] {
        assert_eq!(
            report.matches(&format!("--> {path}:1:24")).count(),
            1,
            "{path} appears exactly once: {report}"
        );
    }
    let document = json(&fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]));
    assert_eq!(document["diagnostics"].as_array().unwrap().len(), 2);
}

/// One file's streamed blocks and its blocks in the machine document share the
/// report's order, and a clean run streams nothing.
#[test]
#[cfg(unix)]
fn a_streamed_file_keeps_the_report_order_and_a_clean_run_is_silent() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/ets/pages/Index.ets",
        "const second: number = ;\nconst first: number = ;\n",
    );
    let sdk = fixture.sdk();
    let sdk = sdk.to_str().unwrap();

    let output = fixture.run(["--color", "never", "check", "--sdk-root", sdk]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let anchors = |text: &str| -> Vec<String> {
        text.lines()
            .filter_map(|line| line.trim().strip_prefix("--> "))
            .map(str::to_owned)
            .collect()
    };
    let streamed = anchors(&stdout(&output));
    assert_eq!(streamed.len(), 2, "two diagnostics: {streamed:?}");
    assert!(
        streamed[0].ends_with(":1:24"),
        "the earlier offset comes first: {streamed:?}"
    );
    assert!(streamed[1].ends_with(":2:23"), "{streamed:?}");

    let clean = Fixture::new();
    let quiet = clean.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        clean.sdk().to_str().unwrap(),
    ]);
    assert_eq!(quiet.status.code(), Some(0), "stderr: {}", stderr(&quiet));
    assert!(stdout(&quiet).is_empty(), "{}", stdout(&quiet));
}

/// The streamed blocks follow the colour decision of stdout: `always` keeps
/// ANSI, `never` and a redirected stdout are plain.
#[test]
#[cfg(unix)]
fn streamed_blocks_follow_the_stdout_color_policy() {
    let fixture = Fixture::new();
    fixture.break_source();
    let sdk = fixture.sdk();
    let sdk = sdk.to_str().unwrap();

    let always = fixture.run(["--color", "always", "check", "--sdk-root", sdk]);
    assert_eq!(always.status.code(), Some(1), "stderr: {}", stderr(&always));
    assert!(
        stdout(&always).contains("\u{1b}[31m"),
        "the error block is red: {:?}",
        stdout(&always)
    );

    for args in [
        vec!["--color", "never", "check", "--sdk-root", sdk],
        vec!["check", "--sdk-root", sdk],
    ] {
        let plain = fixture.run(args);
        assert_eq!(plain.status.code(), Some(1));
        assert!(
            !stdout(&plain).contains('\u{1b}'),
            "a redirected stdout carries no ANSI: {:?}",
            stdout(&plain)
        );
        assert!(stdout(&plain).contains("error[1109]"));
    }
}

/// A configuration descriptor diagnostic is produced after the analysis, so it
/// is not part of any streamed batch; the final rendering must still print it,
/// exactly once, after the streamed file block.
#[test]
#[cfg(unix)]
fn a_late_configuration_diagnostic_is_printed_once_after_the_stream() {
    let fixture = Fixture::new();
    fixture.break_source();
    fixture.write(
        "entry/src/main/resources/base/element/string.json",
        r#"{ "string": [{ "name": "dup", "value": "a" }, { "name": "dup", "value": "b" }] }"#,
    );
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert_eq!(
        report
            .matches("--> entry/src/main/ets/pages/Index.ets:1:24")
            .count(),
        1,
        "the streamed block is not repeated: {report}"
    );
    assert_eq!(
        report
            .matches("--> entry/src/main/resources/base/element/string.json")
            .count(),
        1,
        "the late configuration diagnostic is printed exactly once: {report}"
    );
    assert!(
        report.find("Index.ets").unwrap() < report.find("string.json").unwrap(),
        "the streamed file came first, the late diagnostic after it: {report}"
    );
}

/// A wide-character source line streams with the caret on the diagnostic's
/// display cell, not its UTF-16 column.
#[test]
#[cfg(unix)]
fn a_streamed_unicode_excerpt_aligns_the_caret_on_display_cells() {
    let fixture = Fixture::new();
    let source = "const 值: number = ;\n";
    fixture.write("entry/src/main/ets/pages/Index.ets", source);
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert!(report.contains(source.trim_end()), "{report}");
    let prefix = &source[..source.find(';').unwrap()];
    let cells: usize = prefix
        .chars()
        .map(|character| if (character as u32) > 0x2e80 { 2 } else { 1 })
        .sum();
    assert!(
        report.contains(&format!("  | {}^", " ".repeat(cells))),
        "the caret aligns with the reported cell: {report}"
    );
}

/// A closed stdout pipe stops the stream instead of panicking; the run keeps
/// its own result and reports it on stderr.
#[test]
#[cfg(unix)]
fn a_broken_stdout_pipe_stops_streaming_without_panicking() {
    let fixture = Fixture::new();
    fixture.break_source();
    let sdk = fixture.sdk();
    let mut child = fixture
        .command_in(
            &fixture.project(),
            [
                "--color",
                "never",
                "check",
                "--sdk-root",
                sdk.to_str().unwrap(),
            ],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("hapx should start");
    // Close the read end before the analysis starts writing.
    drop(child.stdout.take());
    let output = child.wait_with_output().expect("hapx exits");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(
        !errors.contains("panicked"),
        "a broken pipe is not a panic: {errors}"
    );
    assert!(
        errors.contains("diagnostic(s) at or above")
            || errors.contains("cannot write the check report"),
        "the run still reports its result on stderr: {errors}"
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "the stream's failure does not turn a diagnostic run into success: {errors}"
    );
}

/// `--verbose` on a non-TTY gives plain, bounded phase lines: no dynamic
/// characters, no ANSI, and at most ten progress buckets plus the summary.
#[test]
#[cfg(unix)]
fn verbose_non_tty_reports_phases_and_bounded_progress() {
    let fixture = Fixture::new();
    fixture.break_source();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "--verbose",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let details = stderr(&output);
    for needle in [
        "initializing check",
        "loading project",
        "discovered 2 check target(s)",
        "planning checks (2 targets)",
        "checking 2 target(s)",
        "finalizing results",
    ] {
        assert!(
            details.contains(needle),
            "missing {needle:?} in:\n{details}"
        );
    }
    assert!(
        details.contains("checked 2 of 2 target(s) (0 unreadable)"),
        "the run summary is the folded target count: {details}"
    );
    assert!(
        details.matches("checked ").count() <= 12,
        "progress logs are bounded, not one line per target: {details}"
    );
    assert!(
        !details.contains('\r'),
        "a redirected stderr carries no carriage return: {details:?}"
    );
    assert!(
        !details.contains('\u{1b}'),
        "`--color never` leaves stderr plain: {details:?}"
    );
    assert!(
        !details.contains("--> entry/src/main/ets/pages/Index.ets"),
        "progress lines and diagnostic blocks keep their streams: {details}"
    );
    assert!(stdout(&output).contains("error[1109]"));
}

/// The default redirected clean run keeps the existing plain status line and
/// starts no progress presenter; human streaming needs no TTY.
#[test]
#[cfg(unix)]
fn the_default_redirected_run_stays_plain_and_keeps_its_status_line() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let errors = stderr(&output);
    assert!(errors.contains("Checking project"), "{errors}");
    assert!(errors.contains("Finished check"), "{errors}");
    for needle in ["initializing check", "loading project", "discovered "] {
        assert!(
            !errors.contains(needle),
            "unrequested progress leaked into stderr: {errors}"
        );
    }
    assert!(!errors.contains('\r'), "{errors:?}");
    assert!(!errors.contains('\u{1b}'), "{errors:?}");
    assert!(stdout(&output).is_empty());
}

/// `--quiet` suppresses progress and streaming, never the report or its exit
/// code.
#[test]
#[cfg(unix)]
fn quiet_suppresses_progress_and_streaming_but_not_the_report() {
    let fixture = Fixture::new();
    fixture.break_source();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--quiet",
        "--color",
        "never",
        "check",
        "--stream-diagnostics",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert!(
        report.starts_with("error[1109]: Expression expected."),
        "the full report is printed at the end: {report}"
    );
    assert_eq!(
        report
            .matches("--> entry/src/main/ets/pages/Index.ets:1:24")
            .count(),
        1,
        "quiet prints it once, not streamed plus final: {report}"
    );
    let errors = stderr(&output);
    assert!(!errors.contains("Checking project"), "{errors}");
    assert!(!errors.contains("loading project"), "{errors}");
    assert!(
        !errors.contains("--> entry/src/main/ets/pages/Index.ets"),
        "quiet suppresses the stream: {errors}"
    );
}

/// An empty project says 0 targets instead of dividing by zero or inventing
/// progress.
#[test]
#[cfg(unix)]
fn an_empty_project_reports_zero_targets_in_verbose_progress() {
    let fixture = Fixture::new();
    for module in ["entry", "shared", "tablet_only"] {
        fs::remove_file(
            fixture
                .project()
                .join(module)
                .join("src/main/ets/pages/Index.ets"),
        )
        .unwrap();
    }
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "--verbose",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    let details = stderr(&output);
    assert!(
        details.contains("discovered 0 check target(s)"),
        "{details}"
    );
    assert!(details.contains("checking 0 target(s)"), "{details}");
    assert!(
        details.contains("checked 0 of 0 target(s) (0 unreadable)"),
        "{details}"
    );
    assert!(!details.contains('\r'), "{details:?}");
}

/// A run that cannot use the SDK still streams the block, exits 3, and never
/// replaces the failure with a completion status.
#[test]
#[cfg(unix)]
fn a_missing_sdk_keeps_the_streamed_report_and_never_claims_completion() {
    let fixture = Fixture::new();
    fixture.break_source();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--sdk-root",
        "/nonexistent/hapx-check-sdk",
    ]);
    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).starts_with("error[1109]: Expression expected."),
        "the diagnostics survive: {}",
        stdout(&output)
    );
    let errors = stderr(&output);
    assert!(
        !errors.contains("--> entry/src/main/ets/pages/Index.ets"),
        "the block is not duplicated on stderr: {errors}"
    );
    assert!(errors.contains("SDK is missing"), "{errors}");
    assert!(
        !errors.contains("Finished check"),
        "an incomplete run has no completion status: {errors}"
    );
}

/// A plan error happens before any progress exists: no stale line, no
/// observer, no analysis.
#[test]
#[cfg(unix)]
fn a_plan_error_emits_no_progress_and_no_report() {
    let fixture = Fixture::new();
    fs::write(
        fixture.project().join("build-profile.json5"),
        "{ modules: [",
    )
    .unwrap();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "--verbose",
        "check",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(output.stdout.is_empty(), "stdout: {}", stdout(&output));
    let errors = stderr(&output);
    assert!(!errors.contains("initializing check"), "{errors}");
    assert!(!errors.contains("loading project"), "{errors}");
    assert!(!errors.contains('\r'), "{errors:?}");
    assert!(
        fixture.process_log_lines().is_empty(),
        "a plan failure must not run a tool: {:?}",
        fixture.process_log_lines()
    );
}

/// A machine format's stdout is byte-identical with and without progress, and
/// a human streamed run over one file is deterministic across parallelism.
#[test]
#[cfg(unix)]
fn machine_formats_are_unaffected_by_progress_and_streaming_is_deterministic() {
    let fixture = Fixture::new();
    fixture.break_source();
    let sdk = fixture.sdk();
    let sdk = sdk.to_str().unwrap();

    let json_plain = fixture.run(["--color", "never", "check", "--json", "--sdk-root", sdk]);
    let json_verbose = fixture.run([
        "--color",
        "never",
        "--verbose",
        "check",
        "--json",
        "--sdk-root",
        sdk,
    ]);
    assert_eq!(json_plain.status.code(), Some(1));
    for value in [json(&json_plain), json(&json_verbose)] {
        assert_eq!(value["schema"], "hapx-check/3");
        assert_eq!(value["diagnostics"].as_array().unwrap().len(), 1);
        assert_eq!(value["outcome"], "failed");
    }
    assert!(!stdout(&json_plain).contains('\u{1b}'));

    let serial = fixture.run([
        "--color",
        "never",
        "check",
        "--max-parallel",
        "1",
        "--sdk-root",
        sdk,
    ]);
    let many = fixture.run([
        "--color",
        "never",
        "check",
        "--max-parallel",
        "8",
        "--sdk-root",
        sdk,
    ]);
    assert_eq!(serial.status.code(), Some(1));
    assert_eq!(many.status.code(), Some(1));
    assert_eq!(
        stdout(&serial),
        stdout(&many),
        "one file's streamed order does not depend on the schedule"
    );
    assert_ne!(
        stdout(&serial),
        stdout(&json_plain),
        "human streaming and the JSON document are different renderings"
    );
}

/// A machine format's stdout stays pure data even when progress is requested
/// on stderr.
#[test]
fn verbose_progress_does_not_pollute_the_json_document() {
    let fixture = Fixture::new();
    fixture.break_source();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "--verbose",
        "check",
        "--json",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["schema"], "hapx-check/3");
    assert!(
        !stdout(&output).contains('\u{1b}'),
        "the document carries no ANSI: {:?}",
        stdout(&output)
    );
    assert!(
        !stdout(&output).contains('\r'),
        "the document carries no progress control characters"
    );
    let errors = stderr(&output);
    assert!(
        errors.contains("loading project"),
        "progress is still available on stderr: {errors}"
    );
}

#[cfg(unix)]
const PROFILE_WITH_ENTRY_SHARED_DEP: &str = r#"{
  "app": {
    "products": [{ "name": "default", "compileSdkVersion": "5.0.0(12)", "compatibleSdkVersion": "5.0.0(12)" }, { "name": "tablet" }],
    "buildModeSet": [{ "name": "debug" }, { "name": "release" }]
  },
  "modules": [
    { "name": "entry", "srcPath": "./entry", "dependencies": [{ "srcPath": "./shared" }], "targets": [{ "name": "default", "applyToProducts": ["default", "tablet"] }] },
    { "name": "shared", "srcPath": "./shared", "targets": [{ "name": "default", "applyToProducts": ["default", "tablet"] }] },
    { "name": "tablet_only", "srcPath": "./tablet_only", "targets": [{ "name": "default", "applyToProducts": ["tablet"] }] }
  ]
}"#;

#[cfg(unix)]
const PROFILE_WITH_CIRCULAR_DEP: &str = r#"{
  "app": {
    "products": [{ "name": "default", "compileSdkVersion": "5.0.0(12)", "compatibleSdkVersion": "5.0.0(12)" }, { "name": "tablet" }],
    "buildModeSet": [{ "name": "debug" }, { "name": "release" }]
  },
  "modules": [
    { "name": "entry", "srcPath": "./entry", "dependencies": [{ "srcPath": "./shared" }], "targets": [{ "name": "default", "applyToProducts": ["default", "tablet"] }] },
    { "name": "shared", "srcPath": "./shared", "dependencies": [{ "srcPath": "./entry" }], "targets": [{ "name": "default", "applyToProducts": ["default", "tablet"] }] },
    { "name": "tablet_only", "srcPath": "./tablet_only", "targets": [{ "name": "default", "applyToProducts": ["tablet"] }] }
  ]
}"#;

#[test]
#[cfg(unix)]
fn a_module_subdirectory_inference_checks_only_that_module() {
    let fixture = Fixture::new();
    fixture.write("shared/src/main/ets/pages/Index.ets", BROKEN_SOURCE);
    fixture.break_tablet_only();
    let sdk = fixture.sdk();
    let entry = fixture.project().join("entry");

    let output = fixture.run_in(
        &entry,
        ["check", "--json", "--sdk-root", sdk.to_str().unwrap()],
    );

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["context"]["modules"], serde_json::json!(["entry"]));
    assert_eq!(document["coverage"]["targets"], 1);
    assert_eq!(
        document["coverage"]["analysisModules"],
        serde_json::json!(["entry"])
    );
}

#[test]
#[cfg(unix)]
fn a_selected_modules_dependency_closure_is_analysed() {
    let fixture = Fixture::new();
    fixture.write("build-profile.json5", PROFILE_WITH_ENTRY_SHARED_DEP);
    fixture.write("shared/src/main/ets/pages/Index.ets", BROKEN_SOURCE);
    let sdk = fixture.sdk();

    let output = fixture.run([
        "check",
        "--json",
        "--modules",
        "entry",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["context"]["modules"], serde_json::json!(["entry"]));
    assert_eq!(
        document["coverage"]["analysisModules"],
        serde_json::json!(["entry", "shared"]),
        "the declared local dependency is in the analysed scope"
    );
    assert!(
        document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"].as_str().unwrap().starts_with("shared/")),
        "the dependency's error is analysed: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_circular_module_dependency_terminates() {
    let fixture = Fixture::new();
    fixture.write("build-profile.json5", PROFILE_WITH_CIRCULAR_DEP);
    let sdk = fixture.sdk();

    let output = fixture.run([
        "check",
        "--json",
        "--modules",
        "entry",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(
        document["coverage"]["analysisModules"],
        serde_json::json!(["entry", "shared"]),
        "a cycle is visited once and terminates"
    );
    assert_eq!(document["coverage"]["targets"], 2);
}

#[test]
#[cfg(unix)]
fn config_in_an_unselected_module_is_excluded_until_that_product_is_selected() {
    let fixture = Fixture::new();
    fixture.write("tablet_only/build-profile.json5", "{ modules: [");
    let sdk = fixture.sdk();

    let clean = fixture.run([
        "check",
        "--json",
        "--product",
        "default",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(clean.status.code(), Some(0), "{}", stderr(&clean));
    let document = json(&clean);
    assert!(
        !document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"]
                .as_str()
                .unwrap()
                .starts_with("tablet_only/")),
        "unselected module config does not pollute the selected scope: {document}"
    );

    let selected = fixture.run([
        "check",
        "--json",
        "--product",
        "tablet",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(selected.status.code(), Some(1), "{}", stderr(&selected));
    let document = json(&selected);
    assert!(
        document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |diagnostic| diagnostic["path"] == "tablet_only/build-profile.json5"
                    && diagnostic["source"] == "json5"
            ),
        "the selected module's broken config fails: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_module_manifest_dependency_is_in_the_closure() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/module.json5",
        r#"{ module: { name: 'entry', type: 'entry', dependencies: [{ moduleName: 'shared' }] } }"#,
    );
    fixture.write("shared/src/main/ets/pages/Index.ets", BROKEN_SOURCE);
    let sdk = fixture.sdk();

    let output = fixture.run([
        "check",
        "--json",
        "--modules",
        "entry",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(
        document["coverage"]["analysisModules"],
        serde_json::json!(["entry", "shared"])
    );
    assert!(
        document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"].as_str().unwrap().starts_with("shared/")),
        "the module.json5 edge pulls the dependency into the checked set: {document}"
    );
}

#[test]
#[cfg(unix)]
fn stream_diagnostics_previews_only_scoped_targets() {
    let fixture = Fixture::new();
    fixture.break_source();
    fixture.break_tablet_only();
    let sdk = fixture.sdk();

    let output = fixture.run([
        "--color",
        "never",
        "check",
        "--stream-diagnostics",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let report = stdout(&output);
    assert!(
        report.contains("--> entry/src/main/ets/pages/Index.ets:1:24"),
        "the selected target is streamed: {report}"
    );
    assert!(
        !report.contains("--> tablet_only/src/main/ets/pages/Index.ets"),
        "an unselected target is never streamed: {report}"
    );
    assert!(
        !report.contains("tablet_only/"),
        "the report is scoped too: {report}"
    );
}

#[test]
#[cfg(unix)]
fn unselected_module_manifests_do_not_make_the_scoped_run_incomplete() {
    let fixture = Fixture::new();
    fixture.write("tablet_only/src/main/module.json5", "{ module: ");
    let sdk = fixture.sdk();

    let clean = fixture.run([
        "check",
        "--json",
        "--product",
        "default",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(clean.status.code(), Some(0), "{}", stderr(&clean));
    let document = json(&clean);
    assert_eq!(document["outcome"], "success");
    assert_eq!(document["completeness"]["complete"], true);
    assert!(
        !document["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue.as_str().unwrap().contains("tablet_only/")),
        "the unselected module's discovery issue is filtered: {document}"
    );

    let selected = fixture.run([
        "check",
        "--json",
        "--product",
        "tablet",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(selected.status.code(), Some(3), "{}", stderr(&selected));
    let document = json(&selected);
    assert_eq!(document["outcome"], "incomplete");
    assert!(
        document["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue
                .as_str()
                .unwrap()
                .contains("tablet_only/src/main/module.json5")),
        "the selected module's broken manifest is still required: {document}"
    );
}

#[test]
#[cfg(unix)]
fn unselected_module_packages_do_not_make_the_scoped_run_incomplete() {
    let fixture = Fixture::new();
    fixture.write("tablet_only/oh-package.json5", "{ name: ");
    let sdk = fixture.sdk();

    let clean = fixture.run([
        "check",
        "--json",
        "--product",
        "default",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(clean.status.code(), Some(0), "{}", stderr(&clean));
    let document = json(&clean);
    assert_eq!(document["outcome"], "success");
    assert!(
        !document["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue.as_str().unwrap().contains("tablet_only/")),
        "{document}"
    );

    let selected = fixture.run([
        "check",
        "--json",
        "--product",
        "tablet",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(selected.status.code(), Some(3), "{}", stderr(&selected));
    assert!(
        json(&selected)["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue
                .as_str()
                .unwrap()
                .contains("tablet_only/oh-package.json5")),
        "{}",
        stdout(&selected)
    );
}

#[test]
#[cfg(unix)]
fn optional_dependencies_join_the_local_closure() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/oh-package.json5",
        r#"{ name: 'entry', version: '1.0.0', optionalDependencies: { shared: '1.0.0' } }"#,
    );
    fixture.write("shared/src/main/ets/pages/Index.ets", BROKEN_SOURCE);
    let sdk = fixture.sdk();

    let output = fixture.run([
        "check",
        "--json",
        "--modules",
        "entry",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(
        document["coverage"]["analysisModules"],
        serde_json::json!(["entry", "shared"])
    );
    assert!(
        document["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"].as_str().unwrap().starts_with("shared/")),
        "{document}"
    );
}

#[test]
#[cfg(unix)]
fn an_unresolved_declared_local_dependency_is_incomplete() {
    let fixture = Fixture::new();
    fixture.write(
        "build-profile.json5",
        r#"{
  "app": { "products": [{ "name": "default", "compileSdkVersion": "5.0.0(12)", "compatibleSdkVersion": "5.0.0(12)" }, { "name": "tablet" }], "buildModeSet": [{ "name": "debug" }] },
  "modules": [
    { "name": "entry", "srcPath": "./entry", "dependencies": [{ "srcPath": "./missing" }], "targets": [{ "name": "default", "applyToProducts": ["default", "tablet"] }] },
    { "name": "shared", "srcPath": "./shared", "targets": [{ "name": "default", "applyToProducts": ["default", "tablet"] }] },
    { "name": "tablet_only", "srcPath": "./tablet_only", "targets": [{ "name": "default", "applyToProducts": ["tablet"] }] }
  ]
}"#,
    );
    let sdk = fixture.sdk();

    let output = fixture.run([
        "check",
        "--json",
        "--modules",
        "entry",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "incomplete");
    assert_eq!(
        document["coverage"]["analysisModules"],
        serde_json::json!(["entry"])
    );
    assert!(
        document["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue
                .as_str()
                .unwrap()
                .contains("declares local dependency `./missing`")),
        "the unresolved edge is named rather than silently dropped: {document}"
    );
}

#[cfg(unix)]
const PROFILE_PREFIX_MODULES: &str = r#"{
  "app": {
    "products": [{ "name": "default", "compileSdkVersion": "5.0.0(12)", "compatibleSdkVersion": "5.0.0(12)" }, { "name": "tablet" }],
    "buildModeSet": [{ "name": "debug" }]
  },
  "modules": [
    { "name": "entry", "srcPath": "./entry", "targets": [{ "name": "default", "applyToProducts": ["tablet"] }] },
    { "name": "entry2", "srcPath": "./entry2", "targets": [{ "name": "default", "applyToProducts": ["default"] }] },
    { "name": "shared", "srcPath": "./shared", "targets": [{ "name": "default", "applyToProducts": ["default", "tablet"] }] }
  ]
}"#;

#[cfg(unix)]
fn write_module(fixture: &Fixture, name: &str) {
    fixture.write(
        &format!("{name}/src/main/module.json5"),
        &format!("{{ module: {{ name: '{name}', type: 'har' }} }}"),
    );
    fixture.write(
        &format!("{name}/oh-package.json5"),
        &format!("{{ name: '{name}', version: '1.0.0', dependencies: {{}} }}"),
    );
    fixture.write(
        &format!("{name}/src/main/ets/pages/Index.ets"),
        CLEAN_SOURCE,
    );
}

#[test]
#[cfg(unix)]
fn a_selected_module_with_a_prefix_collision_stays_incomplete() {
    let fixture = Fixture::new();
    fixture.write("build-profile.json5", PROFILE_PREFIX_MODULES);
    write_module(&fixture, "entry2");
    fixture.write("entry2/src/main/module.json5", "{ module: ");
    let sdk = fixture.sdk();

    let output = fixture.run([
        "check",
        "--json",
        "--product",
        "default",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "incomplete");
    assert!(
        document["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue
                .as_str()
                .unwrap()
                .contains("entry2/src/main/module.json5")),
        "the selected entry2 required-input error is not hidden by the unselected entry prefix: {document}"
    );
    assert_eq!(
        document["coverage"]["analysisModules"],
        serde_json::json!(["entry2", "shared"])
    );
}

#[test]
#[cfg(unix)]
fn an_unselected_module_with_a_prefix_collision_does_not_pollute_the_scope() {
    let fixture = Fixture::new();
    fixture.write("build-profile.json5", PROFILE_PREFIX_MODULES);
    write_module(&fixture, "entry2");
    fixture.write("entry/src/main/module.json5", "{ module: ");
    let sdk = fixture.sdk();

    let clean = fixture.run([
        "check",
        "--json",
        "--product",
        "default",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(clean.status.code(), Some(0), "{}", stderr(&clean));
    assert!(
        !json(&clean)["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue
                .as_str()
                .unwrap()
                .contains("entry/src/main/module.json5")),
        "the unselected entry prefix must not retain its issue: {}",
        stdout(&clean)
    );

    let selected = fixture.run([
        "check",
        "--json",
        "--product",
        "tablet",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(selected.status.code(), Some(3), "{}", stderr(&selected));
    assert!(
        json(&selected)["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue
                .as_str()
                .unwrap()
                .contains("entry/src/main/module.json5")),
        "selecting the module reports its broken manifest: {}",
        stdout(&selected)
    );
}

#[test]
#[cfg(unix)]
fn selected_and_unselected_prefix_packages_keep_their_identities() {
    let fixture = Fixture::new();
    fixture.write("build-profile.json5", PROFILE_PREFIX_MODULES);
    write_module(&fixture, "entry2");
    fixture.write("entry2/oh-package.json5", "{ name: ");
    let sdk = fixture.sdk();

    let selected = fixture.run([
        "check",
        "--json",
        "--product",
        "default",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(selected.status.code(), Some(3), "{}", stderr(&selected));
    assert!(
        json(&selected)["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue.as_str().unwrap().contains("entry2/oh-package.json5")),
        "{}",
        stdout(&selected)
    );

    let fixture = Fixture::new();
    fixture.write("build-profile.json5", PROFILE_PREFIX_MODULES);
    write_module(&fixture, "entry2");
    fixture.write("entry/oh-package.json5", "{ name: ");
    let sdk = fixture.sdk();
    let clean = fixture.run([
        "check",
        "--json",
        "--product",
        "default",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert_eq!(clean.status.code(), Some(0), "{}", stderr(&clean));
    assert!(
        !json(&clean)["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue.as_str().unwrap().contains("entry/oh-package.json5")),
        "{}",
        stdout(&clean)
    );
}

#[test]
#[cfg(unix)]
fn dev_dependencies_join_the_local_closure() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/oh-package.json5",
        r#"{ name: 'entry', version: '1.0.0', devDependencies: { shared: '1.0.0' } }"#,
    );
    fixture.write("shared/src/main/ets/pages/Index.ets", BROKEN_SOURCE);
    let sdk = fixture.sdk();

    let output = fixture.run([
        "check",
        "--json",
        "--modules",
        "entry",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        json(&output)["coverage"]["analysisModules"],
        serde_json::json!(["entry", "shared"])
    );
}

#[test]
#[cfg(unix)]
fn dynamic_dependencies_join_the_local_closure() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/oh-package.json5",
        r#"{ name: 'entry', version: '1.0.0', dynamicDependencies: { shared: ['1.0.0'] } }"#,
    );
    fixture.write("shared/src/main/ets/pages/Index.ets", BROKEN_SOURCE);
    let sdk = fixture.sdk();

    let output = fixture.run([
        "check",
        "--json",
        "--modules",
        "entry",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        json(&output)["coverage"]["analysisModules"],
        serde_json::json!(["entry", "shared"])
    );
}

#[test]
#[cfg(unix)]
fn coverage_records_per_file_and_performance_facts() {
    let fixture = Fixture::new();
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    let coverage = &document["coverage"];
    let files = coverage["files"].as_array().unwrap();
    assert_eq!(files.len() as u64, coverage["targets"].as_u64().unwrap());
    assert_eq!(
        files
            .iter()
            .filter(|file| file["status"] == "checked")
            .count() as u64,
        coverage["checked"].as_u64().unwrap()
    );
    assert!(
        coverage["generatedSources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["module"] == "entry" && source["status"] == "enumerated"),
        "a declared source root is enumerated: {document}"
    );
    let performance = &document["performance"];
    assert!(performance["elapsedMs"].as_u64().is_some(), "{document}");
    assert!(
        performance["peakRssBytes"]
            .as_u64()
            .is_some_and(|bytes| bytes > 0),
        "peak RSS is measured on this platform: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_dynamic_hvigorfile_is_a_declared_gap_not_a_failure() {
    let fixture = Fixture::new();
    fixture.write("hvigorfile.ts", "export default {};\n");
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "success");
    assert_eq!(document["completeness"]["complete"], true);
    assert!(
        document["coverage"]["generatedSources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["status"] == "dynamic" && source["path"] == "hvigorfile.ts"),
        "the dynamic generation gap is recorded without guessing: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_missing_declared_source_root_is_incomplete() {
    let fixture = Fixture::new();
    fs::remove_dir_all(fixture.project().join("entry/src/main/ets")).unwrap();
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "incomplete");
    assert!(
        document["coverage"]["generatedSources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["module"] == "entry"
                && source["status"] == "missing"
                && source["path"] == "entry/src/main/ets"),
        "the unknown generated source root is named with the model's path: {document}"
    );
    assert!(
        document["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue.as_str().unwrap().contains("declared source root")),
        "{document}"
    );
}

#[test]
#[cfg(unix)]
fn an_unreadable_declared_source_root_is_incomplete() {
    let fixture = Fixture::new();
    let _guard = fixture.make_unreadable("entry/src/main/ets");
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "incomplete");
    assert!(
        document["coverage"]["generatedSources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["module"] == "entry"
                && source["status"] == "unreadable"
                && source["path"] == "entry/src/main/ets"),
        "{document}"
    );
}

#[test]
#[cfg(unix)]
fn a_declared_ts_source_entry_is_the_generated_source_root() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/module.json5",
        r#"{ module: { name: 'entry', type: 'entry', srcEntry: './ts/Entry.ets' } }"#,
    );
    fixture.write("entry/src/main/ts/Entry.ets", "export const entry = 1;\n");
    // The ets root exists too, but the declaration is authoritative.
    fixture.write("entry/src/main/ets/pages/Index.ets", CLEAN_SOURCE);
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert!(
        document["coverage"]["generatedSources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["module"] == "entry"
                && source["status"] == "enumerated"
                && source["path"] == "entry/src/main/ts"),
        "the declared ts root is recorded: {document}"
    );
    assert!(
        document["coverage"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "entry/src/main/ts/Entry.ets"),
        "the loader enumerated the declared ts root: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_missing_declared_ts_source_entry_is_incomplete_even_with_an_ets_root() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/module.json5",
        r#"{ module: { name: 'entry', type: 'entry', srcEntry: './ts/Entry.ets' } }"#,
    );
    fixture.write("entry/src/main/ets/pages/Index.ets", CLEAN_SOURCE);
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["outcome"], "incomplete");
    assert!(
        document["coverage"]["generatedSources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["module"] == "entry"
                && source["status"] == "missing"
                && source["path"] == "entry/src/main/ts"),
        "the declared missing ts root is the incomplete input, not the existing ets root: {document}"
    );
}

#[test]
#[cfg(unix)]
fn a_module_hvigorfile_is_a_per_module_dynamic_gap() {
    let fixture = Fixture::new();
    fixture.write("entry/hvigorfile.ts", "export default {};\n");
    let sdk = fixture.sdk();

    let output = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert!(
        document["coverage"]["generatedSources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["module"] == "entry"
                && source["status"] == "dynamic"
                && source["path"] == "entry/hvigorfile.ts"),
        "the module-level hvigorfile is recorded for that module: {document}"
    );
}

/// The `--product` selection reaches the shared API-applicability stage.
///
/// `default` compiles at API 12 and contains the `@since 12` SDK function;
/// `legacy` compiles at API 10, where the same declaration does not exist. The
/// report must follow the selected product, not the project's first product.
#[test]
fn check_product_selection_changes_the_api_applicability_report() {
    let fixture = Fixture::new();
    fixture.write(
        "build-profile.json5",
        r#"{
          "app": {
            "products": [
              { "name": "default", "compileSdkVersion": "5.0.0(12)", "compatibleSdkVersion": "5.0.0(12)" },
              { "name": "legacy", "compileSdkVersion": "5.0.0(10)", "compatibleSdkVersion": "5.0.0(9)" }
            ],
            "buildModeSet": [{ "name": "debug" }]
          },
          "modules": [
            {
              "name": "entry",
              "srcPath": "./entry",
              "targets": [{ "name": "default", "applyToProducts": ["default", "legacy"] }]
            }
          ]
        }"#,
    );
    fs::write(
        fixture.sdk().join("openharmony/ets/api/@ohos.fixture.d.ts"),
        "/**\n * @since 12\n */\nexport declare function future(): void;\n",
    )
    .unwrap();
    fixture.write(
        "entry/src/main/module.json5",
        "{ module: { name: 'entry', type: 'entry', deviceTypes: ['phone'] } }",
    );
    fixture.write(
        "entry/src/main/ets/pages/Index.ets",
        "import { future } from '@ohos.fixture';\nexport function run() { future(); }\n",
    );
    let sdk = fixture.sdk();
    let default = fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]);
    let default_report = json(&default);
    let default_codes: Vec<u64> = default_report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|diagnostic| diagnostic["code"].as_u64())
        .collect();
    assert!(
        !default_codes
            .iter()
            .any(|code| (8001..=8004).contains(code)),
        "the default product contains the since-12 API: {default_report}"
    );

    let legacy = fixture.run([
        "check",
        "--json",
        "--product",
        "legacy",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    let legacy_report = json(&legacy);
    assert!(
        legacy_report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["code"] == 8001),
        "the legacy product compiles at API 10 and reports the exclusion: {legacy_report}"
    );
}

/// one `hapx check` run judges each module's SDK use along that
/// module's own device set, and a product selection moves the whole run's SDK
/// boundary. The same declaration is reported per consuming module, so the
/// check pipeline does not keep one module-filtered API table.
#[test]
fn check_judges_each_modules_device_context_in_one_run() {
    let fixture = Fixture::new();
    fixture.write(
        "build-profile.json5",
        r#"{
          "app": {
            "products": [
              { "name": "default", "compileSdkVersion": "5.0.0(12)", "compatibleSdkVersion": "5.0.0(10)", "bundleType": "app", "runtimeOS": "HarmonyOS" },
              { "name": "legacy", "compileSdkVersion": "5.0.0(10)", "compatibleSdkVersion": "5.0.0(9)", "bundleType": "app", "runtimeOS": "HarmonyOS" }
            ],
            "buildModeSet": [{ "name": "debug" }, { "name": "release" }]
          },
          "modules": [
            {
              "name": "entry",
              "srcPath": "./entry",
              "targets": [{ "name": "default", "applyToProducts": ["default", "legacy"] }]
            },
            {
              "name": "shared",
              "srcPath": "./shared",
              "targets": [{ "name": "default", "applyToProducts": ["default", "legacy"] }]
            }
          ]
        }"#,
    );
    fixture.write(
        "entry/src/main/module.json5",
        "{ module: { name: 'entry', type: 'entry', deviceTypes: ['phone', 'tablet'] } }",
    );
    fixture.write(
        "shared/src/main/module.json5",
        "{ module: { name: 'shared', type: 'har', deviceTypes: ['watch'] } }",
    );
    let sdk = fixture.sdk();
    let api = sdk.join("openharmony/ets/api");
    fs::write(
        api.join("@ohos.fixture.d.ts"),
        "/**\n * @since 11\n * @syscap SystemCapability.Core\n */\nexport declare function future(): void;\n",
    )
    .unwrap();
    let device_define = api.join("device-define");
    fs::create_dir_all(&device_define).unwrap();
    fs::write(
        device_define.join("phone.json"),
        "{\"SysCaps\":[\"SystemCapability.Core\"]}",
    )
    .unwrap();
    fs::write(
        device_define.join("tablet.json"),
        "{\"SysCaps\":[\"SystemCapability.Core\"]}",
    )
    .unwrap();
    fs::write(device_define.join("watch.json"), "{\"SysCaps\":[]}").unwrap();
    let page = "import { future } from '@ohos.fixture';\nexport function run() { future(); }\n";
    fixture.write("entry/src/main/ets/pages/Index.ets", page);
    fixture.write("shared/src/main/ets/pages/Index.ets", page);

    let report = json(&fixture.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]));
    let applicability = |report: &serde_json::Value| -> Vec<(String, u64)> {
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|diagnostic| {
                let code = diagnostic["code"].as_u64()?;
                (8001..=8004).contains(&code).then(|| {
                    (
                        diagnostic["path"].as_str().unwrap_or_default().to_owned(),
                        code,
                    )
                })
            })
            .collect()
    };
    let codes_for = |report: &serde_json::Value, module: &str| -> Vec<u64> {
        applicability(report)
            .into_iter()
            .filter(|(path, _)| path.ends_with(&format!("{module}/src/main/ets/pages/Index.ets")))
            .map(|(_, code)| code)
            .collect()
    };
    let default_codes = applicability(&report);
    assert!(
        codes_for(&report, "entry").contains(&8002),
        "entry's devices support the API, so the since-11 boundary is a risk: {default_codes:?}"
    );
    assert!(
        codes_for(&report, "shared").contains(&8003),
        "shared is a watch module with no SysCap, so the API is device-excluded: {default_codes:?}"
    );
    assert!(
        !codes_for(&report, "shared").contains(&8002),
        "the same declaration is not re-published as a risk for the device-excluded module: {default_codes:?}"
    );

    let legacy = json(&fixture.run([
        "check",
        "--json",
        "--product",
        "legacy",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]));
    let legacy_codes = applicability(&legacy);
    assert!(
        codes_for(&legacy, "entry").contains(&8001),
        "the legacy product's compile boundary reaches entry: {legacy_codes:?}"
    );
    assert!(
        codes_for(&legacy, "shared").contains(&8001),
        "the legacy product's compile boundary is the same for every module: {legacy_codes:?}"
    );
    assert!(
        !legacy_codes.iter().any(|(_, code)| *code == 8002),
        "the compile exclusion replaces the compatibility warning: {legacy_codes:?}"
    );

    // An explicitly selected, declared build mode is a real selection the
    // shared model validates: the run stays decidable and the vendor model
    // binds no analysis fact to a mode, so the report content is unchanged.
    let release_mode = json(&fixture.run([
        "check",
        "--json",
        "--build-mode",
        "release",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]));
    assert_eq!(
        release_mode["context"]["buildMode"], "release",
        "the resolved selection is the one the report documents: {release_mode}"
    );
    assert_eq!(
        applicability(&release_mode),
        default_codes,
        "a declared build mode is accepted and changes no diagnostic content"
    );
}

///  round 3: the CLI selection and the shared project model read
/// **one** build-mode vocabulary. A top-level `buildModeSet` is selectable, an
/// explicitly selected undeclared mode is an actionable CLI error (never a
/// silent empty 8xxx report), and the resolver's default `debug` on a project
/// without a set is not passed as an explicit applicability selection.
#[test]
fn build_mode_selection_is_one_vocabulary_between_cli_and_analysis() {
    fn fixture_with_profile(profile: &str) -> Fixture {
        let fixture = Fixture::new();
        fixture.write("build-profile.json5", profile);
        fixture.write(
            "entry/src/main/module.json5",
            "{ module: { name: 'entry', type: 'entry', deviceTypes: ['phone'] } }",
        );
        let sdk = fixture.sdk();
        let api = sdk.join("openharmony/ets/api");
        fs::write(
            api.join("@ohos.fixture.d.ts"),
            "/**\n * @since 11\n * @syscap SystemCapability.Core\n */\nexport declare function future(): void;\n",
        )
        .unwrap();
        std::fs::create_dir_all(api.join("device-define")).unwrap();
        fs::write(
            api.join("device-define/phone.json"),
            "{\"SysCaps\":[\"SystemCapability.Core\"]}",
        )
        .unwrap();
        fixture.write(
            "entry/src/main/ets/pages/Index.ets",
            "import { future } from '@ohos.fixture';\nexport function run() { future(); }\n",
        );
        fixture
    }

    let profile = |build_modes: &str| {
        format!(
            r#"{{
              "app": {{
                "products": [
                  {{
                    "name": "default",
                    "compileSdkVersion": "5.0.0(12)",
                    "compatibleSdkVersion": "5.0.0(10)",
                    "bundleType": "app",
                    "runtimeOS": "HarmonyOS"
                  }}
                ]
              }},
              {build_modes}
              "modules": [
                {{
                  "name": "entry",
                  "srcPath": "./entry",
                  "targets": [{{ "name": "default", "applyToProducts": ["default"] }}]
                }}
              ]
            }}"#
        )
    };

    // A top-level declaration is the vocabulary the CLI validates against, and
    // a declared mode is accepted by the applicability context too.
    let top_level = fixture_with_profile(&profile(r#""buildModeSet": [{ "name": "bench" }],"#));
    let sdk = top_level.sdk();
    let bench = json(&top_level.run([
        "check",
        "--json",
        "--build-mode",
        "bench",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]));
    assert_eq!(bench["context"]["buildMode"], "bench");
    let bench_codes: Vec<u64> = bench["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|diagnostic| diagnostic["code"].as_u64())
        .filter(|code| (8001..=8004).contains(code))
        .collect();
    assert!(
        bench_codes.contains(&8002),
        "a declared top-level mode keeps the analysis decidable: {bench}"
    );

    // An explicitly selected mode the project does not declare is rejected
    // before analysis with the declared vocabulary in the message.
    let undeclared = top_level.run([
        "check",
        "--json",
        "--build-mode",
        "release",
        "--sdk-root",
        sdk.to_str().unwrap(),
    ]);
    assert!(!undeclared.status.success());
    let message = stderr(&undeclared);
    assert!(
        message.contains("build mode 'release' is not declared by the project")
            && message.contains("available build modes: bench"),
        "the CLI error is actionable: {message}"
    );

    // A project without `buildModeSet` still analyses with the default `debug`
    // because that fallback is not an explicit selection: had it been passed to
    // the applicability context, the unknown-mode problem would have silenced
    // the whole 8xxx report.
    let no_set = fixture_with_profile(&profile(""));
    let sdk = no_set.sdk();
    let default = json(&no_set.run(["check", "--json", "--sdk-root", sdk.to_str().unwrap()]));
    assert_eq!(default["context"]["buildMode"], "debug");
    let default_codes: Vec<u64> = default["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|diagnostic| diagnostic["code"].as_u64())
        .filter(|code| (8001..=8004).contains(code))
        .collect();
    assert!(
        default_codes.contains(&8002),
        "the defaulted debug mode is not an applicability selection: {default}"
    );
}
