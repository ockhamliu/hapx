//! The client-driven file watcher: the mapping from
//! `workspace/didChangeWatchedFiles` onto the analysis layer's
//! [`WatchedChange`] batch, the bounded [`WatchBatcher`] policy, and the dynamic
//! registration that asks the client to send events.
//!
//! Nothing here reads the filesystem. A notification becomes events, the batcher
//! merges them, and the state owner applies one flush as **one** atomic input
//! transaction
//! ([`AnalysisHost::apply_watched_changes`](crate::analysis::host::AnalysisHost::apply_watched_changes)).
//! A URI that is not a `file:` URI (`untitled:`, an in-memory buffer, a virtual
//! document) names no path this server can observe and is dropped.
//!
//! # A run of notifications is one bounded observation window
//!
//! One notification is one batch, but a client controls how many it sends, and
//! each flush would otherwise get its own `LoadBudget` and `SeamMemo` — N flushes
//! would buy N × `max_files` provider reads on the state-owner thread. The loop
//! therefore feeds every notification into a [`WatchBatcher`], which merges
//! events until a **deadline**, a **hard cap on distinct pending paths**, a
//! **message barrier**, a **reload** or **shutdown** decides to flush. The
//! batch's last-write-wins rule decides a path named twice, and every event is
//! kept (or counted when the bounded pending set cannot hold it), so nothing is
//! dropped to make a run cheaper.
//!
//! # A pure state machine with injected time
//!
//! [`WatchBatcher`] never reads a clock: every entry point takes the current
//! [`WatchTick`]. The loop supplies
//! [`MonotonicClock`](super::MonotonicClock)'s reading; tests supply a
//! hand-advanced fake, so there is no wall-clock dependence and no test sleeps.
//!
//! The bounds are the named [`WatchPolicy`] defaults: a 75 ms deadline, at most
//! 4096 distinct pending paths, at most 4 cap-sized flushes, and a **session
//! ledger** of at most 4096 automatic windows before the policy **degrades**. The
//! ledger bounds a client that paces many small windows below the pending cap:
//! every automatic window spends it, whatever its size. A degraded policy stops
//! applying events automatically, keeps the pending set bounded, and requires
//! `arkts/reloadProject` to recover
//! ([`AnalysisHost::mark_watcher_degraded`](crate::analysis::host::AnalysisHost::mark_watcher_degraded)).
//! A successful reload resets the policy (including the ledger) and clears the
//! host's degraded fact; a failed reload keeps both.
//!
//! # Registration is gated and best-effort
//!
//! Dynamic registration is sent **only** when the client advertises
//! `workspace.didChangeWatchedFiles.dynamicRegistration == true` (a missing
//! capability, an explicit `false`, and a client that does not speak the
//! capability all answer "do not register"). It is sent once, after the client
//! acknowledges `initialize`, and tracked by [`WatcherRegistration`]: a success
//! marks the watcher registered, and a refusal or error degrades the session to
//! "no watcher" with **one** bounded trace. A duplicate or late response, no
//! response, and a session that ends while the request is unanswered have the
//! same consequence as a refusal — nothing blocks or is retained, and the session
//! keeps serving. A client without `client/registerCapability` answers
//! `MethodNotFound` and keeps working: the notification path does not depend on
//! the registration, and
//! [`AnalysisHost::apply_watched_changes`](crate::analysis::host::AnalysisHost::apply_watched_changes)
//! accepts an unregistered notification.
//!
//! A client that never sends the notification leaves the server as before: the
//! last explicit load is the last observation, and `arkts/reloadProject` refreshes
//! it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use lsp_server::{Request, RequestId, Response};

use crate::analysis::host::{WatchedChange, WatchedChangeKind};
use crate::base_db::path_key;
use crate::text::uri_to_path;

/// The source extensions the analysis layer parses, plus every configuration
/// extension: every HarmonyOS manifest lives on `*.json5`, while resource
/// declarations (`resources/<variant>/element/*.json`) and profile payloads are
/// usually `*.json`. A `.jsonc` document is the editor's own JSONC support, not
/// a HarmonyOS configuration route, so it is not watched. Watching
/// only a subset would miss part of the configuration surface. Each pattern
/// asks for creations, changes and deletions alike (see
/// [`WATCHED_FILE_KINDS`]), because a deletion is as much an observation as a
/// write.
pub const WATCHED_FILE_GLOBS: &[&str] =
    &["**/*.ets", "**/*.ts", "**/*.js", "**/*.json", "**/*.json5"];

/// The `client/registerCapability` request method.
const REGISTER_CAPABILITY: &str = "client/registerCapability";
const UNREGISTER_CAPABILITY: &str = "client/unregisterCapability";

/// The `workspace/didChangeWatchedFiles` notification method.
pub const DID_CHANGE_WATCHED_FILES: &str = "workspace/didChangeWatchedFiles";

/// The registration id the client sees, and the id reserved for the
/// registration **request** so that a response to it is recognisable to
/// [`WatcherRegistration`].
const WATCHER_REGISTRATION_ID: &str = "arkts-watched-files";
const WATCHER_REGISTRATION_REQUEST: &str = "arkts-watched-files-registration";

/// A monotonic reading in the batcher's own unit: milliseconds from an origin
/// the caller chooses. Every [`WatchBatcher`] entry point takes one, so the
/// policy is pure state over injected time and a test drives it with a fake
/// clock instead of sleeping.
pub type WatchTick = u64;

/// The named bounds of the watcher policy.
///
/// The defaults are the delivery values: a client can buy at
/// most [`max_full_flushes`](Self::max_full_flushes) cap-sized observations and
/// at most [`max_session_windows`](Self::max_session_windows) automatic
/// observations of any size before the policy degrades, and the bounded pending
/// set can never exceed [`max_pending_paths`](Self::max_pending_paths) distinct
/// paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchPolicy {
    /// How long the first pending event waits for company before a flush. The
    /// deadline is armed by the event that finds the pending set empty and is
    /// **not** moved by later events, so a burst cannot postpone its own flush
    /// indefinitely.
    pub debounce_ms: WatchTick,
    /// The hard cap on distinct pending paths. A distinct path that arrives
    /// while the set is full forces an early flush (or, once the flush budget
    /// is spent, degrades the policy) rather than growing the set past this.
    pub max_pending_paths: usize,
    /// How many cap-sized flushes may be bought before the policy degrades.
    /// A cap-sized window spends this budget **and** one unit of
    /// [`max_session_windows`](Self::max_session_windows).
    pub max_full_flushes: usize,
    /// The session ledger: how many **automatic** observation windows may be
    /// bought before the policy degrades, whatever their size. This is what
    /// bounds a client that paces many small windows below
    /// [`max_pending_paths`](Self::max_pending_paths): each such window spends
    /// one unit, so the session cannot buy one flush per window forever.
    ///
    /// The session's boundary flushes — a reload or a shutdown — are not
    /// charged (see [`spends_session_ledger`]): they apply the events the
    /// client already reported so the session does not end with a silent loss.
    /// Only a successful reload resets the ledger (see [`WatchBatcher::reset`]).
    pub max_session_windows: usize,
}

impl WatchPolicy {
    /// The default debounce deadline in milliseconds.
    pub const DEFAULT_DEBOUNCE_MS: WatchTick = 75;
    /// The default cap on distinct pending paths.
    pub const DEFAULT_MAX_PENDING_PATHS: usize = 4096;
    /// The default cap on cap-sized flushes bought before degradation.
    pub const DEFAULT_MAX_FULL_FLUSHES: usize = 4;
    /// The default session ledger: automatic observation windows bought before
    /// degradation.
    ///
    /// Every window is one `LoadBudget` on the state-owner thread, so this is
    /// the session's whole automatic-observation bound. At the 75 ms debounce a
    /// client must pace back-to-back windows for at least ~5 minutes to spend
    /// it, and an idle stretch does not replenish it — only an explicit
    /// `arkts/reloadProject` does.
    pub const DEFAULT_MAX_SESSION_WINDOWS: usize = 4096;
}

impl Default for WatchPolicy {
    fn default() -> WatchPolicy {
        WatchPolicy {
            debounce_ms: WatchPolicy::DEFAULT_DEBOUNCE_MS,
            max_pending_paths: WatchPolicy::DEFAULT_MAX_PENDING_PATHS,
            max_full_flushes: WatchPolicy::DEFAULT_MAX_FULL_FLUSHES,
            max_session_windows: WatchPolicy::DEFAULT_MAX_SESSION_WINDOWS,
        }
    }
}

/// Why a flush happened. Every trigger has a name so a trace or a test can say
/// which rule fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchFlushTrigger {
    /// The debounce deadline came due.
    Deadline,
    /// A distinct path arrived while the pending set was at its cap: the set is
    /// flushed early so it never grows past [`WatchPolicy::max_pending_paths`].
    HardCap,
    /// A message that is not a watcher notification arrived: pending events are
    /// applied first so a request observes every event queued before it.
    Barrier,
    /// `arkts/reloadProject` is about to re-observe the project.
    Reload,
    /// The client asked the server to shut down.
    Shutdown,
}

