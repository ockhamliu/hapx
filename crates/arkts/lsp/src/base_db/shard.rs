//! Immutable sharded maps: the store structures that make a one-path
//! publication copy a bounded slice of the table instead of the whole thing
//!
//! # The defect this exists for
//!
//! `Inputs` and `Vfs` were one flat `BTreeMap`/`HashMap` per table, held behind
//! an `Arc` by every snapshot. `AnalysisHost::apply_committed` updates them
//! through `Arc::make_mut`, so the moment an **old snapshot is still pinned** —
//! which is the normal case: a request answers from one — the first change to
//! any single file deep-copied every table entry of the project, and the gate
//! view (`published_inputs_snapshot`) `clone`d the whole input table again for
//! each new revision. Measured on the review's corpus ( own
//! numbers): 100k file inputs made one single-file publication cost ~23 ms on
//! the state-owner thread, all of it copying metadata for files the change
//! never touched.
//!
//! # The shape
//!
//! A [`ShardedMap`] splits one logical map into [`SHARD_COUNT`] disjoint
//! shards, each in its own `Arc<BTreeMap>`. A write copies **one shard** (the
//! one the key hashes to) when that shard is shared, and nothing else: the
//! other shards are shared with the previous generation by refcount. The bound
//! is therefore `ceil(F / SHARD_COUNT) + slack` entries for a one-path
//! publication instead of `F`, and the shard a key lands in is a pure function
//! of the key, so two stores with equal contents have equal shards.
//!
//! Sharding changes **no answer**, and that is a property of the design rather
//! than of the tests:
//!
//! * **Iteration order is preserved exactly.** [`ShardedMap::iter`] lazily
//!   merges the shards' own sorted iterators through a heap of their fronts, so
//!   a reader sees the same globally sorted key order a single `BTreeMap`
//!   would have produced. No consumer can observe the shard layout.
//! * **Equality is content equality.** [`ShardedMap`]'s `PartialEq` compares
//!   the shard maps (the layout is a function of the keys), and ignores the
//!   work ledger below.
//! * **Uniqueness is unaffected.** A key exists in exactly one shard, decided
//!   by its hash; every accessor is a single shard lookup.
//!
//! # The work ledger
//!
//! Every mutator records what it had to copy in a [`ShardCopy`]: how many
//! shards were copied and how many entries those shards held. A write into a
//! shard nobody else holds mutates it in place and costs **zero** — which is
//! also the observable that says an old generation was released. The ledger is
//! measurement state: it never reaches an answer, it is excluded from equality,
//! and [`ShardedMap::take_copy_work`] resets it, so a caller reads the work of
//! exactly the writes it just performed ( acceptance evidence is
//! built on this counter, not on a wall-clock assertion).
//!
//! # Determinism
//!
//! The shard index comes from [`std::hash::DefaultHasher`] created with
//! [`DefaultHasher::new`], whose keys are fixed (unlike `RandomState`'s), so
//! the layout is deterministic across instances, threads and processes. The
//! layout is still an *implementation* detail: no answer may depend on it —
//! only the copy bound does, and the merge above is what keeps order
//! independent of it.

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::collections::BinaryHeap;
use std::collections::btree_map;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// How many shards one [`ShardedMap`] is split into.
///
/// It trades two constants against each other: a one-path publication copies
/// at most one shard's entries (`F / SHARD_COUNT`), while every map clone pays
/// one refcount per shard (`SHARD_COUNT` atomics). 256 keeps a 100k-entry
/// table's shard at ~400-900 entries (the measured spread of a project-shaped
/// key corpus is 1.07x the ideal) and a clone at 256 atomics — both negligible
/// next to the entries the old flat table copied.
pub const SHARD_COUNT: usize = 256;

/// The copy-on-write work one write performed, in metadata entries (issue
///
/// `copied_shards` counts shards whose storage was duplicated because another
/// generation still held it; `copied_entries` is what those shards held — the
/// entries the write had to visit *and* copy. A shard the writer owned alone is
/// copied in place: it costs nothing here, which is what makes this ledger the
/// evidence that a bounded amount of metadata was touched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShardCopy {
    pub copied_shards: usize,
    pub copied_entries: usize,
}

impl ShardCopy {
    /// Fold `other` into this report.
    pub fn add(&mut self, other: ShardCopy) {
        self.copied_shards += other.copied_shards;
        self.copied_entries += other.copied_entries;
    }

