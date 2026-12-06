// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The process's interrupt source: one SIGINT flag the checker observes.
//!
//! `hapx check` is one in-process call to the analysis core, so a Ctrl-C has two
//! distinct meanings:
//!
//! * **Before the handler is installed** — the shell's default disposition is
//!   still in place and the process dies; nothing to report.
//! * **After it** — the flag this module owns is set, the checker reads it at its
//!   next checkpoint, the run stops with the diagnostics already collected, and
//!   the command exits `3` (the checker's reserved incomplete code). The user
//!   gets a report and an honest status instead of a truncated stream.
//!
//! The flag is a plain atomic in a `static`, written by the handler and read
//! by the checker through [`CancelToken::from_static`] — the shape
//! `crates/arkts/lsp/src/cancel.rs` documents. Nothing here allocates,
//! locks, prints or unwinds, which is what makes it safe to run in a handler.
//!
//! # Installation is once per process, and it says whether it worked
//!
//! [`install`] returns `true` when this process now owns a cooperative
//! interrupt and `false` when it does not — a platform with no
//! implementation, or a process that already installed one and kept the
//! default disposition. A caller must not retry: the second answer would be
//! about a handler it did not install.
//!
//! [`restore`] puts back the disposition `install` replaced. It exists because
//! the checker's contract is that stdout is flushed and the process status is
//! the checker's own — `std::process::exit` runs no destructors, so a command
//! that installs a handler owns undoing it before it exits.
//!
//! # The second Ctrl-C is still the shell's, and that is enforced
//!
//! The handler is installed with `SA_RESETHAND`, so the *first* SIGINT runs it
//! and the kernel resets SIGINT to `SIG_DFL` — not to the disposition `install`
//! replaced, which is why [`restore`] still owes the process that original
//! action. A *second* Ctrl-C therefore kills the process. That matters because
//! cancellation is cooperative and bounded: discovery, the SDK scan, the project
//! load and each file's stages observe the flag at their own checkpoints, but the
//! wait between two checkpoints is a density window, so a run can take a moment
//! to stop. Without `SA_RESETHAND` every later SIGINT would be swallowed into a
//! flag whose run already decided how to stop.
//!
//! One signal, one flag, one documented meaning — and a documented way out.
//!
//! # What it deliberately does not own
//!
//! No `SIGTERM` handling, no timeout, and no "force quit" button of its own:
//! the escape hatch is the default disposition that `SA_RESETHAND` puts back,
//! not a second handler this module maintains.

use arkts_lsp::check::CancelToken;

/// Whether this process's SIGINT has already been turned into a cancellation
/// flag. `install` is the only writer.
#[cfg(unix)]
static INSTALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The flag `hapx check`'s SIGINT handler sets and its session reads.
///
/// `static` because a signal handler cannot own a reference into the stack
/// frame that installed it: the handler is still live when that frame is gone.
static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The token a check run observes: the process interrupt flag.
///
/// Reading it before [`install`] is well defined and simply never cancels.
pub(crate) fn token() -> CancelToken {
    CancelToken::from_static(&INTERRUPTED)
}

