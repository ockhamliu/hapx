//! A validated read-only mapping of a closed file, behind a safe API.
//!
//! # Why this crate exists
//!
//! `arkts-lsp` holds itself to **no unchecked operations in its production
//! sources**: `crates/arkts/lsp/tests/architecture/structure_guard.rs` fails if any line
//! under `arkts-lsp/src/` mentions the language's unchecked-operation keyword,
//! with no allowlist. Two steps of a file mapping are such operations — taking
//! the mapping (`memmap2::Mmap::map`), and viewing its bytes as text without
//! re-validating them on every access (`std::str::from_utf8_unchecked`) — and
//! so is reading the process's own resource usage (`libc::getrusage`).
//!
//! This crate is where those steps live, and nowhere else: its entire public
//! surface is safe, and every precondition is checked in [`MappedText::open`]
//! and [`MappedBytes::open`]. A reader who wants to audit the unchecked code
//! has one file to read.
//!
//! Two mappings are exposed: [`MappedText`] validates its bytes as UTF-8, and
//! [`MappedBytes`] is the same generation for a **binary** file (an offset-based
//! index shard), where the caller's own format owns validation. Both share the
//! identity, length and re-check machinery below.
//!
//! # What a `MappedText` promises
//!
//! * the bytes are the file's own, read-only, and **never** written through
//!   (`Mmap::map` maps with read access only);
//! * the content was validated as UTF-8 when the mapping was taken, so
//!   [`MappedText::as_str`] is O(1) and cannot fail;
//! * the identity recorded with those bytes is the **opened descriptor's** own,
//!   and [`MappedText::still_matches`] therefore answers whether the path still
//!   names the very inode the bytes came from;
//! * the length captured at mapping time is the length the text has, and
//!   [`MappedText::is_safe_to_read`] answers whether reading it can still fault.
//!
//! # The hazards, stated
//!
//! A file mapping is safe against *replacement* and *deletion*: the mapping
//! keeps the mapped inode alive, so an atomic rename or an unlink leaves the
//! old generation reading exactly the bytes it captured. It is **not** safe
//! against an *in-place modification* of the mapped file, and there are two
//! distinct reasons for that, with two different failure modes:
//!
//! * an in-place **truncation** is the fault hazard: once a page is faulted in,
//!   the kernel raises `SIGBUS` for an access beyond the file's current end, and
//!   no observation this process can take excludes a writer truncating the file
//!   between the observation and the access;
//! * an in-place **rewrite** is the text hazard, and it does not fault at all:
//!   [`MappedText::as_str`] is sound only while the mapped bytes are still the
//!   valid UTF-8 that was validated when the mapping was taken, so a writer that
//!   overwrites them in place — even with the same length — can turn `as_str`
//!   into a `&str` over invalid UTF-8, which is undefined behaviour rather than
//!   a crash. Validating once is what makes `as_str` O(1), and it is exactly
//!   why the caller must not rewrite a mapped file.
//!
//! That double precondition is why [`MappedText::is_safe_to_read`] exists, why
//! the caller (the language server's loader seam) re-checks identity before
//! handing a cached generation out again, and why that caller's default policy
//! reads closed files into owned buffers instead of mapping them at all: a
//! mapping is only sound over a file the caller can prove is **never modified
//! in place**, whether by truncation or by rewriting.
//!
//! # A platform note
//!
//! The device/inode pair is read where the platform reports it (`#[cfg(unix)]`)
//! and omitted elsewhere; without it, identity is length plus modification
//! time, which is weaker but still catches both in-place hazards in the common
//! case, because a truncation changes the length and a rewrite changes the
//! modification time.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use memmap2::Mmap;

/// The identity of one on-disk generation.
///
/// The length and modification time are always available; the device/inode pair
/// is what tells a **replacement** (a new file at the same path) from a
/// rewrite, and it is read where the platform has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextIdentity {
    pub len: u64,
    pub modified: Option<SystemTime>,
    #[cfg(unix)]
    pub device: u64,
    #[cfg(unix)]
    pub inode: u64,
}

