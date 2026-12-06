//! File-backed source text: the pure vocabulary of the mapping decision.
//!
//! Architecture §9.1 asks for `FileText` to be a snapshot abstraction rather
//! than an owned `String`, and names `Mapped(Arc<MappedFile>)` as one of its
//! three generations; §9.1 also states the hazard that decides this module's
//! shape:
//!
//! > 外部文件替换由 watcher 建立新 mapping；绝不**原地修改**正在映射的文件：原地截断会让下一次读取触发
//! > Unix `SIGBUS`，等长原地改写会让映射时校验过的 UTF-8 失效，使 `as_str` 取出非法 UTF-8（UB）。
//!
//! A mapping is safe against *replacement* and *deletion*: it keeps the inode
//! alive, so an atomic rename or an unlink leaves the old generation reading the
//! bytes it captured. It is **not** safe against an *in-place modification*: a
//! truncation faults (`SIGBUS` beyond the new end, with no observation able to
//! exclude a writer), and an equal-length rewrite silently invalidates the text —
//! [`MappedFile::as_str`] is sound only while the mapped bytes are the UTF-8
//! validated at mapping time. That is why §9.1 conditions `Mapped` on a profile
//! proving it necessary, why the caller must prove a mapped file is never
//! modified in place, and why requires a *measured* choice for
//! anything whose immutability cannot be proven.
//!
//! # Where the pieces live, and why they are split
//!
//! This module is **pure**: it decides, accounts and describes, and performs no
//! filesystem access. The text layer is on the query path, and the crate's
//! structural guard (`tests/project/loader_inputs.rs`) holds every query-path
//! module to "no `std::fs` token in production code". Opening, mapping and
//! re-statting live in the loader seam ([`crate::base_db`]):
//!
//! * [`MappedFile`] is the **generation**, re-exported from `arkts-mmap-text`:
//!   the mapped bytes, the path, the [`FileIdentity`] the mapping was taken at,
//!   and whether the path still describes it ([`MappedFile::still_matches`]) or
//!   reading it can still fault ([`MappedFile::is_safe_to_read`]).
//! * That crate exists because both halves of a mapping — taking it, and
//!   viewing its bytes as text without re-validating them — are unchecked
//!   operations this server holds its own sources to none of. The mapping is the
//!   one operation behind a dedicated safe, validated API, with
//!   [`crate::base_db::open_mapped_generation`] as its only consumer.
//! * [`BackingPolicy`] is the decision: which paths may be mapped, and why every
//!   refusal takes the owned fallback. The default, [`MappingMode::Owned`],
//!   reads a workspace source file into an owned generation because its
//!   immutability cannot be proven; [`MappingMode::ImmutableGenerations`] maps
//!   only declared immutable generations, and [`MappingMode::TrustedFiles`] is
//!   the explicit opt-in for a host that owns its tree and for the hermetic
//!   tests.
//! * [`BackingLedger`] is the accounting half: the owned/mapped bytes this seam
//!   materialised, the refusals by reason, and the memory categories a report
//!   must state separately with an explicit availability for each.
//!
//! Nothing here is a second text model: a mapped generation feeds the same
//! [`FileText`](super::FileText) handle, the same shared
//! [`LineIndex`](super::LineIndex) and the same parser entry as an owned one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub use arkts_mmap_text::{
    MapRefusal, MappedText as MappedFile, PageFaults, TextIdentity as FileIdentity,
};

/// The default ceiling on a mapped file.
///
/// It mirrors the input seam's byte cap
/// ([`MAX_INPUT_FILE_BYTES`](crate::base_db::MAX_INPUT_FILE_BYTES)), and lives
/// here because the text layer must not depend on `base_db`; the IO layer passes
/// the seam's cap explicitly.
pub const DEFAULT_MAPPING_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

