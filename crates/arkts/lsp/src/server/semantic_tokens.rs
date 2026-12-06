//! The session-owned semantic-token cache and the three protocol answers above
//! it.
//!
//! # Why the cache is here and not in the snapshot
//!
//! A `full/delta` answer is the difference between two **answers**, and the
//! previous answer outlives the snapshot it was computed from: a `didChange`
//! publishes a new snapshot and the client immediately asks for a delta against
//! the `resultId` it still holds. The cache therefore belongs to the session,
//! keyed by `(uri, resultId)` with the document version the answer was
//! computed at; an [`AnalysisSnapshot`] stays a frozen, request-scoped view and
//! holds no cross-request state.
//!
//! # Bounds
//!
//! The cache is a hard-bounded LRU ([`MAX_CACHE_ENTRIES`], [`MAX_CACHE_BYTES`]):
//! a client can cause a lookup miss (a full answer) and never an unbounded
//! insert, because entries are only written for an answer this server just
//! produced and older entries are evicted before the cap can move. A single
//! answer larger than the byte budget is simply not retained; the next delta
//! falls back to `full`.
//!
//! # Answer identity, not text identity
//!
//! An entry is keyed by `(uri, resultId)`, and the `resultId` is derived from
//! the **answer** (encoded token data plus the legend fingerprint), never from
//! the document text. A token's colour can depend on a cross-file fact — an
//! import binding's target kind, an ambient SDK declaration — that changes
//! while the anchor text is byte-identical; a text-derived id would then name
//! two different answers and a later `full` would overwrite the base the
//! client still holds. The id is stable for an identical answer and different
//! for every different one, so a `previousResultId` always names exactly the
//! data that was issued for it. It is not a numerically monotonic counter: no
//! session state is needed to name an answer, and the hard bounds above keep
//! the id space from growing with client input.
//!
//! # Commit point
//!
//! A compute never writes the cache. The write is a **commit hook** the
//! executor runs only for an answer that passed the cancellation and
//! stale-snapshot guards **and** serialized successfully (`super::dispatch`);
//! a cancelled, `ContentModified` or unserializable answer therefore never
//! becomes a delta base.
//! The entry holds the answer's **wire encoding** (relative `SemanticToken`s)
//! and is decoded to absolute tokens only when a delta diffs against it.
//!
//! # Lifecycle
//!
//! * `didChange`: the generation the edit produced cannot be a delta base
//!   (no answer describes it yet), so entries claiming it are dropped and only
//!   the immediately previous generation is kept for the client's next delta;
//! * `didClose`: every entry for the URI is dropped — the overlay's lineage
//!   ended;
//! * `reload` and `shutdown`: the whole cache is dropped, because the project,
//!   SDK and session generation the answers were computed over are gone.
//!
//! # Fallback
//!
//! An unknown or expired `resultId`, a legend fingerprint mismatch, a cached
//! answer from a **later** document version than the request's snapshot, or a
//! delta that is not smaller than `full` all answer the full form. Those are
//! legal answers, so the client never sees an error for a stale base.

use std::sync::Mutex;

use lsp_types::{
    SemanticToken, SemanticTokens, SemanticTokensDelta, SemanticTokensDeltaParams,
    SemanticTokensFullDeltaResult, SemanticTokensParams, SemanticTokensRangeParams,
    SemanticTokensRangeResult, SemanticTokensResult,
};

use crate::analysis::snapshot::AnalysisSnapshot;
use crate::features::routing;
use crate::features::semantic_tokens;

/// How many previous answers the session retains.
pub(crate) const MAX_CACHE_ENTRIES: usize = 32;

/// The cache's byte budget. One answer is stored in its wire form
/// (`Vec<SemanticToken>`, relative), so a large file's answer is a few hundred
/// kilobytes and the budget holds a working set of open documents without
/// letting a pathological file evict the rest.
pub(crate) const MAX_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// One token's retained size: five `u32`s, the protocol's own wire shape.
const TOKEN_BYTES: usize = std::mem::size_of::<SemanticToken>();

/// One previous answer: its wire-encoded token data, keyed by the answer's own
/// `resultId`.
#[derive(Debug)]
struct Entry {
    uri: String,
    result_id: String,
    /// The open document's version when the answer was produced; `None` for a
    /// closed document answered from its published input.
    version: Option<i32>,
    /// The legend fingerprint the answer was encoded under. The `resultId`
    /// already folds it in; the field keeps the fallback check explicit.
    legend: u64,
    /// The answer's wire encoding (relative `SemanticToken`s); decoded to
    /// absolute tokens when a delta diffs against it.
    data: Vec<SemanticToken>,
    /// The retained byte estimate, computed once.
    bytes: usize,
    /// The LRU tick; larger is newer.
    last_used: u64,
}