/// The identity of the file `path` names **right now**, when it can be read at
/// all.
///
/// `None` means the path could not be measured — it is gone, or unreadable —
/// which is never the same answer as "unchanged".
pub fn current_identity(path: &Path) -> Option<TextIdentity> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(identity_of(&metadata))
}

/// The identity one file's **own** metadata describes.
///
/// This is the single place a [`TextIdentity`] is built, so the identity of an
/// opened descriptor and the identity of a path are the same computation.
/// [`MappedText::open`] records the descriptor's own and then requires the path
/// to still describe it, which is what keeps the recorded generation and the
/// mapped bytes from drifting apart.
fn identity_of(metadata: &std::fs::Metadata) -> TextIdentity {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(unix)]
    let identity = TextIdentity {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    #[cfg(not(unix))]
    let identity = TextIdentity {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    };
    identity
}

/// Why a path was **not** mapped.
///
/// Every variant is an answer a caller can act on; none of them is a failure of
/// the read that follows. A caller that cannot map falls back to reading the
/// file into an owned buffer, which is the same bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MapRefusal {
    /// The path is not a regular file (a directory, a device, a dangling
    /// symlink): there is no byte range to map.
    NotRegularFile,
    /// The file is empty: an empty mapping has nothing to fault in.
    Empty,
    /// The file is past the caller's byte limit.
    TooLarge,
    /// The file is not valid UTF-8, so its bytes are not text.
    NotUtf8,
    /// Opening, measuring or mapping the file failed.
    Unreadable,
    /// The path did not still describe the opened descriptor's generation when
    /// it was measured, or the mapping's length did not match that generation.
    /// Either way the mapping could not be attributed to the bytes that were
    /// measured, so it is refused rather than recorded under a foreign
    /// identity.
    ChangedOnDisk,
}

impl MapRefusal {
    /// A stable, reportable spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            MapRefusal::NotRegularFile => "not-a-regular-file",
            MapRefusal::Empty => "empty-file",
            MapRefusal::TooLarge => "over-the-limit",
            MapRefusal::NotUtf8 => "not-utf-8",
            MapRefusal::Unreadable => "unreadable",
            MapRefusal::ChangedOnDisk => "changed-on-disk",
        }
    }
}

impl std::fmt::Display for MapRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One read-only mapping generation of a **binary** file.
///
/// It is [`MappedText`] without the UTF-8 requirement: the bytes are exposed as
/// they are, and the caller's format decides what they mean. Every other
/// guarantee is the same — read-only, length captured at mapping time, identity
/// re-checkable, and no access outside the captured length.
pub struct MappedBytes {
    path: PathBuf,
    mapping: Mmap,
    bytes: &'static [u8],
    identity: TextIdentity,
}

impl MappedBytes {
    /// Map `path` read-only, refusing anything that cannot be a byte
    /// generation: a regular file, not empty, within `limit`, unchanged between
    /// the measurement and the mapping.
    ///
    /// The file handle is closed before this returns (a mapping keeps its own
    /// reference to the inode), so a corpus of thousands of mapped shards does
    /// not exhaust the process's descriptors.
    pub fn open(path: &Path, limit: u64) -> Result<MappedBytes, MapRefusal> {
        let (path, mapping, identity) = map_file(path, limit)?;
        // SAFETY: the borrow points into `mapping`, which this struct owns and
        // keeps alive for as long as the struct lives; the field is private and
        // no accessor hands out a `'static` lifetime, so the reference cannot
        // outlive the mapping. See `MappedText`'s field note.
        let bytes: &'static [u8] = unsafe { std::mem::transmute::<&[u8], &'static [u8]>(&mapping) };
        Ok(MappedBytes {
            path,
            mapping,
            bytes,
            identity,
        })
    }

    /// The mapped bytes.
    pub fn as_bytes(&self) -> &[u8] {
        self.bytes
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The identity captured when the generation was mapped.
    pub fn identity(&self) -> TextIdentity {
        self.identity
    }

    pub fn len(&self) -> u64 {
        self.mapping.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.identity.len == 0
    }

    /// Whether the path still names **exactly** the generation this handle
    /// mapped (see [`MappedText::still_matches`]).
    pub fn still_matches(&self) -> bool {
        current_identity(&self.path) == Some(self.identity)
    }

    /// Whether reading this mapping cannot fault (see
    /// [`MappedText::is_safe_to_read`]).
    pub fn is_safe_to_read(&self) -> bool {
        current_identity(&self.path).is_some_and(|current| current.len >= self.identity.len)
    }
}

