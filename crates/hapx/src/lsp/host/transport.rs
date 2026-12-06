// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The listener and stream half of the `lsp-host` transport.
//!
//! Both transports carry the same bytes: standard LSP `Content-Length` frames,
//! read through the shared bounded reader in
//! [`arkts_lsp::server::read_message`] and written through
//! `lsp_server::Message::write`. There is no private handshake prefix, no HTTP
//! and no JSONL variant; the first message on every connection is `initialize`.
//!
//! Windows uses one named-pipe instance per connection because the endpoint is
//! a name, not a file: [`PipeListener`] keeps a small backlog of pending
//! `ConnectNamedPipe` calls, hands each connected instance to a [`PipeStream`],
//! and creates its replacement before the accept loop asks again. The server
//! side is overlapped so the accept poll and each read timeout are real; a
//! connected pipe is always read with blocking calls, because Win32 has no
//! per-connection non-blocking mode and the session reads with timeouts instead.
//! The framing above it is the same code every other transport uses.

use std::{
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
};

use anyhow::{Context as _, Result, bail};

use super::endpoint::Endpoint;

#[cfg(unix)]
use std::os::unix::{
    fs::PermissionsExt as _,
    net::{UnixListener, UnixStream},
};

#[cfg(windows)]
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND,
        ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED, ERROR_PIPE_CONNECTED,
        ERROR_PIPE_NOT_CONNECTED, ERROR_SEM_TIMEOUT, GENERIC_READ, GENERIC_WRITE, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
            PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
        },
        Threading::{
            CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
        },
    },
};

/// A bound listener for one endpoint.
pub(crate) enum HostListener {
    #[cfg(unix)]
    Unix(UnixListener),
    #[cfg(windows)]
    Pipe(PipeListener),
    Tcp(TcpListener),
}

/// One accepted connection.
pub(crate) enum HostStream {
    #[cfg(unix)]
    Unix(UnixStream),
    #[cfg(windows)]
    Pipe(PipeStream),
    Tcp(TcpStream),
}

impl HostListener {
    /// Bind `endpoint`.
    ///
    /// A failure is returned to the caller: the host never retries another port
    /// or endpoint, because a shared service that silently moves is one clients
    /// cannot discover.
    pub(crate) fn bind(endpoint: &Endpoint) -> Result<Self> {
        match endpoint {
            Endpoint::Unix(path) => {
                #[cfg(unix)]
                {
                    let listener = UnixListener::bind(path).with_context(|| {
                        format!("cannot bind the IPC endpoint {}", path.display())
                    })?;
                    // The bind creates the socket with the process umask; tighten
                    // it before accepting anything.
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                        .with_context(|| {
                            format!("cannot restrict the IPC socket {}", path.display())
                        })?;
                    Ok(Self::Unix(listener))
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    bail!("Unix socket listeners are not implemented on this platform")
                }
            }
            Endpoint::Pipe(name) => {
                #[cfg(windows)]
                {
                    Ok(Self::Pipe(PipeListener::bind(name)?))
                }
                #[cfg(not(windows))]
                {
                    bail!(
                        "named-pipe endpoints are only available on Windows; use a `unix:` endpoint ({name})"
                    )
                }
            }
            Endpoint::Tcp(address) => {
                let listener = TcpListener::bind(address).with_context(|| {
                    format!(
                        "cannot bind the TCP endpoint {address}; the port is already in use or not permitted (the host never selects another port)"
                    )
                })?;
                Ok(Self::Tcp(listener))
            }
        }
    }

    /// The endpoint actually bound. A TCP `:0` request resolves to the
    /// ephemeral port here, which is what the discovery record publishes.
    pub(crate) fn local_endpoint(&self) -> Result<Endpoint> {
        match self {
            #[cfg(unix)]
            Self::Unix(listener) => {
                let path = listener
                    .local_addr()
                    .context("cannot inspect the bound IPC endpoint")?;
                Ok(Endpoint::Unix(
                    path.as_pathname()
                        .map(std::path::Path::to_path_buf)
                        .context("the bound IPC endpoint has no filesystem path")?,
                ))
            }
            #[cfg(windows)]
            Self::Pipe(listener) => Ok(Endpoint::Pipe(listener.name().to_owned())),
            Self::Tcp(listener) => {
                let address = listener
                    .local_addr()
                    .context("cannot inspect the bound TCP endpoint")?;
                Ok(Endpoint::Tcp(address))
            }
        }
    }