/// Whether `trigger` spends the session window ledger.
///
/// [`Reload`](WatchFlushTrigger::Reload) and
/// [`Shutdown`](WatchFlushTrigger::Shutdown) are the session's **boundary**
/// flushes: they apply the events the client already reported so the session
/// does not re-observe or end with them silently unapplied. Neither can be
/// repeated to buy more automatic work (a reload resets the ledger, a shutdown
/// ends the session), so neither is charged.
fn spends_session_ledger(trigger: WatchFlushTrigger) -> bool {
    !matches!(
        trigger,
        WatchFlushTrigger::Reload | WatchFlushTrigger::Shutdown
    )
}

/// The budget one window request has spent, which is why the policy degraded.
///
/// The reason is what the one bounded trace names, so a reader can tell a
/// client that flooded the pending set from one that paced the whole session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchBudget {
    /// The cap-sized flush budget ([`WatchPolicy::max_full_flushes`]).
    CapSizedFlushes,
    /// The session window ledger ([`WatchPolicy::max_session_windows`]).
    SessionWindows,
}

/// One batch the policy released: the events to apply, in stable path order,
/// each path carrying its **last** event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchFlush {
    /// Which rule released this batch.
    pub trigger: WatchFlushTrigger,
    /// Distinct pending paths, sorted, by their last event.
    pub changes: Vec<WatchedChange>,
}

/// What one [`WatchBatcher`] step decided.
///
/// Both entry points ([`WatchBatcher::enqueue`] and [`WatchBatcher::flush`])
/// return this, so the caller handles a released batch and a degradation the
/// same way whichever rule produced them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchOutcome {
    /// Batches that must be applied now, in order. A single notification that
    /// overflows the cap more than once yields more than one.
    pub flushes: Vec<WatchFlush>,
    /// Exactly one bounded trace, present **iff** this step degraded the
    /// policy. The caller sends it once and marks the project incomplete.
    pub degradation: Option<String>,
}

impl WatchOutcome {
    /// Whether this step decided nothing at all.
    pub fn is_empty(&self) -> bool {
        self.flushes.is_empty() && self.degradation.is_none()
    }
}

/// The watched-file policy: a bounded, deterministic merge of client-reported
/// filesystem events with an injected clock.
///
/// # What it guarantees
///
/// * **Last event wins per path.** A path named 100 times plans once, by its
///   last event; `Created -> Changed -> Deleted` ends as `Deleted`.
/// * **Stable ordering.** A flush's events are sorted by normalized path, so
///   the batch's result does not depend on client ordering.
/// * **A hard path cap.** `pending.len()` never exceeds
///   [`WatchPolicy::max_pending_paths`]; an overflow flushes early.
/// * **A hard flush budget.** At most [`WatchPolicy::max_full_flushes`]
///   cap-sized flushes are bought before the policy degrades.
/// * **A session window ledger.** At most
///   [`WatchPolicy::max_session_windows`] automatic windows are bought per
///   session, whatever their size, so pacing small windows below the pending
///   cap is bounded exactly like flooding the cap. A degraded policy buys no
///   further automatic window; it holds a bounded pending set, and only
///   [`reset`](Self::reset) (a successful reload) clears it.
/// * **No silent loss.** Everything the policy cannot hold is counted, and the
///   one degradation trace says so and names the recovery.
#[derive(Debug, Clone)]
pub struct WatchBatcher {
    policy: WatchPolicy,
    /// Normalized path → last event kind, in stable path order.
    pending: BTreeMap<PathBuf, WatchedChangeKind>,
    /// The tick the next deadline flush is due, armed by the first event of an
    /// empty pending set and never moved while events keep arriving.
    deadline: Option<WatchTick>,
    /// Cap-sized flushes bought since the last [`reset`](Self::reset).
    full_flushes: usize,
    /// The session ledger: automatic windows bought since the last
    /// [`reset`](Self::reset). One unit of this is what [`flush`](Self::flush)
    /// spends per automatic window, and what
    /// [`max_session_windows`](WatchPolicy::max_session_windows) bounds.
    session_windows: usize,
    /// The policy stopped flushing automatically and requires a reload.
    degraded: bool,
    /// Events the bounded pending set could not hold (distinct paths after
    /// degradation, or the path that overflowed a spent budget).
    unapplied_paths: usize,
    /// Windows taken since construction (a measurement that survives
    /// [`reset`](Self::reset), never a decision).
    flushes: usize,
}

impl WatchBatcher {
    /// A batcher with `policy` and no pending events.
    ///
    /// A zero [`max_pending_paths`](WatchPolicy::max_pending_paths) is
    /// normalized to one: the contract is that the pending map never exceeds
    /// the cap, and a cap of zero could only be honoured by holding nothing at
    /// all, which is what degradation already expresses.
    pub fn new(policy: WatchPolicy) -> WatchBatcher {
        let policy = WatchPolicy {
            max_pending_paths: policy.max_pending_paths.max(1),
            ..policy
        };
        WatchBatcher {
            policy,
            pending: BTreeMap::new(),
            deadline: None,
            full_flushes: 0,
            session_windows: 0,
            degraded: false,
            unapplied_paths: 0,
            flushes: 0,
        }
    }

    /// The bounds this batcher enforces.
    pub fn policy(&self) -> WatchPolicy {
        self.policy
    }

    /// Distinct paths currently held.
    pub fn pending_paths(&self) -> usize {
        self.pending.len()
    }

    /// Whether anything is held.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// The tick the next deadline flush is due, or `None` when nothing is
    /// pending or the policy is degraded.
    pub fn deadline(&self) -> Option<WatchTick> {
        if self.degraded { None } else { self.deadline }
    }

    /// Whether the deadline has come due at `now`.
    pub fn is_due(&self, now: WatchTick) -> bool {
        self.deadline.is_some_and(|deadline| now >= deadline)
    }

    /// Whether the policy degraded and now requires `arkts/reloadProject`.
    pub fn is_degraded(&self) -> bool {
        self.degraded
    }

    /// Cap-sized flushes bought since the last successful reload.
    pub fn full_flushes(&self) -> usize {
        self.full_flushes
    }

    /// Automatic observation windows bought since the last successful reload:
    /// the session ledger [`flush`](Self::flush) spends.
    pub fn session_windows(&self) -> usize {
        self.session_windows
    }

    /// How many automatic observation windows the session may still buy before
    /// the policy degrades. Zero means the next automatic window request
    /// degrades instead of flushing.
    pub fn remaining_session_windows(&self) -> usize {
        self.policy
            .max_session_windows
            .saturating_sub(self.session_windows)
    }

    /// Windows taken since construction: a measurement that survives
    /// [`reset`](Self::reset), never a decision. It includes the boundary
    /// flushes (reload and shutdown), which the ledger does not charge.
    pub fn flushes(&self) -> usize {
        self.flushes
    }

    /// Distinct paths the bounded pending set could not hold because the policy
    /// was degraded. Never a silent loss: the degradation trace reports it.
    pub fn unapplied_paths(&self) -> usize {
        self.unapplied_paths
    }

    /// Merge `changes` into the pending set at tick `now`, returning the flushes
    /// the hard cap forced and the one degradation trace, if any.
    ///
    /// A path already pending is updated in place (last event wins) and never
    /// grows the set. A new distinct path at the cap forces an early
    /// [`WatchFlushTrigger::HardCap`] flush; when the one budget rule
    /// ([`spent_budget`](Self::spent_budget)) refuses that window, the call
    /// degrades the policy instead and counts the path it cannot hold. While
    /// degraded, every call only updates or (within the cap) extends the
    /// bounded pending set.
    pub fn enqueue(&mut self, now: WatchTick, changes: &[WatchedChange]) -> WatchOutcome {
        let mut outcome = WatchOutcome::default();
        for change in changes {
            let key = path_key(&change.path);
            // Last event wins: a path already pending is updated in place and
            // never grows the set.
            if let Some(slot) = self.pending.get_mut(&key) {
                *slot = change.kind;
                continue;
            }
            if self.pending.len() >= self.policy.max_pending_paths {
                if self.degraded {
                    // The bounded set is full and the policy is degraded: the
                    // path is counted, not held. `unapplied_paths` is how the
                    // trace accounts for it, so this is an honest drop.
                    self.unapplied_paths += 1;
                    continue;
                }
                // A cap-sized window is the only way to make room. `flush` is
                // the one place a window is bought, so it is also where the
                // budget rule can refuse it (and degrade the policy).
                let released = self.flush(WatchFlushTrigger::HardCap);
                if released.flushes.is_empty() {
                    // Refused: the policy degraded instead of taking another
                    // cap-sized window, and the pending set is held (not
                    // grown) until a reload supersedes it.
                    self.unapplied_paths += 1;
                    outcome.degradation = released.degradation;
                    continue;
                }
                outcome.flushes.extend(released.flushes);
            }
            self.pending.insert(key, change.kind);
        }
        self.arm_deadline(now);
        outcome
    }

