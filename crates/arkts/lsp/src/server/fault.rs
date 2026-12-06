//! The injected-failure seam the state owner's panic boundary is tested through
//! (design §8.4).
//!
//! The boundary can only be tested by making it catch a **real** panic, and the
//! places that matter are the ones with no panic of their own: the loop's
//! dispatch, a handler's state-thread half, a watcher batch the policy released,
//! and `analysis::host`'s publication step. Naming a failing step per test would
//! mean an injectable closure threaded through every one of them — production
//! parameterisation for the sake of the test build, and a seam that could be
//! misused.
//!
//! So the seam is **one-armed and per-session**, and it hangs off the state owner
//! thread rather than off `ServerState`: a session runs its loop on one thread
//! (`run` owns it), so a thread-local holds exactly this session's armed failure
//! with no field to initialise, no production parameter to thread, and no race
//! between concurrently running tests. A test sends a `#[cfg(test)]` request, the
//! loop answers it, and the **next** step matching the armed class and stage
//! panics for real. It lives in this module — behind `#[cfg(test)]` in
//! [`super`], so a production build carries no arming method, no fault state and
//! no injection call — for the same reason the panicking test capabilities do
//! (design §8.4): the shared protocol harness links the library without
//! `cfg(test)`, and a server that ships a message whose only purpose is to panic
//! is not a server to ship.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use super::dispatch::MessageClass;

/// Where in the step the injected failure fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    /// Before the step's work runs, so the host holds exactly what the last
    /// committed transaction left: the case where consistency **is** provable.
    Before,
    /// Inside the step's work, after the policy has committed to it. For a
    /// publication step this is where the host can be left torn.
    During,
}

impl Stage {
    /// The name the arming request uses for this stage, and the one it echoes
    /// back.
    pub(super) fn arm_name(self) -> &'static str {
        match self {
            Stage::Before => "before",
            Stage::During => "during",
        }
    }

    /// The stage an arming request named, or `None` for a name no stage has.
    pub(super) fn from_arm_name(name: &str) -> Option<Stage> {
        [Stage::Before, Stage::During]
            .into_iter()
            .find(|stage| stage.arm_name() == name)
    }
}

/// The one armed failure the state-owner thread carries.
#[derive(Debug, Clone)]
struct Armed {
    class: MessageClass,
    stage: Stage,
    /// The panic's own message, so the test can find its trace and the client
    /// can read what the server thought it found.
    message: String,
    /// How many matching steps are left to fire on. One by default.
    remaining: u32,
}

/// One armed slow step: real CPU work on the state-owner thread, so the
/// production stall detector measures a genuine long computation rather than a
/// test thread's own spin.
#[derive(Debug, Clone)]
struct ArmedDelay {
    class: MessageClass,
    stage: Stage,
    duration: Duration,
    remaining: u32,
}

thread_local! {
    static ARMED: RefCell<Option<Armed>> = const { RefCell::new(None) };
    static ARMED_DELAY: RefCell<Option<ArmedDelay>> = const { RefCell::new(None) };
}

/// Arm `repeat` steps of `class` at `stage` to panic with `message`.
///
/// Replaces anything already armed: a test arms one failure at a time, and a
/// silent queue of them would make "which step failed" a guess.
///
/// `repeat` above one exists for the budget test. The consecutive-panic counter
/// resets whenever a *message* is dispatched cleanly, so a run of panics has to
/// be armed in one go or the run it is measuring never forms.
/// Arm `repeat` matching steps to burn `duration` of real CPU work on the
/// state owner before their work runs.
pub(super) fn arm_delay(class: MessageClass, stage: Stage, duration: Duration, repeat: u32) {
    ARMED_DELAY.with(|armed| {
        *armed.borrow_mut() = Some(ArmedDelay {
            class,
            stage,
            duration,
            remaining: repeat.max(1),
        });
    });
}

/// Burn the armed slow step's duration when this step matches.
///
/// The spin is deliberately real work, not a sleep: the detector under test
/// measures wall time on the state thread, and a parked thread would be a
/// different failure. It runs inside [`super::dispatch::state_owner_step`]'s
/// timed region.
pub(super) fn delay(class: MessageClass, stage: Stage) {
    let duration = ARMED_DELAY.with(|armed| {
        let mut armed = armed.borrow_mut();
        let plan = armed.as_mut()?;
        if plan.class != class || plan.stage != stage {
            return None;
        }
        plan.remaining -= 1;
        let duration = plan.duration;
        if plan.remaining == 0 {
            *armed = None;
        }
        Some(duration)
    });
    if let Some(duration) = duration {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            std::hint::spin_loop();
        }
    }
}

pub(super) fn arm(class: MessageClass, stage: Stage, message: String, repeat: u32) {
    ARMED.with(|armed| {
        *armed.borrow_mut() = Some(Armed {
            class,
            stage,
            message,
            remaining: repeat.max(1),
        });
    });
}

/// Fire the armed failure if this step is the one it was aimed at.
///
/// The arm is **left alone** when the step is not the target: arming a watcher
/// failure and having the next request consume and drop it would make "which step
/// failed" a guess. Consuming it on a match is what makes the arming a one-shot,
/// so a run of failures is a test arming each one in turn.
pub(super) fn fire(class: MessageClass, stage: Stage) {
    let targeted = ARMED.with(|armed| {
        armed
            .borrow()
            .as_ref()
            .is_some_and(|armed| armed.class == class && armed.stage == stage)
    });
    if !targeted {
        return;
    }
    let message = ARMED.with(|armed| {
        let mut armed = armed.borrow_mut();
        let plan = armed.as_mut()?;
        plan.remaining -= 1;
        let message = plan.message.clone();
        if plan.remaining == 0 {
            *armed = None;
        }
        Some(message)
    });
    if let Some(message) = message {
        panic!("{message}");
    }
}
