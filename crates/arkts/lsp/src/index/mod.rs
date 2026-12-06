//! Caches and the persistent public-surface index (design §14.4).
//!
//! Persistence is a replaceable optimization that must never change query
//! results: [`persistent`] is the sharded public-surface generation
//! defines, [`posting`] is the generation's identity-keyed occurrence posting
//! and [`memory`] is the in-memory directory memo
//! resolution uses.

pub mod identity;
pub mod memory;
pub mod persistent;
pub mod persistent_host;
pub mod posting;
pub mod shard;

pub use memory::DirCache;
pub use persistent::{
    CancelFlag, Cancelled, CandidateKey, CandidatePage, CandidateRow, IndexBuild, IndexBuildReport,
    IndexUnusable, MAX_INDEX_FILE_BYTES, MemberKey, MemberPage, PublishError, Published,
    QueryStats, SurfaceIndex,
};
pub use persistent_host::{IndexRefresh, PersistentIndex, PersistentIndexStats, PostingSnapshot};
pub use posting::{OccurrencePosting, PostingEntry};