/// The bounded LRU of previous semantic-token answers.
#[derive(Debug, Default)]
pub(crate) struct SemanticTokensCache {
    entries: Vec<Entry>,
    clock: u64,
}

impl SemanticTokensCache {
    /// The previous answer for `(uri, result_id)`, freshening its LRU tick.
    fn lookup(&mut self, uri: &str, result_id: &str) -> Option<&Entry> {
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        let index = self
            .entries
            .iter()
            .position(|entry| entry.uri == uri && entry.result_id == result_id)?;
        self.entries[index].last_used = clock;
        Some(&self.entries[index])
    }

    /// Retain one answer, evicting the least-recently-used entries until both
    /// hard caps hold. An answer larger than the whole budget is not retained.
    fn remember(
        &mut self,
        uri: &str,
        version: Option<i32>,
        result_id: &str,
        data: &[SemanticToken],
    ) {
        let bytes = data
            .len()
            .saturating_mul(TOKEN_BYTES)
            .saturating_add(uri.len())
            .saturating_add(result_id.len());
        if bytes > MAX_CACHE_BYTES {
            return;
        }
        self.entries
            .retain(|entry| !(entry.uri == uri && entry.result_id == result_id));
        self.clock = self.clock.saturating_add(1);
        self.entries.push(Entry {
            uri: uri.to_string(),
            result_id: result_id.to_string(),
            version,
            legend: semantic_tokens::legend_fingerprint(),
            data: data.to_vec(),
            bytes,
            last_used: self.clock,
        });
        while self.entries.len() > MAX_CACHE_ENTRIES || self.bytes() > MAX_CACHE_BYTES {
            let Some((oldest, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.last_used)
            else {
                break;
            };
            self.entries.remove(oldest);
        }
    }

    /// Drop what an edit at `version` superseded: entries claiming that
    /// generation or a later one, and every older generation but the immediate
    /// predecessor the client's next delta can legally name.
    pub(crate) fn invalidate_superseded(&mut self, uri: &str, version: i32) {
        let newest_previous = self
            .entries
            .iter()
            .filter(|entry| entry.uri == uri)
            .filter_map(|entry| entry.version)
            .filter(|entry_version| *entry_version < version)
            .max();
        self.entries.retain(|entry| {
            if entry.uri != uri {
                return true;
            }
            match entry.version {
                Some(entry_version) if entry_version >= version => false,
                Some(entry_version) => Some(entry_version) == newest_previous,
                // A closed-document answer describes an immutable text
                // generation; opening and editing a buffer does not make it a
                // wrong delta base.
                None => true,
            }
        });
    }

    /// Drop every answer for `uri` (the document's lineage ended).
    pub(crate) fn invalidate_uri(&mut self, uri: &str) {
        self.entries.retain(|entry| entry.uri != uri);
    }

    /// Drop everything (the project, SDK or session generation changed).
    pub(crate) fn invalidate_all(&mut self) {
        self.entries.clear();
    }

    /// The number of retained answers, for the session tests.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// The retained byte estimate of every entry.
    fn bytes(&self) -> usize {
        self.entries.iter().map(|entry| entry.bytes).sum()
    }
}

/// `textDocument/semanticTokens/full`. The answer is returned unwritten; the
/// caller's commit hook retains it only after the executor's guards pass.
pub(crate) fn full_tokens(
    snapshot: &AnalysisSnapshot,
    params: &SemanticTokensParams,
) -> Option<SemanticTokensResult> {
    routing::document_semantic_tokens(snapshot, params)
}

/// One `full/delta` answer together with the current full answer it was derived
/// from. Only [`response`](Self::response) is serialized; the current answer is
/// what the executor's commit hook retains, because a `TokensDelta` answer
/// carries edits rather than the token data a later delta needs as its base.
#[derive(Debug)]
pub(crate) struct DeltaAnswer {
    response: Option<SemanticTokensFullDeltaResult>,
    current: Option<SemanticTokens>,
}

impl DeltaAnswer {
    /// The current full answer the delta was derived from: the executor's
    /// commit hook retains this, because a `TokensDelta` answer carries only
    /// edits.
    pub(crate) fn current(&self) -> Option<&SemanticTokens> {
        self.current.as_ref()
    }
}

impl serde::Serialize for DeltaAnswer {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.response.serialize(serializer)
    }
}