/// Why a path was **not** mapped and fell back to an owned generation.
///
/// Every variant is an answer this seam acts on, not a load failure: a refusal
/// only changes what the memory report says, never what a query reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OwnedReason {
    /// The policy does not map this kind of path at all
    /// ([`MappingMode::Owned`]).
    MappingDisabled,
    /// The policy maps only declared immutable generations and `path` is not
    /// under one of the declared roots.
    NotAnImmutableGeneration,
    /// The path is not a regular file (a directory, a device, a dangling
    /// symlink): there is no byte range to map.
    NotRegularFile,
    /// The file is empty: an empty mapping has nothing to fault in, so the
    /// empty generation is the honest representation.
    Empty,
    /// The file is past the policy's byte limit.
    TooLarge,
    /// The file is not valid UTF-8. The seam's text is `str`, and a mapped
    /// generation cannot repair invalid bytes the way a read could.
    NotUtf8,
    /// Opening or mapping the file failed.
    Unreadable,
    /// The mapping was taken earlier and the file no longer describes it (it was
    /// modified in place, truncated or rewritten): reusing it could fault or
    /// read bytes whose UTF-8 validity is gone, so the caller re-reads owned.
    ChangedOnDisk,
}

impl From<MapRefusal> for OwnedReason {
    /// The mapper's refusal in this seam's vocabulary.
    fn from(refusal: MapRefusal) -> OwnedReason {
        match refusal {
            MapRefusal::NotRegularFile => OwnedReason::NotRegularFile,
            MapRefusal::Empty => OwnedReason::Empty,
            MapRefusal::TooLarge => OwnedReason::TooLarge,
            MapRefusal::NotUtf8 => OwnedReason::NotUtf8,
            MapRefusal::Unreadable => OwnedReason::Unreadable,
            MapRefusal::ChangedOnDisk => OwnedReason::ChangedOnDisk,
        }
    }
}

impl OwnedReason {
    /// A stable, reportable spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            OwnedReason::MappingDisabled => "mapping-disabled",
            OwnedReason::NotAnImmutableGeneration => "not-an-immutable-generation",
            OwnedReason::NotRegularFile => "not-a-regular-file",
            OwnedReason::Empty => "empty-file",
            OwnedReason::TooLarge => "over-the-limit",
            OwnedReason::NotUtf8 => "not-utf-8",
            OwnedReason::Unreadable => "unreadable",
            OwnedReason::ChangedOnDisk => "changed-on-disk",
        }
    }

    /// Every reason, in report order.
    pub const ALL: [OwnedReason; 8] = [
        OwnedReason::MappingDisabled,
        OwnedReason::NotAnImmutableGeneration,
        OwnedReason::NotRegularFile,
        OwnedReason::Empty,
        OwnedReason::TooLarge,
        OwnedReason::NotUtf8,
        OwnedReason::Unreadable,
        OwnedReason::ChangedOnDisk,
    ];
}

impl std::fmt::Display for OwnedReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Which paths a provider may map.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum MappingMode {
    /// Never map: every closed file is read into an owned generation.
    ///
    /// The default, and the only mode that needs no assumption: a workspace
    /// source file can be modified in place at any moment, and hapx cannot
    /// observe that race away. It costs the file's bytes in the heap.
    #[default]
    Owned,
    /// Map only paths under one of the policy's declared immutable roots.
    ///
    /// The caller asserts hapx is the only writer and that those files are
    /// published by a complete write followed by an atomic rename, never
    /// modified in place (architecture §9.3's index generations). A path
    /// outside the roots falls back to owned.
    ImmutableGenerations,
    /// Map every regular file within the limit.
    ///
    /// The caller asserts no writer modifies these files in place — truncation
    /// faults, and a rewrite breaks the UTF-8 validation [`MappedFile::as_str`]
    /// relies on. The mode exists for the measured `owned` vs `mapped`
    /// comparison and for a host whose tree is known immutable.
    TrustedFiles,
}

/// The decision one path takes under a [`BackingPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackingDecision {
    /// The path may be mapped.
    Map,
    /// The path takes the owned fallback, for this reason.
    Owned(OwnedReason),
}

/// A byte limit and a [`MappingMode`]: everything that decides whether one path
/// is mapped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackingPolicy {
    mode: MappingMode,
    limit: u64,
    immutable_roots: Vec<PathBuf>,
}

