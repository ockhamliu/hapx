//! The impure input operations a project load performs, behind one seam.
//!
//! [`LoaderIo`] is the only interface through which loading code reads file
//! text or lists a directory. Production uses [`FsLoaderIo`] — with the
//! `project::discover`/`project::model` manifest readers, the only code in the
//! crate that touches `std::fs` outside test modules — while [`MemLoaderIo`]
//! serves hermetic fixtures and records every operation a load performs.
//!
//! Semantic queries never call these methods directly: they read the frozen
//! [`Inputs`](super::Inputs) one load transaction produced, and a provider is
//! consulted only when an input is missing (see
//! [`LayeredView`](super::LayeredView)). That keeps `std::fs` out of every
//! query path and makes the reads a load performs observable to the caller
//! that supplied the provider.

use std::collections::{BTreeMap, BinaryHeap};
use std::fmt::{Debug, Display};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::text::{
    BackingDecision, BackingLedger, BackingPolicy, FileText, MappedFile, OwnedReason,
};

/// The largest text one input file may hold: 64 MiB (67,108,864 bytes).
///
/// This is the boundary every provider read is measured against, and it is a
/// **fixed invariant of the input model, not a tunable resource policy**. Two
/// reasons, in order of weight:
///
/// * **The text model cannot represent more.** Every position this crate
///   carries is a [`text_size::TextSize`], i.e. a `u32` byte offset
///   (`text::LineIndex`'s line starts, every `TextRange`, every lexer token).
///   A file past `u32::MAX` bytes wraps those conversions, and a wrapped line
///   start makes `LineIndex::line_text`/`position` slice at the wrong offsets —
///   a panic or a wrong answer rather than a refusal. The cap is what makes
///   every conversion on an input's text exact, and the assertion below is what
///   makes that a property of the build: a configuration could be raised past
///   `u32::MAX`, which would re-open exactly the truncation this cap closes.
/// * **A single file cannot be materialised without bound.** A hostile or
///   merely huge project can hold a multi-gigabyte source file; without a cap
///   the first read of it allocates that much before anything can object.
///
/// # Why 64 MiB
///
/// The number is chosen against the crate's own boundaries and against what
/// real inputs look like:
///
/// * **Room to spare over any real source file.** ArkTS/TypeScript sources in
///   this repository's fixtures are kilobytes; the largest generated
///   declarations an SDK ships are single-digit megabytes. 64 MiB is more than
///   an order of magnitude above the largest plausible input, so the cap cannot
///   refuse a healthy project — while the 4096 files
///   [`LoadBudget`](crate::analysis::loader::LoadBudget) allows still bound a
///   load's *count* of reads independently.
/// * **Small against the parse cache.** The cross-request parse cache is
///   [`DEFAULT_PARSE_CACHE_BYTES`](crate::analysis::query::DEFAULT_PARSE_CACHE_BYTES)
///   (256 MiB), so one input is at most a quarter of the cache's whole budget,
///   and a cache entry is never the thing that makes the process resident set
///   unbounded.
/// * **Far below the model's ceiling.** `64 MiB = 2^26` leaves 6 bits of
///   headroom below `u32::MAX` for the arithmetic that follows an offset — a
///   line start is `offset + 1`, a line count is at most the byte count, and
///   both are exact for any text within the cap.
///
/// # Where it is enforced
///
/// Two boundaries create every text this crate's `u32` model represents, and
/// both ask [`within_input_limit`], so a raised or lowered cap cannot leave one
/// of them behind:
///
/// * **The loader seam**, for text read from a provider:
///   [`LoaderIo::file_size`] lets a caller (the loader's memo) refuse an
///   oversized file **before** its content is read at all;
///   [`FsLoaderIo::read_text`] reads **with a limit** rather than trusting a
///   size that was true a moment ago (at most `MAX_INPUT_FILE_BYTES + 1` bytes
///   are ever materialised, so a file that grows between the size question and
///   the read cannot make the read allocate the whole file);
///   [`SeamMemo::read_text`] re-checks the text a provider returned, so a
///   provider that ignores the cap cannot publish oversized text into the
///   input store; and [`read_bytes_within_limit`] is the one bounded content
///   read of the crate, used by the production provider and by the project
///   manifest readers (the crate's other `std::fs` callers).
/// * **The notification boundary**, for text sent by a client
///   (`server::dispatch`): a `textDocument/didOpen` whose text is past the cap
///   is refused before a document is built, and a `didChange` whose *result*
///   would cross it is refused whole by
///   [`Document::apply_changes`](crate::text::Document::apply_changes) — an
///   editor overlay is text this server holds and publishes as an input (on
///   save, and by the published-inputs view), so it is held to the same limit.
///
/// See [`InputError::oversized`] for the refusal itself and the seam's
/// *Choosing an [`InputError`] variant* section for why it is not absence.
pub const MAX_INPUT_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Whether `bytes` bytes of text are within the per-file input limit
/// ([`MAX_INPUT_FILE_BYTES`]).
///
/// The crate's one spelling of the bound, asked by the loader seam, by
/// [`Document::apply_changes`](crate::text::Document::apply_changes) and by the
/// notification boundary, so the cap cannot mean one number in one route and
/// another in the next. Plain integer comparison on purpose: the seam also
/// asks it about a *reported* file size, which can exceed `usize` on a 32-bit
/// host before any content is read.
pub const fn within_input_limit(bytes: u64) -> bool {
    bytes <= MAX_INPUT_FILE_BYTES
}

/// The cap keeps every byte offset of an input inside the `u32` the text model
/// uses. Compile-time, so a raised cap fails the build where the model's
/// assumption is made rather than at a wrapped line start much later.
const _: () = assert!(MAX_INPUT_FILE_BYTES < u32::MAX as u64);

/// The entries one provider **page** of a directory retains by default: 4,096,
/// the same order as the loader's per-load file budget.
///
/// This is a **page size**, not the loader's cumulative
/// [`LoadBudget`](crate::analysis::loader::LoadBudget): it bounds what one
/// [`LoaderIo::read_dir`] call materialises, while the budget bounds how many
/// pages, listings and file reads one load performs. A directory past the limit
/// keeps the lexicographically-smallest names and reports
/// [`DirListing::truncated`](DirListing::truncated) on a **single-shot** read,
/// which the loader folds into
/// [`LoadReport::truncated`](crate::analysis::loader::LoadReport::truncated) —
/// so a truncated enumeration is never mistaken for a complete one. The
/// loader's own walks page such a directory completely instead
/// ([`LoaderIo::read_dir_page`]), so the bound costs a provider round trip, not
/// completeness.
///
/// The number is deliberately well above every real directory this crate
/// reads (the opt-in DevEco SDK's widest declaration area is a few hundred
/// entries), so it cannot refuse a healthy project while still making a hostile
/// or merely huge directory finite.
pub const DEFAULT_DIR_ENTRY_LIMIT: usize = 4096;

/// The bytes one load's [`SeamMemo`] may retain in directory candidate
/// snapshots.
///
/// A candidate snapshot ([`DirSnapshot`]) is built only when a directory is
/// paged: it holds the paths one enumeration already visited, so later pages
/// slice the same observation instead of rescanning the directory. The budget
/// bounds the **retained** candidates of a whole load, not one page: a load that
/// walks thousands of directories normally retains nothing, because a directory
/// whose enumeration completes on its first page releases its candidates
/// immediately.
///
/// The default covers the widest directory the declared project range can
/// realistically enumerate (the hermetic 10,000-entry fixture costs well under
/// one MiB) with room for concurrent pages. A directory whose candidates do not
/// fit — or a load whose budget is already spent — falls back to the streaming
/// page algorithm, which is slower but answers exactly the same pages and never
/// reports a truncation for the fallback.
pub const DEFAULT_DIR_SNAPSHOT_BUDGET_BYTES: usize = 32 * 1024 * 1024;

/// The bytes one directory's candidate snapshot may retain.
///
/// A wider directory is paged with the streaming algorithm instead of being
/// cached: one pathological directory cannot spend a whole load's
/// [`DEFAULT_DIR_SNAPSHOT_BUDGET_BYTES`], and the fallback is a performance
/// choice, never a completeness one.
pub const MAX_DIR_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;

/// The per-path allocation overhead the candidate accounting charges on top of
/// a path's own bytes and its [`PathBuf`] slot.
///
/// The number is an estimate, not a measurement: allocators round small path
/// buffers up (two words of metadata is the common conservative shape), and the
/// budget must over-charge rather than under-charge to stay an upper bound.
const DIR_SNAPSHOT_PATH_OVERHEAD: usize = 16;

/// Read a file's content, refusing anything past [`MAX_INPUT_FILE_BYTES`]
/// **without materialising more than a byte past it**.
///
/// The read is bounded (`take(MAX_INPUT_FILE_BYTES + 1)`), and that is the
/// deliberate choice over "stat first, then read": a size answer is true only
/// for the instant it is taken, while a bounded read caps the allocation
/// whatever the file does afterwards. The size question is still asked first —
/// when the provider can answer it, an oversized file costs one
/// [`std::fs::metadata`] call and zero content bytes — but the bound is the
/// read itself.
///
/// This is also the shared entry the project's manifest readers use, so the
/// crate's `std::fs` callers all read through one bounded path.
pub fn read_bytes_within_limit(file: &Path) -> Result<Vec<u8>, InputError> {
    use std::io::Read;

    if let Some(size) = FsPathSize::of(file)
        && !within_input_limit(size)
    {
        return Err(InputError::oversized(file, size));
    }
    let handle = std::fs::File::open(file).map_err(|err| fs_error(file, err))?;
    let mut bytes = Vec::new();
    handle
        .take(MAX_INPUT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| fs_error(file, err))?;
    if !within_input_limit(bytes.len() as u64) {
        return Err(InputError::oversized(file, bytes.len() as u64));
    }
    Ok(bytes)
}

/// The size question one path answers without reading its content:
/// `Some(bytes)` for a regular file, `None` for anything else (a directory, a
/// device, a dangling symlink) and for a path whose metadata cannot be read.
///
/// It is a private helper of the bounded read and of [`FsLoaderIo`] so both ask
/// the question the same way; a caller that needs the public capability uses
/// [`LoaderIo::file_size`].
struct FsPathSize;

impl FsPathSize {
    fn of(file: &Path) -> Option<u64> {
        let metadata = std::fs::metadata(file).ok()?;
        metadata.is_file().then_some(metadata.len())
    }
}

/// Why an input could not be read.
///
/// Which variant a provider picks is part of the input model, not a message:
/// see the *Choosing an [`InputError`] variant* section of [`LoaderIo`]. In
/// short, [`NotFound`](Self::NotFound) means "the provider answered that this
/// path is absent (or is not the requested kind, e.g. a file read as a
/// directory)" and is the only variant a caller may publish as absence;
/// [`Unreadable`](Self::Unreadable) is "the provider could not answer", which
/// is no evidence of absence at all. An oversized file is [`Unreadable`] —
/// see [`oversized`](Self::oversized).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputError {
    /// The path does not exist, or does not exist as the requested kind (a
    /// missing directory, a file read as a directory, ...).
    NotFound { path: PathBuf },
    /// The path exists but could not be read (permissions, invalid UTF-8, a
    /// directory read as text, an injected fixture failure, a file past
    /// [`MAX_INPUT_FILE_BYTES`], ...).
    Unreadable { path: PathBuf, message: String },
    /// The path was read but its text is not the document it claims to be: a
    /// project manifest whose syntax does not parse.
    ///
    /// Distinct from [`Unreadable`](Self::Unreadable) on purpose. The bytes
    /// arrived — the provider answered — so this is not a provider failure; the
    /// content is wrong. And it is emphatically not
    /// [`NotFound`](Self::NotFound): the file is there, and a caller that
    /// published the parse failure as absence would withdraw a manifest the
    /// project has.
    ///
    /// It is a **load failure**, because a manifest is the only place the names
    /// it declares come from: a closure planned without them cannot be shown to
    /// be the project's, so the load must say so rather than publish a table
    /// that is quietly short.
    InvalidManifest { path: PathBuf, reason: String },
}

impl InputError {
    pub fn not_found(path: impl Into<PathBuf>) -> InputError {
        InputError::NotFound { path: path.into() }
    }

    pub fn unreadable(path: impl Into<PathBuf>, message: impl Into<String>) -> InputError {
        InputError::Unreadable {
            path: path.into(),
            message: message.into(),
        }
    }

    /// The refusal one manifest whose text does not parse is answered with
    /// (see [`InvalidManifest`](Self::InvalidManifest)).
    pub fn invalid_manifest(path: impl Into<PathBuf>, reason: impl Into<String>) -> InputError {
        InputError::InvalidManifest {
            path: path.into(),
            reason: reason.into(),
        }
    }

    /// The refusal one file past [`MAX_INPUT_FILE_BYTES`] is answered with.
    ///
    /// It is [`Unreadable`](Self::Unreadable) and deliberately **not**
    /// [`NotFound`](Self::NotFound): the path exists as a file — the provider
    /// answered exactly that when it reported the size — and the store may
    /// already hold an older text for it, so publishing the refusal as an
    /// absent input would withdraw a file the project has. The seam's contract
    /// (`LoaderIo`'s *Choosing an [`InputError`] variant*) puts "the provider
    /// could not answer" in `Unreadable`, and "the file is too large for this
    /// server to hold" is that: no evidence about anything but the size.
    ///
    /// `size` is the size **the provider observed**: the file's length when the
    /// size could be asked without reading it, otherwise the number of bytes
    /// read before the bounded read stopped at the limit (always larger than
    /// the limit, never the whole file). The message carries both numbers so a
    /// reader of a load report learns what was refused and why.
    pub fn oversized(path: impl Into<PathBuf>, size: u64) -> InputError {
        InputError::unreadable(
            path,
            format!(
                "the file is larger than the {MAX_INPUT_FILE_BYTES}-byte per-file input limit \
                 ({size} bytes observed)"
            ),
        )
    }

    pub fn path(&self) -> &Path {
        match self {
            InputError::NotFound { path }
            | InputError::Unreadable { path, .. }
            | InputError::InvalidManifest { path, .. } => path,
        }
    }

    pub fn is_not_found(&self) -> bool {
        matches!(self, InputError::NotFound { .. })
    }
}

impl Display for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InputError::NotFound { path } => {
                write!(f, "{} does not exist", path.display())
            }
            InputError::Unreadable { path, message } => {
                write!(f, "{} could not be read: {message}", path.display())
            }
            InputError::InvalidManifest { path, reason } => {
                write!(f, "{} is not a valid manifest: {reason}", path.display())
            }
        }
    }
}

impl std::error::Error for InputError {}

/// One directory level, or one page of it, split by entry kind and sorted by
/// file name.
///
/// The kind follows symlinks, exactly like the `Path::is_file`/`Path::is_dir`
/// probes the pre-seam implementation used: a symlink to a file is a file, a
/// symlink to a directory is a directory, and a dangling symlink is neither
/// (it lands in [`other`](Self::other) and therefore never satisfies
/// [`InputView::is_file`]). Sorting makes a listing independent of the order
/// the operating system returns entries in.
///
/// # The retention contract
///
/// A provider is asked for at most `limit` entries and keeps the
/// **lexicographically-smallest** names, whatever order the backing store
/// returns them in; [`retained`](Self::retained) never exceeds that limit. The
/// retained set is therefore a stable sorted prefix.
///
/// # A page versus a truncation
///
/// Since a limit is a **page size**, not the end of the answer:
/// [`LoaderIo::read_dir_page`] returns the smallest `limit` entries strictly
/// after a [`DirCursor`] and a `next` cursor while entries remain, so a
/// directory wider than one page is enumerated over as many pages as it takes.
/// A page boundary is *not* truncation, and a page's
/// [`truncated`](Self::truncated) is `false` unless the provider genuinely
/// cannot continue (a `limit == 0` page on a non-empty directory is the one
/// such case).
///
/// [`truncated`](Self::truncated) keeps its meaning on the
/// **single-shot** answer: [`LoaderIo::read_dir`] folds a live continuation
/// into `truncated == true`, so an existing caller that asked once and got a
/// prefix still cannot read it as the whole directory. [`SeamMemo`] merges the
/// pages it fetched into one accumulated listing and reports
/// `truncated == true` for as long as that accumulation is incomplete — a
/// caller must treat a truncated listing as a *prefix*, never as the whole
/// directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirListing {
    pub files: Vec<PathBuf>,
    pub dirs: Vec<PathBuf>,
    /// Entries that are neither a regular file nor a directory when symlinks
    /// are followed: dangling symlinks, sockets, FIFOs, devices.
    pub other: Vec<PathBuf>,
    /// Whether the provider dropped at least one entry because of the
    /// requested retention limit.
    ///
    /// On a **single-shot** listing ([`LoaderIo::read_dir`]), `false` means
    /// every entry the backing store held is in this listing; `true` means
    /// this is the stable smallest `limit`-entry prefix and the rest was never
    /// retained. On a **page** ([`LoaderIo::read_dir_page`]) it is `false`
    /// across a page boundary — [`DirPage::next`] carries the continuation —
    /// and `true` only when the provider genuinely cannot continue.
    ///
    /// It is deliberately **not** an error: the listing is usable, and the
    /// truncation travels beside it (into
    /// [`LoadReport::truncated`](crate::analysis::loader::LoadReport::truncated)
    /// and, through it, the completeness signal) so no caller can read the
    /// prefix as the whole directory.
    truncated: bool,
}

impl DirListing {
    /// Build a complete listing; each group is sorted by file name (then full
    /// path), and [`truncated`](Self::truncated) is `false`.
    pub fn new(files: Vec<PathBuf>, dirs: Vec<PathBuf>, other: Vec<PathBuf>) -> DirListing {
        let mut listing = DirListing {
            files,
            dirs,
            other,
            truncated: false,
        };
        listing.sort();
        listing
    }

    /// Build a listing the provider already knows is a truncated prefix.
    pub fn new_truncated(
        files: Vec<PathBuf>,
        dirs: Vec<PathBuf>,
        other: Vec<PathBuf>,
    ) -> DirListing {
        let mut listing = DirListing {
            files,
            dirs,
            other,
            truncated: true,
        };
        listing.sort();
        listing
    }

    /// Whether the provider dropped at least one entry
    /// (see [`truncated`](Self::truncated), the field's documentation).
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// The number of entries this listing retained; never more than the limit
    /// the provider was asked for.
    pub fn retained(&self) -> usize {
        self.len()
    }

    /// Whether `name` is listed as a file.
    pub fn has_file(&self, name: &str) -> bool {
        self.files
            .iter()
            .any(|file| file.file_name().and_then(|name| name.to_str()) == Some(name))
    }

    /// Whether `name` is listed as a directory.
    pub fn has_dir(&self, name: &str) -> bool {
        self.dirs
            .iter()
            .any(|dir| dir.file_name().and_then(|name| name.to_str()) == Some(name))
    }

    /// Whether `name` is listed as **any** kind of entry — a file, a directory,
    /// or an entry whose kind could not be probed.
    ///
    /// The question an exact-spelling rule asks about a *path segment*: it wants
    /// to know whether this directory really holds an entry under this name,
    /// without caring which kind, because the segment's kind is decided by the
    /// candidate it belongs to. [`has_file`](Self::has_file) and
    /// [`has_dir`](Self::has_dir) each answer half of it, and a caller that
    /// combined them would still miss the third group — so the whole question
    /// has one spelling here.
    pub fn has_entry(&self, name: &str) -> bool {
        let listed = |entries: &[PathBuf]| {
            entries
                .iter()
                .any(|entry| entry.file_name().and_then(|name| name.to_str()) == Some(name))
        };
        listed(&self.files) || listed(&self.dirs) || listed(&self.other)
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.dirs.is_empty() && self.other.is_empty()
    }

    pub fn len(&self) -> usize {
        self.files.len() + self.dirs.len() + self.other.len()
    }

    /// Sort each group by file name (then full path).
    pub fn sort(&mut self) {
        sort_by_file_name(&mut self.files);
        sort_by_file_name(&mut self.dirs);
        sort_by_file_name(&mut self.other);
    }

    /// Reduce this listing to the `limit` lexicographically-smallest entries,
    /// setting [`truncated`](Self::truncated) when anything was dropped.
    ///
    /// This is the same retention contract [`FsLoaderIo`] streams from the
    /// filesystem, applied to a listing a provider already holds whole
    /// ([`MemLoaderIo`]'s store): the retained set is the stable smallest
    /// `limit`-entry prefix, whatever order the entries were registered in,
    /// and each group stays sorted by file name. A listing already within the
    /// limit is left untouched (including its `truncated` flag).
    fn retain_smallest(&mut self, limit: usize) {
        if self.len() <= limit {
            return;
        }
        let mut all: Vec<(PathBuf, EntryKind)> = Vec::with_capacity(self.len());
        all.extend(self.files.drain(..).map(|path| (path, EntryKind::File)));
        all.extend(self.dirs.drain(..).map(|path| (path, EntryKind::Dir)));
        all.extend(self.other.drain(..).map(|path| (path, EntryKind::Other)));
        all.sort_by(|(a, _), (b, _)| file_name_order(a, b));
        all.truncate(limit);
        for (path, kind) in all {
            match kind {
                EntryKind::File => self.files.push(path),
                EntryKind::Dir => self.dirs.push(path),
                EntryKind::Other => self.other.push(path),
            }
        }
        self.sort();
        self.truncated = true;
    }

    /// Drop every entry not **strictly after** `after` under
    /// [`file_name_order`].
    ///
    /// The in-memory counterpart of the filesystem provider's cursor filter:
    /// [`MemLoaderIo`]'s store holds the whole listing, so a page is that
    /// listing filtered to the entries a cursor has not already returned.
    fn drop_through(&mut self, after: &DirCursor) {
        let keep = |paths: &mut Vec<PathBuf>| {
            paths.retain(|path| file_name_order(path, after.path()) == std::cmp::Ordering::Greater);
        };
        keep(&mut self.files);
        keep(&mut self.dirs);
        keep(&mut self.other);
    }

    /// The lexicographically-largest retained entry under [`file_name_order`],
    /// or `None` for an empty listing. It is the entry a continuation cursor
    /// names.
    fn last_entry(&self) -> Option<&PathBuf> {
        self.files
            .iter()
            .chain(&self.dirs)
            .chain(&self.other)
            .max_by(|a, b| file_name_order(a, b))
    }

    /// Turn this **whole** listing into a [`DirPage`] for a provider that
    /// already holds it (see [`LoaderIo::read_dir_page`]).
    ///
    /// The listing is first filtered to the entries strictly after `after`,
    /// then reduced to the smallest `limit`; when that dropped entries the page
    /// carries a continuation cursor instead of a truncation, except at
    /// `limit == 0`, where no page can ever advance and the answer is the
    /// provider's honest "I cannot continue".
    fn into_page(mut self, limit: usize, after: Option<&DirCursor>) -> DirPage {
        if let Some(after) = after {
            self.drop_through(after);
        }
        self.retain_smallest(limit);
        let more = self.truncated;
        let next = if more && limit > 0 {
            self.last_entry().cloned().map(DirCursor)
        } else {
            None
        };
        // A page boundary is not truncation: only a zero-size page on a
        // directory that still holds entries is genuinely unrecoverable.
        self.truncated = more && limit == 0;
        DirPage {
            listing: self,
            next,
        }
    }
}

/// The strict lower bound of a directory page: the point in a directory's
/// [`file_name_order`] a provider must resume *after*.
///
/// It names the last entry of the previous page, but it is not a promise that
/// the entry still exists: a provider compares entry names against it, so a
/// cursor for an entry deleted between pages simply selects the entries that
/// follow where it was. Ordering is the directory's own total order (file
/// name, then full path), which [`file_name_order`] implements; a cursor is
/// only ever *compared for identity* against the cursor a page answers (to
/// detect a stalled provider), never ordered, so it does not implement `Ord`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirCursor(PathBuf);

impl DirCursor {
    /// The resume point at `path` (see the type's documentation; a caller
    /// normally takes a cursor from [`DirPage::next`] rather than building
    /// one).
    pub fn new(path: impl Into<PathBuf>) -> DirCursor {
        DirCursor(path.into())
    }

    /// The path this cursor was built from.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

/// One page of a directory enumeration, as a [`LoaderIo`] provider answers it.
///
/// `listing` holds the lexicographically-smallest `limit` entries **strictly
/// after** the requested cursor, each group sorted by file name; `next` is the
/// continuation cursor while entries remain, and `None` once the provider has
/// proved the directory exhausted there. A page boundary is not truncation:
/// [`listing.truncated()`](DirListing::truncated) is `false` across one and
/// `true` only when the provider genuinely cannot continue (a `limit == 0`
/// page on a non-empty directory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirPage {
    pub listing: DirListing,
    /// The resume token for the next page, or `None` when the directory is
    /// exhausted at this page.
    pub next: Option<DirCursor>,
}

impl DirPage {
    /// A page the provider has proved is the directory's **last** one.
    pub fn complete(listing: DirListing) -> DirPage {
        DirPage {
            listing,
            next: None,
        }
    }

    /// The single-shot answer: a live continuation is a truncation
    fn into_single_shot(mut self) -> DirListing {
        let truncated = self.next.is_some() || self.listing.truncated();
        self.listing.truncated = truncated;
        self.listing
    }
}

