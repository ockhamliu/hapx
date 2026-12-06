// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Startup lock, discovery record and stale-endpoint cleanup for the shared
//! LSP host.
//!
//! The runtime directory is the user-global rendezvous: one host per user
//! runtime, one lock file, one discovery record. The lock is taken **before** a
//! stale socket may be removed, so the only process that can clean an endpoint
//! is the one that just proved no other hapx host owns this runtime. A socket
//! can still be held by a foreign process (or a crashed host that left the file
//! behind); that is why cleanup additionally probes the endpoint and checks the
//! owning uid before unlinking anything.
//!
//! Permissions are part of the contract: the runtime directory is `0700`, and
//! the lock, discovery record and Unix socket are `0600` on Unix. Only the
//! owner can connect, and a protocol trace or source path never leaks to
//! another account.

use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, bail};
use fs2::FileExt as _;
use serde::{Deserialize, Serialize};

#[cfg(unix)]
use std::os::unix::{
    fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _},
    net::UnixStream,
};

use super::endpoint::{DISCOVERY_FILE, Endpoint, LOCK_FILE};

/// The discovery record a running host leaves for its clients.
///
/// It is informational: a client that needs a custom endpoint still needs the
/// endpoint it was configured with. The record exists so a client can confirm
/// which endpoint is live, and so a later issue can converge discovery on one
/// place without inventing a private protocol.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discovery {
    pub schema: u32,
    pub endpoint: String,
    pub transport: String,
    pub pid: u32,
    pub version: String,
    /// Unix seconds at startup. No calendar formatting is involved, so the
    /// record does not depend on a time-zone or date library.
    pub started: u64,
}

impl Discovery {
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

/// Read the discovery record, if a host left one.
///
/// `Ok(None)` means the file does not exist. An unreadable or malformed record
/// is an error: the caller (the host, under its lock) may choose to overwrite
/// it, but a client must not mistake damage for "no host".
pub fn read_discovery(runtime: &Path) -> Result<Option<Discovery>> {
    read_discovery_at(&runtime.join(DISCOVERY_FILE))
}

fn read_discovery_at(path: &Path) -> Result<Option<Discovery>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("cannot read lsp-host discovery record {}", path.display())
            });
        }
    };
    let record: Discovery = serde_json::from_str(&text)
        .with_context(|| format!("cannot parse lsp-host discovery record {}", path.display()))?;
    if record.schema != super::endpoint::DISCOVERY_SCHEMA {
        bail!(
            "unsupported lsp-host discovery schema {} in {} (this build writes {})",
            record.schema,
            path.display(),
            super::endpoint::DISCOVERY_SCHEMA
        );
    }
    Ok(Some(record))
}

/// The exclusive startup lock for one user runtime.
///
/// The lock file itself is never removed: deleting a lock file lets a third
/// process open a new inode while the current owner still holds the old one,
/// which is exactly the race the lock exists to prevent.
#[derive(Debug)]
pub(crate) struct HostLock {
    file: File,
    path: PathBuf,
}

impl HostLock {
    pub(crate) fn acquire(runtime: &Path) -> Result<Self> {
        let path = runtime.join(LOCK_FILE);
        let file = open_private(&path)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Self { file, path }),
            Err(error) if is_lock_busy(&error) => bail!(
                "another hapx lsp-host already owns the user runtime {}; stop it before starting a second host ({})",
                runtime.display(),
                path.display()
            ),
            Err(error) => Err(error)
                .with_context(|| format!("cannot lock the lsp-host runtime {}", path.display())),
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// `fs2` reports a Windows lock conflict as the raw `ERROR_LOCK_VIOLATION`
/// rather than `WouldBlock`.
fn is_lock_busy(error: &std::io::Error) -> bool {
    if error.kind() == ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(windows)]
    if error.raw_os_error() == Some(33) {
        return true;
    }
    false
}

