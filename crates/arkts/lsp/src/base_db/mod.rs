//! Stable input identities and inputs shared by the project loader and the
//! analysis layer.
//!
//! This module performs no filesystem IO of its own: loading code reads text
//! and directory listings through the [`LoaderIo`] seam, gathers them into an
//! [`InputTransaction`], and queries read the frozen [`Inputs`] the state owner
//! published. [`LayeredView`] is the read path a query uses: frozen inputs
//! first, provider only on a miss.

mod change;
mod file_id;
mod inputs;
mod io;
mod shard;
mod source_root;
mod vfs;

pub use change::{InputChange, InputDelta, InputTransaction};
// The workspace's one lexical normalization lives in the shared project model
// `base_db` keeps its long-standing re-export so every existing
// resolution path still names this crate's seam.
pub use file_id::{FileId, SourceRootId};
pub use hapx_project::paths::normalize_lexically;
pub use inputs::{BackingBytes, DirInput, FileInput, Inputs, InputsStats, LayeredView};
pub use io::{
    CacheLookup, DEFAULT_DIR_ENTRY_LIMIT, DEFAULT_DIR_SNAPSHOT_BUDGET_BYTES, DirAnswer, DirCursor,
    DirListing, DirPage, DirPageSnapshot, DirPageStep, DirScanCounts, DirSnapshot, EntryKind,
    FsLoaderIo, FsScanCounters, GenerationCache, GenerationMapper, InputError, InputView, LoadOp,
    LoaderIo, MAX_DIR_SNAPSHOT_BYTES, MAX_INPUT_FILE_BYTES, MappedLoaderIo, MemLoaderIo,
    RecordingFsLoaderIo, SeamMemo, SeamView, SharedLoaderIo, SharedView, SystemMapper,
    generation_is_safe_to_read, generation_still_matches, open_mapped_generation, path_key,
    read_bytes_within_limit, within_input_limit,
};
pub use shard::{CHUNK_LEN, PositionalChunks, SHARD_COUNT, ShardCopy, ShardedMap};
pub use source_root::{SourceRootConfig, SourceRootRegistry, parse_config_for};
pub use vfs::Vfs;
