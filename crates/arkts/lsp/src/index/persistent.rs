//! The persistent, sharded public-surface index.
//!
//! # What it is, and what it is not
//!
//! It is the **generation** the whole-project completion surface is read from:
//! one manifest plus a bounded set of shard files ([`super::shard`]) holding
//! every indexed module's published surface, its declaration identities and the
//! `(file, surface digest)` pairs each surface was assembled from.
//!
//! It is **not** a second symbol truth. Every row is produced by the catalog's
//! own assembly path ([`crate::analysis::imports::catalog::build_catalog`]), and
//! every rebuild of a dirty surface goes through that same path, so a generation
//! can never describe a surface the live build would not. What the index adds is
//! *lifecycle*: an identity that refuses a stale generation, a byte format that
//! survives a restart, atomic publication, exact rebuild on any failure, and an
//! invalidation decision made per file and per consumed surface digest instead
//! of per request.
//!
//! # The three paths
//!
//! * **cold build** — [`SurfaceIndex::build`]: assemble every module from source
//!   and record the per-file digests.
//! * **warm load** — [`SurfaceIndex::load`]: map the manifest and its shards
//!   through `arkts-mmap-text`, verify magic/schema/identity/checksums, and
//!   decode. Any failure is an [`IndexUnusable`] — never a partially trusted
//!   generation, never a stale candidate.
//! * **incremental rebuild** — [`SurfaceIndex::rebuild`]: re-derive only what
//!   moved. A file whose **own surface** digest is unchanged (a body-only edit)
//!   invalidates nothing at all: every module row, the coverage and the
//!   candidate set are reused as they are. A changed surface dirties the modules
//!   that consumed it, and the assembly is **targeted**: exactly those modules
//!   are assembled, plus the modules a moved row reaches (a derived class whose
//!   base moved, for instance), while every other row and untouched shard keeps
//!   its bytes. The invalidation frontier stops at a module whose row did not
//!   move, so importing a changed surface does not spread the work across the
//!   whole import graph.
//!
//! # Fail-closed targeting
//!
//! The targeted path produces the same coverage a full build would by
//! recomputing it from the module list, every row's `complete` flag and the
//! traversal holes the fresh assemblies produced. A previous generation whose
//! coverage carries a **traversal** hole (`UnresolvedExport`, `ReExportDepth`)
//! has no per-module attribution for it in the persisted rows, and a fresh
//! assembly that introduces one has the same problem. In either case the plan
//! cannot prove coverage equality, so [`SurfaceIndex::rebuild`] assembles every
//! module and reports the reason in
//! [`IndexBuildReport::full_fallback`] — never a compromised coverage row.
//!
//! # Publication
//!
//! [`SurfaceIndex::publish`] writes the whole generation into a temporary
//! directory beside its final name, verifies every file by reading it back, and
//! only then renames the directory into place — the rename is the single moment
//! the generation becomes visible. Any failure removes the temporary directory
//! and leaves the store exactly as it was. A generation is immutable once
//! published; its directory is removed when the last [`SurfaceIndex`]
//! referencing it is dropped.
//!
//! # Caps
//!
//! [`SurfaceIndex::candidates`] answers a prefix query with an explicit
//! [`CandidatePage`]: `truncated` says a cap cut the list, and `refinement`
//! names the prefix a client asks for next. Every matching declaration is
//! therefore reachable by iterating refinements — a cap can shorten one answer
//! but can never hide a candidate permanently.
//!
//! # One documented limit
//!
//! A loaded generation answers the completeness **flags** exactly and carries
//! its coverage gaps as their recorded diagnostic spellings
//! ([`SurfaceIndex::gap_report`]); it does not rebuild the typed
//! [`CoverageGap`](crate::analysis::imports::catalog::CoverageGap) list, because
//! that list is a projection of a build and re-parsing a spelling into it would
//! be a second source of truth for the gap vocabulary. A consumer that needs the
//! typed reasons asks the live build; a consumer that needs "may I present this
//! as the whole list" reads the flags, which are exact.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use arkts_mmap_text::MappedBytes;

use crate::analysis::imports::catalog::{
    CatalogBuild, CatalogModule, CoverageGap, HeritageRow, ImportCatalog, ImportCatalogStats,
    ImportCoverage, MemberRow, ModuleIdentity, ModuleTier, build_catalog, own_surface_digest,
};
use crate::analysis::imports::path_index::{PathModule, enumerate_module_list};
use crate::analysis::module_graph::ModuleGraph;
use crate::analysis::semantics::Semantics;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::base_db::path_key;
use crate::syntax::ast::ItemKind;

use super::identity::{IndexIdentity, digest_bytes, hex};
use super::shard::{
    CoverageRow, FileRow, IndexStats, Manifest, ModuleRow, PostingRow, ShardEntry, bucket_of,
    decode_manifest, decode_shard, encode_manifest, encode_shard, frame,
};

/// How large one index file may be when it is mapped back.
///
/// A generation is hapx's own output; the limit exists so a corrupt or hostile
/// file cannot make the loader map an unbounded range. 512 MiB is far above any
/// real generation and far below anything that would be a mistake to map.
pub const MAX_INDEX_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// The manifest's file name inside a generation directory.
const MANIFEST_FILE: &str = "manifest.bin";

/// The file name of one shard.
fn shard_file(bucket: usize) -> String {
    format!("shard-{bucket:02}.bin")
}

/// Why a persisted generation cannot be used.
///
/// Every variant leads to the same action — discard it and rebuild from source
/// — and they are kept apart so a report can say which one happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexUnusable {
    /// The generation directory is not there.
    Missing,
    /// A file could not be read (permissions, a race, a deleted directory).
    Unreadable { path: PathBuf, reason: String },
    /// A file is not a decodable index file (magic, schema, bounds, tags).
    Corrupt { path: PathBuf, reason: String },
    /// A checksum did not match the bytes.
    Checksum { path: PathBuf },
    /// The manifest's identity is not the one asked for.
    Identity { difference: &'static str },
    /// A shard the manifest names is absent.
    ShardMissing { bucket: usize },
    /// A shard's bytes are not the ones the manifest recorded.
    ShardMismatch { bucket: usize },
}

impl std::fmt::Display for IndexUnusable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IndexUnusable::Missing => formatter.write_str("no generation is published"),
            IndexUnusable::Unreadable { path, reason } => {
                write!(formatter, "{}: {reason}", path.display())
            }
            IndexUnusable::Corrupt { path, reason } => {
                write!(formatter, "{}: {reason}", path.display())
            }
            IndexUnusable::Checksum { path } => {
                write!(formatter, "{}: checksum mismatch", path.display())
            }
            IndexUnusable::Identity { difference } => {
                write!(formatter, "the generation's {difference} identity moved")
            }
            IndexUnusable::ShardMissing { bucket } => {
                write!(formatter, "shard {bucket} is missing")
            }
            IndexUnusable::ShardMismatch { bucket } => {
                write!(formatter, "shard {bucket} is not the one recorded")
            }
        }
    }
}

/// Why a publication did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishError {
    pub reason: String,
}

impl std::fmt::Display for PublishError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.reason)
    }
}

/// A cooperative cancellation flag for a rebuild.
///
/// A cancelled rebuild answers [`Cancelled`] and produces **no** generation, so
/// a cancelled build has nothing a caller could publish.
#[derive(Debug, Default, Clone)]
pub struct CancelFlag(Arc<std::sync::atomic::AtomicBool>);

impl CancelFlag {
    pub fn new() -> CancelFlag {
        CancelFlag::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// A rebuild was cancelled before it produced a generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled;

/// What one build or rebuild did, for a report. Measurement state: no answer
/// reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexBuildReport {
    /// A cold build assembled everything.
    pub cold: bool,
    /// File rows reused without re-lowering the file.
    pub reused_files: usize,
    /// File rows whose content moved and were re-lowered to compare surfaces.
    pub reextracted_files: usize,
    /// Files whose **own surface** moved, which is what dirties modules.
    pub dirty_files: usize,
    /// Module rows reused byte-for-byte.
    pub reused_modules: usize,
    /// Module rows the exact rebuild replaced.
    pub rebuilt_modules: usize,
    /// Module rows the rebuild's assembly actually walked.
    ///
    /// A targeted rebuild assembles **exactly the modules the dirty surfaces
    /// reach** and reuses every other row byte-for-byte, so this is the work
    /// spent, not the project's module count. It grows from the modules that
    /// consume a dirty file, and only to a module whose *row* moved — a module
    /// that imports the changed surface but publishes the same rows never
    /// spreads the invalidation further. See [`assembled`](Self::assembled) for
    /// the targets behind the count, and [`full_fallback`](Self::full_fallback)
    /// for the cases the targeted path refuses to guess and
    /// assembles everything instead.
    pub assembled_modules: usize,
    /// The module targets [`assembled_modules`](Self::assembled_modules) counts.
    ///
    /// The set is the report's own record of the same fact: a targeted rebuild
    /// never assembles a target that is not here, and a cold build or a
    /// fail-closed fallback lists every module.
    pub assembled: BTreeSet<PathBuf>,
    /// Why this rebuild assembled **every** module instead of only the affected
    /// ones, if it did.
    ///
    /// The targeted path fails closed, rather than compromising an answer, when
    /// it cannot attribute what it would reuse: a previous generation whose
    /// coverage has a traversal hole (`UnresolvedExport`/`ReExportDepth`) has no
    /// per-module attribution for that hole, so the coverage a targeted rebuild
    /// reported could not be proved equal to a full build's. `None` means the
    /// targeted plan ran (or the build was cold, which is always complete).
    pub full_fallback: Option<&'static str>,
    /// Shard buckets whose bytes are identical to the previous generation's.
    pub reused_shards: usize,
    /// Shard buckets whose bytes moved.
    pub rebuilt_shards: usize,
}

/// The store a generation was loaded from: its directory and the mappings that
/// keep it file-backed.
///
/// A loaded generation does **not** own its directory: the store does, and a
/// warm start depends on the directory outliving the process that read it. The
/// directory is reclaimed when a **newer** generation supersedes it
/// ([`SurfaceIndex::publish`] sweeps the generations it replaces), and a handle
/// for a superseded generation keeps reading its mapping — the mapping holds the
/// inode alive after the directory entry is gone — until the last reference to
/// it is released.
#[derive(Debug)]
struct StoreHandle {
    dir: PathBuf,
    /// The mappings the generation was validated through, kept alive so the
    /// file-backed bytes stay mapped for as long as the generation is.
    mapped: Vec<Arc<MappedBytes>>,
}

/// One immutable public-surface generation.
/// Where one indexed row lives: its shard bucket, its position in that shard,
/// and the ordinal inside the row (the export, member or heritage entry).
///
/// The index stores only these triples — never a cloned name or path — so its
/// resident cost is a fixed number of bytes per row and the query keys are read
/// from the shards it points into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowRef {
    bucket: u32,
    row: u32,
    ordinal: u32,
}

/// The resident query index: one sorted `Vec<RowRef>` per access path.
///
/// It is built once per generation from the decoded shards and never rebuilt by
/// a query, so a page's cost is the binary search plus the rows it answers with.
/// The four paths are the four ways the public surface is read:
///
/// * `candidates` — every export, in [`CandidateKey`] order (name first, so a
///   prefix's matches are contiguous);
/// * `members_by_name` — every member, in [`MemberKey`] order (name first, for
///   the same reason);
/// * `members_by_owner` — every member by its owner's declaration identity, so
///   `members_of` seeks instead of scanning;
/// * `heritage_by_owner` — every heritage relation by its owner identity.
///
/// Two entries with the same key are one row, exactly as the previous
/// key-collecting map made them one: the sort is stable and the dedup keeps the
/// last of an equal run, which is the row the old map's last insert kept.
#[derive(Debug, Clone, Default)]
struct QueryIndex {
    candidates: Vec<RowRef>,
    members_by_name: Vec<RowRef>,
    members_by_owner: Vec<RowRef>,
    heritage_by_owner: Vec<RowRef>,
}

impl QueryIndex {
    fn build(shards: &BTreeMap<usize, Vec<ModuleRow>>) -> QueryIndex {
        let mut candidates = Vec::new();
        let mut members = Vec::new();
        let mut heritage = Vec::new();
        for (bucket, rows) in shards {
            for (row, module) in rows.iter().enumerate() {
                for ordinal in 0..module.exports.len() {
                    candidates.push(RowRef {
                        bucket: *bucket as u32,
                        row: row as u32,
                        ordinal: ordinal as u32,
                    });
                }
                for ordinal in 0..module.members.len() {
                    members.push(RowRef {
                        bucket: *bucket as u32,
                        row: row as u32,
                        ordinal: ordinal as u32,
                    });
                }
                for ordinal in 0..module.heritage.len() {
                    heritage.push(RowRef {
                        bucket: *bucket as u32,
                        row: row as u32,
                        ordinal: ordinal as u32,
                    });
                }
            }
        }
        candidates.sort_by(|a, b| compare_candidates(shards, *a, *b));
        candidates.dedup_by(|a, b| {
            if compare_candidates(shards, *a, *b) == std::cmp::Ordering::Equal {
                *b = *a;
                true
            } else {
                false
            }
        });
        let mut members_by_name = members.clone();
        members_by_name.sort_by(|a, b| compare_members_by_name(shards, *a, *b));
        members_by_name.dedup_by(|a, b| {
            if compare_members_by_name(shards, *a, *b) == std::cmp::Ordering::Equal {
                *b = *a;
                true
            } else {
                false
            }
        });
        members.sort_by(|a, b| compare_members_by_owner(shards, *a, *b));
        members.dedup_by(|a, b| {
            if compare_members_by_owner(shards, *a, *b) == std::cmp::Ordering::Equal {
                *b = *a;
                true
            } else {
                false
            }
        });
        heritage.sort_by(|a, b| compare_heritage_by_owner(shards, *a, *b));
        heritage.dedup_by(|a, b| {
            if compare_heritage_by_owner(shards, *a, *b) == std::cmp::Ordering::Equal {
                *b = *a;
                true
            } else {
                false
            }
        });
        QueryIndex {
            candidates,
            members_by_name,
            members_by_owner: members,
            heritage_by_owner: heritage,
        }
    }

    /// The resident bytes the index occupies: one [`RowRef`] per entry.
    fn resident_bytes(&self) -> usize {
        let entries = self.candidates.len()
            + self.members_by_name.len()
            + self.members_by_owner.len()
            + self.heritage_by_owner.len();
        entries * std::mem::size_of::<RowRef>()
    }
}

/// The deterministic budget one generation's queries have spent.
///
/// It is a measure of **work**, not of time: the same corpus answers the same
/// counters on every machine and in every profile, so a test can assert the
/// bound instead of asserting a duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QueryStats {
    /// Queries answered (each page or owner lookup counts once).
    pub queries: usize,
    /// Binary-search probes the seeks performed.
    pub cursor_seeks: usize,
    /// Indexed entries a query examined inside its own range.
    pub visits: usize,
    /// Key comparisons the seeks performed.
    pub key_comparisons: usize,
    /// Rows cloned into the answers.
    pub materialized_rows: usize,
    /// Approximate bytes those rows cloned.
    pub clone_bytes: usize,
}

/// The live counters behind [`QueryStats`].
#[derive(Debug, Default)]
struct QueryCounters {
    queries: AtomicUsize,
    cursor_seeks: AtomicUsize,
    visits: AtomicUsize,
    key_comparisons: AtomicUsize,
    materialized_rows: AtomicUsize,
    clone_bytes: AtomicUsize,
}

impl QueryCounters {
    fn snapshot(&self) -> QueryStats {
        QueryStats {
            queries: self.queries.load(Ordering::Relaxed),
            cursor_seeks: self.cursor_seeks.load(Ordering::Relaxed),
            visits: self.visits.load(Ordering::Relaxed),
            key_comparisons: self.key_comparisons.load(Ordering::Relaxed),
            materialized_rows: self.materialized_rows.load(Ordering::Relaxed),
            clone_bytes: self.clone_bytes.load(Ordering::Relaxed),
        }
    }

    fn reset(&self) {
        self.queries.store(0, Ordering::Relaxed);
        self.cursor_seeks.store(0, Ordering::Relaxed);
        self.visits.store(0, Ordering::Relaxed);
        self.key_comparisons.store(0, Ordering::Relaxed);
        self.materialized_rows.store(0, Ordering::Relaxed);
        self.clone_bytes.store(0, Ordering::Relaxed);
    }
}

/// The module row and export one candidate ref names.
fn candidate_at(
    shards: &BTreeMap<usize, Vec<ModuleRow>>,
    row: RowRef,
) -> (
    &ModuleRow,
    &crate::analysis::imports::catalog::CatalogExport,
) {
    let module = &shards[&(row.bucket as usize)][row.row as usize];
    (module, &module.exports[row.ordinal as usize])
}

/// The exported name one candidate ref names.
fn candidate_name(shards: &BTreeMap<usize, Vec<ModuleRow>>, row: RowRef) -> &str {
    &candidate_at(shards, row).1.exported_name
}

/// The member row one ref names.
fn member_at(shards: &BTreeMap<usize, Vec<ModuleRow>>, row: RowRef) -> &MemberRow {
    &shards[&(row.bucket as usize)][row.row as usize].members[row.ordinal as usize]
}

/// The heritage row one ref names.
fn heritage_at(shards: &BTreeMap<usize, Vec<ModuleRow>>, row: RowRef) -> &HeritageRow {
    &shards[&(row.bucket as usize)][row.row as usize].heritage[row.ordinal as usize]
}

/// The composite candidate order, field for field with [`CandidateKey`]'s own.
fn compare_candidates(
    shards: &BTreeMap<usize, Vec<ModuleRow>>,
    a: RowRef,
    b: RowRef,
) -> std::cmp::Ordering {
    let (module_a, export_a) = candidate_at(shards, a);
    let (module_b, export_b) = candidate_at(shards, b);
    export_a
        .exported_name
        .cmp(&export_b.exported_name)
        .then_with(|| module_a.identity.cmp(&module_b.identity))
        .then_with(|| module_a.target.cmp(&module_b.target))
        .then_with(|| export_a.declaration.path.cmp(&export_b.declaration.path))
        .then_with(|| {
            export_a
                .declaration
                .name_range
                .start()
                .cmp(&export_b.declaration.name_range.start())
        })
        .then_with(|| {
            export_a
                .declaration
                .name_range
                .end()
                .cmp(&export_b.declaration.name_range.end())
        })
}