    pub(crate) fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(listener) => listener.set_nonblocking(nonblocking),
            #[cfg(windows)]
            Self::Pipe(listener) => {
                listener.set_nonblocking(nonblocking);
                Ok(())
            }
            Self::Tcp(listener) => listener.set_nonblocking(nonblocking),
        }
    }

    pub(crate) fn accept(&self) -> io::Result<HostStream> {
        match self {
            #[cfg(unix)]
            Self::Unix(listener) => listener
                .accept()
                .map(|(stream, _)| HostStream::Unix(stream)),
            #[cfg(windows)]
            Self::Pipe(listener) => listener.accept(),
            Self::Tcp(listener) => listener.accept().map(|(stream, _)| HostStream::Tcp(stream)),
        }
    }
}

impl HostStream {
    /// Connect to a host endpoint: the client half of the same transport.
    ///
    /// `hapx serve lsp --shared` and any future `hapx code` reuse use this, so a
    /// client cannot invent a second naming or framing rule. A failed connect
    /// is returned as-is: unlike the listener, a client has nothing to retry
    /// and must not guess another endpoint.
    pub(crate) fn connect(endpoint: &Endpoint) -> io::Result<Self> {
        match endpoint {
            Endpoint::Unix(path) => {
                #[cfg(unix)]
                {
                    UnixStream::connect(path).map(Self::Unix)
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Unix socket endpoints are not available on this platform",
                    ))
                }
            }
            Endpoint::Pipe(name) => {
                #[cfg(windows)]
                {
                    PipeStream::connect(name).map(Self::Pipe)
                }
                #[cfg(not(windows))]
                {
                    let _ = name;
                    Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "named-pipe endpoints are only available on Windows",
                    ))
                }
            }
            Endpoint::Tcp(address) => TcpStream::connect(address).map(Self::Tcp),
        }
    }

    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.try_clone().map(Self::Unix),
            // A pipe handle is already shared by the registry and the session
            // through one `Arc`; duplicating the OS handle would make a
            // cancellation race between two overlapped readers possible.
            #[cfg(windows)]
            Self::Pipe(stream) => Ok(Self::Pipe(stream.clone())),
            Self::Tcp(stream) => stream.try_clone().map(Self::Tcp),
        }
    }

    /// Stop both directions. Readers and writers blocked on this stream wake
    /// with `Ok(0)` or an I/O error, which is how a shutdown reaches a session
    /// thread that is otherwise waiting on a client.
    pub(crate) fn shutdown(&self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.shutdown(std::net::Shutdown::Both),
            #[cfg(windows)]
            Self::Pipe(stream) => {
                stream.shutdown();
                Ok(())
            }
            Self::Tcp(stream) => stream.shutdown(std::net::Shutdown::Both),
        }
    }

    /// Accepted sockets may inherit the listener's non-blocking flag (BSD
    /// targets do), which would turn the first session read into `EAGAIN`.
    /// Every connection is a blocking LSP stream.
    pub(crate) fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.set_nonblocking(nonblocking),
            // A pipe connection is always driven by the session's blocking
            // reads; the timeout is the only non-blocking knob it needs.
            #[cfg(windows)]
            Self::Pipe(_) => Ok(()),
            Self::Tcp(stream) => stream.set_nonblocking(nonblocking),
        }
    }

    pub(crate) fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.set_read_timeout(timeout),
            #[cfg(windows)]
            Self::Pipe(stream) => {
                stream.set_read_timeout(timeout);
                Ok(())
            }
            Self::Tcp(stream) => stream.set_read_timeout(timeout),
        }
    }

    pub(crate) fn peer(&self) -> Option<String> {
        match self {
            #[cfg(unix)]
            Self::Unix(_) => None,
            // A named-pipe instance has no address a client would recognize.
            #[cfg(windows)]
            Self::Pipe(_) => None,
            Self::Tcp(stream) => stream.peer_addr().ok().map(|address| address.to_string()),
        }
    }
}

impl Read for HostStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.read(buffer),
            #[cfg(windows)]
            Self::Pipe(stream) => stream.read(buffer),
            Self::Tcp(stream) => stream.read(buffer),
        }
    }
}

