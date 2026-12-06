// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! One `ace-server` backend session per HarmonyOS project.
//!
//! Each session is started as `<toolchain-node> <ace-server-entry> --stdio
//! --projectPath=<root> --sdkPath=<toolchain>/sdk` with `cwd` set to the
//! project root, piped stdin/stdout, and inherited stderr. The two paths are
//! the official server's command-line contract for synthesizing its
//! `initializationOptions`. A stdout reader thread uses the shared bounded frame reader
//!  rather than
//! `lsp_server::Message::read`, which sizes a buffer from the child's declared
//! `Content-Length`; a stdin writer thread uses `lsp_server::Message::write`,
//! and a reaper reports process exit on the broker event channel.
//!
//! The in-memory [`mock`] implementation behind the same [`BackendSpawner`]
//! trait is what the broker-level tests use.

pub mod mock;

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context, Result};
use arkts_lsp::server::read_message;
use crossbeam_channel::{RecvTimeoutError, Sender, unbounded};
use lsp_server::Message;

use crate::lsp::{
    BackendSpawner, BrokerEvent, ProjectId,
    admission::{
        self, AdmissionError, AdmissionReport, MailboxReceiver, MailboxSender, QueueBudget,
    },
};

/// Everything the broker knows about one backend before starting it.
#[derive(Debug, Clone)]
pub struct BackendPlan {
    pub project: ProjectId,
    /// Canonical project root; the backend runs with this as `cwd`.
    pub root: PathBuf,
    /// Executable that runs the server (the toolchain's Node binary).
    pub program: PathBuf,
    /// Entry script passed to `program` (the ace-server `index.js`).
    pub entry: PathBuf,
    pub extra_args: Vec<OsString>,
    /// Extra environment variables, appended to the inherited environment.
    pub env: Vec<(OsString, OsString)>,
    /// Toolchain name for diagnostics.
    pub toolchain_name: String,
    /// Bounded-admission budget for this session's stdin mailbox.
    ///
    /// The broker owns the value so production and hermetic tests use the same
    /// bounded mailbox: the spawner applies the budget, it does not choose it.
    pub stdin_budget: QueueBudget,
    /// Where this session registers its admission meter.
    pub admission: Arc<AdmissionReport>,
}

/// A running backend: a queue to its stdin plus optional process handles.
#[derive(Debug)]
pub struct BackendConnection {
    /// FIFO handle for writing framed messages to the backend.
    pub stdin: BackendStdin,
    /// Process handles; `None` for in-memory mocks.
    pub process: Option<BackendProcess>,
}

/// Cloneable handle that enqueues framed messages to one backend.
///
/// The queue is bounded by the session's [`QueueBudget`]. The last clone to be
/// dropped closes the backend's stdin (the writer thread drains the queue, then
/// closes the pipe). For in-memory mocks dropping the handle merely disconnects
/// the channel.
#[derive(Clone, Debug)]
pub struct BackendStdin {
    sender: MailboxSender<Message>,
}

/// Why a message did not reach a backend's stdin.
///
/// The broker's state thread never waits on a backend mailbox, so both outcomes
/// are reported to it instead of blocking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendStdinError {
    /// The session is gone: the writer stopped and the mailbox is closed.
    Closed,
    /// The mailbox is full: the child stopped reading its stdin, so the
    /// session is unresponsive. The caller owns the termination policy.
    Overloaded,
}

impl std::fmt::Display for BackendStdinError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => formatter.write_str("backend stdin is closed"),
            Self::Overloaded => {
                formatter.write_str("backend stdin is full: the backend stopped reading its input")
            }
        }
    }
}

impl std::error::Error for BackendStdinError {}

impl BackendStdin {
    pub(crate) fn from_mailbox(sender: MailboxSender<Message>) -> Self {
        Self { sender }
    }

    /// Enqueue `message` for the backend without ever blocking the caller.
    pub fn send(&self, message: Message) -> Result<(), BackendStdinError> {
        self.sender.try_send(message).map_err(|error| match error {
            AdmissionError::Full(_) => BackendStdinError::Overloaded,
            AdmissionError::Closed(_) => BackendStdinError::Closed,
        })
    }
}

/// Process handles for a real backend child.
#[derive(Debug)]
pub struct BackendProcess {
    control: Sender<ProcessControl>,
    /// Thread owning and waiting on the child; joined during cleanup.
    reaper: JoinHandle<()>,
}

