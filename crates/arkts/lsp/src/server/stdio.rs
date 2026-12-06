//! The stdio transport: a reader thread, a writer thread, and the rule that a
//! session waits for the second and never for the first.
//!
//! `lsp_server::Connection::stdio()` builds both threads and hands back an
//! `IoThreads` whose only operation is `join()`, which joins the reader *and* the
//! writer. That is the wrong shape for the end of a session: the writer finishes
//! once every sender is gone, so joining it is bounded by the output already
//! queued (and by the peer draining it), while the reader may be parked in `read`
//! on a pipe the peer keeps open and never writes to, where no join can finish. A
//! session that ends early leaves exactly that state, and joining the reader there
//! is a process that neither answers nor exits.
//!
//! So this module owns the transport, with the two threads kept apart: [`run`]
//! joins the writer on the way out and drops the reader's handle. Nothing depends
//! on the reader being joined — the session reads from the channel the reader
//! feeds — and a detached thread does not keep the process alive. The reader ends
//! on its own at the next byte from the peer (its send finds no receiver), at
//! EOF, or when the peer closes the pipe.
//!
//! **Public-API boundary (W5-F8).** [`crate::run_stdio`] is `pub`, not only
//! `main`'s entry point, and the detached reader holds the process's stdin lock
//! for its blocking `read`. An embedder that calls `run_stdio` and then reads
//! stdin itself blocks until the session's peer writes or closes the pipe. The
//! only caller here is `main`, for which the behaviour is correct and measured;
//! the stock `lsp_server` transport holds the same lock, so this is not a new
//! hazard, but it is a property an embedder must know.
//!
//! The `exit`-stops-reading rule is `lsp_server`'s. **The framing is not**:
//! [`read_message`] parses the headers itself and refuses a body past
//! [`MAX_FRAME_BYTES`] *before* reading (or allocating) it, because
//! `lsp_server::Message::read` resizes a buffer to whatever `Content-Length` the
//! peer declared. The hapx broker's client transport and its backend
//! stdout reader call the same reader, so all three peers are held to one bound.
//!
//! **Debug-build trace.** The reader records every message it hands over and the
//! writer every message it puts on the wire with its outcome, so a debug
//! session's trace covers `initialize` through `exit`. Both records are queued
//! *before* the session learns the stream ended; a release build compiles the
//! hooks out entirely (see `docs/arkts-lsp.md` §"协议转储（debug 构建）").

use std::io::{BufRead, Write};
use std::thread::JoinHandle;

use crossbeam_channel::{Receiver, TryRecvError, bounded};
use lsp_server::{Connection, Message};

#[cfg(debug_assertions)]
use crate::trace::{self, Boundary, Direction, Outcome, Tap};

/// The largest LSP message body this transport accepts, in bytes.
///
/// **Basis.** The largest legitimate frame is a
/// `textDocument/didOpen` carrying the greatest input the server accepts, 64 MiB
/// ([`MAX_INPUT_FILE_BYTES`](crate::base_db::MAX_INPUT_FILE_BYTES)); measured
/// over representative ArkTS source that frame is ~72.3 MB on the wire, and
/// 128 MiB is the next power of two above it with room for denser escaping.
/// Broad answers are far smaller (a synthetic 50,000-symbol `workspace/symbol`
/// response frames to ~13.3 MB), which puts the practical ceiling at roughly
/// 506,000 symbols: a response past it is refused as `FrameTooLarge` from the
/// declared `Content-Length` alone, before the body is read or allocated.
/// Narrow the query rather than raising this constant, which would reopen the
/// declare-then-allocate hole closed. See `docs/arkts-lsp.md`
/// §"帧长上限与超大响应".
///
/// The bound is enforced from the header: a peer declaring 512 MiB is refused
/// instead of paying for the buffer, and the reader grows its buffer only with
/// bytes it actually received.
pub const MAX_FRAME_BYTES: usize = 128 * 1024 * 1024;

/// The largest single header line accepted, in bytes.
///
/// Real headers are tens of bytes; the bound keeps a peer that never sends a
/// line ending from growing the header buffer without limit.
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;

/// The chunk a body is read in. The body buffer grows by what the peer actually
/// sent, never by what its header claimed.
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Read one framed LSP message from `reader`, refusing a body larger than
/// [`MAX_FRAME_BYTES`] from the header alone.
///
/// This is the crate's one frame reader: the native stdio transport, the hapx
/// broker's client transport and the hapx backend stdout reader call it instead
/// of [`lsp_server::Message::read`], whose implementation resizes the body
/// buffer to the peer's declaration before reading it.
///
/// `Ok(None)` is EOF before a header byte. A malformed frame — a header that
/// does not end in CRLF, a missing or non-numeric `Content-Length`, a body past
/// [`MAX_FRAME_BYTES`], or invalid JSON — is `ErrorKind::InvalidData`; an
/// incomplete body reports the underlying I/O error. Either way the stream is
/// ended and the caller must not read past it.
pub fn read_message(reader: &mut impl BufRead) -> std::io::Result<Option<Message>> {
    let Some(body) = read_body(reader)? else {
        return Ok(None);
    };
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|error| invalid_data(format!("malformed LSP payload: {error}")))
}

