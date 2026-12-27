// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

#![cfg(unix)]

//! Real-SDK protocol regression across the editor lanes HAPX supports.
//!
//! The **same** project, SDK and request sequence are driven through
//!
//! * `stdio` — `hapx serve lsp --experimental --project-path <project>`;
//! * `zed` — the Zed extension's default standalone launch shape
//!   (`hapx serve lsp --experimental`, no project pin), with the workspace
//!   folder declared in `initialize` and the memory-envelope flag every lane
//!   shares;
//! * `shared` — `hapx serve lsp --experimental --shared`, the stdio bridge to a
//!   running `hapx serve lsp-host` over its published IPC endpoint.
//!
//! Every lane opens the same page and must agree on the answers its advertised
//! methods own: navigation into the real SDK declaration (the binding token
//! enters the declaration; the use site names the local binding), a watcher
//! update that moves a definition to a new declaration without reopening
//! anything, a cancelled whole-project request, and UTF-16 ranges on a line
//! that contains an astral character. The standalone lanes also assert
//! signature help from the ambient `Text` interface and an auto-import
//! completion whose edits are **applied** and then navigated from.
//!
//! The shared host advertises only the methods it serves (lifecycle, document
//! sync, diagnostics, workspace symbols and definition). The shared lane drives
//! those and records the unadvertised methods as absent in its record; it never
//! silently counts them as passing. Latency and RSS are recorded per lane; the
//! same project, SDK and cache-cold reset make those readings comparable, and
//! the record is printed rather than asserted against a machine budget.
//!
//! The opted-in HarmonyOS 26 declaration tree exceeds the default 1 GiB
//! accounted-cache envelope's 128 MiB private-input partition, so every lane
//! runs with an explicit 4 GiB envelope (`--max-memory-bytes` for the
//! standalone lanes and `[lsp_host] max_memory_bytes` for the host). The
//! default-envelope refusal is a known configuration limit rather than a reason
//! to shorten the sequence.
//!
//! The Zed *GUI* is not automated. The Zed row is the launch-plan row: it runs
//! the extension's default launch shape and workspace-discovery path headlessly
//! (plus the test's memory-envelope flag), so a protocol fact is covered while
//! editor rendering remains a manual check. This target does not claim a GUI
//! run.
//!
//! Opt-in, like the rest of the real-SDK gate: it runs only when
//! `HAPX_DEVECO_ROOT` names a DevEco Studio **Contents** directory (or the
//! hapx-managed toolchain `ide` symlink). The platform directory is linked into
//! a temporary toolchain and never written. Unset is a loud failure for the
//! ignored target; set-but-invalid fails before any session starts.
//!
//! ```text
//! HAPX_DEVECO_ROOT=<DevEco Contents> \
//!   cargo test -p hapx --test real_sdk_protocol -- --ignored --nocapture
//! ```

use std::collections::BTreeMap;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, channel},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use arkts_lsp::text::uri_to_path;
use arkts_lsp_test_support::answers::apply_edits;
use arkts_lsp_test_support::coords::{offset_at, position_after, position_of};
use arkts_lsp_test_support::deveco::{self, DevEcoRoot};
use arkts_lsp_test_support::hapx_session::HapxSession;
use hapx::lsp::host::{Discovery, read_discovery};
use lsp_server::{Message, Request, RequestId, Response};
use lsp_types::{
    CompletionItem, CompletionList, CompletionTextEdit, Hover, Location, Position, Range,
    SignatureHelp,
};
use serde_json::{Value, json};

/// The project manifests every lane discovers.
const BUILD_PROFILE: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n";
const MODULE_MANIFEST: &str = "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n";

const PAGE_REL: &str = "entry/src/main/ets/pages/Index.ets";
const UTIL_REL: &str = "entry/src/main/ets/common/Util.ets";
const IMPL_REL: &str = "entry/src/main/ets/common/Impl.ets";

/// The project page. It puts an astral character before the `window` use and
/// before the `UIA` completion prefix, so a byte column and a UTF-16 column
/// differ on the same line. `Text(` is the ambient call signature, and
/// `helper()` is the closed project dependency the watcher test moves.
const PAGE: &str = "\
import { window } from '@kit.ArkUI';
import { helper } from '../common/Util';

@Component
struct Sample {
  build() {
    Column() {
      Text('🙂').fontSize(12)
    }
  }
}

const emoji = '🙂'; const w = window;
const h = helper();
const probe = '🙂'; const auto = UIA
";

/// The initial project dependency: a direct declaration, so the first
/// `helper` definition lands here.
const UTIL_INITIAL: &str = "export function helper(): number {\n  return 1;\n}\n";
/// A declaration that already exists in the project but is not on the page's
/// import path until a watcher update rewrites `Util.ets` to re-export it.
const IMPL: &str = "export function helper(): string {\n  return 'x';\n}\n";
/// The rewritten dependency: one re-export hop, so a definition that follows
/// the watcher update must land on `Impl.ets`, not on `Util.ets`.
const UTIL_AFTER_WATCH: &str = "export { helper } from './Impl';\n";

/// How long a response is waited for. A failure detector, not a scheduling
/// delay: a live session answers, and only a broken one waits.
const WAIT: Duration = Duration::from_secs(180);
/// The real SDK's propagated import surface is larger than a fixture's, so its
/// terminal warmup gets a wider bound while still failing rather than hanging.
const WARMUP_WAIT: Duration = Duration::from_secs(300);
/// The accounted-cache envelope these sessions are configured with. The
/// default 1 GiB envelope gives private inputs 128 MiB; the opted-in HarmonyOS
/// 26 SDK's declaration tree is larger than that, so a whole-project answer is
/// refused under the default. 4 GiB gives the input partition 512 MiB, which
/// is still an accounted-cache envelope rather than a process limit.
const LSP_MEMORY_BYTES: &str = "4294967296";
/// Which client lane one record describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Stdio,
    Zed,
    Shared,
}

