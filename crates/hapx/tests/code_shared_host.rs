// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx code` reuse of the user-global `lsp-host`.
//!
//! Every success case drives the real `hapx` binary against a real
//! [`HostServer`] bound to a temporary runtime: the host loads the temporary
//! project, the query is answered from the host's standard LSP session and the
//! host's connection count proves the query used it. Failure injection uses a
//! purpose-built standard-LSP host on the same socket so a timeout, a dropped
//! connection and an incompatible backend are observable facts rather than
//! mocks of the client.
//!
//! No test reads the developer's home, a toolchain installation or the network.
#![cfg(unix)]

use std::{
    fs,
    io::{BufReader, Write as _},
    os::unix::{
        fs::PermissionsExt as _,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use arkts_lsp_test_support::sdk_fixture::{ABILITY_DECLARATION, SDK_API_REL, SdkFixture};
use hapx::lsp::host::{
    Endpoint, HostOptions, HostReport, HostServer, IPC_SOCKET_FILE, ShutdownReason,
};
use lsp_server::{Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};

const UTIL: &str = "entry/src/main/ets/pages/Util.ets";
const PAGE: &str = "entry/src/main/ets/pages/Index.ets";
const PAGE_TEXT: &str = "import { answer } from './Util';\nconst total = answer;\n";
const UTIL_TEXT: &str = "export const answer = 42;\n";
const EDITOR_TEXT: &str =
    "import { answer } from './Util';\nconst total = answer;\nconst editorOnly = 1;\n";
const STDIN_TEXT: &str = "const answer = 1;\nconst total = answer;\n";
const WAIT: Duration = Duration::from_secs(30);

fn options() -> HostOptions {
    HostOptions {
        shutdown_timeout: Duration::from_secs(2),
        idle_timeout: None,
        verbose: false,
        watch_interrupt: false,
        budget: hapx::lsp::host::HostBudget::default(),
    }
}

/// A temporary workspace shared by the host and the CLI under test.
struct Env {
    _temp: tempfile::TempDir,
    root: PathBuf,
    runtime: PathBuf,
    home: PathBuf,
}

impl Env {
    fn new(host_sdk: bool, toolchain: bool) -> Self {
        // `/tmp` keeps the AF_UNIX endpoint under SUN_LEN on macOS; the default
        // per-user temp directory plus `runtime/lsp-host.sock` is too long.
        let temp = tempfile::Builder::new()
            .prefix("hx")
            .tempdir_in("/tmp")
            .unwrap();
        let root = temp.path().canonicalize().unwrap();
        let runtime = root.join("runtime");
        let home = root.join("home");
        fs::create_dir_all(&runtime).unwrap();
        fs::create_dir_all(&home).unwrap();
        // The host's hermetic session configuration uses this directory as its
        // SDK root. A toolchain registered for the CLI symlinks its `sdk/default`
        // at the same directory, so a compatible reuse target really has the
        // configuration the invocation selected; the declarations (when present)
        // make the host's SDK surface available without a user installation.
        let sdk = runtime.join("lsp-host-sdk-unavailable");
        fs::create_dir_all(&sdk).unwrap();
        if host_sdk {
            fs::create_dir_all(sdk.join("openharmony/ets/api")).unwrap();
            fs::write(
                sdk.join(SDK_API_REL).join("@ohos.ability.d.ts"),
                ABILITY_DECLARATION,
            )
            .unwrap();
        }
        if toolchain {
            let ide = home.join("data/toolchains/api-6.0-ide-1.0/ide");
            fs::create_dir_all(ide.join("sdk")).unwrap();
            std::os::unix::fs::symlink(&sdk, ide.join("sdk/default")).unwrap();
            fs::write(
                sdk.join("sdk-pkg.json"),
                "{\"data\":{\"version\":\"6.0\"}}\n",
            )
            .unwrap();
        }
        Self {
            _temp: temp,
            root,
            runtime,
            home,
        }
    }

    fn add_project(&self, name: &str) -> PathBuf {
        let project = self.root.join(name);
        SdkFixture::new()
            .project_file(
                "AppScope/app.json5",
                "{ \"app\": { \"bundleName\": \"com.example.demo\" } }\n",
            )
            .project_file(UTIL, UTIL_TEXT)
            .project_file(PAGE, PAGE_TEXT)
            .materialize_at(&project, &self.root.join(format!("unused-sdk-{name}")))
            .unwrap();
        project.canonicalize().unwrap()
    }

    fn socket(&self) -> PathBuf {
        self.runtime.join(IPC_SOCKET_FILE)
    }

    /// The real CLI with this fixture's environment, ready to spawn.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
        command
            .args(args)
            .current_dir(&self.root)
            .env("NO_COLOR", "1")
            .env("HAPX_HOME", &self.home)
            .env("HAPX_RUNTIME_DIR", &self.runtime)
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_DATA_DIR")
            .env_remove("HAPX_STATE_DIR")
            .env_remove("HAPX_CACHE_DIR");
        command
    }

    /// Run the real CLI with a hard deadline so a client hang fails the test
    /// instead of blocking the suite.
    fn run(&self, args: &[&str], stdin: Option<&str>) -> Output {
        let mut command = self.command(args);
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
        wait_with_deadline(child)
    }
}

fn wait_with_deadline(mut child: Child) -> Output {
    let deadline = Instant::now() + WAIT;
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!(
                "the code process did not finish within {WAIT:?}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        thread::sleep(Duration::from_millis(20));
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

fn warning_codes(document: &Value) -> Vec<&str> {
    document["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|warning| warning["code"].as_str())
        .collect()
}

/// The real host bound to the temporary runtime's default IPC endpoint.
struct RunningHost {
    stop: Arc<AtomicBool>,
    result: mpsc::Receiver<anyhow::Result<HostReport>>,
    handle: JoinHandle<()>,
}

impl RunningHost {
    fn start(env: &Env) -> Self {
        Self::start_at(env, Endpoint::Unix(env.socket()))
    }

    fn start_at(env: &Env, endpoint: Endpoint) -> Self {
        let server = HostServer::start(endpoint, &env.runtime, options()).expect("host starts");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let (sender, result) = mpsc::channel();
        let handle = thread::spawn(move || {
            let _ = sender.send(server.run(&stop_for_thread));
        });
        Self {
            stop,
            result,
            handle,
        }
    }

    fn finish(self) -> HostReport {
        self.stop.store(true, Ordering::SeqCst);
        let report = self
            .result
            .recv_timeout(WAIT)
            .expect("the host stopped within the budget")
            .expect("the host run succeeded");
        self.handle.join().expect("the host thread joined");
        report
    }
}

/// A direct standard-LSP client used as the "editor" in overlay tests.
struct Peer {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: i32,
}

impl Peer {
    fn connect(env: &Env) -> Self {
        let stream = UnixStream::connect(env.socket()).expect("peer connects to the host");
        stream
            .set_read_timeout(Some(WAIT))
            .expect("peer read timeout");
        let reader = BufReader::new(stream.try_clone().unwrap());
        Self {
            stream,
            reader,
            next_id: 1,
        }
    }

    fn send(&mut self, message: &Message) {
        message.write(&mut self.stream).unwrap();
        self.stream.flush().unwrap();
    }

    fn recv(&mut self) -> Message {
        arkts_lsp::server::read_message(&mut self.reader)
            .expect("peer frame")
            .expect("peer message")
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&Message::Request(Request::new(
            RequestId::from(id),
            method.to_owned(),
            params,
        )));
        loop {
            match self.recv() {
                Message::Response(response) if response.id == RequestId::from(id) => {
                    return response.response_result.expect("the host answered");
                }
                Message::Request(request) => self.send(&Message::Response(Response::new_ok(
                    request.id,
                    Value::Null,
                ))),
                Message::Notification(_) => {}
                other => panic!("unexpected peer message: {other:?}"),
            }
        }
    }

    fn initialize(&mut self, root: &Path) {
        let uri = arkts_lsp::text::path_to_uri(root);
        let result = self.request(
            "initialize",
            json!({
                "processId": null,
                "rootUri": uri,
                "workspaceFolders": [{ "uri": uri, "name": "app" }],
                "capabilities": { "general": { "positionEncodings": ["utf-16"] } },
            }),
        );
        assert_eq!(result["serverInfo"]["name"], "hapx-lsp-host");
        self.send(&Message::Notification(Notification::new(
            "initialized".to_owned(),
            json!({}),
        )));
    }

    fn open(&mut self, uri: &str, version: i32, text: &str) {
        self.send(&Message::Notification(Notification::new(
            "textDocument/didOpen".to_owned(),
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "typescript",
                    "version": version,
                    "text": text,
                }
            }),
        )));
    }

    fn definition(&mut self, uri: &str, line: u32, character: u32) -> Value {
        self.request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
        )
    }
}