impl Drop for HostLock {
    fn drop(&mut self) {
        // Closing the file releases the advisory lock; the explicit unlock
        // makes the release happen before the `File` field is dropped and is
        // harmless if another cleanup already ran.
        let _ = self.file.unlock();
    }
}

/// The runtime directory's private mode and existence.
pub(crate) fn ensure_runtime_dir(runtime: &Path) -> Result<()> {
    if runtime.as_os_str().is_empty() || !runtime.is_absolute() {
        bail!(
            "the hapx runtime directory {} must be an absolute path; set HAPX_RUNTIME_DIR to one",
            runtime.display()
        );
    }
    fs::create_dir_all(runtime).with_context(|| {
        format!(
            "cannot create the hapx runtime directory {}",
            runtime.display()
        )
    })?;
    let metadata = fs::symlink_metadata(runtime).with_context(|| {
        format!(
            "cannot inspect the hapx runtime directory {}",
            runtime.display()
        )
    })?;
    if !metadata.is_dir() {
        bail!(
            "the hapx runtime path {} exists but is not a directory",
            runtime.display()
        );
    }
    #[cfg(unix)]
    {
        let mode = metadata.permissions().mode() & 0o777;
        if mode != 0o700 {
            fs::set_permissions(runtime, fs::Permissions::from_mode(0o700)).with_context(|| {
                format!(
                    "cannot restrict the hapx runtime directory {} to 0700",
                    runtime.display()
                )
            })?;
        }
    }
    Ok(())
}

/// A guard for the socket path this host bound, so a normal exit unlinks it.
///
/// The lock is still held while this guard runs, so no successor can have bound
/// the same path under the same runtime. The inode check closes the remaining
/// window: if a foreign process replaced the path after this host bound it, the
/// guard must not unlink the newer endpoint. `remove_file` is deliberately best
/// effort: a file already gone is the desired state, not an error.
#[derive(Debug)]
pub(crate) struct SocketPathGuard {
    path: PathBuf,
    #[cfg(unix)]
    identity: Option<(u64, u64)>,
}

impl SocketPathGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        #[cfg(unix)]
        let identity = fs::symlink_metadata(&path)
            .ok()
            .map(|metadata| (metadata.dev(), metadata.ino()));
        Self {
            path,
            #[cfg(unix)]
            identity,
        }
    }
}

impl Drop for SocketPathGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // Only the exact socket this host bound may be removed. A missing
            // identity (the bind already failed or the path vanished) and a
            // different inode both mean "not ours".
            let Some(identity) = self.identity else {
                return;
            };
            let Ok(metadata) = fs::symlink_metadata(&self.path) else {
                return;
            };
            if !metadata.file_type().is_socket() || (metadata.dev(), metadata.ino()) != identity {
                return;
            }
            if metadata.uid() != current_uid() {
                return;
            }
        }
        let _ = fs::remove_file(&self.path);
    }
}

/// Validate and, if necessary, remove a stale IPC endpoint before bind.
///
/// Order matters: the caller already holds [`HostLock`], the endpoint is probed
/// for a live listener, and only a socket owned by the current uid may be
/// unlinked. A regular file, symlink, live listener or foreign-owned socket is
/// refused rather than deleted.
///
/// This function never returns a removal guard: a caller may only unlink a path
/// it bound itself. Creating the guard here would let a failed bind remove a
/// foreign process's endpoint that appeared between the probe and the bind.
pub(crate) fn prepare_ipc_endpoint(endpoint: &Endpoint) -> Result<()> {
    match endpoint {
        Endpoint::Unix(path) => prepare_unix_endpoint(path),
        Endpoint::Pipe(name) => prepare_pipe_endpoint(name),
        Endpoint::Tcp(_) => Ok(()),
    }
}

