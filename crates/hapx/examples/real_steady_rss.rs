//! Steady-state RSS of a **real** HarmonyOS project.
//!
//!  acceptance clause names a ~700 MB steady resident set, which the
//! hermetic corpus cannot reproduce: it saturates at ~260 MB because the parse
//! cache is capped at `DEFAULT_PARSE_CACHE_BYTES`. This harness measures the
//! scenario the number came from — **the real `hapx serve lsp --experimental`
//! process, a real project, the real DevEco SDK** — over ≥100 edit/jump/close
//! rounds.
//!
//! ```text
//! cargo build -p hapx --release
//! cargo run -p hapx --release --example real_steady_rss -- \
//!     --binary target/release/hapx \
//!     --deveco "$HAPX_DEVECO_ROOT" \
//!     --project /path/to/a/harmonyos/project \
//!     --rounds 100 --label real-project
//! ```
//!
//! # What it measures, and with what
//!
//! * **RSS** is read from the *server child* with the same call the host uses on
//!   itself — `proc_pidinfo(PROC_PIDTASKINFO).pti_resident_size` — applied to the
//!   child pid from this harness. It is therefore the whole `hapx serve lsp`
//!   process (host side included), not a library-only figure. On a non-macOS
//!   host the fallback is `ps -o rss=`, which reports the same resident-set
//!   number.
//! * **max RSS** is the largest reading over the whole run — the cold start, the
//!   warm pull (sampled every 5 ms while its answer is outstanding), the round
//!   series and the settlement after the last round; **steady RSS** is the
//!   median of the last ten rounds, compared with the median of the first ten.
//!   They are reported separately and never subtracted from each other, and the
//!   settled reading (`phase=settled`) is the one the server's own
//!   `process.rss_bytes` agrees with.
//! * **The decomposition** is the server's own `arkts/runtimeStats` document at
//!   `level=deep`, read after the last round: each block (parse cache, semantic
//!   cache, published text, backing, persistent index, process) is the owning
//!   module's own gauge, not an estimate made here.
//!
//! # The environment it builds
//!
//! A real SDK is only reachable through a registered toolchain, so the harness
//! links the given DevEco `Contents` directory into a **temporary** data
//! directory with the product's own `hapx toolchain link` (a directory symlink;
//! the installation is never modified), and points `HAPX_DATA_DIR`,
//! `HAPX_CACHE_DIR` and `HAPX_STATE_DIR` at that scratch directory. The
//! temporary directory is removed when the run ends, so no cache or toolchain
//! link is left behind. The project is read-only for this harness: edits travel
//! as `textDocument/didChange` and are never written to disk.
//!
//! `--with-completion` adds a `textDocument/completion` per round (the
//! whole-project candidate list a real editor asks for while typing);
//! `--persistent-index` and `--backing-cache-bytes` are passed through to the
//! session; `--max-files`/`--max-dirs` raise the load ceiling a larger corpus
//! needs.
//!
//! # Exit status
//!
//! `0` is a completed run, `2` is every failure: a usage or setup error, a
//! session that would not start, or a steady state that grew more than
//! [`GROWTH_PERMILLE`] above its first rounds (the growth bound is the *shape*
//! check asks for — "no continuous growth after 100 rounds"). Every
//! byte count is printed, never asserted as a budget, and there is no separate
//! exit code for growth: an unusable argument and a leaking session are both
//! "this run is not evidence".

use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use lsp_server::{Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};

/// The growth allowance: steady state may be up to 5% above the first rounds.
const GROWTH_PERMILLE: i64 = 50;

/// How long one expected frame is waited for. A whole-project pull on a real
/// project is bounded work, not an unbounded wait, so a hung session fails the
/// run instead of blocking it.
const FRAME_WAIT: Duration = Duration::from_secs(600);

/// The request id `arkts/runtimeStats` uses; scenario ids stay below it.
const STATS_ID: i32 = 1_000_000;

struct Options {
    binary: PathBuf,
    deveco: PathBuf,
    project: PathBuf,
    rounds: usize,
    label: String,
    scratch: Option<PathBuf>,
    stats_out: Option<PathBuf>,
    persistent_index: bool,
    backing_cache_bytes: Option<u64>,
    max_files: Option<usize>,
    max_dirs: Option<usize>,
    with_completion: bool,
    target: Option<PathBuf>,
}

