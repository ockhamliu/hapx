// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx code` end-to-end contract tests.
//!
//! Every test builds a temporary HarmonyOS project (and, for the default
//! backend, a fake DevEco toolchain whose Node executable is the
//! `lsp-test-server` fixture) below one temporary directory. Nothing reads the
//! user's home, a real DevEco installation or the network. The fixture records
//! every LSP message it receives under `HAPX_MOCK_TRACE`, which is how the
//! DevEco tests assert the actual handshake, `didOpen` text and wire position.

use std::{
    io::Write as _,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

#[path = "support/lsp_fixture.rs"]
mod lsp_fixture;

use serde_json::Value;

use arkts_lsp_test_support::sdk_fixture::{PAGE_REL, SdkFixture};

const UTIL: &str = "entry/src/main/ets/pages/Util.ets";
const PAGE: &str = "entry/src/main/ets/pages/Index.ets";
const PAGE_TEXT: &str = "import { answer } from './Util';\nconst total = answer;\n";
const UTIL_TEXT: &str = "export const answer = 42;\n";

#[derive(Debug, PartialEq, Eq)]
enum TraceWaitStep {
    Wait,
    SlowStartup,
    Timeout(&'static str),
}

struct TraceWait {
    started: Instant,
    initialized: Option<Instant>,
    warned: bool,
}

impl TraceWait {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            initialized: None,
            warned: false,
        }
    }

    fn observe(&mut self, now: Instant, initialized: bool) -> TraceWaitStep {
        if self.initialized.is_none() && now >= self.started + Duration::from_secs(300) {
            return TraceWaitStep::Timeout("startup before initialize");
        }
        let was_starting = self.initialized.is_none();
        if was_starting && initialized {
            self.initialized = Some(now);
        }
        if self
            .initialized
            .is_some_and(|ready| now >= ready + Duration::from_secs(10))
        {
            return TraceWaitStep::Timeout("query after initialize");
        }
        if was_starting && !self.warned && now >= self.started + Duration::from_secs(12) {
            self.warned = true;
            return TraceWaitStep::SlowStartup;
        }
        TraceWaitStep::Wait
    }
}

#[test]
fn trace_wait_separates_startup_warning_and_ceiling_from_the_query_deadline() {
    let start = Instant::now();
    let mut startup = TraceWait::new(start);
    assert_eq!(
        startup.observe(start + Duration::from_secs(11), false),
        TraceWaitStep::Wait
    );
    assert_eq!(
        startup.observe(start + Duration::from_secs(12), false),
        TraceWaitStep::SlowStartup
    );
    assert_eq!(
        startup.observe(start + Duration::from_secs(13), false),
        TraceWaitStep::Wait
    );
    assert_eq!(
        startup.observe(start + Duration::from_secs(300), true),
        TraceWaitStep::Timeout("startup before initialize")
    );
    let mut query = TraceWait::new(start);
    assert_eq!(
        query.observe(start + Duration::from_secs(20), true),
        TraceWaitStep::SlowStartup
    );
    assert_eq!(
        query.observe(start + Duration::from_secs(29), true),
        TraceWaitStep::Wait
    );
    assert_eq!(
        query.observe(start + Duration::from_secs(30), true),
        TraceWaitStep::Timeout("query after initialize")
    );
}

#[test]
fn trace_wait_reports_an_early_child_exit_with_its_output() {
    let fixture = Fixture::new("code-normal", false);
    let failure = std::panic::catch_unwind(|| {
        let child = Command::new(env!("CARGO_BIN_EXE_hapx"))
            .arg("--version")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        fixture.wait_for_trace("never-sent", child)
    })
    .expect_err("a child that exits before initialize cannot satisfy the barrier");
    let message = failure
        .downcast_ref::<String>()
        .map(String::as_str)
        .unwrap();
    assert!(message.contains("status before cleanup: Some"));
    assert!(message.contains("stdout: hapx"));
    assert!(message.contains("stderr:"));
}

struct Fixture {
    _temp: tempfile::TempDir,
    project: PathBuf,
    sdk: PathBuf,
    home: PathBuf,
    trace: PathBuf,
}

impl Fixture {
    fn new(mode: &str, toolchain: bool) -> Self {
        Self::with_files(mode, toolchain, &[(UTIL, UTIL_TEXT), (PAGE, PAGE_TEXT)])
    }

    fn with_files(mode: &str, toolchain: bool, files: &[(&str, &str)]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let project = root.join("project");
        let sdk = root.join("sdk");
        let home = root.join("home");
        let trace = root.join("trace.jsonl");
        let mut fixture = SdkFixture::new()
            .with_roots(project.clone(), sdk.clone())
            .project_file(
                "AppScope/app.json5",
                "{ \"app\": { \"bundleName\": \"com.example.demo\" } }\n",
            )
            .project_file("mock-mode.txt", format!("{mode}\n"));
        for (relative, text) in files {
            fixture = fixture.project_file(relative, *text);
        }
        fixture.materialize_at(&project, &sdk).unwrap();
        std::fs::create_dir_all(&sdk).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        if toolchain {
            install_toolchain(&home, &lsp_fixture::binary(), true);
        }
        Self {
            _temp: temp,
            project,
            sdk,
            home,
            trace,
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.project.join(relative)
    }

    fn page(&self) -> PathBuf {
        self.path(PAGE_REL)
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with_stdin(args, None)
    }

    fn run_with_stdin(&self, args: &[&str], stdin: Option<&str>) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
        command
            .args(args)
            .current_dir(&self.project)
            .env("HAPX_HOME", &self.home)
            .env("HAPX_MOCK_TRACE", &self.trace)
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_DATA_DIR")
            .env_remove("HAPX_STATE_DIR")
            .env_remove("HAPX_CACHE_DIR")
            .env_remove("HAPX_RUNTIME_DIR");
        if stdin.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(stdin) = stdin {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(stdin.as_bytes())
                .unwrap();
        }
        child.wait_with_output().unwrap()
    }