impl Default for BackingPolicy {
    /// [`MappingMode::Owned`] at [`DEFAULT_MAPPING_LIMIT_BYTES`].
    ///
    /// The measured, contract-mandated default (see the module docs and
    /// `tests/project/file_backed_text.rs`): a workspace source file's
    /// immutability cannot be proven, and re-proving it per read would be
    /// provider IO on the query path, which `R1-NO-QUERY-IO` forbids.
    fn default() -> BackingPolicy {
        BackingPolicy {
            mode: MappingMode::Owned,
            limit: DEFAULT_MAPPING_LIMIT_BYTES,
            immutable_roots: Vec::new(),
        }
    }
}

impl MappingMode {
    /// The stable spelling a report or a command line uses.
    pub const fn name(&self) -> &'static str {
        match self {
            MappingMode::Owned => "owned",
            MappingMode::ImmutableGenerations => "immutable-generations",
            MappingMode::TrustedFiles => "trusted-files",
        }
    }
}

impl BackingPolicy {
    /// A policy that never maps.
    pub fn owned() -> BackingPolicy {
        BackingPolicy::default()
    }

    /// A policy that maps only paths under `roots`, which the caller declares
    /// immutable by construction.
    ///
    /// # Roots must be canonical absolute paths
    ///
    /// The paths are stored **verbatim** and matched with a literal
    /// [`Path::starts_with`] against the loader's absolute path keys, so a
    /// caller that passes `.`, `..` or a symlink spelling matches nothing and
    /// every file falls back to owned (counted as a refusal). Resolve each path
    /// with `canonicalize` first, as `hapx serve lsp --backing-root` does at its
    /// startup boundary.
    pub fn immutable_generations(roots: impl IntoIterator<Item = PathBuf>) -> BackingPolicy {
        BackingPolicy {
            mode: MappingMode::ImmutableGenerations,
            limit: DEFAULT_MAPPING_LIMIT_BYTES,
            immutable_roots: roots.into_iter().collect(),
        }
    }

    /// A policy that maps any regular file within the limit.
    pub fn trusted_files() -> BackingPolicy {
        BackingPolicy {
            mode: MappingMode::TrustedFiles,
            limit: DEFAULT_MAPPING_LIMIT_BYTES,
            immutable_roots: Vec::new(),
        }
    }

    /// The same policy with a different byte limit.
    pub fn with_limit(mut self, limit: u64) -> BackingPolicy {
        self.limit = limit;
        self
    }

    pub fn mode(&self) -> &MappingMode {
        &self.mode
    }

    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// The roots [`MappingMode::ImmutableGenerations`] maps.
    pub fn immutable_roots(&self) -> &[PathBuf] {
        &self.immutable_roots
    }

    /// Whether `path` is under a declared immutable root.
    pub fn is_immutable_generation(&self, path: &Path) -> bool {
        self.immutable_roots
            .iter()
            .any(|root| path.starts_with(root))
    }

    /// The decision for `path`, taken **before** any content is read: the mode
    /// and the path's spelling decide it, and a `Map` decision still has to
    /// survive the seam's own checks when it opens the mapping
    /// (`open_mapped_generation`).
    pub fn decide(&self, path: &Path) -> BackingDecision {
        match self.mode {
            MappingMode::Owned => BackingDecision::Owned(OwnedReason::MappingDisabled),
            MappingMode::ImmutableGenerations => {
                if self.is_immutable_generation(path) {
                    BackingDecision::Map
                } else {
                    BackingDecision::Owned(OwnedReason::NotAnImmutableGeneration)
                }
            }
            MappingMode::TrustedFiles => BackingDecision::Map,
        }
    }
}

/// Whether one memory category can be measured here, and why not when it
/// cannot: a report must *mark* an unavailable metric instead of substituting a
/// different one, since a `private dirty` nobody can read is not a heap total.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    /// This build measures the category on this platform.
    Measured,
    /// The category cannot be measured here.
    Unavailable(&'static str),
}

impl Availability {
    pub fn is_measured(&self) -> bool {
        matches!(self, Availability::Measured)
    }
}

