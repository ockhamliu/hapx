// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx check --watch` end to end over the native check contract.
//!
//! The fixture is hermetic: a temporary HarmonyOS project, an isolated hapx
//! home and a synthetic SDK tree. Nothing external is executed: `PATH` is
//! prefixed with guards that record any `ohpm`/`node`/`hvigorw`/`java`
//! invocation, and the test asserts the log stays absent for the whole watch.
//!
//! The cases cover the watch contract: explicit start, native `hapx-check/3`
//! results, a failed round that keeps watching, a fixed round that withdraws
//! the old diagnostic, an incomplete (missing-SDK and broken-manifest) round
//! that is never clean, JSON event framing, jq filtering, text framing, SARIF
//! refusal and Ctrl-C cancellation.

#![cfg(unix)]

mod common;

use std::{
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, RecvTimeoutError, channel},
    },
    thread,
    time::{Duration, Instant},
};

const BUILD_PROFILE: &str = r#"{
  "app": {
    "products": [{ "name": "default", "compileSdkVersion": "5.0.0(12)", "compatibleSdkVersion": "5.0.0(12)" }],
    "buildModeSet": [{ "name": "debug" }]
  },
  "modules": [{
    "name": "entry",
    "srcPath": "./entry",
    "targets": [{ "name": "default", "applyToProducts": ["default"] }]
  }]
}
"#;

const APP_SCOPE: &str = r#"{
  "app": {
    "bundleName": "com.example.watch",
    "versionCode": 1,
    "versionName": "1.0.0"
  }
}
"#;

const CLEAN_SOURCE: &str = "@Entry\n@Component\nstruct Index {\n  build() {\n  }\n}\n";
const BROKEN_SOURCE: &str = "const broken: number = ;\n";

/// Guard executables that record any invocation; the watch must never run one.
const PROCESS_GUARD: &str = r#"#!/bin/sh
log="${HAPX_TEST_PROCESS_LOG:-/dev/null}"
printf '%s %s\n' "$(basename "$0")" "$*" >> "$log"
exit 97
"#;

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let fixture = Self { root };
        fs::create_dir_all(fixture.home()).unwrap();
        fixture.write_project();
        fixture.write_sdk();
        fixture.write_guards();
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
        fs::write(
            project.join("oh-package.json5"),
            "{ name: 'watch-fixture', version: '1.0.0', dependencies: {} }",
        )
        .unwrap();
        fs::create_dir_all(project.join("entry")).unwrap();
        fs::write(
            project.join("entry/oh-package.json5"),
            "{ name: 'entry', version: '1.0.0', dependencies: {} }",
        )
        .unwrap();
        fs::create_dir_all(project.join("entry/src/main")).unwrap();
        fs::write(
            project.join("entry/src/main/module.json5"),
            "{ module: { name: 'entry', type: 'entry' } }",
        )
        .unwrap();
        fs::create_dir_all(project.join("entry/src/main/ets/pages")).unwrap();
        fs::write(
            project.join("entry/src/main/ets/pages/Index.ets"),
            CLEAN_SOURCE,
        )
        .unwrap();
        fs::create_dir_all(project.join("entry/oh_modules/.ohpm")).unwrap();
        fs::write(
            project.join("entry/oh_modules/.ohpm/lock.json5"),
            "{ packages: {} }",
        )
        .unwrap();
    }

    fn write_sdk(&self) {
        let sdk = self.sdk();
        fs::create_dir_all(sdk.join("openharmony/ets/api")).unwrap();
        fs::write(
            sdk.join("sdk-pkg.json"),
            r#"{"meta":{"version":"1.0.0"},"data":{"apiVersion":"26","platformVersion":"26.0.0"}}"#,
        )
        .unwrap();
        fs::write(
            sdk.join("openharmony/ets/api/@ohos.fixture.d.ts"),
            "declare const example: number;\n",
        )
        .unwrap();
    }

    fn write_guards(&self) {
        for name in ["ohpm", "node", "hvigorw", "java", "hvigorw.js"] {
            write_executable(&self.guards().join(name), PROCESS_GUARD);
        }
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.project().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn source(&self, text: &str) {
        self.write("entry/src/main/ets/pages/Index.ets", text);
    }

    fn process_log_lines(&self) -> Vec<String> {
        fs::read_to_string(self.process_log())
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn base_command(&self) -> Command {
        let path = format!(
            "{}:{}",
            self.guards().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
        command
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
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XDG_STATE_HOME");
        command
    }

    fn run<I, S>(&self, args: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.base_command()
            .args(args)
            .output()
            .expect("hapx starts")
    }

    fn spawn<I, S>(&self, args: I) -> Watch
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut child = self
            .base_command()
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("hapx watch starts");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let (lines, receiver) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if lines.send(line).is_err() {
                    break;
                }
            }
        });
        let stderr_text = Arc::new(Mutex::new(String::new()));
        let stderr_copy = Arc::clone(&stderr_text);
        let stderr_thread = thread::spawn(move || {
            let mut text = String::new();
            let _ = BufReader::new(stderr).read_to_string(&mut text);
            *stderr_copy.lock().unwrap() = text;
        });
        Watch {
            child,
            lines: receiver,
            collected: Vec::new(),
            stderr: stderr_text,
            stderr_thread: Some(stderr_thread),
        }
    }

    fn watch_args(&self, extra: &[&str]) -> Vec<String> {
        let sdk = self.sdk();
        let mut args = vec![
            "--color".to_owned(),
            "never".to_owned(),
            "check".to_owned(),
            "--watch".to_owned(),
        ];
        args.extend(extra.iter().map(|value| (*value).to_owned()));
        args.push("--sdk-root".to_owned());
        args.push(sdk.to_string_lossy().into_owned());
        args
    }
}

fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct Watch {
    child: Child,
    lines: Receiver<String>,
    collected: Vec<String>,
    stderr: Arc<Mutex<String>>,
    stderr_thread: Option<thread::JoinHandle<()>>,
}

impl Watch {
    fn read_until(&mut self, needle: &str, timeout: Duration) {
        self.read_until_count(needle, 1, timeout);
    }

    fn read_until_count(&mut self, needle: &str, count: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if self
                .collected
                .iter()
                .filter(|line| line.contains(needle))
                .count()
                >= count
            {
                return;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!(
                    "timed out waiting for {count}x {needle:?}; output so far:\n{}\nstderr:\n{}",
                    self.output(),
                    self.stderr()
                );
            }
            match self.lines.recv_timeout(remaining) {
                Ok(line) => self.collected.push(line),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => panic!(
                    "timed out waiting for {count}x {needle:?}; output so far:\n{}\nstderr:\n{}",
                    self.output(),
                    self.stderr()
                ),
            }
        }
    }

    fn assert_quiet(&mut self, needle: &str, window: Duration) {
        let deadline = Instant::now() + window;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            match self.lines.recv_timeout(remaining) {
                Ok(line) => {
                    assert!(
                        !line.contains(needle),
                        "unexpected {needle:?} while the watch should be idle: {line}"
                    );
                    self.collected.push(line);
                }
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn output(&self) -> String {
        self.collected.join("\n")
    }

    fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn interrupt(&mut self) {
        // SAFETY: `child.id()` is this process's child and SIGINT is a valid signal.
        let rc = unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGINT) };
        assert_eq!(rc, 0, "SIGINT should be delivered");
    }

    fn wait(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                if let Some(handle) = self.stderr_thread.take() {
                    handle.join().unwrap();
                }
                return status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!(
                    "the watch did not exit within {timeout:?}; stdout:\n{}\nstderr:\n{}",
                    self.output(),
                    self.stderr()
                );
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn finish(mut self) -> (String, String) {
        while let Ok(line) = self.lines.recv_timeout(Duration::from_millis(200)) {
            self.collected.push(line);
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
        (self.collected.join("\n"), self.stderr())
    }

    fn events(&self) -> Vec<serde_json::Value> {
        self.collected
            .iter()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn event(&self, name: &str) -> serde_json::Value {
        self.events()
            .into_iter()
            .rfind(|event| event["event"] == name)
            .unwrap_or_else(|| panic!("no {name:?} event in:\n{}", self.output()))
    }
}

/// A recursive `(relative path, bytes)` snapshot of the project tree.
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

#[test]
fn sarif_is_refused_before_the_watch_starts() {
    let fixture = Fixture::new();
    let output = fixture.run(fixture.watch_args(&["--sarif"]));

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot produce one complete SARIF log"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        fixture.process_log_lines().is_empty(),
        "a refused watch must not run a tool"
    );
}

#[test]
fn an_invalid_selection_is_a_usage_error_before_the_watch_starts() {
    let fixture = Fixture::new();
    let output = fixture.run(fixture.watch_args(&["--product", "missing"]));

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("product 'missing' was not found"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(fixture.process_log_lines().is_empty());
}

#[test]
fn native_rounds_emit_hapx_check_3_and_withdraw_fixed_diagnostics() {
    let fixture = Fixture::new();
    let mut watch = fixture.spawn(fixture.watch_args(&["--json"]));

    watch.read_until("watch-start", Duration::from_secs(20));
    watch.read_until("round-complete", Duration::from_secs(20));
    let first = watch.event("round-complete");
    assert_eq!(first["schema"], "hapx-check-watch/2");
    assert_eq!(first["result"]["schema"], "hapx-check/3");
    assert_eq!(first["result"]["outcome"], "success");
    assert_eq!(first["result"]["completeness"]["complete"], true);
    assert_eq!(first["result"]["context"]["sdk"]["status"], "resolved");
    assert_eq!(first["round"], 1);

    fixture.source(BROKEN_SOURCE);
    watch.read_until("round-failed", Duration::from_secs(20));
    let failed = watch.event("round-failed");
    assert_eq!(failed["schema"], "hapx-check-watch/2");
    assert_eq!(failed["result"]["schema"], "hapx-check/3");
    assert_eq!(failed["result"]["outcome"], "failed");
    assert!(
        failed["result"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"]
                .as_str()
                .unwrap()
                .ends_with("entry/src/main/ets/pages/Index.ets")),
        "{failed}"
    );

    fixture.source(CLEAN_SOURCE);
    watch.read_until_count("round-complete", 2, Duration::from_secs(20));
    let fixed = watch.event("round-complete");
    assert_eq!(fixed["result"]["outcome"], "success");
    assert!(
        fixed["withdrawn"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"]
                .as_str()
                .unwrap()
                .ends_with("entry/src/main/ets/pages/Index.ets")),
        "the previous diagnostic is withdrawn: {fixed}"
    );

    watch.interrupt();
    let status = watch.wait(Duration::from_secs(10));
    let (output, _stderr) = watch.finish();
    assert_eq!(status.code(), Some(3), "a cancelled watch exits nonzero");
    assert!(output.contains("watch-cancelled"), "{output}");
    assert!(
        fixture.process_log_lines().is_empty(),
        "the native watch ran an external tool: {:?}",
        fixture.process_log_lines()
    );
    for directory in ["build", ".hvigor"] {
        assert!(
            !fixture.project().join(directory).exists(),
            "watch created {directory}"
        );
    }
}

#[test]
fn an_incomplete_round_is_never_clean() {
    let fixture = Fixture::new();
    let missing_sdk = fixture.root_path().join("no-sdk");
    let mut args = fixture.watch_args(&["--json"]);
    // Replace the valid SDK root with a missing one.
    let last = args.len();
    args[last - 1] = missing_sdk.to_string_lossy().into_owned();
    let mut watch = fixture.spawn(args);

    watch.read_until("round-incomplete", Duration::from_secs(20));
    let event = watch.event("round-incomplete");
    assert_eq!(event["result"]["schema"], "hapx-check/3");
    assert_eq!(event["result"]["outcome"], "incomplete");
    assert_eq!(event["result"]["completeness"]["complete"], false);
    assert_eq!(event["result"]["context"]["sdk"]["status"], "missing");
    assert!(
        !watch.output().contains("round-complete"),
        "an incomplete round is never clean:\n{}",
        watch.output()
    );

    watch.interrupt();
    let status = watch.wait(Duration::from_secs(10));
    let _ = watch.finish();
    assert_eq!(status.code(), Some(3));
    assert!(fixture.process_log_lines().is_empty());
}

#[test]
fn a_broken_required_manifest_is_incomplete_and_recovers() {
    let fixture = Fixture::new();
    let mut watch = fixture.spawn(fixture.watch_args(&["--json"]));

    watch.read_until("round-complete", Duration::from_secs(20));
    fixture.write("entry/src/main/module.json5", "{ module: ");
    watch.read_until("round-incomplete", Duration::from_secs(20));
    let broken = watch.event("round-incomplete");
    assert_eq!(broken["result"]["outcome"], "incomplete");
    assert!(
        broken["result"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue.as_str().unwrap().contains("module.json5")),
        "{broken}"
    );

    fixture.write(
        "entry/src/main/module.json5",
        "{ module: { name: 'entry', type: 'entry' } }",
    );
    watch.read_until_count("round-complete", 2, Duration::from_secs(20));

    watch.interrupt();
    let status = watch.wait(Duration::from_secs(10));
    let _ = watch.finish();
    assert_eq!(status.code(), Some(3));
    assert!(fixture.process_log_lines().is_empty());
}

#[test]
fn jq_filters_each_event_and_text_mode_prints_the_same_framing() {
    let fixture = Fixture::new();
    let mut jq_watch = fixture.spawn(fixture.watch_args(&["--jq", ".event"]));

    jq_watch.read_until("watch-start", Duration::from_secs(20));
    jq_watch.read_until("round-complete", Duration::from_secs(20));
    jq_watch.interrupt();
    assert_eq!(jq_watch.wait(Duration::from_secs(10)).code(), Some(3));
    let (jq_output, _) = jq_watch.finish();
    assert!(jq_output.contains("watch-cancelled"), "{jq_output}");

    let mut text_watch = fixture.spawn(fixture.watch_args(&[]));
    text_watch.read_until("watch started:", Duration::from_secs(20));
    text_watch.read_until("round 1 complete: success", Duration::from_secs(20));
    text_watch.interrupt();
    assert_eq!(text_watch.wait(Duration::from_secs(10)).code(), Some(3));
    let (text_output, _) = text_watch.finish();
    assert!(text_output.contains("watch cancelled"), "{text_output}");
    assert!(fixture.process_log_lines().is_empty());
}

/// Text rounds stream a completed file's block while the round runs: it is
/// printed before the round's own label, once per round. A diagnostic that
/// survives an edit is printed again in the new round, which is the documented
/// cross-round contract.
#[test]
fn text_rounds_stream_diagnostics_once_and_repeat_across_rounds() {
    let fixture = Fixture::new();
    fixture.source(BROKEN_SOURCE);
    let mut watch = fixture.spawn(fixture.watch_args(&[]));

    watch.read_until("round 1 failed", Duration::from_secs(30));
    fixture.source(&format!("{BROKEN_SOURCE}// edit\n"));
    watch.read_until("round 2 failed", Duration::from_secs(30));
    watch.interrupt();
    assert_eq!(watch.wait(Duration::from_secs(10)).code(), Some(3));
    let (output, _) = watch.finish();

    let lines: Vec<&str> = output.lines().collect();
    let anchor_lines: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains("--> entry/src/main/ets/pages/Index.ets:1:24"))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        anchor_lines.len(),
        2,
        "one streamed block per round, never repeated inside a round: {output}"
    );
    let position = |needle: &str| {
        lines
            .iter()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("no {needle:?} in:\n{output}"))
    };
    let (round1_start, round1_end) = (position("round 1 start"), position("round 1 failed"));
    let (round2_start, round2_end) = (position("round 2 start"), position("round 2 failed"));
    assert!(
        round1_start < anchor_lines[0] && anchor_lines[0] < round1_end,
        "the block streams before the round closes: {output}"
    );
    assert!(
        round2_start < anchor_lines[1] && anchor_lines[1] < round2_end,
        "the next round streams its own block: {output}"
    );
    assert!(
        output.matches("error[1109]: Expression expected.").count() == 2,
        "one block per round: {output}"
    );
    assert!(fixture.process_log_lines().is_empty());
}