fn parse_options() -> Result<Options, String> {
    let mut options = Options {
        binary: PathBuf::from("hapx"),
        deveco: PathBuf::new(),
        project: PathBuf::new(),
        rounds: 100,
        label: "real".to_owned(),
        scratch: None,
        stats_out: None,
        persistent_index: false,
        backing_cache_bytes: None,
        max_files: None,
        max_dirs: None,
        with_completion: false,
        target: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .ok_or_else(|| format!("missing value for {name}"))
        };
        match argument.as_str() {
            "--binary" => options.binary = PathBuf::from(value("--binary")?),
            "--deveco" => options.deveco = PathBuf::from(value("--deveco")?),
            "--project" => options.project = PathBuf::from(value("--project")?),
            "--rounds" => {
                options.rounds = value("--rounds")?
                    .parse()
                    .map_err(|_| "invalid --rounds".to_owned())?;
            }
            "--label" => options.label = value("--label")?,
            "--scratch" => options.scratch = Some(PathBuf::from(value("--scratch")?)),
            "--stats-out" => options.stats_out = Some(PathBuf::from(value("--stats-out")?)),
            "--persistent-index" => options.persistent_index = true,
            "--backing-cache-bytes" => {
                options.backing_cache_bytes = Some(
                    value("--backing-cache-bytes")?
                        .parse()
                        .map_err(|_| "invalid --backing-cache-bytes".to_owned())?,
                );
            }
            "--max-files" => {
                options.max_files = Some(
                    value("--max-files")?
                        .parse()
                        .map_err(|_| "invalid --max-files".to_owned())?,
                );
            }
            "--max-dirs" => {
                options.max_dirs = Some(
                    value("--max-dirs")?
                        .parse()
                        .map_err(|_| "invalid --max-dirs".to_owned())?,
                );
            }
            "--with-completion" => options.with_completion = true,
            "--target" => options.target = Some(PathBuf::from(value("--target")?)),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if options.deveco.as_os_str().is_empty() || options.project.as_os_str().is_empty() {
        return Err("--deveco and --project are required".to_owned());
    }
    if options.rounds < 2 {
        return Err("--rounds needs at least 2 so first and last medians exist".to_owned());
    }
    Ok(options)
}

/// This process's own reading of another process's resident set.
///
/// `proc_pidinfo(PROC_PIDTASKINFO)` is the call `crates/hapx/src/lsp/process_memory.rs`
/// makes for the server's own `process.rss_bytes`; this applies the same call to
/// the child pid, so the harness's number and the server's number are one
/// quantity read through one API.
#[cfg(target_os = "macos")]
fn rss_of(pid: u32) -> Option<u64> {
    use std::mem::MaybeUninit;
    use std::os::raw::c_void;

    let mut info = MaybeUninit::<libc::proc_taskinfo>::uninit();
    // SAFETY: `info` is writable storage of exactly the size passed to
    // `proc_pidinfo`, the call only writes that buffer, and its return value is
    // checked against the same size before the buffer is assumed initialized.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::c_int::try_from(pid).unwrap_or(libc::c_int::MAX),
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast::<c_void>(),
            libc::c_int::try_from(std::mem::size_of::<libc::proc_taskinfo>())
                .unwrap_or(libc::c_int::MAX),
        )
    };
    let expected = libc::c_int::try_from(std::mem::size_of::<libc::proc_taskinfo>())
        .unwrap_or(libc::c_int::MAX);
    if written != expected {
        return None;
    }
    // SAFETY: the comparison above proved the call wrote the whole struct.
    Some(unsafe { info.assume_init() }.pti_resident_size)
}

/// The same resident-set number reached without the Mach call: `ps` reports
/// kilobytes and reads the kernel's resident size, exactly as on macOS.
#[cfg(not(target_os = "macos"))]
fn rss_of(pid: u32) -> Option<u64> {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let kilobytes: u64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .ok()?;
    Some(kilobytes * 1024)
}

/// A live `hapx serve lsp --experimental` child plus its frame channel.
struct Server {
    child: Child,
    stdin: ChildStdin,
    frames: Receiver<Message>,
    stderr: std::thread::JoinHandle<String>,
    pid: u32,
}