impl BackendProcess {
    /// Forcefully terminate the child. The reaper reports `BackendExited`.
    pub fn kill(&self) {
        let _ = self.control.send(ProcessControl::Kill);
    }

    pub(crate) fn join_reaper(self) {
        let Self { control, reaper } = self;
        // Dropping the final control sender also tells the manager to stop a
        // still-running child, so an accidental join without an explicit
        // `kill` cannot block forever.
        drop(control);
        let _ = reaper.join();
    }
}

#[derive(Debug)]
enum ProcessControl {
    Kill,
}

/// Production spawner: starts a real child process per plan.
#[derive(Debug, Default)]
pub struct ProcessBackendSpawner;

impl BackendSpawner for ProcessBackendSpawner {
    fn spawn(
        &self,
        plan: &BackendPlan,
        broker_tx: MailboxSender<BrokerEvent>,
    ) -> Result<BackendConnection> {
        spawn_child(plan, broker_tx)
    }
}

/// Start a real child with one reader thread, one writer thread, and one
/// reaper, then wire everything to the broker event channel.
fn spawn_child(
    plan: &BackendPlan,
    broker_tx: MailboxSender<BrokerEvent>,
) -> Result<BackendConnection> {
    let mut command = Command::new(&plan.program);
    command
        .arg(&plan.entry)
        .args(&plan.extra_args)
        .current_dir(&plan.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .envs(plan.env.iter().cloned());
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to start {}", plan.program.display()))?;
    let stdout = child
        .stdout
        .take()
        .context("backend stdout was not piped")?;
    let stdin_pipe = child.stdin.take().context("backend stdin was not piped")?;

    let project = plan.project;
    // The child's stdin is behind a bounded mailbox: the broker's state thread
    // can always enqueue or be told the child stopped reading, and the writer
    // thread here is the only consumer.
    let (writer_tx, writer_rx) = admission::backend_stdin(plan);
    let _writer = thread::Builder::new()
        .name(format!("hapx-lsp-writer-{}", project.0))
        .spawn(move || write_stdin(writer_rx, stdin_pipe))
        .context("failed to spawn the backend stdin writer")?;

    let reader_tx = broker_tx.clone();
    let _reader = thread::Builder::new()
        .name(format!("hapx-lsp-reader-{}", project.0))
        .spawn(move || {
            let mut source = std::io::BufReader::new(stdout);
            loop {
                match read_message(&mut source) {
                    Ok(Some(message)) => {
                        if reader_tx
                            .send(BrokerEvent::Backend { project, message })
                            .is_err()
                        {
                            break;
                        }
                    }
                    // EOF or malformed output. This event comes from the same
                    // reader as normal messages, preserving their order even
                    // when the process reaper wins its scheduling race.
                    _ => {
                        let _ = reader_tx.send(BrokerEvent::BackendStreamClosed { project });
                        break;
                    }
                }
            }
        })
        .context("failed to spawn the backend stdout reader")?;

    // The process manager is the sole owner of `Child`. A blocking `wait()`
    // behind a mutex would prevent the broker from acquiring that mutex to
    // kill a malformed or unresponsive backend. Polling `try_wait()` while
    // receiving control messages keeps termination portable and deadlock-free.
    let (control, control_rx) = unbounded::<ProcessControl>();
    let reaper = thread::Builder::new()
        .name(format!("hapx-lsp-reaper-{}", project.0))
        .spawn(move || {
            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Err(_) => break None,
                    Ok(None) => {}
                }
                match control_rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(ProcessControl::Kill) | Err(RecvTimeoutError::Disconnected) => {
                        let _ = child.kill();
                        break child.wait().ok();
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                }
            };
            let code = status.and_then(|status| status.code()).unwrap_or(-1);
            let _ = broker_tx.send(BrokerEvent::BackendExited { project, code });
        })
        .context("failed to spawn the backend reaper")?;

    Ok(BackendConnection {
        stdin: BackendStdin::from_mailbox(writer_tx),
        process: Some(BackendProcess { control, reaper }),
    })
}

/// Drain one backend's stdin mailbox into its pipe, in order.
///
/// The loop ends when the mailbox is closed (every [`BackendStdin`] handle was
/// dropped) or when the pipe fails. Either way dropping `writer_rx` closes the
/// mailbox, which releases any reader still waiting for room.
fn write_stdin(mailbox: MailboxReceiver<Message>, mut sink: impl std::io::Write) {
    while let Ok(message) = mailbox.recv() {
        if message.write(&mut sink).is_err() {
            break;
        }
    }
}