/// The declared body of the next frame, read within [`MAX_FRAME_BYTES`].
fn read_body(reader: &mut impl BufRead) -> std::io::Result<Option<Vec<u8>>> {
    let mut content_length: Option<usize> = None;
    let mut line = Vec::new();
    loop {
        if !read_header_line(reader, &mut line)? {
            return Ok(None);
        }
        if line.is_empty() {
            break;
        }
        let header = std::str::from_utf8(&line).map_err(|_| {
            invalid_data(format!(
                "malformed header: {:?}",
                String::from_utf8_lossy(&line)
            ))
        })?;
        let mut parts = header.splitn(2, ": ");
        let name = parts.next().expect("splitn always yields one part");
        let value = parts
            .next()
            .ok_or_else(|| invalid_data(format!("malformed header: {header:?}")))?;
        if name.eq_ignore_ascii_case("Content-Length") {
            content_length = Some(
                value
                    .parse::<usize>()
                    .map_err(|_| invalid_data(format!("malformed Content-Length: {value:?}")))?,
            );
        }
    }
    let declared = content_length.ok_or_else(|| invalid_data("no Content-Length"))?;
    // The check this module exists for: above the bound, the body is never
    // sized, never allocated, and never read.
    if declared > MAX_FRAME_BYTES {
        return Err(invalid_data(format!(
            "FrameTooLarge: Content-Length {declared} exceeds MAX_FRAME_BYTES {MAX_FRAME_BYTES}"
        )));
    }
    let mut body = Vec::new();
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    let mut remaining = declared;
    while remaining > 0 {
        let want = remaining.min(READ_CHUNK_BYTES);
        reader.read_exact(&mut chunk[..want])?;
        body.extend_from_slice(&chunk[..want]);
        remaining -= want;
    }
    Ok(Some(body))
}

/// Read one CRLF-terminated header line (line ending included) into `line`.
///
/// `Ok(false)` is EOF before the first byte of a line. A line that does not end
/// in CRLF, reaches EOF without a line ending, or is longer than
/// [`MAX_HEADER_LINE_BYTES`] is a malformed header.
fn read_header_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> std::io::Result<bool> {
    line.clear();
    loop {
        let (consumed, complete) = {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                if line.is_empty() {
                    return Ok(false);
                }
                return Err(invalid_data(format!(
                    "malformed header: {:?}",
                    String::from_utf8_lossy(line)
                )));
            }
            match available.iter().position(|&byte| byte == b'\n') {
                Some(index) => {
                    if line.len() + index + 1 > MAX_HEADER_LINE_BYTES {
                        return Err(invalid_data("header line too long"));
                    }
                    line.extend_from_slice(&available[..=index]);
                    (index + 1, true)
                }
                None => {
                    if line.len() + available.len() > MAX_HEADER_LINE_BYTES {
                        return Err(invalid_data("header line too long"));
                    }
                    line.extend_from_slice(available);
                    (available.len(), false)
                }
            }
        };
        reader.consume(consumed);
        if complete {
            break;
        }
    }
    if !line.ends_with(b"\r\n") {
        return Err(invalid_data(format!(
            "malformed header: {:?}",
            String::from_utf8_lossy(line)
        )));
    }
    line.truncate(line.len() - 2);
    Ok(true)
}

/// A protocol-level frame error, the kind `lsp_server::Message::read` reports
/// for a malformed frame.
fn invalid_data(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message.into())
}

/// [`run`] over the process's own stdin and stdout: the entry point
/// [`crate::run_stdio`] is built on.
///
/// The handles, not their locks: each is moved into its own thread, and a
/// `StdinLock`/`StdoutLock` cannot cross a thread boundary (each thread takes
/// the lock itself, exactly as `lsp_server`'s stdio transport does). This is
/// the one module of `src/server` that names `std::io`: it *is* the process
/// boundary, not a query path, and `tests/project/loader_inputs.rs`'s scan records it
/// in the same list as the checker CLI for that reason.
pub(super) fn run_stdio<S>(
    #[cfg(debug_assertions)] trace: Option<Tap>,
    session: S,
) -> anyhow::Result<()>
where
    S: FnOnce(Connection) -> anyhow::Result<()>,
{
    run(
        std::io::BufReader::new(std::io::stdin()),
        std::io::stdout(),
        #[cfg(debug_assertions)]
        trace,
        session,
    )
}

/// Run `session` over a reader/writer pair, then flush the transport and return
/// the session's own outcome.
///
/// The two threads are started before the session and stopped after it (see the
/// module docs). The returned error is the *session's* when the session failed:
/// that error is the diagnosis an operator needs, and a transport that also
/// failed is attached as context rather than reported in its place. (The stock
/// `IoThreads::join()?` before the session's result did the opposite: a broken
/// pipe could hide why the session ended.)
pub(super) fn run<R, W, S>(
    reader: R,
    writer: W,
    #[cfg(debug_assertions)] trace: Option<Tap>,
    session: S,
) -> anyhow::Result<()>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
    S: FnOnce(Connection) -> anyhow::Result<()>,
{
    let (connection, transport) = Transport::spawn(
        reader,
        writer,
        #[cfg(debug_assertions)]
        trace,
    )?;
    let session_result = session(connection);
    let transport_result = transport.finish();
    match (session_result, transport_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(transport)) => Err(transport),
        (Err(session), Ok(())) => Err(session),
        (Err(session), Err(transport)) => Err(session.context(format!(
            "the transport also failed while flushing: {transport}"
        ))),
    }
}