impl std::fmt::Debug for MappedBytes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MappedBytes")
            .field("path", &self.path)
            .field("bytes", &self.identity.len)
            .finish()
    }
}

/// The shared front half of both mappings: open, measure, map, and hand back the
/// pieces the two wrappers keep.
fn map_file(path: &Path, limit: u64) -> Result<(PathBuf, Mmap, TextIdentity), MapRefusal> {
    // Windows cannot open a directory as a file handle, so checking the path
    // first keeps "not a regular file" the same refusal on every platform. The
    // handle's own metadata below is still the identity that is mapped.
    let path_metadata = std::fs::metadata(path).map_err(|_| MapRefusal::Unreadable)?;
    if !path_metadata.is_file() {
        return Err(MapRefusal::NotRegularFile);
    }
    let file = File::open(path).map_err(|_| MapRefusal::Unreadable)?;
    let metadata = file.metadata().map_err(|_| MapRefusal::Unreadable)?;
    if !metadata.is_file() {
        return Err(MapRefusal::NotRegularFile);
    }
    // The identity is the **handle's**, not a second path stat: the mapping is
    // about to cover exactly this inode, so recording the handle's identity and
    // then proving the path still names it is what makes `still_matches` mean
    // "the path still describes the generation I mapped". Recording a fresh
    // path stat instead would let an equal-length atomic replacement be
    // mistaken for the mapped generation.
    let identity = identity_of(&metadata);
    if current_identity(path) != Some(identity) {
        return Err(MapRefusal::ChangedOnDisk);
    }
    if identity.len == 0 {
        return Err(MapRefusal::Empty);
    }
    if identity.len > limit {
        return Err(MapRefusal::TooLarge);
    }
    // SAFETY: the mapping is read-only (`Mmap::map` requests read access only)
    // and this crate never writes through it. Its length is the file's own
    // length at this moment, the mapping itself keeps the mapped inode alive
    // after the descriptor is closed by the caller, and every access this crate
    // exposes is inside that length.
    let mapping = unsafe { Mmap::map(&file) }.map_err(|_| MapRefusal::Unreadable)?;
    if mapping.len() as u64 != identity.len {
        return Err(MapRefusal::ChangedOnDisk);
    }
    drop(file);
    Ok((path.to_path_buf(), mapping, identity))
}

/// One read-only mapping generation.
pub struct MappedText {
    path: PathBuf,
    mapping: Mmap,
    /// A view of the whole mapping, validated as UTF-8 in [`MappedText::open`].
    ///
    /// # Why this is a `&'static str`, and why that is sound
    ///
    /// A mapping's bytes live at an address the kernel chose, not inside the
    /// `Mmap` value, so moving `MappedText` does not move them. The field is
    /// private, no method returns it with a `'static` lifetime (every accessor
    /// hands out a `&str` tied to `&self`), and the only code that can unmap
    /// the pages is `Mmap`'s own drop, which runs when the whole struct is
    /// dropped. The reference therefore cannot outlive the mapping it points
    /// into, and the bytes were validated as UTF-8 when the mapping was taken
    /// and are never modified in place afterwards, which is the precondition
    /// the caller's `MappingMode` policy must uphold.
    text: &'static str,
    identity: TextIdentity,
}