/// The composite member order, field for field with [`MemberKey`]'s own.
fn compare_members_by_name(
    shards: &BTreeMap<usize, Vec<ModuleRow>>,
    a: RowRef,
    b: RowRef,
) -> std::cmp::Ordering {
    let member_a = member_at(shards, a);
    let member_b = member_at(shards, b);
    member_a
        .name
        .cmp(&member_b.name)
        .then_with(|| member_a.owner_path.cmp(&member_b.owner_path))
        .then_with(|| member_a.owner_start.cmp(&member_b.owner_start))
        .then_with(|| member_a.owner_end.cmp(&member_b.owner_end))
        .then_with(|| member_a.kind.cmp(&member_b.kind))
}

/// The owner-first member order the identity lookup seeks in.
fn compare_members_by_owner(
    shards: &BTreeMap<usize, Vec<ModuleRow>>,
    a: RowRef,
    b: RowRef,
) -> std::cmp::Ordering {
    let member_a = member_at(shards, a);
    let member_b = member_at(shards, b);
    member_a
        .owner_path
        .cmp(&member_b.owner_path)
        .then_with(|| member_a.owner_start.cmp(&member_b.owner_start))
        .then_with(|| member_a.owner_end.cmp(&member_b.owner_end))
        .then_with(|| member_a.name.cmp(&member_b.name))
        .then_with(|| member_a.kind.cmp(&member_b.kind))
}

/// The owner-first heritage order the identity lookup seeks in.
fn compare_heritage_by_owner(
    shards: &BTreeMap<usize, Vec<ModuleRow>>,
    a: RowRef,
    b: RowRef,
) -> std::cmp::Ordering {
    let heritage_a = heritage_at(shards, a);
    let heritage_b = heritage_at(shards, b);
    heritage_a
        .owner_path
        .cmp(&heritage_b.owner_path)
        .then_with(|| heritage_a.owner_start.cmp(&heritage_b.owner_start))
        .then_with(|| heritage_a.owner_end.cmp(&heritage_b.owner_end))
        .then_with(|| heritage_a.relation.cmp(&heritage_b.relation))
        .then_with(|| heritage_a.name.cmp(&heritage_b.name))
        .then_with(|| heritage_a.target.cmp(&heritage_b.target))
}

/// One candidate row's key against a cursor's.
fn compare_candidate_to_key(
    shards: &BTreeMap<usize, Vec<ModuleRow>>,
    row: RowRef,
    key: &CandidateKey,
) -> std::cmp::Ordering {
    let (module, export) = candidate_at(shards, row);
    export
        .exported_name
        .cmp(&key.name)
        .then_with(|| module.identity.cmp(&key.module))
        .then_with(|| module.target.cmp(&key.target))
        .then_with(|| export.declaration.path.cmp(&key.declaration_path))
        .then_with(|| u32::from(export.declaration.name_range.start()).cmp(&key.declaration_start))
        .then_with(|| u32::from(export.declaration.name_range.end()).cmp(&key.declaration_end))
}

/// One member row's key against a cursor's.
fn compare_member_to_key(
    shards: &BTreeMap<usize, Vec<ModuleRow>>,
    row: RowRef,
    key: &MemberKey,
) -> std::cmp::Ordering {
    let member = member_at(shards, row);
    member
        .name
        .cmp(&key.name)
        .then_with(|| member.owner_path.cmp(&key.owner_path))
        .then_with(|| member.owner_start.cmp(&key.owner_start))
        .then_with(|| member.owner_end.cmp(&key.owner_end))
        .then_with(|| member.kind.cmp(&key.kind))
}

/// The bytes one candidate row's answer clones, for the budget report.
fn candidate_bytes(
    module: &ModuleRow,
    export: &crate::analysis::imports::catalog::CatalogExport,
) -> usize {
    export.exported_name.len()
        + module.target.as_os_str().len()
        + export.declaration.path.as_os_str().len()
        + export.signature.as_deref().map_or(0, str::len)
}

/// The bytes one member row's answer clones.
fn member_bytes(member: &MemberRow) -> usize {
    member.name.len() + member.owner_path.as_os_str().len()
}

/// One shard's framed size and checksum, exactly as the manifest records them.
///
/// It is the generation's own cache of what one bucket's bytes are. A cold
/// build or a changed bucket fills it from the single encoding it already
/// performs; an unchanged bucket carries it over from the previous generation;
/// a warm load restores it from the manifest entry that was validated byte for
/// byte before the shard was decoded. No version of any of those later has to
/// encode a shard just to answer a checksum or a byte figure.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ShardSummary {
    checksum: String,
    bytes: u64,
}

/// The framed bytes and checksum of one shard, from one encoding.
fn summarize_shard(rows: &[ModuleRow]) -> ShardSummary {
    let bytes = frame(&encode_shard(rows));
    ShardSummary {
        checksum: digest_bytes(&bytes),
        bytes: bytes.len() as u64,
    }
}

/// Every bucket's summary, plus their total byte figure, from one encoding per
/// bucket.
fn summarize_shards(
    shards: &BTreeMap<usize, Vec<ModuleRow>>,
) -> (BTreeMap<usize, ShardSummary>, u64) {
    let mut summaries = BTreeMap::new();
    let mut total = 0u64;
    for (bucket, rows) in shards {
        let summary = summarize_shard(rows);
        total += summary.bytes;
        summaries.insert(*bucket, summary);
    }
    (summaries, total)
}

/// The summaries of `shards`, reusing `previous`'s cached summary for every
/// bucket whose **whole row set** is unchanged.
///
/// The comparison is the complete `Vec<ModuleRow>` (postings included), not a
/// module count: a bucket whose row count is stable but whose order or content
/// moved must be encoded again. Rows are sorted by target, so the comparison is
/// deterministic.
fn reuse_unchanged_shards(
    previous: &SurfaceIndex,
    shards: &BTreeMap<usize, Vec<ModuleRow>>,
) -> (BTreeMap<usize, ShardSummary>, u64) {
    let mut summaries = BTreeMap::new();
    let mut total = 0u64;
    for (bucket, rows) in shards {
        let summary = match previous.shards.get(bucket) {
            Some(previous_rows) if previous_rows == rows => previous
                .shard_summaries
                .get(bucket)
                .cloned()
                // A generation always carries a summary for every bucket it
                // holds; the fallback only keeps a hand-built value total.
                .unwrap_or_else(|| summarize_shard(rows)),
            _ => summarize_shard(rows),
        };
        total += summary.bytes;
        summaries.insert(*bucket, summary);
    }
    (summaries, total)
}

/// How many buckets kept the previous generation's bytes, and how many moved.
fn reuse_counts(
    previous: &BTreeMap<usize, ShardSummary>,
    current: &BTreeMap<usize, ShardSummary>,
) -> (usize, usize) {
    let reused = current
        .iter()
        .filter(|(bucket, summary)| {
            previous
                .get(*bucket)
                .is_some_and(|previous| previous.checksum == summary.checksum)
        })
        .count();
    (reused, current.len() - reused)
}

pub struct SurfaceIndex {
    identity: IndexIdentity,
    files: BTreeMap<PathBuf, FileRow>,
    shards: BTreeMap<usize, Vec<ModuleRow>>,
    /// Each bucket's framed checksum and byte length, cached so no later
    /// question re-encodes a shard. See [`ShardSummary`].
    shard_summaries: BTreeMap<usize, ShardSummary>,
    /// The resident prefix/owner index over `shards`, built once per generation.
    query: QueryIndex,
    /// The deterministic query budget counters.
    counters: QueryCounters,
    coverage: CoverageRow,
    stats: IndexStats,
    store: Option<StoreHandle>,
}

impl std::fmt::Debug for SurfaceIndex {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SurfaceIndex")
            .field("identity", &self.identity.generation_name())
            .field("files", &self.files.len())
            .field("modules", &self.module_count())
            .field("shards", &self.shards.len())
            .finish()
    }
}

/// One build: the generation and what it cost.
pub struct IndexBuild {
    pub index: SurfaceIndex,
    pub report: IndexBuildReport,
}

impl SurfaceIndex {
    // ------------------------------------------------------------ accessors

    pub fn identity(&self) -> &IndexIdentity {
        &self.identity
    }

    pub fn coverage(&self) -> &CoverageRow {
        &self.coverage
    }

    /// The coverage gaps as recorded, for a report.
    pub fn gap_report(&self) -> &[String] {
        &self.coverage.gaps
    }

    pub fn stats(&self) -> &IndexStats {
        &self.stats
    }

    pub fn file_rows(&self) -> &BTreeMap<PathBuf, FileRow> {
        &self.files
    }

    pub fn module_count(&self) -> usize {
        self.shards.values().map(Vec::len).sum()
    }

    pub fn modules(&self) -> impl Iterator<Item = &ModuleRow> {
        self.shards.values().flat_map(|rows| rows.iter())
    }

    pub fn module(&self, target: &Path) -> Option<&ModuleRow> {
        let target = path_key(target);
        self.shards
            .get(&bucket_of(&target))
            .and_then(|rows| rows.iter().find(|row| path_key(&row.target) == target))
    }

    /// The checksum of every shard, keyed by bucket.
    ///
    /// It is what makes "unchanged shards were not rebuilt" checkable: two
    /// generations that agree on a bucket's checksum hold byte-identical shards.
    /// The value is the manifest's own [`ShardEntry::checksum`] over the framed
    /// file bytes, cached when the generation was built or loaded — asking for
    /// it encodes nothing.
    pub fn shard_checksums(&self) -> BTreeMap<usize, String> {
        self.shard_summaries
            .iter()
            .map(|(bucket, summary)| (*bucket, summary.checksum.clone()))
            .collect()
    }

    /// Replace the generation's identity after a rebuild that trusted a
    /// **hint** and then proved the hint wrong.
    ///
    /// The identity names the store generation and is not part of any row,
    /// shard or checksum, so correcting it after the assembly is exact rather
    /// than a rebuild. Only
    /// [`rebuild_with_identity_cached`](Self::rebuild_with_identity_cached)'s
    /// caller uses it, and only when the rows moved: a clean rebuild is what
    /// proves a hinted identity.
    pub(crate) fn set_identity(&mut self, identity: IndexIdentity) {
        self.identity = identity;
    }

    /// The directory this generation was loaded from, when it came from a
    /// store.
    pub fn store_directory(&self) -> Option<&Path> {
        self.store.as_ref().map(|store| store.dir.as_path())
    }

    /// Whether every **project/package module's** own text still hashes to the
    /// content digest this generation recorded for it.
    ///
    /// The generation's identity deliberately excludes content: a body-only
    /// edit reuses its rows. That is sound for an **incremental** observation,
    /// which re-hashes the files before deciding, but not for a warm load from
    /// a store written by an earlier process — the files may have moved while
    /// nothing was watching. The occurrence posting is clause text, so a warm
    /// posting that answered from moved text would hand a rename a clause the
    /// file no longer has. The host therefore pairs a warm generation's posting
    /// with the snapshot only when this check proves the clause-bearing modules
    /// current; otherwise it publishes no posting and every query falls back to
    /// the live enumeration.
    ///
    /// **Project and installed package** modules (`Project`/`Package` tiers,
    /// including `oh_modules`) are hashed: their text lives in the project and
    /// can move between processes. SDK-owned declaration trees are not: their
    /// identity is their installed layout, and 's lifecycle already treats an
    /// SDK change as an identity move. A read-baseline file that is not a module
    /// target cannot carry a clause either, so it is out of the check.
    ///
    /// Zero provider IO: the digests come from the snapshot's published inputs
    /// ([`current_text`]), never from a loader read.
    pub(crate) fn project_contents_match(&self, snapshot: &AnalysisSnapshot) -> bool {
        self.modules()
            .filter(|row| matches!(row.tier, ModuleTier::Project | ModuleTier::Package))
            .all(|row| {
                let Some(expected) = self.files.get(&row.target) else {
                    return false;
                };
                current_text(snapshot, &row.target)
                    .is_some_and(|text| content_digest(&text) == expected.content)
            })
    }

    /// How many bytes of index files this generation maps back, when it was
    /// loaded from a store.
    pub fn mapped_bytes(&self) -> u64 {
        self.store
            .as_ref()
            .map(|store| store.mapped.iter().map(|mapped| mapped.len()).sum())
            .unwrap_or(0)
    }

    /// The catalog this generation is: the same rows, without a graph and
    /// without a build.
    pub fn catalog(&self) -> ImportCatalog {
        let mut modules: Vec<CatalogModule> = self.modules().map(module_of_row).collect();
        // The live build's deterministic order (tier, identity, target), so a
        // warm generation and a fresh build are comparable value for value.
        modules.sort_by(|left, right| {
            left.tier
                .cmp(&right.tier)
                .then_with(|| left.identity.cmp(&right.identity))
                .then_with(|| left.target.cmp(&right.target))
        });
        ImportCatalog::from_parts(modules, coverage_of(&self.coverage), self.catalog_stats())
    }

    fn catalog_stats(&self) -> ImportCatalogStats {
        ImportCatalogStats {
            modules: self.stats.modules,
            exports: self.stats.declarations,
            sdk_kit_modules: self
                .modules()
                .filter(|row| row.tier == ModuleTier::SdkKit)
                .count(),
            sdk_ohos_modules: self
                .modules()
                .filter(|row| row.tier == ModuleTier::SdkOhos)
                .count(),
            package_modules: self
                .modules()
                .filter(|row| row.tier == ModuleTier::Package)
                .count(),
            reexport_cycles: self.stats.reexport_cycles,
            provider_reads: 0,
            retained_bytes: self.stats.shard_bytes as usize,
        }
    }

    /// The candidate page a prefix query answers, with an explicit cap.
    ///
    /// The page is read through the resident **prefix index**: the seek is a
    /// binary search over the composite order ([`CandidateKey`]), and only the
    /// rows the page answers with are materialised — at most `cap + 1`, so a
    /// page costs `O(log E + cap)` in the indexed exports `E` instead of a scan
    /// of the match set.
    ///
    /// Every match is enumerated in one deterministic total order, keyed by
    /// [`CandidateKey`] — name, module, target, declaration — so two distinct
    /// declarations that share a name are two candidates rather than one, and a
    /// page never has to collapse them.
    ///
    /// A `cap` of zero answers **no rows** and cannot advance: the page is
    /// empty, `truncated` says whether matches exist at all, and the cursor is
    /// `None`, because an empty page has no key to continue after. A caller
    /// that wants to enumerate must ask for `cap >= 1`.
    pub fn candidates(&self, prefix: &str, cap: usize) -> CandidatePage {
        self.candidate_page(prefix, None, cap)
    }

    /// [`candidates`](Self::candidates) continued strictly after `cursor`.
    ///
    /// The cursor is the composite [`CandidateKey`] of the last row of a
    /// previous page, exclusive, and it is located by binary search — so
    /// continuing a deep page costs the same seek as the first one. Iterating
    /// cursors is how a client enumerates a capped surface, and it is **total**:
    /// the union of the pages is every match, in the same order, with none
    /// skipped and none repeated — even when hundreds of distinct declarations
    /// share one name.
    pub fn candidates_after(
        &self,
        prefix: &str,
        cursor: &CandidateKey,
        cap: usize,
    ) -> CandidatePage {
        self.candidate_page(prefix, Some(cursor), cap)
    }

    fn candidate_page(
        &self,
        prefix: &str,
        cursor: Option<&CandidateKey>,
        cap: usize,
    ) -> CandidatePage {
        self.counters.queries.fetch_add(1, Ordering::Relaxed);
        let refs = &self.query.candidates;
        // The prefix's matches are contiguous: the name is the composite
        // order's first component, so everything that starts with the prefix is
        // one range. A cursor only ever moves the start forward.
        let start = match cursor {
            Some(cursor) => self
                .lower_bound_candidate_name(refs, prefix)
                .max(self.partition_after_candidate(refs, cursor)),
            None => self.lower_bound_candidate_name(refs, prefix),
        };
        if cap == 0 {
            let exists = refs
                .get(start)
                .is_some_and(|row| candidate_name(&self.shards, *row).starts_with(prefix));
            return CandidatePage {
                rows: Vec::new(),
                truncated: exists,
                cursor: None,
            };
        }
        let mut rows = Vec::new();
        let mut truncated = false;
        for row in &refs[start..] {
            if !candidate_name(&self.shards, *row).starts_with(prefix) {
                break;
            }
            self.counters.visits.fetch_add(1, Ordering::Relaxed);
            if rows.len() == cap {
                // A match beyond the cap exists: the page is truncated, and it
                // says so rather than being silently complete.
                truncated = true;
                break;
            }
            let (module, export) = candidate_at(&self.shards, *row);
            let key = CandidateKey {
                name: export.exported_name.clone(),
                module: module.identity.clone(),
                target: module.target.clone(),
                declaration_path: export.declaration.path.clone(),
                declaration_start: u32::from(export.declaration.name_range.start()),
                declaration_end: u32::from(export.declaration.name_range.end()),
            };
            self.counters
                .materialized_rows
                .fetch_add(1, Ordering::Relaxed);
            self.counters
                .clone_bytes
                .fetch_add(candidate_bytes(module, export), Ordering::Relaxed);
            rows.push(CandidateRow {
                key,
                name: export.exported_name.clone(),
                spaces: export.spaces,
                form: export.form,
                signature: export.signature.clone(),
                module: module.identity.clone(),
                target: module.target.clone(),
                declaration: export.declaration.clone(),
            });
        }
        let cursor = rows.last().map(|row| row.key.clone());
        CandidatePage {
            truncated,
            cursor,
            rows,
        }
    }

    /// The **public members** whose names start with `prefix`, in
    /// [`MemberKey`] order, capped.
    ///
    /// It is the member-side twin of [`candidates`](Self::candidates): the same
    /// prefix index, the same binary-search seek and the same cap discipline, so
    /// a capped page can never hide a member — continuing with
    /// [`members_after`](Self::members_after) walks every match exactly once,
    /// and `truncated` says whether a match was left behind. A `cap` of zero
    /// answers no rows and cannot advance, exactly as for candidates.
    pub fn members(&self, prefix: &str, cap: usize) -> MemberPage {
        self.member_page(prefix, None, cap)
    }

    /// [`members`](Self::members) continued strictly after `cursor`.
    pub fn members_after(&self, prefix: &str, cursor: &MemberKey, cap: usize) -> MemberPage {
        self.member_page(prefix, Some(cursor), cap)
    }

