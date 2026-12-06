//! In-memory URI-to-file identity mapping.

use super::FileId;
use super::shard::{PositionalChunks, ShardCopy, ShardedMap};

/// An IO-free interner for file locations.
///
/// Entries are never removed: closing and reopening a document therefore
/// preserves its `FileId`. File contents and open/closed state belong to the
/// analysis database, not to this mapping.
///
/// # The two tables, and why they are sharded
///
/// The interner is two tables: the URI→`FileId` lookup and the `FileId`→URI
/// list whose **index is the id** (`FileId::from_raw(index)`) and whose order
/// is therefore part of the id space. Both are copy-on-write here so that an
/// old snapshot staying pinned does not make the next single interning copy
/// every URI:
///
/// * the lookup is a [`ShardedMap`], so interning copies the one shard the URI
///   hashes to;
/// * the list is [`PositionalChunks`], so appending copies the one chunk the
///   new index lands in — never the whole list, and never a renumbering: the id
///   is still the insertion index, which is what keeps every `FileId` an old
///   snapshot holds meaning the URI it meant.
#[derive(Clone, Debug, Default)]
pub struct Vfs {
    by_uri: ShardedMap<String, FileId>,
    uris: PositionalChunks<String>,
}

impl Vfs {
    pub fn new() -> Vfs {
        Vfs::default()
    }

    /// Return the existing identity for `uri`, or allocate a new stable one.
    pub fn intern(&mut self, uri: impl Into<String>) -> FileId {
        let uri = uri.into();
        if let Some(file_id) = self.by_uri.get(&uri) {
            return *file_id;
        }
        // The id is the insertion index, exactly as it was before the chunking:
        // a `FileId` names the same URI in every generation.
        let raw = u32::try_from(self.uris.len()).expect("VFS exhausted FileId space");
        let file_id = FileId::from_raw(raw);
        self.uris.push(uri.clone());
        self.by_uri.insert(uri, file_id);
        file_id
    }

    /// The identity `uri` already has, when it was interned.
    ///
    /// The lookup borrows the key (`ShardedMap::get::<str>`), so answering a
    /// request path's `AnalysisHost::{file_id, document, save}` allocates
    /// nothing for the lookup itself.
    pub fn file_id(&self, uri: &str) -> Option<FileId> {
        self.by_uri.get(uri).copied()
    }

    pub fn uri(&self, file_id: FileId) -> Option<&str> {
        let index = usize::try_from(file_id.raw()).ok()?;
        self.uris.get(index).map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.uris.len()
    }

    pub fn is_empty(&self) -> bool {
        self.uris.is_empty()
    }

    /// Bytes of the interned URI strings, summed by walking the interner.
    ///
    /// A measurement accessor for the runtime metrics contract: it
    /// is O(known files) and allocates nothing, which is why only an explicit
    /// deep snapshot reads it — never a periodic sample. It changes no answer
    /// and walks only the interner's own strings.
    pub fn uri_bytes(&self) -> usize {
        self.uris.iter().map(String::len).sum()
    }