impl MappedText {
    /// Map `path` read-only, refusing anything that is not a text generation.
    ///
    /// The checks are ordered cheapest first: a regular file, the same
    /// generation the path and the opened descriptor describe, not empty, within
    /// `limit`, and valid UTF-8. The file handle is **closed before this
    /// returns**: a mapping keeps its own reference to the inode, so the bytes
    /// stay readable after the descriptor is gone, while holding one descriptor
    /// per mapped generation would exhaust the process's descriptor limit on a
    /// corpus of thousands of closed files.
    ///
    /// The identity recorded here is the **opened descriptor's** own metadata,
    /// and the path is required to still describe it afterwards. That binding is
    /// what makes [`still_matches`](Self::still_matches) mean "the path still
    /// names the inode these bytes came from": re-reading the identity from the
    /// path instead would pair one generation's bytes with another's identity
    /// whenever an equal-length atomic replacement landed between the open and
    /// the measurement, and every cache that trusts the handle would then serve
    /// the removed generation as fresh forever.
    pub fn open(path: &Path, limit: u64) -> Result<MappedText, MapRefusal> {
        let (path, mapping, identity) = map_file(path, limit)?;
        let text = std::str::from_utf8(&mapping).map_err(|_| MapRefusal::NotUtf8)?;
        // SAFETY: the borrow above points into `mapping`, which this struct
        // owns and keeps alive for as long as the struct lives; the field is
        // private and no accessor hands out a `'static` lifetime, so the
        // reference cannot outlive the mapping. See the field's own note.
        let text: &'static str = unsafe { std::mem::transmute::<&str, &'static str>(text) };
        Ok(MappedText {
            path,
            mapping,
            text,
            identity,
        })
    }

    /// The mapped bytes as text: the whole generation, validated as UTF-8 when
    /// it was mapped and never mutated since.
    pub fn as_str(&self) -> &str {
        self.text
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The identity captured when the generation was mapped.
    pub fn identity(&self) -> TextIdentity {
        self.identity
    }

    /// The byte length captured when the generation was mapped.
    pub fn len(&self) -> u64 {
        self.mapping.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.identity.len == 0
    }

    /// Whether the path still names **exactly** the generation this handle
    /// mapped: the same device and inode (where the platform reports them), the
    /// same length and the same modification time.
    ///
    /// A file that grew, was rewritten or was replaced by a rename is a
    /// different generation and answers `false`; the mapping still reads the
    /// bytes it captured, and a caller that sees `false` re-maps the path so
    /// the next read sees the new generation.
    pub fn still_matches(&self) -> bool {
        current_identity(&self.path) == Some(self.identity)
    }

    /// Whether reading this mapping cannot fault: the file it was taken from
    /// has not become shorter than the mapped length.
    ///
    /// This is the anti-`SIGBUS` gate, and it is deliberately weaker than
    /// [`still_matches`](Self::still_matches): a file that *grew* or was
    /// *replaced* still contains every page this mapping covers, so reading the
    /// captured generation is safe, while a file that *shrank* may fault a page
    /// beyond its new end.
    pub fn is_safe_to_read(&self) -> bool {
        current_identity(&self.path).is_some_and(|current| current.len >= self.identity.len)
    }
}

impl std::fmt::Debug for MappedText {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MappedText")
            .field("path", &self.path)
            .field("bytes", &self.identity.len)
            .finish()
    }
}

/// The process-wide page-fault counters this build can read, when the platform
/// has them.
///
/// They are **not** a per-mapping number: the OS does not attribute a fault to
/// one mapping, and treating the process total as "the cost of the mapping"
/// would be exactly the "把 OS 页缓存当 heap" mistake architecture §9.1 warns
/// about. A report lists them separately, labelled process-wide, or marks them
/// unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageFaults {
    pub minor: u64,
    pub major: u64,
}

impl PageFaults {
    /// The process-wide minor and major page faults, when this platform exposes
    /// them.
    #[cfg(unix)]
    pub fn current() -> Option<PageFaults> {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: `getrusage` fills the `rusage` the pointer names; the pointer
        // comes from a live `MaybeUninit`, `RUSAGE_SELF` is the only `who` value
        // passed, and the return code is checked before the value is assumed
        // initialised. It has no other side effect.
        let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
        if status != 0 {
            return None;
        }
        // SAFETY: the call above answered 0, which is the documented contract
        // that the structure is initialised.
        let usage = unsafe { usage.assume_init() };
        Some(PageFaults {
            minor: u64::try_from(usage.ru_minflt).unwrap_or(0),
            major: u64::try_from(usage.ru_majflt).unwrap_or(0),
        })
    }