impl Server {
    fn start(
        options: &Options,
        data_dir: &Path,
        cache_dir: &Path,
        state_dir: &Path,
    ) -> Result<Server, String> {
        let mut command = Command::new(&options.binary);
        command
            .arg("serve")
            .arg("lsp")
            .arg("--experimental")
            .arg("--project-path")
            .arg(&options.project);
        if options.persistent_index {
            command.arg("--persistent-index");
        }
        if let Some(bytes) = options.backing_cache_bytes {
            command.arg("--backing-cache-bytes").arg(bytes.to_string());
        }
        if let Some(files) = options.max_files {
            command.arg("--max-files").arg(files.to_string());
        }
        if let Some(dirs) = options.max_dirs {
            command.arg("--max-dirs").arg(dirs.to_string());
        }
        command
            .current_dir(&options.project)
            .env("HAPX_DATA_DIR", data_dir)
            .env("HAPX_CACHE_DIR", cache_dir)
            .env("HAPX_STATE_DIR", state_dir)
            .env_remove("HAPX_TOOLCHAIN")
            .env_remove("HAPX_HOME")
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_RUNTIME_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| format!("the hapx binary did not start: {error}"))?;
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "the child's stdin pipe is missing".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "the child's stdout pipe is missing".to_owned())?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| "the child's stderr pipe is missing".to_owned())?;
        let (sender, frames) = channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(message)) = Message::read(&mut reader) {
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            let mut reader = BufReader::new(stderr_pipe);
            let _ = std::io::Read::read_to_string(&mut reader, &mut text);
            text
        });
        Ok(Server {
            child,
            stdin,
            frames,
            stderr,
            pid,
        })
    }

    fn send(&mut self, message: &Message) -> Result<(), String> {
        message
            .write(&mut self.stdin)
            .map_err(|error| format!("writing a frame failed: {error}"))?;
        self.stdin
            .flush()
            .map_err(|error| format!("flushing a frame failed: {error}"))
    }

    fn notify<P: serde::Serialize>(&mut self, method: &str, params: P) -> Result<(), String> {
        let value = serde_json::to_value(params)
            .map_err(|error| format!("serializing {method} failed: {error}"))?;
        self.send(&Message::Notification(Notification::new(
            method.to_owned(),
            value,
        )))
    }

    /// Send one request and return its result, ignoring notifications and any
    /// server-initiated request (this harness advertises no capability that
    /// makes the server ask for anything).
    fn request<P: serde::Serialize>(
        &mut self,
        id: i32,
        method: &str,
        params: P,
    ) -> Result<Value, String> {
        let value = serde_json::to_value(params)
            .map_err(|error| format!("serializing {method} failed: {error}"))?;
        self.send(&Message::Request(Request::new(
            RequestId::from(id),
            method.to_owned(),
            value,
        )))?;
        self.await_response(id)
    }

    fn await_response(&mut self, id: i32) -> Result<Value, String> {
        let mut unused = 0;
        self.await_response_peak(id, &mut unused)
    }

    /// [`await_response`](Self::await_response) sampling the child's resident
    /// set while the answer is outstanding, so the **peak** an editor pays for a
    /// whole-project pull is recorded instead of being missed between round
    /// samples. The wait itself is a channel receive with a short timeout — the
    /// sampler is the harness's own, not a shell loop.
    fn request_peak<P: serde::Serialize>(
        &mut self,
        id: i32,
        method: &str,
        params: P,
        peak: &mut u64,
    ) -> Result<Value, String> {
        let value = serde_json::to_value(params)
            .map_err(|error| format!("serializing {method} failed: {error}"))?;
        self.send(&Message::Request(Request::new(
            RequestId::from(id),
            method.to_owned(),
            value,
        )))?;
        self.await_response_peak(id, peak)
    }

    fn await_response_peak(&mut self, id: i32, peak: &mut u64) -> Result<Value, String> {
        let deadline = Instant::now() + FRAME_WAIT;
        loop {
            let message = match self.frames.recv_timeout(Duration::from_millis(5)) {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(rss) = rss_of(self.pid) {
                        *peak = (*peak).max(rss);
                    }
                    if Instant::now() > deadline {
                        return Err(format!("no answer to request {id} within {FRAME_WAIT:?}"));
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "the server closed the connection before answering {id}"
                    ));
                }
            };
            match message {
                Message::Response(Response {
                    id: answered,
                    response_result,
                }) => {
                    if answered != RequestId::from(id) {
                        continue;
                    }
                    return response_result
                        .map_err(|error| format!("request {id} failed: {error:?}"));
                }
                Message::Notification(_) | Message::Request(_) => {}
            }
        }
    }

    /// Drain frames received so far without blocking.
    fn drain(&mut self) {
        while self.frames.try_recv().is_ok() {}
    }

    fn finish(mut self) -> String {
        let _ = self.send(&Message::Request(Request::new(
            RequestId::from(STATS_ID + 1),
            "shutdown".to_owned(),
            Value::Null,
        )));
        let _ = self.await_response(STATS_ID + 1);
        let _ = self.send(&Message::Notification(Notification::new(
            "exit".to_owned(),
            Value::Null,
        )));
        let _ = self.child.wait();
        self.stderr.join().unwrap_or_default()
    }
}