    /// Whether no shard was copied at all.
    pub fn is_empty(&self) -> bool {
        self.copied_shards == 0 && self.copied_entries == 0
    }
}

/// Which shard a key belongs to: the fixed-key hash of the key, modulo the
/// shard count.
pub(crate) fn shard_of<K: Hash + ?Sized>(key: &K) -> usize {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    (hasher.finish() % SHARD_COUNT as u64) as usize
}

/// One logical map split into [`SHARD_COUNT`] copy-on-write shards.
///
/// The public surface is the one a `BTreeMap` would offer, minus raw access to
/// a shard: every mutator keeps the logical length and the work ledger exact,
/// which is why callers cannot hold a `&mut BTreeMap` of their own.
#[derive(Debug)]
pub struct ShardedMap<K, V> {
    shards: Vec<Arc<BTreeMap<K, V>>>,
    /// The logical entry count, maintained by the mutators so `len`, the
    /// metrics readings and `is_empty` stay O(1).
    len: usize,
    work: ShardCopy,
}

/// The one empty shard every fresh (and every newly touched) shard starts from.
///
/// Sharing it is what makes a fresh map or a clone cost no allocation at all:
/// the slots are refcounts on one empty map, and the first write to a slot
/// copies that empty map (which allocates nothing until its first insert).
fn empty_shard<K, V>() -> Arc<BTreeMap<K, V>> {
    Arc::new(BTreeMap::new())
}

impl<K: Ord + Hash, V> ShardedMap<K, V> {
    /// An empty map: [`SHARD_COUNT`] refcounts on one empty shard.
    pub fn new() -> ShardedMap<K, V> {
        let empty = empty_shard();
        ShardedMap {
            shards: (0..SHARD_COUNT).map(|_| Arc::clone(&empty)).collect(),
            len: 0,
            work: ShardCopy::default(),
        }
    }

    /// The value for `key`, when the map holds it.
    ///
    /// `key` is borrowed as `Q` the way `BTreeMap`'s own lookups are, so a
    /// `PathBuf`-keyed map answers a `&Path` without materializing a key.
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Ord + Hash + ?Sized,
    {
        self.shards[shard_of(key)].get(key)
    }

    /// Whether the map holds `key`.
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + Hash + ?Sized,
    {
        self.shards[shard_of(key)].contains_key(key)
    }

    /// The number of entries, in O(1).
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the map holds no entry.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Every `(key, value)` pair, in the sorted key order a single `BTreeMap`
    /// would iterate in.
    pub fn iter(&self) -> SortedIter<'_, K, V> {
        SortedIter::new(&self.shards)
    }

    /// Every key, sorted.
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(key, _)| key)
    }

    /// Every value, in sorted key order.
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }

    /// The work ledger of the writes since the last read, resetting it.
    pub fn take_copy_work(&mut self) -> ShardCopy {
        std::mem::take(&mut self.work)
    }

    /// The work ledger as it stands, without resetting it.
    pub fn copy_work(&self) -> ShardCopy {
        self.work
    }

    /// Entries in one deterministic storage shard, sorted by key. This is the
    /// bounded read used by derived per-shard identities.
    pub(crate) fn iter_shard(&self, index: usize) -> btree_map::Iter<'_, K, V> {
        self.shards[index].iter()
    }
}