    /// The copy-on-write work the internings since the last read performed,
    /// resetting the ledger.
    ///
    /// One intern copies the lookup shard the URI hashes to and the URI chunk
    /// the new index lands in — never the whole table.
    pub fn take_publish_work(&mut self) -> ShardCopy {
        let mut work = self.by_uri.take_copy_work();
        work.add(self.uris.take_copy_work());
        work
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_db::CHUNK_LEN;

    #[test]
    fn intern_is_stable_and_bidirectional() {
        let mut vfs = Vfs::new();
        let a = vfs.intern("file:///workspace/a.ets");
        let b = vfs.intern("file:///workspace/b.ets");
        assert_ne!(a, b);
        assert_eq!(vfs.intern("file:///workspace/a.ets"), a);
        assert_eq!(vfs.file_id("file:///workspace/a.ets"), Some(a));
        assert_eq!(vfs.uri(b), Some("file:///workspace/b.ets"));
        assert_eq!(vfs.len(), 2);
    }

    #[test]
    fn cloned_mapping_is_an_immutable_point_in_time() {
        let mut current = Vfs::new();
        let a = current.intern("file:///workspace/a.ets");
        let snapshot = current.clone();
        current.intern("file:///workspace/b.ets");
        assert_eq!(snapshot.uri(a), Some("file:///workspace/a.ets"));
        assert_eq!(snapshot.len(), 1);
        assert_eq!(current.len(), 2);
    }

    /// The id of a URI is its **insertion index**, across chunk boundaries:
    /// chunking must not renumber anything an old snapshot already holds.
    #[test]
    fn ids_stay_the_insertion_index_across_chunks() {
        let mut vfs = Vfs::new();
        let total = CHUNK_LEN * 2 + 5;
        for index in 0..total {
            let file_id = vfs.intern(format!("file:///workspace/file_{index}.ets"));
            assert_eq!(
                usize::try_from(file_id.raw()).expect("an index"),
                index,
                "the id is the insertion order"
            );
        }
        assert_eq!(vfs.len(), total);
        for index in 0..total {
            assert_eq!(
                vfs.uri(FileId::from_raw(index as u32)),
                Some(format!("file:///workspace/file_{index}.ets").as_str()),
                "every id round-trips through the chunks"
            );
        }
        assert_eq!(vfs.uri(FileId::from_raw(total as u32)), None);
    }

    /// One interning under a pinned snapshot copies one lookup shard and one
    /// URI chunk — never the whole table.
    #[test]
    fn interning_under_a_pinned_snapshot_copies_one_shard_and_one_chunk() {
        let mut vfs = Vfs::new();
        let total = 10_000usize;
        for index in 0..total {
            vfs.intern(format!("file:///workspace/file_{index:05}.ets"));
        }
        // The corpus build is not the publication under measurement: reading
        // the ledger here is what a publication does between two writes.
        let _ = vfs.take_publish_work();
        let _pinned = vfs.clone();
        vfs.intern("file:///workspace/new.ets");
        let work = vfs.take_publish_work();
        assert_eq!(work.copied_shards, 2, "one lookup shard and one chunk");
        assert!(
            work.copied_entries <= 4 * total / super::super::SHARD_COUNT + CHUNK_LEN + 1,
            "the copy is a shard plus a chunk, not the table: {work:?}"
        );
        assert!(
            work.copied_entries * 4 < total,
            "the copy is a small fraction of the interner: {work:?}"
        );
    }

    /// The lookup borrows its key instead of materializing one.
    ///
    /// A borrowed key and an owned one answer *identically* — the same
    /// `FileId` — so no behavioural assertion can tell them apart; the
    /// difference is one `String` allocation on the request path
    /// (`AnalysisHost::{file_id, document, save}`), which is what
    /// removes. The evidence is therefore a structural scan of the lookup's own
    /// body, the way this repository pins "no subprocess in the metrics
    /// modules"; the behavioural half stays the round-trip test above.
    #[test]
    fn the_lookup_borrows_its_key_instead_of_allocating_one() {
        let source =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/base_db/vfs.rs"))
                .expect("the vfs source is readable");
        let code = arkts_lsp_test_support::source_scan::blank_tests_and_comments(&source);
        let signature = code
            .find("pub fn file_id(&self, uri: &str)")
            .expect("the lookup keeps its borrowed `&str` parameter");
        let body = &code[signature..];
        let end = body
            .find("\n    }")
            .expect("the lookup's body has a closing brace");
        let body = &body[..end];
        assert!(
            body.contains("self.by_uri.get(uri)"),
            "the lookup must hand the borrowed key to the sharded map: {body}"
        );
        assert!(
            !body.contains("to_string") && !body.contains("String::from"),
            "the lookup must not materialize a key: {body}"
        );
    }
}