#[test]
fn create_delete_rename_resource_and_config_changes_trigger_rounds() {
    let fixture = Fixture::new();
    let mut watch = fixture.spawn(fixture.watch_args(&["--json"]));

    watch.read_until_count("round-complete", 1, Duration::from_secs(20));

    fixture.write("entry/src/main/ets/pages/Extra.ets", CLEAN_SOURCE);
    watch.read_until_count("round-complete", 2, Duration::from_secs(20));

    fs::rename(
        fixture.project().join("entry/src/main/ets/pages/Extra.ets"),
        fixture
            .project()
            .join("entry/src/main/ets/pages/Renamed.ets"),
    )
    .unwrap();
    watch.read_until_count("round-complete", 3, Duration::from_secs(20));

    fixture.write(
        "entry/src/main/resources/base/element/string.json",
        r#"{ "string": [{ "name": "greeting", "value": "hello" }] }"#,
    );
    watch.read_until_count("round-complete", 4, Duration::from_secs(20));

    fixture.write("build-profile.json5", &format!("{BUILD_PROFILE}\n"));
    watch.read_until_count("round-complete", 5, Duration::from_secs(20));

    fixture.write(
        "oh-package.json5",
        "{ name: 'watch-fixture', version: '1.0.0', dependencies: {} }\n",
    );
    watch.read_until_count("round-complete", 6, Duration::from_secs(20));

    fs::remove_file(
        fixture
            .project()
            .join("entry/src/main/ets/pages/Renamed.ets"),
    )
    .unwrap();
    watch.read_until_count("round-complete", 7, Duration::from_secs(20));

    watch.interrupt();
    assert_eq!(watch.wait(Duration::from_secs(10)).code(), Some(3));
    let (output, _) = watch.finish();
    let events = output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .collect::<Vec<_>>();
    let completes = events
        .iter()
        .filter(|event| event["event"] == "round-complete")
        .collect::<Vec<_>>();
    let starts = events
        .iter()
        .filter(|event| event["event"] == "round-start")
        .collect::<Vec<_>>();
    assert_eq!(
        completes.len(),
        7,
        "one initial round plus six change rounds: {output}"
    );
    assert_eq!(starts.len(), 7, "{output}");
    assert_eq!(starts[0]["trigger"], "initial");
    for start in &starts[1..] {
        assert_eq!(start["trigger"], "changes", "{start}");
    }
    for event in &completes {
        assert_eq!(event["result"]["schema"], "hapx-check/3");
        assert_eq!(event["result"]["outcome"], "success");
    }
    assert!(fixture.process_log_lines().is_empty());
}