    /// Return `changes` to the pending set, as if they had just been enqueued.
    ///
    /// A batch the policy released is **owned** by the step applying it: it is
    /// out of the pending set from the moment [`flush`](Self::flush) returns it
    /// until the host publishes it, and that step is the only place it exists.
    /// A step that unwound between those two points would otherwise drop the
    /// client's observations silently — the one loss this policy is not allowed
    /// to make, since every other refusal is reported.
    ///
    /// The requeue goes through the same merge the enqueue does: last event
    /// wins, a path already pending never grows the set, and a distinct path past
    /// the cap is **counted** into [`unapplied_paths`](Self::unapplied_paths)
    /// rather than held. It does not buy a window to make room — the caller is
    /// recovering, not observing, and a flush here would publish from a state
    /// the caller's own step may have left inconsistent — so a requeue stays
    /// inside the same bound the enqueue had and reports what it could not hold
    /// through the ledger the degradation trace already accounts for. The
    /// deadline is re-armed, because these events have not been observed yet.
    pub fn requeue(&mut self, now: WatchTick, changes: &[WatchedChange]) -> usize {
        let mut returned = 0;
        for change in changes {
            let key = path_key(&change.path);
            if let Some(slot) = self.pending.get_mut(&key) {
                *slot = change.kind;
                returned += 1;
                continue;
            }
            if self.pending.len() >= self.policy.max_pending_paths {
                self.unapplied_paths += 1;
                continue;
            }
            self.pending.insert(key, change.kind);
            returned += 1;
        }
        self.arm_deadline(now);
        returned
    }

    /// Buy one observation window under `trigger`, or degrade instead when a
    /// budget is spent.
    ///
    /// Returns the one released batch, or the one degradation the request
    /// caused in its place. A degraded policy holds its pending set instead of
    /// buying another observation: only [`reset`](Self::reset), after a
    /// successful `arkts/reloadProject`, clears it.
    ///
    /// A [`WatchFlushTrigger::HardCap`] window spends a unit of **both** the
    /// cap-sized flush budget and the session ledger; a smaller automatic
    /// window spends only the session ledger. A boundary window
    /// ([`Reload`](WatchFlushTrigger::Reload)/[`Shutdown`](WatchFlushTrigger::Shutdown))
    /// is never refused and never charged (see [`spends_session_ledger`]), so
    /// the events the client already reported are applied before the session
    /// re-observes or ends. Nothing else resets either budget: a deadline or
    /// barrier flush between two cap-sized flushes must not let a client buy
    /// unlimited observations, so only [`reset`](Self::reset) clears them.
    pub fn flush(&mut self, trigger: WatchFlushTrigger) -> WatchOutcome {
        let mut outcome = WatchOutcome::default();
        if self.degraded || self.pending.is_empty() {
            self.deadline = None;
            return outcome;
        }
        if let Some(budget) = self.spent_budget(trigger) {
            outcome.degradation = self.degrade(budget);
            return outcome;
        }
        let changes = std::mem::take(&mut self.pending)
            .into_iter()
            .map(|(path, kind)| WatchedChange::new(path, kind))
            .collect();
        self.deadline = None;
        self.flushes += 1;
        if spends_session_ledger(trigger) {
            self.session_windows += 1;
        }
        if trigger == WatchFlushTrigger::HardCap {
            self.full_flushes += 1;
        }
        outcome.flushes.push(WatchFlush { trigger, changes });
        outcome
    }

    /// Forget the pending set and every bound state: the policy a **successful
    /// reload** leaves behind.
    ///
    /// The reload re-enumerates the project, so the events it supersedes are not
    /// applied; a failed reload does not call this and keeps both the pending
    /// set and the degraded fact. The session ledger is cleared, so the reload
    /// starts a fresh bounded session — the recovery the degradation trace
    /// names.
    pub fn reset(&mut self) {
        self.pending.clear();
        self.deadline = None;
        self.full_flushes = 0;
        self.session_windows = 0;
        self.degraded = false;
        self.unapplied_paths = 0;
    }

    /// The budget this window request has spent, or `None` when the request may
    /// buy its window.
    ///
    /// The **one** rule that decides exhaustion: a cap-sized window needs both
    /// the cap-sized flush budget and the session ledger, every other automatic
    /// window needs the session ledger, and a boundary window is always
    /// allowed. A `HardCap` request that has spent both is reported as the
    /// more specific cap-sized budget, which is the one that fired.
    fn spent_budget(&self, trigger: WatchFlushTrigger) -> Option<WatchBudget> {
        if !spends_session_ledger(trigger) {
            return None;
        }
        if trigger == WatchFlushTrigger::HardCap
            && self.full_flushes >= self.policy.max_full_flushes
        {
            return Some(WatchBudget::CapSizedFlushes);
        }
        if self.session_windows >= self.policy.max_session_windows {
            return Some(WatchBudget::SessionWindows);
        }
        None
    }

    /// Degrade the policy for a spent `budget` and return the one bounded
    /// trace, or `None` when it was already degraded (the trace is sent once
    /// per degradation, not once per refused event).
    fn degrade(&mut self, budget: WatchBudget) -> Option<String> {
        if self.degraded {
            return None;
        }
        self.degraded = true;
        self.deadline = None;
        Some(self.degradation_trace(budget))
    }

    /// The one bounded trace degradation emits. Numbers and constants only, so
    /// the message cannot echo attacker-controlled text.
    fn degradation_trace(&self, budget: WatchBudget) -> String {
        let spent = match budget {
            WatchBudget::CapSizedFlushes => format!(
                "the client's event storm spent the {} allowed cap-sized flush(es) of {} distinct \
                 paths",
                self.policy.max_full_flushes, self.policy.max_pending_paths
            ),
            WatchBudget::SessionWindows => format!(
                "the client paced the session's whole ledger of {} automatic observation window(s)",
                self.policy.max_session_windows
            ),
        };
        format!(
            "the watched-file policy degraded: {spent}, so further events are held in a bounded \
             pending set, the project is marked incomplete, and an explicit reload \
             (`workspace/executeCommand` command `arkts.reloadProject`) is required to recover ({} event(s) could not be held)",
            self.unapplied_paths
        )
    }

    /// Arm the deadline for the first event of a non-empty pending set, and
    /// never move it while events keep arriving.
    fn arm_deadline(&mut self, now: WatchTick) {
        if self.degraded || self.pending.is_empty() {
            self.deadline = None;
        } else if self.deadline.is_none() {
            self.deadline = Some(now.saturating_add(self.policy.debounce_ms));
        }
    }
}

/// The events of one notification as the analysis layer's batch.
///
/// The client's order is preserved and duplicates are kept: which event of a
/// path is decisive is the batcher's policy (its *last* event is, so
/// `[Created(p), Deleted(p)]` withdraws `p`), and dropping or reordering
/// anything here would be a second, conflicting policy. A URI that is not a
/// `file:` URI is dropped, so a caller can compare `params.changes.len()` with
/// the batch it received to see that an event named no workspace path.
pub fn watched_changes(params: &lsp_types::DidChangeWatchedFilesParams) -> Vec<WatchedChange> {
    params
        .changes
        .iter()
        .filter_map(|event| {
            let path = uri_to_path(event.uri.as_str())?;
            Some(WatchedChange::new(path, kind_of(event.typ)))
        })
        .collect()
}

/// The analysis-layer kind of one LSP change type.
///
/// [`lsp_types::FileChangeType`] is an open numeric type, so a value this
/// server does not know is treated as a change: "read it again" is the
/// conservative answer for a path that exists, and the alternative — dropping
/// the event — would silently lose an observation the client did make.
fn kind_of(typ: lsp_types::FileChangeType) -> WatchedChangeKind {
    if typ == lsp_types::FileChangeType::CREATED {
        WatchedChangeKind::Created
    } else if typ == lsp_types::FileChangeType::DELETED {
        WatchedChangeKind::Deleted
    } else {
        WatchedChangeKind::Changed
    }
}

/// Whether the client advertised dynamic `workspace/didChangeWatchedFiles`
/// registration.
///
/// Only an explicit `true` opens the gate: a missing client capability, a
/// missing `workspace`/`didChangeWatchedFiles` object, an explicit `false`, and
/// any client that does not speak the capability at all (its unknown fields are
/// ignored by serde) all answer `false`. The catalog records the same gate
/// (`catalog::WATCHED_FILES_GATE`).
pub fn wants_dynamic_watched_files(capabilities: &lsp_types::ClientCapabilities) -> bool {
    capabilities
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.did_change_watched_files.as_ref())
        .and_then(|watched| watched.dynamic_registration)
        .unwrap_or(false)
}

/// The bounded outcome of the one dynamic watcher registration.
///
/// `Released` is the unload state: the last attached project left
/// the session, so the shared registration is withdrawn and no project watches
/// source files any more. A later project re-arms the gate and registers again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatcherRegistrationState {
    /// The client did not advertise dynamic registration; nothing was sent.
    NotRequested,
    /// The request is in flight; no response has been observed.
    Pending,
    /// The client accepted the registration.
    Registered,
    /// The client refused, answered with an error, or the session ended with
    /// the request unanswered. The session keeps serving and accepts
    /// watched-file notifications.
    Unavailable,
    /// The last attached project was unloaded and the shared registration was
    /// withdrawn. A newly loaded project re-arms it.
    Released,
}