/// One reported memory category: its name, its number when it has one, and
/// whether the number is the category the name promises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryReading {
    pub name: &'static str,
    pub bytes: Option<u64>,
    pub availability: Availability,
    pub note: &'static str,
}

impl MemoryReading {
    fn measured(name: &'static str, bytes: u64, note: &'static str) -> MemoryReading {
        MemoryReading {
            name,
            bytes: Some(bytes),
            availability: Availability::Measured,
            note,
        }
    }

    fn unavailable(name: &'static str, reason: &'static str) -> MemoryReading {
        MemoryReading {
            name,
            bytes: None,
            availability: Availability::Unavailable(reason),
            note: reason,
        }
    }
}

/// The seam's own accounting: what it mapped, what it fell back on, and why.
/// A plain counter set behind one lock, read once per report and never on a
/// query path.
#[derive(Debug, Default)]
pub struct BackingLedger {
    counts: Mutex<LedgerCounts>,
}

/// One snapshot of [`BackingLedger`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LedgerCounts {
    /// Closed files published as a mapped generation.
    pub mapped_files: usize,
    /// Bytes those generations make file-backed (virtual mapping length).
    pub mapped_bytes: u64,
    /// Closed files published as an owned generation.
    pub owned_files: usize,
    /// Bytes those generations own in the heap.
    pub owned_bytes: u64,
    /// Times a generation that was already mapped was found to still match its
    /// file and reused without re-reading.
    pub reused_generations: usize,
    /// Times a mapped generation no longer matched its file (an in-place
    /// modification, a truncation or a rewrite) and the read fell back to an
    /// owned generation.
    pub stale_generations: usize,
    /// Refusals by reason.
    pub refusals: BTreeMap<OwnedReason, usize>,
}

impl BackingLedger {
    pub fn new() -> BackingLedger {
        BackingLedger::default()
    }

    /// Record a mapped generation of `bytes`.
    pub fn record_mapped(&self, bytes: u64) {
        let mut counts = self.counts.lock().expect("backing ledger lock");
        counts.mapped_files += 1;
        counts.mapped_bytes += bytes;
    }

    /// Record an owned generation of `bytes`.
    pub fn record_owned(&self, bytes: u64) {
        let mut counts = self.counts.lock().expect("backing ledger lock");
        counts.owned_files += 1;
        counts.owned_bytes += bytes;
    }

    /// Record a refusal: the same read happened, as an owned generation.
    pub fn record_refusal(&self, reason: OwnedReason) {
        let mut counts = self.counts.lock().expect("backing ledger lock");
        *counts.refusals.entry(reason).or_insert(0) += 1;
    }

    /// Record that a mapping was re-checked and is still the generation it
    /// captured.
    pub fn record_reused(&self) {
        self.counts
            .lock()
            .expect("backing ledger lock")
            .reused_generations += 1;
    }

    /// Record that a mapping no longer matches its file, so the read fell back
    /// to an owned generation.
    pub fn record_stale(&self, reason: OwnedReason) {
        let mut counts = self.counts.lock().expect("backing ledger lock");
        counts.stale_generations += 1;
        *counts.refusals.entry(reason).or_insert(0) += 1;
    }

    pub fn counts(&self) -> LedgerCounts {
        self.counts.lock().expect("backing ledger lock").clone()
    }

    /// Every refusal reason, including the ones that never happened, so a
    /// report has a stable shape.
    pub fn refusals(&self) -> BTreeMap<OwnedReason, usize> {
        let recorded = self.counts().refusals;
        OwnedReason::ALL
            .into_iter()
            .map(|reason| (reason, recorded.get(&reason).copied().unwrap_or(0)))
            .collect()
    }
}