    /// Platforms without a resource-usage provider answer `None`; a report then
    /// marks the category unavailable.
    #[cfg(not(unix))]
    pub fn current() -> Option<PageFaults> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn fixture(name: &str, text: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::TempDir::new().expect("temporary directory");
        let path = dir.path().join(name);
        std::fs::write(&path, text).expect("write the generation");
        (dir, path)
    }

    #[test]
    fn a_mapped_generation_reads_exactly_its_bytes() {
        let (_dir, path) = fixture("generation.ets", "line one\nline two\n");
        let mapped = MappedText::open(&path, 1024).expect("map");

        assert_eq!(mapped.as_str(), "line one\nline two\n");
        assert_eq!(mapped.len(), 18);
        assert!(!mapped.is_empty());
        assert_eq!(mapped.path(), path);
        assert!(mapped.still_matches());
        assert!(mapped.is_safe_to_read());
        assert_eq!(mapped.identity().len, 18);
        assert_eq!(current_identity(&path).map(|i| i.len), Some(18));
    }

    #[test]
    fn every_refusal_names_its_reason() {
        let (_dir, empty) = fixture("empty.ets", "");
        assert_eq!(
            MappedText::open(&empty, 1024).err(),
            Some(MapRefusal::Empty)
        );

        let (_dir, ten) = fixture("ten.ets", "0123456789");
        assert_eq!(MappedText::open(&ten, 4).err(), Some(MapRefusal::TooLarge));
        assert_eq!(
            MappedText::open(&ten, 10)
                .expect("exactly at the limit")
                .len(),
            10,
            "the limit is inclusive"
        );

        let dir = tempfile::TempDir::new().expect("temporary directory");
        assert_eq!(
            MappedText::open(dir.path(), 1024).err(),
            Some(MapRefusal::NotRegularFile)
        );
        assert_eq!(
            MappedText::open(&dir.path().join("absent.ets"), 1024).err(),
            Some(MapRefusal::Unreadable)
        );

        let bad = dir.path().join("bad.ets");
        std::fs::write(&bad, [0xff, 0xfe, 0x00]).expect("write invalid utf-8");
        assert_eq!(
            MappedText::open(&bad, 1024).err(),
            Some(MapRefusal::NotUtf8)
        );
    }

    /// Windows refuses `SetEndOfFile` while a section maps the file
    /// (`ERROR_USER_MAPPED_FILE`), so the shrink hazard cannot be staged
    /// there. The replacement test still covers a shorter generation.
    #[cfg(unix)]
    #[test]
    fn a_truncated_file_is_detected_and_never_read_through() {
        let (_dir, path) = fixture("truncate.ets", "0123456789");
        let mapped = MappedText::open(&path, 1024).expect("map");
        assert!(mapped.still_matches());

        // Truncating the file is the fault hazard a mapping cannot survive; an
        // in-place rewrite is the other hazard, and it fails as invalid text
        // rather than as a fault. The generation is *not* read here: the
        // identity check is what must catch it, and reading the shortened
        // region is exactly the fault this crate exists to avoid.
        let truncated = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open for truncation");
        truncated.set_len(3).expect("shorten the file");
        truncated.sync_all().expect("flush the truncation");
        drop(truncated);

        assert!(!mapped.still_matches());
        assert!(!mapped.is_safe_to_read());
        assert_eq!(
            MappedText::open(&path, 1024)
                .expect("a fresh mapping of the new generation")
                .as_str(),
            "012"
        );
    }

    #[test]
    fn an_append_and_an_atomic_replace_leave_the_old_generation_readable() {
        let (_dir, path) = fixture("replace.ets", "first");
        let mapped = MappedText::open(&path, 1024).expect("map");

        let mut appended = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("append");
        appended.write_all(b" second").expect("append");
        appended.sync_all().expect("flush");
        drop(appended);
        assert!(!mapped.still_matches(), "a grown file is a new generation");
        assert!(
            mapped.is_safe_to_read(),
            "but every page the mapping covers is still there"
        );
        assert_eq!(mapped.as_str(), "first");

        let staged = path.with_extension("staged");
        std::fs::write(&staged, "replacement").expect("write the staged generation");
        std::fs::rename(&staged, &path).expect("atomically replace");
        assert!(!mapped.still_matches());
        assert!(mapped.is_safe_to_read());
        assert_eq!(mapped.as_str(), "first", "no dangling reference");
        assert_eq!(
            MappedText::open(&path, 1024)
                .expect("map the new generation")
                .as_str(),
            "replacement"
        );
    }