/// The one dynamic `workspace/didChangeWatchedFiles` registration, and what
/// became of it.
///
/// Pure state over injected responses: [`request`](Self::request) hands the
/// request out exactly once, [`observe`](Self::observe) folds in a response, and
/// [`abandon`](Self::abandon) closes a still-unanswered registration when the
/// session ends. The dispatcher performs the send and the trace; every decision
/// lives here, so a unit test drives every branch with no connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatcherRegistration {
    state: WatcherRegistrationState,
    /// Whether the request was handed out. A response for the reserved id is
    /// only ours once it was.
    requested: bool,
    /// Whether the client advertised `relative_pattern_support`. Without it,
    /// relative patterns for an external `tsconfig.json` base cannot be sent;
    /// the refresh contract then depends on the client reporting the path.
    relative_patterns: bool,
}

impl WatcherRegistration {
    /// The registration a client with these capabilities earns: `Pending` when
    /// the dynamic-registration gate is open, `NotRequested` otherwise.
    pub fn for_client(capabilities: &lsp_types::ClientCapabilities) -> WatcherRegistration {
        WatcherRegistration {
            state: if wants_dynamic_watched_files(capabilities) {
                WatcherRegistrationState::Pending
            } else {
                WatcherRegistrationState::NotRequested
            },
            requested: false,
            relative_patterns: capabilities
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.did_change_watched_files.as_ref())
                .and_then(|watched| watched.relative_pattern_support)
                .unwrap_or(false),
        }
    }

    /// The current state.
    pub fn state(&self) -> WatcherRegistrationState {
        self.state
    }

    /// Whether a registration request is in flight.
    pub fn is_pending(&self) -> bool {
        self.state == WatcherRegistrationState::Pending
    }

    /// The registration request, exactly once, or `None` when the gate is
    /// closed or the request was already handed out.
    pub fn request(&mut self) -> Option<Request> {
        self.request_with_external(&[])
    }

    /// The registration request with relative watchers for external
    /// configuration inputs.
    ///
    /// A `tsconfig.json` may extend a base outside the workspace root. A
    /// string glob is relative to the workspace, so those files need a
    /// `RelativePattern` based at the file's own directory. The server sends
    /// them only when the client advertised `relative_pattern_support`; the
    /// client is still free to refuse the registration, which leaves the
    /// session serving but unregistered.
    pub fn request_with_external(&mut self, external: &[PathBuf]) -> Option<Request> {
        if self.requested || self.state != WatcherRegistrationState::Pending {
            return None;
        }
        self.requested = true;
        let external = if self.relative_patterns {
            external
        } else {
            &[]
        };
        Some(watched_files_registration(external))
    }

    /// Withdraw the shared registration because the last attached project left
    /// this session.
    ///
    /// Returns the one `client/unregisterCapability` request when a
    /// registration was actually handed out, and `None` when the gate was
    /// never open. The state becomes `Released`; a response still owed for the
    /// old registration is ignored. The request carries the same id the
    /// registration used, which is what the protocol unregisters by.
    pub fn release(&mut self) -> Option<Request> {
        if !matches!(
            self.state,
            WatcherRegistrationState::Pending | WatcherRegistrationState::Registered
        ) {
            return None;
        }
        self.state = WatcherRegistrationState::Released;
        self.requested.then(unregister_watched_files)
    }

    /// Re-open the gate after [`release`](Self::release) so a newly loaded
    /// project can register again.
    ///
    /// Only a released session re-arms: an initial, registered, refused or
    /// never-requested gate keeps its state. The caller then calls
    /// [`request`](Self::request) as it did after `initialize`.
    pub fn rearm(&mut self) {
        if self.state == WatcherRegistrationState::Released {
            self.state = WatcherRegistrationState::Pending;
            self.requested = false;
        }
    }

    /// Fold in a response.
    ///
    /// A success marks the watcher registered. An error response degrades it to
    /// `Unavailable` and returns the one bounded trace to log; a duplicate or
    /// late response (the state is no longer `Pending`), a response for another
    /// request, and a response that arrives before the request was sent are all
    /// ignored without a trace.
    pub fn observe(&mut self, response: &Response) -> Option<String> {
        if !self.requested || self.state != WatcherRegistrationState::Pending {
            return None;
        }
        if response.id != watcher_registration_id() {
            return None;
        }
        match &response.response_result {
            Ok(_) => {
                self.state = WatcherRegistrationState::Registered;
                None
            }
            Err(error) => {
                self.state = WatcherRegistrationState::Unavailable;
                Some(format!(
                    "the client refused {REGISTER_CAPABILITY} for {DID_CHANGE_WATCHED_FILES} \
                     ({}): the session keeps serving, and watched-file notifications are still \
                     accepted without a registration",
                    error.message
                ))
            }
        }
    }

    /// The session ended with no response to a pending request: degrade to "no
    /// watcher" and retain nothing. A closed gate and an already-settled
    /// registration are unchanged.
    pub fn abandon(&mut self) {
        if self.state == WatcherRegistrationState::Pending {
            self.state = WatcherRegistrationState::Unavailable;
        }
    }
}

/// The reserved id of the registration request, so a response to it is
/// recognisable.
fn watcher_registration_id() -> RequestId {
    RequestId::from(WATCHER_REGISTRATION_REQUEST.to_string())
}

/// Ask the client to watch [`WATCHED_FILE_GLOBS`] under
/// `workspace/didChangeWatchedFiles`.
///
/// The request is built here and sent by the dispatcher through
/// [`WatcherRegistration`], which also tracks the answer. The patterns are the
/// source extensions the analysis layer parses plus every configuration
/// extension, each for creations, changes and deletions alike.
fn watched_files_registration(external: &[PathBuf]) -> Request {
    let mut watchers: Vec<_> = WATCHED_FILE_GLOBS
        .iter()
        .map(|glob| lsp_types::FileSystemWatcher {
            glob_pattern: lsp_types::GlobPattern::String((*glob).to_string()),
            kind: Some(
                lsp_types::WatchKind::Create
                    | lsp_types::WatchKind::Change
                    | lsp_types::WatchKind::Delete,
            ),
        })
        .collect();
    for path in external {
        let Some(parent) = path.parent() else {
            continue;
        };
        let Some(name) = path.file_name() else {
            continue;
        };
        if !parent.is_dir() {
            continue;
        }
        let Ok(base_uri) = crate::text::path_to_uri(parent).parse::<lsp_types::Uri>() else {
            continue;
        };
        watchers.push(lsp_types::FileSystemWatcher {
            glob_pattern: lsp_types::GlobPattern::Relative(lsp_types::RelativePattern {
                base_uri: lsp_types::OneOf::Right(base_uri),
                pattern: name.to_string_lossy().into_owned(),
            }),
            kind: Some(
                lsp_types::WatchKind::Create
                    | lsp_types::WatchKind::Change
                    | lsp_types::WatchKind::Delete,
            ),
        });
    }
    let registration = lsp_types::Registration {
        id: WATCHER_REGISTRATION_ID.to_string(),
        method: DID_CHANGE_WATCHED_FILES.to_string(),
        // Serializing a plain options struct cannot fail; an empty registration
        // is still a registration, so `None` would only lose the patterns.
        register_options: serde_json::to_value(
            lsp_types::DidChangeWatchedFilesRegistrationOptions { watchers },
        )
        .ok(),
    };
    let params = lsp_types::RegistrationParams {
        registrations: vec![registration],
    };
    Request::new(
        watcher_registration_id(),
        REGISTER_CAPABILITY.to_string(),
        params,
    )
}

/// Withdraw the shared registration built by [`watched_files_registration`].
///
/// The unregistration names the same id; the client keyed the registration on
/// it, so no registration payload is repeated.
fn unregister_watched_files() -> Request {
    let params = lsp_types::UnregistrationParams {
        unregisterations: vec![lsp_types::Unregistration {
            id: WATCHER_REGISTRATION_ID.to_string(),
            method: DID_CHANGE_WATCHED_FILES.to_string(),
        }],
    };
    Request::new(
        watcher_unregistration_id(),
        UNREGISTER_CAPABILITY.to_string(),
        params,
    )
}