impl Write for HostStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.write(buffer),
            #[cfg(windows)]
            Self::Pipe(stream) => stream.write(buffer),
            Self::Tcp(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.flush(),
            #[cfg(windows)]
            Self::Pipe(stream) => stream.flush(),
            Self::Tcp(stream) => stream.flush(),
        }
    }
}

impl Read for &HostStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            HostStream::Unix(stream) => (&*stream).read(buffer),
            #[cfg(windows)]
            HostStream::Pipe(stream) => stream.read(buffer),
            HostStream::Tcp(stream) => (&*stream).read(buffer),
        }
    }
}

impl Write for &HostStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            HostStream::Unix(stream) => (&*stream).write(buffer),
            #[cfg(windows)]
            HostStream::Pipe(stream) => stream.write(buffer),
            HostStream::Tcp(stream) => (&*stream).write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            HostStream::Unix(stream) => (&*stream).flush(),
            #[cfg(windows)]
            HostStream::Pipe(stream) => stream.flush(),
            HostStream::Tcp(stream) => (&*stream).flush(),
        }
    }
}

#[cfg(windows)]
impl Read for PipeStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        PipeStream::read(self, buffer)
    }
}

#[cfg(windows)]
impl Write for PipeStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        PipeStream::write(self, buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        PipeStream::flush(self)
    }
}

#[cfg(windows)]
/// One named-pipe listener with a small backlog of pending connections.
///
/// Windows has no `accept` call for a pipe name: each instance is a separate
/// `CreateNamedPipeW`, and a client's `CreateFile` succeeds only while an
/// unconnected instance exists. Keeping [`PIPE_BACKLOG`] pending instances
/// makes a burst of clients connect without retrying, while one thread remains
/// enough to accept them.
///
/// The listener is driven by one accept thread: `accept` may wait while holding
/// its state lock, so no second thread may call `accept` or drop the listener
/// concurrently. `nonblocking` is atomic only so the `HostListener` contract's
/// `set_nonblocking` cannot deadlock against a blocking wait; a change made
/// while `accept` is waiting applies to its next call.
pub(crate) struct PipeListener {
    name: String,
    nonblocking: AtomicBool,
    state: Mutex<PipeListenerState>,
}

#[cfg(windows)]
struct PipeListenerState {
    pending: Vec<PendingPipe>,
    created: bool,
}

