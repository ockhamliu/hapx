//! Input dependency epochs: which inputs a query read, and whether they are
//! still the ones it read.
//!
//! # The defect this exists for
//!
//! A pooled request captures an immutable [`AnalysisSnapshot`] and answers from
//! it. Before this module the only staleness test was the **global** revision:
//!
//! ```text
//! current_revision == snapshot.revision
//! ```
//!
//! Every input mutation moves that one counter — a `didChange` of an unrelated
//! file, a manifest edit that changes no parser input, an SDK reload — so an
//! answer that had already finished was refused `ContentModified` for an edit
//! its own computation never read. The counter is a *change detector*, not a
//! *dependency*: it can prove "something moved" and never "what this answer
//! read moved".
//!
//! # The model
//!
//! Two pieces, one shared by the host and one owned by a snapshot:
//!
//! * [`DependencyEpochs`] is the host-owned **index of last moves**. Every input
//!   mutation records the paths it moved ([`note_path`](DependencyEpochs::note_path))
//!   or declares itself unattributable ([`note_structural`](DependencyEpochs::note_structural));
//!   the index answers "when did `path` last move" and "when did anything
//!   unattributable last move". Epochs are strictly increasing, so an answer
//!   captured at epoch `E` is stale exactly when one of its dependencies moved
//!   at an epoch `> E`.
//! * [`DependencyLog`] is what **one snapshot's queries actually read**: the
//!   paths whose text, parse config or frozen input an entry point consulted,
//!   plus whether any of them was read at all. It is per snapshot, so two
//!   requests never share one read set.
//!
//! [`DependencyLog::verdict`] combines them. It is deliberately **three-valued**
//! and the answer is the conservative one:
//!
//! | Verdict | Meaning | Consumer |
//! | --- | --- | --- |
//! | [`Fresh`](DependencyVerdict::Fresh) | every recorded dependency is unchanged since capture | the answer is served |
//! | [`Stale`](DependencyVerdict::Stale) | a recorded dependency moved, or something unattributable moved | `ContentModified` |
//! | [`Unproven`](DependencyVerdict::Unproven) | the query recorded **no** dependency, so nothing can be proven | `ContentModified` (the pre- global-revision behaviour) |
//!
//! `Unproven` is not a gap to close later; it is the contract. A computation
//! that reads nothing this module can see — a probe over a synthetic parameter,
//! a capability whose read set the seam does not instrument — cannot be proven
//! current, so it is refused exactly as it was before. The refinement only ever
//! *narrows* what is refused: it can turn a refusal that was false (nothing the
//! answer read moved) into an answer, and never an answer into a wrong one,
//! because every recorded dependency is checked individually.
//!
//! # Attribution is safe by construction
//!
//! The host moves its revision in exactly one place
//! ([`AnalysisHost::bump_revision`](crate::analysis::host::AnalysisHost)), and
//! that call records an epoch by default. The one caller that can attribute
//! precisely — the input transaction, whose delta names every path it moved —
//! refines the default. A future mutation site that forgets to attribute
//! therefore degrades to [`Stale`](DependencyVerdict::Stale) for every answer,
//! never to a wrong answer.
//!
//! [`AnalysisSnapshot`]: crate::analysis::snapshot::AnalysisSnapshot

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::base_db::path_key;

/// One point in the host's input history. Strictly increasing; a dependency
/// recorded at epoch `E` is current for an answer captured at `E` and stale for
/// one captured before it.
pub type Epoch = u64;

/// One input move the bounded recent-move log can replay.
///
/// [`DependencyEpochs::moves_since`] answers which moves happened after an
/// epoch. It is what lets the occurrence posting's cross-revision reuse prove
/// that the files it was derived from did not move; a move the log can no
/// longer reach makes the proof impossible and the consumer falls back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputMove {
    /// A path's input moved at the recorded epoch.
    Path(PathBuf),
    /// An unattributable change moved the structural epoch.
    Structural,
}

/// How many moves the recent-move log retains.
///
/// A posting's reuse proof asks "which paths moved since the generation was
/// observed"; a burst larger than this bound makes the answer unprovable and
/// the consumer answers from the live enumeration. The bound is a memory
/// budget, not a correctness limit: an unprovable set is always a fallback.
pub const RECENT_MOVES: usize = 256;

