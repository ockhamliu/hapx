// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Process harness for `hapx serve lsp --experimental` session tests.
//!
//! One hermetic environment per [`NativeWorkspace`]: a fresh `tempdir` roots
//! `HAPX_DATA_DIR` (toolchain store), `HAPX_CACHE_DIR` (language-server cache)
//! and `HAPX_STATE_DIR` (debug-build protocol trace), a fake
//! `api-6.0-ide-1.0` toolchain carries only an SDK identity file — no Node, no
//! `standardIndex.js` — and the project fixture is a minimal HarmonyOS
//! project. A successful native session in that setup is itself evidence that
//! hapx did not fall back to the DevEco broker, which cannot run without a
//! Node executable and an ace-server entry.
//!
//! The file is included as `#[path = "support/native.rs"] pub mod native;` by
//! the process tests. The module is `pub` so a test binary that only calls part
//! of the harness does not make the rest dead code; that would be
//! `-D warnings` under the workspace lint.

use std::{
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use arkts_lsp::ServerConfig;
use lsp_server::{Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};

/// Bounded wait for any single message or stderr line.
pub const MESSAGE_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound for process teardown after `exit` or an early failure.
pub const EXIT_BOUND: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// Framing helpers
// ---------------------------------------------------------------------------

pub fn write_message(writer: &mut impl Write, message: &Message) -> io::Result<()> {
    let mut payload = serde_json::to_value(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    payload["jsonrpc"] = json!("2.0");
    let body = serde_json::to_vec(&payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

pub fn read_message(reader: &mut impl BufRead) -> io::Result<Option<Message>> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some(value) = trimmed.strip_prefix("Content-Length:") {
            content_length = Some(value.trim().parse().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length header")
            })?);
        }
    }
    let Some(length) = content_length else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing Content-Length header",
        ));
    };
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    let message = serde_json::from_slice(&body)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some(message))
}

pub fn describe(message: &Message) -> String {
    match message {
        Message::Request(request) => format!("request {} id={}", request.method, request.id),
        Message::Response(response) => match &response.response_result {
            Ok(_) => format!("response id={} ok", response.id),
            Err(error) => format!(
                "response id={} error {} {}",
                response.id, error.code, error.message
            ),
        },
        Message::Notification(notification) => format!("notification {}", notification.method),
    }
}

/// Counts every byte the child writes to stdout, so a test can assert that a
/// rejected invocation produced no partial protocol output at all. The
/// configured `BufReader` still parses frames; this only observes the stream.
pub struct CountingReader<R> {
    pub inner: R,
    pub bytes: Arc<AtomicUsize>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.bytes.fetch_add(read, Ordering::Relaxed);
        Ok(read)
    }
}

// ---------------------------------------------------------------------------
// Process harness
// ---------------------------------------------------------------------------

/// Why stdout stopped being parsed. `Eof` is the expected end of a clean
/// session; a framing error means the stream carried something that was not an
/// LSP frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdoutEnd {
    Eof,
    Framing(String),
}

pub struct NativeProcess {
    pid: u32,
    stdin: Option<BufWriter<ChildStdin>>,
    messages: mpsc::Receiver<Message>,
    stdout_bytes: Arc<AtomicUsize>,
    stdout_end: Arc<Mutex<Option<StdoutEnd>>>,
    stderr_rx: mpsc::Receiver<String>,
    exit_rx: mpsc::Receiver<io::Result<ExitStatus>>,
    observed: Vec<String>,
    stderr_log: Vec<String>,
}