/// What the fake standard-LSP endpoint does.
#[derive(Clone, Copy)]
enum Script {
    /// A compatible native host that never answers the query request.
    IgnoreDefinition,
    /// A compatible native host that closes after reading the query request.
    CloseOnDefinition,
    /// A compatible native host that never answers initialize.
    IgnoreInitialize,
    /// A host that identifies itself as a non-native backend.
    NotNative,
    /// A native host whose scoped configuration selected another DevEco root.
    ForeignToolchain,
}

/// The frames a scripted endpoint observed, and how many connections it got.
#[derive(Clone, Default)]
struct Recorded {
    frames: Arc<Mutex<Vec<Value>>>,
    connections: Arc<AtomicUsize>,
}

impl Recorded {
    fn methods(&self) -> Vec<String> {
        self.frames
            .lock()
            .unwrap()
            .iter()
            .filter_map(|frame| frame.get("method").and_then(Value::as_str))
            .map(str::to_owned)
            .collect()
    }

    fn count(&self, method: &str) -> usize {
        self.methods().iter().filter(|seen| *seen == method).count()
    }
}

/// A purpose-built standard-LSP endpoint on the host socket.
struct FakeHost {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    recorded: Recorded,
}

impl FakeHost {
    fn start(env: &Env, script: Script, project: PathBuf) -> Self {
        let listener = UnixListener::bind(env.socket()).expect("fake host binds");
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let recorded = Recorded::default();
        let recorded_for_thread = recorded.clone();
        let sdk_root = env.runtime.join("lsp-host-sdk-unavailable");
        let handle = thread::spawn(move || {
            while !stop_for_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        recorded_for_thread
                            .connections
                            .fetch_add(1, Ordering::SeqCst);
                        serve_fake(stream, script, &project, &sdk_root, &recorded_for_thread);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
            recorded,
        }
    }

    fn finish(mut self) -> Recorded {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            handle.join().unwrap();
        }
        self.recorded
    }
}