#[cfg(windows)]
impl PipeListener {
    fn bind(name: &str) -> Result<Self> {
        let listener = Self {
            name: name.to_owned(),
            nonblocking: AtomicBool::new(false),
            state: Mutex::new(PipeListenerState {
                pending: Vec::with_capacity(PIPE_BACKLOG),
                created: false,
            }),
        };
        listener.fill().map_err(|error| {
            if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
                && probe_pipe(name).unwrap_or(false)
            {
                anyhow::anyhow!(
                    "named-pipe endpoint {name} is already accepting connections; stop the process using it (the host never switches endpoints)"
                )
            } else {
                anyhow::Error::new(error)
                    .context(format!("cannot create the named-pipe endpoint {name}"))
            }
        })?;
        Ok(listener)
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn set_nonblocking(&self, nonblocking: bool) {
        self.nonblocking.store(nonblocking, Ordering::SeqCst);
    }

    fn fill(&self) -> io::Result<()> {
        let mut state = self.state.lock().expect("lsp-host pipe listener state");
        self.fill_locked(&mut state)
    }

    fn fill_locked(&self, state: &mut PipeListenerState) -> io::Result<()> {
        while state.pending.len() < PIPE_BACKLOG {
            let pending = PendingPipe::create(&self.name, !state.created)?;
            state.created = true;
            state.pending.push(pending);
        }
        Ok(())
    }

    fn accept(&self) -> io::Result<HostStream> {
        let timeout = if self.nonblocking.load(Ordering::SeqCst) {
            0
        } else {
            INFINITE
        };
        let mut state = self.state.lock().expect("lsp-host pipe listener state");
        loop {
            // Refill before every wait: a dead instance removed below and a
            // refused replacement must not leave the listener with no pending
            // pipe at all.
            self.fill_locked(&mut state)?;
            if let Some(index) = state.pending.iter().position(|pending| pending.ready) {
                match self.take(&mut state, index)? {
                    Some(stream) => {
                        let _ = self.fill_locked(&mut state);
                        return Ok(HostStream::Pipe(stream));
                    }
                    None => continue,
                }
            }
            let events: Vec<HANDLE> = state
                .pending
                .iter()
                .map(|pending| raw_handle(pending.event))
                .collect();
            let result =
                unsafe { WaitForMultipleObjects(events.len() as u32, events.as_ptr(), 0, timeout) };
            if result == WAIT_TIMEOUT {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            if result == WAIT_FAILED {
                return Err(io::Error::last_os_error());
            }
            let index = result.wrapping_sub(WAIT_OBJECT_0) as usize;
            if index >= state.pending.len() {
                return Err(io::Error::other(format!(
                    "unexpected named-pipe wait result {result} for {}",
                    self.name
                )));
            }
            match self.take(&mut state, index)? {
                Some(stream) => {
                    // The accepted connection is already usable; a refused
                    // replacement is reported by the next `accept`, not by
                    // dropping this connection.
                    let _ = self.fill_locked(&mut state);
                    return Ok(HostStream::Pipe(stream));
                }
                None => continue,
            }
        }
    }

    /// Consume one pending instance; `None` means the instance died before it
    /// became a connection and has been closed so the loop can refill it.
    fn take(&self, state: &mut PipeListenerState, index: usize) -> io::Result<Option<PipeStream>> {
        let pending = state.pending.remove(index);
        pending.finish()
    }
}

#[cfg(windows)]
impl Drop for PipeListener {
    fn drop(&mut self) {
        if let Ok(state) = self.state.get_mut() {
            for pending in state.pending.drain(..) {
                pending.close();
            }
        }
    }
}

#[cfg(windows)]
/// One `CreateNamedPipeW` instance waiting for a client.
struct PendingPipe {
    handle: usize,
    event: usize,
    overlapped: Box<OVERLAPPED>,
    /// `ConnectNamedPipe` succeeded or reported `ERROR_PIPE_CONNECTED` before
    /// the overlapped wait started, so the event has no I/O to complete.
    ready: bool,
    /// A `ConnectNamedPipe` operation is in flight, so closing this instance
    /// must cancel it and drain its completion before freeing `overlapped`.
    pending: bool,
}

// SAFETY: `OVERLAPPED` holds a raw pointer field, but this instance is only
// touched while the listener's mutex is held, and the handle values are kernel
// objects that are valid from any thread.
#[cfg(windows)]
unsafe impl Send for PendingPipe {}

#[cfg(windows)]
impl PendingPipe {
    fn create(name: &str, first: bool) -> io::Result<Self> {
        let name = wide(name);
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            // Proves this process created the name: if another server owns it,
            // `CreateNamedPipeW` fails instead of adding a second endpoint.
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let handle = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                PIPE_IO_BUFFER,
                PIPE_IO_BUFFER,
                0,
                std::ptr::null(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            let error = io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            return Err(error);
        }
        let mut pending = Self {
            handle: handle as usize,
            event: event as usize,
            overlapped: Box::new(OVERLAPPED {
                hEvent: event,
                ..OVERLAPPED::default()
            }),
            ready: false,
            pending: false,
        };
        let connected = unsafe { ConnectNamedPipe(handle, &mut *pending.overlapped) };
        if connected != 0 {
            pending.ready = true;
            unsafe { SetEvent(event) };
            return Ok(pending);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_IO_PENDING) => {
                pending.pending = true;
                Ok(pending)
            }
            // The client connected between `CreateNamedPipeW` and
            // `ConnectNamedPipe`, or connected and already closed. The second
            // case returns `ERROR_NO_DATA`; like mio, treat it as a connected
            // but dead instance, not as a listener failure: the session sees
            // EOF on its first read and the host keeps serving.
            Some(ERROR_PIPE_CONNECTED) | Some(ERROR_NO_DATA) => {
                pending.ready = true;
                unsafe { SetEvent(event) };
                Ok(pending)
            }
            _ => {
                pending.close();
                Err(error)
            }
        }
    }

    /// Complete a pending connect. `None` means the instance was abandoned
    /// before it became a connection; it has been closed and is safe to refill.
    fn finish(mut self) -> io::Result<Option<PipeStream>> {
        if !self.ready {
            let mut transferred = 0u32;
            let completed = unsafe {
                GetOverlappedResult(
                    raw_handle(self.handle),
                    &*self.overlapped,
                    &mut transferred,
                    0,
                )
            };
            self.pending = false;
            if completed == 0 {
                // One client closing before the connect completed must not stop
                // the shared listener; drop this instance and let `accept`
                // replace it.
                self.close();
                return Ok(None);
            }
        }
        let handle = self.handle;
        unsafe { CloseHandle(raw_handle(self.event)) };
        Ok(Some(PipeStream::new(handle)?))
    }

    fn close(self) {
        let handle = raw_handle(self.handle);
        unsafe {
            if self.pending {
                CancelIoEx(handle, std::ptr::null());
                let mut transferred = 0u32;
                // Wait for the canceled connect to complete before freeing the
                // `OVERLAPPED` it still points at.
                let _ = GetOverlappedResult(handle, &*self.overlapped, &mut transferred, 1);
            }
            CloseHandle(handle);
            CloseHandle(raw_handle(self.event));
        }
    }
}

#[cfg(windows)]
#[derive(Clone)]
/// One connected named-pipe instance.
///
/// Cloning shares the handle and the two per-direction overlapped states on
/// purpose: the accept loop's registry and the session thread must cancel and
/// observe the same I/O objects, and a duplicated handle would give
/// cancellation two identities. Reads and writes use separate events because a
/// blocking read must never hold the write direction behind the same lock.
pub(crate) struct PipeStream {
    inner: Arc<PipeStreamInner>,
}

#[cfg(windows)]
struct PipeStreamInner {
    handle: usize,
    read_io: Mutex<PipeIo>,
    write_io: Mutex<PipeIo>,
    cancelled: AtomicBool,
    read_timeout: Mutex<Option<Duration>>,
}

#[cfg(windows)]
struct PipeIo {
    event: usize,
    overlapped: Box<OVERLAPPED>,
}

// SAFETY: the `OVERLAPPED` pointer is only used while this value's mutex is
// held, and a `PipeIo` is owned by exactly one connection.
#[cfg(windows)]
unsafe impl Send for PipeIo {}

#[cfg(windows)]
impl PipeIo {
    fn new() -> io::Result<Self> {
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            event: event as usize,
            overlapped: Box::new(OVERLAPPED::default()),
        })
    }

    fn prepare(&mut self) {
        unsafe { ResetEvent(raw_handle(self.event)) };
        *self.overlapped = OVERLAPPED {
            hEvent: raw_handle(self.event),
            ..OVERLAPPED::default()
        };
    }

    /// Wait for the operation started with this `OVERLAPPED`; on timeout,
    /// cancel it and drain the completion before the buffer is reused.
    fn wait(&mut self, handle: HANDLE, timeout: Option<Duration>) -> io::Result<usize> {
        let millis = timeout
            .map(|timeout| timeout.as_millis().min(INFINITE as u128) as u32)
            .unwrap_or(INFINITE);
        match unsafe { WaitForSingleObject(raw_handle(self.event), millis) } {
            WAIT_OBJECT_0 => {
                let mut transferred = 0u32;
                let completed =
                    unsafe { GetOverlappedResult(handle, &*self.overlapped, &mut transferred, 0) };
                if completed == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(transferred as usize)
            }
            WAIT_TIMEOUT => {
                unsafe { CancelIoEx(handle, &*self.overlapped) };
                let mut transferred = 0u32;
                let _ =
                    unsafe { GetOverlappedResult(handle, &*self.overlapped, &mut transferred, 1) };
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the named-pipe read exceeded the lsp-host shutdown timeout",
                ))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }
}