impl Lane {
    const ALL: [Lane; 3] = [Lane::Stdio, Lane::Zed, Lane::Shared];

    fn name(self) -> &'static str {
        match self {
            Lane::Stdio => "stdio",
            Lane::Zed => "zed",
            Lane::Shared => "shared",
        }
    }

    fn transport(self) -> &'static str {
        match self {
            Lane::Stdio => "stdio",
            Lane::Zed => "stdio-workspace-discovery",
            Lane::Shared => "stdio-bridge-to-unix-host",
        }
    }
}

/// One lane's semantic and measured reading, serialized to one log line and
/// compared across lanes. No absolute path is carried.
#[derive(Debug)]
struct LaneRecord {
    lane: &'static str,
    transport: &'static str,
    project_pinned: bool,
    server_name: String,
    server_version: String,
    position_encoding: String,
    sdk_api: String,
    watcher_registered: bool,
    definition_suffix: String,
    definition_range: Range,
    use_site_definition_file: String,
    utf16_definition_range: Range,
    expected_utf16_character: u32,
    hover_advertised: bool,
    hover_range: Option<Range>,
    hover_utf16_character: Option<u32>,
    signature_advertised: bool,
    signature: Option<String>,
    completion_advertised: bool,
    completion_label: Option<String>,
    completion_edit_range: Option<Range>,
    completion_edit_utf16_character: Option<u32>,
    applied_has_import: Option<bool>,
    applied_definition_suffix: Option<String>,
    watcher_before_suffix: String,
    watcher_after_suffix: String,
    cancelled_code: i32,
    diagnostic_refreshes: usize,
    rss_start_bytes: Option<u64>,
    rss_end_bytes: Option<u64>,
    latencies_micros: BTreeMap<String, Vec<u64>>,
}

impl LaneRecord {
    fn record_line(&self) -> String {
        format!(
            "LANE_RECORD {}",
            json!({
                "lane": self.lane,
                "transport": self.transport,
                "project_pinned": self.project_pinned,
                "server_name": self.server_name,
                "server_version": self.server_version,
                "position_encoding": self.position_encoding,
                "sdk_api": self.sdk_api,
                "watcher_registered": self.watcher_registered,
                "definition_suffix": self.definition_suffix,
                "definition_range": self.definition_range,
                "use_site_definition_file": self.use_site_definition_file,
                "utf16_definition_range": self.utf16_definition_range,
                "expected_utf16_character": self.expected_utf16_character,
                "hover_advertised": self.hover_advertised,
                "hover_range": self.hover_range,
                "hover_utf16_character": self.hover_utf16_character,
                "signature_advertised": self.signature_advertised,
                "signature": self.signature,
                "completion_advertised": self.completion_advertised,
                "completion_label": self.completion_label,
                "completion_edit_range": self.completion_edit_range,
                "completion_edit_utf16_character": self.completion_edit_utf16_character,
                "applied_has_import": self.applied_has_import,
                "applied_definition_suffix": self.applied_definition_suffix,
                "watcher_before_suffix": self.watcher_before_suffix,
                "watcher_after_suffix": self.watcher_after_suffix,
                "cancelled_code": self.cancelled_code,
                "diagnostic_refreshes": self.diagnostic_refreshes,
                "rss_start_bytes": self.rss_start_bytes,
                "rss_end_bytes": self.rss_end_bytes,
                "latencies_micros": self.latencies_micros,
            })
        )
    }
}

/// One framed stdio client over a spawned `hapx` process.
///
/// The reader thread turns a byte that is not a frame into a flag rather than a
/// silent EOF, so "stdout carried only JSON-RPC" is asserted instead of
/// assumed. Server-to-client requests are answered in the same loop that waits
/// for a response; `workspace/diagnostic/refresh` is counted because it is the
/// watcher test's commit barrier.
struct Client {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    frames: Receiver<Message>,
    reader: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<String>>,
    broken: Arc<AtomicBool>,
    pending: Vec<Message>,
    next_id: i32,
    refreshes: usize,
    watcher_registered: bool,
    logs: Vec<String>,
}

impl Client {
    fn spawn(mut command: Command) -> Client {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the hapx process starts");
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let (sender, frames) = channel();
        let broken = Arc::new(AtomicBool::new(false));
        let reader_broken = Arc::clone(&broken);
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match Message::read(&mut reader) {
                    Ok(Some(message)) => {
                        if sender.send(message).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(_) => {
                        reader_broken.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            }
        });
        let stderr = std::thread::spawn(move || {
            use std::io::Read as _;
            let mut text = String::new();
            let mut stderr = stderr;
            let _ = stderr.read_to_string(&mut text);
            text
        });
        Client {
            child: Some(child),
            stdin: Some(stdin),
            frames,
            reader: Some(reader),
            stderr: Some(stderr),
            broken,
            pending: Vec::new(),
            next_id: 1,
            refreshes: 0,
            watcher_registered: false,
            logs: Vec::new(),
        }
    }