fn serve_fake(
    stream: UnixStream,
    script: Script,
    project: &Path,
    sdk_root: &Path,
    recorded: &Recorded,
) {
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        let message = match arkts_lsp::server::read_message(&mut reader) {
            Ok(Some(message)) => message,
            Ok(None) | Err(_) => return,
        };
        let method = match &message {
            Message::Request(request) => request.method.clone(),
            Message::Notification(notification) => notification.method.clone(),
            Message::Response(response) => {
                let _ = response;
                "response".to_owned()
            }
        };
        let params = match &message {
            Message::Request(request) => Some(request.params.clone()),
            Message::Notification(notification) => Some(notification.params.clone()),
            Message::Response(_) => None,
        };
        recorded
            .frames
            .lock()
            .unwrap()
            .push(json!({ "method": method, "params": params }));
        match message {
            Message::Request(request) if request.method == "initialize" => {
                if matches!(script, Script::IgnoreInitialize) {
                    continue;
                }
                let native = !matches!(script, Script::NotNative);
                let toolchain_root = match script {
                    Script::ForeignToolchain => json!("/foreign/deveco"),
                    _ => Value::Null,
                };
                let uri = arkts_lsp::text::path_to_uri(project);
                let result = json!({
                    "capabilities": {
                        "positionEncoding": "utf-16",
                        "definitionProvider": true,
                        "experimental": {
                            "hapx": {
                                "host": "hapx-lsp-host",
                                "native": native,
                                "maturity": "technical-preview",
                                "workspace": {
                                    "roots": [uri],
                                    "attached": [{
                                        "root": project.display().to_string(),
                                        "sdkRoot": sdk_root.display().to_string(),
                                        "toolchainRoot": toolchain_root,
                                        "inputsComplete": true,
                                        "sdkAvailable": true,
                                        "loadTruncated": false,
                                        "inputFailures": 0,
                                        "targets": 1
                                    }],
                                    "degraded": null
                                }
                            }
                        }
                    },
                    "serverInfo": { "name": "hapx-lsp-host", "version": "test" }
                });
                let _ = Message::Response(Response::new_ok(request.id, result)).write(&mut writer);
                let _ = writer.flush();
            }
            Message::Request(request) if request.method == "shutdown" => {
                let _ =
                    Message::Response(Response::new_ok(request.id, Value::Null)).write(&mut writer);
                let _ = writer.flush();
            }
            Message::Request(request) if request.method == "textDocument/definition" => {
                match script {
                    Script::CloseOnDefinition => return,
                    Script::IgnoreDefinition | Script::IgnoreInitialize => continue,
                    _ => {
                        let result = json!({
                            "uri": arkts_lsp::text::path_to_uri(&project.join(UTIL)),
                            "range": {
                                "start": { "line": 0, "character": 13 },
                                "end": { "line": 0, "character": 19 }
                            }
                        });
                        let _ = Message::Response(Response::new_ok(request.id, result))
                            .write(&mut writer);
                        let _ = writer.flush();
                    }
                }
            }
            Message::Notification(notification) if notification.method == "exit" => return,
            _ => {}
        }
    }
}