#[test]
fn rapid_changes_are_coalesced_into_one_round() {
    let fixture = Fixture::new();
    let mut watch = fixture.spawn(fixture.watch_args(&["--json"]));
    watch.read_until_count("round-complete", 1, Duration::from_secs(20));

    for index in 0..5 {
        let path = fixture.project().join("entry/src/main/ets/pages/Index.ets");
        let mut source = fs::read_to_string(&path).unwrap();
        source.push_str(&format!("\n// burst {index}\n"));
        fs::write(&path, source).unwrap();
    }
    watch.read_until_count("round-complete", 2, Duration::from_secs(20));
    // The production debounce is 120ms; 1.5s of quiet tolerates scheduler
    // jitter while still catching a second (uncoalesced) round.
    watch.assert_quiet("\"round-start\"", Duration::from_millis(1_500));

    watch.interrupt();
    assert_eq!(watch.wait(Duration::from_secs(10)).code(), Some(3));
    let (output, _) = watch.finish();
    assert!(
        output.matches("\"event\":\"round-complete\"").count() == 2,
        "the burst is coalesced into one additional round: {output}"
    );
}

#[test]
fn a_watch_round_writes_nothing_to_the_project() {
    let fixture = Fixture::new();
    let before = snapshot(&fixture.project());
    let mut watch = fixture.spawn(fixture.watch_args(&["--json"]));

    watch.read_until_count("round-complete", 1, Duration::from_secs(20));
    watch.interrupt();
    assert_eq!(watch.wait(Duration::from_secs(10)).code(), Some(3));
    let _ = watch.finish();

    assert_eq!(
        snapshot(&fixture.project()),
        before,
        "a watch round must not write sources, lockfiles or installed packages"
    );
    assert!(fixture.process_log_lines().is_empty());
}