    fn member_page(&self, prefix: &str, cursor: Option<&MemberKey>, cap: usize) -> MemberPage {
        self.counters.queries.fetch_add(1, Ordering::Relaxed);
        let refs = &self.query.members_by_name;
        let start = match cursor {
            Some(cursor) => self
                .lower_bound_member_name(refs, prefix)
                .max(self.partition_after_member(refs, cursor)),
            None => self.lower_bound_member_name(refs, prefix),
        };
        if cap == 0 {
            let exists = refs
                .get(start)
                .is_some_and(|row| member_at(&self.shards, *row).name.starts_with(prefix));
            return MemberPage {
                rows: Vec::new(),
                truncated: exists,
                cursor: None,
            };
        }
        let mut rows = Vec::new();
        let mut truncated = false;
        for row in &refs[start..] {
            let member = member_at(&self.shards, *row);
            if !member.name.starts_with(prefix) {
                break;
            }
            self.counters.visits.fetch_add(1, Ordering::Relaxed);
            if rows.len() == cap {
                truncated = true;
                break;
            }
            self.counters
                .materialized_rows
                .fetch_add(1, Ordering::Relaxed);
            self.counters
                .clone_bytes
                .fetch_add(member_bytes(member), Ordering::Relaxed);
            rows.push(member.clone());
        }
        let cursor = rows.last().map(|row| MemberKey {
            name: row.name.clone(),
            owner_path: row.owner_path.clone(),
            owner_start: row.owner_start,
            owner_end: row.owner_end,
            kind: row.kind,
        });
        MemberPage {
            truncated,
            cursor,
            rows,
        }
    }

    /// Every member of one declaration, by its declaration identity.
    ///
    /// The identity is located through the **owner index** by binary search, so
    /// the lookup visits that declaration's own rows and nothing else: the
    /// number of unrelated owners in the generation does not change its cost.
    pub fn members_of(
        &self,
        owner_path: &Path,
        owner_start: u32,
        owner_end: u32,
    ) -> Vec<&MemberRow> {
        self.counters.queries.fetch_add(1, Ordering::Relaxed);
        let refs = &self.query.members_by_owner;
        let start = self.lower_bound_member_owner(refs, owner_path, owner_start, owner_end);
        let mut rows = Vec::new();
        for row in &refs[start..] {
            let member = member_at(&self.shards, *row);
            if member.owner_path != owner_path
                || member.owner_start != owner_start
                || member.owner_end != owner_end
            {
                break;
            }
            self.counters.visits.fetch_add(1, Ordering::Relaxed);
            rows.push(member);
        }
        rows
    }

    /// Every heritage relation one declaration spells, by its declaration
    /// identity, located through the same owner index discipline.
    pub fn heritage_of(
        &self,
        owner_path: &Path,
        owner_start: u32,
        owner_end: u32,
    ) -> Vec<&HeritageRow> {
        self.counters.queries.fetch_add(1, Ordering::Relaxed);
        let refs = &self.query.heritage_by_owner;
        let start = self.lower_bound_heritage_owner(refs, owner_path, owner_start, owner_end);
        let mut rows = Vec::new();
        for row in &refs[start..] {
            let heritage = heritage_at(&self.shards, *row);
            if heritage.owner_path != owner_path
                || heritage.owner_start != owner_start
                || heritage.owner_end != owner_end
            {
                break;
            }
            self.counters.visits.fetch_add(1, Ordering::Relaxed);
            rows.push(heritage);
        }
        rows
    }

    /// The deterministic budget the queries have spent since the last reset.
    ///
    /// The counters are the honest measure of what a page cost: `visits` is how
    /// many indexed entries a query examined, `materialized_rows`/`clone_bytes`
    /// what it copied out. A prefix page answers with at most `cap + 1` rows and
    /// visits at most `cap + 1` entries, whatever the size of the match set.
    pub fn query_stats(&self) -> QueryStats {
        self.counters.snapshot()
    }

    /// Zero the query budget counters.
    pub fn reset_query_stats(&self) {
        self.counters.reset();
    }

    /// The resident bytes the query index occupies, for the budget report.
    pub fn query_index_bytes(&self) -> usize {
        self.query.resident_bytes()
    }