#[test]
fn shared_definition_is_answered_by_the_running_host_and_the_host_survives() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    let page = project.join(PAGE);
    let host = RunningHost::start(&env);

    let first = env.run(
        &[
            "code",
            "definition",
            &page.display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    let document = json(&first);
    assert_eq!(document["schema"], "hapx-code-query/1");
    assert_eq!(document["query"], "definition");
    assert_eq!(document["mode"], "sharedHost");
    assert_eq!(document["backend"], "native");
    assert_eq!(document["status"], "ok");
    assert_eq!(document["complete"], true);
    assert_eq!(document["content"]["source"], "disk");
    assert_eq!(document["content"]["bytes"], PAGE_TEXT.len());
    let locations = document["result"]["locations"].as_array().unwrap();
    assert_eq!(locations.len(), 1);
    assert_eq!(
        locations[0]["file"],
        project.join(UTIL).display().to_string()
    );
    assert_eq!(locations[0]["range"]["start"]["line"], 1);
    assert_eq!(locations[0]["range"]["start"]["column"], 14);

    // The endpoint is the user-global runtime socket; nothing is registered per
    // project and no project-local listener is created.
    assert!(
        env.socket().exists(),
        "the host socket lives in the runtime"
    );
    assert!(!project.join(IPC_SOCKET_FILE).exists());
    assert!(!project.join("lsp-host.json").exists());

    // A second invocation connects again: the first session released only its
    // own connection and never stopped the host.
    let second = env.run(
        &[
            "code",
            "definition",
            &page.display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(second.status.code(), Some(0), "{}", stderr(&second));
    assert_eq!(json(&second)["mode"], "sharedHost");

    let report = host.finish();
    assert_eq!(report.connections, 2);
    assert_eq!(report.reason, ShutdownReason::Stopped);
}

#[test]
fn a_host_that_has_not_loaded_the_target_project_attaches_it_for_the_query() {
    let env = Env::new(true, true);
    let target = env.add_project("target");
    let other = env.add_project("other");
    let host = RunningHost::start(&env);

    // Another connection has already loaded a different project; the target is
    // not resident in the host yet.
    let mut editor = Peer::connect(&env);
    editor.initialize(&other);
    editor.open(
        &arkts_lsp::text::path_to_uri(&other.join(PAGE)),
        1,
        PAGE_TEXT,
    );

    let output = env.run(
        &[
            "code",
            "definition",
            &target.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "sharedHost");
    assert_eq!(document["status"], "ok");
    assert_eq!(
        document["result"]["locations"][0]["file"],
        target.join(UTIL).display().to_string()
    );

    let report = host.finish();
    assert_eq!(report.connections, 2);
}

#[test]
fn the_discovery_record_is_the_entry_for_a_host_on_another_endpoint() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    // The host binds an ephemeral loopback TCP endpoint while the configured
    // default is IPC. Only the discovery record names the live endpoint.
    let host = RunningHost::start_at(&env, Endpoint::Tcp("127.0.0.1:0".parse().unwrap()));
    let record: Value = serde_json::from_slice(
        &fs::read(env.runtime.join("lsp-host.json")).expect("the host published its endpoint"),
    )
    .unwrap();
    let endpoint = record["endpoint"].as_str().unwrap().to_owned();
    assert!(endpoint.starts_with("tcp:127.0.0.1:"));
    assert!(!env.socket().exists(), "the host did not bind IPC");

    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "sharedHost");
    assert_eq!(document["status"], "ok");

    let report = host.finish();
    assert_eq!(report.connections, 1);
}

#[test]
fn a_stale_discovery_record_falls_through_to_the_live_configured_endpoint() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    let host = RunningHost::start(&env);
    // The record points at a socket nobody listens on; the resolved default
    // endpoint is the host that is actually running.
    let ghost = env.runtime.join("ghost.sock");
    fs::write(
        env.runtime.join("lsp-host.json"),
        serde_json::to_vec(&json!({
            "schema": 1,
            "endpoint": format!("unix:{}", ghost.display()),
            "transport": "ipc",
            "pid": std::process::id(),
            "version": "test",
            "started": 0,
        }))
        .unwrap(),
    )
    .unwrap();

    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "sharedHost");
    assert_eq!(document["status"], "ok");
    assert!(
        warning_codes(&document).is_empty(),
        "a stale recorded endpoint is not a diagnosis: {:?}",
        warning_codes(&document)
    );

    let report = host.finish();
    assert_eq!(report.connections, 1);
}