/// One directory's complete candidate list, as a provider enumerated it, for
/// paging one observation more than once.
///
/// [`LoaderIo::read_dir_page_snapshot`] answers one of these when the provider
/// can enumerate a directory once and let the caller page it, instead of
/// rescanning the backing store for every page. The list holds **paths only**: no entry
/// kind is probed while it is built, and the entries are not sorted until a page
/// after the first asks for the directory's total order. A first page therefore
/// costs one enumeration pass plus the bounded selection the streaming algorithm
/// already performs — not a second scan and not a full sort.
///
/// # It is an observation, not a live directory
///
/// The snapshot is built once and never refreshed, so every page of one
/// enumeration round describes the directory as the provider saw it when the
/// round started. That is the scope of the cache: [`SeamMemo`] owns the
/// snapshot for one load, and a new load asks the
/// provider again. A file created between two pages is not observed by this
/// round; a file deleted between two pages is skipped when the provider probes
/// it, so it is never resurrected as an [`other`](DirListing::other) entry. The
/// snapshot is emphatically not a filesystem watch and claims nothing about
/// mutations after it was built.
///
/// Every page re-checks the directory itself and treats a kind probe that fails
/// for anything other than a missing entry as a page failure: a permission or
/// I/O change after the enumeration makes the next page fail and the memo keep
/// its prefix, exactly as the streaming rescans do. It is never silently
/// classified as [`other`](DirListing::other) and the directory is never
/// declared complete.
///
/// Providers that answer [`LoaderIo::read_dir_page_snapshot`] build one of
/// these and answer [`LoaderIo::read_dir_page_from`] from the same value; the
/// default page implementation re-enumerates `dir`, which is correct but loses
/// the cache.
#[derive(Debug)]
pub struct DirSnapshot {
    dir: PathBuf,
    state: Mutex<SnapshotState>,
}

#[derive(Debug)]
struct SnapshotState {
    /// The entries the provider enumerated, each exactly once. The order is the
    /// provider's until a page after the first sorts it by
    /// [`file_name_order`].
    paths: Vec<PathBuf>,
    sorted: bool,
}

impl DirSnapshot {
    /// A snapshot of `dir` holding `paths` exactly as the provider enumerated
    /// them (any order, no duplicates).
    ///
    /// The provider is the one authority on what its entries are; this
    /// constructor deliberately does not sort, probe or deduplicate them, so a
    /// first page never pays for work the streaming algorithm would not do.
    pub fn new(dir: PathBuf, paths: Vec<PathBuf>) -> DirSnapshot {
        DirSnapshot {
            dir,
            state: Mutex::new(SnapshotState {
                paths,
                sorted: false,
            }),
        }
    }

    /// The directory this snapshot enumerates.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The number of entries the snapshot holds.
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .expect("directory snapshot lock")
            .paths
            .len()
    }

    /// Whether the snapshot holds no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The bytes this snapshot retains under a conservative model: a
    /// [`PathBuf`] slot for each entry with room for the vector's growth, each
    /// path's own bytes, a fixed per-path allocation allowance
    /// ([`DIR_SNAPSHOT_PATH_OVERHEAD`]), and the snapshot's own header.
    ///
    /// The model is deliberately independent of the allocator's actual
    /// capacity: a builder that charged the same formula can prove it never
    /// retained more than its budget, so a reader of the number gets the same
    /// bound the memo enforces. It over-charges small vectors (a minimum of
    /// four slots and a factor-two growth allowance) rather than under-charge.
    pub fn accounted_bytes(&self) -> usize {
        let state = self.state.lock().expect("directory snapshot lock");
        let path_bytes: usize = state.paths.iter().map(|path| path.as_os_str().len()).sum();
        snapshot_accounted_bytes(state.paths.len(), path_bytes)
    }

    /// One page of the snapshot: the smallest `limit` entries strictly after
    /// `after`, grouped and sorted, with `next` naming the continuation exactly
    /// as [`LoaderIo::read_dir_page`] defines it.
    ///
    /// `probe` answers an entry's kind, `Ok(None)` when the entry no longer
    /// exists, and an [`InputError`] when its kind cannot be determined (a
    /// permission error, an I/O error). A vanished entry is skipped on a resume
    /// page and classified as [`other`](DirListing::other) on the first page,
    /// which is what the streaming provider answers in the same race: the first
    /// page already enumerated the entry, so its disappearance is a failed kind
    /// probe rather than evidence the enumeration missed it. A probe error fails
    /// the whole page: a cache may not turn an unreadable entry into `other` and
    /// then claim the directory complete.
    ///
    /// This is the paging implementation a provider wraps in
    /// [`LoaderIo::read_dir_page_from`] after checking the directory itself;
    /// the first page selects without sorting the whole candidate list, and the
    /// order is materialised only when a later page asks for it.
    pub fn page(
        &self,
        limit: usize,
        after: Option<&DirCursor>,
        mut probe: impl FnMut(&Path) -> Result<Option<EntryKind>, InputError>,
    ) -> Result<DirPage, InputError> {
        let mut state = self.state.lock().expect("directory snapshot lock");
        match after {
            None => page_first(&state.paths, limit, &mut probe),
            Some(after) => {
                if !state.sorted {
                    sort_by_file_name(&mut state.paths);
                    state.sorted = true;
                }
                page_after(&state.paths, after, limit, &mut probe)
            }
        }
    }
}

/// The conservative byte charge of a candidate list of `entries` paths holding
/// `path_bytes` bytes of path text.
///
/// The slot count is `max(4, 2 * entries)` so it covers the vector's growth
/// without depending on the allocator's exact capacity, and every slot carries
/// [`DIR_SNAPSHOT_PATH_OVERHEAD`] for the per-path allocation.
fn snapshot_accounted_bytes(entries: usize, path_bytes: usize) -> usize {
    let slots = entries.saturating_mul(2).max(4);
    std::mem::size_of::<DirSnapshot>()
        + slots * (std::mem::size_of::<PathBuf>() + DIR_SNAPSHOT_PATH_OVERHEAD)
        + path_bytes
}

/// The answer of [`LoaderIo::read_dir_page_snapshot`]: one enumeration's first
/// page, plus the candidate list when the caller's budget held it.
#[derive(Debug, Clone)]
pub enum DirPageSnapshot {
    /// The provider retained the candidates and the caller may page them with
    /// [`LoaderIo::read_dir_page_from`].
    Cached {
        snapshot: Arc<DirSnapshot>,
        page: DirPage,
    },
    /// The provider built the first page but did not retain the candidates:
    /// they did not fit the caller's byte budget (or the page has no
    /// continuation, which the caller discovers from `page.next`). The page is
    /// the streaming algorithm's answer and later pages take
    /// [`LoaderIo::read_dir_page`].
    Uncached { page: DirPage, entries: usize },
}

impl DirPageSnapshot {
    /// The first page, whichever arm this is.
    pub fn page(&self) -> &DirPage {
        match self {
            DirPageSnapshot::Cached { page, .. } | DirPageSnapshot::Uncached { page, .. } => page,
        }
    }

    /// The entries the single enumeration visited.
    pub fn entries(&self) -> usize {
        match self {
            DirPageSnapshot::Cached { snapshot, .. } => snapshot.len(),
            DirPageSnapshot::Uncached { entries, .. } => *entries,
        }
    }
}

/// Collects candidate paths for one enumeration while charging them against a
/// byte budget.
///
/// The builder is the whole memory bound of a first page: it stops collecting
/// as soon as the next path would exceed the budget, releases everything it
/// collected, and lets the caller finish the page from its own bounded
/// selection. The charge uses [`snapshot_accounted_bytes`]'s formula, so a
/// finished snapshot's [`DirSnapshot::accounted_bytes`] never exceeds what the
/// builder was given.
struct SnapshotBuilder {
    dir: PathBuf,
    budget: usize,
    path_bytes: usize,
    paths: Vec<PathBuf>,
    overflowed: bool,
}

impl SnapshotBuilder {
    fn new(dir: PathBuf, budget: usize) -> SnapshotBuilder {
        SnapshotBuilder {
            dir,
            budget,
            path_bytes: 0,
            paths: Vec::new(),
            overflowed: false,
        }
    }

    /// Charge and keep `path`, or stop collecting for good when it does not fit.
    fn push(&mut self, path: PathBuf) {
        if self.overflowed {
            return;
        }
        let entries = self.paths.len() + 1;
        let charge = snapshot_accounted_bytes(entries, self.path_bytes + path.as_os_str().len());
        if charge > self.budget {
            // Release the candidates now: the first page continues from the
            // caller's bounded selection, so nothing here is worth keeping.
            self.paths = Vec::new();
            self.path_bytes = 0;
            self.overflowed = true;
            return;
        }
        self.path_bytes += path.as_os_str().len();
        self.paths.push(path);
    }

    /// The retained candidates, or `None` when the budget stopped collection.
    fn finish(self) -> Option<Arc<DirSnapshot>> {
        if self.overflowed || self.paths.is_empty() {
            return None;
        }
        Some(Arc::new(DirSnapshot::new(self.dir, self.paths)))
    }
}

/// One candidate's index, ordered by its path's [`file_name_order`], so the
/// first page can keep a max-heap of at most `limit` indices instead of sorting
/// or cloning every path.
#[derive(Clone, Copy)]
struct CandidateIndex<'a> {
    paths: &'a [PathBuf],
    index: usize,
}

impl PartialEq for CandidateIndex<'_> {
    fn eq(&self, other: &CandidateIndex<'_>) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for CandidateIndex<'_> {}

impl PartialOrd for CandidateIndex<'_> {
    fn partial_cmp(&self, other: &CandidateIndex<'_>) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CandidateIndex<'_> {
    fn cmp(&self, other: &CandidateIndex<'_>) -> std::cmp::Ordering {
        file_name_order(&self.paths[self.index], &other.paths[other.index])
    }
}

/// The first page of a candidate list: keep a max-heap of the smallest `limit`
/// entry **indices** (the streaming algorithm's bounded selection, without
/// cloning or sorting the whole list), then sort and clone only that page.
///
/// The full order is needed only when a second page is requested, which is why
/// this function leaves the list unsorted. The heap holds at most `limit`
/// indices, so the first page visits every candidate once at constant extra
/// memory beyond the snapshot itself.
fn page_first(
    paths: &[PathBuf],
    limit: usize,
    probe: &mut impl FnMut(&Path) -> Result<Option<EntryKind>, InputError>,
) -> Result<DirPage, InputError> {
    let len = paths.len();
    let more = len > limit;
    let mut retained: Vec<(PathBuf, EntryKind)> = Vec::new();
    if limit > 0 {
        let mut kept: BinaryHeap<CandidateIndex<'_>> = BinaryHeap::new();
        for index in 0..len {
            let candidate = CandidateIndex { paths, index };
            if kept.len() < limit {
                kept.push(candidate);
            } else if kept.peek().is_some_and(|largest| candidate < *largest) {
                kept.pop();
                kept.push(candidate);
            }
        }
        let mut order: Vec<usize> = kept.into_iter().map(|candidate| candidate.index).collect();
        order.sort_by(|left, right| file_name_order(&paths[*left], &paths[*right]));
        for index in order {
            let path = paths[index].clone();
            // A first page keeps the streaming provider's classification for an
            // entry that vanished after enumeration: the probe answers `None`,
            // so it lands in `other` rather than being silently dropped. A
            // probe failure is not `other` and fails the page.
            let kind = probe(&path)?.unwrap_or(EntryKind::Other);
            retained.push((path, kind));
        }
    }
    let listing = listing_from_entries(retained);
    let next = if more && limit > 0 {
        listing.last_entry().cloned().map(DirCursor)
    } else {
        None
    };
    Ok(DirPage {
        listing: DirListing {
            truncated: more && limit == 0,
            ..listing
        },
        next,
    })
}

/// One page after a cursor over an ordered candidate list: slice from the
/// cursor, probe the kinds the page actually returns, and skip entries that no
/// longer exist.
///
/// The list is already sorted, so the cursor is located by binary search and the
/// page costs `O(log entries + limit)` path copies, with one kind probe per
/// entry the page returns (and one existence probe for an entry that has
/// vanished).
fn page_after(
    paths: &[PathBuf],
    after: &DirCursor,
    limit: usize,
    probe: &mut impl FnMut(&Path) -> Result<Option<EntryKind>, InputError>,
) -> Result<DirPage, InputError> {
    let start = paths
        .partition_point(|path| file_name_order(path, after.path()) != std::cmp::Ordering::Greater);
    if limit == 0 {
        // Nothing can be retained, so one candidate past the cursor already
        // proves the page cannot advance; that is the streaming provider's one
        // genuinely unrecoverable page.
        let more = start < paths.len();
        return Ok(DirPage {
            listing: DirListing {
                truncated: more,
                ..DirListing::default()
            },
            next: None,
        });
    }
    let mut retained: Vec<(PathBuf, EntryKind)> = Vec::new();
    let mut index = start;
    while index < paths.len() && retained.len() < limit {
        let path = &paths[index];
        if let Some(kind) = probe(path)? {
            retained.push((path.clone(), kind));
        }
        index += 1;
    }
    // `index < paths.len()` means the page stopped because it was full while
    // candidates remained: a continuation exists even if the next candidate
    // later turns out to have vanished (the next page then answers empty and
    // terminal, which completes the same enumeration).
    let more = index < paths.len();
    let listing = listing_from_entries(retained);
    let next = if more {
        listing.last_entry().cloned().map(DirCursor)
    } else {
        None
    };
    Ok(DirPage { listing, next })
}

/// Split already-ordered `(path, kind)` pairs into a page listing, preserving
/// the order inside each group.
fn listing_from_entries(entries: Vec<(PathBuf, EntryKind)>) -> DirListing {
    let mut listing = DirListing::default();
    for (path, kind) in entries {
        match kind {
            EntryKind::File => listing.files.push(path),
            EntryKind::Dir => listing.dirs.push(path),
            EntryKind::Other => listing.other.push(path),
        }
    }
    listing
}

/// One provider page as [`SeamMemo`] merged it into a directory's accumulated
/// enumeration (see [`SeamMemo::read_dir_page`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirPageStep {
    /// The entries this page **added** to the accumulated listing (not the
    /// accumulation itself), each group sorted. Their
    /// [`truncated()`](DirListing::truncated) is the page's own hard-truncation
    /// fact.
    pub page: DirListing,
    /// Whether the memo must be asked again to finish the directory.
    pub more: bool,
}

impl DirPageStep {
    /// A terminal step that added nothing: the directory is already complete,
    /// hard-truncated, or its listing failed.
    fn done() -> DirPageStep {
        DirPageStep {
            page: DirListing::default(),
            more: false,
        }
    }
}

/// Total order by file name (then by full path, so the order is total).
fn file_name_order(a: &Path, b: &Path) -> std::cmp::Ordering {
    a.file_name().cmp(&b.file_name()).then_with(|| a.cmp(b))
}

/// Sort by file name (then by full path, so the order is total).
pub(crate) fn sort_by_file_name(paths: &mut [PathBuf]) {
    paths.sort_by(|a, b| file_name_order(a, b));
}

/// Stream `paths` and retain the `limit` lexicographically-smallest names
/// **strictly after** `after`.
///
/// The whole scan is consumed — an arbitrary backing-store order gives no
/// early stopping rule for a *smallest*-prefix guarantee — but at most `limit`
/// paths are retained at once: the max-heap holds the smallest names seen so
/// far and is the only storage the scan grows. Entries at or before the cursor
/// were already answered by an earlier page and are skipped, so they neither
/// count against the limit nor set the continuation flag. `limit == 0` retains
/// nothing and stops at the first entry it would have to drop (nothing can be
/// retained, so one entry already proves the page cannot advance). An entry
/// the store cannot even report as a path is `paths`' error and fails the
/// listing.
///
/// The second value is "entries beyond the retained prefix remain": the page's
/// continuation fact, **not** a truncation. The retained prefix is empty and
/// the flag is `true` exactly when `limit == 0` met an entry past the cursor,
/// which is the one page that can never continue.
fn retain_smallest(
    paths: impl Iterator<Item = Result<PathBuf, InputError>>,
    limit: usize,
    after: Option<&DirCursor>,
) -> Result<(Vec<PathBuf>, bool), InputError> {
    let mut kept: BinaryHeap<PathBuf> = BinaryHeap::new();
    let mut more = false;
    for path in paths {
        let path = path?;
        // Entries are compared by name against the cursor: the heap's own
        // (full-path) order agrees with `file_name_order` inside one
        // directory, and the cursor filter makes the two spellings of "after"
        // the same question.
        if let Some(after) = after
            && file_name_order(&path, after.path()) != std::cmp::Ordering::Greater
        {
            continue;
        }
        if kept.len() < limit {
            kept.push(path);
        } else if limit == 0 {
            more = true;
            break;
        } else if kept.peek().is_some_and(|largest| &path < largest) {
            kept.pop();
            kept.push(path);
            more = true;
        } else {
            more = true;
        }
    }
    Ok((kept.into_sorted_vec(), more))
}

/// The stable lookup key of an input path: a rooted spelling is preserved
/// exactly, while a relative or drive-relative spelling is made absolute with
/// [`std::path::absolute`] (no IO and no symlink resolution). A symlinked path
/// keeps its own lexical identity.
pub fn path_key(path: &Path) -> PathBuf {
    let path = crate::text::normalize_path_spelling(path);
    if path.has_root() {
        path
    } else {
        std::path::absolute(&path).unwrap_or(path)
    }
}

/// The impure operations a load performs: reading one file's text, listing
/// one directory, and answering a file's size without reading it.
///
/// Implementations must be deterministic for a fixed backing store, must never
/// panic on a missing or unreadable path (they report [`InputError`]), and must
/// be safe to share across the analysis threads.
///
/// # The size contract
///
/// No implementation may return text larger than [`MAX_INPUT_FILE_BYTES`]:
/// `read_text` refuses such a file with [`InputError::oversized`] instead. That
/// cap is not a resource preference but the precondition of the `u32` offset
/// model every position in this crate is spelled in ([`MAX_INPUT_FILE_BYTES`]
/// has the argument), and the read path enforces it independently of
/// [`file_size`]: the production provider reads **with a limit**, and
/// [`SeamMemo`] re-checks the text a provider returned, so a provider that
/// ignores the cap cannot publish oversized text into the input store.
///
/// # The listing contract
///
/// No implementation may materialise a whole directory before a bound applies.
/// [`read_dir_page`](Self::read_dir_page) takes the caller's page `limit` and
/// keeps only the lexicographically-smallest names strictly after the caller's
/// cursor, so a single very wide directory costs bounded memory at the seam
/// itself rather than after the fact, and is still enumerated **completely**
/// when the caller follows the continuation cursor page by page. The single
/// answer carries [`DirListing::truncated`] when anything was dropped, and that
/// fact must survive every memo and transaction layer to the loader's report.
/// The boundary values are pinned in each method's own contract.
///
/// # Choosing an [`InputError`] variant
///
/// The variant is part of the input model, not a message: [`SeamView::answer_dir`]
/// turns [`InputError::NotFound`] into [`DirAnswer::Missing`] — knowledge a
/// caller may publish as an absent input — and every other error into
/// [`DirAnswer::Unavailable`], which is no evidence of absence at all. A path
/// that exists but is **not a directory** (a file, a device, a FIFO) is
/// therefore [`InputError::NotFound`], never [`InputError::Unreadable`]: the
/// resolver ladder probes `<candidate>/index.ets` beneath paths that may be
/// existing files (`import './x.ets'`), and classifying that answer as
/// "unavailable" would ledger a healthy project's load as a failure and make
/// `input_completeness` incomplete forever
/// (`R1-EXPLICIT-EXTENSION-LADDER-FAILURE`). [`FsLoaderIo`] derives this from
/// the OS error kind (`ErrorKind::NotADirectory` is a `NotFound`);
/// [`MemLoaderIo`] answers it for a registered file directly.
///
/// A file past [`MAX_INPUT_FILE_BYTES`] is the case that must travel as
/// [`InputError::Unreadable`] (built by [`InputError::oversized`]): the path
/// **exists** — the size answer is proof of that — so the refusal must never
/// travel as [`NotFound`](InputError::NotFound), which every caller reads as
/// evidence of absence. Its consequence is the honest one for a read that
/// could not happen: the path lands in
/// [`LoadReport::failures`](crate::analysis::loader::LoadReport::failures) (not
/// in `removed`, and never in the transaction's absent inputs), so
/// [`InputCompleteness::failures`](crate::analysis::snapshot::InputCompleteness::failures)
/// counts it and no whole-project answer may claim completeness over the
/// project it belongs to.
pub trait LoaderIo: Debug + Send + Sync {
    /// A provider-owned content generation, without reading content. `None`
    /// disables cross-load reuse; equal tokens must identify unchanged bytes.
    /// Wrappers must delegate this capability rather than invent revisions.
    fn file_version(&self, _file: &Path) -> Option<[u8; 32]> {
        None
    }

    /// The byte length of `file`, when the provider can report it **without
    /// reading the file's content**.
    ///
    /// `Some(bytes)` is the size a text read of this path would see; `None`
    /// means the provider cannot answer cheaply — the path is not a regular
    /// file (a directory, a device, a dangling symlink), or this provider has
    /// no metadata to consult.
    ///
    /// This is a *capability*, never an answer about what a path is: it exists
    /// so a caller can refuse a file past [`MAX_INPUT_FILE_BYTES`] **before**
    /// any of its content is read ([`SeamMemo::read_text`] does exactly that),
    /// and a `None` must send the caller to [`read_text`](Self::read_text),
    /// which is the only method that answers with the seam's [`InputError`]
    /// discrimination. A caller must not turn a `None` — or a size it dislikes
    /// for a path that is within the limit — into an error of its own.
    ///
    /// The default answers `None`, which is honest for any provider: it says
    /// "ask `read_text`" rather than inventing a size. Providers that can
    /// answer without reading should override it ([`FsLoaderIo`] uses
    /// `metadata`, [`MemLoaderIo`] its own map), because the earlier refusal is
    /// what keeps an oversized file from being read at all.
    fn file_size(&self, _file: &Path) -> Option<u64> {
        None
    }

    /// The canonical spelling of `dir` — absolute, symlinks resolved — when the
    /// provider can answer it.
    ///
    /// One bounded question asked at the **loader boundary**, once per model
    /// build, never from a query: `SdkModel` records the answer so it can
    /// recognize its own declarations when the process was handed a symlinked
    /// (or otherwise non-canonical) root while a client spells the same tree
    /// canonically. Symlink resolution is exactly the one thing a lexical path
    /// comparison cannot do without touching the filesystem, which is why the
    /// answer is taken here and frozen into the model rather than asked during
    /// a request.
    ///
    /// The default answers `None`, which is honest for every provider that does
    /// not resolve paths: it says "I have no second spelling for this
    /// directory" rather than inventing one, and it keeps every hermetic load
    /// free of filesystem calls. [`FsLoaderIo`] answers
    /// [`std::fs::canonicalize`] and falls back to `None` when it fails (a
    /// missing directory, a self-referential link).
    fn canonical_dir(&self, _dir: &Path) -> Option<PathBuf> {
        None
    }

    /// Whether a text read of `file` is already in flight through this loader.
    ///
    /// A caller that is deciding whether to read a small probe file can use
    /// this to avoid waiting behind another consumer's read. The default says
    /// no: a provider without a shared read flight never blocks a second read.
    fn input_is_reading(&self, _file: &Path) -> bool {
        false
    }

    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError>;

    /// A **bounded binary read** of `file`: at most `limit` bytes, returned
    /// without a UTF-8 requirement.
    ///
    /// This is the one read a media-resource preview needs — an image is not
    /// text — and like every other content read it happens at the loader
    /// boundary, never inside a query. The caller passes its own bound so a
    /// huge file is refused before its content is materialised.
    ///
    /// The default is honest for a text-only provider: it reads the text and
    /// answers its bytes, refusing a text past `limit`. [`FsLoaderIo`]
    /// overrides it with a real binary read (`std::fs::File::take`); a provider
    /// that only has text still serves SVG previews through this default,
    /// while a raster image fails the UTF-8 read and simply has no preview.
    ///
    /// `Err(InputError::Unreadable)` for a file that exists but is larger than
    /// `limit`; `Err(InputError::NotFound)` when the provider has no such file.
    fn read_bytes(&self, file: &Path, limit: usize) -> Result<Arc<[u8]>, InputError> {
        let text = self.read_text(file)?;
        if text.len() > limit {
            return Err(InputError::unreadable(
                file,
                format!("{} bytes exceeds the {limit}-byte read bound", text.len()),
            ));
        }
        Ok(Arc::from(text.as_bytes()))
    }

    /// The target of a symbolic link at `path`, when `path` is one.
    ///
    /// A loader-boundary capability, like [`file_size`](Self::file_size) and
    /// [`canonical_dir`](Self::canonical_dir): the watch environment identity
    /// hashes a toolchain-selection link's target, and that question is asked
    /// once per environment, never from a query. The default answers `None` for
    /// every provider that has no links; [`FsLoaderIo`] answers
    /// [`std::fs::read_link`] and also `None` for a missing path or a regular
    /// file.
    fn read_link(&self, _path: &Path) -> Option<PathBuf> {
        None
    }

    /// The text **generation** of `file`: [`read_text`](Self::read_text)
    /// for every provider that owns its bytes, and a
    /// [`FileText::from_mapped`] generation for a provider that maps them.
    ///
    /// The default is the honest one for any provider that reads:
    /// [`read_text`](Self::read_text) runs and its `Arc<str>` becomes the
    /// generation, with no second copy. A provider that can establish a safe
    /// read-only mapping overrides it ([`MappedLoaderIo`] does), and the
    /// generator reaches the frozen inputs, the parser and the line index
    /// through the same [`FileText`] handle either way — there is no second
    /// text currency.
    ///
    /// The seam's size contract is unchanged and is enforced above this method
    /// ([`SeamMemo::read_file_text`]); a provider that maps must answer a
    /// generation of the same bytes `read_text` would have.
    fn read_file_text(&self, file: &Path) -> Result<FileText, InputError> {
        self.read_text(file).map(FileText::from_shared)
    }

    /// The backing policy this provider maps under, when it maps at all.
    ///
    /// This is a **reporting capability**, not a read: it answers the policy
    /// value the provider was constructed with, so a runtime-statistics
    /// document can name the selected mode instead of inferring it from counts
    /// A provider that does not map answers `None`; that is the
    /// honest default, because an unwrapped provider has no policy to state.
    fn backing_policy(&self) -> Option<&BackingPolicy> {
        None
    }

    /// The owned/mapped accounting this provider keeps, when it maps.
    ///
    /// A plain counter read behind the ledger's own lock, never a query or a
    /// provider read. [`MappedLoaderIo`] answers its ledger; every other
    /// provider answers `None`, which a report states as "no mapped backing was
    /// installed" rather than as a zero measurement.
    fn backing_ledger(&self) -> Option<Arc<BackingLedger>> {
        None
    }

    /// One page of `dir`, resuming **strictly after** `after`.
    ///
    /// The provider keeps the **lexicographically-smallest** `limit` entries
    /// greater than `after` under [`file_name_order`], whatever order the
    /// backing store enumerates them in, so each page is a stable sorted
    /// segment rather than whichever entries happened to come first.
    /// [`DirPage::next`] is the continuation cursor — the last retained
    /// entry — while entries remain, and `None` once the provider has proved
    /// the directory exhausted at this page. Following `next` until it is
    /// `None` enumerates the whole directory in ascending order, one page at a
    /// time, with only one page retained at once.
    ///
    /// A page boundary is **not** a truncation: `listing.truncated()` is
    /// `false` across one, so a caller that follows the cursor never mistakes a
    /// page for the whole directory and never sees a false incompleteness. It
    /// is `true` only when the provider genuinely cannot continue.
    ///
    /// The boundary and degenerate cases are part of the contract and are
    /// pinned by tests:
    ///
    /// * an **empty** directory answers an empty page with `next == None`;
    /// * a cursor **at or after** the last entry answers an empty page with
    ///   `next == None` (the directory is exhausted there);
    /// * a cursor that is **not a present entry** is a strict lower bound: the
    ///   page holds the smallest entries that follow where the cursor names,
    ///   which is what makes an entry deleted between pages harmless;
    /// * `limit == 0` answers nothing and cannot advance: on an empty
    ///   (post-cursor) directory it is an empty page with `next == None`; on a
    ///   directory that still holds an entry past the cursor it is an empty
    ///   page with `truncated == true` and `next == None` — the one genuinely
    ///   unrecoverable page;
    /// * fewer than `limit` entries past the cursor answer them all with
    ///   `next == None`; exactly `limit` entries also answer `next == None`
    ///   (the provider consumed the directory to prove it); more than `limit`
    ///   answer the smallest `limit` with `next == Some(cursor of the last)`;
    /// * a directory the provider cannot open is [`InputError`] as before, and
    ///   no partial listing is answered; an entry the provider cannot report
    ///   fails the page the same way. A directory that **disappears between
    ///   pages** is [`InputError::NotFound`] on the page that discovers it, and
    ///   a provider I/O error mid-enumeration is the same kind of failure;
    ///   [`SeamMemo`] keeps the pages it already merged and reports the
    ///   directory truncated from then on;
    /// * entry kinds follow symlinks ([`DirListing`]), and an entry whose kind
    ///   cannot be probed lands in [`DirListing::other`].
    ///
    /// A provider need not be stateful or efficient at random access: with
    /// [`read_dir_page_snapshot`](Self::read_dir_page_snapshot) answering `None` (the default),
    /// [`FsLoaderIo`] rescans the directory once per page and retains only that
    /// page, which trades `ceil(entries / limit)` directory reads for the
    /// constant memory bound the retention contract requires. A provider that
    /// **can** answer a snapshot lets [`SeamMemo`] spend one enumeration per
    /// directory per load instead of one per page.
    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError>;

    /// One enumeration of `dir` that answers its first page **and**, when the
    /// caller has budget, the candidate list later pages slice.
    ///
    /// `budget_bytes` is the most the provider may retain in the candidate
    /// list. The provider enumerates once, builds the first page with the same
    /// bounded selection as [`read_dir_page`](Self::read_dir_page), and
    /// collects entry **paths** while charging them against `budget_bytes` with
    /// a conservative model ([`DirSnapshot::accounted_bytes`]). When the next
    /// path would exceed the budget, it must stop collecting and release what it
    /// collected, then finish the first page from its bounded selection — never
    /// rescan and never retain more than `budget_bytes`. It answers
    /// [`DirPageSnapshot::Uncached`] in that case; `Ok(None)` means the provider
    /// cannot enumerate a directory once at all (the default), and the caller
    /// takes the streaming page.
    ///
    /// The first page and the candidates must describe the **same**
    /// enumeration: a provider may not answer a page it did not derive from the
    /// scan that produced the candidates. Before answering, it re-checks that
    /// the directory still exists, is a directory, and is still readable, so a
    /// directory removed between the enumeration and the page is
    /// [`InputError::NotFound`] and one that lost its read permission is
    /// [`InputError::Unreadable`], rather than an empty or `other` page.
    ///
    /// Errors are the enumeration's own, exactly as
    /// [`read_dir_page`](Self::read_dir_page) reports them: an unreadable or
    /// missing directory is an [`InputError`], and a mid-enumeration I/O error
    /// fails the answer the same way. A provider must not answer a partial page
    /// or a partial candidate list beside an error, and an entry whose kind
    /// probe fails with anything other than "no longer exists" fails the answer
    /// (a permission error is not [`other`](DirListing::other)).
    fn read_dir_page_snapshot(
        &self,
        dir: &Path,
        limit: usize,
        budget_bytes: usize,
    ) -> Result<Option<DirPageSnapshot>, InputError> {
        let _ = (dir, limit, budget_bytes);
        Ok(None)
    }

    /// One page read from `snapshot` instead of a fresh enumeration of its
    /// directory (see [`read_dir_page_snapshot`](Self::read_dir_page_snapshot)).
    ///
    /// The page has exactly the contract of
    /// [`read_dir_page`](Self::read_dir_page) — the smallest `limit` entries
    /// strictly after `after`, one kind probe per returned entry, `truncated`
    /// only on the one unrecoverable page — and the snapshot supplies the
    /// candidate list so the provider only probes the page's entries. A
    /// directory that disappeared after the snapshot was taken is still
    /// [`InputError::NotFound`] on the page that discovers it, an entry deleted
    /// between pages is skipped rather than resurrected, and a kind probe that
    /// fails for any reason other than "the entry no longer exists" fails the
    /// page instead of being classified as [`other`](DirListing::other).
    fn read_dir_page_from(
        &self,
        snapshot: &DirSnapshot,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.read_dir_page(snapshot.dir(), limit, after)
    }

    /// The listing of `dir`, bounded to at most `limit` retained entries — the
    /// **single-shot** answer, kept exactly as defined it.
    ///
    /// This is [`read_dir_page`](Self::read_dir_page) for the first page with a
    /// live continuation mapped to `truncated == true`: a caller that asks once
    /// and gets a prefix must treat it as a prefix, never as the whole
    /// directory. A caller that needs the whole directory asks
    /// [`read_dir_page`](Self::read_dir_page) again with the page's cursor.
    ///
    /// The provider keeps the **lexicographically-smallest** `limit` names,
    /// whatever order the backing store enumerates them in, so the answer is a
    /// stable sorted prefix rather than whichever entries happened to come
    /// first. [`DirListing::truncated`] reports whether entries were dropped;
    /// it is `true` exactly when the directory held more than `limit` entries.
    ///
    /// The boundary values are part of the contract and are pinned by tests:
    ///
    /// * `limit == 0` on a non-empty directory retains nothing and reports
    ///   `truncated == true`; on an **empty** directory it retains nothing and
    ///   reports `truncated == false` (nothing was dropped);
    /// * exactly `limit` entries report `truncated == false`;
    /// * `limit + 1` entries retain the smallest `limit` and report
    ///   `truncated == true`;
    /// * a directory the provider cannot open is [`InputError`] as before, and
    ///   no partial listing is answered; an entry the provider cannot report
    ///   fails the listing the same way;
    /// * entry kinds follow symlinks ([`DirListing`]), and an entry whose kind
    ///   cannot be probed lands in [`DirListing::other`].
    fn read_dir(&self, dir: &Path, limit: usize) -> Result<DirListing, InputError> {
        Ok(self.read_dir_page(dir, limit, None)?.into_single_shot())
    }
}

/// A shared provider is itself a provider.
///
/// The server stores its loader as `Arc<dyn LoaderIo>`, and the mapped
/// decorator needs to wrap that value without knowing the concrete type
/// (`MappedLoaderIo<Arc<dyn LoaderIo>>`). Delegating here keeps every method's
/// contract exactly the inner provider's, including the two reporting
/// capabilities: an `Arc` does not add a policy or a ledger of its own.
impl<T: LoaderIo + ?Sized> LoaderIo for Arc<T> {
    fn file_version(&self, file: &Path) -> Option<[u8; 32]> {
        self.as_ref().file_version(file)
    }

    fn file_size(&self, file: &Path) -> Option<u64> {
        self.as_ref().file_size(file)
    }

    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        self.as_ref().read_text(file)
    }

    fn read_bytes(&self, file: &Path, limit: usize) -> Result<Arc<[u8]>, InputError> {
        self.as_ref().read_bytes(file, limit)
    }

    fn read_file_text(&self, file: &Path) -> Result<FileText, InputError> {
        self.as_ref().read_file_text(file)
    }

    fn backing_policy(&self) -> Option<&BackingPolicy> {
        self.as_ref().backing_policy()
    }

    fn backing_ledger(&self) -> Option<Arc<BackingLedger>> {
        self.as_ref().backing_ledger()
    }

    fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
        self.as_ref().canonical_dir(dir)
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.as_ref().read_dir_page(dir, limit, after)
    }

    fn read_dir_page_snapshot(
        &self,
        dir: &Path,
        limit: usize,
        budget_bytes: usize,
    ) -> Result<Option<DirPageSnapshot>, InputError> {
        self.as_ref()
            .read_dir_page_snapshot(dir, limit, budget_bytes)
    }

    fn read_dir_page_from(
        &self,
        snapshot: &DirSnapshot,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.as_ref().read_dir_page_from(snapshot, limit, after)
    }

    fn read_dir(&self, dir: &Path, limit: usize) -> Result<DirListing, InputError> {
        self.as_ref().read_dir(dir, limit)
    }
}