#[test]
fn short_watch_prints_locations_only_and_fail_on_none_keeps_diagnostics() {
    let fixture = Fixture::new();
    fixture.source(BROKEN_SOURCE);

    let mut short = fixture.spawn(fixture.watch_args(&["--short"]));
    short.read_until("round 1 failed:", Duration::from_secs(20));
    short.interrupt();
    assert_eq!(short.wait(Duration::from_secs(10)).code(), Some(3));
    let (short_output, _) = short.finish();
    assert!(
        short_output.contains("entry/src/main/ets/pages/Index.ets:1:"),
        "{short_output}"
    );
    assert!(
        !short_output.contains("Expression expected."),
        "--watch --short prints locations only: {short_output}"
    );

    let mut none = fixture.spawn(fixture.watch_args(&["--json", "--fail-on", "none"]));
    none.read_until("round-complete", Duration::from_secs(20));
    let event = none.event("round-complete");
    assert_eq!(event["result"]["outcome"], "success");
    assert!(
        !event["result"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty(),
        "--fail-on none keeps the diagnostics in the result: {event}"
    );
    none.interrupt();
    assert_eq!(none.wait(Duration::from_secs(10)).code(), Some(3));
    let _ = none.finish();
    assert!(fixture.process_log_lines().is_empty());
}

/// A real in-round cancellation: spawn the actual binary on a large project,
/// wait for `round-start`, then deliver SIGINT while the round is executing.
///
/// This exercises the production path, not a mocked result: `execute`'s token
/// pre-check, `NativeAnalysis` handing `interrupt::token()` to
/// `CheckSession::new_with_cancellation`, the in-round `cancelled` report (or
/// the pre-analysis stop), the `round-cancelled` mapping and the exit-3
/// `watch-cancelled` framing.
/// A Ctrl-C during a real watch writes a performance report whose end state is
/// the checker's own interrupted status, not `completed`.
///
/// This is the production path a unit test cannot reach: `hapx check` installs
/// its *own* cooperative `SIGINT` handler after the capture did, so the capture's
/// sampler must read the checker's flag and the report must keep the checker's
/// exit code (`3`) instead of re-raising.
#[test]
fn a_cancelled_watch_writes_an_interrupted_performance_report() {
    let fixture = Fixture::new();
    let report = fixture.root_path().join("watch-report.zip");
    let mut watch = fixture.spawn(fixture.watch_args(&[
        "--perf-record=memory",
        "--perf-output",
        report.to_str().unwrap(),
    ]));

    watch.read_until("watch started:", Duration::from_secs(20));
    watch.interrupt();
    let status = watch.wait(Duration::from_secs(15));
    let (output, stderr) = watch.finish();
    assert_eq!(status.code(), Some(3), "a cancelled watch exits 3");
    assert!(output.contains("cancelled"), "{output}");
    assert!(
        stderr.contains(&report.display().to_string()),
        "the capture names the report on stderr: {stderr}"
    );

    let manifest = common::manifest(&report);
    assert_eq!(manifest["end"]["reason"], "interrupted");
    assert_eq!(
        manifest["end"]["exit_code"], 3,
        "the checker keeps its own status"
    );
    assert!(
        manifest["end"]["signal"].is_null(),
        "the cooperative handler owns the exit, so no signal ended the process"
    );
    assert_eq!(
        manifest["capture"]["enabled"],
        serde_json::json!(["memory"])
    );
}

#[test]
fn a_real_round_start_cancellation_emits_round_cancelled() {
    let fixture = Fixture::new();
    // A large target set keeps the first native round running long enough for
    // the harness to observe `round-start` and deliver SIGINT. 5_000 small
    // files are the reviewer's working recipe and take well over the signal
    // round-trip on both macOS and Linux.
    for index in 0..5_000 {
        fixture.write(
            &format!("entry/src/main/ets/pages/bulk/f{index:04}.ets"),
            "const value = 1;\n",
        );
    }

    let mut watch = fixture.spawn(fixture.watch_args(&["--json"]));
    watch.read_until("round-start", Duration::from_secs(60));
    watch.interrupt();
    watch.read_until("round-cancelled", Duration::from_secs(60));

    let cancelled = watch.event("round-cancelled");
    assert_eq!(cancelled["schema"], "hapx-check-watch/2");
    assert_eq!(cancelled["event"], "round-cancelled");
    assert_eq!(cancelled["round"], 1);
    assert_eq!(cancelled["generation"], 1);
    assert_eq!(cancelled["result"]["schema"], "hapx-check/3");
    assert_eq!(cancelled["result"]["outcome"], "incomplete");
    assert_eq!(cancelled["result"]["completeness"]["complete"], false);
    assert_eq!(cancelled["withdrawn"], serde_json::json!([]));
    assert!(
        cancelled["result"]["reason"]
            .as_str()
            .unwrap()
            .contains("cancel"),
        "the round says it was cancelled: {cancelled}"
    );

    watch.read_until("watch-cancelled", Duration::from_secs(60));
    assert_eq!(watch.wait(Duration::from_secs(30)).code(), Some(3));
    let (output, _) = watch.finish();
    assert!(
        !output.contains("\"event\":\"round-complete\""),
        "a cancelled first round is never complete: {output}"
    );
    assert!(output.contains("watch-cancelled"), "{output}");
    assert!(
        fixture.process_log_lines().is_empty(),
        "the native cancellation path ran a tool: {:?}",
        fixture.process_log_lines()
    );
}

#[test]
fn a_watch_round_reports_configuration_diagnostics() {
    let fixture = Fixture::new();
    let mut watch = fixture.spawn(fixture.watch_args(&["--json"]));
    watch.read_until("round-complete", Duration::from_secs(20));

    fixture.write("entry/build-profile.json5", "{ modules: [");
    watch.read_until("round-failed", Duration::from_secs(20));
    let event = watch.event("round-failed");
    let diagnostics = event["result"]["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["path"] == "entry/build-profile.json5"
                && diagnostic["source"] == "json5"
                && diagnostic["rule"]
                    .as_str()
                    .unwrap()
                    .starts_with("config.json5-")
        }),
        "the watch round carries the module build-profile diagnostic: {event}"
    );
    assert!(
        event["result"]["coverage"]["config"]["files"]
            .as_u64()
            .unwrap()
            >= 1,
        "{event}"
    );

    watch.interrupt();
    assert_eq!(watch.wait(Duration::from_secs(10)).code(), Some(3));
    let _ = watch.finish();
    assert!(fixture.process_log_lines().is_empty());
}

