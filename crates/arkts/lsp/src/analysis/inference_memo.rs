//! Host-owned cross-snapshot memo of per-def inference answers.
//!
//! `hover`, `completion` and `signature help` all answer through
//! [`expr_type_in_file`](crate::analysis::infer::expr_type_in_file) and used to
//! run `infer_def` for the caret's def on every request even when the body map
//! and every input were unchanged. This memo retains that answer. Design and
//! measurements: `docs/arkts-lsp-design.md`, "跨 snapshot 复用
//! inference 结果".
//!
//! **Contract.** A hit is legal only when all of the following hold, and it
//! hands out a value imported into the asking request's own interner:
//! the same def, the same **body text**, the same **body-excluded file text**
//! ( slice 3 — the def's own body is not the whole input: headers,
//! imports/exports, class and interface member declarations, aliases and
//! module statements all live outside every lowered body), the same bodies of
//! every **other def this inference actually read** through the body map, the
//! same structural epoch (project, SDK, configuration or augmentation surface
//! replacement), the same **resolved target** for every module edge the
//! inference could follow, and the same declaration surface for every module
//! it read. The surface digest covers the span-free content summary, so a
//! body-only edit elsewhere is not an invalidation while a signature, import
//! or export change is, and the edge target is re-resolved because a specifier
//! can start picking a different entry file (`lib.ets` beside `lib.ts`) with no
//! module's text changed.
//!
//! **Why the read set is recorded.** Inference is deterministic, but it reads
//! other defs through the body map (`ty_of_def`, a module value's callable
//! shape, an overload candidate). A body edit in a def the answer never read
//! cannot change that answer; a body edit in one it did read must. The recorded
//! indices are therefore re-proved against the current map's body digests at
//! lookup; the record is the answer's own trace, not a guess about which defs
//! are "unrelated".
//!
//! Only an answer whose import closure is **provable** is retained: an
//! inference that could not resolve an import read nothing, and storing that
//! would serve a degraded answer after the missing input returns. A lookup that
//! cannot re-prove a recorded surface is a miss. A body span the map cannot
//! read and a range that leaves the def's own body are fail-closed — the answer
//! is computed and not retained. A recovery parse is retained only under a
//! whole-file key, because per-def body spans are not a proof there.
//!
//! An entry stores a [`TyTable`](crate::analysis::ty::TyTable), never a
//! `TyId`; see [`CachedInference`] for how the answer's slots are rewritten on
//! import and its source ranges rebased. Eviction, a zero budget, supersede and
//! cancellation change what is retained, never what is answered.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::analysis::body::{ExprId, PatId, is_no_source_range};
use crate::analysis::infer::{
    CallOverload, CallOverloadCandidate, CallTarget, CallTypeArgs, InferenceResult,
    NarrowDegradation, OverloadDegradation, ReturnAt,
};
use crate::analysis::module_graph::ModuleEdge;
use crate::analysis::ty::{DeclaredSignature, FnParam, TyId, TyInterner, TyTable};
use crate::text::{TextPosition, TextRange};

/// Default byte budget of the host's inference memo.
///
/// Sized from what an entry actually holds rather than from taste: one entry
/// is one def's answer, whose accounted bytes are dominated by the type table
/// (a few hundred nodes for a large body, each a variant tag plus its children)
/// and the per-expression slot vectors. A 256-file project that hovers and
/// completes repeatedly keeps the answers for the defs the session has visited,
/// which is what a few thousand entries of a few hundred bytes each means; four
/// megabytes leaves room for the whole interactive working set while staying
/// small next to the parse and semantic budgets it sits beside
/// ([`crate::analysis::query::DEFAULT_PARSE_CACHE_BYTES`]).
pub const DEFAULT_INFERENCE_MEMO_BYTES: usize = 4 * 1024 * 1024;