/// The production provider: the single `std::fs` reader behind the seam.
#[derive(Debug, Default, Clone, Copy)]
pub struct FsLoaderIo;

impl LoaderIo for FsLoaderIo {
    fn file_version(&self, _file: &Path) -> Option<[u8; 32]> {
        // Portable metadata is not a content generation. Even Unix filesystems
        // may have coarse timestamps; observation snapshots own reuse instead.
        None
    }

    /// `metadata` answers for a regular file without reading its content; a
    /// directory, a device or a dangling symlink answers `None`, and so does a
    /// path whose metadata cannot be read (a missing one) — the read that
    /// follows is what reports *why*.
    fn file_size(&self, file: &Path) -> Option<u64> {
        FsPathSize::of(file)
    }

    /// The default's `read_link` implementation for the production provider.
    fn read_link(&self, path: &Path) -> Option<PathBuf> {
        std::fs::read_link(path).ok()
    }

    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        // Non-UTF-8 files are "unreadable", not a panic: a project file the
        // editor cannot decode must not take the loader down. The read is
        // bounded by `MAX_INPUT_FILE_BYTES` (`read_bytes_within_limit`), so a
        // file past the limit is refused without its content being
        // materialised — and a file that grows while it is being read cannot
        // outgrow the bound either.
        let bytes = read_bytes_within_limit(file)?;
        let text = String::from_utf8(bytes)
            .map_err(|err| InputError::unreadable(file, format!("not valid UTF-8: {err}")))?;
        Ok(Arc::from(text))
    }

    fn read_bytes(&self, file: &Path, limit: usize) -> Result<Arc<[u8]>, InputError> {
        use std::io::Read;

        // Ask the metadata question first: an oversized file costs no content
        // bytes, exactly like [`read_bytes_within_limit`]'s early refusal.
        if let Some(size) = FsPathSize::of(file)
            && size > limit as u64
        {
            return Err(InputError::unreadable(
                file,
                format!("{size} bytes exceeds the {limit}-byte read bound"),
            ));
        }
        let handle = std::fs::File::open(file).map_err(|err| fs_error(file, err))?;
        let mut bytes = Vec::new();
        handle
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| fs_error(file, err))?;
        if bytes.len() > limit {
            return Err(InputError::unreadable(
                file,
                format!("more than {limit} bytes"),
            ));
        }
        Ok(Arc::from(bytes))
    }

    /// [`std::fs::canonicalize`], or `None` when the path has no canonical
    /// spelling (it does not exist, or a link loop prevents resolution).
    fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(dir).ok()
    }

    /// One bounded page of `dir` (see [`LoaderIo::read_dir_page`] for the
    /// contract).
    ///
    /// The scan is **streamed**: a max-heap holds the smallest `limit` names
    /// strictly after the cursor, and the whole directory is never
    /// materialised, however wide it is — a page costs memory proportional to
    /// the entries it retains, not to the directory's width. This is the
    /// fallback path: [`SeamMemo`] normally pages a directory from one
    /// [`read_dir_page_snapshot`](Self::read_dir_page_snapshot), and falls back here when it has no
    /// cached candidates (a budget stop, a disabled cache, or a provider that
    /// cannot enumerate).
    ///
    /// Entry kinds follow symlinks (`Path::is_dir`/`Path::is_file`
    /// semantics); an entry whose kind cannot be probed lands in
    /// [`DirListing::other`], which keeps a dangling symlink out of `files`.
    /// Only the retained page is probed, so a very wide directory costs at most
    /// `limit` kind probes per page rather than one per entry.
    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        fs_read_dir_page(dir, limit, after, None, None)
    }

    /// One enumeration of `dir`, with paths only.
    ///
    /// The production answer is the one place the directory is read for a whole
    /// multi-page enumeration. Kinds are probed later, per page, by
    /// [`read_dir_page_from`](Self::read_dir_page_from).
    fn read_dir_page_snapshot(
        &self,
        dir: &Path,
        limit: usize,
        budget_bytes: usize,
    ) -> Result<Option<DirPageSnapshot>, InputError> {
        fs_read_dir_page_snapshot(dir, limit, budget_bytes, None, None)
    }

    /// One page sliced from a cached enumeration.
    ///
    /// The directory itself is re-checked with `metadata`, so a directory
    /// removed between pages still fails the page with [`InputError::NotFound`];
    /// its entries are not re-enumerated.
    fn read_dir_page_from(
        &self,
        snapshot: &DirSnapshot,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        fs_page_from_snapshot(snapshot, limit, after, None)
    }
}

/// The directory work a [`RecordingFsLoaderIo`] observed.
///
/// The three counts are the attribution the performance evidence
/// needs, and each is measured at the real boundary rather than inferred from a
/// page count:
///
/// * `opens` — enumeration passes: attempts to open a directory iterator for a
///   scan, successful or not;
/// * `checks` — readability checks (`read_dir` opened and at most one entry
///   read from a throwaway handle, then dropped), one before every page of a
///   cached enumeration;
/// * `entries` — entries the iterator yielded, one per visited entry (the
///   enumeration breadth, not the page size);
/// * `probes` — entries whose kind the provider probed (`metadata` followed by
///   the un-followed check that distinguishes a vanished entry from a dangling
///   link).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirScanCounts {
    pub opens: usize,
    pub checks: usize,
    pub entries: usize,
    pub probes: usize,
}

/// The recording seam of the production filesystem provider.
///
/// [`RecordingFsLoaderIo`] runs the same `std::fs` code as [`FsLoaderIo`] and
/// counts what that code does, so a benchmark can compare the streaming
/// algorithm with the candidate-snapshot cache over one fixture, one provider
/// and one workload. It is not a separate implementation: both providers call
/// the same free functions and differ only in whether a counter is passed.
#[derive(Debug, Default)]
pub struct FsScanCounters {
    per_dir: Mutex<BTreeMap<PathBuf, DirScanCounts>>,
}

impl FsScanCounters {
    /// Nothing recorded yet.
    pub fn new() -> FsScanCounters {
        FsScanCounters::default()
    }

    /// The counts recorded for `dir`.
    pub fn counts(&self, dir: &Path) -> DirScanCounts {
        self.per_dir
            .lock()
            .expect("directory scan counter lock")
            .get(dir)
            .copied()
            .unwrap_or_default()
    }

    /// The counts recorded across every directory.
    pub fn totals(&self) -> DirScanCounts {
        self.per_dir
            .lock()
            .expect("directory scan counter lock")
            .values()
            .fold(DirScanCounts::default(), |total, counts| DirScanCounts {
                opens: total.opens + counts.opens,
                checks: total.checks + counts.checks,
                entries: total.entries + counts.entries,
                probes: total.probes + counts.probes,
            })
    }

    /// Forget every recorded count.
    pub fn reset(&self) {
        self.per_dir
            .lock()
            .expect("directory scan counter lock")
            .clear();
    }

    fn record(&self, dir: &Path, add: impl FnOnce(&mut DirScanCounts)) {
        add(self
            .per_dir
            .lock()
            .expect("directory scan counter lock")
            .entry(dir.to_path_buf())
            .or_default());
    }
}

/// A [`FsLoaderIo`] that records the directory work it performs.
///
/// Every non-directory operation is [`FsLoaderIo`]'s own; the directory
/// operations are the same functions with the counters attached. A benchmark
/// therefore measures the production algorithm with no test-only copy of it.
#[derive(Debug, Default)]
pub struct RecordingFsLoaderIo {
    counters: FsScanCounters,
    fail_after_entries: Option<usize>,
}

impl RecordingFsLoaderIo {
    pub fn new() -> RecordingFsLoaderIo {
        RecordingFsLoaderIo::default()
    }

    /// Make the next directory enumeration fail with
    /// [`InputError::Unreadable`] after visiting `entries` entries.
    ///
    /// This is the recording seam's iterator-failure injection: it exercises
    /// the production `std::fs` loop's mid-enumeration path without a second
    /// implementation, so a test can prove no partial page or candidate list is
    /// published.
    pub fn failing_after_entries(mut self, entries: usize) -> RecordingFsLoaderIo {
        self.fail_after_entries = Some(entries);
        self
    }

    /// The counts this provider recorded.
    pub fn counters(&self) -> &FsScanCounters {
        &self.counters
    }
}

impl LoaderIo for RecordingFsLoaderIo {
    fn file_size(&self, file: &Path) -> Option<u64> {
        FsLoaderIo.file_size(file)
    }

    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        FsLoaderIo.read_text(file)
    }

    fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
        FsLoaderIo.canonical_dir(dir)
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        fs_read_dir_page(
            dir,
            limit,
            after,
            Some(&self.counters),
            self.fail_after_entries,
        )
    }

    fn read_dir_page_snapshot(
        &self,
        dir: &Path,
        limit: usize,
        budget_bytes: usize,
    ) -> Result<Option<DirPageSnapshot>, InputError> {
        fs_read_dir_page_snapshot(
            dir,
            limit,
            budget_bytes,
            Some(&self.counters),
            self.fail_after_entries,
        )
    }

    fn read_dir_page_from(
        &self,
        snapshot: &DirSnapshot,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        fs_page_from_snapshot(snapshot, limit, after, Some(&self.counters))
    }
}

/// The streaming page implementation shared by [`FsLoaderIo`] and
/// [`RecordingFsLoaderIo`] (see [`LoaderIo::read_dir_page`]).
fn fs_read_dir_page(
    dir: &Path,
    limit: usize,
    after: Option<&DirCursor>,
    counters: Option<&FsScanCounters>,
    fail_after_entries: Option<usize>,
) -> Result<DirPage, InputError> {
    if let Some(counters) = counters {
        counters.record(dir, |counts| counts.opens += 1);
    }
    let entries = std::fs::read_dir(dir).map_err(|err| fs_error(dir, err))?;
    let mut visited = 0usize;
    let paths = entries.map(|entry| {
        visited += 1;
        if let Some(counters) = counters {
            counters.record(dir, |counts| counts.entries += 1);
        }
        if fail_after_entries == Some(visited) {
            return Err(InputError::unreadable(
                dir,
                "injected directory iterator failure",
            ));
        }
        entry
            .map(|entry| entry.path())
            .map_err(|err| fs_error(dir, err))
    });
    let (retained, more) = retain_smallest(paths, limit, after)?;
    let mut classified: Vec<(PathBuf, EntryKind)> = Vec::with_capacity(retained.len());
    for path in &retained {
        if let Some(counters) = counters {
            counters.record(dir, |counts| counts.probes += 1);
        }
        // The streaming path uses the same fail-closed classification as the
        // cached path: a permission or I/O error fails the page instead of
        // becoming `other`, while a dangling link or symlink loop (the entry
        // exists, following it does not) keeps the existing `other` answer.
        let kind = fs_entry_kind(path)?.unwrap_or(EntryKind::Other);
        classified.push((path.clone(), kind));
    }
    let listing = listing_from_entries(classified);
    let DirListing {
        files, dirs, other, ..
    } = listing;
    // `retained` is ascending under `file_name_order` (all entries share
    // one parent, so the heap's full-path order is that order), so its last
    // element is the continuation point. A `limit == 0` page retains
    // nothing and cannot name one: it is the one genuinely unrecoverable
    // page, and it answers `truncated == true` instead of a cursor.
    let next = if more && limit > 0 {
        retained.last().cloned().map(DirCursor)
    } else {
        None
    };
    Ok(DirPage {
        listing: DirListing {
            files,
            dirs,
            other,
            truncated: more && limit == 0,
        },
        next,
    })
}

/// The production first page and candidate list from one `read_dir` pass,
/// collected under `budget` (see [`LoaderIo::read_dir_page_snapshot`]).
///
/// The bounded selection and the candidate collection share the single
/// enumeration. When the next candidate would exceed `budget`, the builder
/// releases what it collected and the scan continues with the heap only, so a
/// directory far wider than the budget never materialises its paths.
fn fs_read_dir_page_snapshot(
    dir: &Path,
    limit: usize,
    budget: usize,
    counters: Option<&FsScanCounters>,
    fail_after_entries: Option<usize>,
) -> Result<Option<DirPageSnapshot>, InputError> {
    if budget == 0 {
        return Ok(None);
    }
    if let Some(counters) = counters {
        counters.record(dir, |counts| counts.opens += 1);
    }
    let entries = std::fs::read_dir(dir).map_err(|err| fs_error(dir, err))?;
    let mut kept: BinaryHeap<PathBuf> = BinaryHeap::new();
    let mut builder = SnapshotBuilder::new(dir.to_path_buf(), budget);
    let mut more = false;
    let mut visited = 0usize;
    for entry in entries {
        if let Some(counters) = counters {
            counters.record(dir, |counts| counts.entries += 1);
        }
        visited += 1;
        if fail_after_entries == Some(visited) {
            return Err(InputError::unreadable(
                dir,
                "injected directory iterator failure",
            ));
        }
        let path = entry.map_err(|err| fs_error(dir, err))?.path();
        if limit == 0 {
            // One entry already proves this page cannot advance; there is
            // nothing to retain and no candidate list worth collecting.
            more = true;
            break;
        }
        if kept.len() < limit {
            kept.push(path.clone());
        } else {
            more = true;
            if kept.peek().is_some_and(|largest| &path < largest) {
                kept.pop();
                kept.push(path.clone());
            }
        }
        builder.push(path);
    }
    // A page may not present an observation of a directory whose entries the
    // process can no longer read. The read-only check runs after the scan so
    // the page and the candidates still describe the enumeration they came
    // from; it opens and drops the directory without visiting an entry.
    verify_dir_readable(dir, counters)?;
    let retained = kept.into_sorted_vec();
    let mut classified: Vec<(PathBuf, EntryKind)> = Vec::with_capacity(retained.len());
    for path in &retained {
        if let Some(counters) = counters {
            counters.record(dir, |counts| counts.probes += 1);
        }
        // The page was just enumerated, so a vanished entry keeps the streaming
        // provider's `other` classification; a probe **failure** fails the
        // answer instead of masquerading as `other`.
        let kind = fs_entry_kind(path)?.unwrap_or(EntryKind::Other);
        classified.push((path.clone(), kind));
    }
    let listing = listing_from_entries(classified);
    let next = if more && limit > 0 {
        listing.last_entry().cloned().map(DirCursor)
    } else {
        None
    };
    let page = DirPage {
        listing: DirListing {
            truncated: more && limit == 0,
            ..listing
        },
        next,
    };
    let snapshot = if limit > 0 { builder.finish() } else { None };
    Ok(Some(match snapshot {
        Some(snapshot) => DirPageSnapshot::Cached { snapshot, page },
        None => DirPageSnapshot::Uncached {
            page,
            entries: visited,
        },
    }))
}

/// The production page implementation over a cached snapshot (see
/// [`DirSnapshot::page`]).
///
/// The directory is re-checked on **every** page, including the first: a
/// directory that was removed, replaced by a file, or lost its **read**
/// permission between the enumeration and the page is `NotFound`/`Unreadable`,
/// never an `other`-classified or complete page. The check opens the directory
/// read-only, reads at most one name and drops the handle, because `metadata`
/// does not verify the permission that governs enumeration and an `r--`/no-`x`
/// directory can be opened while its entries cannot be read. Kind
/// probes are fallible for the same reason: a permission or I/O error fails the
/// page instead of becoming `other`, so the cache cannot turn an unreadable
/// entry into a complete result.
fn fs_page_from_snapshot(
    snapshot: &DirSnapshot,
    limit: usize,
    after: Option<&DirCursor>,
    counters: Option<&FsScanCounters>,
) -> Result<DirPage, InputError> {
    verify_dir_readable(snapshot.dir(), counters)?;
    snapshot.page(limit, after, |path| {
        if let Some(counters) = counters {
            counters.record(snapshot.dir(), |counts| counts.probes += 1);
        }
        fs_entry_kind(path)
    })
}

/// Re-check that `dir` is a directory the process can still **read**.
///
/// Opening and dropping the directory handle is the cheapest check of the
/// permission that actually governs enumeration. `metadata` is not enough: on
/// Unix, execute permission lets the process stat a directory that has lost its
/// read bit, so the first `read_dir` that fails is on the next page — exactly
/// the silent completion this check must prevent. The handle is never iterated,
/// so the enumeration count of a round is unchanged; the check is counted
/// separately in [`DirScanCounts::checks`].
fn verify_dir_readable(dir: &Path, counters: Option<&FsScanCounters>) -> Result<(), InputError> {
    if let Some(counters) = counters {
        counters.record(dir, |counts| counts.checks += 1);
    }
    let entries = std::fs::read_dir(dir).map_err(|err| fs_error(dir, err))?;
    drop(entries);
    Ok(())
}