    fn send(&mut self, message: &Message) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        message.write(stdin).expect("the frame is written");
        stdin.flush().expect("the pipe flushes");
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&Message::Notification(lsp_server::Notification::new(
            method.to_owned(),
            params,
        )));
    }

    fn recv_until(&mut self, deadline: Instant) -> Message {
        if !self.pending.is_empty() {
            return self.pending.remove(0);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.frames.recv_timeout(remaining).unwrap_or_else(|error| {
            panic!(
                "no frame arrived within {remaining:?}: {error}; stderr so far:\n{}",
                self.stderr_so_far()
            )
        })
    }

    fn observe(&mut self, notification: &lsp_server::Notification) {
        if notification.method == "window/logMessage"
            && let Some(message) = notification.params.get("message").and_then(Value::as_str)
        {
            self.logs.push(message.to_owned());
        }
    }

    fn answer(&mut self, request: lsp_server::Request) {
        if request.method == "workspace/diagnostic/refresh" {
            self.refreshes += 1;
        }
        if request.method == "client/registerCapability"
            && request.params["registrations"]
                .as_array()
                .is_some_and(|registrations| {
                    registrations.iter().any(|registration| {
                        registration["method"] == json!("workspace/didChangeWatchedFiles")
                    })
                })
        {
            self.watcher_registered = true;
        }
        let result = if request.method == "workspace/configuration" {
            json!([{}])
        } else {
            Value::Null
        };
        self.send(&Message::Response(Response::new_ok(request.id, result)));
    }

    /// Send `id`/`method` and return the raw response, timing send → response.
    fn exchange(
        &mut self,
        id: i32,
        method: &str,
        params: Value,
    ) -> (Duration, Result<Value, lsp_server::ResponseError>) {
        let requested = Request::new(RequestId::from(id), method.to_owned(), params);
        let started = Instant::now();
        self.send(&Message::Request(requested));
        let deadline = started + WAIT;
        loop {
            match self.recv_until(deadline) {
                Message::Response(response) if response.id == RequestId::from(id) => {
                    return (started.elapsed(), response.response_result);
                }
                Message::Request(request) => self.answer(request),
                Message::Notification(notification) => self.observe(&notification),
                other => self.pending.push(other),
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> (Duration, Value) {
        let id = self.next_id;
        self.next_id += 1;
        let (elapsed, result) = self.exchange(id, method, params);
        (
            elapsed,
            result.unwrap_or_else(|error| {
                panic!(
                    "{method} (id {id}) failed: {error:?}\nlogs:\n{}\nstderr:\n{}",
                    self.logs.join("\n"),
                    self.stderr_so_far()
                )
            }),
        )
    }

    /// Wait until the next `workspace/diagnostic/refresh` request, answering it.
    fn wait_for_refresh(&mut self) {
        let before = self.refreshes;
        let deadline = Instant::now() + WAIT;
        while self.refreshes == before {
            match self.recv_until(deadline) {
                Message::Request(request) => self.answer(request),
                Message::Notification(notification) => self.observe(&notification),
                other => self.pending.push(other),
            }
        }
    }

    fn wait_for_log(&mut self, needle: &str) {
        if self.logs.iter().any(|line| line.contains(needle)) {
            return;
        }
        let deadline = Instant::now() + WARMUP_WAIT;
        loop {
            match self.recv_until(deadline) {
                Message::Request(request) => self.answer(request),
                Message::Notification(notification) => {
                    self.observe(&notification);
                    if notification.method == "window/logMessage"
                        && notification
                            .params
                            .get("message")
                            .and_then(Value::as_str)
                            .is_some_and(|message| message.contains(needle))
                    {
                        return;
                    }
                }
                other => self.pending.push(other),
            }
        }
    }

    /// A request whose response is expected to be an error, after a
    /// `$/cancelRequest` for the same id is already in the pipe.
    fn cancelled(&mut self, method: &str, params: Value) -> (Duration, i32) {
        let id = self.next_id;
        self.next_id += 1;
        let started = Instant::now();
        self.send(&Message::Request(Request::new(
            RequestId::from(id),
            method.to_owned(),
            params,
        )));
        self.send(&Message::Notification(lsp_server::Notification::new(
            "$/cancelRequest".to_owned(),
            json!({ "id": id }),
        )));
        let deadline = Instant::now() + WAIT;
        loop {
            match self.recv_until(deadline) {
                Message::Response(response) if response.id == RequestId::from(id) => {
                    let code = match response.response_result {
                        Ok(value) => panic!(
                            "{method} answered {value} instead of being cancelled; the \
                             cancellation is a protocol fact this lane must prove"
                        ),
                        Err(error) => error.code,
                    };
                    return (started.elapsed(), code);
                }
                Message::Request(request) => self.answer(request),
                Message::Notification(notification) => self.observe(&notification),
                other => self.pending.push(other),
            }
        }
    }

    fn stderr_so_far(&mut self) -> String {
        if self.stderr.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(handle) = self.stderr.take()
        {
            return handle.join().unwrap_or_default();
        }
        String::new()
    }

    fn shutdown(mut self) {
        let (_, result) = self.request("shutdown", Value::Null);
        assert_eq!(result, Value::Null, "shutdown answers null");
        self.notify("exit", Value::Null);
        drop(self.stdin.take());
        let mut child = self.child.take().expect("the child is live");
        let status = child.wait().expect("the child is reaped");
        assert!(status.success(), "a clean session exits zero, got {status}");
        assert!(
            !self.broken.load(Ordering::SeqCst),
            "stdout must carry only framed JSON-RPC messages"
        );
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        let stderr = self
            .stderr
            .take()
            .map(|handle| handle.join().unwrap_or_default());
        if let Some(stderr) = stderr {
            assert!(
                !stderr.contains("panicked"),
                "the session must not panic: {stderr}"
            );
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// One `hapx serve lsp-host` child and the discovery record it published.
struct Host {
    child: Child,
    pid: u32,
    stderr: Option<JoinHandle<String>>,
}

impl Host {
    fn spawn(session: &HapxSession, runtime: &Path) -> Host {
        let mut command = session.environment_command(Path::new(env!("CARGO_BIN_EXE_hapx")));
        command
            .env("HAPX_RUNTIME_DIR", runtime)
            .env("HAPX_CONFIG_DIR", runtime.join("config"))
            .args(["serve", "lsp-host", "--quiet", "--idle-timeout", "60s"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("the lsp-host process starts");
        let stderr = child.stderr.take().expect("host stderr is piped");
        let stderr = std::thread::spawn(move || {
            use std::io::Read as _;
            let mut text = String::new();
            let mut stderr = stderr;
            let _ = stderr.read_to_string(&mut text);
            text
        });
        let pid = child.id();
        let record = wait_for_discovery(runtime, pid);
        eprintln!(
            "shared host: pid={} transport={}",
            record.pid, record.transport
        );
        Host {
            child,
            pid,
            stderr: Some(stderr),
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(stderr) = self.stderr.take() {
            let _ = stderr.join();
        }
    }
}

fn wait_for_discovery(runtime: &Path, pid: u32) -> Discovery {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Ok(Some(record)) = read_discovery(runtime)
            && record.pid == pid
        {
            return record;
        }
        assert!(
            Instant::now() < deadline,
            "the lsp-host did not publish a discovery record within {WAIT:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Write the same project into `session` before each lane. The SDK stays the
/// linked installed platform; only the project and cache are reset.
fn write_project(session: &HapxSession) {
    let root = &session.project_root;
    std::fs::create_dir_all(root.join("entry/src/main/ets/pages")).expect("source root");
    std::fs::create_dir_all(root.join("entry/src/main/ets/common")).expect("common root");
    std::fs::write(root.join("build-profile.json5"), BUILD_PROFILE).expect("build profile");
    std::fs::write(root.join("entry/src/main/module.json5"), MODULE_MANIFEST)
        .expect("module manifest");
    std::fs::write(root.join(PAGE_REL), PAGE).expect("page");
    std::fs::write(root.join(UTIL_REL), UTIL_INITIAL).expect("util");
    std::fs::write(root.join(IMPL_REL), IMPL).expect("impl");
}

/// Drop the cache a previous lane populated so every lane starts cold against
/// the same project and SDK. The session is stopped while this runs.
fn reset_cache(session: &HapxSession) {
    let _ = std::fs::remove_dir_all(&session.cache_root);
    std::fs::create_dir_all(&session.cache_root).expect("cache root is recreated");
}

fn page_path(session: &HapxSession) -> PathBuf {
    session.project_root.join(PAGE_REL)
}

fn util_path(session: &HapxSession) -> PathBuf {
    session.project_root.join(UTIL_REL)
}

fn impl_path(session: &HapxSession) -> PathBuf {
    session.project_root.join(IMPL_REL)
}

fn path_to_uri(path: &Path) -> String {
    arkts_lsp::text::path_to_uri(path)
}

fn sdk_metadata(platform: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(platform.join("sdk-pkg.json")) else {
        return "apiVersion=? displayName=?".to_string();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return "apiVersion=? displayName=?".to_string();
    };
    let data = value.get("data").unwrap_or(&value);
    let api = data
        .get("apiVersion")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let display = data
        .get("displayName")
        .and_then(Value::as_str)
        .unwrap_or("?");
    format!("apiVersion={api} displayName={display}")
}

/// The file name a record carries. A full path would leak the local checkout
/// or installation into a committed line; the name is enough to compare lanes.
fn declaration_file(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "<unnamed>".to_owned())
}

fn definition_locations(
    client: &mut Client,
    page_uri: &str,
    latencies: &mut BTreeMap<String, Vec<u64>>,
    at: Position,
) -> Vec<Location> {
    let (elapsed, result) = client.request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": page_uri },
            "position": { "line": at.line, "character": at.character },
        }),
    );
    latencies
        .entry("textDocument/definition".to_owned())
        .or_default()
        .push(elapsed.as_micros() as u64);
    serde_json::from_value(result).expect("definition answers locations")
}

fn run_lane(lane: Lane, session: &HapxSession, platform: &Path) -> LaneRecord {
    write_project(session);
    reset_cache(session);
    let page = page_path(session);
    let page_uri = path_to_uri(&page);
    let sdk_api = sdk_metadata(platform);
    let runtime = tempfile::Builder::new()
        .prefix("hx-lane")
        .tempdir()
        .expect("runtime tempdir");
    let runtime = runtime.path();
    std::fs::create_dir_all(runtime).expect("runtime directory");
    let config_dir = runtime.join("config");
    std::fs::create_dir_all(&config_dir).expect("runtime config directory");
    std::fs::write(
        config_dir.join("config.toml"),
        format!("[lsp_host]\nmax_memory_bytes = {LSP_MEMORY_BYTES}\n"),
    )
    .expect("host memory envelope");

    let mut host = None;
    let client = match lane {
        Lane::Stdio => {
            let mut command = session.environment_command(Path::new(env!("CARGO_BIN_EXE_hapx")));
            command
                .env("HAPX_RUNTIME_DIR", runtime)
                .env("HAPX_CONFIG_DIR", &config_dir)
                .args(["serve", "lsp", "--experimental", "--project-path"])
                .arg(&session.project_root)
                .args(["--max-memory-bytes", LSP_MEMORY_BYTES]);
            Client::spawn(command)
        }
        Lane::Zed => {
            let mut command = session.environment_command(Path::new(env!("CARGO_BIN_EXE_hapx")));
            command
                .env("HAPX_RUNTIME_DIR", runtime)
                .env("HAPX_CONFIG_DIR", &config_dir)
                .args([
                    "serve",
                    "lsp",
                    "--experimental",
                    "--max-memory-bytes",
                    LSP_MEMORY_BYTES,
                ]);
            Client::spawn(command)
        }
        Lane::Shared => {
            host = Some(Host::spawn(session, runtime));
            let mut command = session.environment_command(Path::new(env!("CARGO_BIN_EXE_hapx")));
            command
                .env("HAPX_RUNTIME_DIR", runtime)
                .env("HAPX_CONFIG_DIR", &config_dir)
                .args(["serve", "lsp", "--experimental", "--shared"]);
            Client::spawn(command)
        }
    };
    let mut client = client;

    let root_uri = path_to_uri(&session.project_root);
    let (_, initialize) = client.request(
        "initialize",
        json!({
            "processId": null,
            "rootUri": root_uri,
            "capabilities": {
                "textDocument": {
                    "completion": { "completionItem": { "snippetSupport": true } },
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                },
                "workspace": {
                    "workspaceFolders": true,
                    "didChangeWatchedFiles": { "dynamicRegistration": true },
                    "diagnostic": { "refreshSupport": true },
                    "configuration": true,
                },
            },
            "workspaceFolders": [{ "uri": root_uri, "name": "project" }],
        }),
    );
    let capabilities = &initialize["capabilities"];
    let hover_advertised = advertised(capabilities, "hoverProvider");
    let signature_advertised = advertised(capabilities, "signatureHelpProvider");
    let completion_advertised = advertised(capabilities, "completionProvider");
    assert!(
        advertised(capabilities, "definitionProvider"),
        "definition is advertised: {initialize}"
    );
    if lane != Lane::Shared {
        assert!(
            hover_advertised,
            "hover is advertised on {lane:?}: {initialize}"
        );
        assert!(
            signature_advertised,
            "signature help is advertised on {lane:?}: {initialize}"
        );
        assert!(
            completion_advertised
                && capabilities["completionProvider"]["resolveProvider"] == json!(true),
            "completion resolve is advertised on {lane:?}: {initialize}"
        );
    }
    let position_encoding = capabilities["positionEncoding"]
        .as_str()
        .unwrap_or("utf-16")
        .to_owned();
    assert_eq!(
        position_encoding, "utf-16",
        "the protocol ranges this test asserts are UTF-16"
    );
    let server_name = initialize["serverInfo"]["name"]
        .as_str()
        .unwrap_or("<unnamed>")
        .to_owned();
    let server_version = initialize["serverInfo"]["version"]
        .as_str()
        .unwrap_or("<unversioned>")
        .to_owned();

    client.notify("initialized", json!({}));
    // The import surface is prepared autonomously after the project
    // publication; this notification is the session's own terminal barrier.
    // A host that does not advertise completion has no warmup to wait for.
    if completion_advertised {
        client.wait_for_log("SDK completion warmup finished");
    }

    client.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": page_uri,
                "languageId": "ets",
                "version": 1,
                "text": PAGE,
            }
        }),
    );
    // The standalone server refreshes diagnostics on an open. The shared host
    // does not emit that request for `textDocument/didOpen`; its open commit is
    // already applied before the next message, so only lanes that advertise
    // the standalone refresh drain it here.
    if lane != Lane::Shared {
        client.wait_for_refresh();
    }

    let mut latencies: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let rss_start = lane_rss(lane, &mut client, host.as_ref());

    // 1. Navigation. The protocol contract has two steps for a kit import: the
    //    binding token in the import clause enters the SDK declaration, and the
    //    use site names that local binding. Assert both, then follow the
    //    binding the way the editor does.
    let import_at = position_of(PAGE, "window", 0);
    let (elapsed, import_result) = client.request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": page_uri },
            "position": { "line": import_at.line, "character": import_at.character },
        }),
    );
    latencies
        .entry("textDocument/definition".to_owned())
        .or_default()
        .push(elapsed.as_micros() as u64);
    let import_locations: Vec<Location> =
        serde_json::from_value(import_result).expect("definition answers locations");
    assert_eq!(
        import_locations.len(),
        1,
        "one declaration for the `window` import binding"
    );
    let window_location = &import_locations[0];
    let window_path = uri_to_path(window_location.uri.as_str()).expect("a file URI");
    let canonical_window = window_path
        .canonicalize()
        .expect("the answered declaration exists");
    let canonical_platform = platform
        .canonicalize()
        .expect("the opted-in platform directory exists");
    assert!(
        canonical_window.starts_with(&canonical_platform),
        "the definition stays inside the opted-in SDK: {}",
        window_path.display()
    );
    assert!(
        window_path.ends_with("api/@ohos.window.d.ts"),
        "`window` resolves to its declaring file, not a kit barrel: {}",
        window_path.display()
    );
    let window_text = std::fs::read_to_string(&window_path).expect("the declaration reads");
    let declared = &window_text[offset_at(&window_text, window_location.range.start)
        ..offset_at(&window_text, window_location.range.end)];
    assert_eq!(declared, "window", "the range covers the declaration token");
    let definition_suffix = declaration_file(&window_path);
    let definition_range = window_location.range;

    let window_at = position_of(PAGE, "window", 1);
    let (elapsed, use_result) = client.request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": page_uri },
            "position": { "line": window_at.line, "character": window_at.character },
        }),
    );
    latencies
        .entry("textDocument/definition".to_owned())
        .or_default()
        .push(elapsed.as_micros() as u64);
    let use_locations: Vec<Location> =
        serde_json::from_value(use_result).expect("definition answers locations");
    assert_eq!(use_locations.len(), 1, "the use site names one binding");
    let use_path = uri_to_path(use_locations[0].uri.as_str()).expect("a file URI");
    assert_eq!(
        use_path, page,
        "the use site names the local binding in the open page"
    );
    assert_eq!(
        use_locations[0].range.start, import_at,
        "the local binding is the import clause's own token"
    );
    let use_site_definition_file = declaration_file(&use_path);

    // 2. UTF-16 ranges. The local `w` declaration sits on the astral-bearing
    //    line; a definition answer on it carries the declaration token's range,
    //    which every lane (including the shared host) answers. The hover range
    //    is the same coordinate on the same line when hover is advertised.
    let local_at = position_of(PAGE, "w", 0);
    let (elapsed, result) = client.request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": page_uri },
            "position": { "line": local_at.line, "character": local_at.character },
        }),
    );
    latencies
        .entry("textDocument/definition".to_owned())
        .or_default()
        .push(elapsed.as_micros() as u64);
    let local_locations: Vec<Location> =
        serde_json::from_value(result).expect("definition answers locations");
    assert_eq!(local_locations.len(), 1);
    assert_eq!(
        uri_to_path(local_locations[0].uri.as_str()).expect("a file URI"),
        page
    );
    assert_eq!(
        local_locations[0].range.start, local_at,
        "the definition range is a UTF-16 column on a line containing an astral character"
    );
    assert_eq!(
        local_locations[0].range.end.character,
        local_at.character + 1
    );
    let window_utf16_character = window_at.character;
    let utf16_definition_range = local_locations[0].range;

    let hover_range = if hover_advertised {
        let (elapsed, result) = client.request(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": page_uri },
                "position": { "line": window_at.line, "character": window_at.character },
            }),
        );
        latencies
            .entry("textDocument/hover".to_owned())
            .or_default()
            .push(elapsed.as_micros() as u64);
        let hover: Hover = serde_json::from_value(result).expect("hover answers an object");
        let hover_range = hover.range.expect("hover carries its identifier range");
        assert_eq!(
            hover_range.start.character, window_utf16_character,
            "the hover range is a UTF-16 column on a line containing an astral character"
        );
        assert_eq!(
            hover_range.end.character,
            window_utf16_character + "window".encode_utf16().count() as u32
        );
        Some(hover_range)
    } else {
        None
    };

    // 3. Signature help from the ambient `Text` interface, when the lane
    //    advertises it.
    let signature = if signature_advertised {
        let text_at = position_after(PAGE, "Text(", 0);
        let (elapsed, result) = client.request(
            "textDocument/signatureHelp",
            json!({
                "textDocument": { "uri": page_uri },
                "position": { "line": text_at.line, "character": text_at.character },
            }),
        );
        latencies
            .entry("textDocument/signatureHelp".to_owned())
            .or_default()
            .push(elapsed.as_micros() as u64);
        let help: SignatureHelp = serde_json::from_value(result).expect("signature help answers");
        let signature = help
            .signatures
            .iter()
            .find(|signature| signature.label.contains("content?: string"))
            .unwrap_or_else(|| {
                panic!(
                    "the real `Text` call signature is presented: {:?}",
                    help.signatures
                        .iter()
                        .map(|signature| signature.label.as_str())
                        .collect::<Vec<_>>()
                )
            })
            .label
            .clone();
        assert_eq!(help.active_parameter, Some(0));
        Some(signature)
    } else {
        None
    };

    // 4. Auto-import completion, when advertised. The accepted item's edit and
    //    additional import edit are applied to the page; the edited page is
    //    then asked to navigate, so the edit's correctness is measured, not its
    //    label.
    let (
        completion_label,
        completion_edit_range,
        completion_edit_utf16_character,
        applied_has_import,
        applied_definition_suffix,
    ) = if completion_advertised {
        let completion_at = position_after(PAGE, "UIA", 0);
        let (elapsed, result) = client.request(
            "textDocument/completion",
            json!({
                "textDocument": { "uri": page_uri },
                "position": { "line": completion_at.line, "character": completion_at.character },
            }),
        );
        latencies
            .entry("textDocument/completion".to_owned())
            .or_default()
            .push(elapsed.as_micros() as u64);
        let items = completion_items(&result);
        let ability = items
            .iter()
            .find(|item| item.label == "UIAbility")
            .unwrap_or_else(|| {
                panic!(
                    "the bare `UIA` offers `UIAbility`: {:?}",
                    items
                        .iter()
                        .map(|item| item.label.as_str())
                        .collect::<Vec<_>>()
                )
            });
        let (edit_range, edit_text) = plain_text_edit(ability);
        assert_eq!(edit_text, "UIAbility", "the item replaces the prefix");
        let expected_edit_character = completion_at.character - 3;
        assert_eq!(
            edit_range.start.character, expected_edit_character,
            "the completion's replacement range is a UTF-16 column"
        );
        let applied = apply_completion(PAGE, ability);
        assert!(
            applied.contains("import { UIAbility } from '@kit.AbilityKit';"),
            "the applied item adds the kit import: {applied}"
        );
        assert!(
            applied.contains("const auto = UIAbility"),
            "the applied item replaces the prefix: {applied}"
        );
        let applied_has_import = applied.contains("import { UIAbility } from '@kit.AbilityKit';");

        client.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": page_uri, "version": 2 },
                "contentChanges": [{ "text": applied }],
            }),
        );
        client.wait_for_refresh();

        let ability_import_at = position_of(&applied, "UIAbility", 0);
        let (elapsed, result) = client.request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": page_uri },
                "position": {
                    "line": ability_import_at.line,
                    "character": ability_import_at.character,
                },
            }),
        );
        latencies
            .entry("textDocument/definition".to_owned())
            .or_default()
            .push(elapsed.as_micros() as u64);
        let applied_locations: Vec<Location> =
            serde_json::from_value(result).expect("the applied import navigates");
        assert_eq!(applied_locations.len(), 1, "the inserted symbol resolves");
        let applied_path = uri_to_path(applied_locations[0].uri.as_str())
            .expect("a file URI for the inserted symbol");
        assert!(
            applied_path.ends_with("api/@ohos.app.ability.UIAbility.d.ts"),
            "the applied import reaches the declaring file: {}",
            applied_path.display()
        );
        let applied_definition_suffix = declaration_file(&applied_path);
        let ability_at = position_of(&applied, "UIAbility", 1);
        let (elapsed, result) = client.request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": page_uri },
                "position": { "line": ability_at.line, "character": ability_at.character },
            }),
        );
        latencies
            .entry("textDocument/definition".to_owned())
            .or_default()
            .push(elapsed.as_micros() as u64);
        let applied_use: Vec<Location> =
            serde_json::from_value(result).expect("the applied use names its binding");
        assert_eq!(applied_use.len(), 1);
        assert_eq!(
            declaration_file(&uri_to_path(applied_use[0].uri.as_str()).expect("a file URI")),
            "Index.ets",
            "the applied use still names the page's own import binding"
        );
        (
            Some(ability.label.clone()),
            Some(edit_range),
            Some(edit_range.start.character),
            Some(applied_has_import),
            Some(applied_definition_suffix),
        )
    } else {
        (None, None, None, None, None)
    };

    // 5. Watcher update: rewrite the closed dependency to re-export from a
    //    file that already exists, then let the watcher commit. The definition
    //    must move to the new declaration without reopening anything.
    let helper_at = position_of(PAGE, "helper", 0);
    let before = definition_locations(&mut client, &page_uri, &mut latencies, helper_at);
    assert_eq!(before.len(), 1);
    let before_path = uri_to_path(before[0].uri.as_str()).expect("a file URI");
    assert!(
        before_path.ends_with("common/Util.ets"),
        "the first definition lands on the direct declaration: {}",
        before_path.display()
    );
    std::fs::write(util_path(session), UTIL_AFTER_WATCH).expect("the dependency is rewritten");
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({
            "changes": [
                { "uri": path_to_uri(&util_path(session)), "type": 2 },
                { "uri": path_to_uri(&impl_path(session)), "type": 2 },
            ]
        }),
    );
    client.wait_for_refresh();
    let after = definition_locations(&mut client, &page_uri, &mut latencies, helper_at);
    assert_eq!(after.len(), 1);
    let after_path = uri_to_path(after[0].uri.as_str()).expect("a file URI");
    assert!(
        after_path.ends_with("common/Impl.ets"),
        "the watcher update moves the definition to the re-exported declaration: {}",
        after_path.display()
    );
    assert!(
        client.watcher_registered,
        "the session registered `workspace/didChangeWatchedFiles`"
    );

    // 6. Cancellation of a whole-project request. The request is sent and
    //    cancelled before either answer is read; the server must answer the
    //    documented JSON-RPC cancellation code rather than a result.
    let (elapsed, cancelled_code) =
        client.cancelled("workspace/symbol", json!({ "query": "UIAbility" }));
    latencies
        .entry("workspace/symbol".to_owned())
        .or_default()
        .push(elapsed.as_micros() as u64);
    assert_eq!(
        cancelled_code,
        lsp_server::ErrorCode::RequestCanceled as i32,
        "the cancelled request is answered with RequestCanceled"
    );

    let rss_end = lane_rss(lane, &mut client, host.as_ref());
    let watcher_registered = client.watcher_registered;
    let diagnostic_refreshes = client.refreshes;
    client.shutdown();
    drop(host);

    LaneRecord {
        lane: lane.name(),
        transport: lane.transport(),
        project_pinned: lane == Lane::Stdio,
        server_name,
        server_version,
        position_encoding,
        sdk_api,
        watcher_registered,
        definition_suffix,
        definition_range,
        use_site_definition_file,
        utf16_definition_range,
        expected_utf16_character: local_at.character,
        hover_advertised,
        hover_range,
        hover_utf16_character: hover_range.map(|range| range.start.character),
        signature_advertised,
        signature,
        completion_advertised,
        completion_label,
        completion_edit_range,
        completion_edit_utf16_character,
        applied_has_import,
        applied_definition_suffix,
        watcher_before_suffix: declaration_file(&before_path),
        watcher_after_suffix: declaration_file(&after_path),
        cancelled_code,
        diagnostic_refreshes,
        rss_start_bytes: rss_start,
        rss_end_bytes: rss_end,
        latencies_micros: latencies,
    }
}