#[test]
fn stdin_overlay_is_this_sessions_only_and_never_reads_or_overwrites_the_editor_overlay() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    let page = project.join(PAGE);
    let page_uri = arkts_lsp::text::path_to_uri(&page);
    let util_uri = arkts_lsp::text::path_to_uri(&project.join(UTIL));
    let host = RunningHost::start(&env);

    let mut editor = Peer::connect(&env);
    editor.initialize(&project);
    editor.open(&page_uri, 7, EDITOR_TEXT);

    // The stdin overlay declares `answer` locally, so the definition must stay
    // in the page rather than follow the disk/editor import.
    let stdin = env.run(
        &[
            "code",
            "definition",
            &page.display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--content-stdin",
            "--json",
        ],
        Some(STDIN_TEXT),
    );
    assert_eq!(stdin.status.code(), Some(0), "{}", stderr(&stdin));
    let document = json(&stdin);
    assert_eq!(document["mode"], "sharedHost");
    assert_eq!(document["content"]["source"], "stdin");
    assert_eq!(document["content"]["sha256"].as_str().unwrap().len(), 64);
    let locations = document["result"]["locations"].as_array().unwrap();
    assert_eq!(locations.len(), 1);
    assert_eq!(
        locations[0]["file"],
        page.display().to_string(),
        "the definition comes from the stdin text, not from disk or the editor"
    );
    assert_eq!(locations[0]["range"]["start"]["line"], 1);
    assert_eq!(locations[0]["range"]["start"]["column"], 7);

    // The editor's own overlay is untouched: its unsaved text still says the
    // import is the declaration, with no `editorOnly` leak and no stdin text.
    let editor_result = editor.definition(&page_uri, 1, 14);
    let editor_locations = editor_result.as_array().unwrap();
    assert_eq!(editor_locations.len(), 1);
    assert_eq!(editor_locations[0]["uri"], util_uri);

    // A disk query while the editor buffer is unsaved answers from disk.
    let disk = env.run(
        &[
            "code",
            "definition",
            &page.display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(disk.status.code(), Some(0), "{}", stderr(&disk));
    let disk = json(&disk);
    assert_eq!(disk["content"]["source"], "disk");
    assert_eq!(
        disk["result"]["locations"][0]["file"],
        project.join(UTIL).display().to_string(),
        "the disk query never reads the editor's unsaved overlay"
    );

    // Editor, the stdin query and the disk query: three short-lived host
    // connections, and the editor's is still open.
    let report = host.finish();
    assert_eq!(report.connections, 3);
}

#[test]
fn no_host_and_a_stale_endpoint_fall_back_to_standalone() {
    let env = Env::new(false, true);
    let project = env.add_project("app");
    let page = project.join(PAGE);

    let absent = env.run(
        &[
            "code",
            "definition",
            &page.display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(absent.status.code(), Some(0), "{}", stderr(&absent));
    let document = json(&absent);
    assert_eq!(document["mode"], "standalone");
    assert_eq!(document["backend"], "native");
    assert!(
        warning_codes(&document)
            .iter()
            .all(|code| !code.starts_with("host-")),
        "an absent host is not a diagnosis: {:?}",
        warning_codes(&document)
    );

    // A socket file nobody listens on is a stale endpoint, not a host.
    let stale = UnixListener::bind(env.socket()).unwrap();
    drop(stale);
    assert!(env.socket().exists());

    let output = env.run(
        &[
            "code",
            "definition",
            &page.display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "standalone");
    assert_eq!(document["status"], "ok");
    assert!(
        warning_codes(&document)
            .iter()
            .all(|code| !code.starts_with("host-")),
        "{:?}",
        warning_codes(&document)
    );
}

#[test]
fn standalone_never_contacts_a_running_host() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    let host = RunningHost::start(&env);

    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--standalone",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "standalone");
    assert_eq!(document["backend"], "native");
    assert_eq!(document["status"], "ok");

    let report = host.finish();
    assert_eq!(
        report.connections, 0,
        "--standalone must not connect to or create a host"
    );
}

#[test]
fn an_explicit_sdk_root_keeps_the_query_standalone() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    let host = RunningHost::start(&env);
    let sdk = env.runtime.join("lsp-host-sdk-unavailable");

    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--sdk-root",
            &sdk.display().to_string(),
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "standalone");
    assert_eq!(document["backend"], "native");

    let report = host.finish();
    assert_eq!(
        report.connections, 0,
        "an explicit SDK selection is not combined with the host's own configuration"
    );
}

#[test]
fn the_default_deveco_backend_never_reuses_the_native_host() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    let host = RunningHost::start(&env);

    // Without a DevEco ace-server the default backend fails discovery exactly as
    // before; it does not silently become the native host answer.
    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    let text = stderr(&output);
    assert!(
        text.contains("language server") || text.contains("toolchain"),
        "{text}"
    );

    let report = host.finish();
    assert_eq!(report.connections, 0);
}