/// The kind of one entry, following symlinks, `Ok(None)` when the entry no
/// longer exists, or the probe's own failure.
///
/// A dangling symlink is [`other`](DirListing::other) (it exists, but is
/// neither a regular file nor a directory); a metadata permission or I/O error
/// is **not** `other` — the page fails, because an unreadable entry cannot be
/// published as a complete listing.
fn fs_entry_kind(path: &Path) -> Result<Option<EntryKind>, InputError> {
    classify_entry(
        path,
        std::fs::metadata(path),
        std::fs::symlink_metadata(path).map(|_| ()),
    )
}

/// [`fs_entry_kind`] with the two metadata results injected, so the
/// classification's failure policy is testable without a filesystem that can
/// produce a permission error.
fn classify_entry(
    path: &Path,
    metadata: std::io::Result<std::fs::Metadata>,
    symlink_metadata: std::io::Result<()>,
) -> Result<Option<EntryKind>, InputError> {
    match metadata {
        Ok(metadata) if metadata.is_dir() => Ok(Some(EntryKind::Dir)),
        Ok(metadata) if metadata.is_file() => Ok(Some(EntryKind::File)),
        Ok(_) => Ok(Some(EntryKind::Other)),
        // Following the path failed. A symlink loop, a dangling link and an
        // unreadable kind all land here; the un-followed metadata decides
        // whether the entry itself still exists. A permission/IO error on that
        // check is the one answer that must fail the page.
        Err(_) => match symlink_metadata {
            Ok(()) => Ok(Some(EntryKind::Other)),
            Err(error) if is_missing(error.kind()) => Ok(None),
            Err(error) => Err(InputError::unreadable(path, error.to_string())),
        },
    }
}

fn is_missing(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

fn fs_error(path: &Path, err: std::io::Error) -> InputError {
    match err.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
            InputError::not_found(path)
        }
        _ => InputError::unreadable(path, err.to_string()),
    }
}

/// Turn a closed file into a file-backed generation, or name why it will not
/// be one.
///
/// This is the seam's one entry point, and it is the production mapper's whole
/// body: `arkts-mmap-text` owns the mapping and validates it (a regular,
/// non-empty file within `limit`, unchanged between the measurement and the
/// mapping, valid UTF-8), and this maps its refusal into the seam's
/// [`OwnedReason`]. The refusal is the *plan*: the caller publishes an owned
/// generation for the same path, so the answer a query reads is identical
/// either way.
///
/// The file handle is closed inside the mapping crate before this returns: a
/// mapping keeps its own reference to the inode, so the bytes stay readable
/// after the descriptor is gone, while holding one descriptor per mapped
/// generation would exhaust the process's descriptor limit on a corpus of
/// thousands of closed files.
pub fn open_mapped_generation(path: &Path, limit: u64) -> Result<Arc<MappedFile>, OwnedReason> {
    arkts_mmap_text::MappedText::open(path, limit)
        .map(Arc::new)
        .map_err(OwnedReason::from)
}

/// Whether `generation` still names **exactly** the file the path holds now.
///
/// A file that grew, was rewritten or was replaced by a rename is a different
/// generation and answers `false`; the mapping still reads the bytes it
/// captured (the mapping keeps the mapped inode alive), and a cache that sees
/// `false` re-maps the path so the next read sees the new generation.
pub fn generation_still_matches(generation: &MappedFile) -> bool {
    generation.still_matches()
}

/// Whether reading `generation` cannot fault: the file it was taken from has
/// not become shorter than the mapped length.
///
/// The anti-`SIGBUS` gate, and deliberately weaker than
/// [`generation_still_matches`]: a file that *grew* or was *replaced* still
/// contains every page the mapping covers, so reading the captured generation
/// is safe, while a file that *shrank* may fault a page beyond its new end.
pub fn generation_is_safe_to_read(generation: &MappedFile) -> bool {
    generation.is_safe_to_read()
}

/// How the seam obtains a generation: the extension point, and where a caller
/// could substitute another class of file.
///
/// The production implementation is [`SystemMapper`], which asks
/// `arkts-mmap-text` for a validated read-only mapping. The trait exists so the
/// decorator never depends on *how* a generation is obtained:
/// read-only index generation, a host that maps a different class of file, and
/// a hermetic test that wants to inject a refusal all plug in here.
pub trait GenerationMapper: Debug + Send + Sync {
    /// Map `path`, or name why it takes the owned fallback.
    fn map(&self, path: &Path, limit: u64) -> Result<Arc<MappedFile>, OwnedReason>;
}

/// The mapper this crate ships: a validated read-only mapping of the file
/// (`arkts-mmap-text`), or the reason it refuses.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemMapper;

impl GenerationMapper for SystemMapper {
    fn map(&self, path: &Path, limit: u64) -> Result<Arc<MappedFile>, OwnedReason> {
        open_mapped_generation(path, limit)
    }
}

/// The answer to one [`GenerationCache::get`] lookup.
#[derive(Debug, Clone)]
pub enum CacheLookup {
    /// The cached generation is still the one its file describes.
    Fresh(Arc<MappedFile>),
    /// A generation was cached and its file no longer describes it (it was
    /// truncated in place, rewritten or replaced): the entry was dropped and
    /// the caller must not read it.
    Stale,
    /// No generation is cached for the path.
    Missing,
}

/// A byte-budgeted cache of mapped generations, keyed by path.
///
/// The budget is **bytes of mapped length**, not entries, and it is an upper
/// bound rather than an allocation: budget `0` caches nothing (every read maps
/// fresh and drops with its last reference), a budget smaller than one
/// generation caches nothing either, and every eviction is a re-map — a
/// recomputation that produces the same bytes, never a different answer.
///
/// A lookup re-checks the generation against its file
/// ([`generation_still_matches`]) before answering it, so a file truncated
/// while it was cached is dropped instead of read through. That check cannot
/// close the race between the check and the caller's read — the reason
/// [`crate::text::backing::MappingMode::Owned`] is the default — but it makes
/// the *cached* case strictly no more dangerous than a fresh mapping.
#[derive(Debug)]
pub struct GenerationCache {
    budget: u64,
    state: Mutex<GenerationState>,
}

#[derive(Debug, Default)]
struct GenerationState {
    entries: BTreeMap<PathBuf, CacheEntry>,
    bytes: u64,
    tick: u64,
}

#[derive(Debug)]
struct CacheEntry {
    generation: Arc<MappedFile>,
    last_used: u64,
}

impl GenerationCache {
    /// A cache bounded to `budget` mapped bytes.
    pub fn new(budget: u64) -> GenerationCache {
        GenerationCache {
            budget,
            state: Mutex::new(GenerationState::default()),
        }
    }

    pub fn budget(&self) -> u64 {
        self.budget
    }

    /// The mapped bytes the cache retains right now.
    pub fn bytes(&self) -> u64 {
        self.state.lock().expect("generation cache lock").bytes
    }

    pub fn len(&self) -> usize {
        self.state
            .lock()
            .expect("generation cache lock")
            .entries
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The cached generation for `path`, re-checked against its file.
    pub fn get(&self, path: &Path) -> CacheLookup {
        let mut state = self.state.lock().expect("generation cache lock");
        let Some(entry) = state.entries.get(path) else {
            return CacheLookup::Missing;
        };
        if !generation_still_matches(&entry.generation) {
            if let Some(entry) = state.entries.remove(path) {
                state.bytes = state.bytes.saturating_sub(entry.generation.len());
            }
            return CacheLookup::Stale;
        }
        state.tick += 1;
        let tick = state.tick;
        let generation = {
            let entry = state.entries.get_mut(path).expect("entry just checked");
            entry.last_used = tick;
            Arc::clone(&entry.generation)
        };
        CacheLookup::Fresh(generation)
    }

    /// Cache `generation` under `path`; `false` when the budget cannot hold it
    /// (the caller still uses the generation, it is just not retained).
    ///
    /// Least-recently-used entries are evicted first; an entry for `path` is
    /// replaced. A generation larger than the whole budget is never cached, so
    /// the retained bytes never exceed the budget.
    pub fn insert(&self, path: &Path, generation: Arc<MappedFile>) -> bool {
        if self.budget == 0 || generation.len() > self.budget {
            return false;
        }
        let mut state = self.state.lock().expect("generation cache lock");
        state.tick += 1;
        let tick = state.tick;
        if let Some(previous) = state.entries.remove(path) {
            state.bytes = state.bytes.saturating_sub(previous.generation.len());
        }
        while state.bytes + generation.len() > self.budget {
            let Some(oldest) = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            if let Some(evicted) = state.entries.remove(&oldest) {
                state.bytes = state.bytes.saturating_sub(evicted.generation.len());
            }
        }
        state.bytes += generation.len();
        state.entries.insert(
            path.to_path_buf(),
            CacheEntry {
                generation,
                last_used: tick,
            },
        );
        true
    }

    /// Drop every retained generation, releasing their mappings to whichever
    /// holders remain.
    pub fn clear(&self) {
        let mut state = self.state.lock().expect("generation cache lock");
        state.entries.clear();
        state.bytes = 0;
    }
}

/// A [`LoaderIo`] decorator that publishes **file-backed** text generations
///
/// Every method but [`read_file_text`](LoaderIo::read_file_text) is delegated
/// unchanged, so a provider wrapped in this decorator is the same provider for
/// every other question: the same listings, the same sizes, the same
/// canonicalization. A text read asks the [`BackingPolicy`] whether `path` may
/// be mapped:
///
/// * **mapped** — the generation is a read-only mapping
///   ([`MappedFile`](crate::text::backing::MappedFile)) handed
///   to the caller as a [`FileText`], and optionally retained in the
///   decorator's byte-budgeted
///   [`GenerationCache`](crate::text::backing::GenerationCache);
/// * **refused** — the policy's [`OwnedReason`] is recorded on the
///   [`BackingLedger`] and the read falls back to the inner provider's own
///   [`read_file_text`](LoaderIo::read_file_text), which is an owned generation
///   with exactly the same bytes.
///
/// The fallback is the point: a refusal never changes an answer, only where the
/// bytes live. The ledger is what a report reads — the owned and mapped bytes
/// this seam materialised, the refusals by reason, and the generations reused
/// or dropped after their file changed — and [`BackingLedger::counts`] plus
/// [`memory_readings`](crate::text::backing::memory_readings) are the two calls that turn it into the §9.1 categories.
///
/// # Why the default is not to map
///
/// [`BackingPolicy::default`] is
/// [`MappingMode::Owned`](crate::text::backing::MappingMode::Owned): a workspace source
/// file can be modified in place (truncated, or rewritten with different
/// bytes) by any writer, and this decorator cannot
/// observe that race away (see [`crate::text::backing`]). A caller that has a
/// provably immutable tree — hapx's own atomically published generations, or a
/// measured `owned` vs `mapped` comparison over a fixture — opts in explicitly
/// by constructing the policy.
#[derive(Debug)]
pub struct MappedLoaderIo<Io> {
    inner: Io,
    policy: BackingPolicy,
    mapper: Arc<dyn GenerationMapper>,
    generations: Arc<GenerationCache>,
    ledger: Arc<BackingLedger>,
}

impl<Io> MappedLoaderIo<Io> {
    /// Wrap `inner`, mapping per `policy` and retaining nothing between reads
    /// (cache budget `0`).
    pub fn new(inner: Io, policy: BackingPolicy) -> MappedLoaderIo<Io> {
        MappedLoaderIo::with_cache(inner, policy, 0)
    }

    /// Wrap `inner` with a byte budget for retained mapped generations.
    ///
    /// The budget bounds the *mapped* bytes the decorator keeps alive beyond
    /// their last reader; `0` retains nothing, which is the shape that makes
    /// "the last reference releases the mapping" hold without an eviction step.
    pub fn with_cache(inner: Io, policy: BackingPolicy, budget: u64) -> MappedLoaderIo<Io> {
        MappedLoaderIo::with_mapper(inner, policy, Arc::new(SystemMapper), budget)
    }

    /// Wrap `inner` with an explicit [`GenerationMapper`] and a byte budget for
    /// retained mapped generations.
    ///
    /// The mapper is the seam's extension point; [`SystemMapper`] is what
    /// [`MappedLoaderIo::new`] uses, and it maps a closed file for real.
    pub fn with_mapper(
        inner: Io,
        policy: BackingPolicy,
        mapper: Arc<dyn GenerationMapper>,
        budget: u64,
    ) -> MappedLoaderIo<Io> {
        MappedLoaderIo {
            inner,
            policy,
            mapper,
            generations: Arc::new(GenerationCache::new(budget)),
            ledger: Arc::new(BackingLedger::new()),
        }
    }

    /// The mapper this decorator maps through.
    pub fn mapper(&self) -> &Arc<dyn GenerationMapper> {
        &self.mapper
    }

    pub fn policy(&self) -> &BackingPolicy {
        &self.policy
    }

    /// The accounting this decorator recorded.
    pub fn ledger(&self) -> Arc<BackingLedger> {
        Arc::clone(&self.ledger)
    }

    /// The mapped generations retained between reads.
    pub fn generations(&self) -> Arc<GenerationCache> {
        Arc::clone(&self.generations)
    }

    /// The provider this decorator reads through.
    pub fn inner(&self) -> &Io {
        &self.inner
    }
}

impl<Io: LoaderIo> LoaderIo for MappedLoaderIo<Io> {
    fn file_version(&self, file: &Path) -> Option<[u8; 32]> {
        self.inner.file_version(file)
    }

    fn file_size(&self, file: &Path) -> Option<u64> {
        self.inner.file_size(file)
    }

    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        // The legacy currency asks for the shared allocation by name; it is
        // the same generation this decorator would publish, materialised once.
        self.read_file_text(file).map(|text| text.shared())
    }

    fn read_bytes(&self, file: &Path, limit: usize) -> Result<Arc<[u8]>, InputError> {
        // Binary media reads stay with the inner provider: mapping is a text
        // generation policy and an image is never a text generation.
        self.inner.read_bytes(file, limit)
    }

    /// The one method this decorator exists for: publish a mapped generation
    /// when the policy allows it, an owned one otherwise.
    ///
    /// The cache is consulted first, so a repeated read of an unchanged
    /// generation reuses one mapping instead of taking another. A cached
    /// generation whose file no longer describes it is dropped and re-mapped
    /// (or falls back to owned), never read through.
    fn read_file_text(&self, file: &Path) -> Result<FileText, InputError> {
        let key = path_key(file);
        match self.generations.get(&key) {
            CacheLookup::Fresh(generation) => {
                self.ledger.record_reused();
                return Ok(FileText::from_mapped(generation));
            }
            CacheLookup::Stale => self.ledger.record_stale(OwnedReason::ChangedOnDisk),
            CacheLookup::Missing => {}
        }
        let decision = match self.policy.decide(&key) {
            BackingDecision::Map => self.mapper.map(&key, self.policy.limit()),
            BackingDecision::Owned(reason) => Err(reason),
        };
        match decision {
            Ok(generation) => {
                self.ledger.record_mapped(generation.len());
                let _ = self.generations.insert(&key, Arc::clone(&generation));
                Ok(FileText::from_mapped(generation))
            }
            Err(reason) => {
                // The refusal is a fact about the policy's decision, so it is
                // recorded whether or not the owned read behind it succeeds.
                self.ledger.record_refusal(reason);
                let text = self.inner.read_file_text(&key)?;
                self.ledger.record_owned(text.byte_len());
                Ok(text)
            }
        }
    }

    fn backing_policy(&self) -> Option<&BackingPolicy> {
        Some(&self.policy)
    }

    fn backing_ledger(&self) -> Option<Arc<BackingLedger>> {
        Some(Arc::clone(&self.ledger))
    }

    fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
        self.inner.canonical_dir(dir)
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.inner.read_dir_page(dir, limit, after)
    }

    fn read_dir_page_snapshot(
        &self,
        dir: &Path,
        limit: usize,
        budget_bytes: usize,
    ) -> Result<Option<DirPageSnapshot>, InputError> {
        self.inner.read_dir_page_snapshot(dir, limit, budget_bytes)
    }

    fn read_dir_page_from(
        &self,
        snapshot: &DirSnapshot,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.inner.read_dir_page_from(snapshot, limit, after)
    }

    fn read_dir(&self, dir: &Path, limit: usize) -> Result<DirListing, InputError> {
        self.inner.read_dir(dir, limit)
    }
}

/// What a view can say about one directory.
///
/// The distinction is the point: "the provider answered that this path is not
/// a directory" is knowledge a caller may publish as an absent input, while
/// "the provider could not answer" (permissions, a bad encoding, a loader
/// budget stop) is no evidence of absence at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirAnswer {
    /// The view listed the directory: this is its listing (possibly empty).
    Listed(DirListing),
    /// The view (or the provider behind it) answered that `dir` is not a
    /// directory: the path does not exist, or a file is in the way.
    Missing,
    /// The read failed for a reason other than "not found", so the view cannot
    /// say whether the directory exists.
    Unavailable(InputError),
    /// No layer of the view answered at all: the view holds no listing, no
    /// negative observation for `dir`, and no provider to ask (a frozen,
    /// query-phase view). Distinct from [`Missing`](Self::Missing), which is a
    /// layer's *answer* that the path is not a directory, and from
    /// [`Unavailable`](Self::Unavailable), which is a provider read that failed.
    /// A caller must not read `Unknown` as a published absence; a positive file
    /// observation for a path below `dir` still establishes that path.
    Unknown,
}

/// A read-only, possibly incomplete view of the inputs resolution consumes.
///
/// `None` means "not in this view": either the path does not exist or the
/// inputs do not hold it yet. A view is deterministic — the same view answers
/// the same question the same way — so a query that reads only frozen inputs
/// cannot change its answer while its snapshot lives.
///
/// [`dir`](Self::dir) collapses "not there" and "could not read" into `None`.
/// [`answer_dir`](Self::answer_dir) keeps them apart for callers that publish
/// what they learn (the loader's absence inputs) and must not record a failed
/// read as a missing path.
pub trait InputView: Debug {
    /// The listing of one directory, when the view knows it.
    fn dir(&self, dir: &Path) -> Option<DirListing>;

    /// The listing of one directory, or why the view cannot give one.
    ///
    /// The default delegates to [`dir`](Self::dir): a view with no provider
    /// behind it can only report what it holds, so everything else is
    /// [`Missing`](DirAnswer::Missing). Provider-backed views override it and
    /// report a failed read as [`Unavailable`](DirAnswer::Unavailable).
    fn answer_dir(&self, dir: &Path) -> DirAnswer {
        match self.dir(dir) {
            Some(listing) => DirAnswer::Listed(listing),
            None => DirAnswer::Missing,
        }
    }

    /// The text of one file, when the view knows it.
    fn text(&self, file: &Path) -> Option<Arc<str>>;

    /// The text **generation** of one file, when the view knows it.
    ///
    /// [`text`](Self::text)'s zero-copy twin: a view that holds a mapped
    /// generation answers the handle itself, so a caller that only needs the
    /// bytes (the parser, the line index, the position conversions) never
    /// materialises the shared allocation. The default is the honest one for
    /// every view that only has an `Arc<str>`: it wraps what
    /// [`text`](Self::text) answered, which is a refcount bump, not a copy.
    fn file_text(&self, file: &Path) -> Option<FileText> {
        self.text(file).map(FileText::from_shared)
    }

    /// The canonical spelling of `dir` the provider behind this view reported,
    /// when there is one.
    ///
    /// This is a **loader-boundary** capability, not a query one: a frozen view
    /// (published inputs, open documents, a budget view over a finished load)
    /// answers `None` because it has no provider left to ask, and a query that
    /// needed a filesystem round trip to answer an ownership question would
    /// violate the read-budget contract. `SdkModel::load_from` asks it once,
    /// while the model is built, and stores the answer (see
    /// [`LoaderIo::canonical_dir`]).
    fn canonical_dir(&self, _dir: &Path) -> Option<PathBuf> {
        None
    }

    /// [`canonical_dir`](Self::canonical_dir) for **every** directory one
    /// bounded discovery step found, in the order they were found.
    ///
    /// A multi-root SDK records one canonical ownership alias per declaration
    /// root, and the number of symlink questions a build asks must not grow the
    /// read budget: a provider that can answer the batch cheaper than the
    /// per-path default should override this, and the default answers by
    /// delegating one path at a time, which is exactly the pre-batch behaviour.
    fn canonical_dirs(&self, dirs: &[PathBuf]) -> Vec<Option<PathBuf>> {
        dirs.iter()
            .map(|dir| self.canonical_dir(dir.as_path()))
            .collect()
    }

    /// Whether `file` is a regular file (symlinks followed). A path whose
    /// parent directory the view does not know is not a file.
    fn is_file(&self, file: &Path) -> bool {
        let (Some(parent), Some(name)) = (file.parent(), file.file_name()) else {
            return false;
        };
        let Some(name) = name.to_str() else {
            return false;
        };
        self.dir(parent)
            .is_some_and(|listing| listing.has_file(name))
    }

    /// Whether `dir` is a directory the view can list.
    fn is_dir(&self, dir: &Path) -> bool {
        self.dir(dir).is_some()
    }

    /// Whether the view knows the path does not exist *as a file* (as opposed
    /// to not knowing it). Only frozen inputs can answer `true`; a
    /// provider-backed view always answers `false` and probes instead.
    fn is_absent_file(&self, _path: &Path) -> bool {
        false
    }

    /// Whether the view already holds `file` as a **published file input**: the
    /// store read this exact path as a file, which is a positive observation of
    /// its own name (roadmap R1 `R1-PUBLISHED-FILE-VS-LISTING`).
    ///
    /// Existence questions are answered from directory listings
    /// ([`is_file`](Self::is_file) derives the answer from the parent's
    /// listing, and the resolver's ladder does the same), and a listing is an
    /// *older* observation of a name than a file the store has since read: a
    /// load that reads a file the frozen listing does not hold — created after
    /// the listing was read, or listed by a directory read that raced the
    /// file's creation — would otherwise be invisible to every importer naming
    /// it, however long the host lived. A published input is therefore
    /// decisive for the path's own existence question, while the listing keeps
    /// deciding every name the store does not hold.
    ///
    /// It is a positive record only: a path no load published and no listing
    /// holds is still not a file, and a *failed* read is not a publication
    /// (that is what [`is_absent_file`](Self::is_absent_file) and the failure
    /// reporting are for). Only frozen inputs answer `true`; a provider-backed
    /// view answers `false` and probes instead.
    fn holds_file(&self, _file: &Path) -> bool {
        false
    }

    /// Whether the view holds `file` as an **open document** — the editor
    /// overlay, not a file a load published.
    ///
    /// The overlay is part of the query's own input, so an open buffer's own
    /// existence is a positive observation that needs no listing: two open
    /// documents in the same folder must be able to import each other before
    /// any load has listed that folder (`R1-NO-QUERY-IO` — the query cannot
    /// read one). A file a load *published* is deliberately **not** this
    /// observation: the load established it through a listing walk, and the
    /// import ladder's listing rule still decides whether a specifier reaches
    /// it (a published file below a directory the store could not list stays
    /// unreachable, pinned by
    /// `tests/project/loader_inputs.rs::an_unlistable_parent_keeps_the_file_the_load_read`).
    fn holds_document(&self, _file: &Path) -> bool {
        false
    }

    /// Whether the view knows the path does not exist *as a directory*.
    fn is_absent_dir(&self, _path: &Path) -> bool {
        false
    }

    /// [`text`](Self::text) restricted to what this view **already holds**: an
    /// open document's buffer, or a file a load published as an input. A path
    /// the view would have to ask a provider for answers `None`, and — unlike
    /// [`text`](Self::text) — the provider is never consulted.
    ///
    /// This is the read-free spelling of a content question, and it exists for
    /// the one caller that must not perform IO on the query path but still
    /// wants the answer a load already established: the workspace-package
    /// lookup ([`ProjectModel::workspace_package`]) reads a module's
    /// `oh-package.json5` through it, so a query over a preloaded snapshot
    /// answers from the frozen manifest (or from its published absence) and
    /// never falls back to the filesystem.
    ///
    /// A frozen view (`Inputs`, and the budget view a finished load hands back)
    /// and a provider-backed [`LayeredView`](crate::base_db::LayeredView) both
    /// implement it by construction; a bare [`SeamView`] over a provider holds
    /// nothing, so it answers `None` — which is the correct answer for it,
    /// because it has no input layer to read from.
    ///
    /// [`ProjectModel::workspace_package`]: crate::project::model::ProjectModel::workspace_package
    fn held_text(&self, file: &Path) -> Option<Arc<str>> {
        let _ = file;
        None
    }
}

/// A shared view is a view: forwarding every method lets a caller hold an
/// [`InputView`] behind an `Rc` and still pass it where a view is expected.
///
/// This is what makes a view **owned** rather than borrowed, which a resumable
/// project build needs: the build outlives the call that started it, so the
/// overlay set it plans from must outlive that call too.
///
/// `Rc`, not `Arc`: every loader, snapshot and view in this crate lives on the
/// state-owner thread, and the views are not `Send` (they borrow documents and
/// memos). `Arc` would invite a cross-thread use that cannot work.
impl<T: InputView + ?Sized> InputView for Rc<T> {
    fn dir(&self, dir: &Path) -> Option<DirListing> {
        (**self).dir(dir)
    }

    fn answer_dir(&self, dir: &Path) -> DirAnswer {
        (**self).answer_dir(dir)
    }

    fn text(&self, file: &Path) -> Option<Arc<str>> {
        (**self).text(file)
    }

    fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
        (**self).canonical_dir(dir)
    }

    fn canonical_dirs(&self, dirs: &[PathBuf]) -> Vec<Option<PathBuf>> {
        (**self).canonical_dirs(dirs)
    }

    fn is_file(&self, file: &Path) -> bool {
        (**self).is_file(file)
    }

    fn is_dir(&self, dir: &Path) -> bool {
        (**self).is_dir(dir)
    }

    fn is_absent_file(&self, path: &Path) -> bool {
        (**self).is_absent_file(path)
    }

    fn holds_file(&self, file: &Path) -> bool {
        (**self).holds_file(file)
    }

    fn holds_document(&self, file: &Path) -> bool {
        (**self).holds_document(file)
    }

    fn is_absent_dir(&self, path: &Path) -> bool {
        (**self).is_absent_dir(path)
    }

    fn held_text(&self, file: &Path) -> Option<Arc<str>> {
        (**self).held_text(file)
    }
}

/// A borrowed [`LoaderIo`] made ownable.
///
/// [`SeamView`] takes a borrowed provider from callers that have one on the
/// stack, and needs to keep it past that borrow once it is held across a
/// state-owner turn. This adapter is that bridge, and it mirrors
/// [`SharedView`].
#[derive(Debug)]
pub struct SharedLoaderIo<'a> {
    io: &'a dyn LoaderIo,
}

impl<'a> SharedLoaderIo<'a> {
    /// Share `io`.
    pub fn new(io: &'a dyn LoaderIo) -> SharedLoaderIo<'a> {
        SharedLoaderIo { io }
    }
}

impl LoaderIo for SharedLoaderIo<'_> {
    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        self.io.read_text(file)
    }

    fn read_bytes(&self, file: &Path, limit: usize) -> Result<Arc<[u8]>, InputError> {
        self.io.read_bytes(file, limit)
    }

    fn read_file_text(&self, file: &Path) -> Result<FileText, InputError> {
        self.io.read_file_text(file)
    }

    fn read_dir(&self, dir: &Path, limit: usize) -> Result<DirListing, InputError> {
        self.io.read_dir(dir, limit)
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.io.read_dir_page(dir, limit, after)
    }

    fn read_dir_page_snapshot(
        &self,
        dir: &Path,
        limit: usize,
        budget_bytes: usize,
    ) -> Result<Option<DirPageSnapshot>, InputError> {
        self.io.read_dir_page_snapshot(dir, limit, budget_bytes)
    }

    fn read_dir_page_from(
        &self,
        snapshot: &DirSnapshot,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.io.read_dir_page_from(snapshot, limit, after)
    }

    fn file_size(&self, file: &Path) -> Option<u64> {
        self.io.file_size(file)
    }

    fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
        self.io.canonical_dir(dir)
    }
}

/// A borrowed [`InputView`] made shareable.
///
/// [`LayeredView`](crate::base_db::LayeredView) and
/// [`ProjectLoader`](crate::analysis::loader::ProjectLoader) both accept a
/// borrowed view from callers that have one on the stack, and both need to keep
/// it past that borrow once they are held across a state-owner turn (issue
/// This adapter is that bridge: the borrow is the view's own lifetime, and
/// the `Arc` outlives every use.
#[derive(Debug)]
/// The `Sync` bound is what makes a shared borrowed view usable on the
/// `Send + Sync` layer a loader's planning view must be, so an owned loader can
/// cross to a background build thread.
pub struct SharedView<'a> {
    view: &'a (dyn InputView + Sync),
}

impl<'a> SharedView<'a> {
    /// Share `view`.
    pub fn new(view: &'a (dyn InputView + Sync)) -> SharedView<'a> {
        SharedView { view }
    }
}

impl InputView for SharedView<'_> {
    fn dir(&self, dir: &Path) -> Option<DirListing> {
        self.view.dir(dir)
    }

    fn answer_dir(&self, dir: &Path) -> DirAnswer {
        self.view.answer_dir(dir)
    }

    fn text(&self, file: &Path) -> Option<Arc<str>> {
        self.view.text(file)
    }

    fn file_text(&self, file: &Path) -> Option<FileText> {
        self.view.file_text(file)
    }

    fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
        self.view.canonical_dir(dir)
    }

    fn canonical_dirs(&self, dirs: &[PathBuf]) -> Vec<Option<PathBuf>> {
        self.view.canonical_dirs(dirs)
    }

    fn is_file(&self, file: &Path) -> bool {
        self.view.is_file(file)
    }

    fn is_dir(&self, dir: &Path) -> bool {
        self.view.is_dir(dir)
    }

    fn is_absent_file(&self, path: &Path) -> bool {
        self.view.is_absent_file(path)
    }

    fn holds_file(&self, file: &Path) -> bool {
        self.view.holds_file(file)
    }

    fn holds_document(&self, file: &Path) -> bool {
        self.view.holds_document(file)
    }

    fn is_absent_dir(&self, path: &Path) -> bool {
        self.view.is_absent_dir(path)
    }

    fn held_text(&self, file: &Path) -> Option<Arc<str>> {
        self.view.held_text(file)
    }
}

/// One recorded provider call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadOp {
    ReadText {
        path: PathBuf,
        ok: bool,
    },
    /// One bounded binary read (`LoaderIo::read_bytes`) — the media-preview
    /// read. A separate op from `ReadText` so a fixture can still pin exactly
    /// which text inputs a load read while acknowledging the image reads.
    ReadBytes {
        path: PathBuf,
        ok: bool,
    },
    ReadDir {
        path: PathBuf,
        ok: bool,
    },
}

impl LoadOp {
    pub fn path(&self) -> &Path {
        match self {
            LoadOp::ReadText { path, .. }
            | LoadOp::ReadBytes { path, .. }
            | LoadOp::ReadDir { path, .. } => path,
        }
    }

    pub fn ok(&self) -> bool {
        match self {
            LoadOp::ReadText { ok, .. }
            | LoadOp::ReadBytes { ok, .. }
            | LoadOp::ReadDir { ok, .. } => *ok,
        }
    }
}

/// An in-memory [`LoaderIo`] for hermetic fixtures that records every read.
///
/// It behaves like a tiny filesystem over a path→text and path→listing map:
/// adding a file or a directory also attaches it to its parent listing
/// (creating missing parents), reading a path nobody added is
/// [`InputError::NotFound`], and a path registered with
/// [`fail`](Self::fail) fails with [`InputError::Unreadable`]. Every
/// `read_text`/`read_dir` call is appended to an operation log, so a test can
/// prove which inputs a load — and, through a snapshot, a query — actually
/// touched. [`file_size`](LoaderIo::file_size) is answered from the registered
/// text's length and is **not** logged: the log records content reads, and a
/// size question is not one.
///
/// The provider enforces the seam's size contract like the production one: a
/// registered text longer than [`MAX_INPUT_FILE_BYTES`] is refused with
/// [`InputError::oversized`], and the refusal is logged as a failed read. That
/// is also how a test injects an oversized file — as an in-memory text of
/// `MAX_INPUT_FILE_BYTES + 1` bytes, with no multi-gigabyte file on disk — and
/// a test that goes through [`SeamMemo`]/[`SeamView`] sees the memo refuse it
/// *before* this provider's `read_text` is called at all (the log then shows no
/// read for the path).
#[derive(Debug, Default)]
pub struct MemLoaderIo {
    state: Mutex<MemState>,
}

#[derive(Debug, Default)]
struct MemState {
    files: BTreeMap<PathBuf, Arc<str>>,
    /// Files registered as raw bytes ([`MemLoaderIo::add_bytes`]) — the
    /// binary media a text map cannot hold. A path lives in at most one of
    /// this map and `files`.
    binary_files: BTreeMap<PathBuf, Arc<[u8]>>,
    dirs: BTreeMap<PathBuf, DirListing>,
    failures: BTreeMap<PathBuf, String>,
    log: Vec<LoadOp>,
}

impl MemLoaderIo {
    pub fn new() -> MemLoaderIo {
        MemLoaderIo::default()
    }

    /// Register an empty directory (and its missing parents).
    pub fn add_dir(&self, dir: impl Into<PathBuf>) -> &MemLoaderIo {
        let mut state = self.state.lock().expect("memory io lock");
        ensure_dir(&mut state.dirs, &path_key(&dir.into()));
        self
    }

    /// Register `text` as the content of `file` (and create missing parents).
    pub fn add_file(&self, file: impl Into<PathBuf>, text: impl Into<String>) -> &MemLoaderIo {
        let mut state = self.state.lock().expect("memory io lock");
        let path = path_key(&file.into());
        ensure_dir(&mut state.dirs, path.parent().unwrap_or(Path::new("/")));
        attach(&mut state.dirs, &path, EntryKind::File);
        state.failures.remove(&path);
        state.binary_files.remove(&path);
        state.files.insert(path, Arc::from(text.into().as_str()));
        self
    }

    /// Register raw bytes as the content of `file` (and create missing
    /// parents).
    ///
    /// This is how a fixture publishes a media resource whose bytes are not
    /// UTF-8 — a PNG is the obvious case — so `LoaderIo::read_bytes` can
    /// answer a preview. It publishes into the same directory listing as
    /// [`add_file`](Self::add_file), and a path registered here is a file for
    /// the existence questions exactly as a text file is.
    pub fn add_bytes(&self, file: impl Into<PathBuf>, bytes: impl Into<Vec<u8>>) -> &MemLoaderIo {
        let mut state = self.state.lock().expect("memory io lock");
        let path = path_key(&file.into());
        ensure_dir(&mut state.dirs, path.parent().unwrap_or(Path::new("/")));
        attach(&mut state.dirs, &path, EntryKind::File);
        state.failures.remove(&path);
        state.files.remove(&path);
        state.binary_files.insert(path, Arc::from(bytes.into()));
        self
    }

    /// Replace the content of a registered file; `false` when it is unknown.
    pub fn set_text(&self, file: impl Into<PathBuf>, text: impl Into<String>) -> bool {
        let mut state = self.state.lock().expect("memory io lock");
        let path = path_key(&file.into());
        if !state.files.contains_key(&path) && !state.binary_files.contains_key(&path) {
            return false;
        }
        state.binary_files.remove(&path);
        state.files.insert(path, Arc::from(text.into().as_str()));
        true
    }

    /// Remove a registered file or directory; `false` when it is unknown.
    pub fn remove(&self, path: impl Into<PathBuf>) -> bool {
        let mut state = self.state.lock().expect("memory io lock");
        let path = path_key(&path.into());
        let removed = state.files.remove(&path).is_some()
            | state.binary_files.remove(&path).is_some()
            | state.dirs.remove(&path).is_some();
        state.failures.remove(&path);
        if let Some(parent) = path.parent() {
            detach(&mut state.dirs, parent, &path);
        }
        removed
    }

    /// Make reads of `path` fail with [`InputError::Unreadable`].
    pub fn fail(&self, path: impl Into<PathBuf>, message: impl Into<String>) -> &MemLoaderIo {
        let mut state = self.state.lock().expect("memory io lock");
        state
            .failures
            .insert(path_key(&path.into()), message.into());
        self
    }

    /// Every provider call, in order.
    pub fn log(&self) -> Vec<LoadOp> {
        self.state.lock().expect("memory io lock").log.clone()
    }

    pub fn clear_log(&self) {
        self.state.lock().expect("memory io lock").log.clear();
    }

    /// The paths whose text was read, in call order.
    pub fn text_reads(&self) -> Vec<PathBuf> {
        self.log()
            .into_iter()
            .filter_map(|op| match op {
                LoadOp::ReadText { path, .. } => Some(path),
                LoadOp::ReadBytes { .. } | LoadOp::ReadDir { .. } => None,
            })
            .collect()
    }

    /// The paths whose bytes were read through the bounded binary read, in
    /// call order.
    pub fn byte_reads(&self) -> Vec<PathBuf> {
        self.log()
            .into_iter()
            .filter_map(|op| match op {
                LoadOp::ReadBytes { path, .. } => Some(path),
                LoadOp::ReadText { .. } | LoadOp::ReadDir { .. } => None,
            })
            .collect()
    }

    /// The paths whose directory was listed, in call order.
    pub fn dir_reads(&self) -> Vec<PathBuf> {
        self.log()
            .into_iter()
            .filter_map(|op| match op {
                LoadOp::ReadDir { path, .. } => Some(path),
                LoadOp::ReadText { .. } | LoadOp::ReadBytes { .. } => None,
            })
            .collect()
    }

    pub fn read_count(&self) -> usize {
        self.state.lock().expect("memory io lock").log.len()
    }
}

impl LoaderIo for MemLoaderIo {
    fn file_version(&self, file: &Path) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let state = self.state.lock().expect("memory io lock");
        let key = path_key(file);
        if let Some(bytes) = state.binary_files.get(&key) {
            return Some(Sha256::digest(bytes).into());
        }
        let text = read_text_from(&state, &key).ok()?;
        Some(Sha256::digest(text.as_bytes()).into())
    }

    /// The registered text's or bytes' length, answered without a content
    /// read; a directory, a missing path and a path registered with
    /// [`fail`](Self::fail) answer `None` — the read (or its injected failure)
    /// is what reports what the path is.
    fn file_size(&self, file: &Path) -> Option<u64> {
        let state = self.state.lock().expect("memory io lock");
        let key = path_key(file);
        state
            .binary_files
            .get(&key)
            .map(|bytes| bytes.len() as u64)
            .or_else(|| state.files.get(&key).map(|text| text.len() as u64))
    }

    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        let mut state = self.state.lock().expect("memory io lock");
        let key = path_key(file);
        let outcome = read_text_from(&state, &key);
        state.log.push(LoadOp::ReadText {
            path: key.clone(),
            ok: outcome.is_ok(),
        });
        outcome
    }

    fn read_bytes(&self, file: &Path, limit: usize) -> Result<Arc<[u8]>, InputError> {
        let mut state = self.state.lock().expect("memory io lock");
        let key = path_key(file);
        let outcome = read_bytes_from(&state, &key, limit);
        state.log.push(LoadOp::ReadBytes {
            path: key.clone(),
            ok: outcome.is_ok(),
        });
        outcome
    }

    /// One page of a registered directory (see [`LoaderIo::read_dir_page`]).
    ///
    /// The store holds the registered listing whole, so a page is that listing
    /// filtered to the entries strictly after `after` and reduced to the same
    /// stable smallest-prefix the filesystem provider streams. A fixture
    /// therefore cannot answer a page a real provider could not, and a later
    /// page sees more of the store because the store itself was never trimmed.
    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        let mut state = self.state.lock().expect("memory io lock");
        let key = path_key(dir);
        let outcome = read_dir_from(&state, &key).map(|listing| listing.into_page(limit, after));
        state.log.push(LoadOp::ReadDir {
            path: key.clone(),
            ok: outcome.is_ok(),
        });
        outcome
    }
}

fn read_bytes_from(state: &MemState, key: &Path, limit: usize) -> Result<Arc<[u8]>, InputError> {
    if let Some(message) = state.failures.get(key) {
        return Err(InputError::unreadable(key, message.clone()));
    }
    if let Some(bytes) = state.binary_files.get(key) {
        if bytes.len() > limit {
            return Err(InputError::unreadable(
                key,
                format!("{} bytes exceeds the {limit}-byte read bound", bytes.len()),
            ));
        }
        return Ok(bytes.clone());
    }
    match state.files.get(key) {
        Some(text) if text.len() > limit => Err(InputError::unreadable(
            key,
            format!("{} bytes exceeds the {limit}-byte read bound", text.len()),
        )),
        Some(text) => Ok(Arc::from(text.as_bytes())),
        None if state.dirs.contains_key(key) => Err(InputError::unreadable(key, "is a directory")),
        None => Err(InputError::not_found(key)),
    }
}

fn read_text_from(state: &MemState, key: &Path) -> Result<Arc<str>, InputError> {
    if let Some(message) = state.failures.get(key) {
        return Err(InputError::unreadable(key, message.clone()));
    }
    if let Some(bytes) = state.binary_files.get(key) {
        return match std::str::from_utf8(bytes) {
            Ok(_) if !within_input_limit(bytes.len() as u64) => {
                Err(InputError::oversized(key, bytes.len() as u64))
            }
            Ok(text) => Ok(Arc::from(text)),
            Err(err) => Err(InputError::unreadable(
                key,
                format!("not valid UTF-8: {err}"),
            )),
        };
    }
    match state.files.get(key) {
        // The seam's size contract, enforced where the production provider
        // enforces it: text past the limit is refused instead of returned, so a
        // fixture cannot publish an input the text model cannot represent.
        Some(text) if !within_input_limit(text.len() as u64) => {
            Err(InputError::oversized(key, text.len() as u64))
        }
        Some(text) => Ok(text.clone()),
        // Parity with `read_to_string` on a directory entry.
        None if state.dirs.contains_key(key) => Err(InputError::unreadable(key, "is a directory")),
        None => Err(InputError::not_found(key)),
    }
}

fn read_dir_from(state: &MemState, key: &Path) -> Result<DirListing, InputError> {
    if let Some(message) = state.failures.get(key) {
        return Err(InputError::unreadable(key, message.clone()));
    }
    if let Some(listing) = state.dirs.get(key) {
        return Ok(listing.clone());
    }
    // Everything else is *absence* — a path this store does not hold, and a
    // path it holds as a **file**. A file is not a directory and has no
    // entries, so both `<file>` and `<file>/index.ets` are absent. That is the
    // classification the production provider derives from `ENOTDIR`
    // (`fs_error` maps `ErrorKind::NotADirectory` to [`InputError::NotFound`])
    // and the one [`LoaderIo::read_dir`] documents. Reporting the file case as
    // [`InputError::Unreadable`] instead would put the file in
    // [`SeamMemo::unlistable_dirs`], and the loader would ledger a healthy
    // project's explicit-extension import as a load failure — `import
    // './x.ets'` makes the relative ladder probe `<file>/index.ets`
    // (`R1-EXPLICIT-EXTENSION-LADDER-FAILURE`).
    Err(InputError::not_found(key))
}

/// The kind of one directory entry when symlinks are followed.
///
/// The three groups [`DirListing`] keeps: a regular file, a directory, and
/// everything else (a dangling symlink, a socket, a FIFO, a device, or an entry
/// whose kind could not be probed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Other,
}

/// Create `dir` and every missing parent as an empty directory.
fn ensure_dir(dirs: &mut BTreeMap<PathBuf, DirListing>, dir: &Path) {
    let mut current = PathBuf::new();
    for component in dir.components() {
        current.push(component.as_os_str());
        if !dirs.contains_key(&current) {
            dirs.insert(current.clone(), DirListing::default());
            if let Some(parent) = current.parent() {
                attach_to(dirs, parent, &current, EntryKind::Dir);
            }
        }
    }
}

/// Attach a newly added entry to its parent listing.
fn attach(dirs: &mut BTreeMap<PathBuf, DirListing>, path: &Path, kind: EntryKind) {
    if let Some(parent) = path.parent() {
        attach_to(dirs, parent, path, kind);
    }
}

fn attach_to(
    dirs: &mut BTreeMap<PathBuf, DirListing>,
    parent: &Path,
    path: &Path,
    kind: EntryKind,
) {
    let Some(listing) = dirs.get_mut(parent) else {
        return;
    };
    detach_from(listing, path);
    match kind {
        EntryKind::File => listing.files.push(path.to_path_buf()),
        EntryKind::Dir => listing.dirs.push(path.to_path_buf()),
        EntryKind::Other => listing.other.push(path.to_path_buf()),
    }
    listing.sort();
}

/// Remove an entry from its parent listing.
fn detach(dirs: &mut BTreeMap<PathBuf, DirListing>, parent: &Path, path: &Path) {
    if let Some(listing) = dirs.get_mut(parent) {
        detach_from(listing, path);
    }
}

fn detach_from(listing: &mut DirListing, path: &Path) {
    listing.files.retain(|entry| entry != path);
    listing.dirs.retain(|entry| entry != path);
    listing.other.retain(|entry| entry != path);
}

/// A shared, memoized set of reads performed through a provider.
///
/// Every path is read at most once per memo — successes *and* failures alike —
/// so one load (or one snapshot's queries) observes one consistent view of the
/// provider and a repeated existence probe costs nothing. Sharing the memo
/// across a [`SeamView`] clone lets a load gather exactly the inputs it read
/// into one transaction, and lets a snapshot answer every query from the first
/// query's reads.
///
/// # Directories are accumulated, not overwritten
///
/// A directory's answer is not one bounded page: the memo keeps the
/// **accumulated** listing, the provider's resume [`DirCursor`], and whether
/// the enumeration is complete ([`read_dir_page`](Self::read_dir_page)). Each
/// loader-driven page is merged into the accumulation in sorted order, so a
/// directory wider than one page is enumerated across as many pages as it
/// takes while the seam retains at most one page per provider call. A
/// directory whose enumeration is incomplete — a live continuation, a
/// mid-enumeration failure, or a page the provider reported as truncated —
/// answers `truncated == true` to every later reader, so no layer can launder a
/// prefix into a whole directory.
///
/// # Candidates are cached for one observation
///
/// Paging a directory through a provider that can enumerate it once
/// ([`LoaderIo::read_dir_page_snapshot`]) keeps that candidate list here until the
/// enumeration completes, so page `P` slices one enumeration instead of
/// rescanning the directory `P` times. The cache is scoped to this memo — one
/// load, or one watcher batch — and to a budget
/// ([`DEFAULT_DIR_SNAPSHOT_BUDGET_BYTES`]); it is released as soon as the
/// directory is exhausted, fails, or is hard-truncated, and a directory that
/// does not fit falls back to the streaming algorithm with identical pages.
#[derive(Debug)]
pub struct SeamMemo {
    /// The text **generations** this load gathered, keyed by path.
    ///
    /// A generation rather than an `Arc<str>` since: the memo is the
    /// gather buffer the transaction publishes, so holding the generation is
    /// what lets a file-backed (mapped) read reach the frozen inputs without
    /// the memo materialising a copy of it. [`read_text`](Self::read_text)
    /// still answers the legacy `Arc<str>` for every caller that speaks it.
    texts: Mutex<BTreeMap<PathBuf, FileText>>,
    dirs: Mutex<MemoDirs>,
    text_failures: Mutex<BTreeMap<PathBuf, InputError>>,
    /// The bytes this memo may retain in candidate snapshots.
    dir_snapshot_budget: usize,
    /// The bytes one directory's candidate snapshot may retain.
    dir_snapshot_per_dir: usize,
    /// Candidate enumerations the memo asked a provider for (successful ones).
    dir_enumerations: AtomicUsize,
    /// Entries those enumerations visited, summed.
    dir_enumerated_entries: AtomicUsize,
    misses: AtomicUsize,
    /// Provider directory **pages** fetched (successful or not). One directory
    /// enumerated over several pages is several pages; a memo hit is none. The
    /// loader bounds page work with `LoadBudget::max_dir_pages` from this
    /// counter, and its per-batch directory budget as the delta of it across a
    /// batch, because a page — not a distinct path — is the provider call a
    /// wide directory can multiply.
    pages: AtomicUsize,
    /// Bytes of text this memo materialised: the byte lengths of the retained
    /// texts, summed. A resumable load measures its **per-batch** byte budget
    /// as the delta of this counter across one batch, exactly as it measures
    /// the file and directory budgets as deltas of
    /// [`text_calls`](Self::text_calls) and [`dir_pages`](Self::dir_pages).
    bytes: AtomicUsize,
    /// Bounded binary preview reads the loader performed. They are file reads
    /// like text reads: they spend the same per-batch/per-load file and byte
    /// budgets and appear in [`provider_files`](crate::analysis::loader::LoadReport)
    /// through [`text_calls`](Self::text_calls). The bytes themselves live in
    /// the loader's preview map and the published inputs, not in this memo.
    preview_reads: AtomicUsize,
    preview_bytes: AtomicUsize,
}

/// The memo's directory state and its candidate accounting, under one lock so a
/// page merge and a budget charge are one atomic step.
#[derive(Debug, Default)]
struct MemoDirs {
    dirs: BTreeMap<PathBuf, MemoDir>,
    /// Bytes retained in `MemoDir::snapshot` values right now.
    snapshot_bytes: usize,
    /// Directories holding a retained candidate snapshot right now.
    snapshot_count: usize,
    /// Bytes reserved by first-page builds that are still in flight. A build
    /// may retain at most its reservation, so `snapshot_bytes + reserved_bytes`
    /// never exceeds the memo's budget.
    reserved_bytes: usize,
    /// The highest `snapshot_bytes + reserved_bytes` this memo has held, for
    /// the performance harness's concurrency-bound evidence.
    peak_bytes: usize,
    /// The highest retained `snapshot_bytes` this memo has held: the logical
    /// candidate cache peak, without in-flight reservations.
    retained_peak_bytes: usize,
}

impl Deref for MemoDirs {
    type Target = BTreeMap<PathBuf, MemoDir>;

    fn deref(&self) -> &BTreeMap<PathBuf, MemoDir> {
        &self.dirs
    }
}

impl DerefMut for MemoDirs {
    fn deref_mut(&mut self) -> &mut BTreeMap<PathBuf, MemoDir> {
        &mut self.dirs
    }
}

/// One directory's accumulated enumeration inside a [`SeamMemo`].
///
/// The fields answer, in order: what has been listed so far, where a
/// continuation resumes, whether the provider proved the directory exhausted,
/// whether a page reported a truncation no continuation can repair, how many
/// pages were merged, the candidate snapshot that lets later pages slice one
/// enumeration, and the first (or latest) provider failure on the directory.
#[derive(Debug, Clone, Default)]
struct MemoDir {
    /// The merged entries of every page fetched so far, each group sorted by
    /// file name. Its `truncated` flag is **not** authoritative: it is derived
    /// in [`MemoDir::materialize`].
    listing: DirListing,
    /// The resume point after the last merged page, or `None` when the
    /// enumeration has not started or is over.
    cursor: Option<DirCursor>,
    /// The provider proved the directory exhausted at the last page.
    complete: bool,
    /// A page reported a truncation that no continuation can repair; the
    /// accumulation is a prefix forever.
    hard_truncated: bool,
    /// Pages successfully merged (a page that failed to fetch does not count).
    merged_pages: usize,
    /// The candidate list later pages slice, while the
    /// enumeration is incomplete and the memo's budget holds it.
    snapshot: Option<Arc<DirSnapshot>>,
    /// The provider failure this directory met, when it met one.
    failure: Option<InputError>,
}