#[cfg(windows)]
impl Drop for PipeIo {
    fn drop(&mut self) {
        unsafe { CloseHandle(raw_handle(self.event)) };
    }
}

#[cfg(windows)]
impl PipeStream {
    /// Open the client end of an existing pipe instance.
    ///
    /// The handle is opened overlapped because [`Self::read`]/[`Self::write`]
    /// complete through the same `OVERLAPPED` object the server side uses; a
    /// synchronous handle would reject those calls. `CreateFileW` fails with
    /// `ERROR_FILE_NOT_FOUND` when no host owns the name and with
    /// `ERROR_PIPE_BUSY` when every instance is connected; both are reported as
    /// connection failures rather than retried.
    fn connect(name: &str) -> io::Result<Self> {
        let name = wide(name);
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Self::new(handle as usize)
    }

    fn new(handle: usize) -> io::Result<Self> {
        let read_io = PipeIo::new().inspect_err(|_| unsafe {
            CloseHandle(raw_handle(handle));
        })?;
        let write_io = PipeIo::new().inspect_err(|_| unsafe {
            CloseHandle(raw_handle(handle));
        })?;
        Ok(Self {
            inner: Arc::new(PipeStreamInner {
                handle,
                read_io: Mutex::new(read_io),
                write_io: Mutex::new(write_io),
                cancelled: AtomicBool::new(false),
                read_timeout: Mutex::new(None),
            }),
        })
    }

    fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.inner.cancelled.load(Ordering::SeqCst) {
            return Ok(0);
        }
        let mut io = self
            .inner
            .read_io
            .lock()
            .expect("lsp-host pipe read I/O lock");
        io.prepare();
        let handle = raw_handle(self.inner.handle);
        let mut transferred = 0u32;
        let completed = unsafe {
            ReadFile(
                handle,
                buffer.as_mut_ptr(),
                buffer.len().min(u32::MAX as usize) as u32,
                &mut transferred,
                &mut *io.overlapped,
            )
        };
        if completed != 0 {
            return Ok(transferred as usize);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return pipe_read_result(error);
        }
        // A stop may have raced the read: cancel this operation rather than
        // waiting forever for a client that is already being disconnected.
        if self.inner.cancelled.load(Ordering::SeqCst) {
            unsafe { CancelIoEx(handle, &*io.overlapped) };
        }
        let timeout = *self
            .inner
            .read_timeout
            .lock()
            .expect("lsp-host pipe read timeout");
        io.wait(handle, timeout).or_else(pipe_read_result)
    }

    fn write(&self, buffer: &[u8]) -> io::Result<usize> {
        if self.inner.cancelled.load(Ordering::SeqCst) {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        if buffer.is_empty() {
            return Ok(0);
        }
        let mut io = self
            .inner
            .write_io
            .lock()
            .expect("lsp-host pipe write I/O lock");
        io.prepare();
        let handle = raw_handle(self.inner.handle);
        let mut transferred = 0u32;
        let completed = unsafe {
            WriteFile(
                handle,
                buffer.as_ptr(),
                buffer.len().min(u32::MAX as usize) as u32,
                &mut transferred,
                &mut *io.overlapped,
            )
        };
        if completed != 0 {
            return Ok(transferred as usize);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return pipe_write_result(error);
        }
        if self.inner.cancelled.load(Ordering::SeqCst) {
            unsafe { CancelIoEx(handle, &*io.overlapped) };
        }
        io.wait(handle, None).or_else(pipe_write_result)
    }

    fn flush(&self) -> io::Result<()> {
        // `WriteFile` on a pipe is unbuffered; there is nothing to flush.
        Ok(())
    }

    fn shutdown(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        unsafe { CancelIoEx(raw_handle(self.inner.handle), std::ptr::null()) };
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) {
        *self
            .inner
            .read_timeout
            .lock()
            .expect("lsp-host pipe read timeout") = timeout;
    }
}

#[cfg(windows)]
impl Drop for PipeStreamInner {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        unsafe {
            CancelIoEx(raw_handle(self.handle), std::ptr::null());
            CloseHandle(raw_handle(self.handle));
        }
    }
}

#[cfg(windows)]
/// Whether a live server currently owns this pipe name.
///
/// `WaitNamedPipeW` with a zero timeout distinguishes an absent name from one
/// whose instances are all busy without opening a connection.
pub(crate) fn probe_pipe(name: &str) -> io::Result<bool> {
    let name = wide(name);
    let available = unsafe { WaitNamedPipeW(name.as_ptr(), 0) };
    if available != 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_FILE_NOT_FOUND) => Ok(false),
        Some(ERROR_SEM_TIMEOUT) => Ok(true),
        _ => Err(error),
    }
}