impl<K: Ord + Hash + Clone, V: Clone> ShardedMap<K, V> {
    /// Insert or replace `key`, returning the previous value.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        let shard = self.shard_mut(&key);
        let previous = shard.insert(key, value);
        if previous.is_none() {
            self.len += 1;
        }
        previous
    }

    /// Remove `key`, returning its value.
    ///
    /// A key the map does not hold copies nothing: the shard is inspected
    /// through its shared handle first, and only a removal that will happen
    /// copies it.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Ord + Hash + ?Sized,
    {
        let index = shard_of(key);
        if !self.shards[index].contains_key(key) {
            return None;
        }
        let shard = self.shard_mut(key);
        let removed = shard.remove(key);
        if removed.is_some() {
            self.len -= 1;
        }
        removed
    }

    /// The shard `key` belongs to, copied when another generation holds it.
    ///
    /// `Arc::make_mut` is the copy-on-write step: it mutates in place while the
    /// writer is the only holder (no work) and duplicates the shard otherwise
    /// (recorded in the ledger). The strong-count test is a *reporting* race
    /// only: the store has one writer (the state owner), so a wrong reading
    /// could mis-count the ledger but never corrupt a shard.
    fn shard_mut<Q>(&mut self, key: &Q) -> &mut BTreeMap<K, V>
    where
        K: Borrow<Q>,
        Q: Ord + Hash + ?Sized,
    {
        let index = shard_of(key);
        // An **empty** shard is not reported: `new` shares one empty shard as
        // every slot's starting point, so duplicating it is a constant, and it
        // copies no metadata entry. The ledger is about populated shards —
        // "which metadata was visited and copied" — which is what the
        // acceptance bound is stated over.
        if Arc::strong_count(&self.shards[index]) > 1 && !self.shards[index].is_empty() {
            self.work.copied_shards += 1;
            self.work.copied_entries += self.shards[index].len();
        }
        Arc::make_mut(&mut self.shards[index])
    }
}

impl<K: Ord + Hash, V> Default for ShardedMap<K, V> {
    fn default() -> ShardedMap<K, V> {
        ShardedMap::new()
    }
}

impl<K: Ord + Hash, V> Clone for ShardedMap<K, V> {
    /// A clone shares every shard and starts with an empty ledger: duplicating
    /// the map copied no entry, only refcounts.
    fn clone(&self) -> ShardedMap<K, V> {
        ShardedMap {
            shards: self.shards.clone(),
            len: self.len,
            work: ShardCopy::default(),
        }
    }
}

impl<K: Ord + Hash + PartialEq, V: PartialEq> PartialEq for ShardedMap<K, V> {
    /// Content equality. Two maps with equal entries have equal shards — the
    /// shard is a pure function of the key — so comparing the shards is exact;
    /// the work ledger is measurement state and is deliberately ignored.
    fn eq(&self, other: &ShardedMap<K, V>) -> bool {
        self.len == other.len && self.shards == other.shards
    }
}

/// The front of one shard's iterator: its next `(key, value)` pair.
struct Front<'a, K, V> {
    key: &'a K,
    value: &'a V,
    /// Which shard this front came from: the cursor to advance next.
    shard: usize,
}

impl<K: Ord, V> PartialEq for Front<'_, K, V> {
    fn eq(&self, other: &Front<'_, K, V>) -> bool {
        self.key == other.key
    }
}

impl<K: Ord, V> Eq for Front<'_, K, V> {}

impl<K: Ord, V> PartialOrd for Front<'_, K, V> {
    fn partial_cmp(&self, other: &Front<'_, K, V>) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: Ord, V> Ord for Front<'_, K, V> {
    /// Reversed, so the max-heap [`BinaryHeap`] pops the **smallest** key: the
    /// merge's next item in sorted order.
    fn cmp(&self, other: &Front<'_, K, V>) -> std::cmp::Ordering {
        other.key.cmp(self.key)
    }
}

/// A lazy, globally sorted merge over the shards' own sorted iterators.
pub struct SortedIter<'a, K, V> {
    cursors: Vec<btree_map::Iter<'a, K, V>>,
    fronts: BinaryHeap<Front<'a, K, V>>,
}

impl<'a, K: Ord, V> SortedIter<'a, K, V> {
    fn new(shards: &'a [Arc<BTreeMap<K, V>>]) -> SortedIter<'a, K, V> {
        let mut cursors = Vec::with_capacity(shards.len());
        let mut fronts = BinaryHeap::with_capacity(shards.len());
        for (index, shard) in shards.iter().enumerate() {
            let mut cursor = shard.iter();
            if let Some((key, value)) = cursor.next() {
                fronts.push(Front {
                    key,
                    value,
                    shard: index,
                });
            }
            cursors.push(cursor);
        }
        SortedIter { cursors, fronts }
    }
}

impl<'a, K: Ord, V> Iterator for SortedIter<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<(&'a K, &'a V)> {
        let front = self.fronts.pop()?;
        if let Some((key, value)) = self.cursors[front.shard].next() {
            self.fronts.push(Front {
                key,
                value,
                shard: front.shard,
            });
        }
        Some((front.key, front.value))
    }
}