impl MemoDir {
    /// The accumulated listing, with the one authoritative truncation fact:
    /// incomplete, hard-truncated and failed accumulations are prefixes.
    fn materialize(&self) -> DirListing {
        let mut listing = self.listing.clone();
        listing.truncated = !self.complete || self.hard_truncated || self.failure.is_some();
        listing
    }

    /// The single-shot answer ([`SeamMemo::read_dir`]): a failure before any
    /// page was merged is that failure, anything else is the accumulation.
    fn answer(&self) -> Result<DirListing, InputError> {
        if self.merged_pages == 0
            && let Some(error) = &self.failure
        {
            return Err(error.clone());
        }
        Ok(self.materialize())
    }

    /// Whether reading this directory again would reach the provider: `false`
    /// once the accumulation is complete, hard-truncated, or failed — the three
    /// terminal states a loader may stop paging on.
    fn terminal(&self) -> bool {
        self.complete || self.hard_truncated || self.failure.is_some()
    }
}

impl Default for SeamMemo {
    fn default() -> SeamMemo {
        SeamMemo::with_dir_snapshot_limits(
            DEFAULT_DIR_SNAPSHOT_BUDGET_BYTES,
            MAX_DIR_SNAPSHOT_BYTES,
        )
    }
}

impl SeamMemo {
    pub fn new() -> SeamMemo {
        SeamMemo::default()
    }

    /// A memo whose candidate snapshots may retain `bytes` in total, with the
    /// production per-directory ceiling ([`MAX_DIR_SNAPSHOT_BYTES`]).
    ///
    /// `0` disables the cache entirely: every directory page takes the streaming
    /// path, which is how a benchmark measures the pre- algorithm through
    /// the same memo and provider.
    pub fn with_dir_snapshot_budget(bytes: usize) -> SeamMemo {
        SeamMemo::with_dir_snapshot_limits(bytes, MAX_DIR_SNAPSHOT_BYTES)
    }

    /// A memo with explicit total and per-directory candidate budgets.
    ///
    /// Both budgets are memory bounds, never completeness bounds: a snapshot
    /// that does not fit is not retained, and the directory's remaining pages
    /// take the streaming algorithm and answer exactly the same entries, cursor
    /// and truncation facts. The per-directory limit is clamped to the total,
    /// because a snapshot can never retain more than the memo's whole budget.
    pub fn with_dir_snapshot_limits(total_bytes: usize, per_dir_bytes: usize) -> SeamMemo {
        SeamMemo {
            texts: Mutex::new(BTreeMap::new()),
            dirs: Mutex::new(MemoDirs::default()),
            text_failures: Mutex::new(BTreeMap::new()),
            dir_snapshot_budget: total_bytes,
            dir_snapshot_per_dir: per_dir_bytes.min(total_bytes),
            dir_enumerations: AtomicUsize::new(0),
            dir_enumerated_entries: AtomicUsize::new(0),
            misses: AtomicUsize::new(0),
            pages: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            preview_reads: AtomicUsize::new(0),
            preview_bytes: AtomicUsize::new(0),
        }
    }

    /// The bytes this memo may retain in candidate snapshots.
    pub fn dir_snapshot_budget(&self) -> usize {
        self.dir_snapshot_budget
    }

    /// The bytes candidate snapshots retain right now.
    pub fn dir_snapshot_bytes(&self) -> usize {
        self.dirs.lock().expect("seam memo lock").snapshot_bytes
    }

    /// The directories holding a candidate snapshot right now.
    pub fn dir_snapshot_count(&self) -> usize {
        self.dirs.lock().expect("seam memo lock").snapshot_count
    }

    /// Bytes reserved by candidate builds currently in flight.
    ///
    /// A first-page build reserves before it enumerates and releases the
    /// reservation when it answers, so the retained candidates and every
    /// concurrent build together never exceed
    /// [`dir_snapshot_budget`](Self::dir_snapshot_budget);
    /// [`dir_snapshot_peak_bytes`](Self::dir_snapshot_peak_bytes) is the
    /// high-water mark of that sum.
    pub fn dir_snapshot_reserved_bytes(&self) -> usize {
        self.dirs.lock().expect("seam memo lock").reserved_bytes
    }

    /// The highest retained-plus-reserved candidate bytes this memo has held:
    /// the concurrency bound, not the materialised candidate footprint.
    pub fn dir_snapshot_peak_bytes(&self) -> usize {
        self.dirs.lock().expect("seam memo lock").peak_bytes
    }

    /// The highest **retained** candidate bytes this memo has held: the logical
    /// peak of the cache itself, without in-flight reservations.
    pub fn dir_snapshot_retained_peak_bytes(&self) -> usize {
        self.dirs
            .lock()
            .expect("seam memo lock")
            .retained_peak_bytes
    }

    /// Candidate enumerations the memo asked providers for. One directory
    /// enumerated over several pages is **one** enumeration (and several
    /// [`dir_pages`](Self::dir_pages)); a memo hit, a streaming fallback and a
    /// provider without [`LoaderIo::read_dir_page_snapshot`] are none.
    ///
    /// This counter and [`dir_enumerated_entries`](Self::dir_enumerated_entries)
    /// attribute the new work the cache removes; they do not replace
    /// [`misses`](Self::misses) or [`dir_pages`](Self::dir_pages), which keep
    /// counting provider page calls exactly as before.
    pub fn dir_enumerations(&self) -> usize {
        self.dir_enumerations.load(Ordering::Relaxed)
    }

    /// Entries the candidate enumerations visited, summed: the breadth one
    /// enumeration pass saw. A directory that falls back to streaming is not
    /// counted here (its provider visits entries per page, not once).
    pub fn dir_enumerated_entries(&self) -> usize {
        self.dir_enumerated_entries.load(Ordering::Relaxed)
    }

    /// The text of one file, reading it through `io` the first time.
    ///
    /// The seam's size contract is enforced here on both sides of the read:
    ///
    /// * the provider is asked for the size **first** ([`LoaderIo::file_size`]),
    ///   and a file past [`MAX_INPUT_FILE_BYTES`] is refused without a content
    ///   read — the provider is consulted about the file's size, which is a
    ///   provider call, but its content is never materialised;
    /// * the text a provider *returned* is measured again, so a provider that
    ///   ignores the cap (a fixture, a new implementation) cannot publish text
    ///   the text model cannot represent: the read is refused instead.
    ///
    /// Both refusals are [`InputError::oversized`] and are memoized like any
    /// other failure ([`holds_text`](Self::holds_text) answers `true` for the
    /// path, and a second attempt is a memo hit, not a second refusal).
    pub fn read_text(&self, io: &dyn LoaderIo, file: &Path) -> Result<Arc<str>, InputError> {
        // The legacy currency, materialised from the generation this memo
        // holds. An owned generation answers by refcount; a mapped one pays one
        // copy here, which is why every caller that only needs the bytes asks
        // `read_file_text` instead.
        self.read_file_text(io, file).map(|text| text.shared())
    }

    /// The text **generation** of one file, reading it through `io` the first
    /// time.
    ///
    /// [`read_text`](Self::read_text) is this method plus
    /// [`FileText::shared`]: one memo entry, one size check, one provider read,
    /// whichever currency the caller speaks. The size contract is enforced
    /// exactly as before and on the same two sides — the provider's cheap size
    /// answer first, the returned generation's length second — so a mapped
    /// generation is refused for being oversized exactly like an owned one.
    pub fn read_file_text(&self, io: &dyn LoaderIo, file: &Path) -> Result<FileText, InputError> {
        let key = path_key(file);
        if let Some(text) = self.texts.lock().expect("seam memo lock").get(&key) {
            return Ok(text.clone());
        }
        if let Some(error) = self.text_failures.lock().expect("seam memo lock").get(&key) {
            return Err(error.clone());
        }
        if let Some(size) = io.file_size(file)
            && !within_input_limit(size)
        {
            return Err(self.refuse_text(key, InputError::oversized(file, size)));
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        match io.read_file_text(file) {
            Ok(text) if !within_input_limit(text.byte_len()) => {
                let error = InputError::oversized(file, text.byte_len());
                self.text_failures
                    .lock()
                    .expect("seam memo lock")
                    .insert(key, error.clone());
                Err(error)
            }
            Ok(text) => {
                self.bytes
                    .fetch_add(text.byte_len() as usize, Ordering::Relaxed);
                self.texts
                    .lock()
                    .expect("seam memo lock")
                    .insert(key, text.clone());
                Ok(text)
            }
            Err(error) => {
                self.text_failures
                    .lock()
                    .expect("seam memo lock")
                    .insert(key, error.clone());
                Err(error)
            }
        }
    }

    /// Memoize a refusal decided **before** the content read, counting it as
    /// the attempted read it is: the budget counts provider calls "successful
    /// or not", and a read refused from the provider's own size answer is one
    /// the load attempted.
    fn refuse_text(&self, key: PathBuf, error: InputError) -> InputError {
        self.misses.fetch_add(1, Ordering::Relaxed);
        self.text_failures
            .lock()
            .expect("seam memo lock")
            .insert(key, error.clone());
        error
    }

    /// Fetch **one** provider page of `dir` and merge it into the memo's
    /// accumulated enumeration.
    ///
    /// This is the loader-facing paging entry point: it asks the provider for
    /// the page strictly after the cursor the memo already holds, merges the
    /// page's entries into the accumulation in sorted order, advances the
    /// cursor, and reports whether another page remains
    /// ([`DirPageStep::more`]). A directory the provider proved exhausted is
    /// terminal and later calls answer a terminal step without a provider call,
    /// so a caller may safely call it once per pending directory without
    /// re-reading pages.
    ///
    /// # Merge and truncation semantics
    ///
    /// * a page boundary is **not** truncation: `more == true` with a live
    ///   cursor, and never a `truncated` accumulation by itself;
    /// * a page whose own listing is [`truncated`](DirListing::truncated), or a
    ///   page that revisits the cursor it was given (a stalled provider), is
    ///   hard truncation: the accumulation stays a prefix forever and `more`
    ///   is `false`;
    /// * a provider error — including a directory that disappeared between
    ///   pages ([`InputError::NotFound`]) or an I/O error mid-enumeration — is
    ///   returned as-is while the pages already merged stay accumulated, and
    ///   the directory stays truncated from then on
    ///   ([`dir_prefix`](Self::dir_prefix) answers `true`). A first-page
    ///   failure leaves no listing at all, so
    ///   [`read_dir`](Self::read_dir) still answers that error;
    /// * a **memory hit** never reaches the provider: a terminal directory
    ///   answers [`DirPageStep::done`], and a failed one answers its memoized
    ///   error. [`misses`](Self::misses) and [`dir_pages`](Self::dir_pages)
    ///   count exactly the provider calls.
    ///
    /// # One enumeration across pages
    ///
    /// The **first** page asks the provider for a candidate snapshot
    /// ([`LoaderIo::read_dir_page_snapshot`]) and builds the page from it; when the
    /// provider can answer one, later pages slice that snapshot
    /// ([`LoaderIo::read_dir_page_from`]) instead of rescanning the directory.
    /// The snapshot is retained only while the enumeration is incomplete and
    /// only within the memo's budget and per-directory ceiling; a directory that
    /// does not fit takes [`LoaderIo::read_dir_page`] for the remaining pages,
    /// which answers exactly the same entries, cursor and truncation facts.
    /// The snapshot is released when the directory completes, fails, or is
    /// hard-truncated, and always with the memo at the end of the load.
    ///
    /// The snapshot is an observation of one round: a file created between two
    /// pages is not seen by that round (a new memo enumerates again), while a
    /// file deleted between pages is skipped rather than resurrected, and a
    /// directory that disappears is still [`InputError::NotFound`] on the page
    /// that discovers it.
    pub fn read_dir_page(
        &self,
        io: &dyn LoaderIo,
        dir: &Path,
        limit: usize,
    ) -> Result<DirPageStep, InputError> {
        self.read_dir_page_with(io, dir, limit, true)
    }

    /// [`read_dir_page`](Self::read_dir_page), optionally without asking the
    /// provider for candidates.
    ///
    /// The single-shot [`read_dir`](Self::read_dir) cannot use a candidate list
    /// it will never resume, so it takes the streaming page and never allocates
    /// a directory's whole candidate set: a resolver probe of a very wide
    /// directory stays exactly as bounded as it was before. Only the
    /// paging entry point, whose caller can resume, builds and retains
    /// candidates.
    fn read_dir_page_with(
        &self,
        io: &dyn LoaderIo,
        dir: &Path,
        limit: usize,
        allow_snapshot: bool,
    ) -> Result<DirPageStep, InputError> {
        let key = path_key(dir);
        let (after, cached) = {
            let dirs = self.dirs.lock().expect("seam memo lock");
            match dirs.get(&key) {
                None => (None, None),
                Some(state) => {
                    if let Some(error) = &state.failure {
                        return Err(error.clone());
                    }
                    if state.terminal() {
                        return Ok(DirPageStep::done());
                    }
                    (state.cursor.clone(), state.snapshot.clone())
                }
            }
        };
        self.misses.fetch_add(1, Ordering::Relaxed);
        let fetched = self.fetch_dir_page(
            io,
            dir,
            limit,
            after.as_ref(),
            cached.as_ref(),
            allow_snapshot,
        );
        self.pages.fetch_add(1, Ordering::Relaxed);
        let (page, fresh) = match fetched {
            Ok(fetched) => fetched,
            Err(error) => {
                let mut dirs = self.dirs.lock().expect("seam memo lock");
                let MemoDirs {
                    dirs: map,
                    snapshot_bytes,
                    snapshot_count,
                    ..
                } = &mut *dirs;
                let state = map.entry(key).or_default();
                // A concurrent page may have advanced the directory past the
                // point this call started from: then this failure belongs to a
                // page nobody is waiting for, and the advanced state is the
                // answer.
                if state.cursor == after && !state.terminal() {
                    state.failure = Some(error.clone());
                    state.cursor = None;
                    release_snapshot(state, snapshot_bytes, snapshot_count);
                }
                return Err(error);
            }
        };
        let mut dirs = self.dirs.lock().expect("seam memo lock");
        let MemoDirs {
            dirs: map,
            snapshot_bytes,
            snapshot_count,
            peak_bytes,
            retained_peak_bytes,
            ..
        } = &mut *dirs;
        let state = map.entry(key).or_default();
        if state.cursor != after || state.terminal() {
            // A concurrent call advanced this directory while ours was in
            // flight; the page it already merged is the answer. A snapshot this
            // call built is dropped without being charged.
            return Ok(DirPageStep::done());
        }
        merge_listing(&mut state.listing, &page.listing);
        state.merged_pages += 1;
        // A provider that answers the very cursor it was handed made no
        // progress; treating that as a continuation would loop forever.
        let stalled = page.next.is_some() && page.next == after;
        if page.listing.truncated() || stalled {
            state.hard_truncated = true;
            state.cursor = None;
            release_snapshot(state, snapshot_bytes, snapshot_count);
            return Ok(DirPageStep {
                page: page.listing,
                more: false,
            });
        }
        match page.next {
            Some(next) => {
                state.cursor = Some(next);
                if let Some(snapshot) = fresh {
                    let mut ledger = SnapshotLedger {
                        per_dir: self.dir_snapshot_per_dir,
                        budget: self.dir_snapshot_budget,
                        bytes: snapshot_bytes,
                        count: snapshot_count,
                        peak: peak_bytes,
                        retained_peak: retained_peak_bytes,
                    };
                    retain_snapshot(state, snapshot, &mut ledger);
                }
                Ok(DirPageStep {
                    page: page.listing,
                    more: true,
                })
            }
            None => {
                state.complete = true;
                state.cursor = None;
                release_snapshot(state, snapshot_bytes, snapshot_count);
                Ok(DirPageStep {
                    page: page.listing,
                    more: false,
                })
            }
        }
    }

    /// Reserve candidate bytes for one first-page build.
    ///
    /// The reservation is `min(per-directory ceiling, budget - retained -
    /// reserved)`; `None` when nothing is left. Reserving before the provider
    /// runs is what bounds concurrent first pages: each build may retain at most
    /// its own reservation, so the sum of in-flight builds and retained
    /// candidates can never exceed the memo's budget.
    fn reserve_snapshot_budget(&self) -> Option<usize> {
        let mut dirs = self.dirs.lock().expect("seam memo lock");
        let free = self
            .dir_snapshot_budget
            .saturating_sub(dirs.snapshot_bytes)
            .saturating_sub(dirs.reserved_bytes);
        let reservation = self.dir_snapshot_per_dir.min(free);
        if reservation == 0 {
            return None;
        }
        dirs.reserved_bytes += reservation;
        dirs.peak_bytes = dirs
            .peak_bytes
            .max(dirs.snapshot_bytes + dirs.reserved_bytes);
        Some(reservation)
    }

    /// Release a reservation whether its build succeeded or failed.
    fn release_snapshot_reservation(&self, reservation: usize) {
        let mut dirs = self.dirs.lock().expect("seam memo lock");
        dirs.reserved_bytes = dirs.reserved_bytes.saturating_sub(reservation);
    }

    /// Fetch one page, from the memo's candidate snapshot when it has one, from
    /// a first page plus candidates on the provider's first page, and from the
    /// provider's streaming page otherwise.
    ///
    /// A freshly built snapshot is returned beside the page so the caller can
    /// charge and retain it under the same lock that merges the page; a
    /// snapshot that cannot be retained is simply dropped, and the next page
    /// takes the streaming path.
    fn fetch_dir_page(
        &self,
        io: &dyn LoaderIo,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
        cached: Option<&Arc<DirSnapshot>>,
        allow_snapshot: bool,
    ) -> Result<(DirPage, Option<Arc<DirSnapshot>>), InputError> {
        if allow_snapshot
            && after.is_none()
            && self.dir_snapshot_budget > 0
            && let Some(reservation) = self.reserve_snapshot_budget()
        {
            // The reservation is the most this build may retain; the
            // provider stops collecting at that bound, so the transient
            // candidate storage plus every other in-flight build stays
            // inside the memo's budget.
            let fetched = io.read_dir_page_snapshot(dir, limit, reservation);
            self.release_snapshot_reservation(reservation);
            match fetched? {
                Some(DirPageSnapshot::Cached { snapshot, page }) => {
                    self.dir_enumerations.fetch_add(1, Ordering::Relaxed);
                    self.dir_enumerated_entries
                        .fetch_add(snapshot.len(), Ordering::Relaxed);
                    return Ok((page, Some(snapshot)));
                }
                Some(DirPageSnapshot::Uncached { page, entries }) => {
                    self.dir_enumerations.fetch_add(1, Ordering::Relaxed);
                    self.dir_enumerated_entries
                        .fetch_add(entries, Ordering::Relaxed);
                    return Ok((page, None));
                }
                // The provider cannot enumerate a directory once; fall
                // through to its streaming page.
                None => {}
            }
        }
        match cached {
            Some(snapshot) => io
                .read_dir_page_from(snapshot, limit, after)
                .map(|page| (page, None)),
            None => io.read_dir_page(dir, limit, after).map(|page| (page, None)),
        }
    }

    /// The **single-shot** listing of one directory, exactly as
    /// defined it.
    ///
    /// A memo hit serves the accumulated listing with
    /// `truncated = !complete || hard_truncated || failure` — a directory the
    /// loader has not finished paging reads as a truncated prefix, never as a
    /// whole one. On a miss this fetches **exactly one page** and stores the
    /// partial state; it never loops pages, because a query must not drive IO.
    /// A caller that needs the whole directory pages it explicitly through
    /// [`read_dir_page`](Self::read_dir_page).
    ///
    /// The memo is scoped to one observation, so the `limit` a caller passes
    /// matters only on the first read of a path: a later caller with a
    /// different limit is served the accumulation the memo already holds (its
    /// own truncation fact included).
    ///
    /// A single-shot read never builds a candidate snapshot: it
    /// cannot resume the enumeration it would pay for, and a resolver probe of
    /// a very wide directory must stay bounded. A directory read this way is
    /// still accumulated for later readers; a caller that pages it explicitly
    /// ([`read_dir_page`](Self::read_dir_page)) takes the candidate path.
    pub fn read_dir(
        &self,
        io: &dyn LoaderIo,
        dir: &Path,
        limit: usize,
    ) -> Result<DirListing, InputError> {
        let key = path_key(dir);
        if let Some(state) = self.dirs.lock().expect("seam memo lock").get(&key) {
            return state.answer();
        }
        self.read_dir_page_with(io, dir, limit, false)?;
        let dirs = self.dirs.lock().expect("seam memo lock");
        dirs.get(&key)
            .expect("a fetched page stores its directory state")
            .answer()
    }

    /// Whether the memo has begun enumerating `dir` and has **not** finished:
    /// its accumulated listing is a prefix (a live continuation, a
    /// mid-enumeration failure, or a hard page truncation).
    pub fn dir_prefix(&self, dir: &Path) -> bool {
        self.dirs
            .lock()
            .expect("seam memo lock")
            .get(&path_key(dir))
            .is_some_and(|state| state.merged_pages > 0 && !state.complete)
    }

    /// Whether the accumulation for `dir` can still **grow**: the enumeration
    /// is partial and no hard truncation or failure has ended it, so the loader
    /// must push the directory back for another page. `false` for a complete,
    /// hard-truncated or failed directory, and for one the memo has never seen.
    ///
    /// Together with [`holds_dir`](Self::holds_dir) this is also "would another
    /// [`read_dir_page`](Self::read_dir_page) reach the provider": a directory
    /// the memo has never seen needs its first page, a growable one needs its
    /// next, and a terminal one is a free memo hit.
    pub fn dir_more(&self, dir: &Path) -> bool {
        self.dirs
            .lock()
            .expect("seam memo lock")
            .get(&path_key(dir))
            .is_some_and(|state| state.merged_pages > 0 && !state.terminal())
    }

    /// How many reads reached the provider (memo hits excluded): a successful
    /// read, a failed one, a read refused from the provider's own size answer,
    /// and one provider directory **page** all count as the attempted provider
    /// call they are. For a directory read as one page this is the same number
    /// a single-shot read always produced; a directory enumerated over several
    /// pages counts once per page.
    pub fn misses(&self) -> usize {
        self.misses.load(Ordering::Relaxed)
    }

    /// Provider directory **pages** fetched, successful or not. Distinct from
    /// [`dir_calls`](Self::dir_calls), which counts distinct paths: a very wide
    /// directory is one call and many pages, and it is the page count a budget
    /// must bound to keep one directory from monopolising a batch or a load.
    pub fn dir_pages(&self) -> usize {
        self.pages.load(Ordering::Relaxed)
    }

    /// Text reads that reached the provider: successes, memoized failures and
    /// reads refused from the provider's own size answer ([`read_text`](Self::read_text)),
    /// one per distinct path. A memo hit is not a provider call and is not
    /// counted. The size refusal is counted because the load *attempted* the
    /// read and the provider answered the size question that stopped it — the
    /// budget's unit is an attempted provider read, "successful or not".
    pub fn text_calls(&self) -> usize {
        self.texts.lock().expect("seam memo lock").len()
            + self.text_failures.lock().expect("seam memo lock").len()
            + self.preview_reads.load(Ordering::Relaxed)
    }

    /// Record one bounded binary preview read the loader performed.
    ///
    /// The read bypasses the text memo (an image is not text) but must still
    /// spend the loader's file and byte budgets: the batch checks and the load
    /// report read those budgets from [`text_calls`](Self::text_calls) and
    /// [`text_bytes`](Self::text_bytes). This notes one attempted provider
    /// read and the bytes it materialised.
    pub fn note_preview_read(&self, bytes: usize) {
        self.preview_reads.fetch_add(1, Ordering::Relaxed);
        self.preview_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    /// Directory **listings** that reached the provider: successes *and*
    /// memoized failures, one per distinct path. A memo hit is not a provider
    /// call and is not counted, and a directory enumerated over several pages
    /// is still one distinct path — see [`dir_pages`](Self::dir_pages) for the
    /// page count.
    pub fn dir_calls(&self) -> usize {
        self.dirs.lock().expect("seam memo lock").len()
    }

    /// Bytes of text this memo has materialised: the summed byte length of the
    /// texts it retains. A read that failed, a file refused as oversized, and a
    /// memo hit all leave the counter where it was, so a per-batch byte budget
    /// measured as a delta of this value prices exactly the new text one batch
    /// pulled in.
    pub fn text_bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed) + self.preview_bytes.load(Ordering::Relaxed)
    }

    /// Whether `file`'s text, or the failure reading it, is already memoized:
    /// reading it again would not reach the provider.
    pub fn holds_text(&self, file: &Path) -> bool {
        let key = path_key(file);
        self.texts
            .lock()
            .expect("seam memo lock")
            .contains_key(&key)
            || self
                .text_failures
                .lock()
                .expect("seam memo lock")
                .contains_key(&key)
    }

    /// The text this memo already gathered for `file`, or `None` when the read
    /// never happened (or failed). Never reaches the provider: the loader uses
    /// it to re-read what it has **already** paid for — the `oh-package.json5`
    /// it read after the walk names its module as a package, and the second
    /// walk that publishes workspace-package entries must resolve that name
    /// without a fresh provider call.
    pub fn held_text(&self, file: &Path) -> Option<Arc<str>> {
        self.held_file_text(file).map(|text| text.shared())
    }

    /// [`held_text`](Self::held_text)'s generation twin: the handle the memo
    /// holds, without materialising a shared allocation for a mapped one
    pub fn held_file_text(&self, file: &Path) -> Option<FileText> {
        self.texts
            .lock()
            .expect("seam memo lock")
            .get(&path_key(file))
            .cloned()
    }

    /// Whether `dir`'s listing, or the failure listing it, is already
    /// memoized: listing it again would not reach the provider.
    ///
    /// Since a memoized directory may be **partial**: the memo
    /// serves its accumulated listing, but [`read_dir_page`](Self::read_dir_page)
    /// would still reach the provider for the next page. A caller bounding page
    /// work asks [`dir_more`](Self::dir_more) (with this for the first page)
    /// rather than this alone.
    pub fn holds_dir(&self, dir: &Path) -> bool {
        self.dirs
            .lock()
            .expect("seam memo lock")
            .contains_key(&path_key(dir))
    }

