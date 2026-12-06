//! Cooperative cancellation: the one shared flag two consumers read at their
//! own checkpoints.
//!
//! This module is the crate's single cancellation primitive. It lives at the
//! crate root — below both consumers — because a token is not a check-run
//! concept or a language-server concept: it is "this work is no longer wanted",
//! and the readers are the ones that decide what that means for them.
//!
//! * **The batch checker.** A [`CheckSession`](crate::check::CheckSession) can
//!   be given a [`CancelToken`] before it exists
//!   ([`CheckSession::new_with_cancellation`]) or after construction
//!   ([`CheckSession::with_cancellation`]). The token is one shared flag, and
//!   the checker reads it at the boundaries it owns: inside project discovery
//!   and the SDK scan the constructor performs, throughout the project load
//!   the run starts with, before planning, at every planning chunk, before
//!   opening each schedule group, before each target of a group, and at the
//!   stage boundaries *inside* one target's diagnosis
//!   A run
//!   whose token is read as set stops walking, prints the diagnostics it
//!   already collected, and reports itself as **cancelled** — an incomplete
//!   report that earns [`EXIT_INTERNAL`](crate::check::EXIT_INTERNAL), never
//!   `0`.
//! * **The language server's request pool.** One token per in-flight request
//!   ([`crate::server::lifecycle::Cancellation`]) is stamped onto the
//!   [`AnalysisSnapshot`](crate::analysis::snapshot::AnalysisSnapshot) a query
//!   answers from; the snapshot's parse entries read it before every file they
//!   load and the diagnostic pipeline reads it between stages
//!   ([`AnalysisSnapshot::cancelled`][cancel-query]), so a running
//!   whole-project scan stops at the next file boundary, and a single file's
//!   check stops at the next stage boundary, instead of at the end. The pooled
//!   executor then answers the request `RequestCanceled`, so the partial result
//!   a stop produced is never presented as an answer.
//!
//! [cancel-query]: crate::analysis::snapshot::AnalysisSnapshot::cancelled
//!
//! # Cancellation is honest, and it is not a read failure
//!
//! A target the token stopped the run from reaching was never asked about, so
//! it is the same kind of fact as a budget stop: it is *not* added to
//! [`CheckReport::unreadable`](crate::check::CheckReport::unreadable), which
//! stays the account of targets the snapshot could not answer for. The
//! distinction is observable: `checked` falls short of `targets`, `cancelled`
//! is `true` in the report (and `"cancelled": true` in JSON), and stderr says
//! how many targets were reached. [`CheckReport::is_complete`] is false, so
//! the exit code is `3`.
//!
//! # Who owns the flag, and who owns the reading
//!
//! This type owns the *semantics*: one flag, read at documented checkpoints,
//! with a report term that follows it. It deliberately owns **no** operating
//! system hook, because the analysis library has no business installing signal
//! handlers — the language server may want its own. The CLI that wants Ctrl-C
//! to cancel a run owns that source and hands the token to the session: the
//! `hapx` CLI installs a SIGINT handler that stores into one `static`, and
//! observes it through [`CancelToken::from_static`].
//!
//! `cancel` is therefore only an atomic store, which is what makes it callable
//! from a signal handler; nothing here allocates, locks or reads the clock.
//!
//! # What cancellation reaches
//!
//! The checkpoints are the boundaries of [`CheckSession::run`]
//! ([`CheckSession::run`][crate::check::CheckSession::run]) and of the group it
//! drives, the **discovery and SDK scan** the cancelling constructor performs
//! (so a token set before or during discovery stops the walk instead of
//! reading a tree nobody will check), the **project load** the run starts with
//! (the host runs it as a build that observes this token, so a stop publishes
//! no generation and the report counts the enumeration the load reached), and
//! the parse entries and stage boundaries of a single target's diagnosis.
//!
//! The two phases that had no checkpoint before 's slices 2 and 3 are
//! therefore covered at their **own** natural boundaries, not by a second
//! cancellation mechanism: discovery reads the same token in the walk and
//! between its phases, the SDK scan reads it per declaration area and per
//! ambient-file batch, and one file's diagnostic pipeline reads it between its
//! stages. The stop is cooperative and bounded by those boundaries, never
//! pre-emptive: a heartbeat that lands inside one stage waits for that stage's
//! next boundary, exactly as a load waits for its next batch.
//!
//! A construct that is **not** reached by a token is not a residual of this
//! module's semantics; it is a boundary the owning loop has not registered
//! yet. The two consumers keep their own sources: the CLI's SIGINT flag is one
//! process-owned token, and each LSP request has its own. The checker never
//! stamps a token onto a host (the LSP's per-request token and the run's token
//! must not become two answers to one question); it stamps the snapshot of the
//! run it is already performing, and the batch reads the same flag at its
//! schedule boundaries.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The one flag a token reads: either the token's own shared flag, or a flag
/// the caller owns (the process's interrupt source).
#[derive(Debug, Clone)]
enum Flag {
    /// A flag the token family owns, shared by every clone.
    Shared(Arc<AtomicBool>),
    /// A caller-owned flag with process lifetime — the shape an operating
    /// system interrupt handler can write without holding a reference into
    /// this crate.
    Static(&'static AtomicBool),
    /// A test-only flag that reads as cancelled from its [`after`]th read on.
    ///
    /// This is how a deterministic test puts the stop at a chosen checkpoint
    /// without a clock, a thread or a sleep: the checkpoint the test means to
    /// stop at is the one that performs the read. It compiles away outside
    /// `cfg(test)`, so production has exactly the two flags above.
    ///
    /// [`after`]: CancelToken::after
    #[cfg(test)]
    Counting(Arc<CountingFlag>),
}

/// The shared state of a [`Flag::Counting`] token.
#[cfg(test)]
#[derive(Debug)]
struct CountingFlag {
    /// `is_cancelled` calls observed so far.
    reads: std::sync::atomic::AtomicUsize,
    /// The read that turns the answer to `true`.
    after: usize,
    /// Set by [`CancelToken::cancel`], exactly like the production flags.
    cancelled: AtomicBool,
}

/// A cooperative cancellation flag, shared by every clone.
///
/// One token can be cloned and cancelled from another thread while a
/// [`CheckSession`](crate::check::CheckSession) holds the original: the clones
/// observe the same flag. A token that is never cancelled is the default, and
/// it is what a session with no [`CheckSession::with_cancellation`] call uses.
///
/// [`CheckSession::with_cancellation`]: crate::check::CheckSession::with_cancellation
#[derive(Debug, Clone)]
pub struct CancelToken {
    flag: Flag,
}

impl CancelToken {
    /// A fresh token nobody has cancelled.
    pub fn new() -> CancelToken {
        CancelToken {
            flag: Flag::Shared(Arc::new(AtomicBool::new(false))),
        }
    }