/// Link the real DevEco `Contents` directory into a temporary hapx data
/// directory with the product's own command, so the session resolves the real
/// SDK without touching the developer's installation.
fn link_toolchain(binary: &Path, deveco: &Path, data_dir: &Path) -> Result<(), String> {
    let output = Command::new(binary)
        .arg("toolchain")
        .arg("link")
        .arg(deveco)
        .env("HAPX_DATA_DIR", data_dir)
        .env_remove("HAPX_TOOLCHAIN")
        .env_remove("HAPX_HOME")
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .output()
        .map_err(|error| format!("`hapx toolchain link` did not run: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "`hapx toolchain link {}` failed ({}): {}",
            deveco.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    println!(
        "phase=toolchain {}",
        String::from_utf8_lossy(&output.stdout).trim()
    );
    Ok(())
}

fn median(values: &[u64]) -> u64 {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

/// Every source file the project would publish: `.ets`, `.ts` and `.d.ts`,
/// skipping the build output directories a real project carries.
fn count_sources(root: &Path) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name == "build" || name == "node_modules" || name.starts_with('.') {
                    continue;
                }
                stack.push(path);
            } else if kind.is_file() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.ends_with(".ets") || name.ends_with(".ts") {
                    files += 1;
                    bytes += entry.metadata().map(|meta| meta.len()).unwrap_or(0);
                }
            }
        }
    }
    (files, bytes)
}

/// The position a jump request uses: the first import's module specifier, which
/// is the one identifier a real editor jumps from most often. Falls back to the
/// document start when the file imports nothing.
fn jump_position(text: &str) -> (u32, u32) {
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("import ") {
            continue;
        }
        let mut utf16 = 0u32;
        for value in line.chars() {
            utf16 += value.len_utf16() as u32;
            if value == '\'' || value == '"' {
                // The offset just past the quote is the specifier's first
                // character, which is what a definition request asks about.
                return (index as u32, utf16);
            }
        }
    }
    (0, 0)
}

/// One field of the `arkts/runtimeStats` document, or `None` when the field is
/// `unavailable` (which is never a zero).
fn stat(document: &Value, section: &str, field: &str) -> Option<u64> {
    document.get(section)?.get(field)?.get("value")?.as_u64()
}

fn report_stats(label: &str, document: &Value) {
    let blocks = [
        ("parse_cache", "entries"),
        ("parse_cache", "accounted_bytes"),
        ("parse_cache", "evictions"),
        ("semantic_cache", "entries"),
        ("semantic_cache", "accounted_bytes"),
        ("semantic_cache", "pinned_parse_bytes"),
        ("vfs", "published_files"),
        ("vfs", "published_file_text_bytes"),
        ("vfs", "open_document_text_bytes"),
        ("vfs", "known_files"),
        ("vfs", "uri_bytes"),
        ("backing", "owned_files"),
        ("backing", "owned_bytes"),
        ("backing", "mapped_files"),
        ("backing", "mapped_bytes"),
        ("index", "enabled"),
        ("index", "files"),
        ("index", "mapped_bytes"),
        ("index", "resident_bytes"),
        ("index", "shard_bytes"),
        ("analysis", "workspace_index_builds"),
        ("process", "rss_bytes"),
        ("process", "heap_in_use_bytes"),
        ("process", "heap_tracked_live_bytes"),
        ("process", "heap_tracked_peak_bytes"),
    ];
    for (section, field) in blocks {
        match stat(document, section, field) {
            Some(value) => println!("stats {label} {section}.{field}={value}"),
            None => println!("stats {label} {section}.{field}=unavailable"),
        }
    }
    if let Some(value) = document.pointer("/analysis/workspace_index/retained_bytes/value") {
        println!("stats {label} analysis.workspace_index.retained_bytes={value}");
    }
    if let Some(classes) = document
        .pointer("/lifecycle/classes")
        .and_then(Value::as_array)
    {
        for class in classes {
            let name = class
                .get("class")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let instances = class
                .pointer("/instances_live/value")
                .and_then(Value::as_u64);
            let entries = class
                .pointer("/logical_entries/value")
                .and_then(Value::as_u64);
            println!(
                "stats {label} lifecycle.{name}.logical_entries={entries:?} instances_live={instances:?}"
            );
        }
    }
}