    /// Directories the provider could not list for a reason other than "not
    /// found" (permissions, a bad encoding), sorted by path. The view cannot
    /// answer for these: a caller must not infer that their children are
    /// absent. A directory that failed **after** some pages were merged is
    /// reported here too: its accumulated listing is a prefix, so the children
    /// the failure hid are equally unknown.
    pub fn unlistable_dirs(&self) -> Vec<(PathBuf, InputError)> {
        self.dirs
            .lock()
            .expect("seam memo lock")
            .iter()
            .filter_map(|(path, state)| match &state.failure {
                Some(error) if !error.is_not_found() => Some((path.clone(), error.clone())),
                _ => None,
            })
            .collect()
    }

    /// Paths the provider reported as missing when read as text, sorted.
    pub fn absent_files(&self) -> Vec<PathBuf> {
        self.text_failures
            .lock()
            .expect("seam memo lock")
            .iter()
            .filter(|(_, error)| error.is_not_found())
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Paths the provider reported as missing when listed, sorted.
    ///
    /// Only a **first-page** "not found" is here: a directory that answered
    /// entries and then disappeared mid-enumeration is not absent — the memo
    /// holds its prefix, and publishing it as absent would withdraw inputs the
    /// load may have read.
    pub fn absent_dirs(&self) -> Vec<PathBuf> {
        self.dirs
            .lock()
            .expect("seam memo lock")
            .iter()
            .filter(|(_, state)| {
                state.merged_pages == 0
                    && state
                        .failure
                        .as_ref()
                        .is_some_and(|error| error.is_not_found())
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// The texts gathered so far, sorted by path.
    pub fn texts(&self) -> Vec<(PathBuf, FileText)> {
        self.texts
            .lock()
            .expect("seam memo lock")
            .iter()
            .map(|(path, text)| (path.clone(), text.clone()))
            .collect()
    }

    /// How many distinct files this memo holds text for.
    pub fn text_count(&self) -> usize {
        self.texts.lock().expect("seam memo lock").len()
    }

    /// The accumulated listings gathered so far, sorted by path.
    ///
    /// A partially enumerated directory is included with `truncated == true`:
    /// what the memo has is what the load gathered, and the truncation is how
    /// it says the rest is unknown. A directory whose **first** page failed has
    /// no accumulation and is not here (it is in
    /// [`unlistable_dirs`](Self::unlistable_dirs) or
    /// [`absent_dirs`](Self::absent_dirs)).
    pub fn dirs(&self) -> Vec<(PathBuf, DirListing)> {
        self.dirs
            .lock()
            .expect("seam memo lock")
            .iter()
            .filter(|(_, state)| state.merged_pages > 0)
            .map(|(path, state)| (path.clone(), state.materialize()))
            .collect()
    }
}

/// Retain one directory's candidate snapshot when both budgets hold it, charging
/// the accounted bytes under the memo's directory lock.
///
/// A snapshot that does not fit is dropped: the fallback is the streaming page
/// algorithm, so a budget stop is a performance choice, never a completeness or
/// truncation fact.
struct SnapshotLedger<'a> {
    per_dir: usize,
    budget: usize,
    bytes: &'a mut usize,
    count: &'a mut usize,
    peak: &'a mut usize,
    retained_peak: &'a mut usize,
}

fn retain_snapshot(
    state: &mut MemoDir,
    snapshot: Arc<DirSnapshot>,
    ledger: &mut SnapshotLedger<'_>,
) {
    let bytes = snapshot.accounted_bytes();
    if bytes > ledger.per_dir || ledger.bytes.saturating_add(bytes) > ledger.budget {
        return;
    }
    *ledger.bytes += bytes;
    *ledger.count += 1;
    *ledger.peak = (*ledger.peak).max(*ledger.bytes);
    *ledger.retained_peak = (*ledger.retained_peak).max(*ledger.bytes);
    state.snapshot = Some(snapshot);
}

/// Drop a directory's candidate snapshot and release its accounted bytes.
///
/// Called on every terminal transition (complete, hard truncation, failure) and
/// never from a path that keeps the snapshot, so the accounting can only go
/// down when the memory does.
fn release_snapshot(state: &mut MemoDir, snapshot_bytes: &mut usize, snapshot_count: &mut usize) {
    if let Some(snapshot) = state.snapshot.take() {
        *snapshot_bytes = snapshot_bytes.saturating_sub(snapshot.accounted_bytes());
        *snapshot_count = snapshot_count.saturating_sub(1);
    }
}

/// Merge one page's entries into an accumulated listing, keeping each group
/// sorted by file name.
///
/// Pages arrive in ascending `file_name_order`, so appending and re-sorting is
/// a correct merge; it is also the simplest one that cannot depend on the
/// provider's grouping. Each merge grows the accumulation by the page it just
/// fetched, which is what keeps the memo's memory proportional to the entries
/// retained rather than to a page.
fn merge_listing(accumulated: &mut DirListing, page: &DirListing) {
    accumulated.files.extend(page.files.iter().cloned());
    accumulated.dirs.extend(page.dirs.iter().cloned());
    accumulated.other.extend(page.other.iter().cloned());
    accumulated.sort();
}

/// A provider plus a shared read memo, as an [`InputView`].
///
/// `None` answers mean "missing or unreadable"; [`answer_dir`](InputView::answer_dir)
/// and the error kind kept by [`SeamMemo::read_text`]/[`SeamMemo::read_dir`]
/// let a caller tell a deleted path from one the provider could not answer
/// for.
///
/// The view also carries the **page size** its directory reads are bounded by:
/// [`new`](Self::new) uses [`DEFAULT_DIR_ENTRY_LIMIT`], and the loader replaces
/// it with the budget's own cap ([`with_entry_limit`](Self::with_entry_limit))
/// so one project load's pages are bounded by one policy. A single-shot read of
/// a directory past the page size answers with its `truncated` flag set, which
/// the loader folds into its report; the loader's own source and resource walks
/// are paged through [`SeamMemo::read_dir_page`] and enumerate such a directory
/// completely instead.
#[derive(Debug, Clone)]
pub struct SeamView<'a> {
    /// The provider, held by `Arc` rather than borrowed: a resumable project
    /// build outlives the call that started it, so the seam it reads
    /// through must be `'static`-capable. Production already holds the provider
    /// as an `Arc`, and a borrowed caller pays one refcount.
    io: Arc<dyn LoaderIo + 'a>,
    memo: Arc<SeamMemo>,
    entry_limit: usize,
    /// Ties the seam to its caller's lifetime for a caller that passes a
    /// borrowed provider; the field is never read.
    _borrow: std::marker::PhantomData<&'a ()>,
}

impl<'a> SeamView<'a> {
    pub fn new(io: &'a dyn LoaderIo) -> SeamView<'a> {
        SeamView {
            io: Arc::new(SharedLoaderIo { io }),
            memo: Arc::new(SeamMemo::new()),
            entry_limit: DEFAULT_DIR_ENTRY_LIMIT,
            _borrow: std::marker::PhantomData,
        }
    }

    /// A seam over an **owned** provider: the same contract as
    /// [`new`](Self::new), for a caller that keeps the seam alive past the call
    /// that built it — a resumable build the host steps across turns.
    pub fn owned(io: Arc<dyn LoaderIo + 'static>) -> SeamView<'static> {
        SeamView {
            io,
            memo: Arc::new(SeamMemo::new()),
            entry_limit: DEFAULT_DIR_ENTRY_LIMIT,
            _borrow: std::marker::PhantomData,
        }
    }

    /// A seam over a caller-owned provider whose lifetime is `'a`.
    pub(crate) fn shared(io: Arc<dyn LoaderIo + 'a>) -> SeamView<'a> {
        SeamView {
            io,
            memo: Arc::new(SeamMemo::new()),
            entry_limit: DEFAULT_DIR_ENTRY_LIMIT,
            _borrow: std::marker::PhantomData,
        }
    }

    /// A second view over the same provider and the same memo.
    pub fn with_memo(io: &'a dyn LoaderIo, memo: Arc<SeamMemo>) -> SeamView<'a> {
        SeamView {
            io: Arc::new(SharedLoaderIo { io }),
            memo,
            entry_limit: DEFAULT_DIR_ENTRY_LIMIT,
            _borrow: std::marker::PhantomData,
        }
    }

    /// The same view with an explicit directory **page size**.
    pub fn with_entry_limit(mut self, entry_limit: usize) -> SeamView<'a> {
        self.entry_limit = entry_limit;
        self
    }

    /// Replace the memo this seam reads through.
    pub fn with_shared_memo(mut self, memo: Arc<SeamMemo>) -> SeamView<'a> {
        self.memo = memo;
        self
    }

    /// The directory page size this view applies to every single-shot
    /// `read_dir` (and that the loader uses as its page size when it pages a
    /// directory itself).
    pub fn entry_limit(&self) -> usize {
        self.entry_limit
    }

    pub fn memo(&self) -> &Arc<SeamMemo> {
        &self.memo
    }

    /// How many reads reached the provider (memo hits excluded).
    pub fn misses(&self) -> usize {
        self.memo.misses()
    }
}

impl InputView for SeamView<'_> {
    fn dir(&self, dir: &Path) -> Option<DirListing> {
        self.memo
            .read_dir(self.io.as_ref(), dir, self.entry_limit)
            .ok()
    }

    fn answer_dir(&self, dir: &Path) -> DirAnswer {
        match self.memo.read_dir(self.io.as_ref(), dir, self.entry_limit) {
            Ok(listing) => DirAnswer::Listed(listing),
            Err(error) if error.is_not_found() => DirAnswer::Missing,
            Err(error) => DirAnswer::Unavailable(error),
        }
    }

    fn text(&self, file: &Path) -> Option<Arc<str>> {
        self.memo.read_text(self.io.as_ref(), file).ok()
    }

    /// The generation behind [`text`](Self::text), without materialising a
    /// shared allocation for a mapped file.
    fn file_text(&self, file: &Path) -> Option<FileText> {
        self.memo.read_file_text(self.io.as_ref(), file).ok()
    }

    fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
        self.io.canonical_dir(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The retention limit the pre-existing listing tests use: the default
    /// bound, so they exercise the un-truncated path.
    const LIMIT: usize = DEFAULT_DIR_ENTRY_LIMIT;

    fn joined(root: &Path, names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(|name| root.join(name)).collect()
    }

    /// A fixture text one byte past the cap: the smallest oversized input.
    ///
    /// It is built in memory (64 MiB + 1 bytes, allocated and dropped inside
    /// the test) and injected through [`MemLoaderIo`]; no file is created on
    /// disk, and the sparse-file case below is the only test that touches the
    /// filesystem.
    fn oversized_text() -> String {
        "x".repeat(MAX_INPUT_FILE_BYTES as usize + 1)
    }

    /// A provider that answers text and nothing else — deliberately one that
    /// **ignores** the size contract, to show the memo catches what a provider
    /// misses. `file_size` is the trait's default (`None`), i.e. "ask
    /// `read_text`".
    #[derive(Debug)]
    struct UncappedIo;

    impl LoaderIo for UncappedIo {
        fn read_text(&self, _file: &Path) -> Result<Arc<str>, InputError> {
            Ok(Arc::from(oversized_text()))
        }

        fn read_dir_page(
            &self,
            dir: &Path,
            _limit: usize,
            _after: Option<&DirCursor>,
        ) -> Result<DirPage, InputError> {
            Err(InputError::not_found(dir))
        }
    }

    #[test]
    fn the_size_cap_is_inside_the_u32_offset_model() {
        // The compile-time assertion next to the constant is the real guard;
        // this states it where a reader of the tests looks, and fails loudly if
        // someone raises the cap past what a `TextSize` can hold.
        assert!(
            MAX_INPUT_FILE_BYTES < u32::MAX as u64,
            "a cap at or above u32::MAX would make every offset conversion wrap"
        );
        assert_eq!(MAX_INPUT_FILE_BYTES, 64 * 1024 * 1024);
    }

    #[test]
    fn memory_io_reports_a_size_without_reading_and_refuses_text_past_the_cap() {
        let io = MemLoaderIo::new();
        io.add_file("/project/huge.ets", oversized_text())
            .add_file("/project/small.ets", "small")
            .add_dir("/project/lib");

        assert_eq!(
            io.file_size(Path::new("/project/small.ets")),
            Some(5),
            "the size is answered from the registered text, without a content read"
        );
        assert_eq!(
            io.file_size(Path::new("/project/huge.ets")),
            Some(MAX_INPUT_FILE_BYTES + 1)
        );
        assert_eq!(
            io.file_size(Path::new("/project/lib")),
            None,
            "a directory has no text size to report"
        );
        assert_eq!(io.file_size(Path::new("/project/gone.ets")), None);

        let error = io
            .read_text(Path::new("/project/huge.ets"))
            .expect_err("past the per-file input limit");
        assert!(
            !error.is_not_found(),
            "an oversized file exists: the refusal must never read as absence"
        );
        let message = error.to_string();
        assert!(
            message.contains(&MAX_INPUT_FILE_BYTES.to_string()),
            "the message names the limit: {message}"
        );
        assert!(
            message.contains(&(MAX_INPUT_FILE_BYTES + 1).to_string()),
            "the message names the observed size: {message}"
        );
        // The refusal is a provider call like any other: it is in the op log,
        // failed, which is how a test observes that the loader asked at all.
        assert!(
            io.log()
                .iter()
                .any(|op| !op.ok() && op.path() == Path::new("/project/huge.ets")),
            "the refusal is logged as a failed read: {:?}",
            io.log()
        );
        assert!(
            io.read_text(Path::new("/project/small.ets")).is_ok(),
            "the cap refuses only what is past it"
        );
    }

    #[test]
    fn the_memo_refuses_an_oversized_file_before_the_content_read() {
        let io = MemLoaderIo::new();
        io.add_file("/project/huge.ets", oversized_text());
        io.clear_log();

        let memo = SeamMemo::new();
        let error = memo
            .read_text(&io, Path::new("/project/huge.ets"))
            .expect_err("past the per-file input limit");
        assert!(!error.is_not_found());
        assert!(error.to_string().contains("per-file input limit"));
        assert_eq!(
            io.read_count(),
            0,
            "the refusal came from the provider's size answer: its content was never read"
        );
        assert_eq!(
            memo.text_calls(),
            1,
            "the refusal is an attempted provider read and the budget counts it"
        );
        assert_eq!(memo.misses(), 1);
        assert!(
            memo.holds_text(Path::new("/project/huge.ets")),
            "the refusal is memoized like any other answer"
        );
        assert!(
            memo.texts().is_empty(),
            "no oversized text was published into the memo"
        );
        assert!(
            memo.absent_files().is_empty(),
            "a size refusal is not a missing path"
        );
    }

    #[test]
    fn a_provider_that_ignores_the_cap_cannot_publish_oversized_text() {
        let memo = SeamMemo::new();
        let error = memo
            .read_text(&UncappedIo, Path::new("/project/huge.ets"))
            .expect_err("the memo re-checks what a provider returned");
        assert!(!error.is_not_found());
        assert!(
            error.to_string().contains("per-file input limit"),
            "the refusal is the same one the providers produce: {error}"
        );
        assert!(
            memo.texts().is_empty(),
            "oversized text never reaches the memo's text table"
        );
        assert!(memo.holds_text(Path::new("/project/huge.ets")));
        assert_eq!(memo.text_calls(), 1);
    }

    #[test]
    fn fs_provider_refuses_a_sparse_file_past_the_limit_without_reading_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sparse = dir.path().join("huge.ets");
        // A *sparse* file: one byte past the limit as far as the filesystem is
        // concerned, with no data blocks behind it — no multi-gigabyte file is
        // created and the metadata call is what answers.
        let handle = std::fs::File::create(&sparse).expect("create sparse file");
        handle
            .set_len(MAX_INPUT_FILE_BYTES + 1)
            .expect("set sparse length");
        drop(handle);

        let io = FsLoaderIo;
        assert_eq!(
            io.file_size(&sparse),
            Some(MAX_INPUT_FILE_BYTES + 1),
            "the capability answers without reading the content"
        );
        let error = io
            .read_text(&sparse)
            .expect_err("past the per-file input limit");
        assert!(!error.is_not_found());
        assert!(
            error.to_string().contains("per-file input limit"),
            "the production provider states the limit: {error}"
        );
        assert_eq!(io.file_size(dir.path()), None, "a directory has no size");
        assert_eq!(io.file_size(&dir.path().join("gone.ets")), None);
        assert!(
            io.read_text(&dir.path().join("gone.ets")).is_err(),
            "the size answer is never the read's answer"
        );
    }

    #[test]
    fn memory_io_reads_registered_inputs_and_lists_parents() {
        let io = MemLoaderIo::new();
        io.add_file("/project/src/main.ets", "export const main = 1;")
            .add_file("/project/src/helper.ets", "export const helper = 1;")
            .add_dir("/project/src/empty");

        assert_eq!(
            io.read_text(Path::new("/project/src/main.ets"))
                .expect("registered file")
                .as_ref(),
            "export const main = 1;"
        );
        let listing = io
            .read_dir(Path::new("/project/src"), LIMIT)
            .expect("listing");
        assert_eq!(
            listing.files,
            joined(Path::new("/project/src"), &["helper.ets", "main.ets"])
        );
        assert_eq!(listing.dirs, joined(Path::new("/project/src"), &["empty"]));
        // A directory is listed but is not text.
        assert!(io.read_text(Path::new("/project/src/empty")).is_err());
        // A file is text but is not a directory.
        assert!(
            io.read_dir(Path::new("/project/src/main.ets"), LIMIT)
                .is_err()
        );
    }

    #[test]
    fn memory_io_reports_missing_and_unreadable_paths_without_panicking() {
        let io = MemLoaderIo::new();
        io.add_file("/project/a.ets", "a")
            .fail("/project/b.ets", "permission denied");

        let missing = io
            .read_text(Path::new("/project/absent.ets"))
            .expect_err("missing file");
        assert_eq!(
            missing,
            InputError::NotFound {
                path: PathBuf::from("/project/absent.ets")
            }
        );
        let unreadable = io
            .read_text(Path::new("/project/b.ets"))
            .expect_err("injected failure");
        assert!(!unreadable.is_not_found());
        assert_eq!(unreadable.path(), Path::new("/project/b.ets"));
        assert!(
            io.read_dir(Path::new("/project"), LIMIT).is_ok(),
            "a failure for one path does not break its parent"
        );
        assert!(
            io.read_text(Path::new("/project/absent.ets")).is_err(),
            "repeated failures stay failures"
        );
    }

    #[test]
    fn memory_io_records_every_read_in_order() {
        let io = MemLoaderIo::new();
        io.add_file("/project/a.ets", "a");
        io.clear_log();
        assert!(io.read_text(Path::new("/project/a.ets")).is_ok());
        assert!(io.read_dir(Path::new("/project"), LIMIT).is_ok());
        assert!(io.read_text(Path::new("/project/missing.ets")).is_err());

        assert_eq!(io.read_count(), 3);
        assert_eq!(
            io.text_reads(),
            vec![
                PathBuf::from("/project/a.ets"),
                PathBuf::from("/project/missing.ets")
            ]
        );
        assert_eq!(io.dir_reads(), vec![PathBuf::from("/project")]);
        assert_eq!(
            io.log(),
            vec![
                LoadOp::ReadText {
                    path: PathBuf::from("/project/a.ets"),
                    ok: true
                },
                LoadOp::ReadDir {
                    path: PathBuf::from("/project"),
                    ok: true
                },
                LoadOp::ReadText {
                    path: PathBuf::from("/project/missing.ets"),
                    ok: false
                },
            ]
        );
    }

    #[test]
    fn memory_io_removal_detaches_from_the_parent_listing() {
        let io = MemLoaderIo::new();
        io.add_file("/project/a.ets", "a")
            .add_file("/project/b.ets", "b");
        assert!(io.remove("/project/a.ets"));
        assert!(!io.remove("/project/a.ets"));
        let listing = io.read_dir(Path::new("/project"), LIMIT).expect("listing");
        assert_eq!(listing.files, joined(Path::new("/project"), &["b.ets"]));
    }

    #[test]
    fn dir_listing_splits_kinds_and_sorts() {
        let root = Path::new("/project");
        let listing = DirListing::new(
            vec![root.join("b.ets"), root.join("a.ets")],
            vec![root.join("zeta"), root.join("alpha")],
            vec![root.join("dangling")],
        );
        assert_eq!(listing.files, joined(root, &["a.ets", "b.ets"]));
        assert_eq!(listing.dirs, joined(root, &["alpha", "zeta"]));
        assert_eq!(listing.other, joined(root, &["dangling"]));
        assert!(listing.has_file("a.ets"));
        assert!(listing.has_dir("alpha"));
        assert!(!listing.has_file("dangling"));
        assert_eq!(listing.len(), 5);
        assert_eq!(listing.retained(), 5);
        assert!(!listing.truncated(), "`new` builds a complete listing");

        let bounded = DirListing::new_truncated(
            vec![root.join("b.ets"), root.join("a.ets")],
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(bounded.files, joined(root, &["a.ets", "b.ets"]));
        assert_eq!(bounded.retained(), 2);
        assert!(bounded.truncated(), "`new_truncated` marks the prefix");
    }

    #[test]
    fn input_view_is_file_uses_the_parent_listing() {
        let root = PathBuf::from("/project");
        let mut inputs = BTreeMap::new();
        inputs.insert(
            root.clone(),
            DirListing::new(
                vec![root.join("a.ets")],
                vec![root.join("lib")],
                vec![root.join("dangling.ets")],
            ),
        );
        let view = ListingView(inputs);
        assert!(view.is_file(&root.join("a.ets")));
        assert!(!view.is_file(&root.join("missing.ets")));
        assert!(
            !view.is_file(&root.join("dangling.ets")),
            "a dangling symlink is not a file"
        );
        assert!(view.is_dir(&root));
        assert!(!view.is_dir(&root.join("lib")), "the child is not listed");
    }

    #[derive(Debug)]
    struct ListingView(BTreeMap<PathBuf, DirListing>);

    impl InputView for ListingView {
        fn dir(&self, dir: &Path) -> Option<DirListing> {
            self.0.get(dir).cloned()
        }

        fn text(&self, _file: &Path) -> Option<Arc<str>> {
            None
        }
    }

    #[test]
    fn seam_memo_reads_each_path_once_and_reports_misses() {
        let io = MemLoaderIo::new();
        io.add_file("/project/a.ets", "a");
        let memo = Arc::new(SeamMemo::new());
        let view = SeamView::with_memo(&io, memo.clone());
        assert_eq!(view.text(Path::new("/project/a.ets")).as_deref(), Some("a"));
        assert_eq!(view.text(Path::new("/project/a.ets")).as_deref(), Some("a"));
        assert_eq!(memo.misses(), 1, "the second read is a memo hit");
        assert!(view.text(Path::new("/project/missing.ets")).is_none());
        assert!(view.text(Path::new("/project/missing.ets")).is_none());
        assert_eq!(
            memo.misses(),
            2,
            "a failure is memoized too: one consistent view per memo"
        );
        assert_eq!(memo.texts().len(), 1);
        assert_eq!(
            memo.absent_files(),
            vec![PathBuf::from("/project/missing.ets")]
        );
    }

    #[test]
    fn fs_provider_reads_a_real_directory_and_reports_missing_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a.ets"), "a").expect("write");
        std::fs::create_dir(dir.path().join("sub")).expect("dir");
        let io = FsLoaderIo;
        assert_eq!(
            io.read_text(&dir.path().join("a.ets"))
                .expect("text")
                .as_ref(),
            "a"
        );
        let listing = io.read_dir(dir.path(), LIMIT).expect("listing");
        assert!(listing.has_file("a.ets"));
        assert!(listing.has_dir("sub"));
        assert!(io.read_text(&dir.path().join("gone.ets")).is_err());
        assert!(io.read_dir(&dir.path().join("gone"), LIMIT).is_err());
    }

    /// A deterministic shuffle (seeded Fisher-Yates over a small LCG): the
    /// contract must not depend on the order a backing store enumerates in, and
    /// a fixed seed keeps the test reproducible.
    fn shuffled(mut items: Vec<PathBuf>, seed: u64) -> Vec<PathBuf> {
        let mut state = seed | 1;
        for index in (1..items.len()).rev() {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let pick = (state >> 33) as usize % (index + 1);
            items.swap(index, pick);
        }
        items
    }

    fn paths(root: &str, names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|name| Path::new(root).join(name))
            .collect()
    }

    #[test]
    fn the_retained_prefix_does_not_depend_on_the_scan_order() {
        let all = paths("/p", &["a.ets", "b.ets", "c.ets", "d.ets", "e.ets"]);
        let expected: Vec<PathBuf> = all[..3].to_vec();
        for seed in [1, 2, 3, 7, 11, 99] {
            let order = shuffled(all.clone(), seed);
            let (kept, more) =
                retain_smallest(order.into_iter().map(Ok), 3, None).expect("no entry error");
            assert_eq!(kept, expected, "seed {seed}: the smallest three, sorted");
            assert!(more, "seed {seed}: two entries remain beyond the page");
        }
    }

    /// A page's cursor filters the scan: entries at or before it belong to an
    /// earlier page, and the retained set is the smallest names strictly after
    /// it — independently of scan order.
    #[test]
    fn a_page_cursor_selects_only_the_entries_after_it() {
        let all = paths("/p", &["a.ets", "b.ets", "c.ets", "d.ets", "e.ets"]);
        let cursor = DirCursor::new(PathBuf::from("/p/b.ets"));
        for seed in [1, 2, 3, 7, 11, 99] {
            let order = shuffled(all.clone(), seed);
            let (kept, more) = retain_smallest(order.into_iter().map(Ok), 2, Some(&cursor))
                .expect("no entry error");
            assert_eq!(
                kept,
                paths("/p", &["c.ets", "d.ets"]),
                "seed {seed}: the smallest two after the cursor"
            );
            assert!(more, "seed {seed}: e.ets remains beyond the page");
        }
        // A cursor that is not a present entry is a strict lower bound.
        let absent = DirCursor::new(PathBuf::from("/p/bb.ets"));
        let (kept, more) = retain_smallest(all.clone().into_iter().map(Ok), 8, Some(&absent))
            .expect("no entry error");
        assert_eq!(kept, paths("/p", &["c.ets", "d.ets", "e.ets"]));
        assert!(!more, "everything after the cursor fit the page");
    }

    #[test]
    fn a_scan_error_fails_the_whole_listing() {
        let error = InputError::unreadable("/p", "the entry could not be reported");
        let result = retain_smallest(
            vec![Ok(PathBuf::from("/p/a.ets")), Err(error)].into_iter(),
            8,
            None,
        );
        assert!(
            result.is_err(),
            "an entry the store cannot report is a listing failure, not a silent skip"
        );
    }

    #[test]
    fn fs_bounded_listing_keeps_the_stable_prefix_at_every_boundary() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in ["a.ets", "b.ets", "c.ets", "d.ets"] {
            std::fs::write(dir.path().join(name), name).expect("write");
        }
        let io = FsLoaderIo;

        // Exactly N: nothing was dropped.
        let exact = io.read_dir(dir.path(), 4).expect("listing");
        assert_eq!(exact.retained(), 4);
        assert!(!exact.truncated(), "exactly N entries are not a truncation");

        // N+1: the smallest N survive.
        let one_over = io.read_dir(dir.path(), 3).expect("listing");
        assert_eq!(one_over.retained(), 3);
        assert!(one_over.truncated());
        assert!(one_over.has_file("a.ets"));
        assert!(one_over.has_file("b.ets"));
        assert!(one_over.has_file("c.ets"));
        assert!(!one_over.has_file("d.ets"), "the largest name is dropped");

        // N=1.
        let one = io.read_dir(dir.path(), 1).expect("listing");
        assert_eq!(one.retained(), 1);
        assert!(one.truncated());
        assert!(one.has_file("a.ets"));

        // N=0 on a non-empty directory: nothing retained, and that is a
        // truncation.
        let zero = io.read_dir(dir.path(), 0).expect("listing");
        assert_eq!(zero.retained(), 0);
        assert!(zero.truncated());
        assert!(zero.is_empty());

        // N=0 on an **empty** directory: nothing retained, but nothing was
        // dropped either.
        let empty = tempfile::tempdir().expect("tempdir");
        let empty_listing = io.read_dir(empty.path(), 0).expect("listing");
        assert_eq!(empty_listing.retained(), 0);
        assert!(
            !empty_listing.truncated(),
            "an empty directory has no entry to drop"
        );
    }

    #[test]
    fn memory_and_filesystem_providers_retain_the_same_stable_prefix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let io = MemLoaderIo::new();
        for name in ["a.ets", "b.ets", "c.ets", "d.ets"] {
            std::fs::write(dir.path().join(name), name).expect("write");
            io.add_file(dir.path().join(name), name);
        }
        std::fs::create_dir(dir.path().join("sub")).expect("dir");
        io.add_dir(dir.path().join("sub"));

        for limit in 0..=6 {
            let fs = FsLoaderIo.read_dir(dir.path(), limit).expect("fs listing");
            let mem = io.read_dir(dir.path(), limit).expect("memory listing");
            assert_eq!(fs.files, mem.files, "limit {limit}: files");
            assert_eq!(fs.dirs, mem.dirs, "limit {limit}: dirs");
            assert_eq!(fs.other, mem.other, "limit {limit}: other");
            assert_eq!(
                fs.truncated(),
                mem.truncated(),
                "limit {limit}: the two providers agree on truncation"
            );
            assert!(
                fs.retained() <= limit,
                "limit {limit}: reconciliation may never exceed the request"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn fs_bounded_listing_classifies_symlinks_like_the_pre_seam_probe() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("target.ets"), "x").expect("write");
        std::fs::create_dir(dir.path().join("realdir")).expect("dir");
        symlink(dir.path().join("target.ets"), dir.path().join("file-link")).expect("symlink");
        symlink(dir.path().join("realdir"), dir.path().join("dir-link")).expect("symlink");
        symlink(dir.path().join("missing"), dir.path().join("dangling")).expect("symlink");

        let listing = FsLoaderIo.read_dir(dir.path(), 16).expect("listing");
        assert!(!listing.truncated());
        assert!(listing.has_file("target.ets"));
        assert!(
            listing.has_file("file-link"),
            "a symlink to a file is a file (the kind follows symlinks)"
        );
        assert!(listing.has_dir("realdir"));
        assert!(
            listing.has_dir("dir-link"),
            "a symlink to a directory is a directory"
        );
        assert!(
            listing
                .other
                .iter()
                .any(|path| path.file_name().and_then(|name| name.to_str()) == Some("dangling")),
            "a dangling symlink is neither a file nor a directory: {:?}",
            listing.other
        );
    }

    #[test]
    fn a_truncated_listing_survives_the_memo_the_transaction_and_the_store() {
        use crate::base_db::{InputTransaction, Inputs, LayeredView};
        let dir = Path::new("/p/src");
        let io = MemLoaderIo::new();
        io.add_file("/p/src/a.ets", "a")
            .add_file("/p/src/b.ets", "b");

        let memo = SeamMemo::new();
        let first = memo.read_dir(&io, dir, 1).expect("bounded listing");
        assert!(first.truncated());
        assert_eq!(first.retained(), 1);
        let second = memo.read_dir(&io, dir, 1).expect("memo hit");
        assert_eq!(second, first, "the memo serves the same bounded listing");
        assert!(
            second.truncated(),
            "the memo may not launder a truncated listing into a complete one"
        );

        let mut transaction = InputTransaction::new();
        transaction.set_dir(dir, first.clone());
        let mut inputs = Inputs::new();
        transaction.apply(&mut inputs);
        let stored = inputs.dir(dir).expect("published listing");
        assert!(
            stored.truncated(),
            "the transaction and the store keep the truncation fact"
        );

        let view = LayeredView::new(&inputs, &io);
        match view.answer_dir(dir) {
            DirAnswer::Listed(listing) => assert!(
                listing.truncated(),
                "the frozen projection keeps the truncation fact"
            ),
            other => panic!("the published listing must answer: {other:?}"),
        }
    }

    /// A view that answers **every** [`InputView`] method with a value the
    /// trait's own default could not produce, so a forwarding adapter can be
    /// checked method by method rather than only where production calls it.
    ///
    /// The values are deliberately inverted where a default is derivable:
    /// `answer_dir` says `Unavailable` although `dir` lists, `canonical_dirs`
    /// disagrees with `canonical_dir`, `is_dir` says no although `dir` answers.
    /// A forgotten forward therefore shows up as a difference, not a
    /// coincidence.
    #[derive(Debug)]
    struct EveryMethodView;

    impl InputView for EveryMethodView {
        fn dir(&self, _dir: &Path) -> Option<DirListing> {
            Some(DirListing::new(Vec::new(), Vec::new(), Vec::new()))
        }

        fn answer_dir(&self, dir: &Path) -> DirAnswer {
            DirAnswer::Unavailable(InputError::unreadable(dir, "the forwarding probe"))
        }

        fn text(&self, file: &Path) -> Option<Arc<str>> {
            Some(Arc::from(format!("text:{}", file.display())))
        }

        fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
            Some(dir.join("canonical"))
        }

        fn canonical_dirs(&self, dirs: &[PathBuf]) -> Vec<Option<PathBuf>> {
            vec![None; dirs.len()]
        }

        fn is_file(&self, _file: &Path) -> bool {
            true
        }

        fn is_dir(&self, _dir: &Path) -> bool {
            false
        }

        fn is_absent_file(&self, _path: &Path) -> bool {
            true
        }

        fn holds_file(&self, _file: &Path) -> bool {
            true
        }

        fn holds_document(&self, _file: &Path) -> bool {
            true
        }

        fn is_absent_dir(&self, _path: &Path) -> bool {
            true
        }

        fn held_text(&self, file: &Path) -> Option<Arc<str>> {
            Some(Arc::from(format!("held:{}", file.display())))
        }
    }

