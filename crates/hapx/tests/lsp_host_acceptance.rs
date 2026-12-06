// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Real-process acceptance for the user-global `lsp-host`.
//!
//! Every case spawns the real `hapx serve lsp-host` binary with a temporary
//! `HAPX_HOME`/`HAPX_RUNTIME_DIR`, talks standard LSP frames over the published
//! IPC or loopback-TCP endpoint, and reads the host's own read-only metering
//! through `hapx/hostStatus`. Two worktrees, configuration variants and
//! independent standalone answers are real temporary fixtures; nothing reads
//! the developer's home, a toolchain installation or the network.
//!
//! The host process is the fact source for sharing: the tests assert that a
//! second connection does not add a load, a parse or a unique content byte, and
//! that a different path's first read does grow `reads`. They never add
//! connection counters themselves, and they never turn logical per-context
//! bytes into a claimed physical total.
#![cfg(unix)]

use std::{
    fs,
    io::{self, BufReader, Write as _},
    net::TcpStream,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use arkts_lsp_test_support::sdk_fixture::{
    ABILITY_DECLARATION, ProductVariant, SDK_API_REL, SdkFixture, build_profile_with_products,
    module_manifest_with_devices,
};
use hapx::lsp::host::{Discovery, IPC_SOCKET_FILE, read_discovery};
use lsp_server::{Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(30);
const PAGE: &str = "entry/src/main/ets/pages/Index.ets";
const UTIL: &str = "entry/src/main/ets/pages/Util.ets";
const INDEX_TEXT: &str = "import { answer } from './Util';\nconst total = answer;\nexport function fixtureSymbol(): number {\n  return total;\n}\n";
const UTIL_TEXT: &str = "export const answer = 42;\n";

fn path_to_uri(path: &Path) -> String {
    arkts_lsp::text::path_to_uri(path)
}

fn uri_to_path(uri: &str) -> PathBuf {
    arkts_lsp::text::uri_to_path(uri).expect("the host answers with file URIs")
}

/// A temporary workspace shared by the spawned host and the CLI under test.
struct Env {
    _temp: tempfile::TempDir,
    root: PathBuf,
    runtime: PathBuf,
    home: PathBuf,
}

impl Env {
    fn new() -> Self {
        // `/tmp` keeps the AF_UNIX endpoint under SUN_LEN on macOS; the default
        // per-user temp directory plus `runtime/lsp-host.sock` is too long.
        let temp = tempfile::Builder::new()
            .prefix("hx")
            .tempdir_in("/tmp")
            .expect("tempdir");
        let root = temp.path().canonicalize().expect("canonical temp root");
        let runtime = root.join("runtime");
        let home = root.join("home");
        fs::create_dir_all(&runtime).expect("runtime directory");
        fs::create_dir_all(&home).expect("home directory");
        fs::create_dir_all(root.join("tmp")).expect("temporary directory");
        Self {
            _temp: temp,
            root,
            runtime,
            home,
        }
    }

    fn socket(&self) -> PathBuf {
        self.runtime.join(IPC_SOCKET_FILE)
    }

    /// A hermetic SDK tree with an identity file. The declarations are
    /// deliberately absent: the acceptance cases assert project-source sharing
    /// and local imports, not SDK API resolution, and an empty declaration
    /// surface keeps `workspace/symbol`'s completeness rule in scope.
    fn sdk(&self, label: &str) -> PathBuf {
        let sdk = self.root.join(format!("sdk-{label}"));
        fs::create_dir_all(sdk.join("openharmony/ets/api")).expect("sdk root");
        fs::write(
            sdk.join("sdk-pkg.json"),
            format!(
                "{{\"data\":{{\"version\":\"{label}\",\"platformVersion\":\"{label}\",\"apiVersion\":\"6\"}}}}\n"
            ),
        )
        .expect("sdk identity");
        sdk.canonicalize().expect("canonical sdk")
    }

    /// The same hermetic SDK with one real declaration, for the reuse
    /// contract: a short query only accepts a host base whose SDK surface is
    /// available, so this fixture reports a complete base.
    fn sdk_with_declaration(&self, label: &str) -> PathBuf {
        let sdk = self.sdk(label);
        fs::create_dir_all(sdk.join(SDK_API_REL)).expect("sdk api directory");
        fs::write(
            sdk.join(SDK_API_REL).join("@ohos.ability.d.ts"),
            ABILITY_DECLARATION,
        )
        .expect("sdk declaration");
        sdk
    }

    /// Register `sdk` under a toolchain name the store can select exactly.
    fn toolchain(&self, name: &str, sdk: &Path) {
        let ide = self.home.join("data/toolchains").join(name).join("ide");
        fs::create_dir_all(ide.join("sdk")).expect("toolchain sdk directory");
        std::os::unix::fs::symlink(sdk, ide.join("sdk/default")).expect("toolchain sdk link");
    }

    /// A discoverable project with an explicit toolchain selection.
    #[expect(
        clippy::too_many_arguments,
        reason = "the variant axes are the test inputs; a builder would hide which \
                  manifest fact each case varies"
    )]
    fn project(
        &self,
        name: &str,
        toolchain: &str,
        product: &str,
        bundle_type: &str,
        devices: &[&str],
        bundle_name: &str,
        dependency: Option<&str>,
    ) -> PathBuf {
        let root = self.root.join(name);
        let build_profile = build_profile_with_products(&[hapx_product(product, bundle_type)]);
        let module_manifest = module_manifest_with_devices("entry", devices);
        let mut fixture = SdkFixture::new()
            .project_file("build-profile.json5", build_profile)
            .project_file("entry/src/main/module.json5", module_manifest)
            .project_file(
                "AppScope/app.json5",
                format!(
                    "{{ \"app\": {{ \"bundleName\": \"{bundle_name}\", \"bundleType\": \"{bundle_type}\" }} }}\n"
                ),
            )
            .project_file(PAGE, INDEX_TEXT)
            .project_file(UTIL, UTIL_TEXT);
        if let Some(dependency) = dependency {
            fixture = fixture.project_file(
                "entry/oh-package.json5",
                format!(
                    "{{ \"name\": \"entry\", \"version\": \"1.0.0\", \"dependencies\": {{ \"{dependency}\": \"1.0.0\" }} }}\n"
                ),
            );
        }
        fixture
            .materialize_project_at(&root)
            .expect("materialize project");
        fs::create_dir_all(root.join(".hapx")).expect("project config directory");
        fs::write(
            root.join(".hapx/config.toml"),
            format!("toolchain = \"{toolchain}\"\n"),
        )
        .expect("project toolchain selection");
        root.canonicalize().expect("canonical project root")
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("hapx starts");
        let deadline = Instant::now() + WAIT;
        loop {
            if child.try_wait().expect("child status").is_some() {
                return child.wait_with_output().expect("child output");
            }
            if Instant::now() >= deadline {
                child.kill().expect("kill the stuck CLI");
                let output = child.wait_with_output().expect("child output");
                panic!(
                    "the CLI did not finish within {WAIT:?}\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        // Start from an empty environment so a developer's HAPX_TOOLCHAIN,
        // HAPX_DEVECO_ROOT, HOME, proxy or XDG selection cannot change the
        // fixture's toolchain/SDK resolution. Only the process basics and this
        // fixture's paths are restored.
        let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
        command
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("NO_COLOR", "1")
            .env("HOME", &self.home)
            .env("TMPDIR", self.root.join("tmp"))
            .env("HAPX_HOME", &self.home)
            .env("HAPX_RUNTIME_DIR", &self.runtime);
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        command
    }
}

fn hapx_product<'a>(name: &'a str, bundle_type: &'a str) -> ProductVariant<'a> {
    ProductVariant {
        name,
        bundle_type: Some(bundle_type),
        runtime_os: Some("HarmonyOS"),
        compile_sdk: Some("6.0.0(20)"),
        compatible_sdk: Some("5.0.0(12)"),
        target_sdk: Some("6.0.0(20)"),
        ..ProductVariant::default()
    }
}

fn custom_build_profile(product: &str, target: &str) -> String {
    serde_json::to_string_pretty(&json!({
        "app": {
            "products": [{
                "name": product,
                "compileSdkVersion": "6.0.0(20)",
                "compatibleSdkVersion": "5.0.0(12)",
                "targetSdkVersion": "6.0.0(20)",
                "bundleType": "app",
                "runtimeOS": "HarmonyOS",
            }],
            "buildModeSet": [{ "name": "debug" }],
        },
        "modules": [{
            "name": "entry",
            "srcPath": "./entry",
            "targets": [{ "name": target, "applyToProducts": [product] }],
        }],
    }))
    .expect("the custom build profile serializes")
}

/// One spawned host process and its published endpoint.
struct RealHost {
    child: Child,
    record: Discovery,
}

impl RealHost {
    fn spawn(env: &Env, arguments: &[&str]) -> Self {
        let child = env
            .command(&["serve", "lsp-host", "--quiet"])
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("real lsp-host starts");
        let record = wait_for_discovery(&env.runtime);
        assert_eq!(
            record.pid,
            child.id(),
            "the discovery record names the spawned child PID"
        );
        eprintln!(
            "spawned hapx serve lsp-host pid={} transport={} endpoint={}",
            record.pid, record.transport, record.endpoint
        );
        Self { child, record }
    }

    fn pid(&self) -> u32 {
        self.record.pid
    }

    fn alive(&mut self) -> bool {
        self.child.try_wait().expect("child status").is_none()
    }

    fn stop(mut self, env: &Env) {
        assert!(
            self.child.try_wait().expect("child status").is_none(),
            "the host should still be running before the graceful stop"
        );
        // SIGINT is the documented cooperative stop: the host drains the
        // accept loop, releases endpoint/discovery and exits 0.
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGINT);
        }
        let status = wait_for_exit(&mut self.child);
        assert!(status.success(), "the host exits cleanly: {status:?}");
        assert!(
            !env.socket().exists(),
            "a graceful host exit removes its IPC socket"
        );
        assert_eq!(
            read_discovery(&env.runtime).expect("discovery is readable"),
            None,
            "a graceful host exit removes its discovery record"
        );
    }
}

fn wait_for_discovery(runtime: &Path) -> Discovery {
    let deadline = Instant::now() + WAIT;
    loop {
        match read_discovery(runtime) {
            Ok(Some(record)) => return record,
            Ok(None) => {}
            Err(error) => panic!("discovery record is unreadable: {error:#}"),
        }
        assert!(
            Instant::now() < deadline,
            "the host did not publish a discovery record within {WAIT:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(status) = child.try_wait().expect("child status") {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "the host process did not exit within {WAIT:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

enum Wire {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Clone for Wire {
    fn clone(&self) -> Self {
        self.try_clone().expect("clone the client stream")
    }
}

impl Wire {
    fn connect(record: &Discovery) -> Self {
        if let Some(path) = record.endpoint.strip_prefix("unix:") {
            let stream = UnixStream::connect(path).expect("connect to the IPC endpoint");
            stream
                .set_read_timeout(Some(WAIT))
                .expect("read timeout applies");
            Wire::Unix(stream)
        } else if let Some(address) = record.endpoint.strip_prefix("tcp:") {
            let stream = TcpStream::connect(address).expect("connect to the TCP endpoint");
            stream
                .set_read_timeout(Some(WAIT))
                .expect("read timeout applies");
            Wire::Tcp(stream)
        } else {
            panic!(
                "these acceptance tests use unix or tcp endpoints, got {}",
                record.endpoint
            );
        }
    }

    fn try_clone(&self) -> io::Result<Self> {
        match self {
            Wire::Unix(stream) => stream.try_clone().map(Wire::Unix),
            Wire::Tcp(stream) => stream.try_clone().map(Wire::Tcp),
        }
    }
}

impl io::Read for Wire {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Wire::Unix(stream) => stream.read(buffer),
            Wire::Tcp(stream) => stream.read(buffer),
        }
    }
}

impl io::Write for Wire {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Wire::Unix(stream) => stream.write(buffer),
            Wire::Tcp(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Wire::Unix(stream) => stream.flush(),
            Wire::Tcp(stream) => stream.flush(),
        }
    }
}

/// One real standard-LSP connection to the spawned host.
struct Client {
    reader: BufReader<Wire>,
    writer: Wire,
    next_id: i32,
}

impl Client {
    fn connect(record: &Discovery) -> Self {
        let stream = Wire::connect(record);
        let writer = stream.try_clone().expect("clone the client stream");
        Self {
            reader: BufReader::new(stream),
            writer,
            next_id: 1,
        }
    }

    fn send(&mut self, message: &Message) {
        message.write(&mut self.writer).expect("client write");
        self.writer.flush().expect("client flush");
    }

    fn recv(&mut self) -> Message {
        arkts_lsp::server::read_message(&mut self.reader)
            .expect("client read")
            .expect("the host sent a message")
    }

    fn send_request(&mut self, id: i32, method: &str, params: Value) {
        self.send(&Message::Request(Request::new(
            RequestId::from(id),
            method.to_owned(),
            params,
        )));
    }

    fn answer_server_requests(&mut self, method: &str, id: RequestId) {
        let result = if method == "workspace/configuration" {
            json!([{}])
        } else {
            Value::Null
        };
        self.send(&Message::Response(Response::new_ok(id, result)));
    }

    /// Read until the response for `id`, answering server requests and ignoring
    /// notifications.
    fn response(&mut self, id: i32) -> Value {
        loop {
            match self.recv() {
                Message::Response(response) if response.id == RequestId::from(id) => {
                    return response.response_result.unwrap_or_else(|error| {
                        panic!("request {id} failed: {error:?}");
                    });
                }
                Message::Request(request) => {
                    self.answer_server_requests(request.method.as_str(), request.id);
                }
                Message::Notification(_) => {}
                other => panic!("unexpected message before response {id}: {other:?}"),
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_request(id, method, params);
        self.response(id)
    }

    fn initialize(&mut self, roots: &[PathBuf], initialization_options: Value) -> Value {
        let folders: Vec<Value> = roots
            .iter()
            .map(|root| json!({ "uri": path_to_uri(root), "name": "fixture" }))
            .collect();
        let mut params = json!({
            "processId": null,
            "capabilities": {},
            "workspaceFolders": folders,
        });
        if !initialization_options.is_null() {
            params["initializationOptions"] = initialization_options;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.send_request(id, "initialize", params);
        let result = self.response(id);
        assert_eq!(
            result["serverInfo"]["name"], "hapx-lsp-host",
            "the spawned process is a native hapx host"
        );
        result
    }

    fn host_status(&mut self) -> Value {
        self.request("hapx/hostStatus", Value::Null)
    }

    fn symbols(&mut self, query: &str) -> Vec<String> {
        let result = self.request("workspace/symbol", json!({ "query": query }));
        symbol_names(&result)
    }

    fn diagnostics(&mut self, path: &Path) -> Value {
        self.request(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": path_to_uri(path) } }),
        )
    }

    fn definition(&mut self, path: &Path) -> Value {
        self.request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": path_to_uri(path) },
                "position": { "line": 1, "character": 14 },
            }),
        )
    }

    fn open(&mut self, path: &Path, version: i32, text: &str) {
        self.send(&Message::Notification(Notification::new(
            "textDocument/didOpen".to_owned(),
            json!({
                "textDocument": {
                    "uri": path_to_uri(path),
                    "languageId": "typescript",
                    "version": version,
                    "text": text,
                }
            }),
        )));
    }

    fn close_document(&mut self, path: &Path) {
        self.send(&Message::Notification(Notification::new(
            "textDocument/didClose".to_owned(),
            json!({ "textDocument": { "uri": path_to_uri(path) } }),
        )));
    }

    fn execute_project_command(&mut self, command: &str, root: &Path) -> Value {
        self.request(
            "workspace/executeCommand",
            json!({
                "command": command,
                "arguments": [{ "uri": path_to_uri(root) }],
            }),
        )
    }

    fn finish(&mut self) {
        let id = self.next_id;
        self.next_id += 1;
        self.send_request(id, "shutdown", Value::Null);
        let response = self.response(id);
        assert_eq!(response, Value::Null, "shutdown answers null");
        self.send(&Message::Notification(Notification::new(
            "exit".to_owned(),
            Value::Null,
        )));
        // Wait for the host to close this connection so a follow-up status read
        // observes the session already released, not a race with cleanup.
        loop {
            match arkts_lsp::server::read_message(&mut self.reader) {
                Ok(None) | Err(_) => return,
                Ok(Some(_)) => {}
            }
        }
    }
}

fn symbol_names(value: &Value) -> Vec<String> {
    let items = value
        .as_array()
        .cloned()
        .or_else(|| value.get("items").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    items
        .iter()
        .filter_map(|item| item.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn metric(status: &Value, group: &str, field: &str) -> u64 {
    status[group][field]
        .as_u64()
        .unwrap_or_else(|| panic!("hostStatus.{group}.{field} is a number: {status}"))
}

fn session_ids(status: &Value) -> Vec<u64> {
    status["sessionDetails"]
        .as_array()
        .expect("sessionDetails is an array")
        .iter()
        .map(|session| session["id"].as_u64().expect("a numeric session id"))
        .collect()
}

fn context_roots(status: &Value) -> Vec<String> {
    status["contextDetails"]
        .as_array()
        .expect("contextDetails is an array")
        .iter()
        .map(|context| {
            context["root"]
                .as_str()
                .expect("a context root string")
                .to_owned()
        })
        .collect()
}

fn session_context_count(status: &Value, id: u64) -> usize {
    status["sessionDetails"]
        .as_array()
        .expect("sessionDetails is an array")
        .iter()
        .find(|session| session["id"].as_u64() == Some(id))
        .expect("the session is reported")["contexts"]
        .as_array()
        .expect("a session context array")
        .len()
}

/// The independent standalone answer for the same page and position.
fn standalone_definition(env: &Env, page: &Path) -> PathBuf {
    let output = env.run(&[
        "code",
        "definition",
        &page.display().to_string(),
        "--at",
        "2:15",
        "--experimental",
        "--standalone",
        "--json",
    ]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "standalone baseline failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: Value =
        serde_json::from_slice(&output.stdout).expect("the baseline answer is JSON");
    assert_eq!(document["mode"], "standalone");
    let file = document["result"]["locations"][0]["file"]
        .as_str()
        .unwrap_or_else(|| panic!("the baseline answer names a file: {document}"));
    PathBuf::from(file)
        .canonicalize()
        .expect("canonical baseline")
}

fn host_definition_location(client: &mut Client, page: &Path) -> PathBuf {
    let result = client.definition(page);
    let uri = definition_uri(&result, "the host definition answer");
    uri_to_path(uri)
        .canonicalize()
        .expect("canonical host answer")
}

fn definition_uri<'a>(result: &'a Value, context: &str) -> &'a str {
    result
        .as_array()
        .and_then(|locations| locations.first())
        .and_then(|location| location["uri"].as_str())
        .or_else(|| result["uri"].as_str())
        .or_else(|| result["locations"][0]["uri"].as_str())
        .unwrap_or_else(|| panic!("{context} names a URI: {result}"))
}

/// 1→2→4 connections to one real host PID, two worktrees with identical
/// content, and cold/hot shared-input accounting.
#[test]
fn one_real_host_serves_four_clients_two_worktrees_and_shares_parse_data() {
    let env = Env::new();
    let sdk = env.sdk("shared");
    env.toolchain("api-6.0-ide-1.0", &sdk);
    let worktree_a = env.project(
        "worktree-a",
        "api-6.0-ide-1.0",
        "default",
        "app",
        &["phone"],
        "com.example.shared",
        None,
    );
    let worktree_b = env.project(
        "worktree-b",
        "api-6.0-ide-1.0",
        "default",
        "app",
        &["phone"],
        "com.example.shared",
        None,
    );
    let page_a = worktree_a.join(PAGE);
    let page_b = worktree_b.join(PAGE);
    let baseline_a = standalone_definition(&env, &page_a);
    let baseline_b = standalone_definition(&env, &page_b);
    assert_eq!(baseline_a, worktree_a.join(UTIL).canonicalize().unwrap());
    assert_eq!(baseline_b, worktree_b.join(UTIL).canonicalize().unwrap());

    let mut host = RealHost::spawn(&env, &[]);
    let host_pid = host.pid();

    let mut first = Client::connect(&host.record);
    first.initialize(std::slice::from_ref(&worktree_a), Value::Null);
    first.open(&page_a, 1, INDEX_TEXT);
    assert_eq!(host_definition_location(&mut first, &page_a), baseline_a);
    let status_one = first.host_status();
    assert_eq!(status_one["pid"], host_pid);
    assert_eq!(status_one["transport"], "ipc");
    assert_eq!(
        status_one["endpoint"],
        format!("unix:{}", env.socket().display())
    );
    assert_eq!(status_one["sessions"], 1, "{status_one}");
    assert_eq!(status_one["contexts"], 1, "{status_one}");
    assert_eq!(
        status_one["budget"]["maxMemoryBytes"],
        arkts_lsp::DEFAULT_LSP_MEMORY_BYTES,
        "{status_one}"
    );
    assert_eq!(
        status_one["memoryBudget"]["scope"], "shared-host-process-accounted-cache",
        "{status_one}"
    );
    assert_eq!(
        status_one["memoryBudget"]["partitioning"]["sumEqualsTotal"], true,
        "{status_one}"
    );
    assert_eq!(
        status_one["memoryBudget"]["residentAccounting"]["additive"], false,
        "{status_one}"
    );
    assert_eq!(
        status_one["memoryBudget"]["residentAccounting"]["hardCap"]["includesRss"], false,
        "{status_one}"
    );
    assert_eq!(
        status_one["memoryBudget"]["residentAccounting"]["partitionViolations"],
        serde_json::json!([]),
        "{status_one}"
    );
    assert_eq!(
        status_one["privateInputs"]["budgetBytes"],
        status_one["memoryBudget"]["partitions"]["privateInputsBytes"],
        "one process-wide private-input partition covers every connection: {status_one}"
    );
    assert_eq!(status_one["privateInputs"]["sessions"], 1, "{status_one}");
    assert_eq!(
        status_one["privateInputs"]["activeBytes"], status_one["sessionDetails"][0]["overlayBytes"],
        "{status_one}"
    );
    assert_eq!(
        status_one["contextDetails"][0]["memberCandidates"]["budgetBytes"],
        status_one["memoryBudget"]["partitions"]["memberCandidatesBytes"],
        "one live context owns the whole candidate partition: {status_one}"
    );
    assert!(
        status_one["contextDetails"][0]["memberCandidates"]["memberReferenceCache"].is_object(),
        "the host exposes exact-reference cache residency and outcomes: {status_one}"
    );
    assert_eq!(
        status_one["memberCandidates"]["partitionBytes"],
        status_one["memoryBudget"]["partitions"]["memberCandidatesBytes"],
        "{status_one}"
    );
    assert_eq!(
        status_one["memberCandidates"]["budgetBytesPerContext"],
        status_one["memoryBudget"]["partitions"]["memberCandidatesBytes"],
        "{status_one}"
    );
    assert_eq!(
        status_one["memberCandidates"]["contextBudgetBytes"],
        status_one["memoryBudget"]["partitions"]["memberCandidatesBytes"],
        "{status_one}"
    );
    assert_eq!(
        status_one["analysisCaches"]["moduleLoads"]["budgetBytes"],
        status_one["memoryBudget"]["partitions"]["moduleLoadsBytes"],
        "one live context owns the whole full-module partition: {status_one}"
    );
    assert_eq!(
        status_one["memoryBudget"]["resident"]["moduleLoadsBytes"],
        status_one["analysisCaches"]["moduleLoads"]["residentBytes"],
        "{status_one}"
    );
    let parses_one = metric(&status_one, "sharedInputs", "parses");
    let unique_text_one = metric(&status_one, "sharedInputs", "uniqueTextBytes");
    let unique_parse_one = metric(&status_one, "sharedInputs", "uniqueParseBytes");
    let entries_one = metric(&status_one, "sharedInputs", "contentEntries");
    let loads_one = metric(&status_one, "sharedSdk", "loads");
    let reads_one = metric(&status_one, "sharedInputs", "reads");
    assert!(
        parses_one > 0,
        "the first definition parsed a source: {status_one}"
    );
    assert!(unique_text_one > 0, "{status_one}");
    assert!(unique_parse_one > 0, "{status_one}");
    eprintln!(
        "hostStatus after 1 client: sessions={} contexts={} loads={} reads={} parses={} uniqueTextBytes={} uniqueParseBytes={} contentEntries={}",
        status_one["sessions"],
        status_one["contexts"],
        metric(&status_one, "sharedSdk", "loads"),
        metric(&status_one, "sharedInputs", "reads"),
        metric(&status_one, "sharedInputs", "parses"),
        metric(&status_one, "sharedInputs", "uniqueTextBytes"),
        metric(&status_one, "sharedInputs", "uniqueParseBytes"),
        metric(&status_one, "sharedInputs", "contentEntries")
    );

    // One real host, a second sequential connection on the same workspace.
    let mut second = Client::connect(&host.record);
    second.initialize(std::slice::from_ref(&worktree_a), Value::Null);
    second.open(&page_a, 1, INDEX_TEXT);
    assert_eq!(host_definition_location(&mut second, &page_a), baseline_a);
    let status_two = second.host_status();
    assert_eq!(status_two["sessions"], 2, "{status_two}");
    assert_eq!(status_two["contexts"], 1, "{status_two}");
    assert_eq!(session_ids(&status_two).len(), 2);
    for (field, before, after) in [
        (
            "parses",
            parses_one,
            metric(&status_two, "sharedInputs", "parses"),
        ),
        (
            "uniqueTextBytes",
            unique_text_one,
            metric(&status_two, "sharedInputs", "uniqueTextBytes"),
        ),
        (
            "uniqueParseBytes",
            unique_parse_one,
            metric(&status_two, "sharedInputs", "uniqueParseBytes"),
        ),
        (
            "contentEntries",
            entries_one,
            metric(&status_two, "sharedInputs", "contentEntries"),
        ),
        (
            "loads",
            loads_one,
            metric(&status_two, "sharedSdk", "loads"),
        ),
    ] {
        assert_eq!(
            before, after,
            "a second connection on the same workspace added no {field}: {status_two}"
        );
    }
    assert!(
        metric(&status_two, "sharedInputs", "reads") <= reads_one,
        "a shared base hit does not re-read the project: {status_two}"
    );
    eprintln!(
        "hostStatus after 2 clients on worktree A: sessions={} contexts={} loads={} reads={} parses={} uniqueTextBytes={} uniqueParseBytes={} contentEntries={}",
        status_two["sessions"],
        status_two["contexts"],
        metric(&status_two, "sharedSdk", "loads"),
        metric(&status_two, "sharedInputs", "reads"),
        metric(&status_two, "sharedInputs", "parses"),
        metric(&status_two, "sharedInputs", "uniqueTextBytes"),
        metric(&status_two, "sharedInputs", "uniqueParseBytes"),
        metric(&status_two, "sharedInputs", "contentEntries")
    );

    // A third and fourth connection on a different worktree with identical
    // bytes: a new context and new path reads, but no second parse.
    let mut third = Client::connect(&host.record);
    third.initialize(std::slice::from_ref(&worktree_b), Value::Null);
    third.open(&page_b, 1, INDEX_TEXT);
    assert_eq!(host_definition_location(&mut third, &page_b), baseline_b);
    let status_three = third.host_status();
    assert_eq!(status_three["sessions"], 3, "{status_three}");
    assert_eq!(status_three["contexts"], 2, "{status_three}");
    assert_eq!(context_roots(&status_three).len(), 2);
    assert_eq!(
        metric(&status_three, "sharedInputs", "parses"),
        parses_one,
        "the second worktree's identical bytes reuse the raw parse: {status_three}"
    );
    assert_eq!(
        metric(&status_three, "sharedInputs", "uniqueTextBytes"),
        unique_text_one,
        "unique text counts one physical copy, not one per worktree: {status_three}"
    );
    assert_eq!(
        metric(&status_three, "sharedInputs", "uniqueParseBytes"),
        unique_parse_one,
        "unique parse bytes do not grow with a second worktree: {status_three}"
    );
    assert_eq!(
        metric(&status_three, "sharedInputs", "contentEntries"),
        entries_one,
        "a second path over the same bytes adds no content entry: {status_three}"
    );
    assert_eq!(
        metric(&status_three, "sharedSdk", "loads"),
        loads_one,
        "the same SDK selection loads once: {status_three}"
    );
    let reads_three = metric(&status_three, "sharedInputs", "reads");
    assert!(
        reads_three > reads_one,
        "the second worktree's first IO is recorded, not hidden: {status_three}"
    );
    eprintln!(
        "hostStatus after 3 clients over 2 worktrees: sessions={} contexts={} loads={} reads={} parses={} uniqueTextBytes={} uniqueParseBytes={} contentEntries={}",
        status_three["sessions"],
        status_three["contexts"],
        metric(&status_three, "sharedSdk", "loads"),
        metric(&status_three, "sharedInputs", "reads"),
        metric(&status_three, "sharedInputs", "parses"),
        metric(&status_three, "sharedInputs", "uniqueTextBytes"),
        metric(&status_three, "sharedInputs", "uniqueParseBytes"),
        metric(&status_three, "sharedInputs", "contentEntries")
    );

    let mut fourth = Client::connect(&host.record);
    fourth.initialize(std::slice::from_ref(&worktree_b), Value::Null);
    fourth.open(&page_b, 1, INDEX_TEXT);
    assert_eq!(host_definition_location(&mut fourth, &page_b), baseline_b);
    let status_four = fourth.host_status();
    assert_eq!(status_four["sessions"], 4, "{status_four}");
    assert_eq!(status_four["contexts"], 2, "{status_four}");
    let overlay_bytes = status_four["sessionDetails"]
        .as_array()
        .expect("session details")
        .iter()
        .map(|session| {
            session["overlayBytes"]
                .as_u64()
                .expect("overlay byte count")
        })
        .sum::<u64>();
    assert_eq!(
        status_four["privateInputs"]["activeBytes"], overlay_bytes,
        "one host budget owns every connection overlay: {status_four}"
    );
    let member_partition = status_four["memoryBudget"]["partitions"]["memberCandidatesBytes"]
        .as_u64()
        .expect("member-candidate partition");
    assert_eq!(
        status_four["memberCandidates"]["partitionBytes"].as_u64(),
        Some(member_partition)
    );
    assert_eq!(
        status_four["memberCandidates"]["budgetBytesPerContext"].as_u64(),
        Some(member_partition / 2),
        "two live contexts each expose their actual share: {status_four}"
    );
    assert_eq!(
        status_four["memberCandidates"]["contextBudgetBytes"].as_u64(),
        Some(member_partition),
        "the sum of writable context shares stays within one partition: {status_four}"
    );
    let module_partition = status_four["memoryBudget"]["partitions"]["moduleLoadsBytes"]
        .as_u64()
        .expect("full-module partition");
    assert_eq!(
        status_four["analysisCaches"]["moduleLoads"]["budgetBytes"].as_u64(),
        Some(module_partition),
        "the sum of per-context full-module budgets stays within one partition: {status_four}"
    );
    for context in status_four["contextDetails"]
        .as_array()
        .expect("context details")
    {
        assert_eq!(
            context["memberCandidates"]["budgetBytes"].as_u64(),
            Some(member_partition / 2),
            "every base reports the same per-context contract: {status_four}"
        );
    }
    let mut ids = session_ids(&status_four);
    ids.sort_unstable();
    assert_eq!(ids, vec![0, 1, 2, 3], "four independent sessions");
    assert_eq!(
        metric(&status_four, "sharedInputs", "reads"),
        reads_three,
        "a hot context adds no reads: {status_four}"
    );
    assert_eq!(
        metric(&status_four, "sharedInputs", "parses"),
        parses_one,
        "a hot context adds no parse: {status_four}"
    );

    // Logical per-context bytes overlap; they are not a physical total.
    let logical: u64 = status_four["contextDetails"]
        .as_array()
        .expect("contexts")
        .iter()
        .map(|context| {
            context["inputBytes"]
                .as_u64()
                .expect("a context input byte count")
        })
        .sum();
    assert!(
        logical > unique_text_one,
        "logical per-context bytes double-count shared content ({logical} vs {unique_text_one})"
    );
    assert!(
        metric(&status_four, "sharedInputs", "externallyRetainedTextBytes") > 0,
        "the live bases pin their project text: {status_four}"
    );
    assert!(
        metric(&status_four, "sharedInputs", "externallyRetainedParseBytes") > 0,
        "the live bases pin their raw parses: {status_four}"
    );
    eprintln!(
        "hostStatus after 4 clients: sessions={} contexts={} loads={} reads={} parses={} uniqueTextBytes={} uniqueParseBytes={} contentEntries={} logicalInputBytes={}",
        status_four["sessions"],
        status_four["contexts"],
        metric(&status_four, "sharedSdk", "loads"),
        metric(&status_four, "sharedInputs", "reads"),
        metric(&status_four, "sharedInputs", "parses"),
        metric(&status_four, "sharedInputs", "uniqueTextBytes"),
        metric(&status_four, "sharedInputs", "uniqueParseBytes"),
        metric(&status_four, "sharedInputs", "contentEntries"),
        logical
    );

    // The last client disconnecting is not a host shutdown.
    second.finish();
    third.finish();
    fourth.finish();
    first.finish();
    assert!(host.alive(), "the host outlives its last client");

    let mut fifth = Client::connect(&host.record);
    fifth.initialize(std::slice::from_ref(&worktree_a), Value::Null);
    let status_fifth = fifth.host_status();
    assert_eq!(status_fifth["sessions"], 1, "{status_fifth}");
    assert_eq!(status_fifth["contexts"], 1, "{status_fifth}");
    assert!(
        fifth
            .symbols("fixtureSymbol")
            .iter()
            .any(|name| name == "fixtureSymbol"),
        "a reconnecting client is served by the same process"
    );
    fifth.finish();
    host.stop(&env);
}

/// Four concurrent connections over loopback TCP: one shared load and parse
/// table, with per-connection sessions.
#[test]
fn four_concurrent_tcp_clients_share_one_load_and_parse_table() {
    let env = Env::new();
    let sdk = env.sdk("tcp");
    env.toolchain("api-6.0-ide-1.0", &sdk);
    let project = env.project(
        "shared-app",
        "api-6.0-ide-1.0",
        "default",
        "app",
        &["phone"],
        "com.example.tcp",
        None,
    );
    let page = project.join(PAGE);
    let mut host = RealHost::spawn(&env, &["--endpoint", "tcp:127.0.0.1:0"]);
    assert_eq!(host.record.transport, "tcp");
    assert!(
        host.record.endpoint.starts_with("tcp:127.0.0.1:"),
        "{}",
        host.record.endpoint
    );

    let mut first = Client::connect(&host.record);
    first.initialize(std::slice::from_ref(&project), Value::Null);
    first.open(&page, 1, INDEX_TEXT);
    let names = first.symbols("fixtureSymbol");
    assert!(
        names.iter().any(|name| name == "fixtureSymbol"),
        "{names:?}"
    );
    let baseline = first.host_status();
    let parses = metric(&baseline, "sharedInputs", "parses");
    let unique_text = metric(&baseline, "sharedInputs", "uniqueTextBytes");
    let unique_parse = metric(&baseline, "sharedInputs", "uniqueParseBytes");
    let entries = metric(&baseline, "sharedInputs", "contentEntries");
    let loads = metric(&baseline, "sharedSdk", "loads");
    assert!(parses > 0, "{baseline}");

    // Queue four initializations on four real connections before reading any
    // answer: the host sees them concurrently, not as a scripted sequence.
    let mut clients: Vec<Client> = (0..3)
        .map(|_| {
            let mut client = Client::connect(&host.record);
            client.send_request(
                1,
                "initialize",
                json!({
                    "processId": null,
                    "capabilities": {},
                    "workspaceFolders": [{
                        "uri": path_to_uri(&project),
                        "name": "fixture",
                    }],
                }),
            );
            client
        })
        .collect();
    for client in &mut clients {
        let result = client.response(1);
        assert_eq!(result["serverInfo"]["name"], "hapx-lsp-host");
    }

    let status = first.host_status();
    eprintln!(
        "hostStatus after 4 concurrent TCP clients: sessions={} contexts={} loads={} reads={} parses={} uniqueTextBytes={} uniqueParseBytes={} contentEntries={}",
        status["sessions"],
        status["contexts"],
        metric(&status, "sharedSdk", "loads"),
        metric(&status, "sharedInputs", "reads"),
        metric(&status, "sharedInputs", "parses"),
        metric(&status, "sharedInputs", "uniqueTextBytes"),
        metric(&status, "sharedInputs", "uniqueParseBytes"),
        metric(&status, "sharedInputs", "contentEntries")
    );
    assert_eq!(status["sessions"], 4, "{status}");
    assert_eq!(status["contexts"], 1, "{status}");
    let mut ids = session_ids(&status);
    ids.sort_unstable();
    assert_eq!(ids, vec![0, 1, 2, 3]);
    for (field, before, after) in [
        ("parses", parses, metric(&status, "sharedInputs", "parses")),
        (
            "uniqueTextBytes",
            unique_text,
            metric(&status, "sharedInputs", "uniqueTextBytes"),
        ),
        (
            "uniqueParseBytes",
            unique_parse,
            metric(&status, "sharedInputs", "uniqueParseBytes"),
        ),
        (
            "contentEntries",
            entries,
            metric(&status, "sharedInputs", "contentEntries"),
        ),
        ("loads", loads, metric(&status, "sharedSdk", "loads")),
    ] {
        assert_eq!(
            before, after,
            "four concurrent clients added no {field}: {status}"
        );
    }
    for session in status["sessionDetails"]
        .as_array()
        .expect("session details")
    {
        assert_eq!(
            session["contexts"].as_array().map(Vec::len),
            Some(1),
            "every session leases the one shared context: {session}"
        );
    }
    for (index, client) in clients.iter_mut().enumerate() {
        let names = client.symbols("fixtureSymbol");
        assert!(
            names.iter().any(|name| name == "fixtureSymbol"),
            "concurrent client {index} answered: {names:?}"
        );
    }

    for client in &mut clients {
        client.finish();
    }
    first.finish();
    assert!(host.alive(), "the host survives all TCP clients leaving");

    let mut again = Client::connect(&host.record);
    again.initialize(std::slice::from_ref(&project), Value::Null);
    assert_eq!(again.host_status()["sessions"], 1);
    again.finish();
    host.stop(&env);
}

/// Configuration axes stay separate: SDK, product/device/bundle type and
/// dependency binding; a rootless-mode connection stays detached; overlays,
/// unload and watched-file events stay connection-local.
#[test]
fn real_host_isolates_configurations_overlays_and_unloads() {
    let env = Env::new();
    let sdk_a = env.sdk("alpha");
    let sdk_b = env.sdk("beta");
    env.toolchain("api-6.0-ide-1.0", &sdk_a);
    env.toolchain("api-7.0-ide-1.0", &sdk_b);
    let alpha = env.project(
        "alpha",
        "api-6.0-ide-1.0",
        "default",
        "app",
        &["phone"],
        "com.example.alpha",
        None,
    );
    let beta = env.project(
        "beta",
        "api-7.0-ide-1.0",
        "default",
        "atomicService",
        &["tablet"],
        "com.example.beta",
        Some("@ohos.hypium"),
    );
    let alpha_page = alpha.join(PAGE);
    let beta_page = beta.join(PAGE);
    let alpha_baseline = standalone_definition(&env, &alpha_page);

    let mut host = RealHost::spawn(&env, &[]);
    let mut alpha_client = Client::connect(&host.record);
    alpha_client.initialize(std::slice::from_ref(&alpha), Value::Null);
    let mut beta_client = Client::connect(&host.record);
    beta_client.initialize(std::slice::from_ref(&beta), Value::Null);
    let mut explicit = Client::connect(&host.record);
    explicit.initialize(
        std::slice::from_ref(&alpha),
        json!({ "hapx": { "discovery": { "mode": "explicit" } } }),
    );

    let status = alpha_client.host_status();
    assert_eq!(status["sessions"], 3, "{status}");
    assert_eq!(status["contexts"], 2, "{status}");
    let contexts = status["contextDetails"].as_array().expect("contexts");
    let alpha_context = contexts
        .iter()
        .find(|context| context["root"].as_str() == Some(alpha.to_str().unwrap()))
        .unwrap_or_else(|| panic!("the alpha context is reported: {status}"));
    let beta_context = contexts
        .iter()
        .find(|context| context["root"].as_str() == Some(beta.to_str().unwrap()))
        .unwrap_or_else(|| panic!("the beta context is reported: {status}"));
    assert_ne!(
        alpha_context["sdkRoot"], beta_context["sdkRoot"],
        "the two toolchains are different SDK contexts: {status}"
    );
    assert_ne!(
        alpha_context["projectDigest"], beta_context["projectDigest"],
        "product/device/bundle-type differences move the manifest digest: {status}"
    );
    assert_ne!(
        alpha_context["dependencyGeneration"], beta_context["dependencyGeneration"],
        "a different dependency binding is a different dependency generation: {status}"
    );
    assert_eq!(
        session_context_count(&status, 0),
        1,
        "the alpha session leases only alpha"
    );
    assert_eq!(
        session_context_count(&status, 1),
        1,
        "the beta session leases only beta"
    );
    assert_eq!(
        session_context_count(&status, 2),
        0,
        "explicit discovery with no explicit project stays detached: {status}"
    );

    let alpha_names = alpha_client.symbols("fixtureSymbol");
    assert!(
        alpha_names.iter().any(|name| name == "fixtureSymbol"),
        "{alpha_names:?}"
    );
    let beta_names = beta_client.symbols("fixtureSymbol");
    assert!(beta_names.iter().any(|name| name == "fixtureSymbol"));
    assert_eq!(
        explicit.symbols("fixtureSymbol"),
        Vec::<String>::new(),
        "a detached connection never borrows another context"
    );

    // Same root, same URI, two different unsaved overlays.
    let broken = "export function broken( {\n";
    let clean = "export function clean(): number {\n  return 1;\n}\n";
    alpha_client.open(&alpha_page, 2, broken);
    let mut overlay_peer = Client::connect(&host.record);
    overlay_peer.initialize(std::slice::from_ref(&alpha), Value::Null);
    overlay_peer.open(&alpha_page, 2, clean);
    let broken_report = alpha_client.diagnostics(&alpha_page);
    let clean_report = overlay_peer.diagnostics(&alpha_page);
    assert!(
        !broken_report["items"]
            .as_array()
            .unwrap_or(&Vec::new())
            .is_empty(),
        "the broken overlay has diagnostics: {broken_report}"
    );
    assert_eq!(
        clean_report["items"].as_array().map(Vec::len),
        Some(0),
        "the clean overlay stays independent: {clean_report}"
    );
    assert_ne!(broken_report["resultId"], clean_report["resultId"]);
    alpha_client.close_document(&alpha_page);
    overlay_peer.close_document(&alpha_page);
    assert!(
        overlay_peer
            .symbols("fixtureSymbol")
            .iter()
            .any(|name| name == "fixtureSymbol"),
        "closing the overlay returns the connection to the shared base"
    );
    // The same-disk-text overlay on two connections must still answer with the
    // independent standalone baseline.
    alpha_client.open(&alpha_page, 3, INDEX_TEXT);
    overlay_peer.open(&alpha_page, 3, INDEX_TEXT);
    assert_eq!(
        host_definition_location(&mut alpha_client, &alpha_page),
        alpha_baseline,
        "the overlay connection matches the standalone analysis"
    );
    assert_eq!(
        host_definition_location(&mut overlay_peer, &alpha_page),
        alpha_baseline,
        "the peer overlay matches the standalone analysis"
    );
    alpha_client.close_document(&alpha_page);
    overlay_peer.close_document(&alpha_page);

    // Unloading one connection's project leaves the peers serving it.
    let unload = alpha_client.execute_project_command("arkts.unloadProject", &alpha);
    assert_eq!(unload["alreadyUnloaded"], false, "{unload}");
    assert_eq!(unload["rootStillLeased"], true, "{unload}");
    assert_eq!(alpha_client.symbols("fixtureSymbol"), Vec::<String>::new());
    assert!(
        overlay_peer
            .symbols("fixtureSymbol")
            .iter()
            .any(|name| name == "fixtureSymbol")
    );
    let after_unload = overlay_peer.host_status();
    assert_eq!(after_unload["contexts"], 2, "{after_unload}");
    let paused = after_unload["sessionDetails"]
        .as_array()
        .expect("sessions")
        .iter()
        .find(|session| session["id"] == 0)
        .expect("the unloading session")["paused"]
        .as_array()
        .expect("paused roots");
    assert_eq!(paused.len(), 1, "the unload is recorded, not silent");

    // A watched-file change from beta only reloads beta.
    fs::write(
        &beta_page,
        "import { answer } from './Util';\nconst total = answer;\nexport function betaUpdated(): number {\n  return total;\n}\n",
    )
    .expect("edit beta");
    beta_client.send(&Message::Notification(Notification::new(
        "workspace/didChangeWatchedFiles".to_owned(),
        json!({ "changes": [{ "uri": path_to_uri(&beta_page), "type": 2 }] }),
    )));
    let beta_updated = beta_client.symbols("betaUpdated");
    assert!(
        beta_updated.iter().any(|name| name == "betaUpdated"),
        "beta sees its own disk change: {beta_updated:?}"
    );
    assert!(
        !overlay_peer
            .symbols("betaUpdated")
            .iter()
            .any(|name| name == "betaUpdated"),
        "alpha never sees beta's symbols"
    );
    assert!(
        overlay_peer
            .symbols("fixtureSymbol")
            .iter()
            .any(|name| name == "fixtureSymbol")
    );

    // Resume the unloaded project: the still-resident base is reattached
    // without a new load, and the same content stays parse-shared.
    let before_reload = overlay_peer.host_status();
    let reload = alpha_client.execute_project_command("arkts.reloadProject", &alpha);
    assert_eq!(reload["resumed"], true, "{reload}");
    assert!(
        alpha_client
            .symbols("fixtureSymbol")
            .iter()
            .any(|name| name == "fixtureSymbol")
    );
    let after_reload = overlay_peer.host_status();
    assert_eq!(
        metric(&after_reload, "sharedSdk", "loads"),
        metric(&before_reload, "sharedSdk", "loads"),
        "resuming a peer-leased context loads no SDK again: {after_reload}"
    );
    assert_eq!(
        metric(&after_reload, "sharedInputs", "parses"),
        metric(&before_reload, "sharedInputs", "parses"),
        "re-adding the same content reuses the parse: {after_reload}"
    );

    // Release order: closing the last alpha lease drops alpha and its watcher,
    // while beta remains; closing beta clears the host status.
    alpha_client.finish();
    overlay_peer.finish();
    let beta_status = beta_client.host_status();
    assert_eq!(beta_status["contexts"], 1, "{beta_status}");
    assert_eq!(
        context_roots(&beta_status),
        vec![beta.display().to_string()]
    );
    beta_client.finish();
    let empty_status = explicit.host_status();
    eprintln!(
        "hostStatus after isolation run: sessions={} contexts={} loads={} reads={} parses={} uniqueTextBytes={} uniqueParseBytes={} contentEntries={} liveModels={}",
        empty_status["sessions"],
        empty_status["contexts"],
        metric(&empty_status, "sharedSdk", "loads"),
        metric(&empty_status, "sharedInputs", "reads"),
        metric(&empty_status, "sharedInputs", "parses"),
        metric(&empty_status, "sharedInputs", "uniqueTextBytes"),
        metric(&empty_status, "sharedInputs", "uniqueParseBytes"),
        metric(&empty_status, "sharedInputs", "contentEntries"),
        metric(&empty_status, "sharedSdk", "liveModels")
    );
    assert_eq!(empty_status["sessions"], 1, "{empty_status}");
    assert_eq!(empty_status["contexts"], 0, "{empty_status}");
    assert_eq!(
        empty_status["watchers"].as_array().map(Vec::len),
        Some(0),
        "watcher subscriptions stop with their last context: {empty_status}"
    );
    assert_eq!(
        empty_status["sharedInputs"]["externallyRetainedTextBytes"], 0,
        "released bases no longer pin text: {empty_status}"
    );
    assert_eq!(
        empty_status["sharedInputs"]["externallyRetainedParseBytes"], 0,
        "released bases no longer pin parses: {empty_status}"
    );
    assert_eq!(empty_status["sharedSdk"]["liveModels"], 0);
    explicit.finish();
    assert!(
        host.alive(),
        "closing the last project does not stop the host"
    );
    host.stop(&env);
}

/// Product and module-target selection are part of the context identity: two
/// projects differing only in those manifest choices get separate contexts and
/// answers, while identical bytes still share one raw parse.
#[test]
fn product_and_target_choices_are_distinct_contexts() {
    let env = Env::new();
    let sdk = env.sdk("product-target");
    env.toolchain("api-6.0-ide-1.0", &sdk);
    let default_product = env.project(
        "product-default",
        "api-6.0-ide-1.0",
        "default",
        "app",
        &["phone"],
        "com.example.product",
        None,
    );
    let custom_product = env.project(
        "product-custom",
        "api-6.0-ide-1.0",
        "default",
        "app",
        &["phone"],
        "com.example.product",
        None,
    );
    // The only difference between the two fixtures: product name and the
    // module target bound to it.
    fs::write(
        custom_product.join("build-profile.json5"),
        custom_build_profile("custom", "custom"),
    )
    .expect("custom product/target profile");

    let default_page = default_product.join(PAGE);
    let custom_page = custom_product.join(PAGE);
    let default_baseline = standalone_definition(&env, &default_page);
    let custom_baseline = standalone_definition(&env, &custom_page);
    assert_eq!(
        default_baseline,
        default_product.join(UTIL).canonicalize().unwrap()
    );
    assert_eq!(
        custom_baseline,
        custom_product.join(UTIL).canonicalize().unwrap()
    );

    let host = RealHost::spawn(&env, &[]);
    let mut default_client = Client::connect(&host.record);
    default_client.initialize(std::slice::from_ref(&default_product), Value::Null);
    let mut custom_client = Client::connect(&host.record);
    custom_client.initialize(std::slice::from_ref(&custom_product), Value::Null);

    let status = default_client.host_status();
    assert_eq!(status["sessions"], 2, "{status}");
    assert_eq!(status["contexts"], 2, "{status}");
    let contexts = status["contextDetails"].as_array().expect("contexts");
    let default_context = contexts
        .iter()
        .find(|context| context["root"].as_str() == Some(default_product.to_str().unwrap()))
        .unwrap_or_else(|| panic!("the default-product context is reported: {status}"));
    let custom_context = contexts
        .iter()
        .find(|context| context["root"].as_str() == Some(custom_product.to_str().unwrap()))
        .unwrap_or_else(|| panic!("the custom-product context is reported: {status}"));
    assert_ne!(
        default_context["projectDigest"], custom_context["projectDigest"],
        "product/target choice moves the manifest digest: {status}"
    );
    assert_eq!(session_context_count(&status, 0), 1);
    assert_eq!(session_context_count(&status, 1), 1);

    assert_eq!(
        host_definition_location(&mut default_client, &default_page),
        default_baseline,
        "the default-product connection answers from its own project"
    );
    assert_eq!(
        host_definition_location(&mut custom_client, &custom_page),
        custom_baseline,
        "the custom-product connection answers from its own project"
    );
    assert!(
        default_client
            .symbols("fixtureSymbol")
            .iter()
            .any(|name| name == "fixtureSymbol")
    );
    default_client.open(&default_page, 1, INDEX_TEXT);
    custom_client.open(&custom_page, 1, INDEX_TEXT);
    let default_report = default_client.diagnostics(&default_page);
    let custom_report = custom_client.diagnostics(&custom_page);
    assert_eq!(default_report["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(custom_report["items"].as_array().map(Vec::len), Some(0));
    assert_ne!(
        default_report["resultId"], custom_report["resultId"],
        "the diagnostic fingerprint follows the product/target identity: {default_report} vs {custom_report}"
    );
    let before_custom = default_client.host_status();
    let parses_before_custom = metric(&before_custom, "sharedInputs", "parses");
    let entries_before_custom = metric(&before_custom, "sharedInputs", "contentEntries");
    assert!(
        custom_client
            .symbols("fixtureSymbol")
            .iter()
            .any(|name| name == "fixtureSymbol")
    );
    // Both fixtures carry identical bytes and the same parse configuration, so
    // the product/target split must not duplicate the raw parse.
    let after_queries = custom_client.host_status();
    assert_eq!(
        metric(&after_queries, "sharedInputs", "parses"),
        parses_before_custom,
        "the product/target split shares the raw parse for identical bytes: {after_queries}"
    );
    assert_eq!(
        metric(&after_queries, "sharedInputs", "contentEntries"),
        entries_before_custom,
        "the product/target split adds no content entry: {after_queries}"
    );
    assert_eq!(context_roots(&after_queries).len(), 2);

    default_client.finish();
    custom_client.finish();
    host.stop(&env);
}

/// ArkTS `.ets` and TypeScript `.ts` documents with identical bytes keep one
/// text generation but two parse configurations, and each context answers from
/// its own document.
#[test]
fn arkts_and_typescript_parse_modes_share_text_but_not_parses() {
    let env = Env::new();
    let sdk = env.sdk("parse-mode");
    env.toolchain("api-6.0-ide-1.0", &sdk);
    let arkts_project = env.project(
        "parse-arkts",
        "api-6.0-ide-1.0",
        "default",
        "app",
        &["phone"],
        "com.example.parse",
        None,
    );
    let typescript_project = env.project(
        "parse-typescript",
        "api-6.0-ide-1.0",
        "default",
        "app",
        &["phone"],
        "com.example.parse",
        None,
    );
    let mode_text = "export function modeSymbol(): number {\n  return 1;\n}\n";
    let arkts_mode = arkts_project.join("entry/src/main/ets/pages/Mode.ets");
    let typescript_mode = typescript_project.join("entry/src/main/ets/pages/Mode.ts");
    fs::write(&arkts_mode, mode_text).expect("arkts mode source");
    fs::write(&typescript_mode, mode_text).expect("typescript mode source");

    let host = RealHost::spawn(&env, &[]);
    let mut arkts_client = Client::connect(&host.record);
    arkts_client.initialize(std::slice::from_ref(&arkts_project), Value::Null);
    assert!(
        arkts_client
            .symbols("modeSymbol")
            .iter()
            .any(|name| name == "modeSymbol")
    );
    let before = arkts_client.host_status();
    let parses_before = metric(&before, "sharedInputs", "parses");
    let entries_before = metric(&before, "sharedInputs", "contentEntries");
    let text_before = metric(&before, "sharedInputs", "uniqueTextBytes");
    let parse_bytes_before = metric(&before, "sharedInputs", "uniqueParseBytes");
    arkts_client.open(&arkts_mode, 1, mode_text);
    let arkts_report = arkts_client.diagnostics(&arkts_mode);

    let mut typescript_client = Client::connect(&host.record);
    typescript_client.initialize(std::slice::from_ref(&typescript_project), Value::Null);
    assert!(
        typescript_client
            .symbols("modeSymbol")
            .iter()
            .any(|name| name == "modeSymbol")
    );
    typescript_client.open(&typescript_mode, 1, mode_text);
    let typescript_report = typescript_client.diagnostics(&typescript_mode);
    let after = typescript_client.host_status();
    assert_eq!(after["sessions"], 2, "{after}");
    assert_eq!(after["contexts"], 2, "{after}");
    assert_eq!(
        metric(&after, "sharedInputs", "parses"),
        parses_before + 1,
        "the same bytes under TypeScript get a second parse configuration: {after}"
    );
    assert_eq!(
        metric(&after, "sharedInputs", "contentEntries"),
        entries_before,
        "the same bytes remain one content entry: {after}"
    );
    assert_eq!(
        metric(&after, "sharedInputs", "uniqueTextBytes"),
        text_before,
        "the text payload is still one physical copy: {after}"
    );
    assert!(
        metric(&after, "sharedInputs", "uniqueParseBytes") > parse_bytes_before,
        "the second parse mode adds its own parse payload: {after}"
    );
    assert_ne!(
        arkts_report["resultId"], typescript_report["resultId"],
        "the result fingerprint includes the parse mode: ArkTS {arkts_report}, TypeScript {typescript_report}"
    );

    arkts_client.finish();
    typescript_client.finish();
    host.stop(&env);
}

/// A client that stops reading its own answers must not block a peer, the
/// accept loop or another session's writer.
#[test]
fn a_slow_client_never_blocks_a_peer_or_the_accept_loop() {
    let env = Env::new();
    let sdk = env.sdk("slow");
    env.toolchain("api-6.0-ide-1.0", &sdk);
    let project = env.project(
        "slow-app",
        "api-6.0-ide-1.0",
        "default",
        "app",
        &["phone"],
        "com.example.slow",
        None,
    );
    let mut many = String::new();
    for index in 0..1500 {
        many.push_str(&format!(
            "export function generated{index}(): number {{ return {index}; }}\n"
        ));
    }
    fs::write(project.join("entry/src/main/ets/pages/Many.ets"), many).expect("many symbols");

    let host = RealHost::spawn(&env, &["--shutdown-timeout", "2s"]);
    let mut slow = Client::connect(&host.record);
    slow.initialize(std::slice::from_ref(&project), Value::Null);
    let mut fast = Client::connect(&host.record);
    fast.initialize(std::slice::from_ref(&project), Value::Null);

    // Queue a burst of large symbol answers on the slow connection and never
    // read them. Its bounded outbound queue and socket apply backpressure to
    // that session only.
    for id in 10..18 {
        slow.send_request(
            id,
            "workspace/symbol",
            json!({
                "query": "generated",
                "workDoneToken": 1,
                "partialResultToken": 1,
            }),
        );
    }
    let names = fast.symbols("fixtureSymbol");
    assert!(
        names.iter().any(|name| name == "fixtureSymbol"),
        "the fast peer answered while the slow client was not reading: {names:?}"
    );
    let status = fast.host_status();
    assert_eq!(status["sessions"], 2, "{status}");
    assert_eq!(status["contexts"], 1, "{status}");

    drop(slow);
    fast.finish();
    host.stop(&env);
}

/// One connection may advertise several workspace roots; each root is a
/// separate context, and removing one folder only changes that connection.
#[test]
fn multi_root_initialize_attaches_each_root_per_connection() {
    let env = Env::new();
    let sdk = env.sdk("multi-root");
    env.toolchain("api-6.0-ide-1.0", &sdk);
    let first_project = env.project(
        "root-one",
        "api-6.0-ide-1.0",
        "default",
        "app",
        &["phone"],
        "com.example.one",
        None,
    );
    let second_project = env.project(
        "root-two",
        "api-6.0-ide-1.0",
        "default",
        "app",
        &["phone"],
        "com.example.two",
        None,
    );
    fs::write(
        second_project.join(PAGE),
        "export function secondRootSymbol(): number {\n  return 2;\n}\n",
    )
    .expect("second root source");

    let host = RealHost::spawn(&env, &[]);
    let mut first = Client::connect(&host.record);
    first.initialize(
        &[first_project.clone(), second_project.clone()],
        Value::Null,
    );
    let status = first.host_status();
    assert_eq!(status["sessions"], 1, "{status}");
    assert_eq!(status["contexts"], 2, "{status}");
    assert_eq!(
        status["sessionDetails"][0]["roots"]
            .as_array()
            .map(Vec::len),
        Some(2),
        "the connection advertises both roots: {status}"
    );
    let mut names = first.symbols("Symbol");
    names.sort();
    assert!(
        names.iter().any(|name| name == "fixtureSymbol"),
        "{names:?}"
    );
    assert!(
        names.iter().any(|name| name == "secondRootSymbol"),
        "both roots are searched by the same connection: {names:?}"
    );

    let mut second = Client::connect(&host.record);
    second.initialize(
        &[first_project.clone(), second_project.clone()],
        Value::Null,
    );
    let status = second.host_status();
    assert_eq!(status["sessions"], 2, "{status}");
    assert_eq!(status["contexts"], 2, "{status}");

    // Removing a folder is a per-connection workspace change.
    first.send(&Message::Notification(Notification::new(
        "workspace/didChangeWorkspaceFolders".to_owned(),
        json!({
            "event": {
                "added": [],
                "removed": [{ "uri": path_to_uri(&second_project), "name": "two" }],
            }
        }),
    )));
    let narrowed = first.symbols("Symbol");
    assert!(
        narrowed.iter().any(|name| name == "fixtureSymbol"),
        "{narrowed:?}"
    );
    assert!(
        !narrowed.iter().any(|name| name == "secondRootSymbol"),
        "the removed root is no longer searched: {narrowed:?}"
    );
    let status = first.host_status();
    assert_eq!(
        status["sessionDetails"][0]["roots"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "only the first connection's roots changed: {status}"
    );
    let peer_status = second.host_status();
    assert_eq!(
        peer_status["sessionDetails"][1]["roots"]
            .as_array()
            .map(Vec::len),
        Some(2),
        "the peer keeps both roots: {peer_status}"
    );
    assert_eq!(peer_status["contexts"], 2, "{peer_status}");

    first.finish();
    second.finish();
    host.stop(&env);
}

/// The stdio bridge and one short `hapx code` query each use a real spawned
/// host session without changing the / contracts.
#[test]
fn bridge_and_short_code_query_reuse_the_real_host() {
    let env = Env::new();
    let sdk = env.sdk_with_declaration("reuse");
    env.toolchain("api-6.0-ide-1.0", &sdk);
    let project = env.project(
        "reuse-app",
        "api-6.0-ide-1.0",
        "default",
        "app",
        &["phone"],
        "com.example.reuse",
        None,
    );
    let page = project.join(PAGE);
    let expected = worktree_util(&project);
    let mut host = RealHost::spawn(&env, &[]);

    let mut bridge = Bridge::spawn(&env);
    let result = bridge.initialize(std::slice::from_ref(&project));
    assert_eq!(result["serverInfo"]["name"], "hapx-lsp-host");
    let status = bridge.request("hapx/hostStatus", Value::Null);
    assert_eq!(
        status["pid"],
        host.pid(),
        "the bridge is a client of the real spawned host, not a second server"
    );
    assert_eq!(status["sessions"], 1, "{status}");
    assert_eq!(status["endpoint"], host.record.endpoint);
    let definition = bridge.request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": path_to_uri(&page) },
            "position": { "line": 1, "character": 14 },
        }),
    );
    let location = definition_uri(&definition, "the bridge answer");
    assert_eq!(
        uri_to_path(location)
            .canonicalize()
            .expect("canonical bridge answer"),
        expected,
        "the bridge forwards a real query to the spawned host"
    );
    bridge.shutdown();
    assert!(
        host.alive(),
        "the bridge closing its session leaves the host up"
    );

    let output = env.run(&[
        "code",
        "definition",
        &page.display().to_string(),
        "--at",
        "2:15",
        "--experimental",
        "--json",
    ]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "the short query failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: Value = serde_json::from_slice(&output.stdout).expect("query JSON");
    assert_eq!(document["mode"], "sharedHost", "{document}");
    assert_eq!(
        document["result"]["locations"][0]["file"],
        expected.display().to_string(),
        "the host answer matches the standalone analysis"
    );

    let mut observer = Client::connect(&host.record);
    observer.initialize(std::slice::from_ref(&project), Value::Null);
    let status = observer.host_status();
    assert_eq!(status["pid"], host.pid());
    assert_eq!(
        status["sessions"], 1,
        "the bridge and the short query released their own sessions: {status}"
    );
    assert_eq!(status["contexts"], 1, "{status}");
    observer.finish();
    host.stop(&env);
}

fn worktree_util(project: &Path) -> PathBuf {
    project
        .join(UTIL)
        .canonicalize()
        .expect("the fixture utility exists")
}

/// The real `hapx serve lsp --shared` child process.
struct Bridge {
    child: Child,
    stdin: std::process::ChildStdin,
    incoming: std::sync::mpsc::Receiver<io::Result<Option<Message>>>,
    next_id: i32,
}

impl Bridge {
    fn spawn(env: &Env) -> Self {
        let mut child = env
            .command(&["serve", "lsp", "--experimental", "--shared"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the shared bridge starts");
        let stdin = child.stdin.take().expect("bridge stdin");
        let stdout = child.stdout.take().expect("bridge stdout");
        let (sender, incoming) = std::sync::mpsc::sync_channel(4);
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let message = arkts_lsp::server::read_message(&mut reader);
                let done = !matches!(&message, Ok(Some(_)));
                let _ = sender.send(message);
                if done {
                    return;
                }
            }
        });
        Self {
            child,
            stdin,
            incoming,
            next_id: 1,
        }
    }

    fn send(&mut self, message: &Message) {
        message.write(&mut self.stdin).expect("bridge write");
        self.stdin.flush().expect("bridge flush");
    }

    fn recv(&mut self) -> Message {
        self.incoming
            .recv_timeout(WAIT)
            .expect("the bridge answered within the budget")
            .expect("bridge stdout is readable")
            .expect("the bridge wrote a message")
    }

    fn response(&mut self, id: i32) -> Value {
        loop {
            match self.recv() {
                Message::Response(response) if response.id == RequestId::from(id) => {
                    return response.response_result.unwrap_or_else(|error| {
                        panic!("bridge request {id} failed: {error:?}");
                    });
                }
                Message::Request(request) => {
                    let result = if request.method == "workspace/configuration" {
                        json!([{}])
                    } else {
                        Value::Null
                    };
                    self.send(&Message::Response(Response::new_ok(request.id, result)));
                }
                Message::Notification(_) => {}
                other => panic!("unexpected bridge message: {other:?}"),
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&Message::Request(Request::new(
            RequestId::from(id),
            method.to_owned(),
            params,
        )));
        self.response(id)
    }

    fn initialize(&mut self, roots: &[PathBuf]) -> Value {
        let folders: Vec<Value> = roots
            .iter()
            .map(|root| json!({ "uri": path_to_uri(root), "name": "fixture" }))
            .collect();
        self.request(
            "initialize",
            json!({
                "processId": null,
                "capabilities": {},
                "workspaceFolders": folders,
            }),
        )
    }

    fn shutdown(&mut self) {
        let response = self.request("shutdown", Value::Null);
        assert_eq!(response, Value::Null);
        self.send(&Message::Notification(Notification::new(
            "exit".to_owned(),
            Value::Null,
        )));
        let status = wait_for_exit(&mut self.child);
        assert!(
            status.success(),
            "a clean bridge session exits 0: {status:?}"
        );
    }
}