    fn trace(&self) -> Vec<Value> {
        let Ok(text) = std::fs::read_to_string(&self.trace) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn wait_for_trace(&self, method: &str, mut child: Child) -> Child {
        // Cargo preparation has finished in Fixture::new before this clock starts.
        // Match lsp_process's startup policy; only the post-initialize query gets 10s.
        let mut wait = TraceWait::new(Instant::now());
        loop {
            let trace = self.trace();
            let status = child.try_wait().expect("inspect the query child");
            let initialized = trace
                .iter()
                .any(|message| message.get("method").and_then(Value::as_str) == Some("initialize"));
            let step = wait.observe(Instant::now(), initialized);
            if status.is_none() && step == TraceWaitStep::SlowStartup {
                eprintln!(
                    "slow query-test startup: child {} is alive but initialize took at least 12s",
                    child.id()
                );
            }
            if status.is_none()
                && initialized
                && !matches!(step, TraceWaitStep::Timeout(_))
                && trace
                    .iter()
                    .any(|message| message.get("method").and_then(Value::as_str) == Some(method))
            {
                return child;
            }
            if status.is_some() || matches!(step, TraceWaitStep::Timeout(_)) {
                if status.is_none() {
                    child
                        .kill()
                        .expect("stop the query child after a trace timeout");
                }
                let output = child
                    .wait_with_output()
                    .expect("reap the failed query child");
                panic!(
                    "the live mock never recorded {method}; status before cleanup: {status:?}; phase: {step:?}; final status: {}; trace: {trace:?}\nstdout: {}\nstderr: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    fn mock_pid(&self) -> u32 {
        self.trace()
            .iter()
            .find(|message| message.get("method").and_then(Value::as_str) == Some("__spawn__"))
            .and_then(|message| message.get("pid"))
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .expect("the mock server recorded its pid")
    }
}

fn install_toolchain(home: &Path, mock: &Path, with_sdk: bool) {
    let ide = home.join("data/toolchains/api-6.0-ide-1.0/ide");
    let node = ide.join("tools/node/bin/node");
    std::fs::create_dir_all(node.parent().unwrap()).unwrap();
    std::fs::copy(mock, &node).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&node).unwrap().permissions();
        permissions.set_mode(permissions.mode() | 0o111);
        std::fs::set_permissions(&node, permissions).unwrap();
    }
    let entry = ide.join("plugins/openharmony/ace-server/out/standardIndex/index.js");
    std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
    std::fs::write(entry, "// the fixture ignores its arguments").unwrap();
    if with_sdk {
        let sdk = ide.join("sdk/default");
        std::fs::create_dir_all(&sdk).unwrap();
        std::fs::write(
            sdk.join("sdk-pkg.json"),
            "{\"data\":{\"version\":\"6.0\"}}\n",
        )
        .unwrap();
    }
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not JSON ({error}):\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A path as a query document reports it: canonicalized fixtures keep the
/// Windows verbatim prefix, while the document's lexical identity is the plain
/// drive spelling.
fn reported(path: &Path) -> String {
    arkts_lsp::text::normalize_path_spelling(path)
        .display()
        .to_string()
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[test]
fn native_definition_resolves_cross_file_and_reports_the_content_digest() {
    let fixture = Fixture::new("code-normal", false);
    let output = fixture.run(&[
        "code",
        "definition",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["schema"], "hapx-code-query/1");
    assert_eq!(document["query"], "definition");
    assert_eq!(document["backend"], "native");
    assert_eq!(document["mode"], "standalone");
    assert_eq!(document["status"], "ok");
    assert_eq!(document["complete"], true);
    assert_eq!(document["content"]["source"], "disk");
    assert_eq!(document["content"]["bytes"], PAGE_TEXT.len());
    assert_eq!(
        document["content"]["sha256"].as_str().unwrap().len(),
        64,
        "the content digest is a sha256"
    );
    let locations = document["result"]["locations"].as_array().unwrap();
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0]["file"], reported(&fixture.path(UTIL)));
    assert_eq!(locations[0]["range"]["start"]["line"], 1);
    assert_eq!(locations[0]["range"]["start"]["column"], 14);
}

/// The default DevEco backend cannot apply `--lang`; the refusal is a usage
/// error that names the native opt-in instead of silently ignoring the flag.
#[test]
fn explicit_language_mode_requires_the_native_code_backend() {
    let fixture = Fixture::new("code-normal", false);
    let page = fixture.page().display().to_string();
    let output = fixture.run(&["--lang", "ets-static", "code", "symbols", &page, "--json"]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("DevEco language server"),
        "{}",
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("--experimental"),
        "the refusal names the native opt-in: {}",
        stderr(&output)
    );
    assert!(
        output.stdout.is_empty(),
        "a usage error writes no result document: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

/// The native backend accepts the explicit grammar and still answers a symbol
/// query; the mode is forwarded to its shared-host initialize rather than
/// rejected with the DevEco backend.
#[test]
fn explicit_language_mode_is_accepted_by_the_native_code_backend() {
    let fixture = Fixture::new("code-normal", false);
    let output = fixture.run(&[
        "--lang",
        "ets-static",
        "code",
        "symbols",
        &fixture.page().display().to_string(),
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "ok");
    assert_eq!(document["result"]["type"], "symbols");
}

#[test]
fn native_hover_and_symbols_use_the_shared_query_contract() {
    let fixture = Fixture::new("code-normal", false);
    let hover = fixture.run(&[
        "code",
        "hover",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(hover.status.code(), Some(0), "{}", stderr(&hover));
    let document = json(&hover);
    assert_eq!(document["status"], "ok");
    assert_eq!(document["result"]["type"], "hover");
    assert!(
        document["result"]["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("answer")
    );

    let symbols = fixture.run(&[
        "code",
        "symbols",
        &fixture.page().display().to_string(),
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(symbols.status.code(), Some(0), "{}", stderr(&symbols));
    let document = json(&symbols);
    assert_eq!(document["status"], "ok");
    assert_eq!(document["result"]["type"], "symbols");
    let names: Vec<&str> = document["result"]["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|symbol| symbol["name"].as_str())
        .collect();
    assert!(names.contains(&"total"), "{names:?}");
}

#[test]
fn native_empty_results_are_explicit_and_exit_zero() {
    let fixture = Fixture::new("code-normal", false);
    let hover = fixture.run(&[
        "code",
        "hover",
        &fixture.page().display().to_string(),
        "--at",
        "1:1",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(hover.status.code(), Some(0), "{}", stderr(&hover));
    let document = json(&hover);
    assert_eq!(document["status"], "empty");
    assert_eq!(document["complete"], true);
    assert!(document["result"].is_null());

    let definition = fixture.run(&[
        "code",
        "definition",
        &fixture.page().display().to_string(),
        "--at",
        "2:1",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(definition.status.code(), Some(0), "{}", stderr(&definition));
    let document = json(&definition);
    assert_eq!(document["status"], "empty");
    assert_eq!(document["result"]["locations"], serde_json::json!([]));

    let empty = fixture.path("entry/src/main/ets/pages/Empty.ets");
    std::fs::write(&empty, "// only a comment\n").unwrap();
    let symbols = fixture.run(&[
        "code",
        "symbols",
        &empty.display().to_string(),
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(symbols.status.code(), Some(0), "{}", stderr(&symbols));
    let document = json(&symbols);
    assert_eq!(document["status"], "empty");
    assert_eq!(document["complete"], true);
    assert_eq!(document["result"]["symbols"], serde_json::json!([]));
}

#[test]
fn native_config_documents_use_the_detached_outline() {
    let fixture = Fixture::new("code-normal", false);
    // A valid JSON5 configuration document has no source parse entry; the
    // feature binds it through `Semantics::detached_scope`. Its outline is
    // empty, which is an explicit complete answer, not a failed query.
    let app = fixture.path("AppScope/app.json5");
    let output = fixture.run(&[
        "code",
        "symbols",
        &app.display().to_string(),
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "empty");
    assert_eq!(document["complete"], true);
    assert_eq!(document["result"]["symbols"], serde_json::json!([]));

    // The same non-source path with a detached-scope outline (the feature
    // parses a configuration document's text directly) must produce symbols,
    // not `symbols-unavailable`.
    let outline = fixture.path("AppScope/outline.json5");
    std::fs::write(
        &outline,
        "const value = 1;\nfunction greet(name: string): string { return name; }\n",
    )
    .unwrap();
    let output = fixture.run(&[
        "code",
        "symbols",
        &outline.display().to_string(),
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "ok");
    assert_eq!(document["complete"], true);
    let names: Vec<&str> = document["result"]["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|symbol| symbol["name"].as_str())
        .collect();
    assert!(names.contains(&"value"), "{names:?}");
    assert!(names.contains(&"greet"), "{names:?}");
}

#[test]
fn native_unicode_crlf_positions_are_scalar_based() {
    let unicode = "const s = \"😀\"; const target = 1;\r\nconst again = target;\r\n";
    let fixture = Fixture::with_files("code-normal", false, &[(PAGE, unicode)]);
    let definition = fixture.run(&[
        "code",
        "definition",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(definition.status.code(), Some(0), "{}", stderr(&definition));
    let document = json(&definition);
    assert_eq!(document["status"], "ok");
    let location = &document["result"]["locations"][0];
    assert_eq!(location["range"]["start"]["line"], 1);
    assert_eq!(location["range"]["start"]["column"], 22);
    assert_eq!(location["protocolRange"]["start"]["character"], 22);
}

#[test]
fn native_out_of_bounds_positions_exit_two_with_no_stdout() {
    let fixture = Fixture::new("code-normal", false);
    let output = fixture.run(&[
        "code",
        "hover",
        &fixture.page().display().to_string(),
        "--at",
        "99:1",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
    ]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    assert!(stderr(&output).contains("outside the file"));
}

#[test]
fn native_stdin_overlay_is_one_shot_and_does_not_touch_disk() {
    let fixture = Fixture::with_files("code-normal", false, &[(PAGE, "const a = 1;\n")]);
    let overlay = "const a = 1;\nconst b = a;\nconst c = b;\n";
    let output = fixture.run_with_stdin(
        &[
            "code",
            "definition",
            &fixture.page().display().to_string(),
            "--at",
            "3:11",
            "--experimental",
            "--sdk-root",
            &fixture.sdk.display().to_string(),
            "--content-stdin",
            "--json",
        ],
        Some(overlay),
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["content"]["source"], "stdin");
    assert_eq!(document["content"]["bytes"], overlay.len());
    assert_eq!(
        document["result"]["locations"][0]["range"]["start"]["line"],
        2
    );
    assert_eq!(
        std::fs::read_to_string(fixture.page()).unwrap(),
        "const a = 1;\n",
        "the overlay is not written to disk"
    );
}

#[test]
fn native_incomplete_snapshot_is_reported_not_hidden() {
    let fixture = Fixture::new("code-normal", false);
    std::fs::write(
        fixture.path("entry/src/main/ets/pages/Bad.ets"),
        [0xff, 0xfe, b' '],
    )
    .unwrap();
    let output = fixture.run(&[
        "code",
        "references",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "incomplete");
    assert_eq!(document["complete"], false);
    assert!(
        document["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning["code"] == "project-input-failures")
    );
}

#[test]
fn deveco_session_initializes_opens_the_file_queries_and_shuts_down() {
    let fixture = Fixture::new("code-normal", true);
    let output = fixture.run(&[
        "code",
        "hover",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["backend"], "deveco");
    assert_eq!(document["status"], "ok");
    assert_eq!(document["positionEncoding"], "utf-16");
    assert_eq!(document["result"]["contents"]["value"], "mock hover");
    let trace = fixture.trace();
    let methods: Vec<&str> = trace
        .iter()
        .filter_map(|message| message.get("method").and_then(Value::as_str))
        .collect();
    for expected in [
        "initialize",
        "initialized",
        "textDocument/didOpen",
        "textDocument/hover",
        "shutdown",
        "exit",
    ] {
        assert!(
            methods.contains(&expected),
            "missing {expected}: {methods:?}"
        );
    }
    let initialize = trace
        .iter()
        .find(|message| message["method"] == "initialize")
        .unwrap();
    let options = &initialize["params"]["initializationOptions"]["hapx"];
    assert_eq!(options["toolchain"]["name"], "api-6.0-ide-1.0");
    assert_eq!(options["toolchain"]["sdk"], "6.0");
    assert_eq!(options["project"]["modules"], serde_json::json!(["entry"]));
    assert_eq!(options["project"]["bundleName"], "com.example.demo");
    let spawn = trace
        .iter()
        .find(|message| message["method"] == "__spawn__")
        .unwrap();
    let args = spawn["args"].as_array().unwrap();
    assert!(
        args.iter().any(|arg| arg
            .as_str()
            .is_some_and(|arg| arg.starts_with("--projectPath="))),
        "the project path is explicit: {args:?}"
    );
    assert!(
        args.iter().any(|arg| arg
            .as_str()
            .is_some_and(|arg| arg.starts_with("--sdkPath="))),
        "the SDK path is explicit: {args:?}"
    );
    let did_open = trace
        .iter()
        .find(|message| message["method"] == "textDocument/didOpen")
        .unwrap();
    assert_eq!(did_open["params"]["textDocument"]["text"], PAGE_TEXT);
    let hover = trace
        .iter()
        .find(|message| message["method"] == "textDocument/hover")
        .unwrap();
    assert_eq!(hover["params"]["position"]["line"], 1);
    assert_eq!(hover["params"]["position"]["character"], 14);
}

#[test]
fn deveco_without_an_sdk_fails_before_starting_a_session() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let project = root.join("project");
    let sdk = root.join("sdk");
    let home = root.join("home");
    let trace = root.join("trace.jsonl");
    let mut fixture = SdkFixture::new()
        .with_roots(project.clone(), sdk.clone())
        .project_file("mock-mode.txt", "code-normal\n");
    fixture = fixture.project_file(PAGE, PAGE_TEXT);
    fixture.materialize_at(&project, &sdk).unwrap();
    std::fs::create_dir_all(&sdk).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    install_toolchain(&home, &lsp_fixture::binary(), false);
    let fixture = Fixture {
        _temp: temp,
        project,
        sdk,
        home,
        trace,
    };
    let started = std::time::Instant::now();
    let output = fixture.run(&[
        "code",
        "hover",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("no SDK"),
        "the missing SDK is explicit: {}",
        stderr(&output)
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "discovery fails before the 30s readiness bound"
    );
    assert!(
        fixture.trace().is_empty(),
        "no language server is started without an SDK"
    );
}

#[test]
fn deveco_answers_server_requests_while_waiting() {
    let fixture = Fixture::new("code-server-request", true);
    let output = fixture.run(&[
        "code",
        "hover",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "ok");
    let trace = fixture.trace();
    assert!(
        trace
            .iter()
            .any(|message| message.get("response").is_some()),
        "the client answered the server's request: {trace:?}"
    );
}

#[test]
fn deveco_definition_references_and_symbols_share_the_document_shape() {
    let fixture = Fixture::new("code-normal", true);
    let definition = fixture.run(&[
        "code",
        "definition",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--json",
    ]);
    assert_eq!(definition.status.code(), Some(0), "{}", stderr(&definition));
    let document = json(&definition);
    assert_eq!(document["status"], "ok");
    assert_eq!(document["result"]["type"], "locations");
    assert_eq!(
        document["result"]["locations"][0]["range"]["start"]["line"],
        1
    );
    assert_eq!(
        document["result"]["locations"][0]["range"]["start"]["column"],
        1
    );

    let references = fixture.run(&[
        "code",
        "references",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--json",
    ]);
    assert_eq!(references.status.code(), Some(0), "{}", stderr(&references));
    let document = json(&references);
    assert_eq!(document["status"], "ok");
    assert_eq!(document["result"]["locations"].as_array().unwrap().len(), 2);

    let symbols = fixture.run(&[
        "code",
        "symbols",
        &fixture.page().display().to_string(),
        "--json",
    ]);
    assert_eq!(symbols.status.code(), Some(0), "{}", stderr(&symbols));
    let document = json(&symbols);
    assert_eq!(document["status"], "ok");
    let symbol = &document["result"]["symbols"][0];
    assert_eq!(symbol["name"], "MockClass");
    assert_eq!(symbol["kind"], "class");
    assert_eq!(symbol["children"][0]["name"], "mockMethod");
    assert_eq!(symbol["children"][0]["kind"], "method");
}

#[test]
fn deveco_negotiates_utf8_and_converts_columns() {
    let unicode = "const s = \"😀\"; const target = 1;\n";
    let fixture = Fixture::with_files("code-utf8", true, &[(PAGE, unicode)]);
    let output = fixture.run(&[
        "code",
        "hover",
        &fixture.page().display().to_string(),
        "--at",
        "1:22",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["positionEncoding"], "utf-8");
    assert_eq!(
        document["result"]["contents"]["value"],
        "mock hover at line=0 character=24"
    );
}

#[test]
fn deveco_unsupported_query_exits_three_with_a_document() {
    let fixture = Fixture::new("code-unsupported", true);
    let output = fixture.run(&[
        "code",
        "hover",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "unsupported");
    assert_eq!(document["complete"], false);
    assert!(document["result"].is_null());
    assert!(
        document["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning["code"] == "backend-unsupported")
    );
    assert!(stderr(&output).contains("hapx code hover"));
}

#[test]
fn deveco_timeout_kills_the_child() {
    let fixture = Fixture::new("code-hang", true);
    let output = fixture.run(&[
        "code",
        "hover",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--timeout-ms",
        "150",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "timeout");
    #[cfg(unix)]
    assert!(
        !process_exists(fixture.mock_pid()),
        "the mock child was reaped"
    );
}

#[test]
fn deveco_crash_reports_failure_and_reaps_the_child() {
    let fixture = Fixture::new("code-crash", true);
    let output = fixture.run(&[
        "code",
        "hover",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--timeout-ms",
        "150",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "failed");
    assert!(
        document["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning["code"] == "query-failed")
    );
    #[cfg(unix)]
    assert!(
        !process_exists(fixture.mock_pid()),
        "the crashed child was reaped"
    );
}

#[test]
fn deveco_readiness_timeout_is_incomplete() {
    let fixture = Fixture::new("code-no-ready", true);
    let output = fixture.run(&[
        "code",
        "hover",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--ready-timeout-ms",
        "100",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "incomplete");
    assert_eq!(document["complete"], false);
    assert_eq!(document["result"]["contents"]["value"], "mock hover");
    assert!(
        document["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning["code"] == "readiness-timeout")
    );
}

#[test]
fn deveco_ignored_shutdown_is_bounded_and_reaps_the_child() {
    let fixture = Fixture::new("code-ignore-shutdown", true);
    let output = fixture.run(&[
        "code",
        "hover",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--timeout-ms",
        "150",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "ok");
    assert!(
        document["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning["code"] == "shutdown-timeout")
    );
    let trace = fixture.trace();
    let methods: Vec<&str> = trace
        .iter()
        .filter_map(|message| message.get("method").and_then(Value::as_str))
        .collect();
    assert!(methods.contains(&"shutdown"), "{methods:?}");
    assert!(methods.contains(&"exit"), "{methods:?}");
    #[cfg(unix)]
    assert!(
        !process_exists(fixture.mock_pid()),
        "the mock child was reaped"
    );
}

#[test]
fn deveco_empty_result_is_explicit() {
    let fixture = Fixture::new("code-empty", true);
    let output = fixture.run(&[
        "code",
        "definition",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "empty");
    assert_eq!(document["result"]["locations"], serde_json::json!([]));
}

#[test]
fn jq_filters_the_complete_document() {
    let fixture = Fixture::new("code-normal", false);
    let output = fixture.run(&[
        "code",
        "symbols",
        &fixture.page().display().to_string(),
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--jq",
        ".backend",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "native");
}

#[cfg(unix)]
#[test]
fn real_deveco_opt_in_hover_on_a_scaffolded_project() {
    // Opt-in: this is the only test that reads a real DevEco installation. It
    // is skipped (with the shared HAPX-SKIP marker) when HAPX_DEVECO_ROOT is
    // unset, so the ordinary suite stays hermetic.
    let Some(contents) = arkts_lsp_test_support::deveco::opt_in_root_or_skip(
        "the real DevEco `hapx code` hover check",
    ) else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let project = root.join("project");
    std::fs::create_dir_all(&home).unwrap();
    let toolchain = home.join("data/toolchains/real-deveco");
    std::fs::create_dir_all(&toolchain).unwrap();
    std::os::unix::fs::symlink(contents.contents(), toolchain.join("ide")).unwrap();

    let new = Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args([
            "new",
            "--app-name",
            "CodeFixture",
            "--project-path",
            &project.display().to_string(),
            "--api-level",
            "22",
        ])
        .env("HAPX_HOME", &home)
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_DATA_DIR")
        .env_remove("HAPX_STATE_DIR")
        .env_remove("HAPX_CACHE_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(
        new.status.success(),
        "hapx new failed:\n{}",
        String::from_utf8_lossy(&new.stderr)
    );

    let page = project.join("entry/src/main/ets/pages/Index.ets");
    let output = Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args([
            "code",
            "hover",
            &page.display().to_string(),
            "--at",
            "5:16",
            "--timeout-ms",
            "120000",
            "--initialize-timeout-ms",
            "120000",
            "--ready-timeout-ms",
            "120000",
            "--json",
        ])
        .env("HAPX_HOME", &home)
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_DATA_DIR")
        .env_remove("HAPX_STATE_DIR")
        .env_remove("HAPX_CACHE_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["backend"], "deveco");
    assert_eq!(document["status"], "ok");
    assert!(
        document["result"]["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("Text"),
        "the real server answered the Text component hover: {}",
        document["result"]["contents"]["value"]
    );
}

#[cfg(unix)]
#[test]
fn cancellation_by_sigint_reports_cancelled_and_reaps_the_child() {
    let fixture = Fixture::new("code-hang", true);
    let child = Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args([
            "code",
            "hover",
            &fixture.page().display().to_string(),
            "--at",
            "2:15",
            "--json",
        ])
        .current_dir(&fixture.project)
        .env("HAPX_HOME", &fixture.home)
        .env("HAPX_MOCK_TRACE", &fixture.trace)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let child = fixture.wait_for_trace("textDocument/hover", child);
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "cancelled");
    #[cfg(unix)]
    assert!(
        !process_exists(fixture.mock_pid()),
        "the mock child was reaped"
    );
}

// ---------------------------------------------------------------- code symbol

/// The declaration fixture the symbol tests search: two same-named classes in
/// two files, a class member, a function with a local, a module const, an
/// interface, an alias import and a barrel re-export.
const SYMBOL_UTIL: &str = "entry/src/main/ets/pages/Util.ets";
const SYMBOL_OTHER: &str = "entry/src/main/ets/pages/Other.ets";
const SYMBOL_BARREL: &str = "entry/src/main/ets/pages/Barrel.ets";
const SYMBOL_UTIL_TEXT: &str = "\
export class User {
  name: string = '';
}
export interface Shape { width: number }
export function helper(): number {
  const local = 1;
  return local + TOTAL;
}
export const TOTAL = 1;
";
const SYMBOL_OTHER_TEXT: &str = "export class User { other: number = 0; }\n";
const SYMBOL_BARREL_TEXT: &str = "export { User as Renamed } from './Util';\n";

fn symbol_fixture(mode: &str, toolchain: bool) -> Fixture {
    Fixture::with_files(
        mode,
        toolchain,
        &[
            (SYMBOL_UTIL, SYMBOL_UTIL_TEXT),
            (SYMBOL_OTHER, SYMBOL_OTHER_TEXT),
            (SYMBOL_BARREL, SYMBOL_BARREL_TEXT),
            (PAGE, "import { User } from './Util';\n"),
        ],
    )
}

fn symbol_matches(document: &Value) -> &Vec<Value> {
    document["result"]["matches"]
        .as_array()
        .expect("a symbol document carries a matches array")
}

#[test]
fn symbol_searches_declarations_exactly_and_never_starts_a_session() {
    let fixture = symbol_fixture("code-symbol-exact", true);
    let output = fixture.run(&["code", "symbol", "User", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["schema"], "hapx-code-query/1");
    assert_eq!(document["query"], "symbol");
    assert_eq!(document["backend"], "native");
    assert_eq!(document["mode"], "standalone");
    assert_eq!(document["status"], "ok");
    assert_eq!(document["complete"], true);
    assert!(document["target"]["file"].is_null());
    assert_eq!(document["target"]["at"], Value::Null);
    assert_eq!(document["target"]["name"], "User");
    assert_eq!(document["result"]["type"], "matches");
    assert_eq!(document["result"]["query"]["matchMode"], "exact");
    assert_eq!(document["result"]["query"]["scopes"][0], "project");
    assert_eq!(document["result"]["index"]["complete"], true);
    assert_eq!(document["result"]["index"]["files"], 4);
    assert_eq!(
        document["content"]["sha256"].as_str().unwrap().len(),
        64,
        "the corpus digest is a sha256"
    );
    let matches = symbol_matches(&document);
    assert_eq!(matches.len(), 2, "{matches:?}");
    let util = matches
        .iter()
        .find(|entry| entry["file"].as_str().unwrap().ends_with("Util.ets"))
        .expect("Util.ets declares User");
    assert_eq!(util["kind"], "class");
    assert_eq!(util["source"], "project");
    assert_eq!(util["module"], "entry");
    assert_eq!(util["local"], false);
    assert_eq!(util["range"]["start"]["line"], 1);
    assert!(util["contentVersion"].as_str().unwrap().len() == 64);
    // The name search never starts the DevEco backend.
    assert!(fixture.trace().is_empty(), "{:?}", fixture.trace());
}

#[test]
fn symbol_resolves_qualified_members_and_keeps_re_exports_out() {
    let fixture = symbol_fixture("code-symbol-qualified", false);
    let member = fixture.run(&["code", "symbol", "User.name", "--json"]);
    assert_eq!(member.status.code(), Some(0), "{}", stderr(&member));
    let document = json(&member);
    let matches = symbol_matches(&document);
    assert_eq!(matches.len(), 1, "{matches:?}");
    assert_eq!(matches[0]["qualifiedName"], "User.name");
    assert_eq!(matches[0]["owner"], "User");
    assert!(matches[0]["file"].as_str().unwrap().ends_with("Util.ets"));

    // `--owner` is the same owner filter the name-target form exposes.
    let by_owner = fixture.run(&["code", "symbol", "name", "--owner", "User", "--json"]);
    assert_eq!(by_owner.status.code(), Some(0), "{}", stderr(&by_owner));
    let document = json(&by_owner);
    let matches = symbol_matches(&document);
    assert_eq!(matches.len(), 1, "{matches:?}");
    assert_eq!(matches[0]["qualifiedName"], "User.name");
    assert_eq!(matches[0]["owner"], "User");

    // The alias/re-export names are not declarations of their own.
    for name in ["Renamed", "Shape.alias"] {
        let output = fixture.run(&["code", "symbol", name, "--json"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let document = json(&output);
        assert_eq!(document["status"], "empty", "{name}");
        assert_eq!(document["complete"], true, "{name}");
        assert!(symbol_matches(&document).is_empty(), "{name}");
    }
}

#[test]
fn symbol_locals_need_a_file_or_owner_qualifier() {
    let fixture = symbol_fixture("code-symbol-locals", false);
    let bare = fixture.run(&["code", "symbol", "local", "--json"]);
    assert_eq!(bare.status.code(), Some(0), "{}", stderr(&bare));
    assert_eq!(json(&bare)["status"], "empty");

    let qualified = fixture.run(&["code", "symbol", "helper.local", "--json"]);
    assert_eq!(qualified.status.code(), Some(0), "{}", stderr(&qualified));
    let document = json(&qualified);
    let matches = symbol_matches(&document);
    assert_eq!(matches.len(), 1, "{matches:?}");
    assert_eq!(matches[0]["local"], true);
    assert_eq!(matches[0]["owner"], "helper");
    assert_eq!(matches[0]["kind"], "const");

    let file = fixture.path(SYMBOL_UTIL);
    let by_file = fixture.run(&[
        "code",
        "symbol",
        "local",
        "--file",
        &file.display().to_string(),
        "--json",
    ]);
    assert_eq!(by_file.status.code(), Some(0), "{}", stderr(&by_file));
    let document = json(&by_file);
    assert_eq!(symbol_matches(&document).len(), 1);
    assert_eq!(document["result"]["query"]["includeLocals"], true);
}

#[test]
fn symbol_kind_module_and_fuzzy_filters_are_explicit() {
    let fixture = symbol_fixture("code-symbol-filters", false);
    let only_class = fixture.run(&["code", "symbol", "User", "--kind", "class", "--json"]);
    assert_eq!(only_class.status.code(), Some(0), "{}", stderr(&only_class));
    assert_eq!(symbol_matches(&json(&only_class)).len(), 2);

    let only_const = fixture.run(&["code", "symbol", "User", "--kind", "const", "--json"]);
    let document = json(&only_const);
    assert_eq!(document["status"], "empty");
    assert_eq!(document["complete"], true);

    let by_module = fixture.run(&["code", "symbol", "User", "--module", "entry", "--json"]);
    assert_eq!(symbol_matches(&json(&by_module)).len(), 2);
    let foreign = fixture.run(&["code", "symbol", "User", "--module", "other", "--json"]);
    assert_eq!(json(&foreign)["status"], "empty");

    let exact_lower = fixture.run(&["code", "symbol", "user", "--json"]);
    assert_eq!(json(&exact_lower)["status"], "empty");
    let fuzzy = fixture.run(&["code", "symbol", "user", "--fuzzy", "--json"]);
    let document = json(&fuzzy);
    assert_eq!(document["result"]["query"]["matchMode"], "fuzzy");
    assert!(
        symbol_matches(&document)
            .iter()
            .any(|entry| entry["qualifiedName"] == "User")
    );

    let bad_kind = fixture.run(&["code", "symbol", "User", "--kind", "banana", "--json"]);
    assert_eq!(bad_kind.status.code(), Some(2));
    assert!(bad_kind.stdout.is_empty());
    assert!(stderr(&bad_kind).contains("unknown symbol kind"));
}

#[test]
fn symbol_dependency_and_sdk_scopes_are_explicit() {
    let fixture = symbol_fixture("code-symbol-scopes", false);
    let dependency = fixture.path("entry/oh_modules/demo/Index.ets");
    std::fs::create_dir_all(dependency.parent().unwrap()).unwrap();
    std::fs::write(&dependency, "export declare class DependencyWidget {}\n").unwrap();
    let sdk_file = fixture.sdk.join("openharmony/ets/api/@ohos.demo.d.ts");
    std::fs::create_dir_all(sdk_file.parent().unwrap()).unwrap();
    std::fs::write(&sdk_file, "export declare class SdkWidget {}\n").unwrap();

    let project_only = fixture.run(&["code", "symbol", "DependencyWidget", "--json"]);
    assert_eq!(json(&project_only)["status"], "empty");
    let dependency_run = fixture.run(&[
        "code",
        "symbol",
        "DependencyWidget",
        "--scope",
        "dependency",
        "--json",
    ]);
    assert_eq!(
        dependency_run.status.code(),
        Some(0),
        "{}",
        stderr(&dependency_run)
    );
    let document = json(&dependency_run);
    let matches = symbol_matches(&document);
    assert_eq!(matches.len(), 1, "{matches:?}");
    assert_eq!(matches[0]["source"], "dependency");
    assert_eq!(document["complete"], true, "{document}");

    let sdk_run = fixture.run(&[
        "code",
        "symbol",
        "SdkWidget",
        "--scope",
        "sdk",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(sdk_run.status.code(), Some(0), "{}", stderr(&sdk_run));
    let document = json(&sdk_run);
    let matches = symbol_matches(&document);
    assert_eq!(matches.len(), 1, "{matches:?}");
    assert_eq!(matches[0]["source"], "sdk");
    assert_eq!(matches[0]["kind"], "class");
    assert_eq!(document["complete"], true, "{document}");

    // Without a loaded SDK the scope is an explicit incomplete answer, never
    // "the SDK has no such symbol". The empty root keeps the test hermetic: no
    // toolchain or real installation is consulted.
    let empty_sdk = fixture.project.join("empty-sdk");
    std::fs::create_dir_all(&empty_sdk).unwrap();
    let missing = fixture.run(&[
        "code",
        "symbol",
        "SdkWidget",
        "--scope",
        "sdk",
        "--sdk-root",
        &empty_sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(missing.status.code(), Some(1), "{}", stderr(&missing));
    let document = json(&missing);
    assert_eq!(document["status"], "incomplete");
    assert_eq!(document["complete"], false);
    assert!(
        document["result"]["index"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason["code"] == "sdk-not-loaded")
    );
}

#[test]
fn symbol_unicode_crlf_ranges_and_explicit_empty_answers() {
    let unicode = "class 用户 {\r\n  名字: string = '';\r\n}\r\n";
    let fixture = symbol_fixture("code-symbol-unicode", false);
    std::fs::write(
        fixture.path("entry/src/main/ets/pages/Unicode.ets"),
        unicode,
    )
    .unwrap();
    let output = fixture.run(&["code", "symbol", "用户", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    let matches = symbol_matches(&document);
    assert_eq!(matches.len(), 1, "{matches:?}");
    assert_eq!(matches[0]["selectionRange"]["start"]["line"], 1);
    assert_eq!(matches[0]["selectionRange"]["start"]["column"], 7);
    assert_eq!(matches[0]["range"]["end"]["line"], 3);

    let empty = fixture.run(&["code", "symbol", "NoSuchDeclaration", "--json"]);
    assert_eq!(empty.status.code(), Some(0), "{}", stderr(&empty));
    let document = json(&empty);
    assert_eq!(document["status"], "empty");
    assert_eq!(document["complete"], true);
    assert_eq!(document["result"]["index"]["complete"], true);
    assert!(symbol_matches(&document).is_empty());
}

#[test]
fn symbol_discovery_errors_exit_two_with_empty_stdout() {
    let fixture = symbol_fixture("code-symbol-errors", false);
    let missing = fixture.run(&[
        "code",
        "symbol",
        "User",
        "--project-path",
        "/definitely/not/a/project",
        "--json",
    ]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(missing.stdout.is_empty());
    assert!(stderr(&missing).contains("not an existing directory"));

    let not_a_project = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args(["code", "symbol", "User", "--json"])
        .current_dir(not_a_project.path())
        .env("HAPX_HOME", &fixture.home)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty(), "{}", stderr(&output));
}

#[test]
fn a_symbol_budget_cut_is_incomplete_for_a_missing_declaration() {
    // One source file, more declarations than the requested symbol budget. The
    // cut happens inside the last candidate file, so the answer must say it is
    // incomplete instead of claiming the project has no `beta`.
    let fixture = Fixture::with_files(
        "code-symbol-budget",
        false,
        &[(PAGE, "export const alpha = 1;\nexport const beta = 2;\n")],
    );
    let missing = fixture.run(&["code", "symbol", "beta", "--max-symbols", "1", "--json"]);
    assert_eq!(missing.status.code(), Some(1), "{}", stderr(&missing));
    let document = json(&missing);
    assert_eq!(document["status"], "incomplete");
    assert_eq!(document["complete"], false);
    assert_eq!(document["result"]["index"]["complete"], false);
    assert_eq!(document["result"]["index"]["truncated"], true);
    assert!(symbol_matches(&document).is_empty());
    assert!(
        document["result"]["index"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason["code"] == "index-budget-symbols"),
        "{document}"
    );

    // The retained declaration is still returned, with the same incomplete
    // status: a partial index never claims completeness.
    let kept = fixture.run(&["code", "symbol", "alpha", "--max-symbols", "1", "--json"]);
    assert_eq!(kept.status.code(), Some(1), "{}", stderr(&kept));
    let document = json(&kept);
    assert_eq!(document["status"], "incomplete");
    assert_eq!(document["complete"], false);
    assert_eq!(symbol_matches(&document).len(), 1);
    assert_eq!(symbol_matches(&document)[0]["name"], "alpha");
}

// ------------------------------------------------------ code name targets

/// The fixture for `--symbol` navigation: three same-named `value` members in
/// two files, one used by its own method, plus a module const. The member
/// names are the ambiguity the target resolver must not guess through.
const TARGET_ALPHA: &str = "entry/src/main/ets/pages/Alpha.ets";
const TARGET_BETA: &str = "entry/src/main/ets/pages/Beta.ets";
const TARGET_INDEX: &str = "entry/src/main/ets/pages/Index.ets";
const TARGET_ALPHA_TEXT: &str = "\
export class Alpha {
  value: number = 1;
  run(): number {
    const local = this.value;
    return local;
  }
}
export class Beta {
  value: number = 2;
}
";
const TARGET_BETA_TEXT: &str = "export class Gamma {\n  value: number = 3;\n}\n";
const TARGET_INDEX_TEXT: &str = "import { Alpha } from './Alpha';\nexport const total = 1;\n";

fn target_fixture(mode: &str) -> Fixture {
    Fixture::with_files(
        mode,
        false,
        &[
            (TARGET_ALPHA, TARGET_ALPHA_TEXT),
            (TARGET_BETA, TARGET_BETA_TEXT),
            (TARGET_INDEX, TARGET_INDEX_TEXT),
        ],
    )
}

fn run_name(fixture: &Fixture, query: &str, symbol: &str, extra: &[&str]) -> Output {
    let sdk = fixture.sdk.display().to_string();
    let mut args = vec![
        "code",
        query,
        "--symbol",
        symbol,
        "--experimental",
        "--sdk-root",
        &sdk,
        "--json",
    ];
    args.extend_from_slice(extra);
    fixture.run(&args)
}

#[test]
fn name_target_resolves_a_member_and_matches_the_position_query() {
    let fixture = target_fixture("code-target-member");
    let by_name = run_name(&fixture, "hover", "Alpha.value", &[]);
    assert_eq!(by_name.status.code(), Some(0), "{}", stderr(&by_name));
    let document = json(&by_name);
    assert_eq!(document["schema"], "hapx-code-query/1");
    assert_eq!(document["query"], "hover");
    assert_eq!(document["backend"], "native");
    assert_eq!(document["mode"], "standalone");
    assert_eq!(document["status"], "ok");
    assert_eq!(document["complete"], true);
    assert_eq!(document["target"]["name"], "Alpha.value");
    assert!(
        document["target"]["file"]
            .as_str()
            .unwrap()
            .ends_with("Alpha.ets")
    );
    assert_eq!(document["target"]["at"]["line"], 2);
    assert_eq!(document["target"]["at"]["column"], 3);
    let resolved = &document["target"]["resolved"];
    assert_eq!(resolved["qualifiedName"], "Alpha.value");
    assert_eq!(resolved["kind"], "field");
    assert_eq!(resolved["owner"], "Alpha");
    assert_eq!(resolved["local"], false);
    assert_eq!(resolved["contentVersion"].as_str().unwrap().len(), 64);
    assert_eq!(document["content"]["source"], "disk");
    assert_eq!(document["content"]["bytes"], TARGET_ALPHA_TEXT.len());
    assert_eq!(
        document["content"]["sha256"],
        document["target"]["resolved"]["contentVersion"]
    );
    assert_eq!(document["result"]["type"], "hover");
    assert!(
        document["result"]["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("value"),
        "{document}"
    );

    // The same declaration by position answers the same payload: the name
    // target only located it, it did not query differently.
    let page = fixture.path(TARGET_ALPHA);
    let by_position = fixture.run(&[
        "code",
        "hover",
        &page.display().to_string(),
        "--at",
        "2:3",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(
        by_position.status.code(),
        Some(0),
        "{}",
        stderr(&by_position)
    );
    let position_document = json(&by_position);
    assert_eq!(position_document["result"], document["result"]);
    assert_eq!(
        position_document["target"]["file"],
        document["target"]["file"]
    );
    assert_eq!(position_document["target"]["at"], document["target"]["at"]);
}

#[test]
fn name_target_ambiguity_returns_candidates_and_constraints_narrow_them() {
    let fixture = target_fixture("code-target-ambiguous");
    let ambiguous = run_name(&fixture, "definition", "value", &[]);
    assert_eq!(ambiguous.status.code(), Some(1), "{}", stderr(&ambiguous));
    let document = json(&ambiguous);
    assert_eq!(document["status"], "ambiguous");
    assert_eq!(document["complete"], false);
    assert!(document["target"]["resolved"].is_null());
    assert_eq!(document["result"]["type"], "candidates");
    let candidates = document["result"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 3, "{candidates:?}");
    assert_eq!(document["result"]["index"]["complete"], true);
    let qualified: Vec<&str> = candidates
        .iter()
        .map(|candidate| candidate["qualifiedName"].as_str().unwrap())
        .collect();
    assert_eq!(qualified, vec!["Alpha.value", "Beta.value", "Gamma.value"]);
    for candidate in candidates {
        assert_eq!(candidate["kind"], "field");
        assert_eq!(candidate["module"], "entry");
        assert!(candidate["contentVersion"].as_str().unwrap().len() == 64);
    }

    // The owner-qualified name, --owner and --file each pick one declaration.
    for extra in [
        vec!["--owner", "Alpha"],
        vec![
            "--file",
            "entry/src/main/ets/pages/Alpha.ets",
            "--owner",
            "Alpha",
        ],
    ] {
        let narrowed = run_name(&fixture, "definition", "value", &extra);
        assert_eq!(narrowed.status.code(), Some(0), "{}", stderr(&narrowed));
        let document = json(&narrowed);
        assert_eq!(document["status"], "ok");
        assert_eq!(
            document["target"]["resolved"]["qualifiedName"],
            "Alpha.value"
        );
        let locations = document["result"]["locations"].as_array().unwrap();
        assert_eq!(locations.len(), 1, "{locations:?}");
        assert!(
            locations[0]["file"]
                .as_str()
                .unwrap()
                .ends_with("Alpha.ets")
        );
        assert_eq!(locations[0]["range"]["start"]["line"], 2);
        assert_eq!(locations[0]["range"]["start"]["column"], 3);
    }

    let qualified = run_name(&fixture, "definition", "Alpha.value", &[]);
    assert_eq!(qualified.status.code(), Some(0), "{}", stderr(&qualified));
    assert_eq!(
        json(&qualified)["target"]["resolved"]["qualifiedName"],
        "Alpha.value"
    );

    let kind_filtered = run_name(&fixture, "definition", "value", &["--kind", "class"]);
    assert_eq!(
        kind_filtered.status.code(),
        Some(0),
        "{}",
        stderr(&kind_filtered)
    );
    let document = json(&kind_filtered);
    assert_eq!(document["status"], "empty");
    assert_eq!(document["result"]["type"], "candidates");
    assert!(
        document["result"]["candidates"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn name_target_references_are_scoped_to_one_declaration() {
    let fixture = target_fixture("code-target-references");
    let references = run_name(&fixture, "references", "Alpha.value", &[]);
    assert_eq!(references.status.code(), Some(0), "{}", stderr(&references));
    let document = json(&references);
    assert_eq!(document["status"], "ok");
    assert_eq!(document["result"]["type"], "locations");
    let locations = document["result"]["locations"].as_array().unwrap();
    // The declaration and the `this.value` read; never the same-named members
    // of Beta or Gamma.
    assert_eq!(locations.len(), 2, "{locations:?}");
    for location in locations {
        assert!(location["file"].as_str().unwrap().ends_with("Alpha.ets"));
    }
    assert!(
        locations
            .iter()
            .any(|location| location["range"]["start"]["line"] == 4),
        "{locations:?}"
    );

    let without_declaration = run_name(
        &fixture,
        "references",
        "Alpha.value",
        &["--exclude-declaration"],
    );
    assert_eq!(
        without_declaration.status.code(),
        Some(0),
        "{}",
        stderr(&without_declaration)
    );
    let document = json(&without_declaration);
    let locations = document["result"]["locations"].as_array().unwrap();
    assert_eq!(locations.len(), 1, "{locations:?}");
    assert_eq!(locations[0]["range"]["start"]["line"], 4);

    // An ambiguous target never concatenates every same-named declaration's
    // references: it answers the candidates instead.
    let ambiguous = run_name(&fixture, "references", "value", &[]);
    assert_eq!(ambiguous.status.code(), Some(1), "{}", stderr(&ambiguous));
    let document = json(&ambiguous);
    assert_eq!(document["status"], "ambiguous");
    assert_eq!(document["result"]["type"], "candidates");
    assert!(document["result"].get("locations").is_none());
    assert_eq!(
        document["result"]["candidates"].as_array().unwrap().len(),
        3
    );
}

#[test]
fn name_target_keeps_aliases_and_re_exports_out() {
    let fixture = symbol_fixture("code-target-alias", false);
    for name in ["Renamed", "Person"] {
        let output = run_name(&fixture, "hover", name, &[]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let document = json(&output);
        assert_eq!(document["status"], "empty", "{name}");
        assert_eq!(document["complete"], true, "{name}");
        assert_eq!(document["result"]["type"], "candidates", "{name}");
        assert!(
            document["result"]["candidates"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{name}"
        );
    }
    // The barrel does not declare `User`; the declaration file does.
    let barrel = fixture.path(SYMBOL_BARREL);
    let output = run_name(
        &fixture,
        "hover",
        "User",
        &["--file", &barrel.display().to_string()],
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(json(&output)["status"], "empty");
    let util = fixture.path(SYMBOL_UTIL);
    let output = run_name(
        &fixture,
        "hover",
        "User",
        &["--file", &util.display().to_string()],
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "ok");
    assert!(
        document["target"]["file"]
            .as_str()
            .unwrap()
            .ends_with("Util.ets")
    );
}

#[test]
fn name_target_unicode_and_crlf_ranges_are_scalar() {
    const UNICODE: &str = "entry/src/main/ets/pages/Unicode.ets";
    const UNICODE_TEXT: &str = "export class 用户 {\r\n  名字: string = '';\r\n}\r\n";
    let fixture = Fixture::with_files(
        "code-target-unicode",
        false,
        &[(UNICODE, UNICODE_TEXT), (TARGET_INDEX, TARGET_INDEX_TEXT)],
    );
    let class = run_name(&fixture, "definition", "用户", &[]);
    assert_eq!(class.status.code(), Some(0), "{}", stderr(&class));
    let document = json(&class);
    assert_eq!(document["status"], "ok");
    assert_eq!(document["target"]["resolved"]["name"], "用户");
    assert_eq!(document["target"]["at"]["line"], 1);
    assert_eq!(document["target"]["at"]["column"], 14);
    let locations = document["result"]["locations"].as_array().unwrap();
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0]["range"]["start"]["line"], 1);
    assert_eq!(locations[0]["range"]["start"]["column"], 14);
    assert_eq!(locations[0]["range"]["end"]["column"], 16);

    let member = run_name(&fixture, "definition", "名字", &["--owner", "用户"]);
    assert_eq!(member.status.code(), Some(0), "{}", stderr(&member));
    let document = json(&member);
    assert_eq!(document["status"], "ok");
    assert_eq!(document["target"]["at"]["line"], 2);
    assert_eq!(document["target"]["at"]["column"], 3);
    assert_eq!(document["content"]["bytes"], UNICODE_TEXT.len());

    // The position form addresses the same scalar column through the CRLF
    // terminator.
    let file = fixture.path(UNICODE);
    let by_position = fixture.run(&[
        "code",
        "definition",
        &file.display().to_string(),
        "--at",
        "2:3",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(
        by_position.status.code(),
        Some(0),
        "{}",
        stderr(&by_position)
    );
    assert_eq!(json(&by_position)["result"], document["result"]);
}

#[test]
fn name_target_incomplete_index_returns_candidates_without_querying() {
    let fixture = target_fixture("code-target-incomplete");
    let output = run_name(&fixture, "hover", "value", &["--max-symbols", "1"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "incomplete");
    assert_eq!(document["complete"], false);
    assert_eq!(document["result"]["type"], "candidates");
    assert_eq!(document["result"]["index"]["complete"], false);
    assert!(
        document["result"]["index"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason["code"] == "index-budget-symbols"),
        "{document}"
    );
    assert!(
        document["result"].get("locations").is_none()
            && document["result"].get("contents").is_none(),
        "an incomplete index must not run the query: {document}"
    );
}

#[test]
fn name_target_requires_the_native_backend() {
    let fixture = target_fixture("code-target-backend");
    let output = fixture.run(&["code", "hover", "--symbol", "Alpha.value", "--json"]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "unsupported");
    assert_eq!(document["complete"], false);
    assert_eq!(document["backend"], "deveco");
    assert!(document["result"].is_null());
    assert_eq!(document["warnings"][0]["code"], "symbol-target-backend");
    assert!(stderr(&output).contains("--experimental"));
    assert!(fixture.trace().is_empty(), "no DevEco session was started");
}

#[test]
fn name_target_mutual_exclusion_is_a_usage_error() {
    let fixture = target_fixture("code-target-usage");
    let page = fixture.path(TARGET_ALPHA).display().to_string();
    for args in [
        vec![
            "code", "hover", &page, "--at", "1:1", "--symbol", "Alpha", "--json",
        ],
        vec!["code", "hover", &page, "--symbol", "Alpha", "--json"],
        vec![
            "code", "hover", "--symbol", "Alpha", "--at", "1:1", "--json",
        ],
        vec![
            "code",
            "hover",
            "--symbol",
            "Alpha",
            "--content-stdin",
            "--json",
        ],
        vec![
            "code", "hover", &page, "--at", "1:1", "--kind", "class", "--json",
        ],
    ] {
        let output = fixture.run(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(!stderr(&output).is_empty(), "{args:?}");
    }
}

#[test]
fn name_target_discovery_errors_exit_two_with_empty_stdout() {
    let fixture = target_fixture("code-target-errors");
    let missing = fixture.run(&[
        "code",
        "hover",
        "--symbol",
        "Alpha",
        "--experimental",
        "--project-path",
        "/definitely/not/a/project",
        "--json",
    ]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(missing.stdout.is_empty());
    assert!(stderr(&missing).contains("not an existing directory"));

    let not_a_project = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args([
            "code",
            "hover",
            "--symbol",
            "Alpha",
            "--experimental",
            "--json",
        ])
        .current_dir(not_a_project.path())
        .env("HAPX_HOME", &fixture.home)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty(), "{}", stderr(&output));
}

#[test]
fn name_target_help_names_the_backend_and_constraints() {
    let fixture = target_fixture("code-target-help");
    let output = fixture.run(&["code", "hover", "--help"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let help = String::from_utf8_lossy(&output.stdout);
    for needle in [
        "--symbol",
        "--experimental",
        "--owner",
        "--kind",
        "--file",
        "--module",
    ] {
        assert!(help.contains(needle), "help is missing {needle}:\n{help}");
    }
}

#[test]
fn name_target_unpublished_dependency_declaration_is_unsupported() {
    let fixture = symbol_fixture("code-target-unpublished", false);
    let dependency = fixture.path("entry/oh_modules/demo/Index.ets");
    std::fs::create_dir_all(dependency.parent().unwrap()).unwrap();
    std::fs::write(&dependency, "export declare class DependencyWidget {}\n").unwrap();

    // The dependency scope can index a package file the project load never
    // published. Its declaration resolves, but the same snapshot cannot open
    // it; the honest answer is `unsupported`, not a query against a file the
    // snapshot cannot see.
    let output = run_name(
        &fixture,
        "definition",
        "DependencyWidget",
        &["--scope", "dependency"],
    );
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "unsupported");
    assert_eq!(document["complete"], false);
    assert_eq!(document["warnings"][0]["code"], "symbol-target-unpublished");
    assert_eq!(
        document["target"]["resolved"]["qualifiedName"],
        "DependencyWidget"
    );
    assert!(
        document["target"]["file"]
            .as_str()
            .unwrap()
            .replace('\\', "/")
            .ends_with("oh_modules/demo/Index.ets"),
        "{document}"
    );
    assert!(document["result"].is_null());
    assert!(fixture.trace().is_empty());
}

// ------------------------------------------------------- completion and rename

const AUTO_IMPORT_PAGE: &str = "const total = ans;\n";
const AUTO_IMPORT_UTIL: &str = "export const answer = 42;\n";

fn completion_fixture(mode: &str, toolchain: bool) -> Fixture {
    Fixture::with_files(
        mode,
        toolchain,
        &[(PAGE, AUTO_IMPORT_PAGE), (UTIL, AUTO_IMPORT_UTIL)],
    )
}

fn plan_files(document: &Value) -> &Vec<Value> {
    document["result"]["plan"]["files"]
        .as_array()
        .expect("the answer carries a plan with files")
}

fn assert_plan_edits_are_sorted(files: &[Value]) {
    for pair in files.windows(2) {
        let left = pair[0]["file"].as_str().unwrap();
        let right = pair[1]["file"].as_str().unwrap();
        assert!(left <= right, "plan files are not sorted: {left} > {right}");
    }
    for file in files {
        let edits = file["edits"].as_array().unwrap();
        for pair in edits.windows(2) {
            let left = &pair[0]["range"]["start"];
            let right = &pair[1]["range"]["start"];
            assert!(
                (left["line"].as_u64(), left["column"].as_u64())
                    <= (right["line"].as_u64(), right["column"].as_u64()),
                "plan edits are not sorted: {file}"
            );
        }
    }
}

#[test]
fn native_completion_returns_candidate_details_import_edits_and_verified_plans() {
    let fixture = completion_fixture("code-normal", false);
    let output = fixture.run(&[
        "code",
        "completion",
        &fixture.page().display().to_string(),
        "--at",
        "1:18",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["schema"], "hapx-code-query/1");
    assert_eq!(document["query"], "completion");
    assert_eq!(document["backend"], "native");
    assert_eq!(document["status"], "ok");
    assert_eq!(document["complete"], true);
    assert_eq!(document["content"]["source"], "disk");
    assert_eq!(document["result"]["type"], "completion");
    assert_eq!(document["result"]["isIncomplete"], false);

    let items = document["result"]["items"].as_array().unwrap();
    let candidate = items
        .iter()
        .find(|item| item["filterText"].as_str() == Some("answer"))
        .unwrap_or_else(|| panic!("the auto-import candidate is present: {items:?}"));
    assert_eq!(candidate["kind"], "constant");
    assert!(
        candidate["detail"].as_str().unwrap().contains("answer"),
        "{candidate}"
    );
    assert_eq!(candidate["additionalEdits"].as_array().unwrap().len(), 1);
    assert!(!candidate["primaryEdit"].is_null());
    let plan = &candidate["plan"];
    assert_eq!(plan["schema"], "hapx-code-edit-plan/1");
    assert_eq!(plan["applicable"], true);
    assert_eq!(plan["changed"], true);
    assert_eq!(plan["base"]["target"], "disk");
    assert_eq!(plan["base"]["serverContentVerified"], true);
    assert_eq!(plan["coverage"]["baselinesVerified"], true);
    assert_eq!(plan["limits"]["files"], 1);
    assert_eq!(plan["limits"]["edits"], 2);
    let files = plan["files"].as_array().unwrap();
    let file = &files[0];
    assert_eq!(
        file["file"],
        reported(&fixture.page()),
        "completion edits the queried document"
    );
    assert_eq!(file["baseline"]["source"], "disk");
    assert_eq!(file["baseline"]["sha256"], document["content"]["sha256"]);
    assert_eq!(file["baseline"]["bytes"], document["content"]["bytes"]);
    let roles: Vec<&str> = file["edits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|edit| edit["role"].as_str())
        .collect();
    assert!(roles.contains(&"primary"), "{roles:?}");
    assert!(roles.contains(&"import"), "{roles:?}");
    let import = file["edits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|edit| edit["role"] == "import")
        .unwrap();
    assert_eq!(import["newText"], "import { answer } from './Util';\n");
    assert_eq!(import["range"]["start"]["line"], 1);
    assert_eq!(import["range"]["start"]["column"], 1);
    assert_plan_edits_are_sorted(files);
}

#[test]
fn native_completion_stdin_overlay_is_a_preview_only_plan() {
    let fixture = completion_fixture("code-normal", false);
    let overlay = "const total = an;\n";
    let output = fixture.run_with_stdin(
        &[
            "code",
            "completion",
            &fixture.page().display().to_string(),
            "--at",
            "1:17",
            "--experimental",
            "--sdk-root",
            &fixture.sdk.display().to_string(),
            "--content-stdin",
            "--json",
        ],
        Some(overlay),
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["content"]["source"], "stdin");
    assert_eq!(document["result"]["type"], "completion");
    let items = document["result"]["items"].as_array().unwrap();
    assert!(!items.is_empty());
    let plan = items
        .iter()
        .find_map(|item| (!item["plan"].is_null()).then_some(&item["plan"]))
        .expect("a candidate plan exists");
    assert_eq!(plan["applicable"], false);
    assert_eq!(plan["base"]["target"], "stdin");
    assert!(
        plan["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "stdin-baseline"),
        "{plan}"
    );
    assert_eq!(plan["files"][0]["baseline"]["source"], "stdin");
    assert_eq!(
        std::fs::read_to_string(fixture.page()).unwrap(),
        AUTO_IMPORT_PAGE,
        "the overlay is never written"
    );
}

#[test]
fn native_completion_empty_and_unicode_crlf_are_explicit() {
    let empty = "// only a comment\n";
    let fixture = Fixture::with_files("code-normal", false, &[(PAGE, empty)]);
    let output = fixture.run(&[
        "code",
        "completion",
        &fixture.page().display().to_string(),
        "--at",
        "1:2",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "empty");
    assert_eq!(document["complete"], true);
    assert_eq!(document["result"]["type"], "completion");
    assert_eq!(document["result"]["items"], serde_json::json!([]));
    assert_eq!(document["result"]["isIncomplete"], false);

    let out_of_bounds = fixture.run(&[
        "code",
        "completion",
        &fixture.page().display().to_string(),
        "--at",
        "99:1",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
    ]);
    assert_eq!(
        out_of_bounds.status.code(),
        Some(2),
        "{}",
        stderr(&out_of_bounds)
    );
    assert!(out_of_bounds.stdout.is_empty());

    let unicode = "const s = \"😀\"; const t = ta;\r\n";
    let fixture = Fixture::with_files("code-normal", false, &[(PAGE, unicode)]);
    let output = fixture.run(&[
        "code",
        "completion",
        &fixture.page().display().to_string(),
        "--at",
        "1:28",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    let plan = document["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|item| (!item["plan"].is_null()).then_some(&item["plan"]))
        .expect("a candidate plan exists");
    let edit = &plan["files"][0]["edits"][0];
    assert_eq!(edit["range"]["start"]["line"], 1);
    assert_eq!(
        edit["range"]["start"]["column"], 26,
        "the typed prefix `ta` is replaced, not duplicated"
    );
    assert_eq!(edit["range"]["end"]["column"], 28);
    assert_eq!(edit["protocolRange"]["start"]["character"], 26);
    assert_eq!(edit["columnEncoding"], "utf-16");
}

#[test]
fn native_rename_position_and_name_generate_the_same_plan() {
    let fixture = Fixture::new("code-normal", false);
    let by_position = fixture.run(&[
        "code",
        "rename",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--new-name",
        "renamed",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(
        by_position.status.code(),
        Some(0),
        "{}",
        stderr(&by_position)
    );
    let document = json(&by_position);
    assert_eq!(document["query"], "rename");
    assert_eq!(document["status"], "ok");
    assert_eq!(document["result"]["type"], "rename");
    assert_eq!(document["result"]["newName"], "renamed");
    let plan = &document["result"]["plan"];
    assert_eq!(plan["applicable"], true);
    assert_eq!(plan["changed"], true);
    assert_eq!(plan["limits"]["files"], 2);
    assert_eq!(plan["limits"]["edits"], 3);
    assert_eq!(plan["coverage"]["projectComplete"], true);
    let files = plan_files(&document);
    assert_plan_edits_are_sorted(files);
    for file in files {
        assert_eq!(file["baseline"]["source"], "disk");
        assert_eq!(file["baseline"]["sha256"].as_str().unwrap().len(), 64);
        for edit in file["edits"].as_array().unwrap() {
            assert_eq!(edit["newText"], "renamed");
            assert_eq!(edit["role"], "rename");
            assert_eq!(edit["columnEncoding"], "utf-16");
        }
    }
    assert_eq!(
        files[0]["file"].as_str().unwrap(),
        reported(&fixture.page()),
        "Index.ets sorts before Util.ets"
    );
    assert_eq!(
        files[1]["file"].as_str().unwrap(),
        reported(&fixture.path(UTIL))
    );

    let by_name = fixture.run(&[
        "code",
        "rename",
        "--symbol",
        "answer",
        "--new-name",
        "renamed",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(by_name.status.code(), Some(0), "{}", stderr(&by_name));
    let named = json(&by_name);
    assert_eq!(named["target"]["name"], "answer");
    assert_eq!(named["target"]["resolved"]["qualifiedName"], "answer");
    assert_eq!(
        named["result"]["plan"]["files"],
        document["result"]["plan"]["files"]
    );
    assert_eq!(
        named["result"]["plan"]["limits"],
        document["result"]["plan"]["limits"]
    );
}

#[test]
fn native_rename_refuses_unknown_ambiguous_invalid_and_reserved_targets() {
    let fixture = Fixture::new("code-normal", false);
    let sdk = fixture.sdk.display().to_string();
    let unknown = fixture.run(&[
        "code",
        "rename",
        "--symbol",
        "missing",
        "--new-name",
        "renamed",
        "--experimental",
        "--sdk-root",
        &sdk,
        "--json",
    ]);
    assert_eq!(unknown.status.code(), Some(0), "{}", stderr(&unknown));
    let document = json(&unknown);
    assert_eq!(document["query"], "rename");
    assert_eq!(document["status"], "empty");
    assert_eq!(document["result"]["type"], "candidates");
    assert!(document["result"]["plan"].is_null());

    let ambiguous_fixture = target_fixture("code-target-ambiguous");
    let ambiguous = run_name(
        &ambiguous_fixture,
        "rename",
        "value",
        &["--new-name", "renamed"],
    );
    assert_eq!(ambiguous.status.code(), Some(1), "{}", stderr(&ambiguous));
    let document = json(&ambiguous);
    assert_eq!(document["status"], "ambiguous");
    assert_eq!(document["result"]["type"], "candidates");
    assert!(document["result"]["plan"].is_null());

    let invalid = fixture.run(&[
        "code",
        "rename",
        &fixture.page().display().to_string(),
        "--at",
        "2:15",
        "--new-name",
        "1bad",
        "--experimental",
        "--sdk-root",
        &sdk,
    ]);
    assert_eq!(invalid.status.code(), Some(2), "{}", stderr(&invalid));
    assert!(invalid.stdout.is_empty());
    assert!(stderr(&invalid).contains("valid ArkTS identifier"));

    let reserved = fixture.run(&[
        "code",
        "rename",
        &fixture.page().display().to_string(),
        "--at",
        "2:1",
        "--new-name",
        "renamed",
        "--experimental",
        "--sdk-root",
        &sdk,
        "--json",
    ]);
    assert_eq!(reserved.status.code(), Some(3), "{}", stderr(&reserved));
    let document = json(&reserved);
    assert_eq!(document["status"], "failed");
    assert_eq!(document["warnings"][0]["code"], "rename-invalid-target");
    assert!(document["result"].is_null());

    let without_native = fixture.run(&[
        "code",
        "rename",
        "--symbol",
        "answer",
        "--new-name",
        "renamed",
        "--json",
    ]);
    assert_eq!(
        without_native.status.code(),
        Some(3),
        "{}",
        stderr(&without_native)
    );
    let document = json(&without_native);
    assert_eq!(document["status"], "unsupported");
    assert_eq!(document["warnings"][0]["code"], "symbol-target-backend");
    assert!(
        fixture.trace().is_empty(),
        "no session starts for a name target"
    );
}

#[cfg(unix)]
#[test]
fn native_rename_refuses_a_read_only_target_and_a_noop() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new("code-normal", false);
    let sdk = fixture.sdk.display().to_string();
    let noop = fixture.run(&[
        "code",
        "rename",
        &fixture.path(UTIL).display().to_string(),
        "--at",
        "1:14",
        "--new-name",
        "answer",
        "--experimental",
        "--sdk-root",
        &sdk,
        "--json",
    ]);
    assert_eq!(noop.status.code(), Some(0), "{}", stderr(&noop));
    let document = json(&noop);
    assert_eq!(document["status"], "empty");
    assert!(document["result"].is_null());
    assert!(
        document["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning["code"] == "rename-noop")
    );

    let util = fixture.path(UTIL);
    std::fs::set_permissions(&util, std::fs::Permissions::from_mode(0o444)).unwrap();
    let read_only = fixture.run(&[
        "code",
        "rename",
        &util.display().to_string(),
        "--at",
        "1:14",
        "--new-name",
        "renamed",
        "--experimental",
        "--sdk-root",
        &sdk,
        "--json",
    ]);
    std::fs::set_permissions(&util, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(read_only.status.code(), Some(3), "{}", stderr(&read_only));
    let document = json(&read_only);
    assert_eq!(document["status"], "failed");
    assert_eq!(document["warnings"][0]["code"], "rename-readonly-file");
    assert!(document["result"].is_null());
}

#[test]
fn native_rename_unicode_crlf_ranges_are_scalar() {
    let text = "const s = \"😀\"; const target = 1;\r\nconst again = target;\r\n";
    let fixture = Fixture::with_files("code-normal", false, &[(PAGE, text)]);
    let output = fixture.run(&[
        "code",
        "rename",
        &fixture.page().display().to_string(),
        "--at",
        "1:23",
        "--new-name",
        "renamed",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    let files = plan_files(&document);
    let declaration = &files[0]["edits"][0];
    assert_eq!(declaration["range"]["start"]["line"], 1);
    assert_eq!(declaration["range"]["start"]["column"], 22);
    assert_eq!(declaration["protocolRange"]["start"]["character"], 22);
    assert!(
        files[0]["edits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edit| edit["range"]["start"]["line"] == 2),
        "the CRLF use site is on line 2: {files:?}"
    );
}

#[test]
fn deveco_completion_resolves_details_and_preserves_edits() {
    let fixture = Fixture::new("code-completion", true);
    let output = fixture.run(&[
        "code",
        "completion",
        &fixture.page().display().to_string(),
        "--at",
        "2:14",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["backend"], "deveco");
    // The mock list reports isIncomplete; the document mirrors it.
    assert_eq!(document["status"], "incomplete");
    assert_eq!(document["complete"], false);
    assert_eq!(document["result"]["type"], "completion");
    assert_eq!(document["result"]["isIncomplete"], true);
    let item = &document["result"]["items"][0];
    assert_eq!(item["label"], "answer");
    assert_eq!(item["detail"], "resolved detail");
    assert_eq!(item["documentation"], "resolved documentation");
    assert_eq!(item["documentationFormat"], "plaintext");
    // Resolve omitted the edits; the client restored them.
    assert_eq!(item["primaryEdit"]["newText"], "answer");
    assert_eq!(
        item["additionalEdits"][0]["newText"],
        "import { answer } from './Util';\n"
    );
    let plan = &item["plan"];
    // The list is incomplete, so even a concrete candidate edit is a preview.
    assert_eq!(plan["applicable"], false);
    assert!(
        plan["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "answer-incomplete"),
        "{plan}"
    );
    assert_eq!(plan["base"]["serverContentVerified"], true);
    assert_eq!(plan["files"][0]["baseline"]["version"], 1);
    assert_eq!(plan["files"][0]["baseline"]["source"], "disk");
    let methods: Vec<String> = fixture
        .trace()
        .iter()
        .filter_map(|message| message.get("method").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    assert!(
        methods
            .iter()
            .any(|method| method == "textDocument/completion")
    );
    assert!(
        methods
            .iter()
            .any(|method| method == "completionItem/resolve")
    );
}

#[test]
fn deveco_completion_empty_and_unsupported_are_explicit() {
    let empty = Fixture::new("code-completion-empty", true);
    let output = empty.run(&[
        "code",
        "completion",
        &empty.page().display().to_string(),
        "--at",
        "2:14",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "empty");
    assert_eq!(document["result"]["items"], serde_json::json!([]));
    assert_eq!(document["result"]["isIncomplete"], false);

    let unsupported = Fixture::new("code-completion-unsupported", true);
    let output = unsupported.run(&[
        "code",
        "completion",
        &unsupported.page().display().to_string(),
        "--at",
        "2:14",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "unsupported");
    assert_eq!(document["warnings"][0]["code"], "backend-unsupported");
    assert!(document["result"].is_null());
}

#[test]
fn deveco_completion_timeout_reaps_the_child() {
    let fixture = Fixture::new("code-completion-hang", true);
    let output = fixture.run(&[
        "code",
        "completion",
        &fixture.page().display().to_string(),
        "--at",
        "2:14",
        "--timeout-ms",
        "150",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "timeout");
    #[cfg(unix)]
    assert!(
        !process_exists(fixture.mock_pid()),
        "the mock child was reaped"
    );
}

#[test]
fn deveco_rename_multi_file_plan_is_a_preview_and_single_file_is_applicable() {
    let multi = Fixture::new("code-rename", true);
    let output = multi.run(&[
        "code",
        "rename",
        &multi.page().display().to_string(),
        "--at",
        "2:7",
        "--new-name",
        "renamed",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["backend"], "deveco");
    assert_eq!(document["status"], "ok");
    let plan = &document["result"]["plan"];
    assert_eq!(plan["applicable"], false);
    assert_eq!(plan["base"]["serverContentVerified"], false);
    assert!(
        plan["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "server-view-unverified"),
        "{plan}"
    );
    assert_eq!(plan["limits"]["files"], 2);
    assert_plan_edits_are_sorted(plan_files(&document));

    let single = Fixture::new("code-rename-single", true);
    let output = single.run(&[
        "code",
        "rename",
        &single.page().display().to_string(),
        "--at",
        "2:7",
        "--new-name",
        "renamed",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    let plan = &document["result"]["plan"];
    assert_eq!(plan["applicable"], true);
    assert_eq!(plan["base"]["serverContentVerified"], true);
    assert_eq!(plan["files"][0]["baseline"]["version"], 1);
    assert_eq!(plan["limits"]["files"], 1);
}

#[test]
fn deveco_rename_conflicts_stale_ranges_and_empty_answers_are_explicit() {
    for (mode, status, code) in [
        ("code-rename-overlap", "failed", "edit-plan-overlap"),
        ("code-rename-stale", "failed", "edit-plan-stale"),
    ] {
        let fixture = Fixture::new(mode, true);
        let output = fixture.run(&[
            "code",
            "rename",
            &fixture.page().display().to_string(),
            "--at",
            "2:7",
            "--new-name",
            "renamed",
            "--json",
        ]);
        assert_eq!(output.status.code(), Some(3), "{mode}: {}", stderr(&output));
        let document = json(&output);
        assert_eq!(document["status"], status, "{mode}");
        assert_eq!(document["warnings"][0]["code"], code, "{mode}");
        assert!(document["result"].is_null(), "{mode}");
        #[cfg(unix)]
        assert!(
            !process_exists(fixture.mock_pid()),
            "{mode}: the mock child was reaped"
        );
    }

    let empty = Fixture::new("code-rename-empty", true);
    let output = empty.run(&[
        "code",
        "rename",
        &empty.page().display().to_string(),
        "--at",
        "2:7",
        "--new-name",
        "renamed",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "empty");
    assert!(document["result"].is_null());
}

#[test]
fn deveco_rename_without_capability_is_unsupported() {
    let fixture = Fixture::new("code-rename-unsupported", true);
    let output = fixture.run(&[
        "code",
        "rename",
        &fixture.page().display().to_string(),
        "--at",
        "2:7",
        "--new-name",
        "renamed",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "unsupported");
    assert_eq!(document["warnings"][0]["code"], "backend-unsupported");
    assert!(document["result"].is_null());
}

#[cfg(unix)]
#[test]
fn deveco_rename_cancellation_reports_cancelled_and_reaps_the_child() {
    let fixture = Fixture::new("code-rename-hang", true);
    let child = Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args([
            "code",
            "rename",
            &fixture.page().display().to_string(),
            "--at",
            "2:7",
            "--new-name",
            "renamed",
            "--json",
        ])
        .current_dir(&fixture.project)
        .env("HAPX_HOME", &fixture.home)
        .env("HAPX_MOCK_TRACE", &fixture.trace)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let child = fixture.wait_for_trace("textDocument/rename", child);
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "cancelled");
    assert!(
        !process_exists(fixture.mock_pid()),
        "the mock child was reaped"
    );
}

#[test]
fn native_rename_keeps_an_import_alias_local() {
    let fixture = Fixture::with_files(
        "code-normal",
        false,
        &[
            (
                PAGE,
                "import { answer as chosen } from './Util';\nconst total = chosen;\n",
            ),
            (UTIL, "export const answer = 42;\n"),
        ],
    );
    let output = fixture.run(&[
        "code",
        "rename",
        &fixture.path(UTIL).display().to_string(),
        "--at",
        "1:14",
        "--new-name",
        "renamed",
        "--experimental",
        "--sdk-root",
        &fixture.sdk.display().to_string(),
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    let files = plan_files(&document);
    let page = files
        .iter()
        .find(|file| file["file"] == reported(&fixture.page()))
        .expect("the importer is in the plan");
    let edits = page["edits"].as_array().unwrap();
    assert!(!edits.is_empty());
    for edit in edits {
        assert_eq!(edit["newText"], "renamed");
        assert_eq!(
            edit["range"]["start"]["column"], 10,
            "the imported name `answer` is rewritten, not the local alias `chosen`"
        );
    }
    assert!(
        std::fs::read_to_string(fixture.page())
            .unwrap()
            .contains("chosen"),
        "the alias spelling is not part of the edit"
    );
}

#[test]
fn native_rename_and_completion_report_an_incomplete_project_table() {
    let fixture = Fixture::new("code-normal", false);
    std::fs::write(
        fixture.path("entry/src/main/ets/pages/Bad.ets"),
        [0xff, 0xfe, b' '],
    )
    .unwrap();
    let sdk = fixture.sdk.display().to_string();

    let rename = fixture.run(&[
        "code",
        "rename",
        &fixture.page().display().to_string(),
        "--at",
        "2:7",
        "--new-name",
        "renamed",
        "--experimental",
        "--sdk-root",
        &sdk,
        "--json",
    ]);
    assert_eq!(rename.status.code(), Some(0), "{}", stderr(&rename));
    let document = json(&rename);
    assert_eq!(document["status"], "ok");
    let plan = &document["result"]["plan"];
    assert_eq!(plan["coverage"]["projectComplete"], false);
    assert_eq!(
        plan["limits"]["files"], 1,
        "the local rename stays in one file"
    );
    assert!(
        document["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning["code"] == "project-input-failures"),
        "{document}"
    );

    let completion = fixture.run(&[
        "code",
        "completion",
        &fixture.page().display().to_string(),
        "--at",
        "2:14",
        "--experimental",
        "--sdk-root",
        &sdk,
        "--json",
    ]);
    assert_eq!(
        completion.status.code(),
        Some(1),
        "an incomplete cross-file completion remains usable but is not reported as complete: {}",
        stderr(&completion)
    );
    let document = json(&completion);
    // The observed candidates remain usable, but an incomplete project table
    // makes their cross-file surface incomplete and every candidate plan's
    // coverage records that fact.
    assert_eq!(document["status"], "incomplete");
    assert_eq!(document["complete"], false);
    assert_eq!(document["result"]["isIncomplete"], true);
    assert!(
        document["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning["code"] == "project-input-failures"),
        "{document}"
    );
    let plan = document["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|item| (!item["plan"].is_null()).then_some(&item["plan"]))
        .expect("a candidate plan exists");
    assert_eq!(plan["coverage"]["projectComplete"], false);
}

#[test]
fn deveco_rename_readiness_timeout_plan_is_never_applicable() {
    let fixture = Fixture::new("code-rename-no-ready", true);
    let page = fixture.page().display().to_string();
    let output = fixture.run(&[
        "code",
        "rename",
        &page,
        "--at",
        "2:7",
        "--new-name",
        "renamed",
        "--ready-timeout-ms",
        "0",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "incomplete");
    assert_eq!(document["complete"], false);
    assert!(
        document["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning["code"] == "readiness-timeout"),
        "{document}"
    );
    let plan = &document["result"]["plan"];
    assert_eq!(plan["applicable"], false, "{plan}");
    assert_eq!(plan["coverage"]["projectComplete"], false, "{plan}");
    assert_eq!(plan["base"]["serverContentVerified"], true);
    let reasons: Vec<&str> = plan["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(reasons.contains(&"server-incomplete"), "{reasons:?}");
    assert!(!reasons.is_empty());

    let human = fixture.run(&[
        "code",
        "rename",
        &page,
        "--at",
        "2:7",
        "--new-name",
        "renamed",
        "--ready-timeout-ms",
        "0",
    ]);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("preview only"), "{stdout}");
    assert!(stdout.contains("server-incomplete"), "{stdout}");
    assert!(!stdout.contains(", applicable"), "{stdout}");
}

#[test]
fn deveco_completion_readiness_timeout_marks_every_plan_preview() {
    let fixture = Fixture::new("code-completion-no-ready", true);
    let page = fixture.page().display().to_string();
    let output = fixture.run(&[
        "code",
        "completion",
        &page,
        "--at",
        "2:14",
        "--ready-timeout-ms",
        "0",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["status"], "incomplete");
    assert_eq!(document["complete"], false);
    assert_eq!(document["result"]["isIncomplete"], true);
    assert!(
        document["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning["code"] == "readiness-timeout"),
        "{document}"
    );
    let items = document["result"]["items"].as_array().unwrap();
    assert!(!items.is_empty());
    for item in items {
        let plan = &item["plan"];
        assert_eq!(plan["applicable"], false, "{item}");
        assert_eq!(plan["coverage"]["projectComplete"], false, "{item}");
        let reasons: Vec<&str> = plan["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(reasons.contains(&"server-incomplete"), "{reasons:?}");
    }

    let human = fixture.run(&[
        "code",
        "completion",
        &page,
        "--at",
        "2:14",
        "--ready-timeout-ms",
        "0",
    ]);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("preview only"), "{stdout}");
    assert!(stdout.contains("server-incomplete"), "{stdout}");
    assert!(!stdout.contains(", applicable"), "{stdout}");
}