/// A pipe name has no file to clean up: the OS removes every instance when its
/// owner closes the handle. The probe only refuses to shadow another server.
fn prepare_pipe_endpoint(name: &str) -> Result<()> {
    #[cfg(windows)]
    {
        if super::transport::probe_pipe(name)
            .with_context(|| format!("cannot verify whether named-pipe endpoint {name} is live"))?
        {
            bail!(
                "named-pipe endpoint {name} is already accepting connections; stop the process using it (the host never switches endpoints)"
            );
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        Ok(())
    }
}

fn prepare_unix_endpoint(path: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(());
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("cannot inspect the IPC endpoint {}", path.display()));
        }
    };
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        bail!(
            "refusing to use IPC endpoint {}: it is a symlink, and the host never deletes or follows one",
            path.display()
        );
    }
    #[cfg(unix)]
    if !file_type.is_socket() {
        bail!(
            "refusing to use IPC endpoint {}: the path exists but is not a socket, so it belongs to something other than lsp-host",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        match UnixStream::connect(path) {
            Ok(stream) => {
                drop(stream);
                bail!(
                    "IPC endpoint {} is already accepting connections; stop the process using it (the host never switches ports or endpoints)",
                    path.display()
                );
            }
            Err(error) if is_stale_socket_error(&error) => {
                let owner = metadata.uid();
                let current = current_uid();
                if !stale_socket_owner_matches(owner, current) {
                    bail!(
                        "stale IPC socket {} is owned by uid {owner}, not the current uid {current}; refusing to remove another user's endpoint",
                        path.display()
                    );
                }
                fs::remove_file(path).with_context(|| {
                    format!("cannot remove the stale IPC socket {}", path.display())
                })?;
                Ok(())
            }
            Err(error) if error.kind() == ErrorKind::PermissionDenied => bail!(
                "cannot probe IPC endpoint {}: permission denied; refusing to remove it",
                path.display()
            ),
            Err(error) => bail!(
                "cannot verify whether IPC endpoint {} is live: {error}; refusing to remove it",
                path.display()
            ),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        bail!(
            "cannot use IPC endpoint {} on this platform; use --transport tcp",
            path.display()
        );
    }
}

/// Only the current user may unlink a stale socket; a foreign-owned entry is
/// never treated as ours even when it is provably not listening.
#[cfg(unix)]
fn stale_socket_owner_matches(owner: u32, current: u32) -> bool {
    owner == current
}

#[cfg(unix)]
fn is_stale_socket_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::NotFound
    )
}

/// The current effective user id, used only to prove a stale socket is ours.
#[cfg(unix)]
pub(crate) fn current_uid() -> u32 {
    // `geteuid` is a pure syscall wrapper with no memory or lifetime contract;
    // the `unsafe` block is the libc call itself, and the value is an integer
    // compared with `MetadataExt::uid`.
    unsafe { libc::geteuid() }
}

/// Write the discovery record atomically with owner-only permissions.
pub(crate) fn write_discovery(runtime: &Path, record: &Discovery) -> Result<()> {
    let path = runtime.join(DISCOVERY_FILE);
    let body =
        serde_json::to_vec_pretty(record).context("cannot encode the lsp-host discovery record")?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".lsp-host-discovery-")
        .suffix(".json")
        .tempfile_in(runtime)
        .with_context(|| {
            format!(
                "cannot create a temporary discovery record in {}",
                runtime.display()
            )
        })?;
    temporary.write_all(&body)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    #[cfg(unix)]
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    // Replacing an existing record is intentional: under the startup lock it
    // can only describe a dead host. `persist` atomically replaces the target
    // (rename on Unix, MOVEFILE_REPLACE_EXISTING on Windows), so a reader never
    // observes a missing or half-written document; removing the old file first
    // would create exactly that window.
    temporary
        .persist(&path)
        .map_err(|error| error.error)
        .with_context(|| {
            format!(
                "cannot write the lsp-host discovery record {}",
                path.display()
            )
        })?;
    Ok(())
}