/// The server's own resident set, read through the protocol's `arkts/runtimeStats`
/// document. The metric is the production `proc` reading of the process that
/// serves the session, so the shared lane measures the host rather than its
/// stdio bridge.
fn server_rss(client: &mut Client) -> Option<u64> {
    let (_, value) = client.request("arkts/runtimeStats", json!({ "level": "basic" }));
    let stats = arkts_lsp::metrics::RuntimeStats::from_json(&value.to_string()).ok()?;
    stats.process.rss_bytes.value
}

/// RSS for the process that serves `lane`. The standalone server owns its own
/// process metric; the shared host does not expose `arkts/runtimeStats`, so its
/// process RSS is read directly from the host PID the discovery record named.
fn lane_rss(lane: Lane, client: &mut Client, host: Option<&Host>) -> Option<u64> {
    if lane == Lane::Shared {
        host.and_then(|host| process_rss_bytes(host.pid))
    } else {
        server_rss(client)
    }
}

/// Resident set size of one live process, without spawning a platform
/// subprocess: `proc_pidinfo` on macOS and `/proc/<pid>/statm` on Linux.
fn process_rss_bytes(pid: u32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = i32::try_from(std::mem::size_of::<libc::proc_taskinfo>()).ok()?;
        // SAFETY: `info` is a live, correctly sized `proc_taskinfo`; the call
        // writes at most `size` bytes into it and reads nothing else.
        let read = unsafe {
            libc::proc_pidinfo(
                i32::try_from(pid).ok()?,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut info as *mut libc::proc_taskinfo).cast(),
                size,
            )
        };
        (read == size).then_some(info.pti_resident_size)
    }
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        let pages = text.split_whitespace().nth(1)?.parse::<u64>().ok()?;
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        (page > 0).then_some(pages.saturating_mul(page as u64))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// Whether one advertised server capability is present and not explicitly
/// disabled. Capabilities arrive as `true` or an options object; absence and
/// `false` both mean this lane does not support the method.
fn advertised(capabilities: &Value, key: &str) -> bool {
    match capabilities.get(key) {
        Some(Value::Bool(enabled)) => *enabled,
        Some(Value::Null) | None => false,
        Some(_) => true,
    }
}