    /// A token over a caller-owned `'static` flag.
    ///
    /// This is the shape an interrupt source needs: the flag can live in a
    /// `static` that a signal handler writes with a plain atomic store, and
    /// the token reads it without owning it. The flag is never cleared by this
    /// type, so "cancelled" is monotonic for the life of the process.
    ///
    /// `const` so a caller can write its own never-cancelled or
    /// process-interrupt token directly in a `static`/`const` initializer.
    pub const fn from_static(flag: &'static AtomicBool) -> CancelToken {
        CancelToken {
            flag: Flag::Static(flag),
        }
    }

    /// Mark the run cancelled. Idempotent, and visible to every clone
    /// immediately.
    ///
    /// The store is `SeqCst`: the flag is written from a signal handler or
    /// another thread and read by the checker, and the ordering costs nothing
    /// on the paths that matter.
    pub fn cancel(&self) {
        match &self.flag {
            Flag::Shared(flag) => flag.store(true, Ordering::SeqCst),
            Flag::Static(flag) => flag.store(true, Ordering::SeqCst),
            #[cfg(test)]
            Flag::Counting(flag) => flag.cancelled.store(true, Ordering::SeqCst),
        }
    }

    /// Whether the token has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        match &self.flag {
            Flag::Shared(flag) => flag.load(Ordering::SeqCst),
            Flag::Static(flag) => flag.load(Ordering::SeqCst),
            #[cfg(test)]
            Flag::Counting(flag) => {
                if flag.cancelled.load(Ordering::SeqCst) {
                    return true;
                }
                flag.reads.fetch_add(1, Ordering::SeqCst) + 1 >= flag.after
            }
        }
    }
}

#[cfg(test)]
impl CancelToken {
    /// A token that answers `false` to the first `after - 1` reads and `true`
    /// from the `after`th on, so a test can make cancellation arrive at a
    /// chosen **checkpoint** rather than at a wall-clock instant. `after` is
    /// 1-based; `CancelToken::after(1)` is cancelled on the first read.
    ///
    /// This is a test seam, not a second cancellation mechanism: the token is
    /// the same [`CancelToken`], cloned and read through the same
    /// [`is_cancelled`](Self::is_cancelled) every production checkpoint calls.
    pub(crate) fn after(reads: usize) -> CancelToken {
        CancelToken {
            flag: Flag::Counting(Arc::new(CountingFlag {
                reads: std::sync::atomic::AtomicUsize::new(0),
                after: reads.max(1),
                cancelled: AtomicBool::new(false),
            })),
        }
    }

    /// How many `is_cancelled` calls this token has answered. A test reads it
    /// to calibrate a checkpoint index against a full, uncancelled run; `0`
    /// for a production flag, which does not count.
    pub(crate) fn reads(&self) -> usize {
        match &self.flag {
            #[cfg(test)]
            Flag::Counting(flag) => flag.reads.load(Ordering::SeqCst),
            Flag::Shared(_) | Flag::Static(_) => 0,
        }
    }
}

impl Default for CancelToken {
    fn default() -> CancelToken {
        CancelToken::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_token_is_not_cancelled() {
        assert!(!CancelToken::new().is_cancelled());
        assert!(!CancelToken::default().is_cancelled());
    }

    #[test]
    fn every_clone_observes_one_flag() {
        let token = CancelToken::new();
        let observer = token.clone();
        assert!(!observer.is_cancelled());

        token.cancel();

        assert!(token.is_cancelled());
        assert!(observer.is_cancelled(), "a clone observes the same flag");
        // Idempotent: cancelling twice is still cancelled.
        observer.cancel();
        assert!(token.is_cancelled());
    }

    #[test]
    fn a_static_flag_is_the_process_interrupt_source() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        let token = CancelToken::from_static(&FLAG);
        assert!(!token.is_cancelled());

        // What a signal handler does: one atomic store into its own static.
        FLAG.store(true, Ordering::SeqCst);

        assert!(token.is_cancelled());
        let clone = token.clone();
        assert!(clone.is_cancelled(), "clones read the same static");
    }
}
