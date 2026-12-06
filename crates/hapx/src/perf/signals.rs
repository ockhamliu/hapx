// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The capture's SIGINT observation.
//!
//! A report is worth most when the run did **not** finish: a user interrupts a
//! slow command precisely because it is slow. The capture therefore observes
//! `SIGINT` and lets the sampler thread — an ordinary thread, where file I/O and
//! locking are safe — finalise the report, then restores the default
//! disposition and re-raises, so the shell still sees `130` and no script has to
//! learn a second exit contract.
//!
//! # Why this is a second handler and not `crate::interrupt`
//!
//! [`crate::interrupt`] is `hapx check`'s cooperative flag: the checker observes
//! it at its own checkpoints and exits `3` with a partial report. That flag has
//! no "the process is being torn down" meaning, and the check command keeps its
//! documented status. This module owns a *different* question — "was the
//! capture stopped by a signal?" — and only installs its handler when a capture
//! is active, so a run without `--perf-record` keeps the default disposition and
//! starts no thread.
//!
//! A command that installs its own handler later (the checker) replaces this
//! one; its flag is then the one that fires, and the sampler observes it through
//! [`crate::interrupt::interrupted`] instead. In that case the capture is marked
//! interrupted but this module does **not** re-raise: the command still owns its
//! exit status.
//!
//! `SA_RESETHAND` keeps the documented escape hatch: the first Ctrl-C writes a
//! report, and a second one reaches the default disposition and kills the
//! process even while the report is being written.

use std::sync::atomic::{AtomicBool, Ordering};

/// Set by this module's handler. Never cleared: once the user asked to stop, the
/// report says so.
static OBSERVED: AtomicBool = AtomicBool::new(false);

/// Whether this process installed the handler through [`install`].
#[cfg(unix)]
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// The disposition this module replaced, kept for [`restore`].
#[cfg(unix)]
static PREVIOUS: std::sync::Mutex<Option<libc::sigaction>> = std::sync::Mutex::new(None);

/// Whether a `SIGINT` was observed by this module's handler.
pub(crate) fn observed() -> bool {
    OBSERVED.load(Ordering::SeqCst)
}

/// Turn this process's `SIGINT` into a capture-visible flag.
///
/// Returns `true` when this call installed the handler. Off Unix there is no
/// handler with this shape and the answer is `false`: the capture then documents
/// that a Ctrl-C is not wrapped on this platform, instead of claiming a report
/// the process cannot write.
#[cfg(unix)]
pub(crate) fn install() -> bool {
    extern "C" fn on_interrupt(_signal: libc::c_int) {
        // One atomic store, and nothing else: this runs in a signal handler.
        OBSERVED.store(true, Ordering::SeqCst);
    }

    if INSTALLED.swap(true, Ordering::SeqCst) {
        return false;
    }
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: the handler has the C signature `sigaction` expects and performs
    // one atomic store. `SA_RESETHAND` is what makes the documented second
    // Ctrl-C fatal even while the report is being written.
    action.sa_sigaction = on_interrupt as *const () as libc::sighandler_t;
    action.sa_flags = libc::SA_RESETHAND;
    let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers name initialized `sigaction` values; the call only
    // reads `action` and writes `previous`.
    let installed = unsafe { libc::sigaction(libc::SIGINT, &action, &mut previous) } == 0;
    if installed {
        PREVIOUS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(previous);
    } else {
        INSTALLED.store(false, Ordering::SeqCst);
    }
    installed
}

/// Interruption is not implemented off Unix.
#[cfg(not(unix))]
pub(crate) fn install() -> bool {
    false
}

/// Put back the disposition [`install`] replaced, if any. Idempotent.
#[cfg(unix)]
pub(crate) fn restore() {
    let previous = PREVIOUS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(previous) = previous {
        // SAFETY: `previous` is the action the kernel gave us at install time,
        // and re-installing it is exactly undoing that call.
        unsafe {
            libc::sigaction(libc::SIGINT, &previous, std::ptr::null_mut());
        }
    }
}

/// Nothing was installed off Unix, so there is nothing to restore.
#[cfg(not(unix))]
pub(crate) fn restore() {}

/// Restore the disposition and re-raise `SIGINT`, so the process ends by the
/// signal the user sent.
///
/// The fallback exit code is the shell's conventional `128 + 2`; it is only
/// reached if the raise did not terminate the process.
pub(crate) fn terminate_from_sigint() -> ! {
    restore();
    #[cfg(unix)]
    // SAFETY: raising a signal this process may receive is safe; the disposition
    // is the default one restored above, so this terminates the process.
    unsafe {
        libc::raise(libc::SIGINT);
    }
    std::process::exit(130);
}

// The signal *delivery* path is verified end to end by
// `crates/hapx/tests/perf_command.rs::a_real_sigint_is_wrapped_into_a_report`,
// which sends a real `SIGINT` to a real `hapx` child. It deliberately does not
// run here: installing a process-global `SIGINT` handler in the library's test
// binary would race the checker's own handler tests, and a `fork`ed child in a
// multi-threaded harness inherits whatever locks the other tests held. The
// handler's state machine (which reason and which exit code it records) is
// covered hermetically in `perf::tests`.