fn completion_items(result: &Value) -> Vec<CompletionItem> {
    if let Ok(list) = serde_json::from_value::<CompletionList>(result.clone()) {
        return list.items;
    }
    serde_json::from_value::<Vec<CompletionItem>>(result.clone())
        .unwrap_or_else(|error| panic!("the completion answer is a list: {error}: {result}"))
}

fn plain_text_edit(item: &CompletionItem) -> (Range, String) {
    match item.text_edit.as_ref() {
        Some(CompletionTextEdit::Edit(edit)) => (edit.range, edit.new_text.clone()),
        other => panic!("a plain text edit is expected, got {other:?}"),
    }
}

fn apply_completion(source: &str, item: &CompletionItem) -> String {
    let mut edits: Vec<(Range, String)> = Vec::new();
    edits.push(plain_text_edit(item));
    for edit in item.additional_text_edits.as_deref().unwrap_or(&[]) {
        edits.push((edit.range, edit.new_text.clone()));
    }
    apply_edits(source, &edits)
}

fn opt_in_platform() -> PathBuf {
    let raw = std::env::var_os(deveco::ENV_VAR).unwrap_or_else(|| {
        panic!(
            "{} must name a DevEco Studio Contents directory (or its toolchain `ide` symlink)",
            deveco::ENV_VAR
        )
    });
    let root = DevEcoRoot::resolve(Path::new(&raw)).unwrap_or_else(|reason| panic!("{reason}"));
    root.platform_dir()
        .unwrap_or_else(|reason| panic!("{reason}"))
}