#[cfg(windows)]
fn pipe_read_result(error: io::Error) -> io::Result<usize> {
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_BROKEN_PIPE)
        | Some(ERROR_PIPE_NOT_CONNECTED)
        | Some(ERROR_NO_DATA)
        | Some(ERROR_OPERATION_ABORTED) => Ok(0),
        _ => Err(error),
    }
}

#[cfg(windows)]
fn pipe_write_result(error: io::Error) -> io::Result<usize> {
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_BROKEN_PIPE)
        | Some(ERROR_PIPE_NOT_CONNECTED)
        | Some(ERROR_NO_DATA)
        | Some(ERROR_OPERATION_ABORTED) => Err(io::Error::new(io::ErrorKind::BrokenPipe, error)),
        _ => Err(error),
    }
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn raw_handle(value: usize) -> HANDLE {
    value as HANDLE
}

#[cfg(windows)]
const PIPE_IO_BUFFER: u32 = 64 * 1024;

#[cfg(windows)]
const PIPE_BACKLOG: usize = 4;

#[cfg(windows)]
const INFINITE: u32 = u32::MAX;

#[cfg(all(test, windows))]
mod tests {
    use std::{
        io::{Read as _, Write as _},
        thread,
        time::Duration,
    };

    use super::*;

    fn free_name(label: &str) -> String {
        format!(
            r"\\.\pipe\hapx-lsp-host-unit-{}-{label}",
            std::process::id()
        )
    }

    /// The first-instance flag is what prevents a foreign server from sharing
    /// the endpoint in the window after the liveness probe. This bypasses
    /// `prepare_ipc_endpoint` on purpose: the probe is not what is under test.
    #[test]
    fn a_foreign_first_instance_blocks_the_listener_and_the_name_is_reusable() {
        let name = free_name("first");
        let wide_name = wide(&name);
        let foreign = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                PIPE_IO_BUFFER,
                PIPE_IO_BUFFER,
                0,
                std::ptr::null(),
            )
        };
        assert_ne!(foreign, INVALID_HANDLE_VALUE, "the foreign instance exists");
        assert!(
            probe_pipe(&name).expect("the foreign instance is probeable"),
            "the liveness probe sees the foreign instance"
        );

        let error = PipeListener::bind(&name)
            .err()
            .expect("the foreign server owns the name");
        assert!(error.to_string().contains("already accepting"), "{error}");

        unsafe { CloseHandle(foreign) };
        let listener = PipeListener::bind(&name).expect("the released name binds again");
        assert_eq!(listener.name(), name);
        drop(listener);
    }

    #[test]
    fn a_blocked_pipe_read_does_not_block_writes_on_the_same_stream() {
        let name = free_name("duplex");
        let listener = PipeListener::bind(&name).expect("listener binds");
        listener.set_nonblocking(true);
        let mut client = PipeStream::connect(&name).expect("client connects");
        let server = loop {
            match listener.accept() {
                Ok(HostStream::Pipe(stream)) => break stream,
                Ok(_) => unreachable!("this listener only accepts pipes"),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("listener accept failed: {error}"),
            }
        };

        let mut server_reader = server.clone();
        let (reader_started_tx, reader_started_rx) = std::sync::mpsc::channel();
        let (read_tx, read_rx) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            let _ = reader_started_tx.send(());
            let mut buffer = [0u8; 4];
            let result = server_reader.read_exact(&mut buffer).map(|()| buffer);
            let _ = read_tx.send(result);
        });
        reader_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server reader starts");
        thread::sleep(Duration::from_millis(100));

        let mut server_writer = server.clone();
        let (write_tx, write_rx) = std::sync::mpsc::channel();
        let writer = thread::spawn(move || {
            let _ = write_tx.send(server_writer.write_all(b"pong"));
        });
        write_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("a blocked read must not block the write direction")
            .expect("server writes");

        let mut response = [0u8; 4];
        client
            .read_exact(&mut response)
            .expect("client reads the write made during the blocked read");
        assert_eq!(&response, b"pong");
        client.write_all(b"ping").expect("client writes");
        let received = read_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server read completes")
            .expect("server reads");
        assert_eq!(&received, b"ping");

        writer.join().expect("writer thread joins");
        reader.join().expect("reader thread joins");
    }
}