/// Whether this process has observed a SIGINT through this module's handler.
///
/// The performance capture reads it as its second interrupt source: a command
/// that installs its own cooperative handler (`hapx check`) replaces the
/// capture's handler, and this flag is then the one that fires.
pub(crate) fn interrupted() -> bool {
    INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Whether this process's SIGINT has been wired to the cancellation flag.
#[cfg(all(test, unix))]
pub(crate) fn is_installed() -> bool {
    INSTALLED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Turn this process's SIGINT into a cooperative cancellation.
///
/// Returns `true` when the handler is now installed by this call, `false` when
/// it is not (already installed, or unsupported on this platform). The command
/// does not fail on `false`: a check that cannot be interrupted cooperatively
/// is still a check, and refusing to run because a nicety is missing would be
/// the wrong trade.
#[cfg(unix)]
pub(crate) fn install() -> bool {
    extern "C" fn on_interrupt(_signal: libc::c_int) {
        // One atomic store. A signal handler may do this and nothing else, and
        // this is why the flag is a bare `static` rather than an owned token:
        // no allocation, no lock, no `Arc` to clone.
        INTERRUPTED.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    if INSTALLED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return false;
    }
    // `sigaction` rather than `signal`: the disposition and the `SA_RESTART`
    // policy are explicit, and the handler survives a `fork`/`exec` the way the
    // shell expects (`SA_RESTART` is deliberately **not** set — a blocking read
    // should return so the run can observe the flag).
    //
    // `SA_RESETHAND` is what makes the documented second Ctrl-C real: after the
    // handler runs once the kernel restores `SIG_DFL`, so the next SIGINT kills
    // the process instead of setting a flag no run is left to read. It also
    // means `PREVIOUS_ACTION` cannot be re-installed by the kernel — `restore`
    // still owes the process the original disposition, and `install` records it
    // for exactly that reason.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    // The handler is cast through a pointer, which is the cast `sa_sigaction`
    // is defined over: a function item is not an integer.
    action.sa_sigaction = on_interrupt as *const () as libc::sighandler_t;
    action.sa_flags = libc::SA_RESETHAND;
    let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
    let installed = unsafe { libc::sigaction(libc::SIGINT, &action, &mut previous) } == 0;
    if installed {
        // Keep the disposition this process had before the run. It must be put
        // back before the process exits, or a Ctrl-C during hapx's own shutdown
        // would be swallowed by a handler whose run is over; and
        // `std::process::exit` runs no destructors, so `handle` calls
        // `restore` explicitly.
        PREVIOUS_ACTION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(previous);
    } else {
        // Leave the process exactly as it was found: the flag says "not
        // installed" again, so a caller that retried would try for real.
        INSTALLED.store(false, std::sync::atomic::Ordering::SeqCst);
    }
    installed
}

/// Put back the disposition [`install`] replaced, if any.
///
/// Idempotent, and a no-op when nothing was installed: a command that never
/// called `install` (every command but `check`) has nothing to restore. Taking
/// the stored action before installing it means a second call finds `None`
/// rather than restoring the same disposition twice.
#[cfg(unix)]
pub(crate) fn restore() {
    let previous = PREVIOUS_ACTION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(previous) = previous {
        unsafe {
            libc::sigaction(libc::SIGINT, &previous, std::ptr::null_mut());
        }
    }
}

/// The disposition [`install`] replaced, kept for [`restore`].
#[cfg(unix)]
static PREVIOUS_ACTION: std::sync::Mutex<Option<libc::sigaction>> = std::sync::Mutex::new(None);

/// Interruption is not implemented off Unix.
///
/// Windows has no `SIGINT` handler with this shape; the console's Ctrl-C is
/// delivered to a handler process, not to the running thread, so a silent
/// "installed" here would be a lie about a capability that does not exist.
/// The run keeps the default disposition instead, which is the behaviour
/// `hapx check` had before this module existed.
#[cfg(not(unix))]
pub(crate) fn install() -> bool {
    false
}

/// Nothing was installed off Unix, so there is nothing to restore.
#[cfg(not(unix))]
pub(crate) fn restore() {}

#[cfg(all(test, unix))]
mod tests {
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd as _;
    use std::time::{Duration, Instant};

    use super::*;

    /// Close every descriptor in a forked child except the ones it must keep.
    ///
    /// A `fork` copies the whole descriptor table and `flock` belongs to the
    /// open file description, so a child that leaves another test's lock
    /// descriptor open keeps that lock held after its owner released it;
    /// `FD_CLOEXEC` cannot help because this child never execs. The bound is
    /// `RLIMIT_NOFILE`, the same limit the production daemon sweep uses, so the
    /// sweep is exact rather than a guess.
    fn close_inherited_descriptors(kept: &[libc::c_int]) {
        let mut limits = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        // SAFETY: `getrlimit` initializes its out parameter when it succeeds, and
        // the failure branch reads nothing from it.
        let limit = unsafe {
            if libc::getrlimit(libc::RLIMIT_NOFILE, limits.as_mut_ptr()) == 0 {
                limits.assume_init().rlim_cur
            } else {
                libc::RLIM_INFINITY
            }
        }
        .min(1 << 20) as libc::c_int;
        for descriptor in 0..limit {
            if !kept.contains(&descriptor) {
                // SAFETY: closing a descriptor this child will not use is safe
                // even when it is already closed; `EBADF` needs no handling.
                unsafe { libc::close(descriptor) };
            }
        }
    }

    /// Installation is at most once per process, and the answer is about the
    /// call that asked: exactly one `install` in the whole process may return
    /// `true`, whichever test happens to be that call.
    ///
    /// The flag is process-global and shared by this binary's tests, so this
    /// test asserts the *count* rather than which call won, and stays valid
    /// whichever order the parallel harness runs tests in. The flag's own
    /// semantics — a `'static` an interrupt handler can write — are pinned
    /// hermetically in `arkts_lsp::cancel`, where no signal handler is
    /// needed to observe them.
    #[test]
    fn installation_happens_at_most_once() {
        let results = [install(), install(), install()];
        assert!(
            results.iter().filter(|installed| **installed).count() <= 1,
            "one process installs one handler: {results:?}"
        );
        assert!(
            is_installed(),
            "after three calls the handler is installed, whoever installed it"
        );
    }

    /// The contract, observed the way a user observes it: in a real child
    /// process, the first SIGINT is survived and the second is fatal.
    ///
    /// This is a *behavioural* oracle on purpose. Asserting the installed
    /// `sa_flags` would look tighter but is wrong on this platform: Darwin
    /// accepts `SA_RESETHAND` and acts on it, yet does not report the bit back
    /// from a querying `sigaction` (verified against a C program on the same
    /// host: set `0x4`, read back `0x0`, second `raise` still fatal). A
    /// read-back assertion would therefore fail on correct code. Observing a
    /// real second signal is the only check that matches what the docs promise.
    ///
    /// The child starts from a *clean slate* — the fork inherits the parent's
    /// already-installed handler, so the child clears the module's flag pair and
    /// installs for real — then reports that it survived the first signal and
    /// parks in a read. If the reset is real, the second SIGINT terminates it
    /// by default disposition and the parent reaps a signalled status. A child
    /// is used because a test in *this* process cannot survive the fatal case.
    #[test]
    fn a_second_interrupt_kills_a_real_child_that_survived_the_first() {
        // `fork` rather than spawning `hapx`: the handler is process-local
        // state, and a fresh `Command` would exercise a different copy of it.
        // A pipe for the handshake, and a second one to park the child in.
        // Neither is stdio: the test harness owns fd 0/1, and reading the
        // harness's stdin returns EOF immediately — which would let the child
        // exit before the second signal and turn this test into a false pass.
        let mut report = [0 as libc::c_int; 2];
        assert_eq!(
            unsafe { libc::pipe(report.as_mut_ptr()) },
            0,
            "the handshake pipe must be created"
        );
        let (report_read, report_write) = (report[0], report[1]);
        let mut park = [0 as libc::c_int; 2];
        assert_eq!(
            unsafe { libc::pipe(park.as_mut_ptr()) },
            0,
            "the parking pipe must be created"
        );
        // The child closes its inherited copy of the write end below, so a read
        // on the parking pipe blocks until the parent closes the parent's copy
        // after the second signal. A child that survives that signal then reads
        // EOF and exits instead of parking forever, which is what makes the
        // regression a failed assertion rather than a hung test.
        let park_read = park[0];

        // A descriptor this child has no reason to keep, duplicated to a high
        // number so the sweep bound rather than luck decides its fate. It also
        // stands in for the `flock` descriptors other tests hold while this one
        // forks: `fork` copies the open file description, so leaving it open
        // outlives the parent's ownership.
        let sentinel = File::open("/dev/null").expect("the sentinel must open");
        let high_sentinel: libc::c_int = 191;
        // SAFETY: `F_GETFD` only reads descriptor flags.
        assert!(
            unsafe { libc::fcntl(high_sentinel, libc::F_GETFD) } < 0,
            "descriptor {high_sentinel} must be free before this test claims it"
        );
        // SAFETY: `sentinel` is open and `high_sentinel` was just verified free.
        assert_eq!(
            unsafe { libc::dup2(sentinel.as_raw_fd(), high_sentinel) },
            high_sentinel
        );

        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork must succeed");
        if child == 0 {
            // Child. It must not unwind through the test harness, so every exit
            // is `_exit`. The inherited handler and flags are cleared first, so
            // `install` below performs a genuine installation in this process.
            //
            // Keep only the two pipe ends this test communicates over. The
            // sweep also closes the inherited write end of the parking pipe
            // (otherwise the parent's close after the second signal would not
            // produce EOF, a survivor would block forever, and `waitpid` would
            // hang) and every `flock` descriptor another test holds.
            close_inherited_descriptors(&[park_read, report_write]);
            INTERRUPTED.store(false, std::sync::atomic::Ordering::SeqCst);
            INSTALLED.store(false, std::sync::atomic::Ordering::SeqCst);
            let survived_first = install();
            // SAFETY: `F_GETFD` only reads descriptor flags; the sweep above must
            // have closed the inherited sentinel.
            let sentinel_closed = unsafe { libc::fcntl(high_sentinel, libc::F_GETFD) } < 0;
            let reported = [u8::from(survived_first) | (u8::from(sentinel_closed) << 1)];
            let _ = unsafe { libc::write(report_write, reported.as_ptr().cast(), 1) };
            // Park here. The first signal runs the handler and the kernel
            // resets the disposition; `SA_RESTART` is unset, so this blocking
            // read is interrupted and returns once the handler has run — and
            // the child then loops, so the second signal meets the default
            // disposition rather than racing this return.
            let mut byte = 0u8;
            loop {
                let read =
                    unsafe { libc::read(park_read, std::ptr::from_mut(&mut byte).cast(), 1) };
                if read != -1 {
                    break;
                }
                let errno = std::io::Error::last_os_error().raw_os_error();
                if errno != Some(libc::EINTR) {
                    break;
                }
            }
            let _ = unsafe { libc::write(report_write, b"2".as_ptr().cast(), 1) };
            // Only reached if the second signal did NOT kill this child, which
            // is exactly the defect the parent turns into an assertion.
            unsafe { libc::_exit(0) };
        }

        // Parent: wait until the child reports, in its own process, that it
        // installed the handler and dropped the inherited descriptor.
        let _ = unsafe { libc::close(high_sentinel) };
        drop(sentinel);
        let _ = unsafe { libc::close(report_write) };
        let mut installed = [0u8; 1];
        let read = unsafe { libc::read(report_read, installed.as_mut_ptr().cast(), 1) };
        assert_eq!(read, 1, "the child must report its install result");
        assert_eq!(
            installed[0] & 1,
            1,
            "the child installed the handler itself"
        );

        let killed = unsafe { libc::kill(child, libc::SIGINT) };
        assert_eq!(killed, 0, "the first SIGINT must be delivered");
        // Let the child run the handler and re-enter its read, so the second
        // signal is delivered after the reset rather than racing it. A child
        // that dies from the FIRST signal is itself a defect worth reporting.
        for _ in 0..500 {
            let mut status = 0;
            let done = unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) };
            if done == child {
                panic!("the child died on the first SIGINT; status {status}");
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        let second = unsafe { libc::kill(child, libc::SIGINT) };
        assert_eq!(second, 0, "the second SIGINT must be delivered");
        // The child is now either dead (correct) or parked in its loop. The
        // parent holds the only remaining write end, so closing it gives a
        // survivor EOF: the child exits 0 and the `WIFSIGNALED` assertion below
        // fails instead of the reap hanging.
        let _ = unsafe { libc::close(park[1]) };

        let mut status = 0;
        let waited = unsafe { libc::waitpid(child, &mut status, 0) };
        assert_eq!(waited, child, "the child must be reaped");
        assert!(
            libc::WIFSIGNALED(status),
            "the second Ctrl-C must terminate the process, but the child \
             reported surviving it: status {status}"
        );
        assert_eq!(
            libc::WTERMSIG(status),
            libc::SIGINT,
            "the child must die of the second SIGINT, not another signal"
        );
        // Deferred until after the reap: a regression here fails the test
        // without leaving a parked child holding another test's lock.
        assert_eq!(
            installed[0] & 2,
            2,
            "the child still held inherited descriptor {high_sentinel} after the fork"
        );
        let _ = unsafe { libc::close(report_read) };
    }

    /// A forked child must not keep a lock its parent released. `flock` belongs
    /// to the open file description, and `fork` duplicates that description:
    /// without the sweep the parked child keeps the lock after the parent
    /// dropped it, which is the cross-test `LockBusy` seen in the full suite
    /// The parent drops its guard instead of calling `unlock`,
    /// because `LOCK_UN` would release the shared description and hide the bug.
    #[test]
    fn a_forked_child_does_not_keep_an_inherited_file_lock() {
        use fs2::FileExt as _;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("inherited.lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        lock.lock_exclusive().unwrap();

        let mut report = [0 as libc::c_int; 2];
        assert_eq!(
            unsafe { libc::pipe(report.as_mut_ptr()) },
            0,
            "the handshake pipe must be created"
        );
        let (report_read, report_write) = (report[0], report[1]);
        let mut park = [0 as libc::c_int; 2];
        assert_eq!(
            unsafe { libc::pipe(park.as_mut_ptr()) },
            0,
            "the parking pipe must be created"
        );
        let park_read = park[0];

        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork must succeed");
        if child == 0 {
            // Child. Keep only the report/park ends, so the lock descriptor the
            // parent opened cannot outlive its owner in this process.
            close_inherited_descriptors(&[park_read, report_write]);
            let _ = unsafe { libc::write(report_write, b"1".as_ptr().cast(), 1) };
            let mut byte = 0u8;
            loop {
                let read =
                    unsafe { libc::read(park_read, std::ptr::from_mut(&mut byte).cast(), 1) };
                if read != -1 {
                    break;
                }
                let errno = std::io::Error::last_os_error().raw_os_error();
                if errno != Some(libc::EINTR) {
                    break;
                }
            }
            unsafe { libc::_exit(0) };
        }

        // Parent: wait until the child reports that its descriptor table is
        // ready, then drop the only guard this process owns. A fresh
        // description may acquire the lock only if no inherited copy is left.
        let _ = unsafe { libc::close(report_write) };
        let mut ready = [0u8; 1];
        assert_eq!(
            unsafe { libc::read(report_read, ready.as_mut_ptr().cast(), 1) },
            1,
            "the child must report that it is ready"
        );
        drop(lock);
        let probe = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        // Another test may have forked between `lock_exclusive` and `drop`,
        // inheriting this description; its child closes the copy on its way to
        // the sweep or to `exec`. Give that bounded window time to close, but
        // never wait unboundedly: if this test's child kept the description, it
        // stays parked until the reap below, so the deadline reports the defect.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut released = false;
        while Instant::now() < deadline {
            match probe.try_lock_exclusive() {
                Ok(()) => {
                    released = true;
                    probe.unlock().unwrap();
                    break;
                }
                Err(error) => assert_eq!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock,
                    "the probe lock failed for a reason other than contention: {error}"
                ),
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        // Reap the child on both paths, so a failing run cannot leave a parked
        // process holding the temporary lock.
        let _ = unsafe { libc::close(park[1]) };
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(child, &mut status, 0) },
            child,
            "the child must be reaped"
        );
        assert!(
            released,
            "the forked child kept {} locked after its owner released it",
            path.display()
        );
        let _ = unsafe { libc::close(report_read) };
    }
}