#[test]
#[ignore = "requires HAPX_DEVECO_ROOT naming a real DevEco Studio Contents directory"]
fn the_real_sdk_protocol_answers_agree_across_stdio_zed_and_shared_lanes() {
    let platform = opt_in_platform();
    let metadata = sdk_metadata(&platform);
    let session = HapxSession::linking_sdk(&platform);
    eprintln!(
        "real SDK protocol: {} ({}) project={}",
        metadata,
        deveco::ENV_VAR,
        PAGE_REL
    );

    let mut records = Vec::new();
    for lane in Lane::ALL {
        let record = run_lane(lane, &session, &platform);
        eprintln!("{}", record.record_line());
        records.push(record);
    }

    let baseline = &records[0];
    assert!(
        baseline.hover_advertised
            && baseline.signature_advertised
            && baseline.completion_advertised,
        "the stdio lane drives hover, signature help and completion"
    );
    assert_eq!(
        records[1].hover_advertised,
        records[1].hover_range.is_some()
    );
    assert_eq!(
        records[1].signature_advertised,
        records[1].signature.is_some()
    );
    assert_eq!(
        records[1].completion_advertised,
        records[1].completion_label.is_some()
    );
    for record in &records[1..] {
        assert_eq!(
            record.definition_suffix, baseline.definition_suffix,
            "{} and {} navigate to the same SDK declaration",
            baseline.lane, record.lane
        );
        assert_eq!(
            record.definition_range, baseline.definition_range,
            "{} and {} answer the same declaration range",
            baseline.lane, record.lane
        );
        assert_eq!(
            record.use_site_definition_file, baseline.use_site_definition_file,
            "{} and {} name the same local binding at the use site",
            baseline.lane, record.lane
        );
        assert_eq!(
            record.utf16_definition_range, baseline.utf16_definition_range,
            "{} and {} agree on the UTF-16 definition range",
            baseline.lane, record.lane
        );
        if record.hover_advertised {
            assert_eq!(
                record.hover_range, baseline.hover_range,
                "{} and {} agree on the UTF-16 hover range",
                baseline.lane, record.lane
            );
        } else {
            assert!(record.hover_range.is_none());
        }
        if record.signature_advertised {
            assert_eq!(
                record.signature, baseline.signature,
                "{} and {} present the same declared signature",
                baseline.lane, record.lane
            );
        } else {
            assert!(record.signature.is_none());
        }
        if record.completion_advertised {
            assert_eq!(
                record.completion_label, baseline.completion_label,
                "{} and {} offer the same auto-import candidate",
                baseline.lane, record.lane
            );
            assert_eq!(
                record.completion_edit_range, baseline.completion_edit_range,
                "{} and {} agree on the completion edit range",
                baseline.lane, record.lane
            );
            assert_eq!(
                record.applied_definition_suffix, baseline.applied_definition_suffix,
                "{} and {} navigate from the applied completion to the same declaration",
                baseline.lane, record.lane
            );
        } else {
            assert!(record.completion_label.is_none());
            assert!(record.completion_edit_range.is_none());
            assert!(record.applied_definition_suffix.is_none());
        }
        assert_eq!(
            record.watcher_before_suffix, baseline.watcher_before_suffix,
            "{} and {} start the watcher case on the same declaration",
            baseline.lane, record.lane
        );
        assert_eq!(
            record.watcher_after_suffix, baseline.watcher_after_suffix,
            "{} and {} move the watcher case to the same declaration",
            baseline.lane, record.lane
        );
        assert_eq!(
            record.cancelled_code, baseline.cancelled_code,
            "{} and {} cancel with the same JSON-RPC code",
            baseline.lane, record.lane
        );
        assert_eq!(
            record.sdk_api, baseline.sdk_api,
            "{} and {} read the same SDK metadata",
            baseline.lane, record.lane
        );
    }
    for record in &records {
        assert_eq!(
            record.hover_advertised,
            record.hover_range.is_some(),
            "{} records hover availability",
            record.lane
        );
        assert_eq!(
            record.signature_advertised,
            record.signature.is_some(),
            "{} records signature availability",
            record.lane
        );
        assert_eq!(
            record.completion_advertised,
            record.applied_has_import.is_some(),
            "{} records completion availability",
            record.lane
        );
        if record.completion_advertised {
            assert_eq!(
                record.applied_has_import,
                Some(true),
                "{} applies its import",
                record.lane
            );
        }
        assert!(
            record.watcher_registered,
            "{} registered the watcher",
            record.lane
        );
        assert_eq!(record.watcher_before_suffix, "Util.ets");
        assert_eq!(record.watcher_after_suffix, "Impl.ets");
        assert_eq!(record.use_site_definition_file, "Index.ets");
        assert_eq!(
            record.utf16_definition_range.start.character, record.expected_utf16_character,
            "{} reports the UTF-16 column of the local declaration",
            record.lane
        );
        assert_eq!(
            record.hover_utf16_character,
            record.hover_range.map(|range| range.start.character)
        );
        assert!(
            record.rss_start_bytes.is_some() && record.rss_end_bytes.is_some(),
            "{} recorded RSS",
            record.lane
        );
        assert!(
            record
                .latencies_micros
                .values()
                .all(|samples| !samples.is_empty()),
            "{} recorded latency for every driven method",
            record.lane
        );
    }
}