#[test]
fn a_watch_round_reports_resource_configuration_diagnostics() {
    let fixture = Fixture::new();
    let mut watch = fixture.spawn(fixture.watch_args(&["--json"]));
    watch.read_until("round-complete", Duration::from_secs(20));

    fixture.write("entry/src/main/resources/base/element/string.json", "{");
    watch.read_until("round-failed", Duration::from_secs(20));
    let event = watch.event("round-failed");
    assert!(
        event["result"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"]
                == "entry/src/main/resources/base/element/string.json"
                && diagnostic["source"] == "json5"),
        "{event}"
    );

    watch.interrupt();
    assert_eq!(watch.wait(Duration::from_secs(10)).code(), Some(3));
    let _ = watch.finish();
    assert!(fixture.process_log_lines().is_empty());
}

#[test]
fn a_watch_round_re_resolves_the_product_module_scope() {
    let fixture = Fixture::new();
    fixture.write(
        "build-profile.json5",
        r#"{
  "app": {
    "products": [{ "name": "default", "compileSdkVersion": "5.0.0(12)", "compatibleSdkVersion": "5.0.0(12)" }, { "name": "tablet" }],
    "buildModeSet": [{ "name": "debug" }]
  },
  "modules": [
    { "name": "entry", "srcPath": "./entry", "targets": [{ "name": "default", "applyToProducts": ["default"] }] },
    { "name": "tablet_only", "srcPath": "./tablet_only", "targets": [{ "name": "default", "applyToProducts": ["tablet"] }] }
  ]
}"#,
    );
    fixture.write(
        "tablet_only/src/main/module.json5",
        "{ module: { name: 'tablet_only', type: 'har' } }",
    );
    fixture.write(
        "tablet_only/oh-package.json5",
        "{ name: 'tablet_only', version: '1.0.0', dependencies: {} }",
    );
    fixture.write("tablet_only/src/main/ets/pages/Index.ets", CLEAN_SOURCE);

    let mut watch = fixture.spawn(fixture.watch_args(&["--json"]));
    watch.read_until("round-complete", Duration::from_secs(20));

    // An error in the unselected product's exclusive source does not fail the
    // default selection, even though the round is re-planned.
    fixture.write("tablet_only/src/main/ets/pages/Index.ets", BROKEN_SOURCE);
    watch.read_until("round-complete", Duration::from_secs(20));
    let event = watch.event("round-complete");
    assert!(
        !event["result"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"]
                .as_str()
                .unwrap()
                .starts_with("tablet_only/")),
        "{event}"
    );

    // Make tablet_only part of the selected product: the next round re-resolves
    // the selection and must analyse the broken source.
    fixture.write(
        "build-profile.json5",
        r#"{
  "app": {
    "products": [{ "name": "default", "compileSdkVersion": "5.0.0(12)", "compatibleSdkVersion": "5.0.0(12)" }, { "name": "tablet" }],
    "buildModeSet": [{ "name": "debug" }]
  },
  "modules": [
    { "name": "entry", "srcPath": "./entry", "targets": [{ "name": "default", "applyToProducts": ["default"] }] },
    { "name": "tablet_only", "srcPath": "./tablet_only", "targets": [{ "name": "default", "applyToProducts": ["default"] }] }
  ]
}"#,
    );
    watch.read_until("round-failed", Duration::from_secs(20));
    let event = watch.event("round-failed");
    assert_eq!(
        event["result"]["coverage"]["analysisModules"],
        serde_json::json!(["entry", "tablet_only"])
    );
    assert!(
        event["result"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["path"]
                .as_str()
                .unwrap()
                .starts_with("tablet_only/")),
        "{event}"
    );

    watch.interrupt();
    assert_eq!(watch.wait(Duration::from_secs(10)).code(), Some(3));
    let _ = watch.finish();
    assert!(fixture.process_log_lines().is_empty());
}