    /// Every method's answer, in trait order, as one comparable table.
    fn every_method_answer(view: &dyn InputView) -> Vec<(&'static str, String)> {
        let file = Path::new("/p/src/a.ets");
        let dir = Path::new("/p/src");
        vec![
            ("dir", format!("{:?}", view.dir(dir))),
            ("answer_dir", format!("{:?}", view.answer_dir(dir))),
            ("text", format!("{:?}", view.text(file))),
            ("canonical_dir", format!("{:?}", view.canonical_dir(dir))),
            (
                "canonical_dirs",
                format!("{:?}", view.canonical_dirs(&[dir.to_path_buf()])),
            ),
            ("is_file", view.is_file(file).to_string()),
            ("is_dir", view.is_dir(dir).to_string()),
            ("is_absent_file", view.is_absent_file(file).to_string()),
            ("holds_file", view.holds_file(file).to_string()),
            ("holds_document", view.holds_document(file).to_string()),
            ("is_absent_dir", view.is_absent_dir(dir).to_string()),
            ("held_text", format!("{:?}", view.held_text(file))),
        ]
    }

    /// Both shared adapters forward **every** [`InputView`] method.
    ///
    /// This is the guard for a failure mode that is invisible where it happens:
    /// a forwarding impl that omits a method silently falls back to the trait's
    /// default, so the wrapped view's positive observation (`holds_file`,
    /// `holds_document`) reads as "no" and an absence (`is_absent_dir`) reads as
    /// "not known". Nothing fails to compile, and only a caller that asks that
    /// one method notices — the open-document overlay's `holds_document` is the
    /// one this test was written for.
    ///
    /// The expected table is the fixture view's own answers, so the pin is "the
    /// adapter answers what it wraps", not a transcription of twelve values a
    /// reader would have to re-derive.
    #[test]
    fn both_shared_adapters_forward_every_input_view_method() {
        let view = EveryMethodView;
        let expected = every_method_answer(&view);
        let shared = SharedView::new(&view);
        let counted = Rc::new(EveryMethodView);

        let forked = |name: &str, left: &[(&str, String)], right: &[(&str, String)]| {
            for ((method, want), (_, got)) in left.iter().zip(right) {
                assert_eq!(
                    want, got,
                    "`{name}` must forward `{method}` to the view it wraps, not answer the \
                     trait default"
                );
            }
        };
        assert_eq!(expected.len(), every_method_answer(&shared).len());
        forked("SharedView", &expected, &every_method_answer(&shared));
        forked("Rc<T>", &expected, &every_method_answer(counted.as_ref()));
        forked(
            "Rc<SharedView>",
            &expected,
            &every_method_answer(&Rc::new(SharedView::new(&view))),
        );
    }

    /// A provider that answers both defaulted capabilities with a value the
    /// default could not produce.
    #[derive(Debug)]
    struct EveryMethodIo;

    impl LoaderIo for EveryMethodIo {
        fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
            Ok(Arc::from(format!("text:{}", file.display())))
        }

        fn read_dir_page(
            &self,
            _dir: &Path,
            _limit: usize,
            after: Option<&DirCursor>,
        ) -> Result<DirPage, InputError> {
            // The answer depends on the cursor, so a forgotten forward of the
            // paging entry point shows up as a difference rather than a
            // coincidence.
            let marker = after.map_or(0usize, |cursor| cursor.path().as_os_str().len());
            Ok(DirPage {
                listing: DirListing::new(
                    vec![PathBuf::from(format!("/p/src/page-{marker}.ets"))],
                    Vec::new(),
                    Vec::new(),
                ),
                next: None,
            })
        }

        fn file_size(&self, _file: &Path) -> Option<u64> {
            Some(4242)
        }

        fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
            Some(dir.join("canonical"))
        }
    }

    /// [`SharedLoaderIo`] forwards every [`LoaderIo`] capability, `file_size`
    /// and the paging entry point included.
    ///
    /// `file_size` is the capability a forgotten forward silently weakens:
    /// its default is `None`, which reads as "ask `read_text`", so a wrapped
    /// provider loses the cheap pre-read refusal and an oversized file is read
    /// before [`SeamMemo`] can refuse it. The explicit `Some(4242)` is the
    /// assertion that the wrapped provider's answer survives, not just that the
    /// two calls agree. `read_dir_page` is the entry point: a
    /// forgotten forward would fall back to the trait's required-method
    /// compile error rather than a silent default, and the cursor-dependent
    /// answer proves the cursor survives the adapter.
    #[test]
    fn the_shared_loader_io_forwards_every_provider_capability() {
        let io = EveryMethodIo;
        let shared = SharedLoaderIo::new(&io);
        let file = Path::new("/p/src/a.ets");
        let dir = Path::new("/p/src");
        let cursor = DirCursor::new(PathBuf::from("/p/src/page-0.ets"));

        assert_eq!(
            shared.file_size(file),
            Some(4242),
            "the size must not degrade to the `None` default"
        );
        assert_eq!(shared.file_size(file), io.file_size(file));
        assert_eq!(shared.canonical_dir(dir), io.canonical_dir(dir));
        assert_eq!(
            shared.read_text(file).expect("the probe reads"),
            io.read_text(file).expect("the probe reads")
        );
        assert_eq!(
            shared.read_dir(dir, 4).expect("the probe lists"),
            io.read_dir(dir, 4).expect("the probe lists")
        );
        assert_eq!(
            shared
                .read_dir_page(dir, 4, Some(&cursor))
                .expect("the probe pages"),
            io.read_dir_page(dir, 4, Some(&cursor))
                .expect("the probe pages")
        );
        let forwarded = shared
            .read_dir_page(dir, 4, Some(&cursor))
            .expect("the probe pages");
        assert!(
            forwarded
                .listing
                .has_file(&format!("page-{}.ets", cursor.path().as_os_str().len())),
            "the cursor reached the wrapped provider: {:?}",
            forwarded.listing
        );
    }
}

/// The file-backed generation seam's own unit tests.
///
/// They live beside the code that opens, maps and re-caches a file because that
/// is the behaviour owner: `text::backing` holds only the pure decision,
/// identity and accounting, and `tests/project/file_backed_text.rs` covers the seam end
/// to end through the loader and the parser.
#[cfg(test)]
mod backing_tests {
    use super::*;
    use crate::text::OwnedReason;
    use std::io::Write;

    /// A temporary tree plus the file written into it.
    struct Fixture {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    impl Fixture {
        fn new(name: &str, text: &str) -> Fixture {
            let dir = tempfile::TempDir::new().expect("temporary directory");
            let path = dir.path().join(name);
            std::fs::write(&path, text).expect("write the generation");
            Fixture { _dir: dir, path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    #[test]
    fn the_production_mapper_maps_a_real_file_and_reads_its_bytes() {
        let fixture = Fixture::new("generation.ets", "line one\nline two\n");
        let mapped = open_mapped_generation(fixture.path(), MAX_INPUT_FILE_BYTES).expect("map");
        assert_eq!(mapped.as_str(), "line one\nline two\n");
        assert_eq!(mapped.len(), 18);
        assert_eq!(mapped.path(), fixture.path());
        assert!(generation_still_matches(&mapped));
        assert!(generation_is_safe_to_read(&mapped));

        let through_the_trait = SystemMapper
            .map(fixture.path(), MAX_INPUT_FILE_BYTES)
            .expect("the shipped mapper maps");
        assert_eq!(through_the_trait.as_str(), "line one\nline two\n");
    }

    #[test]
    fn every_refusal_names_its_reason() {
        let empty = Fixture::new("empty.ets", "");
        assert_eq!(
            open_mapped_generation(empty.path(), MAX_INPUT_FILE_BYTES).err(),
            Some(OwnedReason::Empty)
        );

        let ten = Fixture::new("ten.ets", "0123456789");
        assert_eq!(
            open_mapped_generation(ten.path(), 4).err(),
            Some(OwnedReason::TooLarge)
        );
        assert_eq!(
            open_mapped_generation(ten.path(), 10)
                .expect("exactly at the limit")
                .len(),
            10,
            "the limit is inclusive: a file at the cap is a legitimate generation"
        );

        let dir = tempfile::TempDir::new().expect("temporary directory");
        assert_eq!(
            open_mapped_generation(dir.path(), MAX_INPUT_FILE_BYTES).err(),
            Some(OwnedReason::NotRegularFile)
        );
        assert_eq!(
            open_mapped_generation(&dir.path().join("absent.ets"), MAX_INPUT_FILE_BYTES).err(),
            Some(OwnedReason::Unreadable)
        );

        let bad = dir.path().join("bad.ets");
        std::fs::write(&bad, [0xff, 0xfe, 0x00]).expect("write invalid utf-8");
        assert_eq!(
            open_mapped_generation(&bad, MAX_INPUT_FILE_BYTES).err(),
            Some(OwnedReason::NotUtf8)
        );
    }

    /// Windows refuses `SetEndOfFile` while a section maps the file
    /// (`ERROR_USER_MAPPED_FILE`), so the truncation hazard this test proves
    /// cannot be staged there. The atomic-replacement test above still proves
    /// that a shorter generation invalidates the old mapping.
    #[cfg(unix)]
    #[test]
    fn a_truncated_file_is_detected_and_never_read_through() {
        let fixture = Fixture::new("truncate.ets", "0123456789");
        let mapped = open_mapped_generation(fixture.path(), MAX_INPUT_FILE_BYTES).expect("map");
        assert!(generation_still_matches(&mapped));

        // Truncating the file is the fault hazard a mapping cannot survive; an
        // in-place rewrite is the other hazard, and it fails as invalid text
        // rather than as a fault. The generation is *not* read here: the
        // identity check is what must catch it, and reading the shortened
        // region is exactly the fault the mapping crate exists to avoid.
        let truncated = std::fs::OpenOptions::new()
            .write(true)
            .open(fixture.path())
            .expect("open for truncation");
        truncated.set_len(3).expect("shorten the file");
        truncated.sync_all().expect("flush the truncation");
        drop(truncated);

        assert!(!generation_still_matches(&mapped));
        assert!(!generation_is_safe_to_read(&mapped));
        assert_eq!(
            open_mapped_generation(fixture.path(), MAX_INPUT_FILE_BYTES)
                .expect("a fresh mapping of the new generation")
                .as_str(),
            "012"
        );
    }

    #[test]
    fn an_append_and_an_atomic_replace_leave_the_old_generation_readable() {
        let fixture = Fixture::new("replace.ets", "first");
        let mapped = open_mapped_generation(fixture.path(), MAX_INPUT_FILE_BYTES).expect("map");

        let mut appended = std::fs::OpenOptions::new()
            .append(true)
            .open(fixture.path())
            .expect("append");
        appended.write_all(b" second").expect("append");
        appended.sync_all().expect("flush");
        drop(appended);
        assert!(
            !generation_still_matches(&mapped),
            "a file that grew is a different generation than the one captured"
        );
        assert!(
            generation_is_safe_to_read(&mapped),
            "but it still contains every page the mapping covers"
        );
        assert_eq!(mapped.as_str(), "first");

        let staged = fixture.path().with_extension("staged");
        std::fs::write(&staged, "replacement").expect("write the staged generation");
        std::fs::rename(&staged, fixture.path()).expect("atomically replace");
        assert!(!generation_still_matches(&mapped));
        assert!(generation_is_safe_to_read(&mapped));
        assert_eq!(mapped.as_str(), "first", "no dangling reference, no fault");
        assert_eq!(
            open_mapped_generation(fixture.path(), MAX_INPUT_FILE_BYTES)
                .expect("map the new generation")
                .as_str(),
            "replacement"
        );
    }

    #[test]
    fn a_deleted_generation_stays_readable_until_its_last_reference_goes() {
        let fixture = Fixture::new("delete.ets", "deleted but mapped");
        let mapped = open_mapped_generation(fixture.path(), MAX_INPUT_FILE_BYTES).expect("map");
        std::fs::remove_file(fixture.path()).expect("delete the file");

        assert!(!generation_still_matches(&mapped));
        assert!(!generation_is_safe_to_read(&mapped));
        assert_eq!(
            mapped.as_str(),
            "deleted but mapped",
            "the mapping still holds the inode, so the bytes are readable"
        );
    }

    #[test]
    fn the_generation_cache_respects_its_budget_and_evicts_least_recently_used() {
        let one = Fixture::new("one.ets", "1111");
        let two = Fixture::new("two.ets", "2222");
        let three = Fixture::new("three.ets", "3333");

        // Byte budget 8 holds exactly two generations of four bytes.
        let cache = GenerationCache::new(8);
        assert!(cache.insert(
            one.path(),
            open_mapped_generation(one.path(), 64).expect("map")
        ));
        assert!(cache.insert(
            two.path(),
            open_mapped_generation(two.path(), 64).expect("map")
        ));
        assert_eq!(cache.bytes(), 8);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.budget(), 8);

        // Touching `one` makes `two` the least recently used.
        assert!(matches!(cache.get(one.path()), CacheLookup::Fresh(_)));
        assert!(cache.insert(
            three.path(),
            open_mapped_generation(three.path(), 64).expect("map")
        ));
        assert_eq!(cache.bytes(), 8, "the budget is never exceeded");
        assert!(matches!(cache.get(two.path()), CacheLookup::Missing));
        assert!(matches!(cache.get(one.path()), CacheLookup::Fresh(_)));
        assert!(matches!(cache.get(three.path()), CacheLookup::Fresh(_)));

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn a_zero_budget_cache_retains_nothing_and_a_too_small_one_refuses() {
        let fixture = Fixture::new("budget.ets", "0123456789");
        let generation = open_mapped_generation(fixture.path(), 64).expect("map");

        let none = GenerationCache::new(0);
        assert!(!none.insert(fixture.path(), Arc::clone(&generation)));
        assert!(none.is_empty());
        assert!(matches!(none.get(fixture.path()), CacheLookup::Missing));

        let small = GenerationCache::new(9);
        assert!(!small.insert(fixture.path(), generation));
        assert!(
            small.is_empty(),
            "a budget below one generation retains nothing, so retained bytes are \
             always within the budget"
        );
    }

    #[test]
    fn a_cached_generation_whose_file_shrank_is_dropped_instead_of_answered() {
        let fixture = Fixture::new("shrink.bin", "0123456789");
        let cache = GenerationCache::new(64);
        assert!(cache.insert(
            fixture.path(),
            open_mapped_generation(fixture.path(), 64).expect("map")
        ));

        // Windows cannot shorten a mapped file in place; replacing it with a
        // shorter generation is the same observable event for the cache.
        #[cfg(windows)]
        {
            let shortened = fixture.path().with_extension("shortened");
            std::fs::write(&shortened, "01").expect("write the shorter generation");
            std::fs::rename(&shortened, fixture.path())
                .expect("replace with the shorter generation");
        }
        #[cfg(not(windows))]
        {
            let truncate = std::fs::OpenOptions::new()
                .write(true)
                .open(fixture.path())
                .expect("open");
            truncate.set_len(2).expect("shorten");
            truncate.sync_all().expect("flush");
            drop(truncate);
        }

        assert!(matches!(cache.get(fixture.path()), CacheLookup::Stale));
        assert!(cache.is_empty(), "the stale generation was released");
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn the_decorator_maps_a_real_file_and_falls_back_when_it_cannot() {
        let fixture = Fixture::new("decorator.ets", "let x = 1;\n");
        let io = MappedLoaderIo::new(FsLoaderIo, crate::text::BackingPolicy::trusted_files());
        let text = SeamMemo::new()
            .read_file_text(&io, fixture.path())
            .expect("the decorator reads the file");
        assert_eq!(text.backing(), crate::text::TextBacking::Mapped);
        assert_eq!(text.text(), "let x = 1;\n");
        assert_eq!(io.ledger().counts().mapped_files, 1);

        // A path only a hermetic provider knows is not on disk, so the mapper
        // refuses and the owned read answers — with the reason recorded.
        let inner = crate::base_db::MemLoaderIo::new();
        inner.add_file("/project/only-in-memory.ets", "let y = 2;\n");
        let io = MappedLoaderIo::new(inner, crate::text::BackingPolicy::trusted_files());
        let text = SeamMemo::new()
            .read_file_text(&io, Path::new("/project/only-in-memory.ets"))
            .expect("the owned fallback reads it");
        assert_eq!(text.backing(), crate::text::TextBacking::Owned);
        assert_eq!(text.text(), "let y = 2;\n");
        let counts = io.ledger().counts();
        assert_eq!(counts.refusals.get(&OwnedReason::Unreadable), Some(&1));
        assert_eq!(counts.mapped_files, 0);
        assert_eq!(counts.owned_bytes, 11);
    }
    ///  review: a kind probe that fails for anything other than "the
    /// entry no longer exists" must not be classified as `other`. A permission
    /// error is a page failure (fail closed); a genuinely missing entry and a
    /// dangling symlink keep the streaming provider's answers.
    #[test]
    fn a_failed_kind_probe_is_not_classified_as_other() {
        let path = Path::new("/w/entry/a.ets");
        let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let missing = || std::io::Error::from(std::io::ErrorKind::NotFound);

        let error = classify_entry(path, Err(denied()), Err(denied()))
            .expect_err("a permission error fails the probe");
        assert!(
            matches!(error, InputError::Unreadable { .. }),
            "a permission error is an unreadable failure, got {error:?}"
        );
        assert!(!error.is_not_found(), "a permission error is not absence");

        assert_eq!(
            classify_entry(path, Err(missing()), Err(missing())).expect("missing"),
            None,
            "an entry that no longer exists is skipped"
        );
        assert_eq!(
            classify_entry(path, Err(missing()), Ok(())).expect("dangling link"),
            Some(EntryKind::Other),
            "a dangling symlink still exists and is other"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_rooted_path_keeps_its_spelling_as_the_cache_key() {
        assert_eq!(path_key(Path::new("/p/a.ets")), PathBuf::from("/p/a.ets"));
        assert_eq!(
            path_key(Path::new(r"C:\p\a.ets")),
            PathBuf::from(r"C:\p\a.ets")
        );
    }
}