/// A list of values in **insertion order**, split into fixed-size chunks, each
/// behind an `Arc`.
///
/// It is what keeps `Vfs`'s `FileId` meaning exactly what it meant before the
/// chunking: an id is the index of an insertion, `FileId::from_raw(index)`, and
/// a chunk is [`CHUNK_LEN`] consecutive indices. Appending copies one chunk at
/// most, and nothing about the id space moves.
#[derive(Debug)]
pub struct PositionalChunks<V> {
    chunks: Vec<Arc<Vec<V>>>,
    len: usize,
    work: ShardCopy,
}

/// How many values one [`PositionalChunks`] chunk holds.
pub const CHUNK_LEN: usize = 256;

impl<V> PositionalChunks<V> {
    /// An empty list.
    pub fn new() -> PositionalChunks<V> {
        PositionalChunks {
            chunks: Vec::new(),
            len: 0,
            work: ShardCopy::default(),
        }
    }

    /// The number of values, in O(1).
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the list holds no value.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The value at `index`.
    pub fn get(&self, index: usize) -> Option<&V> {
        let chunk = self.chunks.get(index / CHUNK_LEN)?;
        chunk.get(index % CHUNK_LEN)
    }

    /// Every value, in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = &V> {
        self.chunks.iter().flat_map(|chunk| chunk.iter())
    }

    /// The work ledger of the appends since the last read, resetting it.
    pub fn take_copy_work(&mut self) -> ShardCopy {
        std::mem::take(&mut self.work)
    }
}

impl<V: Clone> PositionalChunks<V> {
    /// Append `value`, returning its index.
    pub fn push(&mut self, value: V) -> usize {
        let index = self.len;
        let chunk = index / CHUNK_LEN;
        if chunk == self.chunks.len() {
            self.chunks.push(Arc::new(Vec::with_capacity(CHUNK_LEN)));
        }
        if Arc::strong_count(&self.chunks[chunk]) > 1 && !self.chunks[chunk].is_empty() {
            self.work.copied_shards += 1;
            self.work.copied_entries += self.chunks[chunk].len();
        }
        Arc::make_mut(&mut self.chunks[chunk]).push(value);
        self.len += 1;
        index
    }
}

impl<V> Default for PositionalChunks<V> {
    fn default() -> PositionalChunks<V> {
        PositionalChunks::new()
    }
}

impl<V> Clone for PositionalChunks<V> {
    /// A clone shares every chunk and starts with an empty ledger.
    fn clone(&self) -> PositionalChunks<V> {
        PositionalChunks {
            chunks: self.chunks.clone(),
            len: self.len,
            work: ShardCopy::default(),
        }
    }
}