impl DependencyEpochs {
    /// Every input move after `epoch`, in epoch order, or `None` when the
    /// bounded log can no longer prove the list complete.
    ///
    /// Every tick gets one log entry and the bound only drops the **oldest**
    /// entries, so the log still holds every move after `epoch` exactly when no
    /// dropped tick is newer than `epoch`. `None` is the conservative answer: the
    /// caller must not read it as "no move".
    pub fn moves_since(&self, epoch: Epoch) -> Option<Vec<InputMove>> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A concurrent `note_*` could tick outside this lock; treating the
        // highest dropped tick as the eviction watermark keeps the proof
        // fail-closed even then.
        if state.evicted_through > epoch {
            return None;
        }
        Some(
            state
                .moves
                .iter()
                .filter(|(moved_at, _)| *moved_at > epoch)
                .map(|(_, path)| match path {
                    Some(path) => InputMove::Path(path.clone()),
                    None => InputMove::Structural,
                })
                .collect(),
        )
    }
}

/// One session's recent input moves, bounded by [`RECENT_MOVES`].
fn record_move(state: &mut EpochState, epoch: Epoch, path: Option<PathBuf>) {
    state.moves.push_back((epoch, path));
    while state.moves.len() > RECENT_MOVES {
        if let Some((dropped, _)) = state.moves.pop_front() {
            state.evicted_through = state.evicted_through.max(dropped);
        }
    }
}

/// The host-owned index of when each input last moved.
///
/// Cheap and lock-guarded: the paths a transaction moved are noted once per
/// mutation (not once per read), and a read asks for at most a handful of
/// epochs. The lock is held for one map operation per note.
#[derive(Debug, Default)]
pub struct DependencyEpochs {
    /// The last epoch handed out. `now()` reads it; every note moves it.
    next: AtomicU64,
    state: Mutex<EpochState>,
}

#[derive(Debug, Default)]
struct EpochState {
    /// The epoch of the last change that could not be attributed to a path:
    /// a source-root config, a project/SDK model, the completeness claim, the
    /// watcher's degraded flag. An answer captured before one of those cannot
    /// prove itself current whatever it read, so this is checked for every
    /// recorded read set.
    structural: Epoch,
    /// When each path's input last moved, keyed with the same lexical
    /// normalization [`crate::base_db::Inputs`] uses ([`path_key`]), so a path
    /// spelled by a loader and the same path spelled by the VFS are one key.
    paths: HashMap<PathBuf, Epoch>,
    /// The last [`RECENT_MOVES`] moves, for a reuse proof that must know which
    /// paths moved after the generation it reads was observed.
    /// One entry per tick, in epoch order; `None` is the structural marker.
    moves: VecDeque<(Epoch, Option<PathBuf>)>,
    /// The highest tick the bound has dropped: a proof bounded by an epoch at
    /// or below it can no longer name every move after that epoch.
    evicted_through: Epoch,
}

impl DependencyEpochs {
    pub fn new() -> DependencyEpochs {
        DependencyEpochs::default()
    }

    /// The epoch a snapshot captured now would answer at.
    pub fn now(&self) -> Epoch {
        self.next.load(Ordering::Acquire)
    }

    /// Record that `path`'s input moved, and return the epoch the move is
    /// stamped with.
    pub fn note_path(&self, path: &Path) -> Epoch {
        let epoch = self.tick();
        let key = path_key(path);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.paths.insert(key.clone(), epoch);
        record_move(&mut state, epoch, Some(key));
        epoch
    }

    /// Record every path one transaction's delta moved.
    ///
    /// The delta's lists are steps, not net state, and a path may appear in
    /// several of them; noting it once per step is harmless (each note only
    /// moves the epoch forward, which is the conservative direction).
    pub fn note_paths<'a>(&self, paths: impl IntoIterator<Item = &'a Path>) -> Epoch {
        let mut last = self.now();
        for path in paths {
            last = self.note_path(path);
        }
        last
    }

    /// Record a change that cannot be attributed to a path.
    pub fn note_structural(&self) -> Epoch {
        let epoch = self.tick();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.structural = epoch;
        record_move(&mut state, epoch, None);
        epoch
    }

    /// When `path`'s input last moved; `0` for a path this index never saw move.
    pub fn path_epoch(&self, path: &Path) -> Epoch {
        let key = path_key(path);
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paths
            .get(&key)
            .copied()
            .unwrap_or(0)
    }

    /// When anything unattributable last moved; `0` when nothing has.
    pub fn structural_epoch(&self) -> Epoch {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .structural
    }

    /// How many distinct paths this index has seen move. Measurement only; it
    /// describes the index's size, never an answer.
    pub fn tracked_paths(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paths
            .len()
    }

    fn tick(&self) -> Epoch {
        self.next.fetch_add(1, Ordering::AcqRel) + 1
    }
}