    /// An equal-length atomic replacement that lands while a mapping is being
    /// taken must never be recorded as the generation that was mapped.
    ///
    /// The mapping comes from the opened descriptor, so the recorded identity
    /// has to be that descriptor's own metadata. When the identity was instead
    /// re-read from the *path*, a replacement landing between `File::open` and
    /// that re-read stored the **new** file's device/inode beside the **old**
    /// file's bytes: [`MappedText::still_matches`] then answered `true` for the
    /// life of the handle and every cache that trusts it served the stale
    /// generation as fresh. The writer below
    /// replaces the file with equal-length content continuously, which is the
    /// exact window that has to be hit; a sequential replace test cannot see it.
    #[test]
    fn an_equal_length_concurrent_replacement_is_never_recorded_as_the_mapped_generation() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        const OLD: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        const NEW: &str = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
        const LIMIT: u64 = 1024;
        const ROUNDS: usize = 20_000;

        assert_eq!(
            OLD.len(),
            NEW.len(),
            "the replacement is deliberately equal-length"
        );

        let dir = tempfile::TempDir::new().expect("temporary directory");
        let path = dir.path().join("equal-length-race.ets");
        let staged = dir.path().join("equal-length-race.staged");
        std::fs::write(&path, OLD).expect("write the first generation");

        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let path = path.clone();
            let staged = staged.clone();
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut next = NEW;
                while !stop.load(Ordering::Relaxed) {
                    // A complete write followed by a rename: the generation
                    // changes atomically, and every generation has the same
                    // length, so only identity can tell them apart.
                    if std::fs::write(&staged, next).is_ok()
                        && std::fs::rename(&staged, &path).is_ok()
                    {
                        next = if next == NEW { OLD } else { NEW };
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
            })
        };

        let mut comparable = 0_u64;
        let mut mismatches = 0_u64;
        for _ in 0..ROUNDS {
            let Ok(mapped) = MappedText::open(&path, LIMIT) else {
                continue;
            };
            // Only a generation the path still describes can be compared
            // without racing the writer a second time.
            if !mapped.still_matches() {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            // The read is a second observation of the path: if the writer moved
            // it on during the read, this sample describes neither generation.
            if current_identity(&path) != Some(mapped.identity()) {
                continue;
            }
            comparable += 1;
            if bytes != mapped.as_str().as_bytes() {
                mismatches += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().expect("the replacement writer stops");

        assert!(
            comparable > 0,
            "the race never produced a comparable generation, so the test would \
             prove nothing"
        );
        assert_eq!(
            mismatches, 0,
            "a mapping answered `still_matches` while its bytes came from the \
             generation the replacement removed ({mismatches} of {comparable} \
             comparable samples)"
        );
    }

    #[test]
    fn a_deleted_generation_stays_readable_until_its_last_reference_goes() {
        let (dir, path) = fixture("delete.ets", "deleted but mapped");
        let mapped = MappedText::open(&path, 1024).expect("map");
        std::fs::remove_file(&path).expect("delete the file");
        drop(dir);

        assert!(!mapped.still_matches());
        assert!(!mapped.is_safe_to_read());
        assert_eq!(
            mapped.as_str(),
            "deleted but mapped",
            "the mapping still holds the inode"
        );
    }

    #[test]
    fn the_page_fault_line_reports_availability_not_a_substitute() {
        match PageFaults::current() {
            Some(faults) => {
                assert!(faults.minor + faults.major > 0, "this test has faulted");
            }
            None => {
                // A platform without a resource-usage provider is a documented
                // unavailability, never a zero.
            }
        }
    }
}