/// A create and a write inside the watcher's debounce arrive as one `Changed`
/// event. The round must still enumerate the new file: a changed path the last
/// enumeration never counted is project-level, never an ordinary edit, and the
/// round's coverage and diagnostics must agree with a fresh run over the same
/// tree.
#[test]
fn a_source_created_and_rewritten_within_the_debounce_is_a_new_target() {
    let fixture = Fixture::new();
    let mut watch = fixture.spawn(fixture.watch_args(&["--json"]));
    watch.read_until_count("round-complete", 1, Duration::from_secs(20));

    // Two writes inside one debounce window: the accumulator keeps the last
    // event for the path, so the round sees `Changed` for a file no enumeration
    // has ever seen.
    fixture.write("entry/src/main/ets/pages/Extra.ets", CLEAN_SOURCE);
    fixture.write("entry/src/main/ets/pages/Extra.ets", BROKEN_SOURCE);

    watch.read_until("Extra.ets", Duration::from_secs(20));
    let events = watch.events();
    let round = events
        .iter()
        .rev()
        .find(|event| {
            matches!(
                event["event"].as_str(),
                Some("round-complete" | "round-failed" | "round-incomplete" | "round-cancelled")
            ) && event["result"]["diagnostics"]
                .as_array()
                .is_some_and(|diagnostics| {
                    diagnostics.iter().any(|diagnostic| {
                        diagnostic["path"]
                            .as_str()
                            .is_some_and(|path| path.ends_with("Extra.ets"))
                    })
                })
        })
        .unwrap_or_else(|| {
            panic!(
                "no executed round reports the new file; output so far:\n{}",
                events
                    .iter()
                    .map(serde_json::Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        });
    assert_eq!(
        round["result"]["coverage"]["targets"], 2,
        "the new file joins the target set: {round}"
    );
    assert_eq!(
        round["result"]["coverage"]["checked"], 2,
        "every target of the round is checked: {round}"
    );
    assert_eq!(
        round["result"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|diagnostic| diagnostic["path"]
                .as_str()
                .is_some_and(|path| path.ends_with("Extra.ets"))
                && diagnostic["severity"] == "error")
            .count(),
        1,
        "the new file's syntax error is reported exactly once: {round}"
    );

    watch.interrupt();
    assert_eq!(watch.wait(Duration::from_secs(10)).code(), Some(3));
    let (output, _) = watch.finish();
    assert!(output.contains("watch-cancelled"), "{output}");
    assert!(fixture.process_log_lines().is_empty());
}

/// A failed batch read is a fact about an input, not about one round. Until the
/// input is readable again, an ordinary edit to another file must not make the
/// round complete: the watch would otherwise report a clean result over a
/// target it knows it cannot read.
#[test]
fn a_known_unreadable_input_keeps_the_next_round_incomplete() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new();
    let mut watch = fixture.spawn(fixture.watch_args(&["--json"]));
    watch.read_until_count("round-complete", 1, Duration::from_secs(20));

    // A second target that does not import the first, so a later edit names a
    // file the unreadable input cannot influence.
    fixture.write("entry/src/main/ets/pages/Other.ets", CLEAN_SOURCE);
    watch.read_until_count("\"completeness\"", 2, Duration::from_secs(20));

    let index = fixture.project().join("entry/src/main/ets/pages/Index.ets");
    let mut permissions = fs::metadata(&index).unwrap().permissions();
    let original = permissions.clone();
    permissions.set_mode(0o000);
    fs::set_permissions(&index, permissions).unwrap();
    // `touch` reports the change without needing to open the file for writing.
    let touched = Command::new("touch").arg(&index).status().unwrap();
    assert!(touched.success(), "touch reports the unreadable target");

    // The round whose batch cannot read the target is incomplete.
    watch.read_until_count("\"inputFailures\":1", 1, Duration::from_secs(20));

    // An ordinary edit to the other file must not close the gap.
    fixture.write("entry/src/main/ets/pages/Other.ets", BROKEN_SOURCE);
    // The error diagnostic is what makes this round the other file's round: the
    // coverage listing alone appears in every earlier result too.
    watch.read_until_count("\"severity\":\"error\"", 1, Duration::from_secs(20));

    let events = watch.events();
    let round = events
        .iter()
        .rev()
        .find(|event| {
            is_outcome(event)
                && event["result"]["diagnostics"]
                    .as_array()
                    .is_some_and(|diagnostics| {
                        diagnostics.iter().any(|diagnostic| {
                            diagnostic["path"]
                                .as_str()
                                .is_some_and(|path| path.ends_with("Other.ets"))
                        })
                    })
        })
        .expect("a round reports the edit to the other file");
    assert_eq!(
        round["result"]["completeness"]["complete"], false,
        "a known unreadable input keeps the round incomplete: {round}"
    );
    assert!(
        round["result"]["coverage"]["inputFailures"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "{round}"
    );
    let index_entry = round["result"]["coverage"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| {
            file["path"]
                .as_str()
                .is_some_and(|path| path.ends_with("Index.ets"))
        })
        .expect("the target is still part of the coverage report");
    assert_eq!(
        index_entry["status"], "unreadable",
        "the target is reported unreadable, not checked from older text: {round}"
    );
    assert_eq!(
        round["result"]["coverage"]["checked"], 1,
        "the unreadable target is not counted as checked: {round}"
    );

    // Restoring the input recovers the watch to a complete round.
    let outcomes = events.iter().filter(|event| is_outcome(event)).count();
    fs::set_permissions(&index, original).unwrap();
    fixture.write("entry/src/main/ets/pages/Index.ets", CLEAN_SOURCE);
    watch.read_until_count("\"completeness\"", outcomes + 1, Duration::from_secs(20));
    let events = watch.events();
    let round = events
        .iter()
        .rev()
        .find(|event| is_outcome(event))
        .expect("the recovered round ran");
    assert_eq!(
        round["result"]["completeness"]["complete"], true,
        "a readable input makes the round complete again: {round}"
    );
    assert_eq!(round["result"]["coverage"]["checked"], 2, "{round}");

    watch.interrupt();
    assert_eq!(watch.wait(Duration::from_secs(10)).code(), Some(3));
    let _ = watch.finish();
    assert!(fixture.process_log_lines().is_empty());
}

/// Whether `event` is one of the four per-round outcome events.
fn is_outcome(event: &serde_json::Value) -> bool {
    matches!(
        event["event"].as_str(),
        Some("round-complete" | "round-failed" | "round-incomplete" | "round-cancelled")
    )
}