impl<V: PartialEq> PartialEq for PositionalChunks<V> {
    fn eq(&self, other: &PositionalChunks<V>) -> bool {
        self.len == other.len && self.chunks == other.chunks
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fresh<V>() -> ShardedMap<PathBuf, V> {
        ShardedMap::new()
    }

    /// The merge preserves exactly what a single `BTreeMap` would iterate:
    /// every key once, in sorted order — the property that makes the shard
    /// layout unobservable.
    #[test]
    fn iteration_is_sorted_and_complete() {
        let mut reference: BTreeMap<PathBuf, usize> = BTreeMap::new();
        let mut sharded: ShardedMap<PathBuf, usize> = fresh();
        for index in 0..2_000usize {
            let path = PathBuf::from(format!(
                "/project/module_{}/src/main/ets/feature_{}/file_{index}.ets",
                index % 7,
                index % 31
            ));
            reference.insert(path.clone(), index);
            sharded.insert(path, index);
        }
        let merged: Vec<(&PathBuf, &usize)> = sharded.iter().collect();
        let expected: Vec<(&PathBuf, &usize)> = reference.iter().collect();
        assert_eq!(merged, expected, "the merge is the BTreeMap's own order");
        assert_eq!(sharded.len(), reference.len());
    }

    /// An empty map iterates as nothing, and a key it does not hold copies
    /// nothing.
    #[test]
    fn absent_keys_and_removals_copy_nothing() {
        let mut map: ShardedMap<PathBuf, usize> = fresh();
        assert_eq!(map.iter().next(), None);
        assert!(map.is_empty());
        assert_eq!(map.remove(&PathBuf::from("/absent")), None);
        assert!(map.take_copy_work().is_empty(), "a miss copies no shard");

        map.insert(PathBuf::from("/present"), 1);
        let installed = map.take_copy_work();
        assert!(installed.copied_entries <= 1, "{installed:?}");
        // Nobody else holds the shard, so the removal is in place.
        assert_eq!(map.remove(&PathBuf::from("/present")), Some(1));
        assert!(
            map.take_copy_work().is_empty(),
            "a sole-owner write copies nothing"
        );
        assert!(map.is_empty());
    }

    /// A write while another holder pins the map copies **one** shard, and the
    /// ledger reports its size — the bound is about.
    #[test]
    fn a_write_under_a_pinned_generation_copies_one_shard() {
        let mut map: ShardedMap<PathBuf, usize> = fresh();
        for index in 0..10_000usize {
            map.insert(
                PathBuf::from(format!("/project/file_{index:06}.ets")),
                index,
            );
        }
        let _pinned = map.clone();
        let mut work = ShardCopy::default();
        for index in 0..10usize {
            map.insert(
                PathBuf::from(format!("/project/file_{index:06}.ets")),
                index + 1,
            );
            work.add(map.take_copy_work());
        }
        let bound = 10 * (10_000_usize.div_ceil(SHARD_COUNT) + 1);
        assert!(
            work.copied_entries <= bound,
            "each write copies one shard at most: {work:?} > {bound}"
        );
        assert!(work.copied_entries > 0, "the shards were shared: {work:?}");
    }

    /// Dropping every other holder makes the next write a copy of nothing: the
    /// ledger is how "the old generation was released" becomes observable.
    #[test]
    fn a_released_generation_makes_the_next_write_in_place() {
        let mut map: ShardedMap<PathBuf, usize> = fresh();
        for index in 0..1_000usize {
            map.insert(
                PathBuf::from(format!("/project/file_{index:04}.ets")),
                index,
            );
        }
        {
            let _pinned = map.clone();
            map.insert(PathBuf::from("/project/file_0000.ets"), 7);
            assert!(
                !map.take_copy_work().is_empty(),
                "while pinned, the write copies its shard"
            );
        }
        map.insert(PathBuf::from("/project/file_0001.ets"), 8);
        assert!(
            map.take_copy_work().is_empty(),
            "with the pinned generation gone the write is in place"
        );
    }

    /// Equality is content equality and ignores the work ledger.
    #[test]
    fn equality_ignores_the_work_ledger() {
        let mut one: ShardedMap<PathBuf, usize> = fresh();
        let mut two: ShardedMap<PathBuf, usize> = fresh();
        for index in 0..100usize {
            one.insert(PathBuf::from(format!("/p/{index}")), index);
        }
        let _pinned = one.clone();
        one.insert(PathBuf::from("/p/0"), 99);
        for index in 0..100usize {
            two.insert(PathBuf::from(format!("/p/{index}")), index);
        }
        two.insert(PathBuf::from("/p/0"), 99);
        assert_eq!(one, two);
    }

    /// `PositionalChunks` keeps insertion order across chunk boundaries and
    /// reports the one chunk an append copies.
    #[test]
    fn positional_chunks_keep_order_and_bound_the_copy() {
        let mut chunks: PositionalChunks<String> = PositionalChunks::new();
        for index in 0..(CHUNK_LEN * 2 + 3) {
            let pushed = chunks.push(format!("uri-{index}"));
            assert_eq!(pushed, index, "the index is the insertion order");
        }
        let listed: Vec<String> = chunks.iter().cloned().collect();
        assert_eq!(listed.len(), CHUNK_LEN * 2 + 3);
        assert_eq!(listed[0], "uri-0");
        assert_eq!(listed[CHUNK_LEN], format!("uri-{CHUNK_LEN}"));
        for (index, value) in listed.iter().enumerate() {
            assert_eq!(chunks.get(index).map(String::as_str), Some(value.as_str()));
        }
        assert_eq!(chunks.get(listed.len()), None);

        let _pinned = chunks.clone();
        chunks.push("uri-last".to_string());
        let work = chunks.take_copy_work();
        assert_eq!(
            work.copied_shards, 1,
            "one append copies one chunk: {work:?}"
        );
        assert!(
            work.copied_entries <= CHUNK_LEN,
            "a chunk holds at most CHUNK_LEN values: {work:?}"
        );
    }
}