/// Remove this host's discovery record on exit, but never a successor's.
pub(crate) struct DiscoveryGuard {
    path: PathBuf,
    pid: u32,
    endpoint: String,
    started: u64,
}

impl DiscoveryGuard {
    pub(crate) fn new(runtime: &Path, record: &Discovery) -> Self {
        Self {
            path: runtime.join(DISCOVERY_FILE),
            pid: record.pid,
            endpoint: record.endpoint.clone(),
            started: record.started,
        }
    }
}

impl Drop for DiscoveryGuard {
    fn drop(&mut self) {
        let ours = read_discovery_at(&self.path)
            .ok()
            .flatten()
            .is_some_and(|record| {
                record.pid == self.pid
                    && record.endpoint == self.endpoint
                    && record.started == self.started
            });
        if ours {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Open or create a file only its owner can read and write.
pub(crate) fn open_private(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("cannot restrict {} to 0600", path.display()))?;
    Ok(file)
}

/// Unix milliseconds since the epoch, or 0 before the epoch (never an error:
/// the timestamp is informational and cannot block startup).
pub(crate) fn started_at_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

#[cfg(all(test, unix))]
fn short_tempdir() -> tempfile::TempDir {
    // `/tmp` keeps the AF_UNIX path under SUN_LEN on macOS; the default
    // per-user temp directory plus `runtime/lsp-host.sock` is too long.
    tempfile::Builder::new()
        .prefix("hx")
        .tempdir_in("/tmp")
        .unwrap()
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::super::endpoint::IPC_SOCKET_FILE;
    use super::*;

    fn record(endpoint: &str, pid: u32) -> Discovery {
        Discovery {
            schema: super::super::endpoint::DISCOVERY_SCHEMA,
            endpoint: endpoint.to_owned(),
            transport: "ipc".to_owned(),
            pid,
            version: "test".to_owned(),
            started: 1,
        }
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn the_runtime_directory_is_private_and_the_lock_is_exclusive() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("runtime");
        ensure_runtime_dir(&runtime).unwrap();
        #[cfg(unix)]
        assert_eq!(mode(&runtime), 0o700);

        let lock = HostLock::acquire(&runtime).unwrap();
        assert_eq!(lock.path(), runtime.join(LOCK_FILE));
        #[cfg(unix)]
        assert_eq!(mode(lock.path()), 0o600, "the lock is owner-only");
        let second = HostLock::acquire(&runtime).expect_err("second host must be refused");
        let message = second.to_string();
        assert!(message.contains("already owns"), "{message}");
        drop(lock);
        HostLock::acquire(&runtime).expect("the lock is released with the guard");
    }

    #[test]
    fn a_relative_runtime_is_refused_before_anything_is_created() {
        let error = ensure_runtime_dir(Path::new("relative/runtime")).expect_err("relative");
        assert!(error.to_string().contains("absolute"), "{error}");
    }

    #[test]
    fn the_discovery_record_round_trips_with_owner_only_permissions() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("runtime");
        ensure_runtime_dir(&runtime).unwrap();
        let written = record("unix:/tmp/lsp-host.sock", 42);
        write_discovery(&runtime, &written).unwrap();
        #[cfg(unix)]
        assert_eq!(mode(&runtime.join(DISCOVERY_FILE)), 0o600);
        assert_eq!(read_discovery(&runtime).unwrap(), Some(written.clone()));

        let guard = DiscoveryGuard::new(&runtime, &written);
        drop(guard);
        assert_eq!(read_discovery(&runtime).unwrap(), None);
    }

    #[test]
    fn a_pipe_discovery_record_round_trips_and_the_guard_removes_it() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("runtime");
        ensure_runtime_dir(&runtime).unwrap();
        let endpoint = r"pipe:\\.\pipe\hapx-lsp-host-proxy-user".to_owned();
        let written = record(&endpoint, 44);
        write_discovery(&runtime, &written).unwrap();

        let read = read_discovery(&runtime).unwrap().expect("pipe record");
        assert_eq!(read.endpoint, endpoint);
        assert_eq!(read.transport, "ipc");

        let guard = DiscoveryGuard::new(&runtime, &written);
        drop(guard);
        assert_eq!(read_discovery(&runtime).unwrap(), None);
    }