    /// The first index whose candidate name is not below `prefix`.
    fn lower_bound_candidate_name(&self, refs: &[RowRef], prefix: &str) -> usize {
        let mut low = 0;
        let mut high = refs.len();
        while low < high {
            let middle = low + (high - low) / 2;
            self.counters.cursor_seeks.fetch_add(1, Ordering::Relaxed);
            self.counters
                .key_comparisons
                .fetch_add(1, Ordering::Relaxed);
            if candidate_name(&self.shards, refs[middle]) < prefix {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    /// The first index whose candidate key is strictly after `cursor`.
    fn partition_after_candidate(&self, refs: &[RowRef], cursor: &CandidateKey) -> usize {
        let mut low = 0;
        let mut high = refs.len();
        while low < high {
            let middle = low + (high - low) / 2;
            self.counters.cursor_seeks.fetch_add(1, Ordering::Relaxed);
            self.counters
                .key_comparisons
                .fetch_add(1, Ordering::Relaxed);
            if compare_candidate_to_key(&self.shards, refs[middle], cursor)
                == std::cmp::Ordering::Greater
            {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        low
    }

    /// The first index whose member name is not below `prefix`.
    fn lower_bound_member_name(&self, refs: &[RowRef], prefix: &str) -> usize {
        let mut low = 0;
        let mut high = refs.len();
        while low < high {
            let middle = low + (high - low) / 2;
            self.counters.cursor_seeks.fetch_add(1, Ordering::Relaxed);
            self.counters
                .key_comparisons
                .fetch_add(1, Ordering::Relaxed);
            if member_at(&self.shards, refs[middle]).name.as_str() < prefix {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    /// The first index whose member key is strictly after `cursor`.
    fn partition_after_member(&self, refs: &[RowRef], cursor: &MemberKey) -> usize {
        let mut low = 0;
        let mut high = refs.len();
        while low < high {
            let middle = low + (high - low) / 2;
            self.counters.cursor_seeks.fetch_add(1, Ordering::Relaxed);
            self.counters
                .key_comparisons
                .fetch_add(1, Ordering::Relaxed);
            if compare_member_to_key(&self.shards, refs[middle], cursor)
                == std::cmp::Ordering::Greater
            {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        low
    }

    /// The first index of one owner's member range.
    fn lower_bound_member_owner(
        &self,
        refs: &[RowRef],
        owner_path: &Path,
        owner_start: u32,
        owner_end: u32,
    ) -> usize {
        let mut low = 0;
        let mut high = refs.len();
        while low < high {
            let middle = low + (high - low) / 2;
            self.counters.cursor_seeks.fetch_add(1, Ordering::Relaxed);
            self.counters
                .key_comparisons
                .fetch_add(1, Ordering::Relaxed);
            let member = member_at(&self.shards, refs[middle]);
            let order = member
                .owner_path
                .as_path()
                .cmp(owner_path)
                .then_with(|| member.owner_start.cmp(&owner_start))
                .then_with(|| member.owner_end.cmp(&owner_end));
            if order == std::cmp::Ordering::Less {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    /// The first index of one owner's heritage range.
    fn lower_bound_heritage_owner(
        &self,
        refs: &[RowRef],
        owner_path: &Path,
        owner_start: u32,
        owner_end: u32,
    ) -> usize {
        let mut low = 0;
        let mut high = refs.len();
        while low < high {
            let middle = low + (high - low) / 2;
            self.counters.cursor_seeks.fetch_add(1, Ordering::Relaxed);
            self.counters
                .key_comparisons
                .fetch_add(1, Ordering::Relaxed);
            let heritage = heritage_at(&self.shards, refs[middle]);
            let order = heritage
                .owner_path
                .as_path()
                .cmp(owner_path)
                .then_with(|| heritage.owner_start.cmp(&owner_start))
                .then_with(|| heritage.owner_end.cmp(&owner_end));
            if order == std::cmp::Ordering::Less {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    // ------------------------------------------------------------ building

    /// A cold build: assemble every module from source.
    ///
    /// The identity is computed once, here, for a caller that has no identity
    /// yet. An observer that already built one threads it through
    /// [`build_with_identity`](Self::build_with_identity) instead.
    pub fn build(snapshot: &AnalysisSnapshot) -> IndexBuild {
        SurfaceIndex::build_with_identity(snapshot, IndexIdentity::for_snapshot(snapshot))
    }

    /// A cold build that reuses the identity its caller already computed.
    pub(crate) fn build_with_identity(
        snapshot: &AnalysisSnapshot,
        identity: IndexIdentity,
    ) -> IndexBuild {
        let graph = ModuleGraph::new(snapshot);
        let built = build_catalog(snapshot, &graph, true, None);
        let (mut files, reextracted, dirty) =
            file_rows(snapshot, &graph, &built.consumed, &BTreeMap::new());
        let semantics = Semantics::with_graph(snapshot, &graph);
        let (shards, unresolved_member_owners) = shards_of(
            snapshot,
            &graph,
            &semantics,
            &built.modules,
            &built.consumed,
            &files,
            None,
        );
        baseline_reads(snapshot, &graph, &mut files);
        // One encoding per bucket feeds both the byte figure and the checksum
        // the manifest will record; nothing re-encodes a shard later.
        let (shard_summaries, shard_bytes) = summarize_shards(&shards);
        let stats = stats_of_with_shard_bytes(
            &files,
            &shards,
            built.stats.reexport_cycles,
            unresolved_member_owners,
            shard_bytes,
        );
        let assembled: BTreeSet<PathBuf> = built
            .modules
            .iter()
            .map(|module| module.target.clone())
            .collect();
        let report = IndexBuildReport {
            cold: true,
            reused_files: 0,
            reextracted_files: reextracted,
            dirty_files: dirty,
            reused_modules: 0,
            rebuilt_modules: built.modules.len(),
            assembled_modules: assembled.len(),
            assembled,
            full_fallback: None,
            reused_shards: 0,
            rebuilt_shards: shards.len(),
        };
        let query = QueryIndex::build(&shards);
        IndexBuild {
            index: SurfaceIndex {
                identity,
                files,
                shards,
                shard_summaries,
                query,
                counters: QueryCounters::default(),
                coverage: coverage_row(&built.coverage),
                stats,
                store: None,
            },
            report,
        }
    }

    /// An incremental rebuild against `previous`, or a cold build when
    /// `previous` cannot be used (a different identity).
    pub fn rebuild(
        snapshot: &AnalysisSnapshot,
        previous: Option<&SurfaceIndex>,
    ) -> Result<IndexBuild, Cancelled> {
        SurfaceIndex::rebuild_with_cancel(snapshot, previous, &CancelFlag::new())
    }

    /// [`rebuild`](Self::rebuild) with a cancellation flag.
    ///
    /// The decision is per file and per consumed surface digest: a file whose
    /// own surface is unchanged — a body-only edit — dirties nothing, and the
    /// whole generation is reused with only its content digest refreshed. A
    /// file whose surface **did** move dirties the modules that consumed it,
    /// and the rebuild assembles exactly those (plus the modules a moved row
    /// reaches), reusing every other row byte-for-byte.
    ///
    /// The targeted path fails closed to a full assembly when it cannot prove
    /// the coverage it would report equals a full build's; see
    /// [`IndexBuildReport::full_fallback`].
    pub fn rebuild_with_cancel(
        snapshot: &AnalysisSnapshot,
        previous: Option<&SurfaceIndex>,
        cancel: &CancelFlag,
    ) -> Result<IndexBuild, Cancelled> {
        let identity = IndexIdentity::for_snapshot(snapshot);
        SurfaceIndex::rebuild_with_identity(snapshot, previous, identity, cancel)
    }

    /// [`rebuild_with_cancel`](Self::rebuild_with_cancel) taking the identity
    /// the caller already computed.
    ///
    /// One observation must build one [`IndexIdentity`]: the host computes it
    /// to validate a store, and this entry point threads the same value into
    /// the incremental path **and** into the cold build the path falls back to
    /// when the previous generation's identity moved. No path here calls
    /// [`IndexIdentity::for_snapshot`] again.
    pub(crate) fn rebuild_with_identity(
        snapshot: &AnalysisSnapshot,
        previous: Option<&SurfaceIndex>,
        identity: IndexIdentity,
        cancel: &CancelFlag,
    ) -> Result<IndexBuild, Cancelled> {
        SurfaceIndex::rebuild_with_identity_cached(
            snapshot, previous, identity, cancel, None, false,
        )
    }

    /// [`rebuild_with_identity`](Self::rebuild_with_identity) consulting a
    /// session's content-digest cache.
    ///
    /// `content_revisions` maps a path to the input revision at which the
    /// previous generation's recorded `FileRow::content` was computed, for the
    /// paths of **one input store** that have no open overlay. When the
    /// snapshot still reports that revision for the path, the digest is reused
    /// without reading or hashing the text: the input revision only keeps its
    /// value while the published text is unchanged.
    ///
    /// `configs_current` says the caller has **already proved** every known
    /// path's parse configuration is the recorded one (the host's observation
    /// witnesses do). It lets a row skip the per-path config digest, which is
    /// the remaining per-row cost of an unchanged observation; a config move
    /// makes the witnesses miss and leaves this `false`.
    ///
    /// `None` is the uncached path — a caller with no cache, a warm-loaded
    /// generation (its digests were taken in an earlier process, so no revision
    /// of this store describes them), and a snapshot from a different input
    /// store, whose per-path revision numbers are not comparable. All three
    /// hash exactly as before this parameter existed.
    pub(crate) fn rebuild_with_identity_cached(
        snapshot: &AnalysisSnapshot,
        previous: Option<&SurfaceIndex>,
        identity: IndexIdentity,
        cancel: &CancelFlag,
        content_revisions: Option<&BTreeMap<PathBuf, u64>>,
        configs_current: bool,
    ) -> Result<IndexBuild, Cancelled> {
        let Some(previous) = previous.filter(|previous| previous.identity.matches(&identity))
        else {
            return Ok(SurfaceIndex::build_with_identity(snapshot, identity));
        };
        let graph = ModuleGraph::new(snapshot);
        let semantics = Semantics::with_graph(snapshot, &graph);

        let mut files = previous.files.clone();
        let mut dirty: BTreeSet<PathBuf> = BTreeSet::new();
        let mut reused_files = 0usize;
        let mut reextracted = 0usize;
        // Files whose **content** moved. The occurrence posting is clause text
        // rather than public surface: an import clause edit that leaves every
        // export, member and heritage row alone must still replace that file's
        // posting rows, so a content-moved file is patched even when nothing is
        // dirty.
        let mut content_moved: BTreeSet<PathBuf> = BTreeSet::new();
        // Paths some module's surface was assembled from. Everything else in
        // `files` is a **read baseline** (the ambient/SDK declarations the
        // member projection read): no module surface digest can capture its
        // influence, so a content change there is dirty by itself.
        let consumed_paths: BTreeSet<&PathBuf> = previous
            .modules()
            .flat_map(|module| module.consumed.iter().map(|(path, _)| path))
            .collect();
        for (path, row) in &previous.files {
            if cancel.is_cancelled() {
                return Err(Cancelled);
            }
            // The digest in `row` was taken from this path's published input at
            // the revision the cache records. If that revision has not moved,
            // the text is still the one that was hashed: reuse the digest
            // instead of hashing the generation again. A path
            // with an open overlay is never a hit — its effective text is the
            // buffer, which `input_revision` does not describe.
            //
            // The parse configuration is checked on every row even when the
            // text is proven unchanged: a source-root or API-level move changes
            // `ParseConfig` while moving **no** input revision, and it is a
            // cheap digest of the config, not of the file's text.
            let text_unchanged = content_revisions
                .is_some_and(|revisions| revision_is_unchanged(snapshot, path, revisions));
            if text_unchanged && configs_current {
                reused_files += 1;
                continue;
            }
            let config = config_digest(snapshot, path);
            if text_unchanged && config == row.config {
                reused_files += 1;
                continue;
            }
            let Some(text) = current_text(snapshot, path) else {
                dirty.insert(path.clone());
                files.remove(path);
                continue;
            };
            // A config-only move does not re-hash the text: the input revision
            // already proved it is the text `row.content` describes.
            let content = if text_unchanged {
                row.content.clone()
            } else {
                content_digest(&text)
            };
            if content == row.content && config == row.config {
                reused_files += 1;
                continue;
            }
            reextracted += 1;
            content_moved.insert(path.clone());
            if !consumed_paths.contains(path) {
                // A read-baseline file's content is its whole semantic surface
                // (ambient declarations are not exports), so any content move
                // dirties it and reaches the fail-closed plan.
                dirty.insert(path.clone());
            }
            let Some(module) = graph.load(path) else {
                dirty.insert(path.clone());
                continue;
            };
            let surface = own_surface_digest(snapshot, &semantics, &module);
            if surface != row.surface {
                dirty.insert(path.clone());
            }
            files.insert(
                path.clone(),
                FileRow {
                    path: path.clone(),
                    content,
                    config,
                    surface,
                },
            );
        }
        // A file the generation never saw may add a module or a re-export
        // target, so it is dirty by construction.
        let mut known: BTreeSet<PathBuf> = previous.files.keys().cloned().collect();
        for path in snapshot.known_paths() {
            let path = path_key(&path);
            if !known.insert(path.clone()) {
                continue;
            }
            let Some(module) = graph.load(&path) else {
                continue;
            };
            reextracted += 1;
            content_moved.insert(path.clone());
            dirty.insert(path.clone());
            let content = current_text(snapshot, &path)
                .map(|text| content_digest(&text))
                .unwrap_or_else(|| content_digest_bytes(module.document.text().as_bytes()));
            files.insert(
                path.clone(),
                FileRow {
                    path: path.clone(),
                    content,
                    config: config_digest(snapshot, &path),
                    surface: own_surface_digest(snapshot, &semantics, &module),
                },
            );
        }

        if dirty.is_empty() {
            if content_moved.is_empty() {
                // Neither a surface nor a single file's content moved, so the
                // previous generation **is** this observation's answer. Reuse
                // its rows, query index, stats and shard checksums as they are:
                // this path encodes no shard at all, which is what lets
                // `PersistentIndex::observe` document a repeated observation of
                // an unchanged snapshot as cheaper than a rebuild.
                let file_count = files.len();
                return Ok(IndexBuild {
                    index: SurfaceIndex {
                        identity,
                        files,
                        query: previous.query.clone(),
                        shards: previous.shards.clone(),
                        shard_summaries: previous.shard_summaries.clone(),
                        counters: QueryCounters::default(),
                        coverage: previous.coverage.clone(),
                        stats: IndexStats {
                            files: file_count,
                            ..previous.stats.clone()
                        },
                        store: None,
                    },
                    report: IndexBuildReport {
                        cold: false,
                        reused_files,
                        reextracted_files: 0,
                        dirty_files: 0,
                        reused_modules: previous.module_count(),
                        rebuilt_modules: 0,
                        assembled_modules: 0,
                        assembled: BTreeSet::new(),
                        full_fallback: None,
                        reused_shards: previous.shards.len(),
                        rebuilt_shards: 0,
                    },
                });
            }
            // Clause text moved but no public surface did: the posting is the
            // one row section that is clause text, so it is re-derived for the
            // content-moved modules before the reuse decision. A file whose
            // clauses did not move reproduces its rows byte-for-byte.
            let mut shards = previous.shards.clone();
            patch_postings(&mut shards, &graph, &content_moved);
            let rows_moved = shards != previous.shards;
            let mut reused_modules = 0usize;
            let mut rebuilt_modules = 0usize;
            if rows_moved {
                let previous_rows: BTreeMap<&Path, &ModuleRow> = previous
                    .modules()
                    .map(|row| (row.target.as_path(), row))
                    .collect();
                for row in shards.values().flatten() {
                    match previous_rows.get(row.target.as_path()) {
                        Some(previous_row) if **previous_row == *row => reused_modules += 1,
                        _ => rebuilt_modules += 1,
                    }
                }
            } else {
                reused_modules = previous.module_count();
            }
            // Only a bucket whose rows actually moved is encoded, and that one
            // encoding feeds both the byte figure and the checksum. An
            // unchanged bucket carries the previous generation's cached pair.
            let (shard_summaries, shard_bytes) = reuse_unchanged_shards(previous, &shards);
            let stats = stats_of_with_shard_bytes(
                &files,
                &shards,
                previous.stats.reexport_cycles,
                previous.stats.unresolved_member_owners,
                shard_bytes,
            );
            let (reused_shards, rebuilt_shards) =
                reuse_counts(&previous.shard_summaries, &shard_summaries);
            return Ok(IndexBuild {
                index: SurfaceIndex {
                    identity,
                    files,
                    // The rows did not change, so the query index they were
                    // built from is reused as it is.
                    query: match rows_moved {
                        true => QueryIndex::build(&shards),
                        false => previous.query.clone(),
                    },
                    shards,
                    shard_summaries,
                    counters: QueryCounters::default(),
                    coverage: previous.coverage.clone(),
                    stats,
                    store: None,
                },
                report: IndexBuildReport {
                    cold: false,
                    reused_files,
                    reextracted_files: reextracted,
                    dirty_files: 0,
                    reused_modules,
                    rebuilt_modules,
                    // Nothing was assembled: the surfaces that shape every row
                    // are byte-identical to the ones the previous generation was
                    // assembled from.
                    assembled_modules: 0,
                    assembled: BTreeSet::new(),
                    full_fallback: None,
                    reused_shards,
                    rebuilt_shards,
                },
            });
        }

        // A surface moved. Plan the targeted assembly: the modules that
        // consumed a dirty file, the modules whose module-list metadata moved,
        // and the modules a moved row reaches (iterated to a fixed point).
        let outcome = targeted_assembly(snapshot, &graph, previous, &dirty, cancel)?;
        let (built, assembled, full_fallback, reexport_cycles, reuse_member_rows) = match outcome {
            TargetedOutcome::Targeted(assembly) => (
                assembly.built,
                assembly.assembled,
                None,
                // `reexport_cycles` is measurement state with no per-module
                // attribution in the persisted rows. When the previous
                // generation held no cycle, the assembled modules' own count is
                // the whole generation's (the reused rows contributed zero), so
                // the figure stays exact; otherwise it is carried, because
                // subtracting a reassembled module's old cycles is not possible
                // from the manifest.
                if previous.stats.reexport_cycles == 0 {
                    assembly.assemble_cycles
                } else {
                    previous.stats.reexport_cycles
                },
                assembly.reuse_member_rows,
            ),
            TargetedOutcome::Fallback(reason) => {
                let built = build_catalog(snapshot, &graph, true, None);
                let assembled = built
                    .modules
                    .iter()
                    .map(|module| module.target.clone())
                    .collect();
                let cycles = built.stats.reexport_cycles;
                (built, assembled, Some(reason), cycles, false)
            }
        };
        if cancel.is_cancelled() {
            return Err(Cancelled);
        }
        Ok(finish_rebuild(
            snapshot,
            &graph,
            previous,
            identity,
            GenerationInput {
                built,
                files,
                dirty_files: dirty.len(),
                reused_files,
                reextracted_files: reextracted,
                content_moved,
                assembled,
                full_fallback,
                reexport_cycles,
                reuse_member_rows,
            },
        ))
    }

    // ------------------------------------------------------------ store

    /// The generation directory under `root`.
    pub fn directory(&self, root: &Path) -> PathBuf {
        root.join(self.identity.generation_name())
    }

    /// Publish this generation under `root`, atomically.
    ///
    /// The whole generation is written into a temporary directory beside its
    /// final name, every file is read back and verified, and only then is the
    /// directory renamed into place. A failure removes the temporary directory
    /// and leaves the store unchanged; an already-published generation with the
    /// same name is left alone (it is the same generation).
    pub fn publish(&self, root: &Path) -> Result<Published, PublishError> {
        // The format stores paths as UTF-8 strings, so a path that is not valid
        // UTF-8 cannot be persisted: refuse the publication instead of writing a
        // lossy spelling that a later load would answer for the wrong file. The
        // in-memory generation still answers; only persistence is refused.
        if let Some(path) = self.non_utf8_path() {
            return Err(PublishError {
                reason: format!(
                    "{} is not valid UTF-8, so it cannot be persisted in the index",
                    path.display()
                ),
            });
        }
        let dir = self.directory(root);
        if dir.is_dir() {
            // An existing generation with this name is the same generation —
            // but only if it is usable. A corrupt or truncated one is removed
            // and rewritten: the store never keeps a directory it cannot
            // validate, because a later load would have to refuse it anyway.
            match SurfaceIndex::load(root, &self.identity) {
                Ok(loaded) => {
                    // The handle must not own the directory (a load never
                    // does), and it must not sweep anything either: this *is*
                    // the store's generation.
                    drop(loaded);
                    return Ok(Published {
                        directory: dir,
                        bytes: 0,
                        already_present: true,
                    });
                }
                Err(_) => {
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
        // One encoding per shard: the same bytes feed the manifest entries and
        // are what the store writes. Publishing still writes every shard (that
        // is the publication contract, not a second computation), but it never
        // encodes a shard twice. It is deferred until after the
        // already-published check, so an update whose generation directory
        // already exists pays no shard encoding at all.
        let shard_bytes: BTreeMap<usize, Vec<u8>> = self
            .shards
            .iter()
            .map(|(bucket, rows)| (*bucket, frame(&encode_shard(rows))))
            .collect();
        let manifest_bytes = frame(&encode_manifest(&self.manifest(&shard_bytes)));
        // A unique temporary name without reading the process table: the
        // counter separates two publishes in one process and the clock
        // separates two processes.
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let tmp = root.join(format!(
            ".tmp-{nonce}-{}",
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&tmp).map_err(|error| PublishError {
            reason: format!("create {}: {error}", tmp.display()),
        })?;
        match self.write_generation(&tmp, &manifest_bytes, &shard_bytes) {
            Ok(bytes) => {
                if let Err(error) = std::fs::rename(&tmp, &dir) {
                    let _ = std::fs::remove_dir_all(&tmp);
                    return Err(PublishError {
                        reason: format!("publish {}: {error}", dir.display()),
                    });
                }
                // The generation just published is the store's answer, so
                // every generation it supersedes is reclaimed now. A handle
                // still reading an older one keeps working: its mapping holds
                // the inode alive after the directory entry is gone.
                sweep_superseded(root, &dir);
                Ok(Published {
                    directory: dir,
                    bytes,
                    already_present: false,
                })
            }
            Err(error) => {
                // The temporary directory never becomes a generation: remove it
                // so a failed publish leaves no partial index behind.
                let _ = std::fs::remove_dir_all(&tmp);
                Err(error)
            }
        }
    }

    /// The first path this generation would have to persist that is not valid
    /// UTF-8, when there is one.
    fn non_utf8_path(&self) -> Option<&Path> {
        let utf8 = |path: &Path| path.to_str().is_some();
        for (path, row) in &self.files {
            if !utf8(path) {
                return Some(path);
            }
            let _ = row;
        }
        for module in self.modules() {
            if !utf8(&module.target) {
                return Some(&module.target);
            }
            for export in &module.exports {
                if !utf8(&export.declaration.path) {
                    return Some(&export.declaration.path);
                }
            }
            for posting in &module.postings {
                if !utf8(&posting.declaration_path) {
                    return Some(&posting.declaration_path);
                }
            }
            for (path, _) in &module.consumed {
                if !utf8(path) {
                    return Some(path);
                }
            }
            if let ModuleIdentity::File(path) = &module.identity
                && !utf8(path)
            {
                return Some(path);
            }
        }
        None
    }

    fn write_generation(
        &self,
        dir: &Path,
        manifest_bytes: &[u8],
        shard_bytes: &BTreeMap<usize, Vec<u8>>,
    ) -> Result<u64, PublishError> {
        let manifest_path = dir.join(MANIFEST_FILE);
        std::fs::write(&manifest_path, manifest_bytes).map_err(|error| PublishError {
            reason: format!("write {}: {error}", manifest_path.display()),
        })?;
        for (bucket, bytes) in shard_bytes {
            let path = dir.join(shard_file(*bucket));
            std::fs::write(&path, bytes).map_err(|error| PublishError {
                reason: format!("write {}: {error}", path.display()),
            })?;
        }
        // Read the generation back before it becomes visible: a write that
        // silently truncated, a full disk or a racing reader all have to be
        // caught here, because the rename is what makes it the store's answer.
        let read_back = std::fs::read(&manifest_path).map_err(|error| PublishError {
            reason: format!("verify {}: {error}", manifest_path.display()),
        })?;
        let decoded = decode_manifest(&read_back).map_err(|error| PublishError {
            reason: format!("verify {}: {error}", manifest_path.display()),
        })?;
        if decoded.identity != self.identity {
            return Err(PublishError {
                reason: "the written manifest does not carry this generation's identity".to_owned(),
            });
        }
        for (bucket, bytes) in shard_bytes {
            let path = dir.join(shard_file(*bucket));
            let read_back = std::fs::read(&path).map_err(|error| PublishError {
                reason: format!("verify {}: {error}", path.display()),
            })?;
            if read_back != *bytes {
                return Err(PublishError {
                    reason: format!("verify {}: bytes differ after write", path.display()),
                });
            }
        }
        // Make the files durable before the directory is renamed, so a crash
        // cannot leave a visible generation with unwritten shards.
        for name in std::iter::once(MANIFEST_FILE.to_owned())
            .chain(shard_bytes.keys().map(|bucket| shard_file(*bucket)))
        {
            if let Ok(file) = std::fs::File::open(dir.join(name)) {
                let _ = file.sync_all();
            }
        }
        if let Ok(handle) = std::fs::File::open(dir) {
            let _ = handle.sync_all();
        }
        Ok(manifest_bytes.len() as u64
            + shard_bytes
                .values()
                .map(|bytes| bytes.len() as u64)
                .sum::<u64>())
    }

    /// This generation's manifest, with each shard entry derived from the very
    /// bytes `publish` is about to write.
    fn manifest(&self, shard_bytes: &BTreeMap<usize, Vec<u8>>) -> Manifest {
        Manifest {
            identity: self.identity.clone(),
            files: self.files.values().cloned().collect(),
            shards: self
                .shards
                .iter()
                .map(|(bucket, rows)| {
                    let bytes = &shard_bytes[bucket];
                    ShardEntry {
                        bucket: *bucket,
                        modules: rows.len(),
                        bytes: bytes.len() as u64,
                        checksum: digest_bytes(bytes),
                    }
                })
                .collect(),
            coverage: self.coverage.clone(),
            stats: self.stats.clone(),
        }
    }

    /// Load the generation published for `identity` under `root`.
    ///
    /// Every failure — a missing directory, a permission error, a bad magic, an
    /// unknown schema, a wrong identity, a checksum mismatch, a missing shard —
    /// is an [`IndexUnusable`]: the caller discards the store and rebuilds from
    /// source. A generation is never partially trusted.
    pub fn load(root: &Path, identity: &IndexIdentity) -> Result<SurfaceIndex, IndexUnusable> {
        let dir = root.join(identity.generation_name());
        if !dir.is_dir() {
            return Err(IndexUnusable::Missing);
        }
        let mut mapped: Vec<Arc<MappedBytes>> = Vec::new();
        let manifest_path = dir.join(MANIFEST_FILE);
        let manifest_mapping =
            MappedBytes::open(&manifest_path, MAX_INDEX_FILE_BYTES).map_err(|refusal| {
                IndexUnusable::Unreadable {
                    path: manifest_path.clone(),
                    reason: refusal.to_string(),
                }
            })?;
        let manifest = decode_manifest(manifest_mapping.as_bytes()).map_err(|error| {
            if matches!(error, super::shard::CodecError::Checksum) {
                IndexUnusable::Checksum {
                    path: manifest_path.clone(),
                }
            } else {
                IndexUnusable::Corrupt {
                    path: manifest_path.clone(),
                    reason: error.to_string(),
                }
            }
        })?;
        if let Some(difference) = manifest.identity.first_difference(identity) {
            return Err(IndexUnusable::Identity { difference });
        }
        mapped.push(Arc::new(manifest_mapping));

        let mut shards: BTreeMap<usize, Vec<ModuleRow>> = BTreeMap::new();
        let mut shard_summaries: BTreeMap<usize, ShardSummary> = BTreeMap::new();
        for entry in &manifest.shards {
            let path = dir.join(shard_file(entry.bucket));
            let mapping = MappedBytes::open(&path, MAX_INDEX_FILE_BYTES).map_err(|refusal| {
                if matches!(refusal, arkts_mmap_text::MapRefusal::Unreadable) {
                    IndexUnusable::ShardMissing {
                        bucket: entry.bucket,
                    }
                } else {
                    IndexUnusable::Unreadable {
                        path: path.clone(),
                        reason: refusal.to_string(),
                    }
                }
            })?;
            if digest_bytes(mapping.as_bytes()) != entry.checksum {
                return Err(IndexUnusable::ShardMismatch {
                    bucket: entry.bucket,
                });
            }
            let rows = decode_shard(mapping.as_bytes()).map_err(|error| {
                if matches!(error, super::shard::CodecError::Checksum) {
                    IndexUnusable::Checksum { path: path.clone() }
                } else {
                    IndexUnusable::Corrupt {
                        path: path.clone(),
                        reason: error.to_string(),
                    }
                }
            })?;
            mapped.push(Arc::new(mapping));
            // The checksum above proved these bytes are the ones the manifest
            // recorded, so its own summary is exact for this generation and is
            // cached instead of being recomputed from a re-encoding.
            shard_summaries.insert(
                entry.bucket,
                ShardSummary {
                    checksum: entry.checksum.clone(),
                    bytes: entry.bytes,
                },
            );
            shards.insert(entry.bucket, rows);
        }
        let query = QueryIndex::build(&shards);
        Ok(SurfaceIndex {
            identity: manifest.identity,
            files: manifest
                .files
                .into_iter()
                .map(|row| (row.path.clone(), row))
                .collect(),
            shards,
            shard_summaries,
            query,
            counters: QueryCounters::default(),
            coverage: manifest.coverage,
            stats: manifest.stats,
            store: Some(StoreHandle { dir, mapped }),
        })
    }
}

/// A published generation's location and size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub directory: PathBuf,
    pub bytes: u64,
    /// The generation was already present, so nothing was written.
    pub already_present: bool,
}

/// The total order candidates are enumerated in.
///
/// It is the cursor a capped page hands back, and it is **composite** on
/// purpose: a name alone is not an identity, because many distinct declarations
/// can share one name. Two rows are the same candidate exactly when every field
/// agrees, so continuing strictly after a key can neither skip a match nor
/// repeat one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CandidateKey {
    pub name: String,
    pub module: ModuleIdentity,
    pub target: PathBuf,
    pub declaration_path: PathBuf,
    pub declaration_start: u32,
    pub declaration_end: u32,
}

/// One candidate row the index answers with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateRow {
    /// This row's position in the enumeration, and the cursor that continues
    /// after it.
    pub key: CandidateKey,
    pub name: String,
    pub spaces: crate::analysis::item_tree::SymbolSpaces,
    pub form: crate::analysis::imports::catalog::ImportForm,
    pub signature: Option<String>,
    pub module: ModuleIdentity,
    pub target: PathBuf,
    pub declaration: crate::analysis::imports::catalog::DeclarationSite,
}

/// The total order members are enumerated in: the **name first**, then the
/// owner's declaration identity and the member's kind.
///
/// The name leads because a member page is a **prefix** query: with the name as
/// the first component, every member whose name starts with a prefix is one
/// contiguous range of the resident index, so a page is a binary search plus the
/// rows it answers with. The key is still complete — two members are the same
/// row exactly when every field agrees — so a cursor can neither skip a match
/// nor repeat one. (`members_of` reads by owner through a separate owner-first
/// index; the identity lookup is not affected by this order.)
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct MemberKey {
    pub name: String,
    pub owner_path: PathBuf,
    pub owner_start: u32,
    pub owner_end: u32,
    pub kind: ItemKind,
}

/// One capped page of members, with the cursor that continues it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberPage {
    pub rows: Vec<MemberRow>,
    /// More matches follow this page.
    pub truncated: bool,
    /// The last row's key, exclusive: pass it to
    /// [`SurfaceIndex::members_after`] to continue the same query.
    pub cursor: Option<MemberKey>,
}

/// One capped page of candidates.
///
/// # The cap can never hide a declaration
///
/// Two properties hold together, and they are what makes a cap safe:
///
/// * a query is a **pure function of the prefix**, so any prefix a client
///   types is answerable — narrowing the prefix (typing more of the name, or
///   asking for the exact name) always reaches the declaration, however wide
///   the surface is;
/// * [`cursor`](Self::cursor) continues the *same* query, exclusive of
///   everything already returned, so a client that enumerates programmatically
///   walks every match in `ceil(matches / cap)` pages with none skipped and
///   none repeated.
///
/// `truncated` says the cap cut this page, so a client that stops here would
/// miss matches — it is a diagnostic, never a silent lie.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidatePage {
    pub rows: Vec<CandidateRow>,
    /// The cap cut the enumeration: more matches follow.
    pub truncated: bool,
    /// The composite key of the last row on the page, exclusive: pass it to
    /// [`SurfaceIndex::candidates_after`] to continue the same query. `None`
    /// when the page is empty.
    pub cursor: Option<CandidateKey>,
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The modules a targeted rebuild assembled, and the generation it produced.
struct TargetedAssembly {
    built: CatalogBuild,
    assembled: BTreeSet<PathBuf>,
    reuse_member_rows: bool,
    /// `export *` cycles the assembled modules encountered. Each module is
    /// assembled exactly once, so their sum is the whole generation's count when
    /// the previous generation had none.
    assemble_cycles: usize,
}

/// What the targeted plan decided: assemble only the affected modules, or fall
/// back to a full assembly and say why.
enum TargetedOutcome {
    Targeted(Box<TargetedAssembly>),
    Fallback(&'static str),
}

/// Everything a finished rebuild turns into a generation, after the assembly
/// path (targeted or full) has run.
struct GenerationInput {
    built: CatalogBuild,
    files: BTreeMap<PathBuf, FileRow>,
    dirty_files: usize,
    reused_files: usize,
    reextracted_files: usize,
    /// Files whose content moved. A reused row keeps its previous posting rows
    /// unless its own file is here (see [`patch_postings`]).
    content_moved: BTreeSet<PathBuf>,
    assembled: BTreeSet<PathBuf>,
    full_fallback: Option<&'static str>,
    reexport_cycles: usize,
    /// Whether the member/heritage rows of the modules that were not assembled
    /// can be carried over. They can when the previous generation had no
    /// unresolved member owner: that counter is persisted only as a total, so a
    /// non-zero one has no per-module attribution and the rows are re-derived
    /// for every module instead (the assembly is still targeted).
    reuse_member_rows: bool,
}

/// Whether a previous module row still describes the module-list entry.
///
/// This is the caller-side twin of the comparison `build_catalog` applies when
/// it decides whether a row is reusable; both fields sets must stay the same, or
/// a targeted rebuild would count a module as reused while the assembly path
/// re-assembled it. The twin exists because the catalog cannot import the index
/// without a layering inversion, and adding a shared `pub(crate)` item under
/// `analysis/**` would move the api ledger's pinned surface; the comment here is
/// the cross-reference the duplication needs.
fn same_module_metadata(previous: &CatalogModule, entry: &PathModule) -> bool {
    previous.uri == entry.uri
        && previous.identity == entry.identity
        && previous.tier == entry.tier
        && previous.entry_specifier == entry.entry_specifier
}

/// [`same_module_metadata`] against another catalog module rather than a list
/// entry: the frontier compares the row it just assembled with the row it is
/// replacing, both of which are [`CatalogModule`]s by then.
fn same_row_metadata(previous: &CatalogModule, current: &CatalogModule) -> bool {
    previous.uri == current.uri
        && previous.identity == current.identity
        && previous.tier == current.tier
        && previous.entry_specifier == current.entry_specifier
}

/// Whether one typed gap is a **traversal hole**: produced while following a
/// module's export table (`UnresolvedExport`, `ReExportDepth`) rather than by
/// the module list or an export cap.
fn traversal_gap(gap: &CoverageGap) -> bool {
    matches!(
        gap,
        CoverageGap::UnresolvedExport { .. } | CoverageGap::ReExportDepth(_)
    )
}

/// Whether every gap a persisted coverage row carries is one the targeted
/// coverage can re-derive from the current rows: the module list's own holes,
/// the module cap, an SDK package hole, or a per-module export cap (which is
/// the row's `complete` flag).
///
/// `UnresolvedExport` and `ReExportDepth` are **not** in that set: the row
/// records them as opaque spellings with no owning module, so a targeted
/// rebuild cannot subtract the ones an assembled module used to produce. The
/// plan fails closed on any spelling it does not recognize, so a future gap
/// kind makes the optimization refuse rather than silently report a different
/// coverage.
fn coverage_row_is_recomputable(row: &CoverageRow) -> bool {
    row.gaps.iter().all(|gap| {
        gap == "ProjectTableIncomplete"
            || gap == "ModuleCapReached"
            || gap.starts_with("ModuleUnreadable(")
            || gap.starts_with("SdkPackageUnpublished(")
            || gap.starts_with("ExportCapReached(")
    })
}

/// Plan and run the targeted assembly for a dirty generation.
///
/// The affected set starts at the modules that consumed a dirty file and grows
/// only when a freshly assembled module's **row** moved: a module that imports
/// the changed surface but still publishes the same rows cannot change its own
/// consumers, so the invalidation stops there instead of spreading across the
/// whole import graph. Each round assembles the next frontier and reuses every
/// other row, which is also how `assembled_modules` stays the real work count.
///
/// Fails closed (see [`TargetedOutcome::Fallback`]) when the plan cannot prove
/// the generation a full build would produce.
fn targeted_assembly(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    previous: &SurfaceIndex,
    dirty: &BTreeSet<PathBuf>,
    cancel: &CancelFlag,
) -> Result<TargetedOutcome, Cancelled> {
    // A traversal hole has no per-module attribution in the persisted row, so
    // the coverage of a targeted rebuild could differ from a full build's by
    // exactly that hole. Assemble everything.
    if !coverage_row_is_recomputable(&previous.coverage) {
        return Ok(TargetedOutcome::Fallback(
            "the previous generation's coverage carries a gap the persisted rows cannot attribute to one module (an unresolved export or a re-export depth hole)",
        ));
    }
    let semantics = Semantics::with_graph(snapshot, graph);
    // The previous generation's rows in the two shapes the planner reads: the
    // reusable module values, and each module's dependency record.
    let mut previous_modules: BTreeMap<PathBuf, CatalogModule> = BTreeMap::new();
    let mut previous_consumed: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for row in previous.modules() {
        previous_modules.insert(row.target.clone(), module_of_row(row));
        previous_consumed.insert(
            row.target.clone(),
            row.consumed.iter().map(|(path, _)| path.clone()).collect(),
        );
    }
    // file -> the module targets whose assembly read it.
    let mut reverse: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for (target, files) in &previous_consumed {
        for file in files {
            reverse
                .entry(file.clone())
                .or_default()
                .push(target.clone());
        }
    }
    for targets in reverse.values_mut() {
        targets.sort();
        targets.dedup();
    }

    // The module list is the same enumeration a full build uses: a module whose
    // path-level facts moved (a package entry changing tier or specifier), a
    // new target, or a target that disappeared is exactly as affected as one
    // whose surface moved.
    let list = enumerate_module_list(snapshot, graph);
    let listed: BTreeSet<PathBuf> = list
        .modules
        .iter()
        .map(|module| module.target.clone())
        .collect();
    // A dirty input the dependency record cannot attribute is a **global**
    // answer, not a module one:
    //
    // * an SDK/ambient declaration resolves names **without an import edge**
    //   (`extends AmbientBase` reads the ambient surface directly), so no
    //   consumer set can name every module it reaches. This branch is reached
    //   only when the file's content **moved**: every read-but-unconsumed file
    //   carries a digest baseline in `files`, and a content change there is
    //   marked dirty by the rebuild (a stable ambient read is a no-op, not a
    //   fallback);
    // * the last branch is a **cap/shape backstop**, not a general
    //   attributability test: module candidacy is "has a language", so every
    //   listed target has a self-edge in `reverse`, and `dirty` can only hold
    //   targets the module list produced. It can fire only for a path the cap
    //   excluded from the list.
    //
    // In both cases the targeted plan would assemble some modules while a stale
    // row survives, so fail closed and say why.
    for path in dirty {
        if snapshot.sdk.owns_declaration_path(path) || graph.is_ambient_declaration(path) {
            return Ok(TargetedOutcome::Fallback(
                "a dirty input is an SDK/ambient declaration whose content moved; its names resolve without an import edge, so the affected module set cannot be proved",
            ));
        }
        if !listed.contains(path) && !reverse.contains_key(path) {
            return Ok(TargetedOutcome::Fallback(
                "a dirty input is outside the module list and has no consumer (module-cap backstop), so no affected set can be proved",
            ));
        }
    }
    let mut reassemble: BTreeSet<PathBuf> = BTreeSet::new();
    for file in dirty {
        if let Some(consumers) = reverse.get(file) {
            reassemble.extend(consumers.iter().cloned());
        }
    }
    for entry in &list.modules {
        let reusable = previous_modules
            .get(&entry.target)
            .is_some_and(|previous| same_module_metadata(previous, entry));
        if !reusable {
            reassemble.insert(entry.target.clone());
        }
    }
    for removed in previous_modules.keys() {
        if listed.contains(removed) {
            continue;
        }
        if let Some(consumers) = reverse.get(removed) {
            reassemble.extend(consumers.iter().cloned());
        }
    }
    // A target that no longer exists is not assembled; its consumers are. The
    // work record must name only modules the assembly pipeline can walk.
    reassemble.retain(|target| listed.contains(target));
    if reassemble.is_empty() {
        return Ok(TargetedOutcome::Fallback(
            "the dirty files reached no module, so no affected set can be proved",
        ));
    }

    let mut current_modules = previous_modules.clone();
    let mut current_consumed = previous_consumed.clone();
    // The modules to assemble **this** round: the cumulative `reassemble` set is
    // the report's work record, while a module is only ever assembled once —
    // the next frontier is what the following round hands the assembly path.
    let mut frontier = reassemble.clone();
    let mut rounds = 0usize;
    let mut assemble_cycles = 0usize;
    loop {
        if cancel.is_cancelled() {
            return Err(Cancelled);
        }
        let built = build_catalog(
            snapshot,
            graph,
            true,
            // The persistent index refuses to reuse a generation whose coverage
            // carries a traversal gap (`targeted_assembly`'s fail-closed guard),
            // so no reused row can own a hole this plan would need to carry.
            Some((&frontier, &current_modules, &current_consumed, None, None)),
        );
        // A fresh assembly that introduced a traversal hole is the same
        // attribution problem as above, now on the new generation: fall back
        // rather than report a coverage row built from two different
        // computations.
        if built.coverage.gaps.iter().any(traversal_gap) {
            return Ok(TargetedOutcome::Fallback(
                "a reassembled module produced an unresolved-export or re-export-depth coverage gap, which a targeted coverage row cannot attribute",
            ));
        }
        assemble_cycles += built.stats.reexport_cycles;
        for module in &built.modules {
            current_modules.insert(module.target.clone(), module.clone());
        }
        current_consumed = built.consumed.clone();
        // Which of **this round's** modules changed their observable row?
        //
        // The criterion is the whole row, not the exported surface: a module
        // moved when its own-surface digest (which hashes its members and
        // heritage rows) or its module-level identity moved relative to the
        // generation being replaced. Comparing `CatalogModule` alone would stop
        // the frontier at a class whose *inherited* members changed — those are
        // not exports, but they are rows and shard bytes, so the next hop would
        // be silently left stale. Only the frontier's modules were assembled
        // this round, so only they can have moved.
        let mut next: BTreeSet<PathBuf> = BTreeSet::new();
        for target in &frontier {
            let Some(module) = current_modules.get(target) else {
                continue;
            };
            let moved = match previous.files.get(target) {
                Some(previous_file) => {
                    let metadata_same = previous_modules
                        .get(target)
                        .is_some_and(|previous| same_row_metadata(previous, module));
                    let digest_same = graph.load(target).is_some_and(|loaded| {
                        own_surface_digest(snapshot, &semantics, &loaded) == previous_file.surface
                    });
                    !(metadata_same && digest_same)
                }
                // A module the previous generation never had cannot be reused.
                None => true,
            };
            if !moved {
                continue;
            }
            if let Some(consumers) = reverse.get(target) {
                next.extend(
                    consumers
                        .iter()
                        .filter(|target| !reassemble.contains(*target))
                        .cloned(),
                );
            }
        }
        if next.is_empty() {
            return Ok(TargetedOutcome::Targeted(Box::new(TargetedAssembly {
                built,
                assembled: reassemble,
                // The previous generation's unresolved-member-owner count is
                // persisted only as a total; a non-zero one has no per-module
                // attribution, so the rows are re-derived instead of reused.
                reuse_member_rows: previous.stats.unresolved_member_owners == 0,
                assemble_cycles,
            })));
        }
        reassemble.extend(next.iter().cloned());
        frontier = next;
        rounds += 1;
        if rounds > list.modules.len() {
            return Ok(TargetedOutcome::Fallback(
                "the targeted invalidation frontier did not converge, so a full assembly is the only provable answer",
            ));
        }
    }
}

/// Turn a completed assembly into a generation, exactly as a full rebuild would.
fn finish_rebuild(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    previous: &SurfaceIndex,
    identity: IndexIdentity,
    input: GenerationInput,
) -> IndexBuild {
    let GenerationInput {
        built,
        mut files,
        dirty_files,
        reused_files,
        reextracted_files,
        content_moved,
        assembled,
        full_fallback,
        reexport_cycles,
        reuse_member_rows,
    } = input;
    let semantics = Semantics::with_graph(snapshot, graph);
    // A module's own surface digest can move through a dependency without its
    // text moving (an inherited member comes from another file), so every
    // assembled module's recorded digest is refreshed. The shard stores the
    // digests the row was assembled from, so a targeted generation must hold the
    // bytes a full build would.
    for target in &assembled {
        let Some(module) = graph.load(target) else {
            continue;
        };
        if let Some(row) = files.get_mut(target) {
            row.surface = own_surface_digest(snapshot, &semantics, &module);
        }
    }
    let (mut files, reextracted_by_rebuild, _) =
        file_rows(snapshot, graph, &built.consumed, &files);
    let previous_rows: BTreeMap<PathBuf, ModuleRow> = previous
        .modules()
        .map(|row| (row.target.clone(), row.clone()))
        .collect();
    let reuse = reuse_member_rows.then_some(ShardReuse {
        rows: &previous_rows,
        assembled: &assembled,
    });
    let (mut shards, unresolved_member_owners) = shards_of(
        snapshot,
        graph,
        &semantics,
        &built.modules,
        &built.consumed,
        &files,
        reuse,
    );
    // A content-moved file whose public surface did not move is reused as a
    // module row, but its **clauses** may have moved (an import added inside a
    // body edit). The posting is patched from the file itself, which the loop
    // above already re-lowered, so the row a consumer reads never describes a
    // clause the file no longer has.
    patch_postings(&mut shards, graph, &content_moved);
    baseline_reads(snapshot, graph, &mut files);
    let mut reused_modules = 0usize;
    let mut rebuilt_modules = 0usize;
    for row in shards.values().flatten() {
        match previous_rows.get(&row.target) {
            Some(previous_row) if previous_row == row => reused_modules += 1,
            _ => rebuilt_modules += 1,
        }
    }
    // Only buckets whose **whole row set** moved are encoded, once each; an
    // unchanged bucket carries over the previous generation's cached checksum
    // and byte length. The same summaries feed the byte figure, the manifest
    // checksums and the reuse report.
    let (shard_summaries, shard_bytes) = reuse_unchanged_shards(previous, &shards);
    let (reused_shards, rebuilt_shards) = reuse_counts(&previous.shard_summaries, &shard_summaries);
    let stats = stats_of_with_shard_bytes(
        &files,
        &shards,
        reexport_cycles,
        unresolved_member_owners,
        shard_bytes,
    );
    let query = QueryIndex::build(&shards);
    IndexBuild {
        index: SurfaceIndex {
            identity,
            files,
            shards,
            shard_summaries,
            query,
            counters: QueryCounters::default(),
            coverage: coverage_row(&built.coverage),
            stats,
            store: None,
        },
        report: IndexBuildReport {
            cold: false,
            reused_files,
            reextracted_files: reextracted_files + reextracted_by_rebuild,
            dirty_files,
            reused_modules,
            rebuilt_modules,
            assembled_modules: assembled.len(),
            assembled,
            full_fallback,
            reused_shards,
            rebuilt_shards,
        },
    }
}

/// Remove every generation directory under `root` except `keep`.
///
/// Only entries this module creates are touched: a `gen-` prefix, a directory,
/// and never the store's temporary directories (which a concurrent publication
/// owns). Best effort by design — failing to reclaim costs disk, never
/// correctness, and a superseded handle keeps its mapping either way.
fn sweep_superseded(root: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path == keep {
            continue;
        }
        let is_generation = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("gen-"));
        if is_generation && path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// The text a surface build actually reads for `path`: the **open document**
/// first, then the published frozen input.
///
/// This is `ModuleGraph::load`'s own precedence (`AnalysisSnapshot`'s
/// published-text entry point): an unsaved overlay is authoritative for its
/// path, so a digest taken from the published input alone would call a buffer
/// unchanged while the surface build reads something else — and the generation
/// would answer the pre-edit surface. Every path that compares or records
/// content uses this one accessor.
fn current_text(snapshot: &AnalysisSnapshot, path: &Path) -> Option<crate::text::FileText> {
    if let Some(document) = snapshot.document_by_path(path) {
        return Some(document.file_text().clone());
    }
    snapshot.inputs().file_text(path).cloned()
}

// Measurement state for the "each file's digest is read once per
// observation" pin (`persistent.rs`'s counter tests); test builds only.
//
// Thread-local for the same reason `encode_shard_calls` is: the harness runs
// unit tests in parallel, and an observation digests its files synchronously
// on the observing thread.
#[cfg(test)]
thread_local! {
    static CONTENT_DIGEST_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many file **content** digest requests the current thread made.
#[cfg(test)]
pub(crate) fn content_digest_calls() -> usize {
    CONTENT_DIGEST_CALLS.with(std::cell::Cell::get)
}

/// Whether `path`'s recorded content digest can be reused without hashing the
/// text again.
///
/// True only when there is **no open overlay** on the path — the build reads
/// the buffer then, not the published input `input_revision` names — and the
/// input revision is the one the digest was recorded at. `revisions` belongs to
/// one input store; the caller passes it only when the snapshot is from that
/// store, because revision numbers are per-store and never comparable across
/// two.
fn revision_is_unchanged(
    snapshot: &AnalysisSnapshot,
    path: &Path,
    revisions: &BTreeMap<PathBuf, u64>,
) -> bool {
    if snapshot.document_by_path(path).is_some() {
        return false;
    }
    revisions
        .get(path)
        .is_some_and(|revision| snapshot.input_revision(path) == Some(*revision))
}

/// The digest of one file's published text.
///
/// Every content comparison goes through this one function, so the counter can
/// name exactly what an observation hashed: the per-file reuse loop, the
/// new-path pass, the assembly's file rows and the read-baseline pass.
fn content_digest(text: &crate::text::FileText) -> String {
    #[cfg(test)]
    CONTENT_DIGEST_CALLS.with(|calls| calls.set(calls.get() + 1));
    hex(&text.content_digest())
}

/// [`content_digest`] over raw text, for a document the snapshot did not
/// publish (the new-path pass's fallback).
fn content_digest_bytes(bytes: &[u8]) -> String {
    #[cfg(test)]
    CONTENT_DIGEST_CALLS.with(|calls| calls.set(calls.get() + 1));
    digest_bytes(bytes)
}

/// The parse-configuration digest of one path.
fn config_digest(snapshot: &AnalysisSnapshot, path: &Path) -> String {
    let config = snapshot.parse_config_for_path(path);
    digest_bytes(format!("{config:?}").as_bytes())
}

/// Give every source file the build **read** a digest baseline, whether or not a
/// module consumed it.
///
/// The rebuild's dirty decision is "unknown path ⇒ dirty" for paths the previous
/// generation did not record. A member/heritage projection resolves ambient
/// names by reading SDK declaration files that are not module targets and are
/// not in any `consumed` set; without a row, every generation would call them
/// new, mark them dirty, and trip the ambient fail-closed guard forever — a
/// guard that always fires disables the optimization it protects.
///
/// Recording the snapshot's own read set with the same content/config/surface
/// digests the module rows use turns "unknown" into "unchanged", while a
/// genuinely changed ambient file still re-extracts, differs in its surface and
/// reaches the fail-closed plan.
fn baseline_reads(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    files: &mut BTreeMap<PathBuf, FileRow>,
) {
    let semantics = Semantics::with_graph(snapshot, graph);
    // The read log grows while the digests are computed (one ambient
    // declaration can reach another), so keep going until a pass adds nothing.
    loop {
        let before = files.len();
        for path in snapshot.recorded_dependency_paths() {
            if files.contains_key(&path) {
                continue;
            }
            let Some(text) = current_text(snapshot, &path) else {
                continue;
            };
            let Some(module) = graph.load(&path) else {
                continue;
            };
            files.insert(
                path.clone(),
                FileRow {
                    path: path.clone(),
                    content: content_digest(&text),
                    config: config_digest(snapshot, &path),
                    surface: own_surface_digest(snapshot, &semantics, &module),
                },
            );
        }
        if files.len() == before {
            break;
        }
    }
}

/// The file rows for the files that shape a surface, plus how many were
/// re-lowered and how many were dirty.
///
/// `observed` is **this observation's** row map: the rebuild's per-file pass
/// hashed and lowered exactly those rows before assembly, so their digests are
/// current and are reused here as they are. Only a path the observation has
/// never seen — a brand-new file a module started consuming — is hashed and
/// lowered here, which is what makes one observation hash each file's content
/// at most once.
fn file_rows(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    consumed: &BTreeMap<PathBuf, Vec<PathBuf>>,
    observed: &BTreeMap<PathBuf, FileRow>,
) -> (BTreeMap<PathBuf, FileRow>, usize, usize) {
    let mut paths: BTreeSet<PathBuf> = BTreeSet::new();
    for (target, files) in consumed {
        paths.insert(target.clone());
        paths.extend(files.iter().cloned());
    }
    let semantics = Semantics::with_graph(snapshot, graph);
    let mut rows = BTreeMap::new();
    let mut reextracted = 0usize;
    for path in paths {
        if let Some(row) = observed.get(&path) {
            rows.insert(path, row.clone());
            continue;
        }
        let Some(text) = current_text(snapshot, &path) else {
            continue;
        };
        let Some(module) = graph.load(&path) else {
            continue;
        };
        reextracted += 1;
        let row = FileRow {
            path: path.clone(),
            content: content_digest(&text),
            config: config_digest(snapshot, &path),
            surface: own_surface_digest(snapshot, &semantics, &module),
        };
        rows.insert(path, row);
    }
    // A path this observation never saw has no previous row to differ from, so
    // it cannot contribute a *dirty* count; the rebuild's own per-file pass is
    // what decides a surface moved.
    (rows, reextracted, 0)
}

/// The previous generation's module rows a targeted rebuild may carry over
/// instead of re-deriving their member and heritage rows, and the targets whose
/// rows it did derive.
struct ShardReuse<'a> {
    rows: &'a BTreeMap<PathBuf, ModuleRow>,
    assembled: &'a BTreeSet<PathBuf>,
}

/// Whether a previous module row still describes the catalog module: the same
/// path-level facts and the same published surface. A targeted plan only lists
/// matching modules as reusable, so this is the defensive half of that promise.
fn row_describes_module(row: &ModuleRow, module: &CatalogModule) -> bool {
    row.target == module.target
        && row.uri == module.uri
        && row.identity == module.identity
        && row.tier == module.tier
        && row.entry_specifier == module.entry_specifier
        && row.complete == module.complete
        && row.exports == module.exports
}

/// Group the assembled modules into their buckets, attaching each module's
/// consumed `(path, surface digest)` pairs.
///
/// With `reuse`, a module the targeted plan did not assemble keeps the previous
/// generation's row — members, heritage, consumed pairs and all — because its
/// dependency record is complete (the recorded import edges) and every file in
/// it still has the surface digest the row was assembled from. Only assembled
/// modules re-derive their member/heritage rows, which is the other half of the
/// assembly this slice targets.
fn shards_of(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    semantics: &crate::analysis::semantics::Semantics<'_, '_>,
    modules: &[CatalogModule],
    consumed: &BTreeMap<PathBuf, Vec<PathBuf>>,
    files: &BTreeMap<PathBuf, FileRow>,
    reuse: Option<ShardReuse<'_>>,
) -> (BTreeMap<usize, Vec<ModuleRow>>, usize) {
    let mut shards: BTreeMap<usize, Vec<ModuleRow>> = BTreeMap::new();
    let mut unresolved = 0;
    let module_targets: BTreeSet<PathBuf> =
        modules.iter().map(|module| module.target.clone()).collect();
    for module in modules {
        if let Some(reuse) = &reuse
            && !reuse.assembled.contains(&module.target)
            && let Some(row) = reuse.rows.get(&module.target)
            && row_describes_module(row, module)
        {
            shards
                .entry(bucket_of(&module.target))
                .or_default()
                .push(row.clone());
            continue;
        }
        // The declarations this module **declares** contribute their public
        // members and heritage clauses; a name it only re-exports belongs to
        // the declaring module's rows, and a consumer follows the declaration
        // identity it already carries.
        let rows = crate::analysis::imports::catalog::own_members_and_heritage(
            snapshot,
            semantics,
            &module.target,
            &module.exports,
        );
        unresolved += rows.unresolved_owners;
        let (members, heritage) = (rows.members, rows.heritage);
        let mut pairs: Vec<(PathBuf, String)> = consumed
            .get(&module.target)
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(|path| {
                        files
                            .get(path)
                            .map(|row| (path.clone(), row.surface.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        pairs.sort();
        pairs.dedup();
        let postings = postings_of(graph, &module_targets, &module.target);
        shards
            .entry(bucket_of(&module.target))
            .or_default()
            .push(ModuleRow {
                target: module.target.clone(),
                uri: module.uri.clone(),
                identity: module.identity.clone(),
                tier: module.tier,
                entry_specifier: module.entry_specifier.clone(),
                complete: module.complete,
                exports: module.exports.clone(),
                members,
                heritage,
                postings,
                consumed: pairs,
            });
    }
    for rows in shards.values_mut() {
        rows.sort_by(|left, right| left.target.cmp(&right.target));
    }
    (shards, unresolved)
}

/// The clause-level occurrence postings of one module: every import binding
/// that resolves to a declaration of an **indexed** module, and every token of
/// a keyed re-export that names one.
///
/// The identity comes from the same two readers the catalog assembly uses —
/// [`ModuleGraph::resolve_binding`] for an import clause and
/// [`ModuleGraph::forward_target`] for an export entry — so the posting can only
/// ever name the declaration the live build would. No name is resolved here, no
/// scope is walked, and no body token is read: a bare use site is the live
/// enumeration's question, not this row's.
///
/// A whole-module target (`import * as ns`, `export * as ns`) is skipped: those
/// occurrences are carved by the alias name the query spells, a fact the
/// row cannot carry, so the consumer answers them from the live enumeration.
fn postings_of(
    graph: &ModuleGraph<'_>,
    module_targets: &BTreeSet<PathBuf>,
    target: &Path,
) -> Vec<PostingRow> {
    let Some(file) = graph.load(target) else {
        return Vec::new();
    };
    let mut postings = Vec::new();
    for binding in &file.tree.imports {
        // The token the clause spells, derived exactly as the live
        // enumeration's `imported_name_text` derives it. The local name is
        // deliberately **not** called `imported_name`: `analysis`'s public
        // surface has an item of that spelling in its ledger, and the api
        // ledger's whole-word scan cannot tell this local binding from a
        // consumer of it (`R2-ANALYSIS-PUB-LEDGER`).
        let clause_name = match &binding.imported {
            crate::analysis::item_tree::ImportedName::Named { name, .. } => name.clone(),
            _ => binding.binding.clone(),
        };
        let Some(resolved) = graph.resolve_binding(&file, binding) else {
            continue;
        };
        if resolved.module_target || !module_targets.contains(&resolved.path) {
            continue;
        }
        let Some(name) = resolved.name.clone() else {
            continue;
        };
        let range = binding.imported_name_range();
        postings.push(PostingRow {
            declaration_path: resolved.path,
            declaration_start: u32::from(resolved.name_range.start()),
            declaration_end: u32::from(resolved.name_range.end()),
            declaration_name: name,
            start: u32::from(range.start()),
            end: u32::from(range.end()),
            text: clause_name,
            binding: true,
        });
    }
    for entry in &file.tree.exports {
        let crate::analysis::item_tree::ExportSource::ReExport {
            imported,
            imported_range,
            ..
        } = &entry.source
        else {
            // A local row is the declaring module (the consumer already holds
            // it), an import-forwarded row is covered by the binding above, and
            // a star alias is the module object's own declaration.
            continue;
        };
        let Some(resolved) = graph.forward_target(&file, entry) else {
            continue;
        };
        if resolved.module_target || !module_targets.contains(&resolved.path) {
            continue;
        }
        let Some(name) = resolved.name.clone() else {
            continue;
        };
        let mut push = |range: crate::text::TextRange| {
            postings.push(PostingRow {
                declaration_path: resolved.path.clone(),
                declaration_start: u32::from(resolved.name_range.start()),
                declaration_end: u32::from(resolved.name_range.end()),
                declaration_name: name.clone(),
                start: u32::from(range.start()),
                end: u32::from(range.end()),
                text: entry.exported.clone(),
                binding: false,
            });
        };
        // The clause's imported-name token is a spelling of the declaration
        // unless the fixed `default` name stands for no token; its published
        // alias is the second spelling, and the fixed `default` publication has
        // no token to rewrite. Both conditions are the live enumeration's own.
        if imported != "default" {
            push(*imported_range);
        }
        if entry.exported != "default" {
            push(entry.exported_range);
        }
    }
    postings.sort();
    postings.dedup();
    postings
}

/// Replace the posting section of every content-moved module row, returning how
/// many rows actually moved.
///
/// The posting is the one row section whose input is **clause text**, not the
/// public surface: a body edit that adds or removes an import changes it while
/// every export, member and heritage row stays byte-identical. The rebuild
/// already re-lowers exactly those files, so this pass re-derives their rows from
/// the same [`postings_of`] projection; a file whose clauses did not move (the
/// length-preserving body edit the index's reuse contract is about) reproduces
/// its section and no row changes.
fn patch_postings(
    shards: &mut BTreeMap<usize, Vec<ModuleRow>>,
    graph: &ModuleGraph<'_>,
    moved: &BTreeSet<PathBuf>,
) -> usize {
    if moved.is_empty() {
        return 0;
    }
    let module_targets: BTreeSet<PathBuf> = shards
        .values()
        .flatten()
        .map(|row| row.target.clone())
        .collect();
    let mut changed = 0;
    for rows in shards.values_mut() {
        for row in rows.iter_mut() {
            if !moved.contains(&row.target) {
                continue;
            }
            let postings = postings_of(graph, &module_targets, &row.target);
            if postings != row.postings {
                row.postings = postings;
                changed += 1;
            }
        }
    }
    changed
}

/// The generation's statistics, with the shard byte figure its caller already
/// measured from the same encodings that produced the cached checksums.
fn stats_of_with_shard_bytes(
    files: &BTreeMap<PathBuf, FileRow>,
    shards: &BTreeMap<usize, Vec<ModuleRow>>,
    reexport_cycles: usize,
    unresolved_member_owners: usize,
    shard_bytes: u64,
) -> IndexStats {
    let modules = shards.values().map(Vec::len).sum();
    let declarations = shards
        .values()
        .flatten()
        .map(|row| row.exports.len())
        .sum::<usize>();
    let edges = shards
        .values()
        .flatten()
        .map(|row| row.consumed.len())
        .sum::<usize>();
    let members = shards
        .values()
        .flatten()
        .map(|row| row.members.len())
        .sum::<usize>();
    let heritage_edges = shards
        .values()
        .flatten()
        .map(|row| row.heritage.len())
        .sum::<usize>();
    let posting_rows = shards
        .values()
        .flatten()
        .map(|row| row.postings.len())
        .sum::<usize>();
    IndexStats {
        files: files.len(),
        modules,
        declarations,
        edges,
        shards: shards.len(),
        shard_bytes,
        reexport_cycles,
        members,
        heritage_edges,
        posting_rows,
        unresolved_member_owners,
    }
}

fn module_of_row(row: &ModuleRow) -> CatalogModule {
    CatalogModule {
        target: row.target.clone(),
        uri: row.uri.clone(),
        identity: row.identity.clone(),
        tier: row.tier,
        entry_specifier: row.entry_specifier.clone(),
        exports: row.exports.clone(),
        complete: row.complete,
    }
}

fn coverage_row(coverage: &ImportCoverage) -> CoverageRow {
    CoverageRow {
        project_files: coverage.project_files,
        project_loaded: coverage.project_loaded,
        sdk_packages: coverage.sdk_packages,
        sdk_loaded: coverage.sdk_loaded,
        packages: coverage.packages,
        truncated_modules: coverage.truncated_modules,
        module_list_complete: coverage.module_list_complete,
        complete: coverage.complete,
        gaps: coverage.gaps.iter().map(|gap| format!("{gap:?}")).collect(),
    }
}

/// The catalog's coverage from a persisted row.
///
/// The flags and counts are exact; the typed gap list is not rebuilt (see the
/// module docs), so a consumer that needs the reasons asks the live build.
fn coverage_of(row: &CoverageRow) -> ImportCoverage {
    ImportCoverage {
        project_files: row.project_files,
        project_loaded: row.project_loaded,
        sdk_packages: row.sdk_packages,
        sdk_loaded: row.sdk_loaded,
        packages: row.packages,
        truncated_modules: row.truncated_modules,
        gaps: Vec::new(),
        module_list_complete: row.module_list_complete,
        complete: row.complete,
    }
}

#[cfg(test)]
mod observation_reuse_tests {
    //! The repeated-observation fast path: an
    //! unchanged snapshot must reuse the previous generation's stats and shard
    //! checksums without re-encoding a single shard. The counter is the
    //! evidence; the row-level assertions keep it from passing vacuously.

    use super::*;
    use crate::analysis::host::AnalysisHost;
    use crate::index::identity::identity_builds;
    use crate::index::shard::{SHARD_BUCKETS, bucket_of};
    use crate::index::{IndexRefresh, PersistentIndex};
    use crate::project::model::ProjectModel;
    use crate::resolution::sdk::SdkModel;
    use arkts_lsp_test_support::replay::{Corpus, CorpusSpec, module_dir_name};
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    #[test]
    fn an_unchanged_observation_reuses_everything_without_encoding_shards() {
        let corpus = Corpus::generate(CorpusSpec {
            modules: 2,
            files_per_module: 2,
            damaged: 0,
        });
        let temp = tempfile::TempDir::new().expect("temporary project directory");
        corpus
            .write(temp.path())
            .expect("write the synthetic project");
        let project = Arc::new(ProjectModel::discover(temp.path()).expect("discover the project"));
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.preload_project();
        assert!(
            host.project_inputs_complete(),
            "the fixture preload publishes a complete table"
        );
        let snapshot = host.snapshot();
        let first = SurfaceIndex::build(&snapshot).index;

        let before = crate::index::shard::encode_shard_calls();
        let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
        assert_eq!(build.report.dirty_files, 0);
        assert_eq!(build.report.reextracted_files, 0);
        assert_eq!(
            crate::index::shard::encode_shard_calls(),
            before,
            "an unchanged observation must not encode a shard"
        );
        assert_eq!(build.index.stats(), first.stats());
        assert_eq!(build.index.shards, first.shards);
        assert_eq!(build.report.reused_shards, first.shards.len());
        assert_eq!(build.report.rebuilt_shards, 0);
    }

    // ------------------------------------- one observation, one unit of work

    /// The scenario's shape: 400 modules × 4 files = 1600 files,
    /// enough module targets to fill every one of the 64 shard buckets.
    const COUNTER_MODULES: usize = 400;
    const COUNTER_FILES_PER_MODULE: usize = 4;

    /// A project under a temporary root whose 400 module targets fill **every**
    /// shard bucket.
    ///
    /// A module's bucket is a stable hash of its absolute target, so the
    /// temporary root's own spelling decides occupancy. Choosing a subdirectory
    /// that fills all 64 buckets keeps the "three encodes per bucket" defect
    /// exactly `3 × 64`, instead of a number that moves with the temp directory.
    fn counter_corpus() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::TempDir::new().expect("temporary project directory");
        let corpus = Corpus::generate(CorpusSpec {
            modules: COUNTER_MODULES,
            files_per_module: COUNTER_FILES_PER_MODULE,
            damaged: 0,
        });
        for candidate in 0..64 {
            let root = temp.path().join(format!("corpus{candidate}"));
            let mut buckets = BTreeSet::new();
            for module in 0..COUNTER_MODULES {
                for index in 0..COUNTER_FILES_PER_MODULE {
                    buckets.insert(bucket_of(&corpus.source_path(&root, module, index)));
                }
            }
            if buckets.len() == SHARD_BUCKETS {
                corpus.write(&root).expect("write the synthetic project");
                return (temp, root);
            }
        }
        panic!("no temporary root fills all {SHARD_BUCKETS} shard buckets");
    }

    fn snapshot_over(root: &Path) -> crate::analysis::snapshot::AnalysisSnapshot {
        let project = Arc::new(ProjectModel::discover(root).expect("discover the project"));
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.preload_project();
        assert!(
            host.project_inputs_complete(),
            "the fixture preload publishes a complete table"
        );
        host.snapshot()
    }

    /// The last unit of a feature module: no other corpus file imports it.
    fn leaf_target(root: &Path, module: usize) -> PathBuf {
        root.join(module_dir_name(module))
            .join("src/main/ets")
            .join(format!(
                "unit_{module}_{:03}.ets",
                COUNTER_FILES_PER_MODULE - 1
            ))
    }

    /// `want` leaf targets in **distinct** shard buckets, so one observation
    /// that dirties them changes exactly `want` buckets.
    fn distinct_leaf_targets(root: &Path, want: usize) -> Vec<PathBuf> {
        let mut chosen: Vec<(usize, PathBuf)> = Vec::new();
        for module in 1..COUNTER_MODULES {
            let target = leaf_target(root, module);
            let bucket = bucket_of(&target);
            if chosen.iter().any(|(used, _)| *used == bucket) {
                continue;
            }
            chosen.push((bucket, target));
            if chosen.len() == want {
                return chosen.into_iter().map(|(_, target)| target).collect();
            }
        }
        panic!("the corpus has {want} leaf targets in distinct shard buckets");
    }

    fn append_export(target: &Path) {
        let original = std::fs::read_to_string(target).expect("read the leaf file");
        std::fs::write(
            target,
            format!("{original}\nexport const AddedByLaterEdit = 1;\n"),
        )
        .expect("write the changed leaf file");
    }

    ///  first pin: a leaf edit encodes each **changed** bucket
    /// once, and `shard_checksums()` reads the generation's cached checksums
    /// instead of re-encoding every shard.
    ///
    /// Before the fix this test failed with `192` encodes for 64 buckets and
    /// `64` encodes inside `shard_checksums()`; see the PR's before/after table.
    #[test]
    fn a_leaf_edit_encodes_each_changed_bucket_once_and_reads_cached_checksums() {
        let (_temp, root) = counter_corpus();
        let first = SurfaceIndex::build(&snapshot_over(&root)).index;
        assert_eq!(
            first.shards.len(),
            SHARD_BUCKETS,
            "the fixture fills every shard bucket"
        );

        // Two leaf files in distinct buckets: each edit dirties exactly its own
        // module, so the observation assembles two modules and changes two
        // buckets.
        let leaves = distinct_leaf_targets(&root, 2);
        for target in &leaves {
            append_export(target);
        }
        let snapshot = snapshot_over(&root);

        let encode_before = crate::index::shard::encode_shard_calls();
        let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
        let rebuild_encodes = crate::index::shard::encode_shard_calls() - encode_before;

        let changed: BTreeSet<usize> = build
            .index
            .shards
            .iter()
            .filter(|(bucket, rows)| first.shards.get(*bucket) != Some(*rows))
            .map(|(bucket, _)| *bucket)
            .collect();
        assert_eq!(
            changed.len(),
            2,
            "one changed bucket per leaf edit: {changed:?}"
        );
        assert!(
            build.report.assembled_modules <= 2,
            "a leaf edit assembles only the edited modules: {:?}",
            build.report.assembled
        );

        let checksum_before = crate::index::shard::encode_shard_calls();
        let checksums = build.index.shard_checksums();
        let checksum_encodes = crate::index::shard::encode_shard_calls() - checksum_before;
        assert_eq!(checksums.len(), SHARD_BUCKETS);
        assert_eq!(
            checksum_encodes,
            0,
            "shard_checksums() re-encoded {checksum_encodes} shards for {} buckets; \
             a generation must read its cached checksums",
            checksums.len()
        );
        assert!(
            rebuild_encodes <= changed.len(),
            "the leaf-edit rebuild encoded {rebuild_encodes} shard payloads for {} \
             buckets and {} changed buckets; each changed bucket must be encoded once",
            first.shards.len(),
            changed.len()
        );

        // The optimization moves work, not answers: the incremental generation
        // is a cold build of the same snapshot, byte for byte.
        let full = SurfaceIndex::build(&snapshot).index;
        assert_eq!(
            build.index.shard_checksums(),
            full.shard_checksums(),
            "the incremental generation holds the full build's shard bytes"
        );
        assert_eq!(
            build.index.stats().shard_bytes,
            full.stats().shard_bytes,
            "the recorded shard byte figure is the full build's"
        );
        assert_eq!(
            build.index.file_rows(),
            full.file_rows(),
            "every recorded file digest is the full build's"
        );

        // A warm load restores the same checksums and bytes from the manifest.
        let store = tempfile::TempDir::new().expect("temporary index store");
        build.index.publish(store.path()).expect("publish");
        let warm = SurfaceIndex::load(store.path(), build.index.identity()).expect("warm load");
        assert_eq!(
            warm.shard_checksums(),
            build.index.shard_checksums(),
            "a warm load restores the cached checksums"
        );
        assert_eq!(
            warm.stats().shard_bytes,
            build.index.stats().shard_bytes,
            "a warm load restores the cached bytes"
        );
        assert_eq!(
            warm.file_rows(),
            build.index.file_rows(),
            "a warm load restores the file rows"
        );
        println!(
            " leaf edit: buckets={} changed={} rebuild_encodes={} checksum_encodes={}",
            first.shards.len(),
            changed.len(),
            rebuild_encodes,
            checksum_encodes
        );
    }

    ///  host pins: one observation builds one identity, hashes each
    /// file's content once, and a publish derives its manifest from the same
    /// encoding it writes.
    #[test]
    fn one_observation_builds_one_identity_hashes_each_file_once_and_publishes_from_one_encoding() {
        let (_temp, root) = counter_corpus();
        let first_snapshot = snapshot_over(&root);
        let store = tempfile::TempDir::new().expect("temporary index store");
        let mut index = PersistentIndex::new(store.path().to_path_buf());

        // A cold observation: one identity, then build + publish each encode a
        // bucket once.
        let identity_before = identity_builds();
        let publish_before = crate::index::shard::encode_shard_calls();
        assert_eq!(index.observe(&first_snapshot), IndexRefresh::Rebuilt);
        let cold_identities = identity_builds() - identity_before;
        let cold_encodes = crate::index::shard::encode_shard_calls() - publish_before;
        let buckets = index
            .index()
            .expect("the rebuild is held")
            .shard_checksums()
            .len();
        assert_eq!(buckets, SHARD_BUCKETS);
        assert_eq!(
            cold_identities, 1,
            "one observation must build its IndexIdentity once, built {cold_identities}"
        );
        assert!(
            cold_encodes <= buckets + buckets,
            "a cold observation encoded {cold_encodes} shard payloads for {buckets} buckets; \
             expected at most {} (one build encode + one publish encode per bucket)",
            buckets + buckets
        );

        // What the store holds is a cold build of the same snapshot, byte for
        // byte, when read back through a fresh handle.
        let reloaded = {
            let held = index.index().expect("the rebuild is held");
            SurfaceIndex::load(store.path(), held.identity())
                .expect("warm load of the published store")
        };
        let cold = SurfaceIndex::build(&first_snapshot).index;
        assert_eq!(reloaded.shard_checksums(), cold.shard_checksums());
        assert_eq!(reloaded.stats().shard_bytes, cold.stats().shard_bytes);
        assert_eq!(reloaded.file_rows(), cold.file_rows());

        // A dirty observation: one identity and one content digest per file.
        let previous_rows = index
            .index()
            .expect("the rebuild is held")
            .file_rows()
            .clone();
        let previous_files = previous_rows.len();
        let leaf = leaf_target(&root, 1);
        append_export(&leaf);
        let second_snapshot = snapshot_over(&root);
        let new_ets_paths = second_snapshot
            .known_paths()
            .into_iter()
            .map(|path| crate::base_db::path_key(&path))
            .filter(|path| path.extension().is_some_and(|extension| extension == "ets"))
            .filter(|path| !previous_rows.contains_key(path))
            .count();

        let identity_before = identity_builds();
        let digest_before = content_digest_calls();
        let encode_before = crate::index::shard::encode_shard_calls();
        assert_eq!(index.observe(&second_snapshot), IndexRefresh::Updated);
        let identities = identity_builds() - identity_before;
        let digests = content_digest_calls() - digest_before;
        let encodes = crate::index::shard::encode_shard_calls() - encode_before;

        assert_eq!(
            identities, 1,
            "one observation must build its IndexIdentity once, built {identities}"
        );
        assert!(
            digests <= previous_files + new_ets_paths,
            "a dirty rebuild hashed {digests} file contents; {previous_files} recorded files \
             plus {new_ets_paths} new paths is the bound"
        );
        // The leaf edit changes one bucket; the update's publish finds the
        // generation already present, so only that bucket is encoded here.
        assert!(
            encodes <= 1 + buckets,
            "one dirty observation encoded {encodes} shard payloads; at most \
             1 changed bucket + {buckets} published shards is the bound"
        );
        println!(
            " host: buckets={buckets} cold_identities={cold_identities} \
             cold_encodes={cold_encodes} update_identities={identities} \
             content_digests={digests} update_encodes={encodes} \
             files={previous_files} new_paths={new_ets_paths}"
        );
    }

    /// The content-moved-only branch (a body edit that leaves every surface
    /// alone) reuses the cached checksums and encodes no shard at all.
    #[test]
    fn a_content_only_edit_reuses_the_cached_shard_checksums_without_encoding() {
        let corpus = Corpus::generate(CorpusSpec {
            modules: 2,
            files_per_module: 2,
            damaged: 0,
        });
        let temp = tempfile::TempDir::new().expect("temporary project directory");
        corpus
            .write(temp.path())
            .expect("write the synthetic project");
        let first = SurfaceIndex::build(&snapshot_over(temp.path())).index;

        let target = temp.path().join("common/src/main/ets/unit_0_000.ets");
        let original = std::fs::read_to_string(&target).expect("read the target");
        let edited = original.replace("let sum = 0;", "let sum = 1;");
        assert_ne!(edited, original, "the edit changed the body");
        assert_eq!(edited.len(), original.len(), "and not its length");
        std::fs::write(&target, edited).expect("write the changed file");
        let snapshot = snapshot_over(temp.path());

        let before = crate::index::shard::encode_shard_calls();
        let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
        let encodes = crate::index::shard::encode_shard_calls() - before;
        assert_eq!(build.report.dirty_files, 0, "no surface moved");
        assert_eq!(
            encodes, 0,
            "a content-only edit re-encoded {encodes} shards; unchanged buckets must reuse \
             their cached checksums"
        );
        assert_eq!(
            build.index.shard_checksums(),
            first.shard_checksums(),
            "every shard is byte-identical to the previous generation's"
        );
        assert_eq!(build.report.reused_shards, first.shards.len());
        assert_eq!(build.report.rebuilt_shards, 0);
    }
}

/// an unchanged file's content digest is never recomputed.
///
/// The corpus is the hermetic SDK fixture, not `SdkModel::empty()`: the SDK
/// declaration rows the real project puts in `files` were outside the existing
/// counter tests' view, which is why those tests stayed green while every
/// observation re-hashed the whole generation.
#[cfg(test)]
mod digest_reuse_tests {
    use super::*;
    use crate::analysis::host::AnalysisHost;
    use crate::base_db::FsLoaderIo;
    use crate::index::{IndexRefresh, PersistentIndex};
    use crate::project::model::ProjectModel;
    use crate::resolution::sdk::SdkModel;
    use crate::text::{Document, path_to_uri};
    use arkts_lsp_test_support::sdk_fixture::{Materialized, PAGE_REL, SdkFixture};
    use std::sync::Arc;

    /// A host over a real (temporary) project tree and a two-file SDK tree:
    /// the `@kit.ExampleKit` barrel and the `@ohos.ability` declaration it
    /// forwards are indexed as SDK-owned rows.
    struct SdkHost {
        materialized: Materialized,
        host: AnalysisHost,
    }

    impl SdkHost {
        fn new() -> SdkHost {
            let materialized = SdkFixture::kit_import()
                .materialize()
                .expect("materialize the project + SDK fixture");
            let project = Arc::new(
                ProjectModel::discover(&materialized.project_root).expect("discover the project"),
            );
            let sdk = Arc::new(SdkModel::load(&FsLoaderIo, materialized.sdk_root.clone()));
            let mut host = AnalysisHost::new(project, sdk);
            host.preload_project();
            assert!(
                host.project_inputs_complete(),
                "the fixture preload publishes a complete table"
            );
            SdkHost { materialized, host }
        }

        fn snapshot(&self) -> AnalysisSnapshot {
            self.host.snapshot()
        }

        fn page(&self) -> PathBuf {
            self.materialized.path(PAGE_REL)
        }
    }

    /// The issue's first pin: observing one snapshot twice hashes nothing the
    /// second time, SDK declaration rows included.
    ///
    /// Before the fix this failed with the whole generation re-hashed; the
    /// printed count is the PR's red evidence.
    #[test]
    fn a_repeated_observation_of_one_snapshot_hashes_no_file() {
        let fixture = SdkHost::new();
        let snapshot = fixture.snapshot();
        let store = tempfile::TempDir::new().expect("temporary index store");
        let mut index = PersistentIndex::new(store.path().to_path_buf());
        assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);

        let (files, sdk_rows, sdk_bytes) = {
            let rows = index.index().expect("the rebuild is held").file_rows();
            let sdk_rows: Vec<&PathBuf> = rows
                .keys()
                .filter(|path| snapshot.sdk.owns_declaration_file(path))
                .collect();
            assert!(
                !sdk_rows.is_empty(),
                "the corpus must put SDK declaration rows in the index; files={}",
                rows.len()
            );
            for path in &sdk_rows {
                assert!(
                    snapshot.input_revision(path).is_some(),
                    "an indexed SDK declaration is a published input with a revision: {}",
                    path.display()
                );
            }
            let sdk_bytes: usize = sdk_rows
                .iter()
                .filter_map(|path| snapshot.inputs().file_text(path))
                .map(|text| text.len())
                .sum();
            assert!(sdk_bytes > 0, "the SDK rows carry text");
            (rows.len(), sdk_rows.len(), sdk_bytes)
        };

        let before = content_digest_calls();
        assert_eq!(index.observe(&snapshot), IndexRefresh::Updated);
        let rehashed = content_digest_calls() - before;
        println!(
            " repeated observation: files={files} sdk_rows={sdk_rows} \
             sdk_bytes={sdk_bytes} second_observe_content_digests={rehashed}"
        );
        assert_eq!(
            rehashed, 0,
            "a second observation of one snapshot re-hashed {rehashed} of {files} files \
             ({sdk_rows} SDK declaration rows, {sdk_bytes} B); an unchanged file's text was \
             already hashed once in this generation ()"
        );
    }

    /// The success-path bound: after one text moved, only that one file is
    /// hashed again — the SDK declarations and every untouched project file
    /// keep their recorded digest.
    #[test]
    fn only_the_file_whose_text_moved_is_rehashed() {
        let mut fixture = SdkHost::new();
        let snapshot = fixture.snapshot();
        let store = tempfile::TempDir::new().expect("temporary index store");
        let mut index = PersistentIndex::new(store.path().to_path_buf());
        assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);

        let page = fixture.page();
        let original = std::fs::read_to_string(&page).expect("read the page");
        std::fs::write(&page, format!("{original}const addedByLaterEdit = 1;\n"))
            .expect("write the changed page");
        fixture.host.preload_project();
        let next = fixture.snapshot();
        assert_ne!(
            next.revision, snapshot.revision,
            "the reload moved the snapshot"
        );
        assert_eq!(
            next.input_revision(&page),
            snapshot.input_revision(&page).map(|revision| revision + 1),
            "the changed file is the one whose input revision moved"
        );

        let before = content_digest_calls();
        assert_eq!(index.observe(&next), IndexRefresh::Updated);
        let rehashed = content_digest_calls() - before;
        assert_eq!(
            rehashed, 1,
            "one edited file must cost one content digest, not {rehashed}"
        );
    }

    /// The invalidation rule: an open overlay's text is **not** the published
    /// input, so `input_revision` cannot stand for it. Every overlay change
    /// must be hashed (and recorded) again.
    #[test]
    fn an_open_overlay_is_never_answered_from_the_input_revision_cache() {
        let mut fixture = SdkHost::new();
        let snapshot = fixture.snapshot();
        let store = tempfile::TempDir::new().expect("temporary index store");
        let mut index = PersistentIndex::new(store.path().to_path_buf());
        assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);

        let page = fixture.page();
        let page_key = path_key(&page);
        let uri = path_to_uri(&page);
        let first_overlay = "import { ability } from '@kit.ExampleKit';\nconst total = ability;\nconst edited = 1;\n";
        fixture
            .host
            .open(Document::from_path(uri.clone(), &page, 2, first_overlay));
        let first_edit = fixture.snapshot();
        let before = content_digest_calls();
        assert_eq!(index.observe(&first_edit), IndexRefresh::Updated);
        assert!(
            content_digest_calls() > before,
            "the overlay text must be hashed after the buffer opens"
        );
        let first_digest = index
            .index()
            .expect("the update is held")
            .file_rows()
            .get(&page_key)
            .expect("the page row")
            .content
            .clone();
        let expected = content_digest(
            first_edit
                .document_by_path(&page)
                .expect("the overlay")
                .file_text(),
        );
        assert_eq!(
            first_digest, expected,
            "the row records the overlay's digest, not the disk text's"
        );

        let second_overlay = "import { ability } from '@kit.ExampleKit';\nconst total = ability;\nconst edited = 22;\n";
        fixture
            .host
            .open(Document::from_path(uri, &page, 3, second_overlay));
        let second_edit = fixture.snapshot();
        let before = content_digest_calls();
        assert_eq!(index.observe(&second_edit), IndexRefresh::Updated);
        assert!(
            content_digest_calls() > before,
            "an overlay change must rehash the path"
        );
        let second_digest = index
            .index()
            .expect("the update is held")
            .file_rows()
            .get(&page_key)
            .expect("the page row")
            .content
            .clone();
        let expected = content_digest(
            second_edit
                .document_by_path(&page)
                .expect("the overlay")
                .file_text(),
        );
        assert_eq!(second_digest, expected);
        assert_ne!(
            first_digest, second_digest,
            "the second overlay generation is a different digest"
        );
    }

    /// A parse-config move is **not** hidden by the observation witness.
    ///
    /// `set_source_root_config` changes `ParseConfig` while moving no input
    /// revision, no project and no document. The witness's per-root config
    /// entry is the one component that catches it, so the observation derives
    /// the snapshot's own identity and performs the exact cold rebuild an
    /// identity move requires — never a reuse under the previous identity.
    #[test]
    fn a_parse_config_move_is_not_hidden_by_the_observation_witness() {
        let mut fixture = SdkHost::new();
        let snapshot = fixture.snapshot();
        let store = tempfile::TempDir::new().expect("temporary index store");
        let mut index = PersistentIndex::new(store.path().to_path_buf());
        assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);
        let first_identity = index
            .index()
            .expect("the rebuild is held")
            .identity()
            .clone();

        let page = fixture.page();
        let root = snapshot
            .source_root_for_path(&page)
            .expect("the page's source root");
        fixture
            .host
            .set_source_root_config(root, crate::base_db::SourceRootConfig::typescript());
        let next = fixture.host.snapshot();
        assert_eq!(
            next.inputs().revision(),
            snapshot.inputs().revision(),
            "a source-root config move changes no input"
        );
        let expected = IndexIdentity::for_snapshot(&next);
        assert_ne!(
            expected, first_identity,
            "the identity's config component moved"
        );

        assert_eq!(index.observe(&next), IndexRefresh::Rebuilt);
        assert_eq!(
            index.index().expect("the rebuild is held").identity(),
            &expected,
            "the published generation carries the snapshot's own identity"
        );
    }
}

/// a **per-path** source-root rebind is not hidden by the
/// observation witness.
///
/// `config_witness` enumerates the `(source root, language)` pairs the project
/// knows, not which path is bound to which root. `AnalysisHost::
/// set_file_source_root` moves one path between two roots while moving no
/// input revision, no project, no SDK model and no document; when both roots
/// keep at least one file of the same language, the pair set is byte-for-byte
/// the same, so the witness used to hit and the observation reused the old
/// config/rows under the old identity.
///
/// The fixtures below construct exactly the issue's three conditions:
///
/// 1. the moved file is published and owned by config **A**;
/// 2. A and B have **different** `ParseConfig`s, and the pair set stays full
///    because another file remains in A and B already owns files;
/// 3. the moved file is **closed**, so the overlay path does not force a
///    per-row config check.
///
/// The module also pins F2: a cold build is never "the store already holds
/// this generation", whether the build is empty or its publication failed.
#[cfg(test)]
mod source_root_rebind_tests {
    use super::*;
    use crate::analysis::host::AnalysisHost;
    use crate::base_db::{SourceRootConfig, SourceRootId};
    use crate::index::{IndexRefresh, PersistentIndex};
    use crate::project::model::ProjectModel;
    use crate::resolution::sdk::SdkModel;
    use crate::text::{Document, path_to_uri};
    use arkts_lsp_test_support::replay::{Corpus, CorpusSpec, module_dir_name};
    use std::sync::Arc;

    /// A two-module synthetic project: `common` and `feature1`, each its own
    /// source root and each with two ArkTS files.
    struct RebindHost {
        _temp: tempfile::TempDir,
        root: PathBuf,
        host: AnalysisHost,
    }

    impl RebindHost {
        fn new() -> RebindHost {
            let temp = tempfile::TempDir::new().expect("temporary project directory");
            let corpus = Corpus::generate(CorpusSpec {
                modules: 2,
                files_per_module: 2,
                damaged: 0,
            });
            corpus
                .write(temp.path())
                .expect("write the synthetic project");
            let root = temp.path().to_path_buf();
            let project = Arc::new(ProjectModel::discover(&root).expect("discover the project"));
            let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
            host.preload_project();
            assert!(
                host.project_inputs_complete(),
                "the fixture preload publishes a complete table"
            );
            RebindHost {
                _temp: temp,
                root,
                host,
            }
        }

        fn snapshot(&self) -> AnalysisSnapshot {
            self.host.snapshot()
        }

        /// The `index`-th ArkTS file of `module` (`0` is `common`).
        fn file(&self, module: usize, index: usize) -> PathBuf {
            self.root
                .join(module_dir_name(module))
                .join("src/main/ets")
                .join(format!("unit_{module}_{index:03}.ets"))
        }

        /// The `common` file that stays in root A while another moves out.
        fn staying(&self) -> PathBuf {
            self.file(0, 1)
        }

        /// A `feature1` file: it keeps root B's pair occupied, and supplies
        /// root B's id.
        fn destination_anchor(&self) -> PathBuf {
            self.file(1, 0)
        }

        fn bind(&mut self, path: &Path, root: SourceRootId) {
            self.host.set_file_source_root(&path_to_uri(path), root);
        }
    }

    fn temp_store() -> tempfile::TempDir {
        tempfile::TempDir::new().expect("temporary index store")
    }

    /// The `(source root, language)` pairs a snapshot presents — the list the
    /// pre-fix witness compared. Asserting it is unchanged is what makes the
    /// test a **per-path** rebind case rather than a pair-set move that the old
    /// witness already caught.
    fn pair_set(snapshot: &AnalysisSnapshot) -> BTreeSet<(Option<SourceRootId>, String)> {
        snapshot
            .known_paths()
            .into_iter()
            .filter_map(|path| {
                let language = snapshot.language_for_path(&path)?;
                let root = snapshot.source_root_for_path(&path);
                Some((root, format!("{language:?}")))
            })
            .collect()
    }

    /// A → B: the moved file starts in the `common` root and is rebound to the
    /// `feature1` root.
    #[test]
    fn a_file_source_root_rebind_is_not_hidden_by_the_observation_witness() {
        let mut fixture = RebindHost::new();
        let moved = fixture.file(0, 0);
        let staying = fixture.staying();
        let anchor = fixture.destination_anchor();

        // The two roots own the files the condition needs: A keeps a file
        // after the move, B already has one of the same language.
        let mut snapshot = fixture.snapshot();
        let root_a = snapshot
            .source_root_for_path(&moved)
            .expect("the moved file has a source root");
        let root_b = snapshot
            .source_root_for_path(&anchor)
            .expect("the anchor file has a source root");
        assert_ne!(root_a, root_b, "the fixture has two distinct source roots");
        assert_eq!(snapshot.source_root_for_path(&staying), Some(root_a));

        // Condition 2: B's config differs from A's, installed **before** the
        // first observation so the witness records both configs as current.
        fixture
            .host
            .set_source_root_config(root_b, SourceRootConfig::typescript());
        snapshot = fixture.snapshot();
        assert_ne!(
            snapshot.parse_config_for_path(&moved),
            snapshot.parse_config_for_path(&anchor),
            "the two roots must resolve different parse configs"
        );
        let config_a = snapshot.parse_config_for_path(&moved);
        assert_eq!(snapshot.parse_config_for_path(&staying), config_a);

        let store = temp_store();
        let mut index = PersistentIndex::new(store.path().to_path_buf());
        assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);
        let first_identity = index
            .index()
            .expect("the rebuild is held")
            .identity()
            .clone();
        let first_pairs = pair_set(&snapshot);

        // Condition 3: the file is closed, so nothing forces a per-row config
        // check; condition 1: it is published and owned by A.
        assert!(
            !snapshot.is_open(&path_to_uri(&moved)),
            "the moved file must be closed for the witness to be the only check"
        );
        fixture.bind(&moved, root_b);
        let next = fixture.snapshot();
        assert_eq!(next.source_root_for_path(&moved), Some(root_b));
        assert_eq!(
            next.inputs().revision(),
            snapshot.inputs().revision(),
            "set_file_source_root moves no input revision"
        );
        assert_ne!(
            next.parse_config_for_path(&moved),
            snapshot.parse_config_for_path(&moved),
            "the moved file's effective config moved from A to B"
        );
        assert_eq!(
            pair_set(&next),
            first_pairs,
            "the (source root, language) pair set is deliberately unchanged"
        );
        let expected = IndexIdentity::for_snapshot(&next);
        assert_ne!(
            expected.config, first_identity.config,
            "the identity's config component moved with the file"
        );

        let refresh = index.observe(&next);
        let held = index
            .index()
            .expect("the observation is held")
            .identity()
            .clone();
        println!(
            " A->B rebind: refresh={refresh:?} held_is_pre_rebind={} \
             held_is_expected={}",
            held == first_identity,
            held == expected
        );
        assert_eq!(
            held, expected,
            "a closed file's source-root rebind was hidden by the observation witness: \
             the held generation still carries the pre-rebind identity"
        );
        assert_eq!(
            refresh,
            IndexRefresh::Rebuilt,
            "a config/identity move must take the exact cold rebuild path"
        );
        let key = path_key(&moved);
        let row = index
            .index()
            .expect("the rebuild is held")
            .file_rows()
            .get(&key)
            .expect("the moved file keeps a row");
        assert_eq!(
            row.config,
            config_digest(&next, &key),
            "the row records B's parse config, not A's"
        );
    }

    /// B → A: the symmetric direction. The file is bound to B before the first
    /// observation and then rebound to A.
    #[test]
    fn a_file_source_root_rebind_back_to_a_is_not_hidden_by_the_observation_witness() {
        let mut fixture = RebindHost::new();
        let moved = fixture.file(0, 0);
        let anchor = fixture.destination_anchor();

        let mut snapshot = fixture.snapshot();
        let root_a = snapshot
            .source_root_for_path(&moved)
            .expect("the moved file has a source root");
        let root_b = snapshot
            .source_root_for_path(&anchor)
            .expect("the anchor file has a source root");
        assert_ne!(root_a, root_b);
        fixture
            .host
            .set_source_root_config(root_b, SourceRootConfig::typescript());
        // Start from B so the test moves B → A.
        fixture.bind(&moved, root_b);
        snapshot = fixture.snapshot();
        assert_eq!(snapshot.source_root_for_path(&moved), Some(root_b));
        let config_b = snapshot.parse_config_for_path(&moved);
        assert_eq!(config_b, snapshot.parse_config_for_path(&anchor));
        assert_ne!(config_b, snapshot.parse_config_for_path(&fixture.staying()));

        let store = temp_store();
        let mut index = PersistentIndex::new(store.path().to_path_buf());
        assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);
        let first_identity = index
            .index()
            .expect("the rebuild is held")
            .identity()
            .clone();
        let first_pairs = pair_set(&snapshot);

        fixture.bind(&moved, root_a);
        let next = fixture.snapshot();
        assert_eq!(next.source_root_for_path(&moved), Some(root_a));
        assert_eq!(
            next.inputs().revision(),
            snapshot.inputs().revision(),
            "set_file_source_root moves no input revision"
        );
        assert_eq!(
            pair_set(&next),
            first_pairs,
            "the pair set is deliberately unchanged"
        );
        let expected = IndexIdentity::for_snapshot(&next);
        assert_ne!(expected.config, first_identity.config);

        let refresh = index.observe(&next);
        let held = index
            .index()
            .expect("the observation is held")
            .identity()
            .clone();
        println!(
            " B->A rebind: refresh={refresh:?} held_is_pre_rebind={} \
             held_is_expected={}",
            held == first_identity,
            held == expected
        );
        assert_eq!(
            held, expected,
            "a B -> A source-root rebind was hidden by the observation witness"
        );
        assert_eq!(refresh, IndexRefresh::Rebuilt);
    }

    /// A and B resolve the **same** `ParseConfig`: the per-path witness may
    /// miss, but no work follows. The identity is unchanged, every row is
    /// reused and no shard is re-encoded — the counter contract.
    #[test]
    fn rebinding_between_roots_with_equal_configs_rebuilds_nothing() {
        let mut fixture = RebindHost::new();
        let moved = fixture.file(0, 0);
        let anchor = fixture.destination_anchor();
        let snapshot = fixture.snapshot();
        let root_b = snapshot
            .source_root_for_path(&anchor)
            .expect("the anchor file has a source root");
        assert_eq!(
            snapshot.parse_config_for_path(&moved),
            snapshot.parse_config_for_path(&anchor),
            "the fixture's two roots share a parse config"
        );

        let store = temp_store();
        let mut index = PersistentIndex::new(store.path().to_path_buf());
        assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);
        let first_identity = index
            .index()
            .expect("the rebuild is held")
            .identity()
            .clone();
        let rebuilds = index.stats().rebuilds;

        fixture.bind(&moved, root_b);
        let next = fixture.snapshot();
        assert_eq!(next.source_root_for_path(&moved), Some(root_b));
        assert_eq!(
            IndexIdentity::for_snapshot(&next),
            first_identity,
            "with equal configs the rebind moves no identity component"
        );

        let encodes = crate::index::shard::encode_shard_calls();
        let refresh = index.observe(&next);
        assert_eq!(
            refresh,
            IndexRefresh::Updated,
            "a rebind between equal configs is an incremental observation"
        );
        assert_eq!(
            crate::index::shard::encode_shard_calls(),
            encodes,
            "no shard may be re-encoded when config and rows are unchanged"
        );
        assert_eq!(
            index.stats().rebuilds,
            rebuilds,
            "no cold rebuild for an equal-config rebind"
        );
        assert_eq!(
            index.index().expect("the update is held").identity(),
            &first_identity
        );
    }

    /// The pair set is **not** full: moving the last file of a pair removes the
    /// pair itself. The old config witness already caught that shape; the new
    /// per-path witness must keep catching it.
    #[test]
    fn rebinding_every_file_of_a_pair_still_rebuilds_under_the_new_root() {
        let mut fixture = RebindHost::new();
        let moved = [fixture.file(0, 0), fixture.file(0, 1)];
        let anchor = fixture.destination_anchor();
        let snapshot = fixture.snapshot();
        let root_a = snapshot
            .source_root_for_path(&moved[0])
            .expect("the moved files have a source root");
        let root_b = snapshot
            .source_root_for_path(&anchor)
            .expect("the anchor file has a source root");
        assert_ne!(root_a, root_b);
        // Give B a config different from A's, so losing A's pair is an
        // identity move rather than a no-op.
        fixture
            .host
            .set_source_root_config(root_b, SourceRootConfig::typescript());
        let snapshot = fixture.snapshot();
        for path in &moved {
            assert_eq!(snapshot.source_root_for_path(path), Some(root_a));
        }

        let store = temp_store();
        let mut index = PersistentIndex::new(store.path().to_path_buf());
        assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);
        let first_pairs = pair_set(&snapshot);
        let first_identity = index
            .index()
            .expect("the rebuild is held")
            .identity()
            .clone();

        // Moving **every** file leaves A's pair absent, so even the old
        // pair-only witness caught this shape; the per-path witness must keep
        // catching it and the generation must land on the new config.
        for path in &moved {
            fixture.bind(path, root_b);
        }
        let next = fixture.snapshot();
        assert_ne!(
            pair_set(&next),
            first_pairs,
            "moving every file removes the old pair"
        );
        let expected = IndexIdentity::for_snapshot(&next);
        assert_ne!(expected, first_identity);
        assert_eq!(index.observe(&next), IndexRefresh::Rebuilt);
        assert_eq!(
            index.index().expect("the rebuild is held").identity(),
            &expected
        );
    }

    /// A rebind while the file is **open** is already covered by the overlay
    /// path (`revision_is_unchanged` is false for an open path, so the row's
    /// config is checked even when the witnesses would otherwise hit). The
    /// generation must still end up on B's identity.
    #[test]
    fn rebinding_an_open_file_still_lands_on_the_new_root() {
        let mut fixture = RebindHost::new();
        let moved = fixture.file(0, 0);
        let anchor = fixture.destination_anchor();
        let snapshot = fixture.snapshot();
        let root_b = snapshot
            .source_root_for_path(&anchor)
            .expect("the anchor file has a source root");
        fixture
            .host
            .set_source_root_config(root_b, SourceRootConfig::typescript());
        let text = std::fs::read_to_string(&moved).expect("read the moved file");
        let uri = path_to_uri(&moved);
        fixture
            .host
            .open(Document::from_path(uri.clone(), &moved, 1, &text));

        let snapshot = fixture.snapshot();
        assert!(snapshot.is_open(&uri));
        let store = temp_store();
        let mut index = PersistentIndex::new(store.path().to_path_buf());
        assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);

        fixture.bind(&moved, root_b);
        let next = fixture.snapshot();
        assert!(next.is_open(&uri));
        let expected = IndexIdentity::for_snapshot(&next);
        let refresh = index.observe(&next);
        println!(" open rebind: refresh={refresh:?}");
        assert_eq!(
            index.index().expect("the observation is held").identity(),
            &expected,
            "an open file's rebind must end on the new root's identity"
        );
        let key = path_key(&moved);
        let row = index
            .index()
            .expect("the observation is held")
            .file_rows()
            .get(&key)
            .expect("the open file keeps a row");
        assert_eq!(row.config, config_digest(&next, &key));
    }

    /// A detached, empty project: zero known paths, zero rows, zero shards.
    fn empty_snapshot() -> (tempfile::TempDir, AnalysisSnapshot) {
        let temp = tempfile::TempDir::new().expect("temporary empty project");
        let project = Arc::new(ProjectModel::detached(temp.path()));
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.preload_project();
        let snapshot = host.snapshot();
        assert!(
            snapshot.known_paths().is_empty(),
            "the detached fixture publishes no path"
        );
        (temp, snapshot)
    }

    /// F2 (first half): after a non-empty generation is held, an **empty cold
    /// build** must be published. Its report's counters are all zero, which the
    /// pre-fix `generation_unchanged` misread as "the store already has it" and
    /// skipped the publication entirely.
    #[test]
    fn an_empty_cold_build_is_published_instead_of_skipped() {
        let fixture = RebindHost::new();
        let snapshot = fixture.snapshot();
        let store = temp_store();
        let mut index = PersistentIndex::new(store.path().to_path_buf());
        assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);
        assert!(index.stats().available);
        assert_eq!(index.stats().publish_failures, 0);

        let (_empty_temp, empty) = empty_snapshot();
        let empty_identity = IndexIdentity::for_snapshot(&empty);
        assert_ne!(
            empty_identity,
            index
                .index()
                .expect("the non-empty rebuild is held")
                .identity()
                .clone()
        );

        assert_eq!(index.observe(&empty), IndexRefresh::Rebuilt);
        assert_eq!(
            index.index().expect("the empty rebuild is held").identity(),
            &empty_identity
        );
        assert_eq!(index.stats().publish_failures, 0);
        SurfaceIndex::load(store.path(), &empty_identity)
            .expect("an empty cold build must reach the store, not skip publication");
    }

    /// F2 (second half): when the held generation is dropped, the
    /// `store_holds_current` claim is dropped with it. The observable proof is
    /// that a failed publication is **retried** on the next observation: with
    /// the stale claim the retry would be skipped as "already stored".
    #[test]
    fn a_dropped_generation_does_not_keep_the_store_claim() {
        let fixture = RebindHost::new();
        let snapshot = fixture.snapshot();
        let store = temp_store();
        let store_path = store.path().to_path_buf();
        let mut index = PersistentIndex::new(store_path.clone());
        assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);
        assert_eq!(index.stats().publish_failures, 0);

        // Make the store root unwritable for a directory: a generation cannot
        // be published while a regular file occupies the store path.
        std::fs::remove_dir_all(&store_path).expect("remove the published store");
        std::fs::write(&store_path, b"blocked").expect("block the store root");

        let (_empty_temp, empty) = empty_snapshot();
        let empty_identity = IndexIdentity::for_snapshot(&empty);
        assert_eq!(index.observe(&empty), IndexRefresh::Rebuilt);
        assert_eq!(
            index.stats().publish_failures,
            1,
            "the empty cold build attempted a publication; with the stale store claim it              would have skipped even the attempt"
        );

        // Unblock the store: the next observation must publish instead of
        // deciding the store already holds the generation.
        std::fs::remove_file(&store_path).expect("unblock the store root");
        std::fs::create_dir_all(&store_path).expect("recreate the store root");
        assert_eq!(index.observe(&empty), IndexRefresh::Updated);
        assert_eq!(
            index.stats().publish_failures,
            1,
            "the retry published rather than failing again"
        );
        SurfaceIndex::load(&store_path, &empty_identity)
            .expect("the retried publication reaches the store");
    }
}