impl NativeProcess {
    /// The one child PID this harness spawned. Session tests report it instead
    /// of inferring a process count from the platform process table.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn send(&mut self, message: Message) {
        let writer = self.stdin.as_mut().expect("stdin must still be open");
        write_message(writer, &message)
            .unwrap_or_else(|error| panic!("writing to hapx failed: {error}"));
    }

    pub fn stdout_bytes(&self) -> usize {
        self.stdout_bytes.load(Ordering::Relaxed)
    }

    pub fn stdout_end(&self) -> Option<StdoutEnd> {
        self.stdout_end
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn expect_clean_framing(&self) {
        if let Some(StdoutEnd::Framing(error)) = self.stdout_end() {
            panic!(
                "hapx stdout carried a non-frame payload: {error}\nstdout so far:\n{}\nstderr so far:\n{}",
                self.observed.join("\n"),
                self.stderr_log.join("\n"),
            );
        }
    }

    pub fn recv_message(&mut self) -> Message {
        match self.messages.recv_timeout(MESSAGE_TIMEOUT) {
            Ok(message) => {
                self.observed.push(describe(&message));
                message
            }
            Err(error) => panic!(
                "timed out waiting for a hapx message ({error:?}; pid {})\n\
                 stdout end: {:?}\nstdout so far:\n{}\nstderr so far:\n{}",
                self.pid,
                self.stdout_end(),
                self.observed.join("\n"),
                self.stderr_log.join("\n"),
            ),
        }
    }

    /// The stderr lines observed so far, for negative assertions after a
    /// positive match consumed the line.
    pub fn stderr(&self) -> String {
        self.stderr_log.join("\n")
    }

    pub fn expect_stderr_contains(&mut self, needle: &str) {
        let deadline = Instant::now() + MESSAGE_TIMEOUT;
        loop {
            let text = self.stderr_log.join("\n");
            if text.contains(needle) {
                return;
            }
            match self
                .stderr_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(line) => self.stderr_log.push(line),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!(
                        "timed out waiting for stderr containing {needle:?}\nstderr so far:\n{text}"
                    )
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!(
                    "hapx stderr closed without a line containing {needle:?}\nstderr so far:\n{text}"
                ),
            }
        }
    }

    /// Drain every stderr line the child has written so far.
    ///
    /// Used where a test must assert **absence** (the `off` sampler writes no
    /// memory line at all), which `expect_stderr_contains` cannot express.
    pub fn stderr_text(&mut self) -> String {
        while let Ok(line) = self.stderr_rx.try_recv() {
            self.stderr_log.push(line);
        }
        self.stderr_log.join("\n")
    }

    pub fn initialize(&mut self, params: Value) -> Response {
        self.send(Message::Request(Request::new(
            RequestId::from(1),
            "initialize".to_owned(),
            params,
        )));
        self.expect_response(1)
    }

    pub fn expect_response(&mut self, id: i32) -> Response {
        let expected = RequestId::from(id);
        loop {
            match self.recv_message() {
                Message::Response(response) if response.id == expected => return response,
                _ => {}
            }
        }
    }

    /// Every response for `ids`, in arrival order.
    ///
    /// A test that sends several requests before reading (the concurrency pin)
    /// must not call [`expect_response`](Self::expect_response) per id: that
    /// discards the other in-flight response while it waits.
    pub fn collect_responses(&mut self, ids: &[i32]) -> Vec<Response> {
        let wanted: Vec<RequestId> = ids.iter().map(|id| RequestId::from(*id)).collect();
        let mut collected = Vec::with_capacity(ids.len());
        while collected.len() < ids.len() {
            if let Message::Response(response) = self.recv_message()
                && wanted.contains(&response.id)
            {
                collected.push(response);
            }
        }
        collected
    }

    /// The next notification matching `predicate`, discarding the frames a live
    /// session interleaves with it.
    ///
    /// A session answers, logs and registers capabilities in an order a test
    /// must not assume, so the waits that are about *a* notification select it
    /// rather than requiring it to be next.
    pub fn expect_notification_matching(
        &mut self,
        what: &str,
        predicate: impl Fn(&Notification) -> bool,
    ) -> Notification {
        let deadline = Instant::now() + MESSAGE_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.messages.recv_timeout(remaining) {
                Ok(message) => {
                    self.observed.push(describe(&message));
                    if let Message::Notification(notification) = message
                        && predicate(&notification)
                    {
                        return notification;
                    }
                }
                Err(error) => panic!(
                    "timed out waiting for {what} ({error:?}; pid {})\n\
                     stdout end: {:?}\nstdout so far:\n{}\nstderr so far:\n{}",
                    self.pid,
                    self.stdout_end(),
                    self.observed.join("\n"),
                    self.stderr_log.join("\n"),
                ),
            }
        }
    }

    pub fn initialized(&mut self) {
        self.send(Message::Notification(Notification::new(
            "initialized".to_owned(),
            json!({}),
        )));
    }

    pub fn did_open(&mut self, uri: &str, text: &str) {
        self.did_open_as(uri, "ets", text);
    }

    /// The next `window/logMessage` whose text contains `needle`.
    ///
    /// Every message before it is consumed and recorded, so a session that
    /// interleaves a log line with other traffic still yields it — and a line
    /// that never arrives fails with the whole observed stream. Since issue
    ///  the only log line a handshake produces is a *detached* session's
    /// degrade notice; the full resolution report goes to `--verbose` stderr
    /// ([`expect_stderr_contains`]).
    pub fn expect_log_message_containing(&mut self, needle: &str) -> String {
        loop {
            if let Message::Notification(notification) = self.recv_message()
                && notification.method == "window/logMessage"
            {
                let message = notification
                    .params
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if message.contains(needle) {
                    return message.to_owned();
                }
            }
        }
    }

    /// Open a document under an explicit `languageId`, which is how the same
    /// server sees `.ets` sources and JSON/JSON5 configuration documents.
    pub fn did_open_as(&mut self, uri: &str, language_id: &str, text: &str) {
        self.send(Message::Notification(Notification::new(
            "textDocument/didOpen".to_owned(),
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": 1,
                    "text": text,
                }
            }),
        )));
    }

    /// Close one open document, releasing its overlay from the session.
    pub fn did_close(&mut self, uri: &str) {
        self.send(Message::Notification(Notification::new(
            "textDocument/didClose".to_owned(),
            json!({ "textDocument": { "uri": uri } }),
        )));
    }

    pub fn shutdown_and_exit(&mut self, id: i32) {
        self.send(Message::Request(Request::new(
            RequestId::from(id),
            "shutdown".to_owned(),
            Value::Null,
        )));
        let response = self.expect_response(id);
        assert!(
            response.response_result.is_ok(),
            "shutdown must answer null"
        );
        self.send(Message::Notification(Notification::new(
            "exit".to_owned(),
            Value::Null,
        )));
        let status = self.wait_for_exit();
        assert!(
            status.success(),
            "a clean session must exit 0, got {status}"
        );
        self.expect_clean_framing();
    }

    /// Close stdin, then wait for the child to leave within [`EXIT_BOUND`].
    pub fn wait_for_exit(&mut self) -> ExitStatus {
        self.stdin.take();
        match self.exit_rx.recv_timeout(EXIT_BOUND) {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => panic!("waiting for hapx failed: {error}"),
            Err(mpsc::RecvTimeoutError::Timeout) => panic!(
                "hapx did not exit within {EXIT_BOUND:?} (pid {})\nstderr so far:\n{}",
                self.pid,
                self.stderr_log.join("\n"),
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("hapx exit reporter vanished (pid {})", self.pid)
            }
        }
    }
}