/// The memory categories a report states, each with its own availability.
///
/// They are the four §9.1 requires a benchmark to keep apart, plus the OS
/// page-fault count the issue asks to list separately:
///
/// * `heap-owned-text` — the bytes the **owned fallback** copies into the heap.
///   A mapped generation's compatibility
///   [`FileText::shared`](crate::text::FileText::shared) materialisation is heap
///   too, but the seam records a mapping's bytes as mapped, so that copy is
///   reported by [`Inputs::backing_bytes`](crate::base_db::Inputs::backing_bytes)
///   as `owned_bytes`; a report printing only this line understates a mapped
///   run's heap.
/// * `file-backed-mapped` — the virtual length of the mappings held.
/// * `private-dirty`, `shared-clean`, `file-backed-resident` — no portable API
///   in this build attributes them per mapping, so they are reported unavailable
///   with their reason rather than approximated by RSS.
/// * `os-page-faults` — process-wide minor/major faults, on their own line, read
///   from `arkts-mmap-text`. Deliberately **not** a field of the runtime metrics
///   contract, whose process readings are
///   installed by the final binary behind its own `ProcessReader` seam.
pub fn memory_readings(counts: &LedgerCounts) -> Vec<MemoryReading> {
    let mut readings = vec![
        MemoryReading::measured(
            "heap-owned-text",
            counts.owned_bytes,
            "bytes copied into owned fallback generations; a mapped generation's \
             compatibility `shared()` copy is separate (see \
             `Inputs::backing_bytes().owned_bytes`)",
        ),
        MemoryReading::measured(
            "file-backed-mapped",
            counts.mapped_bytes,
            "virtual length of the read-only mappings the seam holds",
        ),
        MemoryReading::unavailable(
            "private-dirty",
            "no portable per-mapping private-dirty accounting in this build",
        ),
        MemoryReading::unavailable(
            "shared-clean",
            "no portable per-mapping shared-clean accounting in this build",
        ),
        MemoryReading::unavailable(
            "file-backed-resident",
            "no portable per-mapping resident accounting in this build",
        ),
    ];
    match PageFaults::current() {
        Some(faults) => readings.push(MemoryReading::measured(
            "os-page-faults",
            faults.minor.saturating_add(faults.major),
            "process-wide minor+major faults (not attributed to one mapping)",
        )),
        None => readings.push(MemoryReading::unavailable(
            "os-page-faults",
            "this platform exposes no process resource-usage counters",
        )),
    }
    readings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owned_mode_never_even_looks_at_the_path() {
        let policy = BackingPolicy::owned();
        assert_eq!(
            policy.decide(Path::new("/nowhere/at/all.ets")),
            BackingDecision::Owned(OwnedReason::MappingDisabled)
        );
        assert_eq!(policy.limit(), DEFAULT_MAPPING_LIMIT_BYTES);
        assert!(policy.immutable_roots().is_empty());
    }

    #[test]
    fn only_a_declared_root_is_an_immutable_generation() {
        let policy = BackingPolicy::immutable_generations([PathBuf::from("/cache/gen")]);
        assert_eq!(
            policy.decide(Path::new("/cache/gen/index.bin")),
            BackingDecision::Map
        );
        assert_eq!(
            policy.decide(Path::new("/workspace/src/main.ets")),
            BackingDecision::Owned(OwnedReason::NotAnImmutableGeneration)
        );
        assert!(policy.is_immutable_generation(Path::new("/cache/gen/a/b.bin")));
        assert!(!policy.is_immutable_generation(Path::new("/cache/other/b.bin")));
        assert_eq!(policy.mode(), &MappingMode::ImmutableGenerations);
    }

    #[test]
    fn a_root_below_the_project_covers_only_its_own_subtree() {
        // The literal prefix is exact, so a subdirectory root maps files below
        // it and leaves everything outside owned — incomplete coverage the CLI
        // refuses at startup.
        let policy = BackingPolicy::immutable_generations([PathBuf::from("/work/app/entry")]);
        assert_eq!(
            policy.decide(Path::new("/work/app/entry/src/main/ets/Index.ets")),
            BackingDecision::Map,
            "the subtree below the declared root is mapped"
        );
        assert_eq!(
            policy.decide(Path::new("/work/app/AppScope/app.json5")),
            BackingDecision::Owned(OwnedReason::NotAnImmutableGeneration),
            "the rest of the project is outside the root"
        );
    }

    #[test]
    fn a_non_canonical_root_spelling_is_owned_not_silently_mapped() {
        // The documented contract: a relative spelling matches nothing and falls
        // back to owned rather than mapping a different path.
        let policy = BackingPolicy::immutable_generations([PathBuf::from(".")]);
        assert_eq!(
            policy.immutable_roots(),
            [PathBuf::from(".")],
            "the caller's spelling is stored verbatim"
        );
        assert_eq!(
            policy.decide(Path::new("/work/app/entry/src/main/ets/Index.ets")),
            BackingDecision::Owned(OwnedReason::NotAnImmutableGeneration),
            "a relative root cannot prefix-match the loader's absolute path keys"
        );
    }

    #[test]
    fn the_trusted_mode_decides_to_map_what_the_owned_mode_refuses() {
        let policy = BackingPolicy::trusted_files();
        assert_eq!(
            policy.decide(Path::new("/workspace/src/main.ets")),
            BackingDecision::Map
        );
        assert_eq!(policy.mode(), &MappingMode::TrustedFiles);
        assert_eq!(policy.with_limit(3).limit(), 3);
    }

    #[test]
    fn a_mapper_refusal_becomes_the_seams_own_reason() {
        assert_eq!(OwnedReason::from(MapRefusal::NotUtf8), OwnedReason::NotUtf8);
        assert_eq!(OwnedReason::from(MapRefusal::Empty), OwnedReason::Empty);
        assert_eq!(
            OwnedReason::from(MapRefusal::ChangedOnDisk),
            OwnedReason::ChangedOnDisk
        );
        assert_eq!(OwnedReason::ALL.len(), 8);
    }

    #[test]
    fn the_ledger_counts_generations_refusals_and_stale_mappings() {
        let ledger = BackingLedger::new();
        ledger.record_mapped(100);
        ledger.record_mapped(50);
        ledger.record_owned(20);
        ledger.record_refusal(OwnedReason::NotUtf8);
        ledger.record_refusal(OwnedReason::NotUtf8);
        ledger.record_reused();
        ledger.record_stale(OwnedReason::ChangedOnDisk);

        let counts = ledger.counts();
        assert_eq!(counts.mapped_files, 2);
        assert_eq!(counts.mapped_bytes, 150);
        assert_eq!(counts.owned_files, 1);
        assert_eq!(counts.owned_bytes, 20);
        assert_eq!(counts.reused_generations, 1);
        assert_eq!(counts.stale_generations, 1);
        assert_eq!(counts.refusals.get(&OwnedReason::NotUtf8), Some(&2));
        assert_eq!(counts.refusals.get(&OwnedReason::ChangedOnDisk), Some(&1));

        let refusals = ledger.refusals();
        assert_eq!(refusals.len(), OwnedReason::ALL.len());
        assert_eq!(refusals.get(&OwnedReason::Empty), Some(&0));
    }

    #[test]
    fn the_memory_report_marks_what_it_cannot_measure() {
        let counts = LedgerCounts {
            owned_files: 1,
            owned_bytes: 7,
            mapped_files: 1,
            mapped_bytes: 11,
            ..LedgerCounts::default()
        };
        let readings = memory_readings(&counts);
        let by_name = |name: &str| {
            readings
                .iter()
                .find(|reading| reading.name == name)
                .expect("the report names the category")
        };

        assert_eq!(by_name("heap-owned-text").bytes, Some(7));
        assert_eq!(by_name("file-backed-mapped").bytes, Some(11));
        assert_eq!(
            by_name("private-dirty").availability,
            Availability::Unavailable(
                "no portable per-mapping private-dirty accounting in this build"
            )
        );
        assert_eq!(
            by_name("heap-owned-text").availability,
            Availability::Measured
        );
        assert_eq!(
            by_name("os-page-faults").availability.is_measured(),
            PageFaults::current().is_some(),
            "the page-fault line reports availability, not a stand-in number"
        );
    }

    #[test]
    fn reasons_have_stable_spellings() {
        for reason in OwnedReason::ALL {
            assert!(!reason.as_str().is_empty());
            assert_eq!(reason.to_string(), reason.as_str());
        }
    }
}