#[test]
fn a_complete_empty_host_answer_is_explicit() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    let host = RunningHost::start(&env);

    // The `const` keyword at 2:1 declares nothing.
    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:1",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "sharedHost");
    assert_eq!(document["status"], "empty");
    assert_eq!(document["complete"], true);
    assert_eq!(document["result"]["locations"].as_array().unwrap().len(), 0);

    let report = host.finish();
    assert_eq!(report.connections, 1);
}

#[test]
fn the_shared_answer_reports_the_hosts_completeness() {
    let env = Env::new(false, true);
    let project = env.add_project("app");
    let host = RunningHost::start(&env);

    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "sharedHost");
    assert_eq!(document["backend"], "native");
    assert_eq!(document["status"], "incomplete");
    assert_eq!(document["complete"], false);
    assert!(
        warning_codes(&document).contains(&"sdk-incomplete"),
        "{:?}",
        warning_codes(&document)
    );

    let report = host.finish();
    assert_eq!(report.connections, 1);
}

#[test]
fn an_incompatible_backend_falls_back_to_standalone_with_a_diagnosis() {
    let env = Env::new(false, true);
    let project = env.add_project("app");
    let fake = FakeHost::start(&env, Script::NotNative, project.clone());

    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "standalone");
    assert_eq!(document["backend"], "native");
    assert!(
        warning_codes(&document).contains(&"host-incompatible"),
        "{:?}",
        warning_codes(&document)
    );

    let recorded = fake.finish();
    assert_eq!(recorded.count("textDocument/definition"), 0);
}

/// The native shared-host initialize carries the CLI's explicit grammar, so a
/// `hapx code --lang` query does not fall back to the host's default silently.
#[test]
fn code_forwards_language_mode_to_the_shared_host_initialize() {
    let env = Env::new(false, true);
    let project = env.add_project("app");
    let fake = FakeHost::start(&env, Script::IgnoreDefinition, project.clone());
    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--lang",
            "ets-static",
            "--timeout-ms",
            "300",
            "--initialize-timeout-ms",
            "10000",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let recorded = fake.finish();
    let frames = recorded.frames.lock().unwrap();
    let initialize = frames
        .iter()
        .find(|frame| frame["method"] == "initialize")
        .expect("the native initialize frame was recorded");
    assert_eq!(
        initialize["params"]["initializationOptions"]["hapx"]["languageMode"], "ets-static",
        "the CLI mode reaches the shared-host initialize"
    );
}