/// The address of one def's inference answer.
///
/// Equal keys mean "the same def, inferred from the same body text, under the
/// same body-excluded file text and structural surfaces"; the read-module
/// surfaces and the other defs the inference read are stored with the entry
/// (they are only known after the inference ran) and verified at lookup.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct DefInferenceKey {
    /// The def's file.
    pub path: PathBuf,
    /// The def's position in the body map ([`crate::analysis::body::BodyMap::def_at`]).
    pub def_index: usize,
    /// Digest of the def's own body text
    /// ([`BodyMap::body_digest_at`](crate::analysis::body::BodyMap::body_digest_at)).
    pub body: u64,
    /// Digest of the file text outside every lowered body
    /// ([`BodyMap::shell_digest`](crate::analysis::body::BodyMap::shell_digest)).
    pub shell: u64,
    /// The host's structural epoch at compute time.
    pub epoch: u64,
}

impl DefInferenceKey {
    pub fn new(
        path: PathBuf,
        def_index: usize,
        body: u64,
        shell: u64,
        epoch: u64,
    ) -> DefInferenceKey {
        DefInferenceKey {
            path,
            def_index,
            body,
            shell,
            epoch,
        }
    }
}

/// One def's inference answer, portable across interners.
///
/// The answer's type slots are **not** read: [`import`](Self::import) rewrites
/// every one of them from the table before handing the value out, and the
/// field is private to this module. They are kept only because an
/// [`InferenceResult`] is one value and its non-type payload (the narrowing and
/// overload ledgers, origins, span records) must survive. The table's roots are
/// exactly one entry per type slot, so the rewrite is total by construction.
///
/// The answer's source ranges (`returns`, `unassigned_reads`) are absolute
/// positions of the generation it was computed from. They are stored and
/// returned relative to [`body_start`](Self::body_start) and rebased to the
/// asking generation's body start, which is why a hit is legal across an edit
/// that moved the body through earlier text.
#[derive(Debug)]
pub struct CachedInference {
    table: TyTable,
    result: InferenceResult,
    /// The def body's start position at capture time.
    body_start: TextPosition,
}

impl CachedInference {
    /// Capture `result`, computed with `interner`, as a portable value whose
    /// ranges are relative to `body`.
    ///
    /// `None` when a source range the answer carries leaves `body` (or is not a
    /// valid position): the rebase proof is "the body's text is identical, its
    /// start moved, so every range inside it moved by the same delta". A range
    /// outside the body may not follow that delta, so the answer is not
    /// portable and must not be retained.
    pub fn capture(
        result: &InferenceResult,
        interner: &TyInterner,
        body: TextRange,
    ) -> Option<CachedInference> {
        if result
            .returns
            .iter()
            .any(|entry| !range_is_inside(entry.range, body))
            || result
                .unassigned_reads
                .iter()
                .flatten()
                .any(|range| !range_is_inside(*range, body))
        {
            return None;
        }
        let mut roots = Vec::new();
        result.collect_types(&mut roots);
        Some(CachedInference {
            table: TyTable::export(interner, &roots),
            result: result.clone(),
            body_start: body.start(),
        })
    }

    /// Re-materialize the answer in `interner`, rebasing its source ranges to a
    /// body that starts at `body_start`.
    ///
    /// One imported id per type slot, in the order
    /// [`InferenceResult::collect_types`] lists them, so the rewrite covers
    /// every slot exactly once. The assertion is the "no foreign id survives"
    /// contract: a table that lost a root would leave a slot naming a type of
    /// an interner that no longer exists, which must never be handed out.
    pub fn import(&self, interner: &TyInterner, body_start: TextPosition) -> InferenceResult {
        let ids = self.table.import(interner);
        assert_eq!(
            ids.len(),
            self.table.roots().len(),
            "a cached answer's type table must answer one id per slot"
        );
        let mut result = self.result.clone();
        let mut ids = ids.into_iter();
        result.remap_types(|_| ids.next().expect("one imported id per type slot"));
        debug_assert!(ids.next().is_none(), "no imported id is left unused");
        if self.body_start != body_start {
            let delta = i64::from(u32::from(body_start)) - i64::from(u32::from(self.body_start));
            for entry in &mut result.returns {
                entry.range = shift_range(entry.range, delta)
                    .expect("a captured answer's return range is inside its body");
            }
            for slot in result.unassigned_reads.iter_mut().flatten() {
                *slot = shift_range(*slot, delta)
                    .expect("a captured answer's unassigned range is inside its body");
            }
        }
        result
    }