fn run() -> Result<(), String> {
    let options = parse_options()?;
    let project = options.project.canonicalize().map_err(|error| {
        format!(
            "--project {} does not resolve: {error}",
            options.project.display()
        )
    })?;
    let deveco = options.deveco.canonicalize().map_err(|error| {
        format!(
            "--deveco {} does not resolve: {error}",
            options.deveco.display()
        )
    })?;
    let scratch_root = options.scratch.clone().unwrap_or_else(std::env::temp_dir);
    let scratch = tempfile::Builder::new()
        .prefix("hapx-714-")
        .tempdir_in(&scratch_root)
        .map_err(|error| format!("creating the scratch directory failed: {error}"))?;
    let data_dir = scratch.path().join("data");
    let cache_dir = scratch.path().join("cache");
    let state_dir = scratch.path().join("state");
    for directory in [&data_dir, &cache_dir, &state_dir] {
        std::fs::create_dir_all(directory)
            .map_err(|error| format!("creating {} failed: {error}", directory.display()))?;
    }
    link_toolchain(&options.binary, &deveco, &data_dir)?;

    let (files, source_bytes) = count_sources(&project);
    println!(
        "info label={} project={} project_files={files} project_source_bytes={source_bytes} rounds={} \
         persistent_index={}",
        options.label,
        project.display(),
        options.rounds,
        options.persistent_index
    );

    let project_uri = url::Url::from_file_path(&project)
        .map_err(|()| format!("--project {} is not a file path", project.display()))?
        .to_string();
    let mut server = Server::start(&options, &data_dir, &cache_dir, &state_dir)?;
    let initialize = json!({
        "processId": std::process::id(),
        "clientInfo": { "name": "hapx-real-steady-rss", "version": "1" },
        "capabilities": {
            "workspace": { "workspaceFolders": true },
            "textDocument": { "synchronization": {}, "definition": {} }
        },
        "workspaceFolders": [ { "uri": &project_uri, "name": "project" } ],
        "rootUri": &project_uri,
    });
    server.request(1, "initialize", initialize)?;
    server.notify("initialized", json!({}))?;

    // Warm the working set the way a real editor does: one whole-project
    // diagnostic pull, which is the request that makes the server preload the
    // project and lower every check target into the caches.
    let cold =
        rss_of(server.pid).ok_or_else(|| "reading the child's resident size failed".to_owned())?;
    println!("phase=cold rss_bytes={cold}");
    let started = Instant::now();
    let mut warm_peak = cold;
    let pull = server.request_peak(
        2,
        "workspace/diagnostic",
        json!({ "previousResultIds": [] }),
        &mut warm_peak,
    )?;
    println!(
        "phase=warm pull_ms={} items={} cold_rss_bytes={cold} warm_peak_rss_bytes={warm_peak}",
        started.elapsed().as_millis(),
        pull.get("items")
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    );

    let target = match options.target.clone() {
        Some(path) if path.is_absolute() => path,
        Some(path) => project.join(path),
        None => {
            first_source(&project).ok_or_else(|| "the project has no source file".to_owned())?
        }
    };
    let text = std::fs::read_to_string(&target)
        .map_err(|error| format!("reading {} failed: {error}", target.display()))?;
    let uri = url::Url::from_file_path(&target)
        .map_err(|()| format!("{} is not a file path", target.display()))?
        .to_string();
    let (line, character) = jump_position(&text);

    let mut samples: Vec<u64> = Vec::new();
    let mut edit_total = Duration::ZERO;
    for round in 0..options.rounds {
        let started = Instant::now();
        // One round is the sequence the acceptance clause names: open the
        // document, edit it, jump from it, close it. Opening and closing every
        // round is what makes a per-open leak visible in the series.
        server.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": { "uri": uri, "languageId": "arkts", "version": 1, "text": text }
            }),
        )?;
        server.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": 2 },
                "contentChanges": [ { "text": format!("{text}// steady {round}\n") } ]
            }),
        )?;
        let _ = server.request(
            10 + round as i32,
            "textDocument/definition",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character }
            }),
        )?;
        if options.with_completion {
            // A completion request is the whole-project candidate list, so it is
            // the capability that builds the workspace index a real editor
            // builds while the user types.
            let _ = server.request(
                200_000 + round as i32,
                "textDocument/completion",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line, "character": character }
                }),
            )?;
        }
        server.notify(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": uri } }),
        )?;
        server.drain();
        edit_total += started.elapsed();
        let rss = rss_of(server.pid)
            .ok_or_else(|| format!("reading the child's resident size failed at round {round}"))?;
        samples.push(rss);
        println!("round={} rss_bytes={rss}", round + 1);
    }

    let ten = 10.min(samples.len());
    let first = median(&samples[..ten]);
    let last = median(&samples[samples.len() - ten..]);
    let rounds_max = *samples.iter().max().expect("at least one sample");
    let max = rounds_max.max(warm_peak).max(cold);
    let growth = if first == 0 {
        0
    } else {
        ((last as i64 - first as i64) * 1000) / first as i64
    };
    println!(
        "phase=steady_rss label={} rounds={} first_median_bytes={first} rounds_max_rss_bytes={rounds_max} \
         steady_rss_bytes={last} growth_permille={growth} edit_total_ms={}",
        options.label,
        samples.len(),
        edit_total.as_millis()
    );

    let document = server.request(STATS_ID, "arkts/runtimeStats", json!({ "level": "deep" }))?;
    report_stats(&options.label, &document);
    if let Some(path) = &options.stats_out {
        std::fs::write(
            path,
            serde_json::to_string_pretty(&document).unwrap_or_default(),
        )
        .map_err(|error| format!("writing {} failed: {error}", path.display()))?;
        println!("phase=stats_out {}", path.display());
    }
    // The readings a session settles on: a round's sample is taken between
    // rounds, so it can precede the background work a pull or a close left
    // queued. Two more deep reads bracket that settling, and the second one is
    // the figure the report's "settled" column uses.
    let settled = rss_of(server.pid).unwrap_or(0);
    let _second = server.request(
        STATS_ID + 2,
        "arkts/runtimeStats",
        json!({ "level": "deep" }),
    )?;
    let settled_again = rss_of(server.pid).unwrap_or(0);
    let max = max.max(settled).max(settled_again);
    println!(
        "phase=settled rss_bytes={settled} rss_after_second_read={settled_again} \
         max_rss_bytes={max}"
    );
    let stderr_text = server.finish();
    let memory_lines: Vec<&str> = stderr_text
        .lines()
        .filter(|line| line.contains("hapx-lsp"))
        .take(4)
        .collect();
    for line in memory_lines {
        println!("server_stderr {line}");
    }

    if growth > GROWTH_PERMILLE {
        return Err(format!(
            "steady state grew {growth} permille over {ten} rounds ({first} -> {last} bytes)"
        ));
    }
    println!("contract status=flat growth_allowance_permille={GROWTH_PERMILLE}");
    Ok(())
}

/// The project's first `.ets` file, in a stable order, as the round target.
fn first_source(project: &Path) -> Option<PathBuf> {
    let mut found: Option<PathBuf> = None;
    let mut stack = vec![project.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name == "build" || name == "node_modules" || name.starts_with('.') {
                    continue;
                }
                stack.push(path);
            } else if path.extension().is_some_and(|extension| extension == "ets")
                && found.as_ref().is_none_or(|current| path < *current)
            {
                found = Some(path);
            }
        }
    }
    found
}

fn main() {
    match run() {
        Ok(()) => {}
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    }
}