impl Drop for NativeProcess {
    fn drop(&mut self) {
        let _ = self.stdin.take();
        #[cfg(unix)]
        unsafe {
            let _ = libc::kill(self.pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

/// Spawn `hapx serve lsp ...` with hermetic data/cache/state directories.
///
/// `state_dir` is exported as `HAPX_STATE_DIR`, which is where the debug-build
/// protocol trace writes: a test must never leave a trace in the user's real
/// hapx log directory.
pub fn start_hapx(
    cwd: &Path,
    data_dir: &Path,
    cache_dir: &Path,
    state_dir: &Path,
    extra_args: &[&str],
    project_paths: &[&Path],
) -> NativeProcess {
    start_hapx_with_toolchain(
        cwd,
        data_dir,
        cache_dir,
        state_dir,
        "api-6.0-ide-1.0",
        extra_args,
        project_paths,
    )
}

/// Spawn `hapx serve lsp ...` against an *existing* data directory and a named
/// registered toolchain, which is what the opt-in real-installation tests need.
pub fn start_hapx_with_toolchain(
    cwd: &Path,
    data_dir: &Path,
    cache_dir: &Path,
    state_dir: &Path,
    toolchain: &str,
    extra_args: &[&str],
    project_paths: &[&Path],
) -> NativeProcess {
    start_hapx_selecting(
        cwd,
        data_dir,
        cache_dir,
        state_dir,
        SpawnEnvironment {
            toolchain: Some(toolchain),
            home: None,
        },
        extra_args,
        project_paths,
    )
}

/// Spawn a session whose toolchain selection is left to the *project* (the
/// `.hapx/config.toml` layers), which is how two projects select two SDKs.
pub fn start_hapx_with_project_selection(
    cwd: &Path,
    data_dir: &Path,
    cache_dir: &Path,
    state_dir: &Path,
    extra_args: &[&str],
    project_paths: &[&Path],
) -> NativeProcess {
    start_hapx_selecting(
        cwd,
        data_dir,
        cache_dir,
        state_dir,
        SpawnEnvironment {
            toolchain: None,
            home: None,
        },
        extra_args,
        project_paths,
    )
}

/// The registration name [`write_controlled_missing_registration`] creates.
pub const CONTROLLED_MISSING_TOOLCHAIN: &str = "api-0.0-ide-0.0";

/// Register a toolchain whose installation has no SDK, for the missing-SDK
/// path. Because the store is non-empty, automatic discovery does not scan the
/// host's `$HOME/Applications`, `/Applications` (macOS), or Program Files
/// (Windows); selecting this registration reports a missing SDK.
pub fn write_controlled_missing_registration(data_dir: &Path) {
    let ide = data_dir
        .join("toolchains")
        .join(CONTROLLED_MISSING_TOOLCHAIN)
        .join("ide");
    std::fs::create_dir_all(ide).expect("the controlled toolchain registration");
}

/// Spawn a session fully isolated from the developer's home: `HOME`,
/// `HAPX_HOME` and `USERPROFILE` are `home`, `HAPX_DATA_DIR` is below
/// `data_dir`, and no toolchain is requested. Automatic discovery is disabled
/// for this process, so an empty store stays empty instead of scanning the
/// host's applications directories, and the session is SDK-free.
pub fn start_hapx_in_home(
    home: &Path,
    cwd: &Path,
    data_dir: &Path,
    cache_dir: &Path,
    state_dir: &Path,
    extra_args: &[&str],
    project_paths: &[&Path],
) -> NativeProcess {
    start_hapx_selecting(
        cwd,
        data_dir,
        cache_dir,
        state_dir,
        SpawnEnvironment {
            toolchain: None,
            home: Some(home),
        },
        extra_args,
        project_paths,
    )
}

/// The two process-environment choices a hermetic test session makes.
struct SpawnEnvironment<'a> {
    toolchain: Option<&'a str>,
    home: Option<&'a Path>,
}

fn start_hapx_selecting(
    cwd: &Path,
    data_dir: &Path,
    cache_dir: &Path,
    state_dir: &Path,
    environment: SpawnEnvironment<'_>,
    extra_args: &[&str],
    project_paths: &[&Path],
) -> NativeProcess {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
    command.arg("serve").arg("lsp");
    for argument in extra_args {
        // The trace options exist only in debug builds: `serve.rs` compiles
        // them out under `debug_assertions`, so a release binary refuses
        // `--no-lsp-trace` with a clap exit 2 before stdio starts.
        // A test that passes the flag means "serve without writing a trace",
        // which a release build already does, so the flag is kept for the
        // profile that defines the option instead of failing the spawn.
        if *argument == "--no-lsp-trace" && !cfg!(debug_assertions) {
            continue;
        }
        command.arg(argument);
    }
    for path in project_paths {
        command.arg("--project-path").arg(path);
    }
    command
        .current_dir(cwd)
        .env("HAPX_DATA_DIR", data_dir)
        .env("HAPX_CACHE_DIR", cache_dir)
        .env("HAPX_STATE_DIR", state_dir)
        .env_remove("HAPX_HOME")
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_RUNTIME_DIR");
    if let Some(home) = environment.home {
        command
            .env("HOME", home)
            .env("HAPX_HOME", home)
            .env("USERPROFILE", home)
            .env("HAPX_TEST_DISABLE_TOOLCHAIN_DISCOVERY", "1")
            .env_remove("HAPX_DEVECO_ROOT")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XDG_STATE_HOME");
    }
    match environment.toolchain {
        Some(toolchain) => {
            command.env("HAPX_TOOLCHAIN", toolchain);
        }
        None => {
            command.env_remove("HAPX_TOOLCHAIN");
        }
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("failed to spawn hapx");
    let pid = child.id();
    let stdin = child.stdin.take().expect("stdin was piped");
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");

    let (tx, messages) = mpsc::channel();
    let stdout_bytes = Arc::new(AtomicUsize::new(0));
    let stdout_end = Arc::new(Mutex::new(None));
    let counting = CountingReader {
        inner: stdout,
        bytes: Arc::clone(&stdout_bytes),
    };
    let end_slot = Arc::clone(&stdout_end);
    thread::Builder::new()
        .name("hapx-native-stdout".to_owned())
        .spawn(move || {
            let mut reader = BufReader::new(counting);
            loop {
                match read_message(&mut reader) {
                    Ok(Some(message)) => {
                        if tx.send(message).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {
                        *end_slot.lock().unwrap() = Some(StdoutEnd::Eof);
                        break;
                    }
                    Err(error) => {
                        *end_slot.lock().unwrap() = Some(StdoutEnd::Framing(error.to_string()));
                        break;
                    }
                }
            }
        })
        .expect("failed to spawn the stdout reader");

    let (stderr_tx, stderr_rx) = mpsc::channel();
    thread::Builder::new()
        .name("hapx-native-stderr".to_owned())
        .spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if stderr_tx.send(line).is_err() {
                    break;
                }
            }
        })
        .expect("failed to spawn the stderr reader");

    let child = Arc::new(Mutex::new(child));
    let (exit_tx, exit_rx) = mpsc::channel();
    let reaper_child = Arc::clone(&child);
    thread::Builder::new()
        .name("hapx-native-reaper".to_owned())
        .spawn(move || {
            let result = match reaper_child.lock() {
                Ok(mut child) => child.wait(),
                Err(_) => Err(io::Error::other("child handle poisoned")),
            };
            let _ = exit_tx.send(result);
        })
        .expect("failed to spawn the reaper");

    NativeProcess {
        pid,
        stdin: Some(BufWriter::new(stdin)),
        messages,
        stdout_bytes,
        stdout_end,
        stderr_rx,
        exit_rx,
        observed: Vec::new(),
        stderr_log: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Fixtures on disk
// ---------------------------------------------------------------------------

/// A hermetic workspace: one HarmonyOS project, one SDK-only toolchain, and
/// isolated data/cache directories.
pub struct NativeWorkspace {
    pub _tempdir: tempfile::TempDir,
    pub parent: PathBuf,
    pub project: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    /// The hermetic `HAPX_STATE_DIR`: the debug-build trace writes below it.
    pub state_dir: PathBuf,
}

impl NativeWorkspace {
    pub fn new() -> Self {
        let tempdir = tempfile::tempdir().unwrap();
        let parent = tempdir.path().canonicalize().unwrap();
        let data_dir = parent.join("data");
        let cache_dir = parent.join("cache");
        let project = parent.join("app");
        let state_dir = parent.join("state");
        write_toolchain(&data_dir);
        write_project(&project);
        Self {
            _tempdir: tempdir,
            parent,
            project,
            data_dir,
            cache_dir,
            state_dir,
        }
    }

    /// A workspace whose hermetic environment is rooted at `parent` (the
    /// caller's tempdir) and has no project written yet.
    pub fn sdk_root(&self) -> PathBuf {
        self.data_dir
            .join("toolchains/api-6.0-ide-1.0/ide/sdk/default")
    }

    pub fn server_config(&self) -> ServerConfig {
        ServerConfig::new(
            self.project.canonicalize().unwrap(),
            self.sdk_root(),
            self.cache_dir.join("direct"),
        )
    }

    pub fn file_uri(&self) -> String {
        // `Url::from_file_path` percent-encodes the path; a tempdir below a
        // volume with a space in its name otherwise yields a URI the LSP
        // types reject as invalid.
        url::Url::from_file_path(
            self.project
                .canonicalize()
                .unwrap()
                .join("entry/src/main/ets/pages/Index.ets"),
        )
        .expect("the project path is absolute")
        .to_string()
    }
}

impl Default for NativeWorkspace {
    fn default() -> Self {
        NativeWorkspace::new()
    }
}

/// A toolchain with an SDK identity file but no Node and no ace-server entry,
/// so only the native backend can possibly start.
pub fn write_toolchain(data_dir: &Path) {
    write_toolchain_named(data_dir, "api-6.0-ide-1.0");
}

/// [`write_toolchain`] under an explicit toolchain name, for a session that
/// selects one toolchain per project through `.hapx/config.toml`.
pub fn write_toolchain_named(data_dir: &Path, name: &str) {
    let sdk = data_dir
        .join("toolchains")
        .join(name)
        .join("ide/sdk/default");
    std::fs::create_dir_all(&sdk).unwrap();
    std::fs::write(
        sdk.join("sdk-pkg.json"),
        r#"{ "data": { "version": "6.0", "apiVersion": "6.0", "platformVersion": "6.0.0" } }"#,
    )
    .unwrap();
}

/// A minimal HarmonyOS project the native server can discover and preload.
pub fn write_project(root: &Path) {
    let source = root.join("entry/src/main/ets/pages");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(
        root.join("build-profile.json5"),
        "{ modules: [{ name: 'entry', srcPath: './entry' }] }",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("AppScope")).unwrap();
    std::fs::write(
        root.join("AppScope/app.json5"),
        "{ app: { bundleName: 'com.example.preview' } }",
    )
    .unwrap();
    std::fs::write(
        source.join("Index.ets"),
        "function greet(name: string): string {\n  return `hello ${name}`;\n}\n",
    )
    .unwrap();
}

// ---------------------------------------------------------------------------
// Generic protocol helpers
// ---------------------------------------------------------------------------

/// The file URI of `relative` below `root`.
pub fn uri_in(root: &Path, relative: &str) -> String {
    let path = root.join(relative);
    let path = path
        .canonicalize()
        .map(arkts_lsp::text::normalize_path_spelling)
        .unwrap_or_else(|_| arkts_lsp::text::normalize_path_spelling(path));
    url::Url::from_file_path(&path)
        .unwrap_or_else(|()| panic!("{} is not an absolute path", path.display()))
        .to_string()
}

/// The exact text a location range covers, so a definition is asserted to land
/// on the declaration name rather than merely in the right file.
pub fn text_at(source: &str, range: lsp_types::Range) -> String {
    let start = arkts_lsp_test_support::coords::offset_at(source, range.start);
    let end = arkts_lsp_test_support::coords::offset_at(source, range.end);
    source[start..end].to_owned()
}

/// One request/response round trip.
pub fn request(process: &mut NativeProcess, id: i32, method: &str, params: Value) -> Value {
    process.send(Message::Request(Request::new(
        RequestId::from(id),
        method.to_owned(),
        params,
    )));
    match process.expect_response(id).response_result {
        Ok(result) => result,
        Err(error) => panic!("{method} failed: {} {}", error.code, error.message),
    }
}

/// A full pull report's items for `uri`.
pub fn pull_diagnostics(process: &mut NativeProcess, id: i32, uri: &str) -> Vec<Value> {
    let report = request(
        process,
        id,
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": uri } }),
    );
    assert_eq!(
        report["kind"],
        json!("full"),
        "the first pull of a config document is a full report: {report}"
    );
    report["items"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("a full report carries items: {report}"))
}

/// The items of a completion answer in either the list or the array shape.
pub fn completion_items(result: &Value) -> (Vec<Value>, bool) {
    if let Some(items) = result.as_array() {
        return (items.clone(), false);
    }
    (
        result
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| panic!("a completion list carries items: {result}")),
        result
            .get("isIncomplete")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    )
}

/// The labels of completion items.
pub fn labels(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| item.get("label").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// The markdown of a hover answer.
pub fn hover_markdown(result: &Value) -> String {
    let hover: lsp_types::Hover = serde_json::from_value(result.clone()).unwrap_or_else(|error| {
        panic!("a hover result is expected, got {error}: {result}");
    });
    match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        lsp_types::HoverContents::Scalar(lsp_types::MarkedString::String(text)) => text,
        lsp_types::HoverContents::Scalar(lsp_types::MarkedString::LanguageString(code)) => {
            code.value
        }
        lsp_types::HoverContents::Array(items) => items
            .into_iter()
            .map(|item| match item {
                lsp_types::MarkedString::String(text) => text,
                lsp_types::MarkedString::LanguageString(code) => code.value,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// The status of one `didChange` overlay.
pub fn did_change(process: &mut NativeProcess, uri: &str, version: i32, text: &str) {
    process.send(Message::Notification(Notification::new(
        "textDocument/didChange".to_owned(),
        json!({
            "textDocument": { "uri": uri, "version": version },
            "contentChanges": [{ "text": text }],
        }),
    )));
}