#[test]
fn a_query_timeout_is_reported_cleaned_up_and_never_retried() {
    let env = Env::new(false, true);
    let project = env.add_project("app");
    let fake = FakeHost::start(&env, Script::IgnoreDefinition, project.clone());

    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--timeout-ms",
            "300",
            "--initialize-timeout-ms",
            "10000",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "sharedHost");
    assert_eq!(document["backend"], "native");
    assert_eq!(document["status"], "timeout");
    assert_eq!(document["complete"], false);
    assert!(
        warning_codes(&document).contains(&"host-timeout"),
        "{:?}",
        warning_codes(&document)
    );

    let recorded = fake.finish();
    assert_eq!(
        recorded.count("textDocument/definition"),
        1,
        "the submitted request is never retried"
    );
    assert_eq!(
        recorded.count("shutdown"),
        1,
        "cleanup sends the standard shutdown"
    );
    assert_eq!(recorded.count("exit"), 1, "cleanup sends exit");
    assert_eq!(recorded.connections.load(Ordering::SeqCst), 1);
}

#[test]
fn an_initialize_timeout_falls_back_with_an_explicit_diagnosis() {
    let env = Env::new(false, true);
    let project = env.add_project("app");
    let fake = FakeHost::start(&env, Script::IgnoreInitialize, project.clone());

    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--initialize-timeout-ms",
            "200",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "standalone");
    assert_eq!(document["backend"], "native");
    assert!(
        warning_codes(&document).contains(&"host-initialize-timeout"),
        "{:?}",
        warning_codes(&document)
    );
    let recorded = fake.finish();
    assert_eq!(
        recorded.count("textDocument/definition"),
        0,
        "no query is submitted after a failed initialize"
    );
}

#[test]
fn a_permission_failure_keeps_an_explicit_diagnosis() {
    let env = Env::new(false, true);
    let project = env.add_project("app");
    let host = RunningHost::start(&env);
    fs::set_permissions(env.socket(), fs::Permissions::from_mode(0o000)).unwrap();

    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    // Restore the socket before the host's cleanup unlinks it.
    fs::set_permissions(env.socket(), fs::Permissions::from_mode(0o600)).unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "standalone");
    assert!(
        warning_codes(&document).contains(&"host-permission"),
        "{:?}",
        warning_codes(&document)
    );

    let report = host.finish();
    assert_eq!(report.connections, 0);
}

#[test]
fn a_connection_lost_after_submission_is_a_failure_not_a_replay() {
    let env = Env::new(false, true);
    let project = env.add_project("app");
    let fake = FakeHost::start(&env, Script::CloseOnDefinition, project.clone());

    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "sharedHost");
    assert_eq!(document["status"], "failed");
    assert!(
        warning_codes(&document).contains(&"host-connection-lost"),
        "{:?}",
        warning_codes(&document)
    );

    let recorded = fake.finish();
    assert_eq!(recorded.count("textDocument/definition"), 1);
    assert_eq!(
        recorded.connections.load(Ordering::SeqCst),
        1,
        "a submitted request is not replayed on a new connection"
    );
}

#[test]
fn a_host_with_a_different_sdk_configuration_falls_back_with_a_diagnosis() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    let host = RunningHost::start(&env);

    // The host loaded its base with the fixture SDK. Repoint the CLI toolchain
    // at a different (equally valid) SDK: reuse would answer from an analysis
    // configuration this invocation did not select.
    let other = env.runtime.join("other-sdk");
    fs::create_dir_all(other.join("openharmony/ets/api")).unwrap();
    fs::write(
        other.join("sdk-pkg.json"),
        "{\"data\":{\"version\":\"6.0\"}}\n",
    )
    .unwrap();
    fs::write(
        other.join(SDK_API_REL).join("@ohos.ability.d.ts"),
        ABILITY_DECLARATION,
    )
    .unwrap();
    let ide = env.home.join("data/toolchains/api-6.0-ide-1.0/ide");
    fs::remove_file(ide.join("sdk/default")).unwrap();
    std::os::unix::fs::symlink(&other, ide.join("sdk/default")).unwrap();

    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "standalone");
    assert_eq!(document["backend"], "native");
    assert_eq!(document["status"], "ok");
    assert!(
        warning_codes(&document).contains(&"host-config-incompatible"),
        "{:?}",
        warning_codes(&document)
    );

    let report = host.finish();
    assert_eq!(
        report.connections, 1,
        "the session was opened and then abandoned"
    );
}