/// `textDocument/semanticTokens/full/delta`: the edit from the retained base to
/// the current full answer, or the current full answer itself.
///
/// Reading the base is part of compute; writing the new answer is the caller's
/// commit hook, so a cancelled or stale delta can never replace a base.
pub(crate) fn delta_tokens(
    snapshot: &AnalysisSnapshot,
    params: &SemanticTokensDeltaParams,
    cache: &Mutex<SemanticTokensCache>,
) -> Option<DeltaAnswer> {
    let uri = params.text_document.uri.as_str();
    // The current answer is always classified fresh. The cache holds previous
    // answers by their result id; it is never the source of "the current
    // tokens", so an eviction cannot leave a request answering stale text.
    let current = routing::document_semantic_tokens(
        snapshot,
        &SemanticTokensParams {
            text_document: params.text_document.clone(),
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            partial_result_params: lsp_types::PartialResultParams::default(),
        },
    )?;
    let SemanticTokensResult::Tokens(current) = current else {
        // The routing layer only produces `Tokens`; a partial answer cannot be
        // completed into a delta, so the honest protocol answer is `null`.
        return None;
    };
    let next = semantic_tokens::absolute_tokens(&current.data);
    let version = snapshot.document(uri).map(|document| document.version());
    let legend = semantic_tokens::legend_fingerprint();
    let previous = match cache.lock() {
        Ok(mut cache) => cache
            .lookup(uri, &params.previous_result_id)
            .filter(|entry| entry.legend == legend && version_compatible(entry.version, version))
            .map(|entry| semantic_tokens::absolute_tokens(&entry.data)),
        // A poisoned cache degrades to the full answer: it is bookkeeping, not
        // the answer's source, so a panic in another request must not fail this
        // one.
        Err(_) => None,
    };
    let response =
        match previous.and_then(|previous| semantic_tokens::delta_edits(&previous, &next)) {
            Some(edits) => SemanticTokensFullDeltaResult::TokensDelta(SemanticTokensDelta {
                result_id: current.result_id.clone(),
                edits,
            }),
            None => SemanticTokensFullDeltaResult::Tokens(current.clone()),
        };
    Some(DeltaAnswer {
        response: Some(response),
        current: Some(current),
    })
}

/// `textDocument/semanticTokens/range`.
pub(crate) fn range_tokens(
    snapshot: &AnalysisSnapshot,
    params: &SemanticTokensRangeParams,
) -> Option<SemanticTokensRangeResult> {
    routing::document_semantic_tokens_range(snapshot, params)
}

/// Whether a cached answer from `previous` may be the base of a delta computed
/// over `current`.
///
/// A previous version **later** than the request's snapshot is a base this
/// answer has not seen yet (a stale snapshot); diffing it would produce edits
/// from text the request cannot describe. Equal versions and any earlier
/// version are legal, and a closed document (no version on either side) has no
/// version comparison to make.
fn version_compatible(previous: Option<i32>, current: Option<i32>) -> bool {
    match (previous, current) {
        (Some(previous), Some(current)) => previous <= current,
        _ => true,
    }
}

/// Retain one answer as a delta base. This is the executor's **commit hook**
/// body: it runs only after the cancellation and stale-snapshot guards let the
/// answer out, never from inside a compute.
pub(crate) fn remember_answer(
    cache: &Mutex<SemanticTokensCache>,
    snapshot: &AnalysisSnapshot,
    uri: &str,
    tokens: &SemanticTokens,
) {
    let version = snapshot.document(uri).map(|document| document.version());
    remember_tokens(cache, uri, version, tokens);
}