/// The transport's two threads and the reader's own report.
struct Transport {
    reader: JoinHandle<()>,
    writer: JoinHandle<std::io::Result<()>>,
    /// The reader's outcome, sent by the reader itself just before it exits.
    ///
    /// A channel rather than the join handle's value on purpose: it is what
    /// lets [`Transport::finish`] take the reader's error when the reader has
    /// finished **without waiting** for one that has not, which is the whole
    /// point of the split. The send is on a one-slot channel, so a reader that
    /// finishes when nobody is listening is not blocked by it.
    reader_report: Receiver<std::io::Result<()>>,
}

impl Transport {
    /// Start the reader and writer threads over `reader` and `writer`.
    fn spawn<R, W>(
        reader: R,
        writer: W,
        #[cfg(debug_assertions)] trace: Option<Tap>,
    ) -> std::io::Result<(Connection, Transport)>
    where
        R: BufRead + Send + 'static,
        W: Write + Send + 'static,
    {
        // One tap per thread: the reader records what the peer sent and the
        // writer records what the session managed to put on the wire, so a
        // send that fails is recorded as failed rather than as absent.
        #[cfg(debug_assertions)]
        let (reader_trace, writer_trace) = (trace.clone(), trace);

        // Both channels are rendezvous, as they are in `lsp_server`: a message
        // is handed over rather than queued, so a slow peer is backpressure on
        // the session instead of unbounded memory.
        let (to_server, from_reader) = bounded::<Message>(0);
        let (to_writer, from_server) = bounded::<Message>(0);
        let (report_sender, reader_report) = bounded::<std::io::Result<()>>(1);

        let reader = std::thread::Builder::new()
            .name("arkts-lsp-reader".to_string())
            .spawn(move || {
                let mut reader = reader;
                let result = loop {
                    match read_message(&mut reader) {
                        Ok(Some(message)) => {
                            let exit =
                                matches!(&message, Message::Notification(n) if n.method == "exit");
                            // Both records are queued before the message is
                            // handed to the session, and the session ends as
                            // soon as it sees `exit`: recording them here is
                            // what makes the end of the stream part of the
                            // trace rather than a race with the session that
                            // is already shutting the recorder down.
                            #[cfg(debug_assertions)]
                            if let Some(trace) = &reader_trace {
                                trace.record(trace::record::message(
                                    Direction::ClientToServer,
                                    Boundary::Client,
                                    &trace::record::wire(&message),
                                ));
                                if exit {
                                    trace.record(trace::record::stream_closed(
                                        Boundary::Client,
                                        "exit",
                                    ));
                                }
                            }
                            // A failed send means the session is over: nobody
                            // is left to take the message, and reading further
                            // would only hold the pipe.
                            if to_server.send(message).is_err() {
                                break Ok(());
                            }
                            // The client has said the session is over; the
                            // messages after `exit` are not this session's
                            // (the same rule `lsp_server`'s stdio reader
                            // follows).
                            if exit {
                                break Ok(());
                            }
                        }
                        // EOF: the peer closed the pipe.
                        Ok(None) => {
                            #[cfg(debug_assertions)]
                            if let Some(trace) = &reader_trace {
                                trace.record(trace::record::stream_closed(Boundary::Client, "eof"));
                            }
                            break Ok(());
                        }
                        Err(error) => {
                            #[cfg(debug_assertions)]
                            if let Some(trace) = &reader_trace {
                                trace.bad_frame(Boundary::Client, &error.to_string());
                            }
                            break Err(error);
                        }
                    }
                };
                // Sent before this thread's sender for `to_server` is dropped,
                // so a session that observes the disconnect can still observe
                // the report.
                let _ = report_sender.send(result);
            })?;

        let writer = std::thread::Builder::new()
            .name("arkts-lsp-writer".to_string())
            .spawn(move || {
                let mut writer = writer;
                while let Ok(message) = from_server.recv() {
                    let written = message.write(&mut writer);
                    // The record is written after the send returned, so its
                    // existence means "attempted" and its outcome says how it
                    // ended.
                    #[cfg(debug_assertions)]
                    if let Some(trace) = &writer_trace {
                        let outcome = if written.is_ok() {
                            Outcome::Sent
                        } else {
                            Outcome::Failed
                        };
                        trace.record(trace::record::send(
                            Direction::ServerToClient,
                            Boundary::Client,
                            &trace::record::wire(&message),
                            outcome,
                        ));
                    }
                    written?;
                }
                // `Message::write` flushes after every message; this is the
                // transport's own last flush, so "the writer is joined" and
                // "the output reached the peer" are the same statement.
                writer.flush()
            })?;

        Ok((
            Connection {
                sender: to_writer,
                receiver: from_reader,
            },
            Transport {
                reader,
                writer,
                reader_report,
            },
        ))
    }