/// The dependencies one snapshot's queries recorded.
///
/// Owned by the snapshot and shared by its clones; a fresh snapshot of the same
/// host starts empty, because the reads of a previous request say nothing about
/// this one. (The lowering memo it used to be compared to is host-owned since
///  and no longer has that shape.)
#[derive(Debug, Default)]
pub struct DependencyLog {
    /// The paths whose text, config or frozen input an entry point read.
    /// Ordered so a diagnostic or a test can name them deterministically.
    read_paths: Mutex<BTreeSet<PathBuf>>,
    whole_table: AtomicBool,
    /// The number of read *events*, including repeats of one path. Measurement
    /// and the "was anything read at all" question; the set above is the answer.
    events: AtomicU64,
}

impl DependencyLog {
    pub fn new() -> DependencyLog {
        DependencyLog::default()
    }

    /// Record that one entry point read `path`'s frozen input.
    pub fn note_read(&self, path: &Path) {
        self.events.fetch_add(1, Ordering::AcqRel);
        self.read_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(path_key(path));
    }

    /// A cached negative edge also depends on files outside the returned set.
    pub(super) fn note_whole_table(&self) {
        self.whole_table.store(true, Ordering::Release);
    }

    /// Whether any read was recorded at all. [`Unproven`] follows a `false`.
    ///
    /// [`Unproven`]: DependencyVerdict::Unproven
    pub fn recorded_any(&self) -> bool {
        self.events.load(Ordering::Acquire) != 0
    }

    /// How many read events were recorded (repeats included).
    pub fn events(&self) -> u64 {
        self.events.load(Ordering::Acquire)
    }

    /// The distinct paths this request read, in path order.
    pub fn paths(&self) -> Vec<PathBuf> {
        self.read_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Judge this read set against the host's index, for an answer captured at
    /// `captured`.
    pub fn verdict(&self, epochs: &DependencyEpochs, captured: Epoch) -> DependencyVerdict {
        if epochs.structural_epoch() > captured {
            return DependencyVerdict::Stale {
                reason: "a configuration, project or SDK input moved",
            };
        }
        if self.whole_table.load(Ordering::Acquire) {
            return if epochs.now() == captured {
                DependencyVerdict::Fresh
            } else {
                DependencyVerdict::Stale {
                    reason: "an input to the scanned file table moved",
                }
            };
        }
        // The paths are taken out of this log's lock before the index is asked
        // about them: the two locks are independent state, and holding one while
        // taking the other is a habit this code does not need.
        let read_paths = self.paths();
        if read_paths
            .iter()
            .any(|path| epochs.path_epoch(path) > captured)
        {
            return DependencyVerdict::Stale {
                reason: "an input this answer read moved",
            };
        }
        if !self.recorded_any() {
            return DependencyVerdict::Unproven;
        }
        DependencyVerdict::Fresh
    }
}

/// The three answers [`DependencyLog::verdict`] can give.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DependencyVerdict {
    /// Every recorded dependency is unchanged since the answer was captured.
    Fresh,
    /// A recorded dependency moved; the answer may not be presented.
    Stale { reason: &'static str },
    /// No dependency was recorded, so nothing can be proven.
    Unproven,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> &'static Path {
        Path::new("/tmp/hapx-dependency-epochs")
    }

    /// An answer captured before a move of a path it read is stale; the same
    /// move of a path it did **not** read leaves it fresh. This is the whole
    /// refinement in one test.
    #[test]
    fn only_the_paths_an_answer_read_can_stale_it() {
        let epochs = DependencyEpochs::new();
        let read = dir().join("read.ets");
        let unrelated = dir().join("unrelated.ets");
        let captured = epochs.now();

        let log = DependencyLog::new();
        log.note_read(&read);
        assert_eq!(log.verdict(&epochs, captured), DependencyVerdict::Fresh);

        // The unrelated file moves: the global change detector would refuse,
        // the dependency set does not.
        epochs.note_path(&unrelated);
        assert_eq!(log.verdict(&epochs, captured), DependencyVerdict::Fresh);

        // The file the answer read moves: refused, with the reason.
        epochs.note_path(&read);
        assert_eq!(
            log.verdict(&epochs, captured),
            DependencyVerdict::Stale {
                reason: "an input this answer read moved"
            }
        );
    }