/// The arguments the official `standardIndex.js` needs besides its entry.
///
/// `--projectPath` and `--sdkPath` are the vendor's command-line contract for
/// synthesizing the `initializationOptions` its `initialize` handler requires
/// (`rootUri`, `lspServerWorkspacePath`, `modules`). Without them the handler
/// rejects the handshake and answers `{ "capabilities": {} }`, so a session
/// that only relays the client's standard fields advertises no language
/// features. `sdkPath` is the parent of the SDK platform directory
/// (`<toolchain>/sdk`), exactly as the vendor's own clients pass it.
pub(crate) fn dev_eco_args(project_root: &Path, sdk_platform_dir: &Path) -> Vec<OsString> {
    let sdk_path = sdk_platform_dir.parent().unwrap_or(sdk_platform_dir);
    vec![
        OsString::from("--stdio"),
        OsString::from(format!("--projectPath={}", project_root.display())),
        OsString::from(format!("--sdkPath={}", sdk_path.display())),
    ]
}

/// Locates the ace-server entry script inside a toolchain root.
///
/// The preferred location is the modern `ace-server` bundle, with two legacy
/// arkts-lsp fallbacks for older toolchains.
pub(crate) fn ace_server_entry(toolchain_root: &Path) -> Result<PathBuf> {
    [
        toolchain_root.join("plugins/openharmony/ace-server/out/standardIndex/index.js"),
        toolchain_root.join("plugins/openharmony/arkts-lsp/lib/index.js"),
        toolchain_root.join("plugins/openharmony/arkts-lsp/index.js"),
    ]
    .into_iter()
    .find(|path| path.is_file())
    .context("ArkTS language server not found in the selected toolchain")
}

#[cfg(test)]
mod tests {
    //! - `ace_server_entry` prefers the modern bundle and falls back in order;
    //! - a missing entry is reported.

    use std::fs::{create_dir_all, write};

    use super::*;

    const PREFERRED: &str = "plugins/openharmony/ace-server/out/standardIndex/index.js";
    const LEGACY_LIB: &str = "plugins/openharmony/arkts-lsp/lib/index.js";
    const LEGACY_ENTRY: &str = "plugins/openharmony/arkts-lsp/index.js";

    /// Creates `<root>/<relative>` along with its parents and returns the path.
    fn write_fixture(root: &Path, relative: &str) -> PathBuf {
        let path = root.join(relative);
        create_dir_all(path.parent().expect("fixture paths are nested")).unwrap();
        write(&path, "// fixture").unwrap();
        path
    }

    #[test]
    fn prefers_the_ace_server_bundle() {
        let directory = tempfile::tempdir().unwrap();
        write_fixture(directory.path(), LEGACY_ENTRY);
        write_fixture(directory.path(), LEGACY_LIB);
        let preferred = write_fixture(directory.path(), PREFERRED);

        let entry = ace_server_entry(directory.path()).unwrap();

        assert_eq!(entry, preferred);
    }

    #[test]
    fn falls_back_to_the_legacy_lib_entry() {
        let directory = tempfile::tempdir().unwrap();
        write_fixture(directory.path(), LEGACY_ENTRY);
        let legacy_lib = write_fixture(directory.path(), LEGACY_LIB);

        let entry = ace_server_entry(directory.path()).unwrap();

        assert_eq!(entry, legacy_lib);
    }

    #[test]
    fn falls_back_to_the_legacy_root_entry() {
        let directory = tempfile::tempdir().unwrap();
        let legacy_entry = write_fixture(directory.path(), LEGACY_ENTRY);

        let entry = ace_server_entry(directory.path()).unwrap();

        assert_eq!(entry, legacy_entry);
    }

    #[test]
    fn dev_eco_args_name_stdio_project_and_sdk_parent() {
        let arguments = dev_eco_args(Path::new("/work/app"), Path::new("/opt/ide/sdk/default"));

        assert_eq!(
            arguments,
            vec![
                OsString::from("--stdio"),
                OsString::from("--projectPath=/work/app"),
                OsString::from("--sdkPath=/opt/ide/sdk"),
            ]
        );
    }

    #[test]
    fn reports_a_missing_language_server() {
        let directory = tempfile::tempdir().unwrap();
        create_dir_all(directory.path().join("plugins/openharmony")).unwrap();

        let error = ace_server_entry(directory.path()).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("ArkTS language server not found")
        );
    }
}