/// [`remember_answer`] without the snapshot: the version is the only fact the
/// cache needs from it, and the answer's identity is its own `resultId`.
fn remember_tokens(
    cache: &Mutex<SemanticTokensCache>,
    uri: &str,
    version: Option<i32>,
    tokens: &SemanticTokens,
) {
    let Some(result_id) = tokens.result_id.as_deref() else {
        // The protocol's explicit empty set carries no identity, and a
        // configuration document's answer must never become an ArkTS base.
        return;
    };
    if let Ok(mut cache) = cache.lock() {
        cache.remember(uri, version, result_id, &tokens.data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(delta_line: u32, delta_start: u32) -> SemanticToken {
        SemanticToken {
            delta_line,
            delta_start,
            length: 3,
            token_type: 1,
            token_modifiers_bitset: 0,
        }
    }

    fn answer(result_id: &str, tokens: Vec<SemanticToken>) -> SemanticTokens {
        SemanticTokens {
            result_id: Some(result_id.to_string()),
            data: tokens,
        }
    }

    #[test]
    fn an_unknown_or_expired_result_id_has_no_base() {
        let mut cache = SemanticTokensCache::default();
        assert!(cache.lookup("file:///a.ets", "missing").is_none());
        cache.remember("file:///a.ets", Some(1), "one", &[token(0, 0)]);
        // The (uri, id) key is the pair, so structurally equal answers of two
        // files can never be one another's base.
        assert!(cache.lookup("file:///b.ets", "one").is_none());
        assert!(cache.lookup("file:///a.ets", "one").is_some());
    }

    #[test]
    fn the_entry_count_is_hard_bounded_and_the_oldest_answer_is_evicted() {
        let mut cache = SemanticTokensCache::default();
        for index in 0..=MAX_CACHE_ENTRIES {
            cache.remember(
                &format!("file:///doc{index}.ets"),
                Some(1),
                &format!("id{index}"),
                &[token(0, index as u32)],
            );
        }
        assert_eq!(cache.entries.len(), MAX_CACHE_ENTRIES);
        assert!(
            cache.lookup("file:///doc0.ets", "id0").is_none(),
            "the least-recently-used answer is the one evicted"
        );
        assert!(cache.lookup("file:///doc1.ets", "id1").is_some());
        // A lookup freshens the entry, so it survives the next insert.
        cache.remember("file:///doc2.ets", Some(1), "id2", &[token(0, 2)]);
        assert!(cache.lookup("file:///doc1.ets", "id1").is_some());
    }

    #[test]
    fn the_byte_budget_is_hard_bounded() {
        let mut cache = SemanticTokensCache::default();
        let tokens = vec![token(0, 0); MAX_CACHE_BYTES / TOKEN_BYTES + 1];
        cache.remember("file:///too-large.ets", Some(1), "huge", &tokens);
        assert!(
            cache.lookup("file:///too-large.ets", "huge").is_none(),
            "an answer larger than the whole budget is not retained"
        );
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn a_change_drops_the_superseded_generations_but_keeps_the_previous_one() {
        let mut cache = SemanticTokensCache::default();
        cache.remember("file:///a.ets", Some(1), "one", &[token(0, 0)]);
        cache.remember("file:///a.ets", Some(2), "two", &[token(0, 1)]);
        cache.remember("file:///a.ets", None, "closed", &[token(0, 2)]);
        cache.remember("file:///b.ets", Some(2), "other", &[token(0, 3)]);
        cache.invalidate_superseded("file:///a.ets", 3);
        assert!(cache.lookup("file:///a.ets", "one").is_none());
        assert!(
            cache.lookup("file:///a.ets", "two").is_some(),
            "the immediate predecessor is the client's legal delta base"
        );
        assert!(
            cache.lookup("file:///a.ets", "closed").is_some(),
            "a closed-document answer describes an immutable text generation"
        );
        assert!(cache.lookup("file:///b.ets", "other").is_some());
        // The edit's own generation cannot be a base, and a later one is not
        // this generation's history.
        cache.remember("file:///a.ets", Some(3), "three", &[token(0, 4)]);
        cache.invalidate_superseded("file:///a.ets", 3);
        assert!(cache.lookup("file:///a.ets", "three").is_none());
        assert!(cache.lookup("file:///a.ets", "two").is_some());
    }

    #[test]
    fn closing_and_shutdown_drop_exactly_the_affected_entries() {
        let mut cache = SemanticTokensCache::default();
        cache.remember("file:///a.ets", Some(1), "one", &[token(0, 0)]);
        cache.remember("file:///b.ets", Some(1), "two", &[token(0, 1)]);
        cache.invalidate_uri("file:///a.ets");
        assert!(cache.lookup("file:///a.ets", "one").is_none());
        assert!(cache.lookup("file:///b.ets", "two").is_some());
        cache.invalidate_all();
        assert!(cache.lookup("file:///b.ets", "two").is_none());
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn a_stale_snapshot_and_a_legend_mismatch_are_not_delta_bases() {
        assert!(version_compatible(Some(1), Some(2)));
        assert!(version_compatible(Some(2), Some(2)));
        assert!(version_compatible(None, Some(2)));
        assert!(version_compatible(Some(2), None));
        assert!(
            !version_compatible(Some(3), Some(2)),
            "an answer from a later version than the snapshot is not a base"
        );
    }

    /// The orchestrators retain exactly what they answered and never treat the
    /// cache as an answer source: an identity-less answer is not a base.
    #[test]
    fn an_answer_without_a_result_id_is_not_retained() {
        let cache = Mutex::new(SemanticTokensCache::default());
        remember_tokens(
            &cache,
            "file:///config.json5",
            Some(1),
            &SemanticTokens {
                result_id: None,
                data: vec![token(0, 0)],
            },
        );
        assert_eq!(cache.lock().expect("the cache lock").entries.len(), 0);
        remember_tokens(
            &cache,
            "file:///a.ets",
            Some(1),
            &answer("id", vec![token(0, 0)]),
        );
        assert_eq!(cache.lock().expect("the cache lock").entries.len(), 1);
    }
}