    /// Accounted bytes of the portable value and its payload.
    ///
    /// Every field an entry retains is charged at the size of the **value it
    /// holds**, not at a hand-rounded guess: each vector by
    /// `len · size_of::<Element>()` where the element is the real type
    /// (`Option<PatId>`, `Option<TextRange>`, `Option<CallTypeArgs>`,
    /// `Option<CallOverload>`, `Option<CallTarget>`, …), plus the heap those
    /// values own (the type table, string payloads, candidate signatures and
    /// their declared texts, the two ledgers), plus the body start the ranges
    /// are stored relative to. What it still excludes is
    /// allocator capacity slack and the map's own control bytes, so it is a
    /// **payload lower bound** on what dropping the entry would release, not an
    /// RSS measurement; the budget and the published `retained_bytes` are the
    /// same number.
    pub fn accounted_bytes(&self) -> usize {
        let result = &self.result;
        let vector = |len: usize, size: usize| len * size;
        let options = |len: usize, size: usize| len * size;
        let declared_signature = |signature: &DeclaredSignature| {
            signature.label.len()
                + signature
                    .params
                    .iter()
                    .map(|param| param.len() + std::mem::size_of::<Box<str>>())
                    .sum::<usize>()
        };
        // One charge per degradation row, at the row's own size.
        let ledger = |entries: usize, record: usize| entries * record;
        // `TyTable::accounted_bytes` already charges one `u32` per root, so the
        // table is the only place the roots are counted.
        self.table.accounted_bytes()
            + std::mem::size_of::<TextPosition>()
            + vector(result.expr_tys.len(), std::mem::size_of::<TyId>())
            + vector(result.pattern_tys.len(), std::mem::size_of::<TyId>())
            + vector(result.returns.len(), std::mem::size_of::<ReturnAt>())
            + options(
                usize::from(result.return_summary.is_some()),
                std::mem::size_of::<TyId>(),
            )
            + result
                .origins
                .len()
                .saturating_mul(std::mem::size_of::<ExprId>() * 2 + 1)
            + vector(result.narrowed_reads.len(), std::mem::size_of::<bool>())
            + vector(result.reassigned_reads.len(), std::mem::size_of::<bool>())
            + vector(
                result.declared_only_reads.len(),
                std::mem::size_of::<bool>(),
            )
            + vector(
                result.decided_member_reads.len(),
                std::mem::size_of::<bool>(),
            )
            + vector(
                result.declared_reads.len(),
                std::mem::size_of::<Option<PatId>>(),
            )
            + vector(
                result.unassigned_reads.len(),
                std::mem::size_of::<Option<TextRange>>(),
            )
            + vector(
                result.declared_member_reads.len(),
                std::mem::size_of::<Option<TyId>>(),
            )
            + vector(
                result.enclosing_narrowed_reads.len(),
                std::mem::size_of::<Option<TyId>>(),
            )
            + std::mem::size_of::<bool>()
            + options(
                result.call_type_args.len(),
                std::mem::size_of::<Option<CallTypeArgs>>(),
            )
            + result
                .call_type_args
                .iter()
                .flatten()
                .map(|entry| {
                    entry.declared.as_ref().map_or(0, |declared| {
                        declared
                            .iter()
                            .map(|(name, _)| {
                                name.len()
                                    + std::mem::size_of::<Option<TyId>>()
                                    + std::mem::size_of::<Box<str>>()
                            })
                            .sum::<usize>()
                    }) + entry.args.len() * std::mem::size_of::<TyId>()
                        + entry
                            .mapping
                            .iter()
                            .map(|(name, _)| {
                                name.len()
                                    + std::mem::size_of::<TyId>()
                                    + std::mem::size_of::<Box<str>>()
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
            + options(
                result.call_overloads.len(),
                std::mem::size_of::<Option<CallOverload>>(),
            )
            + result
                .call_overloads
                .iter()
                .flatten()
                .map(|group| {
                    group
                        .candidates
                        .iter()
                        .map(|candidate| {
                            std::mem::size_of::<CallOverloadCandidate>()
                                + candidate.signature.params.len() * std::mem::size_of::<FnParam>()
                                + candidate.declared.as_ref().map_or(0, declared_signature)
                        })
                        .sum::<usize>()
                })
                .sum::<usize>()
            + options(
                result.call_targets.len(),
                std::mem::size_of::<Option<CallTarget>>(),
            )
            + ledger(
                result.narrowing.degraded.len(),
                std::mem::size_of::<NarrowDegradation>(),
            )
            + ledger(
                result.overloads.degraded.len(),
                std::mem::size_of::<OverloadDegradation>(),
            )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InferenceMemoStats {
    /// Lookups answered from a retained entry.
    pub hits: usize,
    /// Lookups that found no entry (or one whose proof no longer held).
    pub misses: usize,
    /// Inference runs that produced a value (the caller records these).
    pub recomputes: usize,
    /// Entries replaced by a newer generation of the same def.
    pub superseded: usize,
    /// Entries dropped to stay inside the byte budget.
    pub evictions: usize,
    /// Requests that did not read or write the memo because they were
    /// cancelled.
    pub cancelled: usize,
    /// Values that were not retained because one entry exceeds the budget.
    pub too_large: usize,
    /// Values that were not retained because the inference's import closure
    /// was not provable (an import that could not be resolved).
    pub unprovable: usize,
    /// Requests whose parse had recovery errors and were therefore keyed on
    /// the whole file text (a body-only edit misses under recovery).
    pub recovery: usize,
    /// Answers that were not retained because a source range left the def's
    /// own body (the captured value cannot be rebased) or the body-excluded
    /// file proof was unavailable.
    pub unrebasable: usize,
    /// Retained entries.
    pub entries: usize,
    /// Accounted bytes of every retained entry.
    pub retained_bytes: usize,
}

/// One retained entry.
#[derive(Debug)]
struct Entry {
    /// The address this entry was computed for; [`Entry::matches`] re-checks
    /// its content halves at lookup.
    key: DefInferenceKey,
    /// Each module edge the inference could follow, with its resolved target at
    /// compute time.
    edges: Vec<ModuleEdge>,
    /// Each module the inference read and its declaration surface at compute
    /// time, in path order.
    deps: Vec<(PathBuf, u64)>,
    /// Each other def this inference read through the body map, with that
    /// body's digest at compute time, in index order.
    body_reads: Vec<(usize, u64)>,
    value: Arc<CachedInference>,
    bytes: usize,
    tick: u64,
}

impl Entry {
    fn matches(&self, key: &DefInferenceKey) -> bool {
        self.key.body == key.body && self.key.shell == key.shell && self.key.epoch == key.epoch
    }
}

#[derive(Debug, Default)]
struct State {
    entries: HashMap<(PathBuf, usize), Entry>,
    tick: u64,
    bytes: usize,
    stats: InferenceMemoStats,
}

/// The host-owned memo itself. One per [`crate::analysis::host::AnalysisHost`],
/// handed to every snapshot through
/// [`crate::analysis::snapshot::SnapshotInputs`].
#[derive(Debug)]
pub struct InferenceMemo {
    state: Mutex<State>,
    budget_bytes: usize,
}

impl Default for InferenceMemo {
    fn default() -> Self {
        InferenceMemo::new(DEFAULT_INFERENCE_MEMO_BYTES)
    }
}

impl InferenceMemo {
    pub fn new(budget_bytes: usize) -> InferenceMemo {
        InferenceMemo {
            state: Mutex::new(State::default()),
            budget_bytes,
        }
    }

    /// The byte budget this memo admits.
    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Look up `key`, re-resolving every recorded module edge and verifying
    /// every recorded read surface and read def body.
    ///
    /// `edge_target` must answer the entry file an edge's specifier resolves to
    /// **now** (when that module is readable), `surface_digest` the current
    /// declaration-surface digest of a module the previous inference read, and
    /// `body_digest` the current body digest of another def it read. Any
    /// mismatch or `None` is a miss: a dependency that cannot be re-proved is
    /// not a satisfied one.
    pub fn get(
        &self,
        key: &DefInferenceKey,
        mut edge_target: impl FnMut(&ModuleEdge) -> Option<PathBuf>,
        mut surface_digest: impl FnMut(&Path) -> Option<u64>,
        mut body_digest: impl FnMut(usize) -> Option<u64>,
    ) -> Option<Arc<CachedInference>> {
        let mut state = self.lock();
        let Some(entry) = state.entries.get(&(key.path.clone(), key.def_index)) else {
            state.stats.misses += 1;
            return None;
        };
        if !entry.matches(key) {
            state.stats.misses += 1;
            return None;
        }
        for edge in &entry.edges {
            match edge_target(edge) {
                Some(current) if current == edge.target => {}
                _ => {
                    state.stats.misses += 1;
                    return None;
                }
            }
        }
        for (path, recorded) in &entry.deps {
            match surface_digest(path) {
                Some(current) if current == *recorded => {}
                _ => {
                    state.stats.misses += 1;
                    return None;
                }
            }
        }
        for (index, recorded) in &entry.body_reads {
            match body_digest(*index) {
                Some(current) if current == *recorded => {}
                _ => {
                    state.stats.misses += 1;
                    return None;
                }
            }
        }
        let value = Arc::clone(&entry.value);
        let tick = {
            state.tick += 1;
            state.tick
        };
        if let Some(entry) = state.entries.get_mut(&(key.path.clone(), key.def_index)) {
            entry.tick = tick;
        }
        state.stats.hits += 1;
        Some(value)
    }

    /// Retain `value` under `key`, superseding an older generation of the same
    /// def and evicting least-recently-used entries to stay inside the budget.
    pub fn insert(
        &self,
        key: DefInferenceKey,
        edges: Vec<ModuleEdge>,
        deps: Vec<(PathBuf, u64)>,
        mut body_reads: Vec<(usize, u64)>,
        value: Arc<CachedInference>,
    ) {
        let mut deps = deps;
        deps.sort_by(|a, b| a.0.cmp(&b.0));
        deps.dedup_by(|a, b| a.0 == b.0);
        body_reads.sort_unstable();
        body_reads.dedup_by_key(|(index, _)| *index);
        let bytes = value.accounted_bytes()
            + edges
                .iter()
                .map(|edge| {
                    edge.from.as_os_str().len()
                        + edge.specifier.len()
                        + edge.target.as_os_str().len()
                        + std::mem::size_of::<ModuleEdge>()
                })
                .sum::<usize>()
            + deps
                .iter()
                .map(|(path, _)| path.as_os_str().len() + std::mem::size_of::<u64>())
                .sum::<usize>()
            + body_reads
                .iter()
                .map(|_| std::mem::size_of::<usize>() + std::mem::size_of::<u64>())
                .sum::<usize>()
            + key.path.as_os_str().len()
            + std::mem::size_of::<Entry>();
        let mut state = self.lock();
        let address = (key.path.clone(), key.def_index);
        if bytes > self.budget_bytes {
            // Keeping it would evict everything else and still not fit: the
            // honest answer is not to retain it.
            if state.entries.remove(&address).is_some() {
                state.stats.superseded += 1;
            }
            state.stats.too_large += 1;
            return;
        }
        if let Some(previous) = state.entries.remove(&address) {
            state.bytes = state.bytes.saturating_sub(previous.bytes);
            state.stats.superseded += 1;
        }
        while state.bytes + bytes > self.budget_bytes {
            let Some(victim) = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.tick)
                .map(|(address, _)| address.clone())
            else {
                break;
            };
            if let Some(dropped) = state.entries.remove(&victim) {
                state.bytes = state.bytes.saturating_sub(dropped.bytes);
                state.stats.evictions += 1;
            }
        }
        state.tick += 1;
        let tick = state.tick;
        state.bytes += bytes;
        state.entries.insert(
            address,
            Entry {
                key,
                edges,
                deps,
                body_reads,
                value,
                bytes,
                tick,
            },
        );
    }

    /// Record that a lookup missed and the caller ran the inference itself.
    pub fn record_recompute(&self) {
        self.lock().stats.recomputes += 1;
    }

    /// Record that an answer was computed but not retained because its import
    /// closure was not provable.
    pub fn record_unprovable(&self) {
        self.lock().stats.unprovable += 1;
    }

    /// Record that a request skipped the memo because the file's parse had
    /// recovery errors.
    pub fn record_recovery(&self) {
        self.lock().stats.recovery += 1;
    }

    /// Record that an answer was computed but not retained because its source
    /// ranges could not be proved inside the def's body (or the body-excluded
    /// proof was unavailable).
    pub fn record_unrebasable(&self) {
        self.lock().stats.unrebasable += 1;
    }

    /// Record that a request skipped the memo because it was cancelled.
    pub fn record_cancelled(&self) {
        self.lock().stats.cancelled += 1;
    }

    /// The current counters, with `entries` and `retained_bytes` read from the
    /// live accounts.
    pub fn stats(&self) -> InferenceMemoStats {
        let state = self.lock();
        let mut stats = state.stats;
        stats.entries = state.entries.len();
        stats.retained_bytes = state.bytes;
        stats
    }

    /// Drop every entry (a project or SDK replacement makes the addresses
    /// meaningless, and the structural epoch already misses; this releases the
    /// bytes immediately).
    pub fn clear(&self) {
        let mut state = self.lock();
        state.entries.clear();
        state.bytes = 0;
    }
}

/// Whether `range` is a source position the body-relative proof can rebase.
fn range_is_inside(range: TextRange, body: TextRange) -> bool {
    is_no_source_range(range) || body.contains_range(range)
}

/// Shift `range` by `delta`, preserving the no-source sentinel. `None` when a
/// shifted end leaves the `u32` coordinate space.
fn shift_range(range: TextRange, delta: i64) -> Option<TextRange> {
    if is_no_source_range(range) {
        return Some(range);
    }
    let shift = |position: TextPosition| {
        u32::try_from(i64::from(u32::from(position)) + delta)
            .ok()
            .map(TextPosition::new)
    };
    Some(TextRange::new(shift(range.start())?, shift(range.end())?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::infer::{NarrowDegradation, OverloadDegradation};

    /// The byte account charges one degradation row at its own size, not at a
    /// multiple of it: the delta between an empty answer and one with a single
    /// row is exactly the row.
    /// A type slot is charged once by its owning vector and once by the table's
    /// root list — never twice: the delta over a bare table is exactly the
    /// `TyId` slot.
    #[test]
    fn a_type_slot_is_charged_once_by_the_slot_and_once_by_the_root() {
        let interner = TyInterner::new();
        let number = interner.number();
        let mut result = InferenceResult::default();
        result.expr_tys.push(number);
        let slot = std::mem::size_of::<TyId>();
        // `member_writes` is one retained scalar byte in every answer, so it is
        // part of the constant the subtraction leaves in.
        let scalars = std::mem::size_of::<bool>();
        let body = TextRange::new(0u32.into(), 64u32.into());
        let cached = CachedInference::capture(&result, &interner, body)
            .expect("an empty answer is portable")
            .accounted_bytes();
        let table = TyTable::export(&interner, &[number]).accounted_bytes();
        assert_eq!(
            cached - table,
            slot + scalars + std::mem::size_of::<TextPosition>(),
            "the only extra bytes are the expression's own slot, the answer's one \
             scalar and the stored body start, not a second root"
        );
        // The root itself is charged once, inside the table.
        assert!(table > slot, "the table charges its node and its root");
    }

    #[test]
    fn a_degradation_row_is_charged_once_at_its_own_size() {
        let interner = TyInterner::new();
        let mut narrowings = InferenceResult::default();
        let body = TextRange::new(0u32.into(), 64u32.into());
        let empty = CachedInference::capture(&narrowings, &interner, body)
            .expect("an empty answer is portable")
            .accounted_bytes();
        narrowings.narrowing.degraded.push(NarrowDegradation {
            reason: "no-overlap",
            count: 3,
        });
        let with_narrowing = CachedInference::capture(&narrowings, &interner, body)
            .expect("the answer is portable")
            .accounted_bytes();
        assert_eq!(
            with_narrowing - empty,
            std::mem::size_of::<NarrowDegradation>(),
            "one narrowing row is charged exactly once"
        );

        let mut overloads = InferenceResult::default();
        overloads.overloads.degraded.push(OverloadDegradation {
            reason: "ambiguous",
            count: 2,
        });
        let with_overload = CachedInference::capture(&overloads, &interner, body)
            .expect("the answer is portable")
            .accounted_bytes();
        assert_eq!(
            with_overload - empty,
            std::mem::size_of::<OverloadDegradation>(),
            "one overload row is charged exactly once"
        );
    }

    /// A hit may be served for a later generation whose body starts at a
    /// different offset: every source range the answer carries is stored
    /// relative to the body start and moves by the body's delta. The recovery
    /// sentinel names no position and must not move.
    #[test]
    fn a_portable_answer_rebases_its_body_relative_ranges() {
        let interner = TyInterner::new();
        let captured_body = TextRange::new(10u32.into(), 30u32.into());
        let result = InferenceResult {
            returns: vec![ReturnAt {
                expr: None,
                range: TextRange::new(12u32.into(), 14u32.into()),
                ty: None,
            }],
            unassigned_reads: vec![
                Some(TextRange::new(20u32.into(), 21u32.into())),
                None,
                Some(TextRange::empty(0u32.into())),
            ],
            ..Default::default()
        };
        let cached =
            CachedInference::capture(&result, &interner, captured_body).expect("portable ranges");

        let moved = cached.import(&interner, TextPosition::new(15));
        assert_eq!(
            moved.returns[0].range,
            TextRange::new(17u32.into(), 19u32.into()),
            "the return range moved with the body"
        );
        assert_eq!(
            moved.unassigned_reads[0],
            Some(TextRange::new(25u32.into(), 26u32.into())),
            "the declaration range moved with the body"
        );
        assert_eq!(moved.unassigned_reads[1], None);
        assert_eq!(
            moved.unassigned_reads[2],
            Some(TextRange::empty(0u32.into())),
            "the no-source sentinel is preserved, not shifted"
        );
    }

    /// The fallback/refusal counters are per request, not per entry: a
    /// recovery request and an unretainable answer each move their own counter
    /// without touching retention.
    #[test]
    fn the_recovery_and_unrebasable_counters_are_per_request() {
        let memo = InferenceMemo::new(0);
        memo.record_recovery();
        memo.record_recovery();
        memo.record_unrebasable();
        let stats = memo.stats();
        assert_eq!(stats.recovery, 2);
        assert_eq!(stats.unrebasable, 1);
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.retained_bytes, 0);
    }

    /// A range outside the def's own body may not follow the body's delta, so
    /// the answer is not portable and must be recomputed rather than retained.
    #[test]
    fn an_answer_with_a_range_outside_the_body_is_not_portable() {
        let interner = TyInterner::new();
        let body = TextRange::new(10u32.into(), 30u32.into());
        let result = InferenceResult {
            unassigned_reads: vec![Some(TextRange::new(40u32.into(), 41u32.into()))],
            ..Default::default()
        };
        assert!(
            CachedInference::capture(&result, &interner, body).is_none(),
            "an out-of-body range cannot be rebased"
        );
    }
}