    /// Wait for the output to be on its way, take the reader's outcome if the
    /// reader has already produced one, and never wait for a reader that has
    /// not.
    ///
    /// The writer's join is the flush: it ends when the session's connection
    /// (the last sender, once the pool's in-flight jobs have dropped their
    /// clones) is gone and the queued output has been written. It is therefore
    /// bounded by work already in flight **and by the peer draining the pipe**:
    /// a peer that stops reading stdout blocks the writer in `write`, and this
    /// join waits for it. That is the honest bound (the module docs carry the
    /// distinction from the reader's unresolvable join); the reader's handle is
    /// dropped instead of joined — a reader parked in `read` on an open pipe
    /// would block a join forever, and its only remaining duties (holding the
    /// pipe, forwarding bytes to a receiver that no longer exists) are ones
    /// detaching ends: the next byte from the peer fails to send and the thread
    /// exits.
    fn finish(self) -> anyhow::Result<()> {
        let reader_result = match self.reader_report.try_recv() {
            // The reader finished and said what happened: a malformed frame is
            // a transport failure and belongs in the session's outcome.
            Ok(result) => result.map_err(|error| anyhow::anyhow!("transport reader: {error}")),
            // Still reading, or parked on a pipe the peer keeps open: not
            // waited for. See the module docs for why detaching is safe, and
            // note that this is the path the failure of a session that ended
            // early takes.
            Err(TryRecvError::Empty) => Ok(()),
            // Gone without a report: the thread panicked, and joining it now
            // cannot block.
            Err(TryRecvError::Disconnected) => {
                let _ = self.reader.join();
                Err(anyhow::anyhow!(
                    "the transport reader stopped without reporting"
                ))
            }
        };
        // The writer's join *is* the flush, so it happens before this returns
        // whatever the reader said. `self.reader` is only dropped — a detached
        // handle, which is what lets a parked reader stop mattering.
        let writer_result = self
            .writer
            .join()
            .map_err(|_| anyhow::anyhow!("the transport writer panicked"))?;
        writer_result.map_err(|error| anyhow::anyhow!("transport writer: {error}"))?;
        reader_result
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;

    /// How long a *correct* implementation is given to signal that it returned.
    ///
    /// A failure detector, not a synchronisation delay: the passing path never
    /// waits (the session is a closure that returns at once, and the transport
    /// only has to not wait for the reader), and only the defect these tests
    /// pin — a join on a reader that cannot finish — waits at all. Nothing
    /// sleeps; the wait ends the moment the transport returns.
    const FAILURE_WAIT: Duration = Duration::from_secs(20);

    /// A reader that never delivers a byte and never reaches EOF: the client
    /// that keeps the input pipe open and sends nothing.
    ///
    /// The blocking `read` on an open pipe is stood in for by a receive on a
    /// channel whose sender the test holds for its whole body — the same
    /// "parked until the peer does something it never does" state, without a
    /// real pipe or a sleep.
    struct ParkedReader {
        hold: Receiver<()>,
    }

    impl Read for ParkedReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            let _ = self.hold.recv();
            Ok(0)
        }
    }

    /// A writer that blocks in its first `write` until the test releases it,
    /// records what it is given, and fails its `flush`.
    ///
    /// Two properties, one writer. The **block** is what makes the ordering
    /// observable: while it is held the session's message is in the transport's
    /// hands and not yet on the wire, so a transport that returned then would
    /// have returned before its own output. The **failing flush** is what makes
    /// the transport's *waiting* observable without a race: the writer's
    /// outcome can only reach `run`'s caller if `finish` waited for the writer,
    /// so dropping the writer's join turns the expected error into `Ok` — a
    /// wrong answer rather than a timeout, and no scheduler ordering is
    /// involved.
    struct BlockingFailingWriter {
        blocked: Sender<()>,
        release: Receiver<()>,
        bytes: Arc<Mutex<Vec<u8>>>,
        released: bool,
    }

    impl Write for BlockingFailingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if !self.released {
                let _ = self.blocked.send(());
                let _ = self.release.recv();
                self.released = true;
            }
            self.bytes
                .lock()
                .expect("writer lock")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        /// `Message::write` flushes after the frame it wrote, so this is
        /// reached with the whole message already recorded: the test can assert
        /// both that the output was written and that its failure was reported.
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the peer is gone",
            ))
        }
    }

    /// The failure path returns while the peer keeps the input pipe open and
    /// sends nothing.
    ///
    /// This is the defect the module exists for: joining the reader here is a
    /// session that never returns, and with `run_stdio` under it, a process
    /// that neither answers nor exits. Mutation evidence: `Transport::finish`
    /// joining `self.reader` as well makes this test fail at the wait below
    /// (`the failure path returned while the reader was parked`) after
    /// [`FAILURE_WAIT`] — the reader is parked for the whole test by
    /// construction, so there is no faster honest red.
    #[test]
    fn the_failure_path_returns_while_the_reader_is_parked() {
        let (hold, parked) = channel::<()>();
        let (done, returned) = channel::<()>();
        let session = std::thread::spawn(move || {
            let result = run_untraced(
                std::io::BufReader::new(ParkedReader { hold: parked }),
                Vec::new(),
                |_connection| {
                    Err(anyhow::anyhow!(
                        "the session failed before it read anything"
                    ))
                },
            );
            let _ = done.send(());
            result
        });

        returned
            .recv_timeout(FAILURE_WAIT)
            .expect("the failure path returned while the reader was parked");
        let error = session
            .join()
            .expect("the transport thread")
            .expect_err("the session's own error is what the caller gets");
        assert!(
            error.to_string().contains("the session failed"),
            "the session's diagnosis is not replaced by the transport's: {error}"
        );
        drop(hold);
    }

    /// A clean session's output reaches the writer before the transport
    /// returns, and the writer's own outcome is what the transport reports: the
    /// join on the writer *is* the flush, so `run` waits for it and passes on
    /// what it said.
    ///
    /// The writer blocks in its first `write` until the test releases it, so the
    /// message is provably in the transport's hands — and therefore not on the
    /// wire — while `run` has not returned. Its `flush` then fails, which is the
    /// assertion that needs no race to be meaningful: the error can only be
    /// `run`'s outcome if `finish` waited for the writer, so dropping the
    /// writer's join makes `run` return `Ok` and this test fails at
    /// `expect_err` with `Ok(())`. Mutation evidence: replacing the writer's
    /// join with a dropped handle does exactly that — a wrong answer, not a
    /// timeout.
    #[test]
    fn a_clean_session_is_flushed_before_the_transport_returns() {
        let (blocked, blocked_rx) = channel::<()>();
        let (release, release_rx) = channel::<()>();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let writer = BlockingFailingWriter {
            blocked,
            release: release_rx,
            bytes: bytes.clone(),
            released: false,
        };
        let session = std::thread::spawn(move || {
            run_untraced(std::io::empty(), writer, |connection| {
                connection
                    .sender
                    .send(Message::Notification(lsp_server::Notification::new(
                        "window/logMessage".to_string(),
                        lsp_types::LogMessageParams {
                            typ: lsp_types::MessageType::WARNING,
                            message: "the last thing the session says".to_string(),
                        },
                    )))
                    .map_err(|_| anyhow::anyhow!("the transport is gone"))?;
                Ok(())
            })
        });

        // The session's message reached the writer, so `run` has not returned
        // with its output still queued behind it.
        blocked_rx
            .recv_timeout(FAILURE_WAIT)
            .expect("the session's message reached the writer");
        release.send(()).expect("release the writer");
        let error = session.join().expect("the transport thread").expect_err(
            "the writer's failure is the transport's outcome, which only a wait can report",
        );
        assert!(
            error.to_string().contains("transport writer"),
            "the writer's own error is what the caller is told: {error}"
        );
        let written = String::from_utf8(bytes.lock().expect("writer lock").clone())
            .expect("the frame is UTF-8");
        assert!(
            written.contains("the last thing the session says"),
            "the frame reached the writer before the transport returned: {written:?}"
        );
    }

    /// A frame the client got wrong is a transport failure, and the session's
    /// outcome carries it — the reader reports it itself, so the fix that stops
    /// waiting for a parked reader does not lose it.
    #[test]
    fn a_malformed_frame_is_reported_through_the_reader() {
        let result = run_untraced(
            std::io::Cursor::new(b"Content-Length: 2\r\n\r\n{ }".to_vec()),
            Vec::new(),
            |connection| {
                // The reader's failure closes the channel, which is how the
                // session learns the transport is over.
                assert!(connection.receiver.recv().is_err());
                Ok(())
            },
        );
        let error = result.expect_err("a malformed frame is not a clean session");
        assert!(
            error.to_string().contains("transport reader"),
            "the reader's own failure is reported: {error}"
        );
    }

    /// A frame that declares 512 MiB is refused from its header alone.
    ///
    ///  measured the path this test replaces: `lsp_server::Message::read`
    /// resized a buffer to the declared 512 MiB and only then called
    /// `read_exact`. A probe reader observed a 524,464 KiB RSS increase over a
    /// 2,064 KiB baseline, was handed a 536,870,912-byte body buffer, and then
    /// the stream ended with `UnexpectedEof` — the allocation had already
    /// happened. The bounded reader must reject the declared size without
    /// reading a body byte.
    #[test]
    fn an_oversized_frame_is_refused_before_the_body_is_read() {
        let declared = 512 * 1024 * 1024;
        let input = format!("Content-Length: {declared}\r\n\r\n").into_bytes();
        let mut reader = std::io::BufReader::new(CountingReader::new(input.clone()));
        let error = read_message(&mut reader).expect_err("512 MiB is not a valid frame");
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::InvalidData,
            "the refusal is a protocol error, not an EOF: {error}"
        );
        assert!(
            error.to_string().contains("FrameTooLarge"),
            "the refusal names the bound: {error}"
        );
        assert_eq!(
            reader.get_ref().bytes_read,
            input.len(),
            "the body was not read"
        );
    }

    /// The other side of the boundary: a declaration one byte past the bound is
    /// still refused from the header, and still nothing is read.
    #[test]
    fn a_frame_one_byte_over_the_bound_is_refused() {
        let declared = MAX_FRAME_BYTES + 1;
        let input = format!("Content-Length: {declared}\r\n\r\n").into_bytes();
        let mut reader = std::io::BufReader::new(CountingReader::new(input.clone()));
        let error = read_message(&mut reader).expect_err("one byte over the bound is not a frame");
        assert!(
            error.to_string().contains("FrameTooLarge"),
            "the refusal names the bound: {error}"
        );
        assert_eq!(
            reader.get_ref().bytes_read,
            input.len(),
            "the body was not read"
        );
    }

    /// A declaration under the bound does not become the size of a read: the
    /// reader hands out one [`READ_CHUNK_BYTES`] chunk, never the declared
    /// megabyte. This is the property that makes a lying header cheap even when
    /// it is below the cap.
    #[test]
    fn a_declared_size_under_the_bound_is_not_handed_to_a_read() {
        let declared = 1024 * 1024;
        let input = format!("Content-Length: {declared}\r\n\r\n").into_bytes();
        let mut reader = std::io::BufReader::new(CountingReader::new(input.clone()));
        let error = read_message(&mut reader).expect_err("the body is missing");
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::UnexpectedEof,
            "a missing body is an EOF, not a refusal: {error}"
        );
        assert!(
            reader.get_ref().largest_read <= READ_CHUNK_BYTES,
            "a read was sized from the declaration: {}",
            reader.get_ref().largest_read
        );
    }

    /// Exactly at the bound is a legal frame. The body reader is given a
    /// streaming zero body, so this pins the `>` (not `>=`) comparison without
    /// materialising the frame in one buffer first.
    #[test]
    fn a_frame_exactly_at_the_bound_is_accepted() {
        let header = format!("Content-Length: {MAX_FRAME_BYTES}\r\n\r\n");
        let source = std::io::Cursor::new(header.into_bytes()).chain(ZeroBody {
            remaining: MAX_FRAME_BYTES,
        });
        let mut reader = std::io::BufReader::new(source);
        let body = read_body(&mut reader)
            .expect("a frame at the bound")
            .expect("a body");
        assert_eq!(body.len(), MAX_FRAME_BYTES);
    }

    /// A legal message above one megabyte still parses byte for byte.
    #[test]
    fn a_legal_frame_above_one_megabyte_still_parses() {
        let text = "x".repeat(2 * 1024 * 1024);
        let message = Message::Notification(lsp_server::Notification::new(
            "textDocument/didChange".to_owned(),
            serde_json::json!({ "text": text }),
        ));
        let mut bytes = Vec::new();
        message.write(&mut bytes).expect("framing");
        let mut reader = std::io::BufReader::new(std::io::Cursor::new(bytes));
        let parsed = read_message(&mut reader)
            .expect("a frame within the bound")
            .expect("a message");
        let Message::Notification(notification) = parsed else {
            panic!("expected a notification, got {parsed:?}");
        };
        assert_eq!(
            notification.params["text"]
                .as_str()
                .expect("the text")
                .len(),
            text.len()
        );
    }

    /// A header value that is not a number is refused before any body read.
    #[test]
    fn a_non_numeric_content_length_is_refused() {
        let mut reader = std::io::BufReader::new(std::io::Cursor::new(
            b"Content-Length: 12x\r\n\r\n".to_vec(),
        ));
        let error = read_body(&mut reader).expect_err("not a number");
        assert!(
            error.to_string().contains("malformed Content-Length"),
            "the refusal names the header: {error}"
        );
    }

    /// A header line with no newline is bounded, not buffered without limit.
    #[test]
    fn an_overlong_header_line_is_refused() {
        let mut bytes = vec![b'x'; MAX_HEADER_LINE_BYTES + 1];
        bytes.extend_from_slice(b"\r\n\r\n");
        let mut reader = std::io::BufReader::new(std::io::Cursor::new(bytes));
        let error = read_body(&mut reader).expect_err("the header line is over the bound");
        assert!(
            error.to_string().contains("header line too long"),
            "the refusal names the bound: {error}"
        );
    }

    /// Garbage before the blank line is a malformed header, not a frame.
    #[test]
    fn a_header_without_a_name_value_separator_is_malformed() {
        let mut reader =
            std::io::BufReader::new(std::io::Cursor::new(b"not a header\r\n\r\n".to_vec()));
        let error = read_body(&mut reader).expect_err("no ': ' separator");
        assert!(
            error.to_string().contains("malformed header"),
            "the refusal names the header: {error}"
        );
    }

    /// A reader that counts the bytes and the largest buffer it is asked for.
    struct CountingReader {
        input: std::io::Cursor<Vec<u8>>,
        bytes_read: usize,
        largest_read: usize,
    }

    impl CountingReader {
        fn new(input: Vec<u8>) -> Self {
            Self {
                input: std::io::Cursor::new(input),
                bytes_read: 0,
                largest_read: 0,
            }
        }
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let read = self.input.read(buf)?;
            self.bytes_read += read;
            self.largest_read = self.largest_read.max(buf.len());
            Ok(read)
        }
    }

    /// A body that yields `remaining` zero bytes without ever existing whole.
    struct ZeroBody {
        remaining: usize,
    }

    impl Read for ZeroBody {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let count = buf.len().min(self.remaining);
            buf[..count].fill(0);
            self.remaining -= count;
            Ok(count)
        }
    }

    /// [`run`] with no trace tap.
    ///
    /// The tap parameter exists only in debug builds (the recorder itself is
    /// compiled out of a release build), so a test that does not trace goes
    /// through this helper and compiles in both profiles.
    fn run_untraced<R, W, S>(reader: R, writer: W, session: S) -> anyhow::Result<()>
    where
        R: BufRead + Send + 'static,
        W: Write + Send + 'static,
        S: FnOnce(Connection) -> anyhow::Result<()>,
    {
        run(
            reader,
            writer,
            #[cfg(debug_assertions)]
            None,
            session,
        )
    }

    /// The trace files below `root`, with their parsed lines.
    #[cfg(debug_assertions)]
    fn traced_records(root: &std::path::Path) -> (Vec<std::path::PathBuf>, Vec<serde_json::Value>) {
        let mut files: Vec<std::path::PathBuf> = Vec::new();
        for entry in std::fs::read_dir(root).expect("the trace root") {
            let entry = entry.expect("a directory entry");
            if entry.file_type().expect("a file type").is_dir() {
                for file in std::fs::read_dir(entry.path()).expect("a project directory") {
                    files.push(file.expect("a trace file").path());
                }
            }
        }
        files.sort();
        let mut lines = Vec::new();
        for file in &files {
            let text = std::fs::read_to_string(file).expect("a trace file is UTF-8");
            assert!(
                text.ends_with('\n'),
                "a trace file ends with a complete line"
            );
            lines.extend(
                text.lines()
                    .map(|line| serde_json::from_str(line).expect("one JSON object per line")),
            );
        }
        (files, lines)
    }

    /// `run` over framed input, with the recorder attached.
    #[cfg(debug_assertions)]
    fn run_traced(
        frames: Vec<u8>,
        tap: crate::trace::Tap,
        session: impl FnOnce(Connection) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        run(
            std::io::Cursor::new(frames),
            std::io::sink(),
            Some(tap),
            session,
        )
    }

    /// The wire frames of `messages`, concatenated.
    #[cfg(debug_assertions)]
    fn frames(messages: &[Message]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for message in messages {
            message.write(&mut bytes).expect("framing cannot fail");
        }
        bytes
    }

    /// A traced session records what the peer sent and what the session put on
    /// the wire, from `initialize` to `exit`.
    #[cfg(debug_assertions)]
    #[test]
    fn a_traced_session_records_both_directions_from_initialize_to_exit() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("lsp-trace");
        let project = directory.path().join("app");
        std::fs::create_dir_all(&project).unwrap();

        let recorder = crate::trace::Session::start(crate::trace::Options::new(root.clone()));
        let tap = recorder.tap(crate::trace::TapSpec::Project {
            key: crate::trace::ProjectKey::of(&project),
            backend: None,
        });

        let session = recorder.session().as_str().to_owned();
        let input = frames(&[
            Message::Request(lsp_server::Request::new(
                lsp_server::RequestId::from(1),
                "initialize".to_owned(),
                serde_json::json!({ "processId": null }),
            )),
            Message::Notification(lsp_server::Notification::new(
                "exit".to_owned(),
                serde_json::Value::Null,
            )),
        ]);
        let result = run_traced(input, tap, |connection| {
            let Message::Request(request) = connection.receiver.recv()? else {
                anyhow::bail!("the client sent something other than a request first");
            };
            connection
                .sender
                .send(Message::Response(lsp_server::Response::new_ok(
                    request.id,
                    serde_json::json!({ "capabilities": {} }),
                )))
                .map_err(|_| anyhow::anyhow!("the transport is gone"))?;
            let Message::Notification(exit) = connection.receiver.recv()? else {
                anyhow::bail!("the client never said exit");
            };
            assert_eq!(exit.method, "exit");
            Ok(())
        });
        assert!(result.is_ok(), "{result:?}");
        recorder.shutdown();

        let (files, lines) = traced_records(&root);
        assert_eq!(files.len(), 1, "one project, one session file: {files:?}");
        let name = files[0]
            .file_name()
            .expect("a file name")
            .to_string_lossy()
            .into_owned();
        let parsed = crate::trace::managed_file(&name)
            .unwrap_or_else(|| panic!("the file follows the documented layout: {name}"));
        assert_eq!(
            name,
            recorder.session().file_name(),
            "the file is named after the session start and id"
        );
        assert_eq!(parsed.session, session, "the file id is the line id");
        assert!(name.ends_with(".jsonl"), "{name}");

        assert_eq!(lines[0]["event"], serde_json::json!("session"));
        assert_eq!(lines[0]["phase"], serde_json::json!("start"));
        let last = lines.last().expect("an end marker");
        assert_eq!(last["phase"], serde_json::json!("end"));

        let find = |event: &str, method: &str| {
            lines
                .iter()
                .find(|line| {
                    line["event"] == serde_json::json!(event)
                        && line["message"]["method"] == serde_json::json!(method)
                })
                .unwrap_or_else(|| panic!("no {event} record for {method}: {lines:#?}"))
        };
        let initialize = find("message", "initialize");
        assert_eq!(
            initialize["direction"],
            serde_json::json!("client_to_server")
        );
        assert_eq!(initialize["boundary"], serde_json::json!("client"));
        assert_eq!(initialize["message"]["jsonrpc"], serde_json::json!("2.0"));
        assert_eq!(initialize["message"]["id"], serde_json::json!(1));

        let response = lines
            .iter()
            .find(|line| {
                line["event"] == serde_json::json!("send")
                    && line["message"]["id"] == serde_json::json!(1)
            })
            .unwrap_or_else(|| panic!("no send record for the response: {lines:#?}"));
        assert_eq!(response["outcome"], serde_json::json!("sent"));
        assert_eq!(response["direction"], serde_json::json!("server_to_client"));
        assert!(response["message"]["result"]["capabilities"].is_object());

        assert_eq!(
            find("message", "exit")["message"],
            serde_json::json!({ "jsonrpc": "2.0", "method": "exit" })
        );
        let closed = lines
            .iter()
            .find(|line| line["event"] == serde_json::json!("stream_closed"))
            .unwrap_or_else(|| panic!("the session says why it stopped: {lines:#?}"));
        assert_eq!(closed["reason"], serde_json::json!("exit"));

        // The session identifier is inside the file name and nowhere else.
        assert!(
            name.ends_with(&format!("-{session}.jsonl")),
            "{name} carries {session}"
        );
        assert!(
            !files[0]
                .components()
                .any(|part| part.as_os_str() == session.as_str())
        );
    }

    /// A frame the reader cannot decode is recorded as a bounded error, not as
    /// a message and not as raw bytes.
    #[cfg(debug_assertions)]
    #[test]
    fn a_malformed_frame_is_recorded_as_a_bounded_error() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("lsp-trace");
        let project = directory.path().join("app");
        std::fs::create_dir_all(&project).unwrap();
        let recorder = crate::trace::Session::start(crate::trace::Options::new(root.clone()));
        let tap = recorder.tap(crate::trace::TapSpec::Project {
            key: crate::trace::ProjectKey::of(&project),
            backend: None,
        });

        let result = run_traced(
            b"Content-Length: 2\r\n\r\n{ }".to_vec(),
            tap,
            |connection| {
                assert!(connection.receiver.recv().is_err());
                Ok(())
            },
        );
        assert!(result.is_err(), "a malformed frame is a transport failure");
        recorder.shutdown();

        let (_, lines) = traced_records(&root);
        let bad = lines
            .iter()
            .find(|line| line["event"] == serde_json::json!("bad_frame"))
            .expect("the malformed frame is recorded");
        let error = bad["error"].as_str().expect("bounded error text");
        assert!(!error.is_empty());
        assert!(
            error.len() <= crate::trace::DEFAULT_ERROR_TEXT_BYTES,
            "the error text stays bounded: {error}"
        );
        assert_eq!(bad["boundary"], serde_json::json!("client"));
    }

    /// A send that fails is recorded as failed, not as absent.
    #[cfg(debug_assertions)]
    #[test]
    fn a_failed_write_is_recorded_as_a_failed_send() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("lsp-trace");
        let project = directory.path().join("app");
        std::fs::create_dir_all(&project).unwrap();
        let recorder = crate::trace::Session::start(crate::trace::Options::new(root.clone()));
        let tap = recorder.tap(crate::trace::TapSpec::Project {
            key: crate::trace::ProjectKey::of(&project),
            backend: None,
        });

        let input = frames(&[Message::Notification(lsp_server::Notification::new(
            "window/logMessage".to_owned(),
            serde_json::json!({ "type": 3, "message": "hello" }),
        ))]);
        let result = run(
            std::io::Cursor::new(input),
            FailingWriter,
            Some(tap),
            |connection| {
                connection
                    .sender
                    .send(Message::Notification(lsp_server::Notification::new(
                        "window/logMessage".to_owned(),
                        serde_json::json!({ "type": 3, "message": "hello" }),
                    )))
                    .map_err(|_| anyhow::anyhow!("the transport is gone"))?;
                Ok(())
            },
        );
        assert!(result.is_err(), "the writer failed");
        recorder.shutdown();

        let (_, lines) = traced_records(&root);
        let failed = lines
            .iter()
            .find(|line| line["event"] == serde_json::json!("send"))
            .expect("the failed send is recorded");
        assert_eq!(failed["outcome"], serde_json::json!("failed"));
    }

    /// A writer whose every write fails, for the failed-send record.
    #[cfg(debug_assertions)]
    struct FailingWriter;

    #[cfg(debug_assertions)]
    impl Write for FailingWriter {
        fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the peer is gone",
            ))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}