#[test]
fn a_host_with_a_different_toolchain_falls_back_with_a_diagnosis() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    let fake = FakeHost::start(&env, Script::ForeignToolchain, project.clone());

    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "standalone");
    assert_eq!(document["backend"], "native");
    assert!(
        warning_codes(&document).contains(&"host-config-incompatible"),
        "{:?}",
        warning_codes(&document)
    );

    let recorded = fake.finish();
    assert_eq!(
        recorded.count("textDocument/definition"),
        0,
        "a different toolchain is not used for the query"
    );
}

#[test]
fn a_symlinked_project_root_reuses_the_canonical_host_base() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    let linked = env.root.join("linked-app");
    std::os::unix::fs::symlink(&project, &linked).unwrap();
    let host = RunningHost::start(&env);

    let output = env.run(
        &[
            "code",
            "definition",
            &linked.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "sharedHost");
    assert_eq!(document["status"], "ok");
    assert_eq!(
        document["project"]["root"],
        project.display().to_string(),
        "the answer names the canonical project root, not the symlink spelling"
    );
    assert_eq!(
        document["result"]["locations"][0]["file"],
        project.join(UTIL).display().to_string()
    );

    let report = host.finish();
    assert_eq!(report.connections, 1);
}

#[test]
fn concurrent_queries_release_only_their_own_connections() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    let host = RunningHost::start(&env);
    let page = project.join(PAGE).display().to_string();
    let args = [
        "code",
        "definition",
        page.as_str(),
        "--at",
        "2:15",
        "--experimental",
        "--json",
    ];

    let children: Vec<Child> = (0..4)
        .map(|_| {
            env.command(&args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let output = wait_with_deadline(child);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let document = json(&output);
        assert_eq!(document["mode"], "sharedHost");
        assert_eq!(document["status"], "ok");
    }

    let report = host.finish();
    assert_eq!(
        report.connections, 4,
        "each concurrent query owns exactly one short-lived connection"
    );
    assert_eq!(report.reason, ShutdownReason::Stopped);
}

#[test]
fn auto_and_standalone_answers_are_semantically_equal() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    let host = RunningHost::start(&env);
    let page = project.join(PAGE).display().to_string();

    let auto = env.run(
        &[
            "code",
            "definition",
            page.as_str(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    let standalone = env.run(
        &[
            "code",
            "definition",
            page.as_str(),
            "--at",
            "2:15",
            "--experimental",
            "--standalone",
            "--json",
        ],
        None,
    );
    assert_eq!(auto.status.code(), Some(0), "{}", stderr(&auto));
    assert_eq!(standalone.status.code(), Some(0), "{}", stderr(&standalone));
    let (auto, standalone) = (json(&auto), json(&standalone));
    assert_eq!(auto["mode"], "sharedHost");
    assert_eq!(standalone["mode"], "standalone");
    for field in [
        "schema",
        "query",
        "backend",
        "status",
        "complete",
        "target",
        "project",
        "content",
        "positionEncoding",
        "result",
    ] {
        assert_eq!(
            auto[field], standalone[field],
            "the same invocation must mean the same thing in both modes: {field}\nauto={auto}\nstandalone={standalone}"
        );
    }

    let report = host.finish();
    assert_eq!(
        report.connections, 1,
        "only the auto invocation connected; --standalone never probes"
    );
}

#[test]
fn auto_without_a_host_leaves_no_runtime_state() {
    let env = Env::new(true, true);
    let project = env.add_project("app");
    let before = runtime_entries(&env);

    let output = env.run(
        &[
            "code",
            "definition",
            &project.join(PAGE).display().to_string(),
            "--at",
            "2:15",
            "--experimental",
            "--json",
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output);
    assert_eq!(document["mode"], "standalone");
    assert_eq!(document["status"], "ok");
    assert_eq!(runtime_entries(&env), before, "the probe created no state");
    assert!(!env.runtime.join("lsp-host.json").exists());
    assert!(!env.socket().exists());
}

fn runtime_entries(env: &Env) -> Vec<String> {
    let mut entries: Vec<String> = fs::read_dir(&env.runtime)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    entries
}