    #[test]
    fn a_discovery_guard_never_removes_a_successors_record() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("runtime");
        ensure_runtime_dir(&runtime).unwrap();
        let successor = record("unix:/tmp/lsp-host.sock", 43);
        write_discovery(&runtime, &successor).unwrap();

        let stale_guard = DiscoveryGuard::new(
            &runtime,
            &Discovery {
                pid: 42,
                ..successor.clone()
            },
        );
        drop(stale_guard);
        assert_eq!(
            read_discovery(&runtime).unwrap(),
            Some(successor),
            "the guard only removes the record its own pid wrote"
        );
    }

    #[test]
    fn a_corrupt_discovery_record_is_an_error_not_an_absent_host() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("runtime");
        ensure_runtime_dir(&runtime).unwrap();
        fs::write(runtime.join(DISCOVERY_FILE), "{not json").unwrap();
        let error = read_discovery(&runtime).expect_err("corrupt");
        assert!(error.to_string().contains("cannot parse"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_stale_socket_is_removed_and_a_live_one_is_never_touched() {
        use std::os::unix::net::UnixListener;

        let directory = short_tempdir();
        let runtime = directory.path().join("runtime");
        ensure_runtime_dir(&runtime).unwrap();
        let path = runtime.join(IPC_SOCKET_FILE);
        let endpoint = Endpoint::Unix(path.clone());

        // A dead listener leaves the socket file behind: the lock plus a failed
        // connect plus the uid check is what allows removing it.
        let listener = UnixListener::bind(&path).unwrap();
        drop(listener);
        assert!(path.exists(), "the dead socket file remains");
        prepare_ipc_endpoint(&endpoint).unwrap();
        assert!(!path.exists(), "the stale socket is removed before bind");

        // A live listener must be left exactly where it is.
        let listener = UnixListener::bind(&path).unwrap();
        let error = prepare_ipc_endpoint(&endpoint).expect_err("live endpoint");
        assert!(error.to_string().contains("already accepting"), "{error}");
        assert!(path.exists(), "a live endpoint is never unlinked");
        drop(listener);
    }

    #[cfg(unix)]
    #[test]
    fn a_regular_file_or_symlink_at_the_socket_path_is_refused() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("runtime");
        ensure_runtime_dir(&runtime).unwrap();
        let path = runtime.join(IPC_SOCKET_FILE);
        let endpoint = Endpoint::Unix(path.clone());

        fs::write(&path, b"not a socket").unwrap();
        let error = prepare_ipc_endpoint(&endpoint).expect_err("regular file");
        assert!(error.to_string().contains("not a socket"), "{error}");
        assert!(path.exists());

        fs::remove_file(&path).unwrap();
        let target = runtime.join("target");
        fs::write(&target, b"target").unwrap();
        symlink(&target, &path).unwrap();
        let error = prepare_ipc_endpoint(&endpoint).expect_err("symlink");
        assert!(error.to_string().contains("symlink"), "{error}");
        assert!(path.is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn the_socket_guard_unlinks_the_socket_on_drop() {
        use std::os::unix::net::UnixListener;

        let directory = short_tempdir();
        let runtime = directory.path().join("runtime");
        ensure_runtime_dir(&runtime).unwrap();
        let path = runtime.join(IPC_SOCKET_FILE);
        let listener = UnixListener::bind(&path).unwrap();
        let guard = SocketPathGuard::new(path.clone());
        drop(guard);
        assert!(!path.exists());
        drop(listener);
    }

    #[test]
    fn replacing_a_discovery_record_keeps_the_last_complete_document() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("runtime");
        ensure_runtime_dir(&runtime).unwrap();

        write_discovery(&runtime, &record("unix:/tmp/old.sock", 41)).unwrap();
        write_discovery(&runtime, &record("unix:/tmp/new.sock", 42)).unwrap();
        let replaced = read_discovery(&runtime).unwrap().unwrap();
        assert_eq!(replaced.pid, 42);
        assert_eq!(replaced.endpoint, "unix:/tmp/new.sock");
    }

    #[cfg(unix)]
    #[test]
    fn a_concurrent_reader_never_observes_a_missing_record_during_replacement() {
        use std::{
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
            thread,
        };

        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("runtime");
        ensure_runtime_dir(&runtime).unwrap();
        write_discovery(&runtime, &record("unix:/tmp/lsp-host.sock", 1)).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::clone(&stop);
        let reader_runtime = runtime.clone();
        let reader = thread::spawn(move || {
            let mut missing = 0usize;
            while !reader_stop.load(Ordering::Relaxed) {
                match read_discovery(&reader_runtime) {
                    Ok(Some(_)) => {}
                    Ok(None) => missing += 1,
                    Err(error) => panic!("reader saw an incomplete record: {error:#}"),
                }
            }
            missing
        });

        for pid in 2..=40 {
            write_discovery(&runtime, &record("unix:/tmp/lsp-host.sock", pid)).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        assert_eq!(
            reader.join().expect("the reader thread joins"),
            0,
            "atomic replacement must never expose a missing record"
        );
        assert_eq!(read_discovery(&runtime).unwrap().unwrap().pid, 40);
    }

    #[cfg(unix)]
    #[test]
    fn a_stale_socket_owned_by_another_user_is_never_removable() {
        assert!(stale_socket_owner_matches(501, 501));
        assert!(!stale_socket_owner_matches(501, 502));
    }
}

#[cfg(all(test, unix))]
mod late_endpoint_tests {
    use std::os::unix::net::UnixListener;

    use super::super::endpoint::IPC_SOCKET_FILE;
    use super::*;

    fn record(endpoint: &str, pid: u32) -> Discovery {
        Discovery {
            schema: super::super::endpoint::DISCOVERY_SCHEMA,
            endpoint: endpoint.to_owned(),
            transport: "ipc".to_owned(),
            pid,
            version: "test".to_owned(),
            started: 1,
        }
    }

    #[test]
    fn a_socket_guard_never_unlinks_a_replacement_endpoint() {
        let directory = short_tempdir();
        let runtime = directory.path().join("runtime");
        ensure_runtime_dir(&runtime).unwrap();
        let path = runtime.join(IPC_SOCKET_FILE);

        let first = UnixListener::bind(&path).unwrap();
        let guard = SocketPathGuard::new(path.clone());
        // A foreign process replaces the path after this host bound it. The
        // guard must identify its own inode and leave the successor alone.
        fs::remove_file(&path).unwrap();
        let second = UnixListener::bind(&path).unwrap();
        drop(guard);
        assert!(
            path.exists(),
            "the guard only unlinks the socket inode it bound"
        );
        drop(second);
        drop(first);
    }

    #[test]
    fn a_discovery_guard_does_not_remove_a_successor_started_on_the_same_pid_and_endpoint() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path().join("runtime");
        ensure_runtime_dir(&runtime).unwrap();
        let original = record("unix:/tmp/lsp-host.sock", 42);
        write_discovery(&runtime, &original).unwrap();
        let guard = DiscoveryGuard::new(&runtime, &original);

        let successor = Discovery {
            started: original.started + 1,
            ..original.clone()
        };
        write_discovery(&runtime, &successor).unwrap();
        drop(guard);
        assert_eq!(
            read_discovery(&runtime).unwrap(),
            Some(successor),
            "a newer instance with the same pid/endpoint is not this host's record"
        );
    }
}