    /// A change that cannot be attributed to a path stales every recorded read
    /// set, whatever it read. That is the conservative half of the contract.
    #[test]
    fn a_structural_change_stales_every_read_set() {
        let epochs = DependencyEpochs::new();
        let log = DependencyLog::new();
        log.note_read(&dir().join("read.ets"));
        let captured = epochs.now();

        epochs.note_structural();

        assert_eq!(
            log.verdict(&epochs, captured),
            DependencyVerdict::Stale {
                reason: "a configuration, project or SDK input moved"
            }
        );
    }

    /// A query that recorded nothing is `Unproven`, never `Fresh`: the global
    /// revision check is what keeps an uninstrumented read set honest.
    #[test]
    fn an_empty_read_set_is_unproven() {
        let epochs = DependencyEpochs::new();
        let captured = epochs.now();
        assert_eq!(
            DependencyLog::new().verdict(&epochs, captured),
            DependencyVerdict::Unproven
        );
    }

    /// Epochs are monotone and per path: two moves of one path give two
    /// increasing epochs, and a path never noted answers `0`.
    #[test]
    fn epochs_are_monotone_per_path() {
        let epochs = DependencyEpochs::new();
        let path = dir().join("read.ets");
        assert_eq!(epochs.path_epoch(&path), 0);

        let first = epochs.note_path(&path);
        let second = epochs.note_path(&path);
        assert!(second > first);
        assert_eq!(epochs.path_epoch(&path), second);
        assert_eq!(epochs.tracked_paths(), 1);

        // The same file spelled relative and absolute is one key: the index
        // normalizes exactly like `Inputs` does.
        let relative = Path::new("one-key-probe.ets");
        let epoch = epochs.note_path(relative);
        assert_eq!(
            epochs.path_epoch(&path_key(relative)),
            epoch,
            "a relative and an absolute spelling name one dependency"
        );
        assert_eq!(epochs.tracked_paths(), 2);
    }

    /// The recent-move log answers the moves after an epoch, and says `None`
    /// when its bound no longer proves the set complete. The posting's reuse
    /// proof reads exactly this.
    #[test]
    fn the_recent_move_log_answers_what_moved_and_admits_its_bound() {
        let epochs = DependencyEpochs::new();
        let captured = epochs.now();
        let first = dir().join("first.ets");
        let second = dir().join("second.ets");

        assert_eq!(
            epochs.moves_since(captured),
            Some(Vec::new()),
            "nothing moved after the capture"
        );

        epochs.note_path(&first);
        epochs.note_structural();
        epochs.note_path(&second);
        assert_eq!(
            epochs.moves_since(captured),
            Some(vec![
                InputMove::Path(path_key(&first)),
                InputMove::Structural,
                InputMove::Path(path_key(&second)),
            ]),
            "the log replays the moves in epoch order"
        );
        // A capture after the first move sees only the later two.
        let later = epochs.now();
        epochs.note_path(&first);
        assert_eq!(
            epochs.moves_since(later),
            Some(vec![InputMove::Path(path_key(&first))])
        );

        // Overflow the bounded log: the oldest retained epoch moves past the
        // capture, so the set cannot be proven and the answer is `None`.
        let captured = epochs.now();
        for index in 0..=RECENT_MOVES {
            epochs.note_path(&dir().join(format!("moved-{index}.ets")));
        }
        assert_eq!(
            epochs.moves_since(captured),
            None,
            "an unprovable move set is never reported as an empty one"
        );
    }

    /// Two snapshots captured at the same epoch disagree about nothing; a note
    /// after one of them leaves it stale and the other (captured later) fresh.
    #[test]
    fn a_later_capture_is_not_staled_by_an_earlier_move() {
        let epochs = DependencyEpochs::new();
        let path = dir().join("read.ets");
        let log = DependencyLog::new();
        log.note_read(&path);

        epochs.note_path(&path);
        let captured = epochs.now();

        assert_eq!(log.verdict(&epochs, captured), DependencyVerdict::Fresh);
        assert!(!log.paths().is_empty());
        assert_eq!(log.events(), 1);
        assert!(log.recorded_any());
    }
}