/// The unregistration's own request id, so its answer is never mistaken for a
/// registration answer (both are server-initiated and otherwise unrelated).
fn watcher_unregistration_id() -> RequestId {
    RequestId::from("arkts-watched-files-unregistration".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hand-advanced clock: the only time the batcher is allowed to see.
    /// Nothing in this module sleeps or reads `Instant::now`.
    struct FakeClock {
        now: WatchTick,
    }

    impl FakeClock {
        fn new() -> FakeClock {
            FakeClock { now: 0 }
        }

        fn now(&self) -> WatchTick {
            self.now
        }

        fn advance(&mut self, millis: WatchTick) {
            self.now += millis;
        }
    }

    fn change(path: &str, kind: WatchedChangeKind) -> WatchedChange {
        WatchedChange::new(path, kind)
    }

    /// A policy whose two budget axes are the caller's. The session ledger is
    /// generous unless a test is about it: no test below drains 1024 windows
    /// without asking for the ledger explicitly.
    fn test_policy(max_pending_paths: usize, max_full_flushes: usize) -> WatchPolicy {
        test_policy_with_windows(max_pending_paths, max_full_flushes, 1024)
    }

    /// [`test_policy`] with an explicit session window ledger.
    fn test_policy_with_windows(
        max_pending_paths: usize,
        max_full_flushes: usize,
        max_session_windows: usize,
    ) -> WatchPolicy {
        WatchPolicy {
            debounce_ms: 10,
            max_pending_paths,
            max_full_flushes,
            max_session_windows,
        }
    }

    /// The one batch a step released, failing the test when it released none or
    /// more than one.
    fn released(outcome: WatchOutcome) -> WatchFlush {
        let mut flushes = outcome.flushes;
        assert_eq!(flushes.len(), 1, "exactly one batch: {flushes:?}");
        flushes.remove(0)
    }

    /// The one degradation a step caused, failing the test when it caused none.
    fn degraded(outcome: WatchOutcome) -> String {
        assert!(
            outcome.flushes.is_empty(),
            "a refused window releases no batch: {:?}",
            outcome.flushes
        );
        outcome
            .degradation
            .expect("a refused window degrades the policy")
    }

    fn notification(
        events: Vec<(&str, lsp_types::FileChangeType)>,
    ) -> lsp_types::DidChangeWatchedFilesParams {
        lsp_types::DidChangeWatchedFilesParams {
            changes: events
                .into_iter()
                .map(|(uri, typ)| lsp_types::FileEvent {
                    uri: uri.parse().expect("valid URI"),
                    typ,
                })
                .collect(),
        }
    }

    /// 100 events for one path plan exactly one change, decided by the last
    /// event. This is the acceptance's head-line case, with the fake clock
    /// supplying every tick.
    #[test]
    fn a_hundred_events_for_one_path_plan_one_final_change() {
        let mut clock = FakeClock::new();
        let mut batcher = WatchBatcher::new(test_policy(64, 4));
        let events: Vec<WatchedChange> = (0..100)
            .map(|_| change("/p/a.ets", WatchedChangeKind::Changed))
            .collect();
        let outcome = batcher.enqueue(clock.now(), &events);
        assert!(
            outcome.is_empty(),
            "one path cannot overflow the cap: {outcome:?}"
        );
        assert_eq!(batcher.pending_paths(), 1);

        clock.advance(9);
        assert!(
            !batcher.is_due(clock.now()),
            "the deadline has not come due"
        );
        clock.advance(1);
        assert!(batcher.is_due(clock.now()), "10 ms is the deadline");

        let flush = released(batcher.flush(WatchFlushTrigger::Deadline));
        assert_eq!(flush.changes.len(), 1, "one final change");
        assert_eq!(flush.changes[0].path, PathBuf::from("/p/a.ets"));
        assert_eq!(batcher.pending_paths(), 0);
        assert_eq!(batcher.flushes(), 1);
    }

    /// `Created -> Changed -> Deleted` for one path ends as `Deleted`.
    #[test]
    fn created_then_changed_then_deleted_ends_deleted() {
        let mut batcher = WatchBatcher::new(test_policy(64, 4));
        let outcome = batcher.enqueue(
            0,
            &[
                change("/p/a.ets", WatchedChangeKind::Created),
                change("/p/a.ets", WatchedChangeKind::Changed),
                change("/p/a.ets", WatchedChangeKind::Deleted),
            ],
        );
        assert!(outcome.is_empty());
        let flush = released(batcher.flush(WatchFlushTrigger::Deadline));
        assert_eq!(
            flush.changes,
            vec![change("/p/a.ets", WatchedChangeKind::Deleted)]
        );
    }

    /// A flush is stable: its events are sorted by normalized path, so the
    /// client's order cannot change the batch's result.
    #[test]
    fn a_flush_is_sorted_by_path() {
        let mut batcher = WatchBatcher::new(test_policy(64, 4));
        batcher.enqueue(
            0,
            &[
                change("/p/c.ets", WatchedChangeKind::Changed),
                change("/p/a.ets", WatchedChangeKind::Created),
                change("/p/b.ets", WatchedChangeKind::Deleted),
            ],
        );
        let flush = released(batcher.flush(WatchFlushTrigger::Barrier));
        let paths: Vec<PathBuf> = flush.changes.iter().map(|c| c.path.clone()).collect();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/p/a.ets"),
                PathBuf::from("/p/b.ets"),
                PathBuf::from("/p/c.ets")
            ]
        );
    }

    /// 4097 distinct paths never let the pending map exceed 4096: the 4097th
    /// forces an early flush, and the batch that flush carries is cap-sized.
    #[test]
    fn a_path_over_the_cap_forces_an_early_flush_and_the_map_stays_bounded() {
        let cap = WatchPolicy::DEFAULT_MAX_PENDING_PATHS;
        let mut batcher = WatchBatcher::new(WatchPolicy {
            max_full_flushes: 8,
            ..Default::default()
        });
        let mut flushes: Vec<WatchFlush> = Vec::new();
        let mut observed_max = 0usize;
        for index in 0..(cap + 1) {
            let path = format!("/p/f{index:05}.ets");
            let next = batcher.enqueue(0, &[change(&path, WatchedChangeKind::Changed)]);
            flushes.extend(next.flushes);
            observed_max = observed_max.max(batcher.pending_paths());
        }
        assert_eq!(
            observed_max, cap,
            "the pending map never exceeds the cap while one path over it arrives"
        );
        assert_eq!(flushes.len(), 1, "the 4097th path flushed early");
        assert_eq!(flushes[0].trigger, WatchFlushTrigger::HardCap);
        assert_eq!(
            flushes[0].changes.len(),
            cap,
            "the early flush carries exactly the cap-sized set"
        );
        assert_eq!(batcher.pending_paths(), 1, "and holds the overflow path");
        assert_eq!(batcher.full_flushes(), 1);
        assert_eq!(
            batcher.session_windows(),
            1,
            "a cap-sized window spends one unit of the session ledger too"
        );
        assert!(!batcher.is_degraded());
    }

    /// A storm of cap-sized flushes stops at the configured budget and then
    /// degrades exactly once: no further flush is taken, the pending set stays
    /// bounded, and the held paths are counted rather than silently dropped.
    #[test]
    fn the_flush_budget_is_spent_once_and_then_the_policy_degrades_once() {
        let policy = test_policy(4, 2);
        let mut batcher = WatchBatcher::new(policy);
        let mut flushes = 0usize;
        let mut traces = 0usize;
        // Two cap-sized flushes, then one more path that would need a third.
        for index in 0..(policy.max_pending_paths * (policy.max_full_flushes + 1) + 1) {
            let path = format!("/p/f{index:05}.ets");
            let outcome = batcher.enqueue(0, &[change(&path, WatchedChangeKind::Changed)]);
            flushes += outcome.flushes.len();
            if let Some(trace) = &outcome.degradation {
                traces += 1;
                assert!(
                    trace.contains("arkts.reloadProject"),
                    "the one trace names the recovery: {trace}"
                );
            }
        }
        assert_eq!(flushes, policy.max_full_flushes, "the budget is exact");
        assert_eq!(traces, 1, "degradation is announced exactly once");
        assert!(batcher.is_degraded());
        assert_eq!(
            batcher.deadline(),
            None,
            "a degraded policy buys no deadline"
        );

        // Every later event is held or counted, never applied and never
        // announced a second time.
        let after = batcher.enqueue(0, &[change("/p/later.ets", WatchedChangeKind::Created)]);
        assert!(after.is_empty(), "a degraded policy takes no flush");
        assert!(after.degradation.is_none(), "and does not repeat the trace");
        assert!(batcher.pending_paths() <= policy.max_pending_paths);
    }

    /// A degraded policy never grows its pending map past the cap, whatever the
    /// client sends.
    #[test]
    fn a_degraded_policy_holds_at_most_the_cap() {
        let policy = test_policy(3, 1);
        let mut batcher = WatchBatcher::new(policy);
        // One cap-sized flush, then degrade on the next overflow.
        for index in 0..(policy.max_pending_paths * 2 + 1) {
            let path = format!("/p/f{index:05}.ets");
            batcher.enqueue(0, &[change(&path, WatchedChangeKind::Changed)]);
        }
        assert!(batcher.is_degraded());
        assert!(batcher.pending_paths() <= policy.max_pending_paths);
        for index in 0..100 {
            let path = format!("/p/g{index:05}.ets");
            batcher.enqueue(0, &[change(&path, WatchedChangeKind::Changed)]);
            assert!(
                batcher.pending_paths() <= policy.max_pending_paths,
                "the pending map stays bounded while degraded"
            );
        }
        assert!(batcher.unapplied_paths() > 0, "unheld events are counted");
    }

    /// A successful reload's reset clears the pending set, both flush budgets
    /// and the degraded fact.
    #[test]
    fn a_reset_clears_every_bound() {
        let policy = test_policy(2, 1);
        let mut batcher = WatchBatcher::new(policy);
        for index in 0..16 {
            let path = format!("/p/f{index:05}.ets");
            batcher.enqueue(0, &[change(&path, WatchedChangeKind::Changed)]);
        }
        assert!(batcher.is_degraded());
        assert!(batcher.session_windows() > 0, "the session ledger is spent");
        batcher.reset();
        assert!(!batcher.is_degraded());
        assert_eq!(batcher.pending_paths(), 0);
        assert_eq!(batcher.full_flushes(), 0);
        assert_eq!(batcher.session_windows(), 0);
        assert_eq!(
            batcher.remaining_session_windows(),
            policy.max_session_windows
        );
        assert_eq!(batcher.deadline(), None);
    }

    /// The deadline is armed by the first event and is not moved by later ones,
    /// so a continuous burst still flushes at a bounded time.
    #[test]
    fn later_events_do_not_postpone_the_deadline() {
        let mut clock = FakeClock::new();
        let mut batcher = WatchBatcher::new(test_policy(64, 4));
        batcher.enqueue(
            clock.now(),
            &[change("/p/a.ets", WatchedChangeKind::Created)],
        );
        clock.advance(5);
        assert_eq!(
            batcher.deadline(),
            Some(10),
            "the first event armed the deadline"
        );
        batcher.enqueue(
            clock.now(),
            &[change("/p/b.ets", WatchedChangeKind::Created)],
        );
        assert_eq!(
            batcher.deadline(),
            Some(10),
            "a later event did not move it"
        );
    }

    /// An empty batch decides nothing: no pending path, no deadline, no flush.
    #[test]
    fn an_empty_batch_decides_nothing() {
        let mut batcher = WatchBatcher::new(WatchPolicy::default());
        let outcome = batcher.enqueue(0, &[]);
        assert!(outcome.is_empty());
        assert!(batcher.is_empty());
        assert_eq!(batcher.deadline(), None);
        assert!(batcher.flush(WatchFlushTrigger::Deadline).is_empty());
    }

    /// The **cap-sized** flush budget is on cap-sized flushes only; a deadline
    /// flush of a small set spends no unit of it (it does spend one unit of the
    /// session ledger — see the session tests below). It also does not reset the
    /// budget (a client cannot interleave small windows to buy unlimited full
    /// ones).
    #[test]
    fn a_small_flush_neither_costs_nor_resets_the_budget() {
        let policy = test_policy(4, 1);
        let mut batcher = WatchBatcher::new(policy);
        // Spend the one cap-sized flush.
        for index in 0..(policy.max_pending_paths + 1) {
            let path = format!("/p/f{index:05}.ets");
            batcher.enqueue(0, &[change(&path, WatchedChangeKind::Changed)]);
        }
        assert_eq!(batcher.full_flushes(), 1);
        // A small barrier flush must not reset the budget.
        batcher.enqueue(0, &[change("/p/small.ets", WatchedChangeKind::Changed)]);
        batcher.flush(WatchFlushTrigger::Barrier);
        assert_eq!(
            batcher.full_flushes(),
            1,
            "a small flush does not reset the spent budget"
        );
        // The next overflow degrades instead of buying a second full flush.
        let mut traces = 0;
        for index in 0..(policy.max_pending_paths * 2) {
            let path = format!("/p/g{index:05}.ets");
            let outcome = batcher.enqueue(0, &[change(&path, WatchedChangeKind::Changed)]);
            traces += usize::from(outcome.degradation.is_some());
        }
        assert_eq!(traces, 1, "the spent budget degrades on the next overflow");
        assert!(batcher.is_degraded());
    }

    /// The `R1-WATCHER-OBSERVATION` acceptance: a session of paced small windows
    /// is capped.
    ///
    /// A client that keeps its notifications below the pending cap — one event
    /// per debounce window — cannot buy one budget per window for the whole
    /// session: each deadline window spends one unit of the session ledger
    /// ([`WatchPolicy::DEFAULT_MAX_SESSION_WINDOWS`]), the window after the last
    /// one is refused instead of bought, and the refusal degrades the policy
    /// honestly (one bounded trace naming the reload recovery, the event held in
    /// the bounded pending set, no `is_due` deadline).
    ///
    /// The default policy is the one production runs, so the boundary this pins
    /// is the production boundary.
    #[test]
    fn a_session_of_paced_small_windows_is_capped() {
        let policy = WatchPolicy::default();
        let mut clock = FakeClock::new();
        let mut batcher = WatchBatcher::new(policy);
        for index in 0..policy.max_session_windows {
            let path = format!("/p/f{index:05}.ets");
            let outcome =
                batcher.enqueue(clock.now(), &[change(&path, WatchedChangeKind::Changed)]);
            assert!(
                outcome.is_empty(),
                "one small window buys no early flush: {outcome:?}"
            );
            clock.advance(policy.debounce_ms);
            assert!(batcher.is_due(clock.now()), "the deadline is due");
            let released = released(batcher.flush(WatchFlushTrigger::Deadline));
            assert_eq!(
                released.changes.len(),
                1,
                "window {index} carries one change"
            );
        }
        assert_eq!(batcher.flushes(), policy.max_session_windows);
        assert_eq!(batcher.session_windows(), policy.max_session_windows);
        assert_eq!(batcher.remaining_session_windows(), 0);
        assert!(
            !batcher.is_degraded(),
            "the ledger is spent, not yet refused"
        );

        // Window N+1 is refused: the policy degrades instead of buying it, and
        // the event it would have carried is held, never silently dropped.
        let path = "/p/one-more.ets";
        batcher.enqueue(clock.now(), &[change(path, WatchedChangeKind::Changed)]);
        clock.advance(policy.debounce_ms);
        let trace = degraded(batcher.flush(WatchFlushTrigger::Deadline));
        assert!(
            trace.contains("arkts.reloadProject"),
            "the one trace names the recovery: {trace}"
        );
        assert!(
            trace.contains("observation window"),
            "the trace names the spent session ledger, not the cap: {trace}"
        );
        assert!(batcher.is_degraded());
        assert_eq!(batcher.pending_paths(), 1, "the event is held, not dropped");
        assert_eq!(
            batcher.deadline(),
            None,
            "a degraded policy buys no deadline"
        );
        // Every later event only extends or is counted by the bounded set, and
        // the trace is never repeated.
        let after = batcher.enqueue(0, &[change("/p/later.ets", WatchedChangeKind::Created)]);
        assert!(after.is_empty());
        assert!(after.degradation.is_none());
        assert_eq!(batcher.pending_paths(), 2);
    }

    /// A cap-sized window spends a unit of **both** budgets, and the ledger is
    /// the one that can run out first: the refusal then names the session, not
    /// the cap-sized budget.
    #[test]
    fn a_cap_sized_window_spends_the_session_ledger_too() {
        let policy = test_policy_with_windows(2, 8, 2);
        let mut batcher = WatchBatcher::new(policy);
        for window in 0..policy.max_session_windows {
            let mut released = 0usize;
            for index in 0..(policy.max_pending_paths + 1) {
                let path = format!("/p/w{window}f{index:05}.ets");
                released += batcher
                    .enqueue(0, &[change(&path, WatchedChangeKind::Changed)])
                    .flushes
                    .len();
            }
            assert_eq!(released, 1, "window {window} is one cap-sized window");
            assert_eq!(
                batcher.session_windows(),
                window + 1,
                "the cap-sized window spent the ledger"
            );
        }
        assert_eq!(batcher.full_flushes(), 2);
        assert!(!batcher.is_degraded());

        // A third cap-sized window would need a third ledger unit. The
        // cap-sized budget still has room (8), so the session is what ran out.
        let mut traces = Vec::new();
        for index in 0..(policy.max_pending_paths + 1) {
            let path = format!("/p/third{index:05}.ets");
            if let Some(trace) = batcher
                .enqueue(0, &[change(&path, WatchedChangeKind::Changed)])
                .degradation
            {
                traces.push(trace);
            }
        }
        assert_eq!(traces.len(), 1, "degradation is announced exactly once");
        assert!(
            traces[0].contains("observation window"),
            "the session ledger is what ran out: {}",
            traces[0]
        );
        assert!(batcher.is_degraded());
        assert_eq!(
            batcher.full_flushes(),
            2,
            "the cap-sized budget was not the spent one"
        );
    }

    /// A successful reload restores the whole session ledger, so the next
    /// session is bounded exactly like the first: repeated sessions each spend
    /// their ledger, degrade exactly once, and recover by the explicit reload.
    #[test]
    fn a_reload_reset_restores_the_session_ledger_for_the_next_session() {
        let policy = test_policy_with_windows(64, 4, 2);
        let mut clock = FakeClock::new();
        let mut batcher = WatchBatcher::new(policy);
        for session in 0..3 {
            for index in 0..policy.max_session_windows {
                let path = format!("/p/s{session}f{index:05}.ets");
                batcher.enqueue(clock.now(), &[change(&path, WatchedChangeKind::Changed)]);
                clock.advance(policy.debounce_ms);
                released(batcher.flush(WatchFlushTrigger::Deadline));
            }
            assert_eq!(batcher.remaining_session_windows(), 0);

            let path = format!("/p/s{session}-over.ets");
            batcher.enqueue(clock.now(), &[change(&path, WatchedChangeKind::Changed)]);
            clock.advance(policy.debounce_ms);
            let trace = degraded(batcher.flush(WatchFlushTrigger::Deadline));
            assert!(batcher.is_degraded(), "session {session} degraded");
            assert!(
                trace.contains("observation window"),
                "session {session}: {trace}"
            );

            // The explicit recovery: a successful reload's reset clears the
            // pending set, the degraded fact and the ledger.
            batcher.reset();
            assert!(!batcher.is_degraded());
            assert_eq!(batcher.pending_paths(), 0);
            assert_eq!(batcher.session_windows(), 0);
            assert_eq!(
                batcher.remaining_session_windows(),
                policy.max_session_windows
            );
        }
    }

    /// `Reload` and `Shutdown` are the session's boundary flushes: they apply
    /// the events the client already reported even when the ledger is spent,
    /// and they are not charged for it.
    ///
    /// This is what keeps recovery and shutdown from silently dropping the last
    /// pending events: the session ledger bounds *automatic* windows, not the
    /// one boundary flush that ends a session or starts its recovery.
    #[test]
    fn a_boundary_flush_is_never_refused_and_never_charged() {
        let policy = test_policy_with_windows(64, 4, 1);
        let mut batcher = WatchBatcher::new(policy);
        batcher.enqueue(0, &[change("/p/a.ets", WatchedChangeKind::Changed)]);
        released(batcher.flush(WatchFlushTrigger::Barrier));
        assert_eq!(batcher.session_windows(), 1, "the ledger is spent");

        for trigger in [WatchFlushTrigger::Reload, WatchFlushTrigger::Shutdown] {
            batcher.enqueue(0, &[change("/p/b.ets", WatchedChangeKind::Changed)]);
            let released = batcher.flush(trigger);
            assert_eq!(
                released.flushes.len(),
                1,
                "{trigger:?} applies the pending set"
            );
            assert!(
                released.degradation.is_none(),
                "{trigger:?} does not degrade"
            );
            assert_eq!(
                batcher.session_windows(),
                1,
                "{trigger:?} is not charged to the ledger"
            );
            assert!(!batcher.is_degraded());
        }

        // The automatic ledger is still spent: the next deadline window is the
        // one that degrades.
        batcher.enqueue(0, &[change("/p/c.ets", WatchedChangeKind::Changed)]);
        let trace = degraded(batcher.flush(WatchFlushTrigger::Deadline));
        assert!(trace.contains("observation window"), "{trace}");
    }

    #[test]
    fn file_uris_become_paths_and_other_uris_are_dropped() {
        let batch = watched_changes(&notification(vec![
            ("file:///p/src/main.ets", lsp_types::FileChangeType::CREATED),
            ("untitled:Untitled-1", lsp_types::FileChangeType::CHANGED),
            (
                "file:///p/src/space%20and%20caf%C3%A9.ets",
                lsp_types::FileChangeType::CHANGED,
            ),
            ("file:///p/src/gone.ets", lsp_types::FileChangeType::DELETED),
        ]));
        assert_eq!(
            batch,
            vec![
                WatchedChange::new("/p/src/main.ets", WatchedChangeKind::Created),
                WatchedChange::new("/p/src/space and café.ets", WatchedChangeKind::Changed),
                WatchedChange::new("/p/src/gone.ets", WatchedChangeKind::Deleted),
            ],
            "a non-file URI names no workspace path"
        );
    }

    /// The client's order is preserved, duplicates included: the *last* event
    /// for a path is the one the batcher plans.
    #[test]
    fn the_client_order_is_preserved_and_duplicates_are_kept() {
        let batch = watched_changes(&notification(vec![
            ("file:///p/a.ets", lsp_types::FileChangeType::CREATED),
            ("file:///p/b.ets", lsp_types::FileChangeType::DELETED),
            ("file:///p/a.ets", lsp_types::FileChangeType::DELETED),
        ]));
        assert_eq!(
            batch,
            vec![
                WatchedChange::new("/p/a.ets", WatchedChangeKind::Created),
                WatchedChange::new("/p/b.ets", WatchedChangeKind::Deleted),
                WatchedChange::new("/p/a.ets", WatchedChangeKind::Deleted),
            ]
        );
    }

    #[test]
    fn every_change_type_maps_to_a_kind() {
        assert_eq!(
            kind_of(lsp_types::FileChangeType::CREATED),
            WatchedChangeKind::Created
        );
        assert_eq!(
            kind_of(lsp_types::FileChangeType::CHANGED),
            WatchedChangeKind::Changed
        );
        assert_eq!(
            kind_of(lsp_types::FileChangeType::DELETED),
            WatchedChangeKind::Deleted
        );
    }

    /// The registration names the notification method and asks for all three
    /// kinds on every source extension and on **every** configuration
    /// extension: `*.json5` carries the HarmonyOS manifests and `*.json`
    /// carries the resource declarations (`element/*.json`) and profile
    /// payloads. `*.jsonc` is deliberately absent: it belongs to the editor's
    /// built-in JSONC support, not to this server.
    #[test]
    fn the_registration_covers_sources_and_manifests() {
        let expected = ["**/*.ets", "**/*.ts", "**/*.js", "**/*.json", "**/*.json5"];
        assert_eq!(WATCHED_FILE_GLOBS, expected);
        for manifest in ["build-profile.json5", "oh-package.json5", "module.json5"] {
            assert!(
                WATCHED_FILE_GLOBS
                    .iter()
                    .any(|glob| glob.ends_with(".json5")),
                "{manifest} is covered by the json5 watcher"
            );
        }
        for resource in ["string.json", "color.json", "main_pages.json"] {
            assert!(
                WATCHED_FILE_GLOBS
                    .iter()
                    .any(|glob| glob.ends_with(".json")),
                "{resource} is covered by the json watcher"
            );
        }
        assert!(
            !WATCHED_FILE_GLOBS
                .iter()
                .any(|glob| glob.ends_with(".jsonc")),
            "`.jsonc` is the editor's built-in JSONC support, not a HarmonyOS \
             configuration extension to watch"
        );
        let kinds = lsp_types::WatchKind::Create
            | lsp_types::WatchKind::Change
            | lsp_types::WatchKind::Delete;
        assert_eq!(kinds.bits(), 7, "creations, changes and deletions");
    }

    // --------------------------------------- the registration state machine

    use lsp_types::{
        ClientCapabilities, DidChangeWatchedFilesClientCapabilities, WorkspaceClientCapabilities,
    };

    fn client_with_dynamic_registration(dynamic: Option<bool>) -> ClientCapabilities {
        ClientCapabilities {
            workspace: Some(WorkspaceClientCapabilities {
                did_change_watched_files: Some(DidChangeWatchedFilesClientCapabilities {
                    dynamic_registration: dynamic,
                    relative_pattern_support: None,
                }),
                ..WorkspaceClientCapabilities::default()
            }),
            ..ClientCapabilities::default()
        }
    }

    fn accepted() -> Response {
        Response::new_ok(watcher_registration_id(), serde_json::Value::Null)
    }

    fn refused(message: &str) -> Response {
        Response::new_err(
            watcher_registration_id(),
            lsp_server::ErrorCode::MethodNotFound as i32,
            message.to_string(),
        )
    }

    /// A client that says nothing, an absent capability and an explicit `false`
    /// all close the gate: no registration request is sent, and a late response
    /// cannot open one.
    #[test]
    fn a_missing_or_false_dynamic_registration_sends_nothing() {
        for capabilities in [
            ClientCapabilities::default(),
            client_with_dynamic_registration(None),
            client_with_dynamic_registration(Some(false)),
        ] {
            let mut registration = WatcherRegistration::for_client(&capabilities);
            assert_eq!(registration.state(), WatcherRegistrationState::NotRequested);
            assert!(registration.request().is_none(), "the gate is closed");
            assert!(
                registration.observe(&accepted()).is_none(),
                "a response to a request that was never sent is not ours"
            );
            assert_eq!(registration.state(), WatcherRegistrationState::NotRequested);
        }
    }

    /// An unknown field inside a known capability object does not open the
    /// gate: serde ignores it, and only an explicit `dynamicRegistration: true`
    /// counts.
    #[test]
    fn an_unknown_client_capability_does_not_open_the_gate() {
        let raw = serde_json::json!({
            "workspace": { "didChangeWatchedFiles": { "dynamicRegistrationUnknown": true } },
            "someFutureCapability": { "watcher": true },
        });
        let capabilities: ClientCapabilities =
            serde_json::from_value(raw).expect("unknown fields are ignored");
        assert!(!wants_dynamic_watched_files(&capabilities));
        assert_eq!(
            WatcherRegistration::for_client(&capabilities).state(),
            WatcherRegistrationState::NotRequested
        );
    }

    /// The open gate hands out exactly one request: the reserved id, the
    /// registration method, and the one watcher registration with the server's
    /// globs.
    #[test]
    fn the_open_gate_hands_out_one_registration_request() {
        let mut registration =
            WatcherRegistration::for_client(&client_with_dynamic_registration(Some(true)));
        assert_eq!(registration.state(), WatcherRegistrationState::Pending);
        assert!(registration.is_pending());

        let request = registration.request().expect("the gate is open");
        assert_eq!(request.id, watcher_registration_id());
        assert_eq!(request.method, REGISTER_CAPABILITY);
        assert!(
            registration.request().is_none(),
            "the registration is handed out once"
        );

        let params: lsp_types::RegistrationParams =
            serde_json::from_value(request.params).expect("registration params");
        assert_eq!(params.registrations.len(), 1);
        assert_eq!(params.registrations[0].id, WATCHER_REGISTRATION_ID);
        assert_eq!(params.registrations[0].method, DID_CHANGE_WATCHED_FILES);
        let options: lsp_types::DidChangeWatchedFilesRegistrationOptions = serde_json::from_value(
            params.registrations[0]
                .register_options
                .clone()
                .expect("the registration carries its watchers"),
        )
        .expect("watcher options");
        assert_eq!(options.watchers.len(), WATCHED_FILE_GLOBS.len());
    }

    /// An external `tsconfig.json` base is outside every workspace glob, so a
    /// client that supports relative patterns gets one watcher based at the
    /// base's own directory. A client without that capability gets the
    /// workspace globs only; its refresh depends on the client reporting an
    /// event for the path.
    #[test]
    fn external_config_inputs_get_relative_watchers_only_when_supported() {
        let temp = tempfile::tempdir().expect("external config");
        let base = temp.path().join("base.json");
        std::fs::write(&base, "{}").expect("base file");

        let mut capabilities = client_with_dynamic_registration(Some(true));
        capabilities
            .workspace
            .as_mut()
            .and_then(|workspace| workspace.did_change_watched_files.as_mut())
            .expect("watched files capability")
            .relative_pattern_support = Some(true);
        let mut registration = WatcherRegistration::for_client(&capabilities);
        let request = registration
            .request_with_external(std::slice::from_ref(&base))
            .expect("the gate is open");
        let params: lsp_types::RegistrationParams =
            serde_json::from_value(request.params).expect("registration params");
        let options: lsp_types::DidChangeWatchedFilesRegistrationOptions = serde_json::from_value(
            params.registrations[0]
                .register_options
                .clone()
                .expect("watcher options"),
        )
        .expect("watcher options");
        assert_eq!(options.watchers.len(), WATCHED_FILE_GLOBS.len() + 1);
        assert!(options.watchers.iter().any(|watcher| {
            matches!(
                &watcher.glob_pattern,
                lsp_types::GlobPattern::Relative(relative)
                    if relative.pattern == "base.json"
            )
        }));

        let mut without_relative =
            WatcherRegistration::for_client(&client_with_dynamic_registration(Some(true)));
        let request = without_relative
            .request_with_external(std::slice::from_ref(&base))
            .expect("the gate is open");
        let params: lsp_types::RegistrationParams =
            serde_json::from_value(request.params).expect("registration params");
        let options: lsp_types::DidChangeWatchedFilesRegistrationOptions = serde_json::from_value(
            params.registrations[0]
                .register_options
                .clone()
                .expect("watcher options"),
        )
        .expect("watcher options");
        assert_eq!(
            options.watchers.len(),
            WATCHED_FILE_GLOBS.len(),
            "a client without relative_pattern_support is not sent a pattern it cannot honor"
        );
    }

    /// A success settles the registration, and a duplicate answer changes
    /// nothing.
    #[test]
    fn an_accepted_registration_settles_once() {
        let mut registration =
            WatcherRegistration::for_client(&client_with_dynamic_registration(Some(true)));
        let _ = registration.request();
        assert!(registration.observe(&accepted()).is_none());
        assert_eq!(registration.state(), WatcherRegistrationState::Registered);
        assert!(!registration.is_pending());

        assert!(
            registration.observe(&accepted()).is_none(),
            "a duplicate success has nothing left to report"
        );
        assert_eq!(registration.state(), WatcherRegistrationState::Registered);
    }

    /// An error response degrades with exactly one trace; a duplicate error and
    /// a late success cannot log again or resurrect the watcher.
    #[test]
    fn a_refused_registration_degrades_with_one_trace() {
        let mut registration =
            WatcherRegistration::for_client(&client_with_dynamic_registration(Some(true)));
        let _ = registration.request();
        let trace = registration
            .observe(&refused("dynamic registration is not supported"))
            .expect("the refusal is reported once");
        assert!(
            trace.contains("dynamic registration is not supported"),
            "the trace carries the client's reason: {trace}"
        );
        assert_eq!(registration.state(), WatcherRegistrationState::Unavailable);

        assert!(
            registration.observe(&refused("again")).is_none(),
            "a duplicate refusal is not reported twice"
        );
        assert!(
            registration.observe(&accepted()).is_none(),
            "a late success cannot resurrect a refused registration"
        );
        assert_eq!(registration.state(), WatcherRegistrationState::Unavailable);
    }

    /// A response for another request leaves a pending registration pending.
    #[test]
    fn a_response_for_another_request_is_not_ours() {
        let mut registration =
            WatcherRegistration::for_client(&client_with_dynamic_registration(Some(true)));
        let _ = registration.request();
        let other = Response::new_err(
            RequestId::from("other".to_string()),
            0,
            "unrelated".to_string(),
        );
        assert!(registration.observe(&other).is_none());
        assert_eq!(registration.state(), WatcherRegistrationState::Pending);
    }

    /// Unloading the last attached project withdraws the shared registration
    /// once, and the next project registers again. A session whose
    /// client never advertised dynamic registration is not marked released and
    /// never re-armed into sending a request it never agreed to.
    #[test]
    fn releasing_the_last_consumer_withdraws_the_registration_and_rearms_on_reload() {
        let mut registration =
            WatcherRegistration::for_client(&client_with_dynamic_registration(Some(true)));
        let _ = registration.request();
        assert!(registration.observe(&accepted()).is_none());
        assert_eq!(registration.state(), WatcherRegistrationState::Registered);

        let unregistration = registration.release().expect("the shared watcher closes");
        assert_eq!(unregistration.id, watcher_unregistration_id());
        assert_eq!(unregistration.method, UNREGISTER_CAPABILITY);
        let params: lsp_types::UnregistrationParams =
            serde_json::from_value(unregistration.params).expect("unregistration params");
        assert_eq!(params.unregisterations.len(), 1);
        assert_eq!(params.unregisterations[0].id, WATCHER_REGISTRATION_ID);
        assert_eq!(params.unregisterations[0].method, DID_CHANGE_WATCHED_FILES);
        assert_eq!(registration.state(), WatcherRegistrationState::Released);
        assert!(
            registration.release().is_none(),
            "release is idempotent once withdrawn"
        );
        assert!(
            registration.observe(&accepted()).is_none(),
            "a late registration answer cannot resurrect a released watcher"
        );

        registration.rearm();
        assert_eq!(registration.state(), WatcherRegistrationState::Pending);
        let request = registration
            .request()
            .expect("a new project registers again");
        assert_eq!(request.id, watcher_registration_id());
        assert_eq!(request.method, REGISTER_CAPABILITY);

        let mut closed = WatcherRegistration::for_client(&ClientCapabilities::default());
        assert!(closed.release().is_none());
        assert_eq!(closed.state(), WatcherRegistrationState::NotRequested);
        closed.rearm();
        assert_eq!(closed.state(), WatcherRegistrationState::NotRequested);
    }

    /// A session that ends with the request unanswered degrades to "no
    /// watcher" and retains no pending state; a settled registration and a
    /// closed gate are unchanged by the same call.
    #[test]
    fn an_unanswered_registration_is_abandoned_at_session_end() {
        let mut pending =
            WatcherRegistration::for_client(&client_with_dynamic_registration(Some(true)));
        let _ = pending.request();
        pending.abandon();
        assert_eq!(pending.state(), WatcherRegistrationState::Unavailable);
        assert!(!pending.is_pending());

        let mut registered =
            WatcherRegistration::for_client(&client_with_dynamic_registration(Some(true)));
        let _ = registered.request();
        let _ = registered.observe(&accepted());
        registered.abandon();
        assert_eq!(registered.state(), WatcherRegistrationState::Registered);

        let mut closed = WatcherRegistration::for_client(&ClientCapabilities::default());
        closed.abandon();
        assert_eq!(closed.state(), WatcherRegistrationState::NotRequested);
    }
}
