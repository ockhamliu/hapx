//! Frozen file/directory inputs and the views resolution reads them through.
//!
//! Every file the VFS knows about — open or closed, project source, generated
//! declaration, package entry or SDK metadata — has one [`FileInput`]: its
//! path, URI, text, a per-input revision, the owning [`SourceRootId`] when the
//! file belongs to a source root, and the [`LanguageKind`] the loader derived
//! from its path. Queries read these inputs through [`Inputs`] (pure) or
//! [`LayeredView`] (frozen inputs first, provider on a miss).
//!
//! Revisions are content revisions: loading the same text for the same root
//! and language again keeps the previous revision, so a dependent file's input
//! is not invalidated by an unrelated edit (roadmap R1/R2).
//!
//! Absence is recorded per question kind — a path can be probed as a file or as
//! a directory — and the two answers are not interchangeable:
//!
//! * `set_absent_file(p)` asserts that `p` does not exist **as a file**. It does
//!   not withdraw the parent directory and does not withdraw the subtree below
//!   `p`; it does answer the directory question about `p` itself, because the
//!   store keeps one entry per path and every writer of that change means "a
//!   probe of `p` found nothing there" ([`Inputs::dir_answer`]);
//! * `set_absent_dir(d)` asserts that `d` does not exist as a directory;
//! * a published file or directory input always wins over an absence recorded
//!   for the same path — the store keeps exactly one answer per path, and the
//!   last change that touched it decides;
//! * an absence is **revoked by a later observation that contradicts it**: the
//!   same path published as a file ([`Inputs::set_file`]), or a published
//!   listing of the parent that holds the name as a file or as a directory
//!   ([`Inputs::set_dir`]). The order is the transaction's application order,
//!   so an absence applied *after* such a listing stands again: the last
//!   observation of a name wins.
//!
//! The mirror case is a **published file the parent listing omits**
//! (`R1-PUBLISHED-FILE-VS-LISTING`). A listing is read once and records every
//! name it held at that moment; a file the store read afterwards — created
//! after the listing was read, or read in a load whose directory listing raced
//! the creation — is a *newer* observation of exactly one name. The store never
//! rewrites the listing (it stays the observation it is, so a directory read
//! cannot be mistaken for a fresh one), and the newer record wins where the
//! existence question is asked: [`InputView::holds_file`] answers it for the
//! path itself, and every listing-based derivation keeps deciding the names the
//! store does not hold. The asymmetry is deliberate — a listing *omission* is
//! weaker evidence than a read input, so it never withdraws a file ([`Inputs::set_dir`]),
//! while the input answers for its own name in either order. Withdrawing the
//! input ([`Inputs::set_absent_file`]) removes the record again, so a deleted
//! file is never resurrected by it.
//!
//! Revocation is a write, and every write is an explicit `InputTransaction`
//! step ([`Inputs`] is only ever mutated through one): a *query* over a frozen
//! snapshot never revokes an absence and never re-probes one. That is what
//! keeps a preloaded snapshot IO-free, and it is why the state owner must make
//! the observations it actually has — an open document, a project reload, a
//! client-reported watcher event
//! ([`AnalysisHost::apply_watched_changes`](crate::analysis::host::AnalysisHost::apply_watched_changes))
//! — rather than leaving a stale negative answer to answer forever (roadmap R1
//! `R1-INPUT-POLICY`).
//!
//! The inputs also decide queries they were never explicitly told about, when
//! the facts they hold already settle them: a path published as a file is not a
//! directory, a path under a parent that is a file (or absent) is not there,
//! and a name a published listing does not hold — or holds as a file — is not a
//! directory either. Those derivations are what make a preloaded query IO-free
//! for the *negative* probes every resolution ladder performs; they are stated
//! on [`Inputs::dir_answer`] and [`Inputs::has_no_text`].
//!
//! # The declared-language overlay (`R1-LOADER-LANGUAGE-MODE`)
//!
//! The language an editor reports in `didOpen` is a **declaration about a
//! path**, not a property of an open buffer: architecture §2.6/§5.1 says the
//! open document and the closed file at the same path share one `FileId`, one
//! `SourceRootId` and one `ParseConfig`. It is stored here, in the input layer,
//! and it is an input like any other — it enters through an
//! [`InputTransaction`](crate::base_db::InputTransaction) step
//! (`SetDeclaredLanguage`) and a snapshot either sees a declaration or does
//! not. The invariants are:
//!
//! * **sticky by path.** [`Inputs::set_declared_language`] is the only writer,
//!   and nothing else in this module ever removes a declaration: publishing a
//!   file, a listing or an absence, loading a project, replacing the
//!   source-root plan and rediscovering the project all leave it standing. A
//!   `didClose` therefore does not clear it, and `didSave` is not what makes it
//!   stick.
//! * **re-applied to what is published.** [`Inputs::set_file`] stores the
//!   declared language instead of the language the loader derived from the
//!   path, so a preload, a reload or a watcher rediscovery that re-reads the
//!   path from disk republishes it *still declared*. The same rule makes a
//!   declaration change move the path's input revision — and therefore its
//!   [`ParseConfig`](crate::syntax::ParseConfig) and every fingerprint that
//!   includes it — because the stored language is part of the input's identity.
//! * **path-scoped.** A declaration names exactly one path. No other input's
//!   language, revision or derivation moves when it is set, changed or
//!   withdrawn.
//! * **extension derivation for everything else.** A path nobody declared keeps
//!   the language its extension spells ([`Inputs::language_of`]), which is the
//!   behaviour every existing caller had.
//! * **withdrawable, explicitly.** A declaration is only ever removed by an
//!   explicit `SetDeclaredLanguage { language: None }`, which restores the
//!   extension derivation for the published input it had been applied to.
//!
//! [`Inputs::language_of`] is the one derivation every reader shares — the
//! snapshot's `language`/`language_for_path`/`parse_config*` entry points, the
//! loader's import planning, and the source-root config that completes the
//! `ParseConfig`. Two entry points that consult it cannot disagree about a
//! path, whatever editor state produced the snapshot.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::base_db::SourceRootId;
use crate::base_db::io::{
    DirAnswer, DirListing, InputView, LoaderIo, SeamView, SharedView, path_key,
};
use crate::base_db::shard::{SHARD_COUNT, ShardCopy, ShardedMap, shard_of};
use crate::text::{FileText, LanguageKind, TextBacking, path_to_uri};

/// One file input: identity, text and parse identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInput {
    pub path: PathBuf,
    pub uri: String,
    /// The immutable text generation a load published for this path.
    ///
    /// It is a [`FileText`] rather than an `Arc<str>` so the frozen input, the
    /// parse the cache computed from it and the module a load built over that
    /// parse all read **one** allocation and **one** line index.
    /// [`FileText::shared`] still hands out the `Arc<str>` without copying.
    pub text: FileText,
    /// Content revision: bumped only when text, root or language change.
    pub revision: u64,
    /// The source root that owns the file, when the loader could place it.
    pub source_root: Option<SourceRootId>,
    /// The language of the file derived from its path; `None` for an input
    /// that is not source text (`oh-package.json5`, `sdk-pkg.json`, ...).
    pub language: Option<LanguageKind>,
}

/// One directory input: the listing and its revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirInput {
    pub path: PathBuf,
    pub listing: DirListing,
    /// Revision: bumped only when the listing changes.
    pub revision: u64,
}

/// How one input table's text is backed, in bytes.
///
/// [`owned_bytes`](Self::owned_bytes) is heap the table holds;
/// [`mapped_bytes`](Self::mapped_bytes) is the virtual length of read-only file
/// mappings, whose pages the OS may reclaim and which must therefore be
/// reported as their own category rather than folded into a heap total
/// (architecture §9.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackingBytes {
    /// File inputs whose generation owns its bytes in the heap.
    pub owned_files: usize,
    /// Heap bytes those generations hold.
    pub owned_bytes: u64,
    /// File inputs whose generation is a read-only file mapping.
    pub mapped_files: usize,
    /// Virtual length of those mappings.
    pub mapped_bytes: u64,
}

impl BackingBytes {
    /// Heap bytes plus mapped bytes: the two categories are kept apart, and
    /// this is only their sum for a caller that wants one number.
    pub fn total_bytes(&self) -> u64 {
        self.owned_bytes.saturating_add(self.mapped_bytes)
    }
}

/// The immutable set of inputs one snapshot reads.
///
/// Insertion returns whether the input changed; the store keeps a monotone
/// per-path revision counter so a removed file that reappears never reuses a
/// revision a cache may still hold.
#[derive(Debug, Clone)]
pub struct Inputs {
    revision: u64,
    /// Content-derived identity of everything a query can read from this
    /// store. Unlike `revision`, a transaction that returns the store to an
    /// equal value recovers the same identity.
    semantic_identity: OnceLock<[u8; 32]>,
    /// Per-shard identities let a one-path publication refresh one shard
    /// instead of hashing the entire published input table.
    semantic_shards: Arc<Vec<OnceLock<[u8; 32]>>>,
    /// The published files, sharded for copy-on-write: a
    /// one-path publication copies the shard that path hashes to and shares
    /// every other shard with the previous generation. The shard layout is an
    /// implementation detail — [`ShardedMap`] iterates in sorted order, so no
    /// reader can observe it.
    files: ShardedMap<PathBuf, FileInput>,
    /// Media-preview bytes for the image files whose loader read them under
    /// its preview bound. This is a side channel because the bytes are not
    /// text: a PNG has no `FileText`, but a hover still needs its content.
    /// The map is keyed by the same path identity as `files`; `Some` is a
    /// usable preview and `None` is the explicit observation "visited, but not
    /// previewable", published atomically by
    /// [`InputChange::SetFilePreview`]. The transaction's `None` is an explicit
    /// withdrawal; the store represents it by the path being absent from this
    /// table.
    previews: ShardedMap<PathBuf, Arc<[u8]>>,
    dirs: ShardedMap<PathBuf, DirInput>,
    /// Paths a load probed and did not find, split by what was probed.
    /// Recording them lets a query answer "absent" without asking the provider
    /// again, which is what makes a preloaded query IO-free even for the
    /// negative probes every candidate ladder performs.
    absent_files: ShardedMap<PathBuf, u64>,
    absent_dirs: ShardedMap<PathBuf, u64>,
    revisions: ShardedMap<PathBuf, u64>,
    /// The languages clients declared for paths. Sticky by path and never
    /// dropped by a publication, a load or a project replacement; see the
    /// module docs.
    declared_languages: ShardedMap<PathBuf, LanguageKind>,
    /// Bytes of text held by the file inputs, maintained by the two setters
    /// that can add or drop a file input ([`set_file`](Self::set_file),
    /// [`set_absent_file`](Self::set_absent_file)).
    ///
    /// A scalar running account rather than a walk, so the runtime metrics
    /// contract can report text bytes in O(1) without traversing
    /// the store. It is the **upper bound of the distinct allocation bytes**:
    /// each input slot is charged its own text length, so two slots that happen
    /// to share one `Arc<str>` allocation are counted twice. The contract's
    /// `scope` says exactly that; no dedup is attempted, because dedup would
    /// need a second registry and a walk, which is the cost this accounting
    /// exists to avoid.
    text_bytes: usize,
}

impl Default for Inputs {
    fn default() -> Self {
        Inputs {
            revision: 0,
            semantic_identity: OnceLock::new(),
            semantic_shards: Arc::new((0..SHARD_COUNT).map(|_| OnceLock::new()).collect()),
            files: ShardedMap::new(),
            previews: ShardedMap::new(),
            dirs: ShardedMap::new(),
            absent_files: ShardedMap::new(),
            absent_dirs: ShardedMap::new(),
            revisions: ShardedMap::new(),
            declared_languages: ShardedMap::new(),
            text_bytes: 0,
        }
    }
}

impl PartialEq for Inputs {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision
            && self.files == other.files
            && self.previews == other.previews
            && self.dirs == other.dirs
            && self.absent_files == other.absent_files
            && self.absent_dirs == other.absent_dirs
            && self.revisions == other.revisions
            && self.declared_languages == other.declared_languages
            && self.text_bytes == other.text_bytes
    }
}

/// One O(1) reading of an [`Inputs`] store.
///
/// The fields are separate facts, not a total: a published file input and an
/// absent-file probe are different observations of the same path, and neither
/// count says anything about the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputsStats {
    /// Published file inputs.
    pub files: usize,
    /// Published directory listings.
    pub dirs: usize,
    /// Paths recorded as probed-and-not-found files.
    pub absent_files: usize,
    /// Paths recorded as probed-and-not-found directories.
    pub absent_dirs: usize,
    /// Bytes of text held by the file inputs, each slot charged its own length.
    pub text_bytes: usize,
}

impl Inputs {
    pub fn new() -> Inputs {
        Inputs::default()
    }

    /// The store revision, bumped once per applied transaction that changed
    /// anything.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Stable identity of the input facts, independent of mutation order and
    /// revision cursors.
    pub(crate) fn semantic_identity(&self) -> [u8; 32] {
        *self
            .semantic_identity
            .get_or_init(|| self.compute_semantic_identity())
    }

    fn invalidate_semantic_path(&mut self, path: &Path) {
        let key = path_key(path);
        let shard = shard_of(&key);
        Arc::make_mut(&mut self.semantic_shards)[shard] = OnceLock::new();
        self.semantic_identity = OnceLock::new();
    }

    pub fn file(&self, path: &Path) -> Option<&FileInput> {
        self.files.get(&path_key(path))
    }

    /// The media-preview bytes published for `path`, when a loader read them
    /// under its preview bound.
    ///
    /// A query reads this instead of opening the file: the preview is exactly
    /// as frozen as the resource index that names the file. `None` is the
    /// honest "no preview" state (not an image, over the bound, unreadable, or
    /// a provider without byte reads) and the hover keeps its textual
    /// metadata.
    pub fn preview(&self, path: &Path) -> Option<&Arc<[u8]>> {
        self.previews.get(&path_key(path))
    }

    /// Publish, replace or withdraw the preview bytes of `path`; `true` when
    /// the store changed.
    ///
    /// `Some` publishes a usable preview and revokes any absent-file record
    /// for the same path (a successful byte read is an observation that the
    /// file exists). `None` explicitly withdraws a preview: the file was
    /// visited and is not previewable now (over the read bound, unreadable or
    /// gone), so keeping the old bytes would display a stale image. Either
    /// direction moves the path's revision and invalidates its semantic shard,
    /// so a cached hover or identity cannot outlive the change.
    pub fn set_file_preview(&mut self, path: &Path, bytes: Option<Arc<[u8]>>) -> bool {
        let key = path_key(path);
        let Some(bytes) = bytes else {
            if self.previews.remove(&key).is_none() {
                return false;
            }
            let _ = self.bump(&key);
            self.invalidate_semantic_path(&key);
            return true;
        };
        let same = self
            .previews
            .get(&key)
            .is_some_and(|current| current.as_ref() == bytes.as_ref());
        let revoked_absence = self.absent_files.remove(&key).is_some();
        if same && !revoked_absence {
            return false;
        }
        let _ = self.bump(&key);
        if !same {
            self.previews.insert(key.clone(), bytes);
        }
        self.invalidate_semantic_path(&key);
        true
    }

    /// Drop every published preview directly under `dir` that the replacement
    /// listing no longer names as a **file**.
    ///
    /// A listing replacement is the newest observation of the names beside a
    /// media file. Keeping a preview for a name the listing no longer holds as
    /// a file would display something the store has just stopped proving — the
    /// name vanished or became a directory. Dropping it is safe (the hover
    /// falls back to text) and is what keeps the preview map from outliving the
    /// resource tree.
    fn drop_unlisted_previews(&mut self, dir: &Path, listing: &DirListing) -> bool {
        let keys: Vec<PathBuf> = self
            .previews
            .keys()
            .filter(|path| path.parent() == Some(dir))
            .filter(|path| {
                !listing
                    .files
                    .iter()
                    .any(|entry| path_key(entry) == path.as_path())
            })
            .cloned()
            .collect();
        let mut removed = false;
        for key in keys {
            if self.previews.remove(&key).is_some() {
                let _ = self.bump(&key);
                self.invalidate_semantic_path(&key);
                removed = true;
            }
        }
        removed
    }

    /// Drop every published preview at or below `dir`.
    fn drop_previews_under(&mut self, dir: &Path) -> bool {
        let keys: Vec<PathBuf> = self
            .previews
            .keys()
            .filter(|path| path.starts_with(dir))
            .cloned()
            .collect();
        let mut removed = false;
        for key in keys {
            if self.previews.remove(&key).is_some() {
                let _ = self.bump(&key);
                self.invalidate_semantic_path(&key);
                removed = true;
            }
        }
        removed
    }

    pub fn text(&self, path: &Path) -> Option<Arc<str>> {
        self.file(path).map(|input| input.text.shared())
    }

    /// The immutable text generation published for `path`, when a load
    /// published one.
    ///
    /// [`text`](Self::text)'s zero-copy twin: a caller that hands the text to a
    /// parse, a document or a cached entry clones this handle instead of
    /// starting a second allocation, and keeps the input's line index with it.
    pub fn file_text(&self, path: &Path) -> Option<&FileText> {
        self.file(path).map(|input| &input.text)
    }

    pub fn dir(&self, path: &Path) -> Option<&DirListing> {
        self.dirs.get(&path_key(path)).map(|input| &input.listing)
    }

    /// The current revision of a file, directory or media-preview input. A
    /// path recorded as absent has no revision: there is nothing to
    /// invalidate.
    pub fn revision_of(&self, path: &Path) -> Option<u64> {
        let key = path_key(path);
        match (self.files.get(&key), self.dirs.get(&key)) {
            (Some(input), _) => Some(input.revision),
            (None, Some(input)) => Some(input.revision),
            // A media preview is a non-text input with no `FileInput`; it
            // still has a revision cursor, so a preview-only path must not
            // report `None` after `set_file_preview` moved it.
            (None, None) if self.previews.contains_key(&key) => self.revisions.get(&key).copied(),
            (None, None) => None,
        }
    }

    /// Whether a load read `path` as a file and published it as an input: the
    /// store's **positive** record of the path's own name.
    ///
    /// It is what makes a published file visible to an importer naming it even
    /// when the listing the store holds for its parent omits the name — a
    /// listing read before the file existed is an older observation
    /// (`R1-PUBLISHED-FILE-VS-LISTING`; see also [`InputView::holds_file`]).
    /// The record is dropped when a later observation withdraws the input — a
    /// `SetAbsentFile` for the same path (a probe that found nothing) — which
    /// is why a deleted file never keeps answering "here it is".
    pub fn is_published_file(&self, path: &Path) -> bool {
        self.files.contains_key(&path_key(path))
    }

    /// Whether a load probed `path` as a file and found nothing there.
    ///
    /// The assertion is exactly that: `path` does not exist **as a file**. It
    /// does not withdraw the parent directory, and it does not withdraw the
    /// subtree below `path` — a directory probe of another path is never
    /// affected by it. What it does answer is the directory question about
    /// `path` *itself* (see [`dir_answer`](Self::dir_answer)): the store keeps
    /// one entry per path, and every writer of this change — a `NotFound` text
    /// read, the resolver ladder's candidate probes, a watcher's deletion —
    /// means "a probe of that path found nothing there".
    ///
    /// The record is an observation, not an axiom: it lasts until a later
    /// observation of the same name contradicts it (a published file input, or
    /// a listing of the parent that holds the name as a file — see the module
    /// docs). Queries never revoke it; only an explicit write does.
    pub fn is_absent_file(&self, path: &Path) -> bool {
        self.absent_files.contains_key(&path_key(path))
    }

    /// Whether a load probed `path` as a directory and found nothing there.
    /// Its semantics are unchanged: it answers for `path` itself, and a
    /// published directory listing for the same path still wins over it.
    pub fn is_absent_dir(&self, path: &Path) -> bool {
        self.absent_dirs.contains_key(&path_key(path))
    }

    /// The language a client declared for `path`, when one was declared.
    ///
    /// A declaration is sticky and path-scoped: it outlives the document that
    /// carried it, every publication of the path re-applies it, and it changes
    /// nothing about any other path (see the module docs).
    pub fn declared_language(&self, path: &Path) -> Option<LanguageKind> {
        self.declared_languages.get(&path_key(path)).copied()
    }

    /// The paths a client declared a language for, sorted.
    pub fn declared_language_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.declared_languages.keys()
    }

    /// **The one derivation of a path's language**: the client's declaration
    /// for exactly that path, else the language the published input records,
    /// else the language the path's extension spells.
    ///
    /// Every reader shares it — the snapshot's `language`, `language_for_path`
    /// and `parse_config*` entry points, and the loader's import planning — so
    /// no two of them can disagree about a path, whatever editor state produced
    /// the value. An undeclared path with no published input answers exactly
    /// [`LanguageKind::from_path`], which is the behaviour every caller had
    /// before the overlay existed.
    pub fn language_of(&self, path: &Path) -> Option<LanguageKind> {
        self.declared_language(path)
            .or_else(|| self.file(path).and_then(|input| input.language))
            .or_else(|| LanguageKind::from_path(path))
    }

    /// Declare the language `path` is read as, or withdraw the declaration with
    /// `None`. `true` when the store changed.
    ///
    /// A declaration is an input, so it is written through an
    /// [`InputTransaction`](crate::base_db::InputTransaction) step like every
    /// other one; this is the store-side write that step performs.
    ///
    /// Setting or withdrawing it moves **exactly one path**: a published input
    /// for that path is re-derived (a declaration is applied to it; withdrawing
    /// one restores the extension derivation for an input the declaration had
    /// been applied to) and its revision moves with its language, so the path's
    /// `ParseConfig` and every fingerprint over it move too. No other input is
    /// touched, and the declaration itself outlives every later publication of
    /// the path.
    pub fn set_declared_language(&mut self, path: &Path, language: Option<LanguageKind>) -> bool {
        let key = path_key(path);
        let previous = self.declared_languages.get(&key).copied();
        if previous == language {
            return false;
        }
        match language {
            Some(language) => {
                self.declared_languages.insert(key.clone(), language);
            }
            None => {
                self.declared_languages.remove(&key);
            }
        }
        // The published input's **generation**, not the legacy shared
        // allocation: re-deriving a declaration moves the path's language, and
        // a mapped generation must not be copied just to say so.
        let published = self
            .files
            .get(&key)
            .map(|input| (input.text.clone(), input.source_root, input.language));
        if let Some((text, source_root, published_language)) = published {
            let target = match (language, previous) {
                // A declaration is applied to the published input, so the
                // path's identity moves on the declaration...
                (Some(declared), _) => Some(declared),
                // ...and withdrawing it restores the extension derivation, but
                // only for the input the declaration was applied to.
                (None, Some(withdrawn)) if published_language == Some(withdrawn) => {
                    LanguageKind::from_path(&key)
                }
                (None, _) => published_language,
            };
            if published_language != target {
                self.set_file_text(&key, text, source_root, target);
            }
        }
        self.invalidate_semantic_path(&key);
        true
    }

    /// The directory answer the frozen inputs alone give for `path`.
    ///
    /// `Some(Listed)` when a listing is published for `path`; `Some(Missing)`
    /// when the inputs already prove `path` is not a directory; `None` when
    /// they do not decide it, and the caller must ask the layer behind them.
    ///
    /// "Proven not a directory" means exactly one of:
    ///
    /// * `path` is published as a **file** — the store keeps one entry per
    ///   path, so a known file is not a directory;
    /// * `path` is recorded as an absent file or an absent directory;
    /// * the parent is published as a file, is recorded as an absent
    ///   directory, or is itself not held — or held as a file — by *its*
    ///   parent's published listing (a file has no children);
    /// * the parent has a published listing that does not contain `path`'s
    ///   name at all, or contains it as a file.
    ///
    /// It never means more than that. A path published as an absent *file*
    /// does not make its parent directory missing and does not make the subtree
    /// below it missing; a parent listing that holds the name as a directory
    /// says nothing about that directory's own children; and a name the parent
    /// listing holds as neither a file nor a directory (a dangling symlink) is
    /// left to the provider rather than answered "missing".
    pub fn dir_answer(&self, path: &Path) -> Option<DirAnswer> {
        let key = path_key(path);
        if let Some(input) = self.dirs.get(&key) {
            return Some(DirAnswer::Listed(input.listing.clone()));
        }
        if self.files.contains_key(&key)
            || self.absent_files.contains_key(&key)
            || self.absent_dirs.contains_key(&key)
        {
            return Some(DirAnswer::Missing);
        }
        match self.frozen_entry(path) {
            FrozenEntry::Absent | FrozenEntry::File => Some(DirAnswer::Missing),
            FrozenEntry::Unknown | FrozenEntry::Dir | FrozenEntry::Other => None,
        }
    }

    /// Whether the frozen inputs already prove `path` holds no *file text*: it
    /// is published as a directory, it is recorded absent, its parent is proven
    /// not to be a directory, or the parent's published listing either omits
    /// its name or holds it as a directory.
    ///
    /// A name the parent's listing holds **as a file** is deliberately not
    /// answered here. The inputs know the file exists; they do not know its
    /// text is frozen, and a text read that reaches the provider is a real,
    /// counted miss rather than a fabricated empty file.
    pub fn has_no_text(&self, path: &Path) -> bool {
        let key = path_key(path);
        if self.dirs.contains_key(&key)
            || self.absent_files.contains_key(&key)
            || self.absent_dirs.contains_key(&key)
        {
            return true;
        }
        matches!(
            self.frozen_entry(path),
            FrozenEntry::Absent | FrozenEntry::Dir
        )
    }

    /// What the inputs know about `path` from the directory that contains it,
    /// for a path the store holds no entry for: the parent's published listing,
    /// or the parent's own proven kind.
    ///
    /// Only *facts about a name* enter here — a published listing one level up,
    /// a published file input, an absent **directory**. The parent's own
    /// absent-*file* marker is deliberately not consulted: it withdraws the
    /// parent, never the subtree below it.
    fn frozen_entry(&self, path: &Path) -> FrozenEntry {
        let key = path_key(path);
        let (Some(parent), Some(_)) = (key.parent(), key.file_name()) else {
            return FrozenEntry::Unknown;
        };
        // A parent that is a published file, or an absent directory, has no
        // entries at all.
        if self.files.contains_key(parent) || self.absent_dirs.contains_key(parent) {
            return FrozenEntry::Absent;
        }
        // The parent's own name, as *its* directory sees it: a parent the
        // listing does not hold, or holds as a file, is not a directory, so
        // nothing exists below it.
        if matches!(
            self.listing_kind(parent),
            FrozenEntry::Absent | FrozenEntry::File
        ) {
            return FrozenEntry::Absent;
        }
        self.listing_kind(&key)
    }

    /// What the published listing of `path`'s own parent says about `path`'s
    /// name: its kind one level up, `Absent` when the listing does not hold the
    /// name, `Unknown` when no such listing is published.
    fn listing_kind(&self, path: &Path) -> FrozenEntry {
        let key = path_key(path);
        let (Some(parent), Some(name)) = (key.parent(), key.file_name()) else {
            return FrozenEntry::Unknown;
        };
        let Some(listing) = self.dirs.get(parent).map(|input| &input.listing) else {
            return FrozenEntry::Unknown;
        };
        let holds =
            |entries: &[PathBuf]| entries.iter().any(|entry| entry.file_name() == Some(name));
        if holds(&listing.files) {
            FrozenEntry::File
        } else if holds(&listing.dirs) {
            FrozenEntry::Dir
        } else if holds(&listing.other) {
            FrozenEntry::Other
        } else {
            FrozenEntry::Absent
        }
    }

    /// Paths recorded as absent files, sorted.
    pub fn absent_file_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.absent_files.keys()
    }

    /// Paths recorded as absent directories, sorted.
    pub fn absent_dir_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.absent_dirs.keys()
    }

    /// Insert or update a file input; `true` when it changed. Unchanged text,
    /// root and language keep the previous revision, which is what makes an
    /// unrelated edit leave a dependency's input untouched.
    ///
    /// A path a client declared is stored — and compared — under the **declared
    /// language**, whatever `language` the loader derived from the path: that
    /// is what re-applies the declaration to every republished input, so a
    /// preload, a reload or a watcher rediscovery does not revert the path to
    /// its extension derivation, and a declaration change moves the input's
    /// revision exactly once.
    ///
    /// The published text becomes a [`FileText`] generation
    /// ([`FileText::from_shared`]), which copies no bytes: a loader that read
    /// the text once hands the very `Arc<str>` it holds to the store, and the
    /// store's own read ([`text`](Self::text)) hands that allocation back.
    pub fn set_file(
        &mut self,
        path: &Path,
        text: Arc<str>,
        source_root: Option<SourceRootId>,
        language: Option<LanguageKind>,
    ) -> bool {
        self.set_file_text(path, FileText::from_shared(text), source_root, language)
    }

    /// [`set_file`](Self::set_file) for a caller that already holds a text
    /// **generation**: the loader publishes the very [`FileText`]
    /// its seam read — an owned one for a provider that reads, a
    /// [`FileText::from_mapped`] one for a provider that maps — instead of
    /// materialising a shared `Arc<str>` in between.
    ///
    /// The change rule is [`set_file`](Self::set_file)'s rule exactly, and it
    /// is stated over the **bytes**: equal text, root and language keep the
    /// previous revision *and* the previous generation, so a mapped generation
    /// arriving over an owned input of the same content is not a change and the
    /// store keeps the handle it has. That is what keeps a content revision a
    /// content revision (roadmap R1/R2) however the bytes are stored.
    pub fn set_file_text(
        &mut self,
        path: &Path,
        text: FileText,
        source_root: Option<SourceRootId>,
        language: Option<LanguageKind>,
    ) -> bool {
        let key = path_key(path);
        let language = self.declared_languages.get(&key).copied().or(language);
        if let Some(current) = self.files.get(&key)
            && current.text.text() == text.text()
            && current.source_root == source_root
            && current.language == language
        {
            return false;
        }
        let revision = self.bump(&key);
        self.absent_files.remove(&key);
        // Keep the running text-byte account exact across the replacement: the
        // slot's previous text (if any) is refunded before the new one is
        // charged, so an edit of N bytes moves the total by exactly the
        // difference and a removal cannot leak a charge.
        let previous = self.files.get(&key).map_or(0, |current| current.text.len());
        let charged = text.len();
        self.text_bytes = self.text_bytes - previous + charged;
        self.files.insert(
            key.clone(),
            FileInput {
                path: key.clone(),
                uri: path_to_uri(&key),
                text,
                revision,
                source_root,
                language,
            },
        );
        self.invalidate_semantic_path(&key);
        true
    }

    /// How the published file table's text is backed: owned heap bytes versus
    /// file-backed mapped bytes, with the file counts each came from (issue
    /// 's steady-memory accounting).
    ///
    /// The numbers are read from the generations themselves, so they describe
    /// what the table **holds**, not what a provider once offered: a mapped
    /// generation that was evicted, replaced or never published is not counted.
    ///
    /// This is deliberately **not** part of the runtime metrics contract's O(1)
    /// reading: that scalar is
    /// maintained by the setters and cannot see the heap copy a mapped
    /// generation materialises when a legacy caller asks for
    /// [`FileText::shared`], because no store write happens then. A walk is the
    /// only honest way to read the split, so it is this seam's own report that
    /// does it, once per measurement.
    ///
    /// The two file counts partition the table — `owned_files + mapped_files ==
    /// file_count()` — because a generation is one or the other.
    /// [`owned_bytes`](Self::owned_bytes) is the heap those generations hold,
    /// and it includes the materialised copy a mapped generation made when a
    /// caller asked for the legacy [`shared`](FileText::shared) allocation:
    /// those bytes really are in the heap, even though the *file* is still
    /// counted as mapped.
    pub fn backing_bytes(&self) -> BackingBytes {
        let mut bytes = BackingBytes::default();
        for input in self.files.values() {
            match input.text.backing() {
                TextBacking::Owned => {
                    bytes.owned_files += 1;
                    bytes.owned_bytes += input.text.byte_len();
                }
                TextBacking::Mapped => {
                    bytes.mapped_files += 1;
                    bytes.mapped_bytes += input.text.mapped_bytes();
                    bytes.owned_bytes += input.text.owned_bytes();
                }
            }
        }
        bytes
    }

    /// Insert or update a directory input; `true` when the listing changed or
    /// the listing revoked an absence.
    ///
    /// A listing is an observation of the names inside `path`, so it is also a
    /// newer observation than any absence recorded for one of those names: the
    /// store revokes the absent-file record of every name the listing holds as
    /// a file, and the absent-directory record of every name it holds as a
    /// directory ([`revoke_listed_absences`](Self::revoke_listed_absences)).
    /// An absence applied *after* the listing re-asserts itself, because a
    /// transaction's changes apply in order; that is the whole priority rule.
    pub fn set_dir(&mut self, path: &Path, listing: DirListing) -> bool {
        let key = path_key(path);
        let revoked = self.revoke_listed_absences(&listing);
        if let Some(current) = self.dirs.get(&key)
            && current.listing == listing
        {
            for listed in &revoked {
                self.invalidate_semantic_path(listed);
            }
            return !revoked.is_empty();
        }
        self.drop_unlisted_previews(&key, &listing);
        let revision = self.bump(&key);
        self.absent_dirs.remove(&key);
        self.dirs.insert(
            key.clone(),
            DirInput {
                path: key.clone(),
                listing,
                revision,
            },
        );
        self.invalidate_semantic_path(&key);
        for listed in &revoked {
            self.invalidate_semantic_path(listed);
        }
        true
    }

    /// Revoke the absences `listing` contradicts: the absent-**file** records of
    /// the names it holds as a file or as a directory, and the
    /// absent-**directory** records of the names it holds as directories.
    /// Returns the paths whose absence records were revoked.
    ///
    /// An absent-file record is the store's way of saying "a probe of this path
    /// found nothing there" (see [`is_absent_file`](Self::is_absent_file)), so
    /// *either* kind of entry contradicts it. A name held as a file also
    /// contradicts an absent-directory record; a name held as a directory does
    /// not — a directory is still not a file, and the directory question about
    /// it is answered by the listing itself. A name held as neither (a dangling
    /// symlink, a socket) proves neither existence nor kind, so it revokes
    /// nothing and the provider still decides (see
    /// [`frozen_entry`](Self::frozen_entry)).
    ///
    /// Revoking an absence changes no content revision: the path had no input
    /// revision while it was absent, and it still has none afterwards. The
    /// store revision moves through the caller (`InputTransaction::apply`).
    fn revoke_listed_absences(&mut self, listing: &DirListing) -> Vec<PathBuf> {
        let mut revoked = Vec::new();
        for entry in listing.files.iter().chain(&listing.dirs) {
            if self.absent_files.remove(&path_key(entry)).is_some()
                && !revoked.iter().any(|path| path == entry)
            {
                revoked.push(entry.clone());
            }
        }
        for dir in &listing.dirs {
            if self.absent_dirs.remove(&path_key(dir)).is_some()
                && !revoked.iter().any(|path| path == dir)
            {
                revoked.push(dir.clone());
            }
        }
        revoked
    }

    /// Record that `path` does not exist as a file: drop any file input for it
    /// and remember the absence. `true` when that changed the store (a known
    /// input went away, or the absence is new). The path's revision keeps
    /// counting, so a reappearing file gets a fresh one.
    ///
    /// Applying this *after* a change that says otherwise (a published file
    /// input, a listing holding the name) makes the absence the newest
    /// observation, which is the intended way to record "it was there a moment
    /// ago and now it is gone".
    pub fn set_absent_file(&mut self, path: &Path) -> bool {
        let key = path_key(path);
        let dropped = self.files.remove(&key);
        if let Some(input) = &dropped {
            self.text_bytes -= input.text.len();
        }
        let removed = dropped.is_some() | self.previews.remove(&key).is_some();
        if self.absent_files.contains_key(&key) {
            if removed {
                self.invalidate_semantic_path(&key);
            }
            return removed;
        }
        let revision = self.bump(&key);
        self.absent_files.insert(key.clone(), revision);
        self.invalidate_semantic_path(&key);
        true
    }

    /// Record that `path` does not exist as a directory.
    pub fn set_absent_dir(&mut self, path: &Path) -> bool {
        let key = path_key(path);
        let removed_dir = self.dirs.remove(&key).is_some();
        let removed_previews = self.drop_previews_under(&key);
        let removed = removed_dir | removed_previews;
        if self.absent_dirs.contains_key(&key) {
            if removed {
                self.invalidate_semantic_path(&key);
            }
            return removed;
        }
        let revision = self.bump(&key);
        self.absent_dirs.insert(key.clone(), revision);
        self.invalidate_semantic_path(&key);
        true
    }

    /// Move the store revision forward for a change applied outside the input
    /// setters.
    pub(crate) fn touch(&mut self) {
        self.revision += 1;
    }

    /// File paths, sorted.
    pub fn file_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.files.keys()
    }

    /// Published file paths that spell **source text** by their extension,
    /// sorted: the candidate set a complete project enumeration may reclaim
    ///
    /// The filter is [`LanguageKind::from_path`] rather than
    /// [`language_of`](Self::language_of) on purpose. A client declaration may
    /// re-language a path, but it cannot make a *target* of a path the source
    /// walk never visits: the walk collects files by the extension set, so the
    /// extension is the set whose absence an enumeration proves. A published
    /// input the path's extension does not spell (a manifest, a package entry,
    /// a generated declaration) is never a source target and is never a reclaim
    /// candidate.
    ///
    /// The call is a bounded read of the store's own slots: no provider call,
    /// no directory walk, and no probe — the caller supplies the enumeration
    /// that is the evidence. It answers the paths, not their texts, so a
    /// withdrawal built from it releases the slot's [`FileText`] generation
    /// exactly when the last snapshot holding it goes away.
    pub fn source_file_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.files
            .keys()
            .filter(|path| LanguageKind::from_path(path).is_some())
    }

    /// Directory paths, sorted.
    pub fn dir_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.dirs.keys()
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Absent files and directories, respectively.
    pub fn absent_count(&self) -> usize {
        self.absent_files.len() + self.absent_dirs.len()
    }

    pub fn dir_count(&self) -> usize {
        self.dirs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.dirs.is_empty()
    }

    /// One point-in-time reading of this store for the runtime metrics contract
    ///
    /// Every field is an O(1) read of state the store already keeps: three map
    /// lengths and the maintained [`text_bytes`](Self::text_bytes) scalar. The
    /// call performs no IO, answers no query, fills no cache, walks no
    /// collection, and cannot move an answer.
    pub fn stats(&self) -> InputsStats {
        InputsStats {
            files: self.files.len(),
            dirs: self.dirs.len(),
            absent_files: self.absent_files.len(),
            absent_dirs: self.absent_dirs.len(),
            text_bytes: self.text_bytes,
        }
    }

    fn compute_semantic_identity(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};

        let mut hash = Sha256::new();
        hash.update(b"arkts-inputs-semantic-v2");
        hash.update((self.files.len() as u64).to_le_bytes());
        hash.update((self.previews.len() as u64).to_le_bytes());
        hash.update((self.dirs.len() as u64).to_le_bytes());
        hash.update((self.absent_files.len() as u64).to_le_bytes());
        hash.update((self.absent_dirs.len() as u64).to_le_bytes());
        for shard in 0..SHARD_COUNT {
            hash.update(
                self.semantic_shards[shard].get_or_init(|| self.compute_semantic_shard(shard)),
            );
        }
        hash.finalize().into()
    }

    fn compute_semantic_shard(&self, shard: usize) -> [u8; 32] {
        use sha2::{Digest, Sha256};

        let mut hash = Sha256::new();
        hash.update(b"arkts-inputs-semantic-shard-v1");
        hash.update((shard as u64).to_le_bytes());

        hash.update((self.files.iter_shard(shard).count() as u64).to_le_bytes());
        for (path, input) in self.files.iter_shard(shard) {
            hash_path(&mut hash, path);
            hash.update(input.text.content_digest());
            hash.update(
                input
                    .source_root
                    .map_or(u32::MAX, |root| root.raw())
                    .to_le_bytes(),
            );
            hash.update([language_code(self.language_of(path))]);
        }

        hash.update((self.previews.iter_shard(shard).count() as u64).to_le_bytes());
        for (path, bytes) in self.previews.iter_shard(shard) {
            hash_path(&mut hash, path);
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }

        hash.update((self.dirs.iter_shard(shard).count() as u64).to_le_bytes());
        for (path, input) in self.dirs.iter_shard(shard) {
            hash_path(&mut hash, path);
            hash.update([u8::from(input.listing.truncated())]);
            for group in [
                input.listing.files.as_slice(),
                input.listing.dirs.as_slice(),
                input.listing.other.as_slice(),
            ] {
                hash.update((group.len() as u64).to_le_bytes());
                for entry in group {
                    hash_path(&mut hash, entry);
                }
            }
        }

        hash.update((self.absent_files.iter_shard(shard).count() as u64).to_le_bytes());
        for (path, _) in self.absent_files.iter_shard(shard) {
            hash_path(&mut hash, path);
        }
        hash.update((self.absent_dirs.iter_shard(shard).count() as u64).to_le_bytes());
        for (path, _) in self.absent_dirs.iter_shard(shard) {
            hash_path(&mut hash, path);
        }

        let unpublished_declarations: Vec<_> = self
            .declared_languages
            .iter_shard(shard)
            .filter(|(path, _)| self.files.get(*path).is_none())
            .collect();
        hash.update((unpublished_declarations.len() as u64).to_le_bytes());
        for (path, language) in unpublished_declarations {
            hash_path(&mut hash, path);
            hash.update([language_code(Some(*language))]);
        }

        hash.finalize().into()
    }

    fn bump(&mut self, key: &Path) -> u64 {
        let revision = self
            .revisions
            .get(key)
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .expect("input revision space exhausted");
        self.revisions.insert(key.to_path_buf(), revision);
        revision
    }

    /// The copy-on-write work the writes since the last read performed on this
    /// store, resetting the ledger.
    ///
    /// One number per publication: how many shards were duplicated because an
    /// older generation still held them, and how many metadata entries those
    /// shards held. A write nobody shares costs nothing, which is what makes
    /// this report the evidence that a one-path publication does not copy the
    /// whole table.
    pub fn take_publish_work(&mut self) -> ShardCopy {
        let mut work = self.files.take_copy_work();
        work.add(self.previews.take_copy_work());
        work.add(self.dirs.take_copy_work());
        work.add(self.absent_files.take_copy_work());
        work.add(self.absent_dirs.take_copy_work());
        work.add(self.revisions.take_copy_work());
        work.add(self.declared_languages.take_copy_work());
        work
    }
}

impl InputView for Inputs {
    fn dir(&self, dir: &Path) -> Option<DirListing> {
        self.dir(dir).cloned()
    }

    fn text(&self, file: &Path) -> Option<Arc<str>> {
        self.text(file)
    }

    /// The generation the table holds for `file`: a mapped generation answers
    /// the handle itself, so a parse or a line index never materialises a
    /// second copy of it.
    fn file_text(&self, file: &Path) -> Option<FileText> {
        Inputs::file_text(self, file).cloned()
    }

    /// A frozen inputs store *is* a held store — it has no provider to fall
    /// through to — so [`text`](InputView::text) and
    /// [`held_text`](InputView::held_text) ask the same question here.
    fn held_text(&self, file: &Path) -> Option<Arc<str>> {
        self.text(file)
    }

    fn is_absent_file(&self, path: &Path) -> bool {
        self.is_absent_file(path)
    }

    fn holds_file(&self, file: &Path) -> bool {
        self.is_published_file(file)
    }

    /// A published file input outranks the parent listing's omission of its own
    /// name (see [`InputView::holds_file`]); every other name is decided by the
    /// listing, exactly as the trait's default does.
    fn is_file(&self, file: &Path) -> bool {
        if self.is_published_file(file) {
            return true;
        }
        let (Some(parent), Some(name)) = (file.parent(), file.file_name()) else {
            return false;
        };
        let Some(name) = name.to_str() else {
            return false;
        };
        self.dir(parent)
            .is_some_and(|listing| listing.has_file(name))
    }

    fn is_absent_dir(&self, path: &Path) -> bool {
        self.is_absent_dir(path)
    }
}

/// What the frozen inputs know about one path from the directory that contains
/// it: the parent's published listing, or the parent's own proven kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrozenEntry {
    /// The inputs say nothing about the name.
    Unknown,
    /// The list contains no such entry (or the parent is not a directory).
    Absent,
    /// The list holds the name as a regular file.
    File,
    /// The list holds the name as a directory.
    Dir,
    /// The list holds the name as neither (a dangling symlink, a socket, ...).
    Other,
}

/// Frozen inputs first, a provider on a miss, optionally behind open
/// documents.
///
/// A query that runs against a snapshot whose inputs already hold everything
/// it touches therefore performs no IO at all; one that misses reads through
/// the seam, and [`misses`](Self::misses) reports exactly how many reads
/// reached the provider. Documents (the editor overlay) are consulted first
/// because an unsaved buffer's text is authoritative for as long as it is open.
///
/// The seam is optional so the same precedence rules can serve the
/// **query-phase** view ([`frozen`](Self::frozen)): open documents, then the
/// published frozen inputs, and no provider at all. A query that misses there
/// answers "not an input" instead of reading, which is what
/// `R1-NO-QUERY-IO` requires; a load is the host's separate, budgeted step.
#[derive(Debug)]
pub struct LayeredView<'a> {
    /// The overlay layer, held as a `Send + Sync` `Arc` rather than an `Rc`:
    /// a loader's planning view is part of an owned loader, and an owned loader
    /// must cross to a background build thread. A borrowed view is
    /// still shared without copying — [`SharedView`] carries the borrow and the
    /// `Sync` bound is what makes the pair thread-shareable.
    documents: Option<Arc<dyn InputView + Send + Sync + 'a>>,
    inputs: Option<&'a Inputs>,
    seam: Option<SeamView<'a>>,
}

impl<'a> LayeredView<'a> {
    /// Frozen inputs, then the provider.
    pub fn new(inputs: &'a Inputs, io: &'a dyn LoaderIo) -> LayeredView<'a> {
        LayeredView {
            documents: None,
            inputs: Some(inputs),
            seam: Some(SeamView::new(io)),
        }
    }

    /// Frozen inputs, then a caller-supplied view (the snapshot's shared
    /// read memo over its provider).
    pub fn with_seam(inputs: &'a Inputs, seam: SeamView<'a>) -> LayeredView<'a> {
        LayeredView {
            documents: None,
            inputs: Some(inputs),
            seam: Some(seam),
        }
    }

    /// Open documents, then frozen inputs, then the provider.
    pub fn with_documents(
        documents: &'a (dyn InputView + Sync),
        inputs: &'a Inputs,
        io: &'a dyn LoaderIo,
    ) -> LayeredView<'a> {
        LayeredView {
            documents: Some(Arc::new(SharedView::new(documents))),
            inputs: Some(inputs),
            seam: Some(SeamView::new(io)),
        }
    }

    /// The **query phase** view: open documents, then the published frozen
    /// inputs, and no provider.
    ///
    /// This is the view a position-based query answers through. It layers the
    /// editor overlay over the same published table the loader writes, so an
    /// unsaved buffer and a file a load already published both resolve without
    /// IO — while a path neither holds is reported absent instead of read.
    /// [`misses`](Self::misses) is therefore always zero here, structurally:
    /// there is no provider to reach.
    pub fn frozen(documents: &'a (dyn InputView + Sync), inputs: &'a Inputs) -> LayeredView<'a> {
        LayeredView {
            documents: Some(Arc::new(SharedView::new(documents))),
            inputs: Some(inputs),
            seam: None,
        }
    }

    /// A loader's planning view: open documents, then a shared read memo over
    /// the provider (the memo is the loader's gather buffer).
    pub(crate) fn planning(
        documents: Option<Arc<dyn InputView + Send + Sync + 'a>>,
        seam: SeamView<'a>,
    ) -> LayeredView<'a> {
        LayeredView {
            documents,
            inputs: None,
            seam: Some(seam),
        }
    }

    /// How many reads reached the provider (memo and input hits excluded).
    pub fn misses(&self) -> usize {
        self.seam.as_ref().map_or(0, SeamView::misses)
    }
}

impl InputView for LayeredView<'_> {
    fn dir(&self, dir: &Path) -> Option<DirListing> {
        match self.answer_dir(dir) {
            DirAnswer::Listed(listing) => Some(listing),
            DirAnswer::Missing | DirAnswer::Unavailable(_) | DirAnswer::Unknown => None,
        }
    }

    fn text(&self, file: &Path) -> Option<Arc<str>> {
        if let Some(documents) = self.documents.as_ref()
            && let Some(text) = documents.text(file)
        {
            return Some(text);
        }
        if let Some(inputs) = self.inputs {
            // A published file input wins; then the inputs' own negative
            // answers (an absence, a published directory, a parent the inputs
            // prove is not a directory, a parent listing that does not hold
            // this name as a file) need no provider round trip.
            if let Some(text) = inputs.text(file) {
                return Some(text);
            }
            if inputs.has_no_text(file) {
                return None;
            }
        }
        match &self.seam {
            Some(seam) => seam.text(file),
            None => None,
        }
    }

    /// The overlay, then the published inputs, then the provider — the same
    /// precedence as [`text`](Self::text), answering a **generation** instead
    /// of a shared allocation.
    ///
    /// A load's planning read goes through here, so a mapped generation a load
    /// already published is handed to the parse and the line index without a
    /// copy; a miss still reads the provider through the seam, exactly once.
    fn file_text(&self, file: &Path) -> Option<FileText> {
        if let Some(documents) = self.documents.as_ref()
            && let Some(text) = documents.file_text(file)
        {
            return Some(text);
        }
        if let Some(inputs) = self.inputs
            && let Some(text) = inputs.file_text(file)
        {
            return Some(text.clone());
        }
        match &self.seam {
            Some(seam) => seam.file_text(file),
            None => None,
        }
    }

    fn is_absent_file(&self, path: &Path) -> bool {
        self.inputs
            .is_some_and(|inputs| inputs.is_absent_file(path))
    }

    /// The overlay, then the published inputs — and **never** the seam.
    ///
    /// Exactly [`text`](Self::text)'s first two layers, so a caller that must
    /// not read a provider on the query path
    /// ([`ProjectModel::workspace_package`]) still sees everything a load or
    /// the editor already established, including the inputs' own negative
    /// answers.
    ///
    /// [`ProjectModel::workspace_package`]: crate::project::model::ProjectModel::workspace_package
    fn held_text(&self, file: &Path) -> Option<Arc<str>> {
        if let Some(documents) = self.documents.as_ref()
            && let Some(text) = documents.text(file)
        {
            return Some(text);
        }
        self.inputs.and_then(|inputs| inputs.text(file))
    }

    /// A name some layer holds as a regular file: an **open document** answers
    /// yes for its own path (the editor overlay is a file the query phase may
    /// read, `R1-NO-QUERY-IO`), and so does a published file input.
    ///
    /// Without the overlay clause an open buffer that no load has published yet
    /// would be invisible to the import ladder, so a relative import between two
    /// open documents in a session that has not preloaded could not resolve —
    /// the very read this view exists to avoid.
    fn holds_file(&self, file: &Path) -> bool {
        if self.holds_document(file) {
            return true;
        }
        self.inputs
            .is_some_and(|inputs| inputs.is_published_file(file))
    }

    /// Only the overlay layer counts: a published file input is not an open
    /// document, so it cannot carry a specifier past a directory no layer could
    /// answer for.
    fn holds_document(&self, file: &Path) -> bool {
        self.documents
            .as_ref()
            .is_some_and(|documents| documents.holds_document(file))
    }

    /// A published file input answers its own existence question before the
    /// parent listing is consulted (see [`InputView::holds_file`]): the listing
    /// is the older observation, and an importer naming a file the store holds
    /// must be able to reach it without a provider read.
    fn is_file(&self, file: &Path) -> bool {
        if self.holds_file(file) {
            return true;
        }
        let (Some(parent), Some(name)) = (file.parent(), file.file_name()) else {
            return false;
        };
        let Some(name) = name.to_str() else {
            return false;
        };
        self.dir(parent)
            .is_some_and(|listing| listing.has_file(name))
    }

    fn is_absent_dir(&self, path: &Path) -> bool {
        self.inputs.is_some_and(|inputs| inputs.is_absent_dir(path))
    }

    fn answer_dir(&self, dir: &Path) -> DirAnswer {
        // Mirrors `dir`, but only a layer that actually answered decides: the
        // overlay either holds a listing or says nothing, the frozen inputs
        // either hold one or carry their own negative observation, and only the
        // provider layer may report a read it could not answer. When no layer
        // answers, the view says `Unknown` — never `Missing`.
        if let Some(documents) = self.documents.as_ref()
            && let Some(listing) = documents.dir(dir)
        {
            return DirAnswer::Listed(listing);
        }
        if let Some(inputs) = self.inputs
            && let Some(answer) = inputs.dir_answer(dir)
        {
            return answer;
        }
        match &self.seam {
            Some(seam) => seam.answer_dir(dir),
            // No provider: no layer answered, so this view holds nothing for
            // `dir`. It reports [`Unknown`](DirAnswer::Unknown) — "no layer
            // answered" — not `Missing`, which would claim a layer *proved* the
            // path is not a directory. The import ladder keeps them apart: a
            // store-proven `Missing` directory blocks every path below it (the
            // F1 boundary, `R1-PUBLISHED-FILE-VS-LISTING`), while an `Unknown`
            // one still lets a positive file observation — an open document or a
            // published file input — connect a specifier to that exact path.
            None => DirAnswer::Unknown,
        }
    }
}

fn hash_path(hash: &mut impl sha2::Digest, path: &Path) {
    let path = path.as_os_str().as_encoded_bytes();
    hash.update((path.len() as u64).to_le_bytes());
    hash.update(path);
}

fn language_code(language: Option<LanguageKind>) -> u8 {
    match language {
        None => 0,
        Some(LanguageKind::ArkTs) => 1,
        Some(LanguageKind::TypeScript) => 2,
        Some(LanguageKind::JavaScript) => 3,
        Some(LanguageKind::DeclarationArkTs) => 4,
        Some(LanguageKind::DeclarationTypeScript) => 5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_db::io::MemLoaderIo;

    fn text(value: &str) -> Arc<str> {
        Arc::from(value)
    }

    fn preview(bytes: &[u8]) -> Arc<[u8]> {
        Arc::from(bytes)
    }

    #[test]
    fn a_preview_is_withdrawn_by_its_observation_or_the_listing_that_proved_it() {
        let mut inputs = Inputs::new();
        let dir = Path::new("/p/resources/base/media");
        let file = dir.join("icon.png");
        assert!(inputs.set_dir(
            dir,
            DirListing::new(vec![file.clone()], Vec::new(), Vec::new())
        ));
        let listed = inputs.semantic_identity();
        assert!(inputs.set_file_preview(&file, Some(preview(b"png"))));
        assert_eq!(
            inputs.preview(&file).map(|bytes| &**bytes),
            Some(&b"png"[..])
        );
        let with_preview = inputs.semantic_identity();
        assert_ne!(with_preview, listed);

        assert!(inputs.set_file_preview(&file, None));
        assert!(inputs.preview(&file).is_none());
        assert!(inputs.revision_of(&file).is_none());
        assert_ne!(inputs.semantic_identity(), with_preview);

        // A successful read revokes an older absence for the same path.
        assert!(inputs.set_absent_file(&file));
        assert!(inputs.is_absent_file(&file));
        assert!(inputs.set_file_preview(&file, Some(preview(b"png"))));
        assert!(!inputs.is_absent_file(&file));
        assert!(inputs.preview(&file).is_some());

        // A replacement listing that no longer names the file drops its bytes.
        assert!(inputs.set_dir(dir, DirListing::new(Vec::new(), Vec::new(), Vec::new())));
        assert!(inputs.preview(&file).is_none());

        // Removing the directory drops everything below it, not only its
        // direct children (a preview under a nested qualifier is covered too).
        let nested = dir.join("dark/media/icon.png");
        assert!(inputs.set_file_preview(&nested, Some(preview(b"png"))));
        assert!(inputs.set_absent_dir(dir));
        assert!(inputs.preview(&nested).is_none());
    }

    #[test]
    fn set_file_keeps_the_revision_of_unchanged_content() {
        let mut inputs = Inputs::new();
        assert!(inputs.set_file(Path::new("/p/a.ets"), text("a"), None, None));
        let first = inputs.revision_of(Path::new("/p/a.ets")).expect("revision");

        assert!(
            !inputs.set_file(Path::new("/p/a.ets"), text("a"), None, None),
            "identical content is not a change"
        );
        assert_eq!(inputs.revision_of(Path::new("/p/a.ets")), Some(first));

        assert!(inputs.set_file(Path::new("/p/a.ets"), text("b"), None, None));
        assert_eq!(inputs.revision_of(Path::new("/p/a.ets")), Some(first + 1));
        assert_eq!(inputs.text(Path::new("/p/a.ets")).as_deref(), Some("b"));
        assert_eq!(inputs.file_count(), 1);
    }

    #[test]
    fn semantic_identity_ignores_revision_cursors_and_tracks_every_input_family() {
        let mut inputs = Inputs::new();
        assert!(inputs.set_file(Path::new("/p/a.ets"), text("a"), None, None));
        let initial = inputs.semantic_identity();
        let revision = inputs.revision();

        inputs.touch();
        assert_eq!(inputs.revision(), revision + 1);
        assert_eq!(
            inputs.semantic_identity(),
            initial,
            "a revision-only move changes no input fact"
        );

        assert!(inputs.set_declared_language(Path::new("/p/a.ets"), Some(LanguageKind::ArkTs)));
        assert_eq!(
            inputs.semantic_identity(),
            initial,
            "a declaration equal to the path's effective language is not a parse change"
        );

        assert!(
            inputs.set_declared_language(Path::new("/p/a.ets"), Some(LanguageKind::TypeScript))
        );
        assert_ne!(
            inputs.semantic_identity(),
            initial,
            "a declaration that changes the effective language changes the identity"
        );
        assert!(inputs.set_declared_language(Path::new("/p/a.ets"), Some(LanguageKind::ArkTs)));
        assert_eq!(inputs.semantic_identity(), initial);

        assert!(inputs.set_file(Path::new("/p/a.ets"), text("b"), None, None));
        let changed_text = inputs.semantic_identity();
        assert_ne!(changed_text, initial);
        assert!(inputs.set_file(Path::new("/p/a.ets"), text("a"), None, None));
        assert_eq!(inputs.semantic_identity(), initial);

        let listing = DirListing::new(vec![PathBuf::from("/p/entry.ets")], Vec::new(), Vec::new());
        assert!(inputs.set_dir(Path::new("/p"), listing));
        let changed_dir = inputs.semantic_identity();
        assert_ne!(changed_dir, initial);

        assert!(inputs.set_absent_file(Path::new("/p/missing.ets")));
        let changed_absence = inputs.semantic_identity();
        assert_ne!(changed_absence, changed_dir);

        assert!(
            inputs.set_declared_language(Path::new("/p/overlay.ets"), Some(LanguageKind::ArkTs))
        );
        assert_ne!(inputs.semantic_identity(), changed_absence);
    }

    #[test]
    fn a_one_path_change_invalidates_only_its_semantic_shard() {
        let path = Path::new("/p/a.ets");
        let mut inputs = Inputs::new();
        assert!(inputs.set_file(path, text("a"), None, None));
        inputs.semantic_identity();
        assert!(
            inputs
                .semantic_shards
                .iter()
                .all(|shard| shard.get().is_some())
        );

        assert!(inputs.set_file(path, text("b"), None, None));
        let changed_shard = shard_of(&path_key(path));
        for (index, shard) in inputs.semantic_shards.iter().enumerate() {
            assert_eq!(
                shard.get().is_none(),
                index == changed_shard,
                "only the changed path's shard is invalidated"
            );
        }

        inputs.semantic_identity();
        assert!(
            inputs
                .semantic_shards
                .iter()
                .all(|shard| shard.get().is_some())
        );
    }

    #[test]
    fn every_input_family_invalidates_exactly_the_affected_semantic_shards() {
        use std::collections::BTreeSet;

        fn path_with_unused_shard(prefix: &str, used: &mut BTreeSet<usize>) -> PathBuf {
            for index in 0.. {
                let path = PathBuf::from(format!("/p/{prefix}-{index}.ets"));
                let shard = shard_of(&path_key(&path));
                if used.insert(shard) {
                    return path;
                }
            }
            unreachable!("the shard space is larger than the test's path set")
        }

        fn invalidated_shards(inputs: &Inputs) -> BTreeSet<usize> {
            inputs
                .semantic_shards
                .iter()
                .enumerate()
                .filter_map(|(index, shard)| shard.get().is_none().then_some(index))
                .collect()
        }

        let mut used = BTreeSet::new();
        let file = path_with_unused_shard("file", &mut used);
        let absent = path_with_unused_shard("absent", &mut used);
        let dir = path_with_unused_shard("dir", &mut used);
        let child = path_with_unused_shard("child", &mut used);
        let declared = path_with_unused_shard("declared", &mut used);
        let shards = |path: &Path| BTreeSet::from([shard_of(&path_key(path))]);

        let mut inputs = Inputs::new();
        assert!(inputs.set_file(&file, text("a"), None, None));
        assert!(inputs.set_absent_file(&absent));
        assert!(inputs.set_dir(&dir, DirListing::default()));
        assert!(inputs.set_absent_file(&child));
        assert!(inputs.set_absent_dir(&child));
        assert!(inputs.set_declared_language(&declared, Some(LanguageKind::TypeScript)));
        inputs.semantic_identity();
        assert!(invalidated_shards(&inputs).is_empty());

        assert!(inputs.set_file(&file, text("b"), None, None));
        assert_eq!(invalidated_shards(&inputs), shards(&file));
        inputs.semantic_identity();

        assert!(inputs.set_absent_dir(&absent));
        assert_eq!(invalidated_shards(&inputs), shards(&absent));
        inputs.semantic_identity();

        let listing = DirListing::new(vec![child.clone()], Vec::new(), Vec::new());
        assert!(inputs.set_dir(&dir, listing));
        let mut directory_revocations = shards(&dir);
        directory_revocations.extend(shards(&child));
        assert_eq!(invalidated_shards(&inputs), directory_revocations);
        inputs.semantic_identity();

        assert!(inputs.set_declared_language(&declared, Some(LanguageKind::ArkTs)));
        assert_eq!(invalidated_shards(&inputs), shards(&declared));
    }

    #[test]
    fn semantic_shard_cache_is_copy_on_write_and_thread_safe() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Inputs>();

        let mut original = Inputs::new();
        assert!(original.set_file(Path::new("/p/a.ets"), text("a"), None, None));
        let mut snapshot = original.clone();
        assert!(Arc::ptr_eq(
            &original.semantic_shards,
            &snapshot.semantic_shards
        ));

        assert!(snapshot.set_file(Path::new("/p/a.ets"), text("b"), None, None));
        assert!(!Arc::ptr_eq(
            &original.semantic_shards,
            &snapshot.semantic_shards
        ));
        assert_eq!(original.semantic_identity(), {
            let mut baseline = Inputs::new();
            baseline.set_file(Path::new("/p/a.ets"), text("a"), None, None);
            baseline.semantic_identity()
        });
        assert_ne!(snapshot.semantic_identity(), original.semantic_identity());
    }

    #[test]
    fn absence_knows_what_was_probed() {
        let mut inputs = Inputs::new();
        inputs.set_absent_file(Path::new("/p/lib"));
        inputs.set_absent_dir(Path::new("/p/lib"));
        assert!(inputs.is_absent_file(Path::new("/p/lib")));
        assert!(inputs.is_absent_dir(Path::new("/p/lib")));
        assert!(!inputs.is_absent_file(Path::new("/p/other")));
        assert_eq!(inputs.absent_count(), 2);
        // A directory input clears only the directory absence.
        inputs.set_dir(Path::new("/p/lib"), DirListing::default());
        assert!(inputs.is_absent_file(Path::new("/p/lib")));
        assert!(!inputs.is_absent_dir(Path::new("/p/lib")));
    }

    #[test]
    fn a_root_or_language_change_is_a_change() {
        let root = SourceRootId::from_raw(3);
        let mut inputs = Inputs::new();
        inputs.set_file(Path::new("/p/a.ets"), text("a"), None, None);
        let first = inputs.revision_of(Path::new("/p/a.ets")).expect("revision");
        assert!(inputs.set_file(
            Path::new("/p/a.ets"),
            text("a"),
            Some(root),
            Some(LanguageKind::ArkTs)
        ));
        assert_eq!(inputs.revision_of(Path::new("/p/a.ets")), Some(first + 1));
        assert_eq!(
            inputs
                .file(Path::new("/p/a.ets"))
                .expect("input")
                .source_root,
            Some(root)
        );
    }

    #[test]
    fn absence_and_reappearance_never_reuse_a_revision() {
        let mut inputs = Inputs::new();
        inputs.set_file(Path::new("/p/a.ets"), text("a"), None, None);
        let first = inputs.revision_of(Path::new("/p/a.ets")).expect("revision");
        assert!(inputs.set_absent_file(Path::new("/p/a.ets")));
        assert!(inputs.file(Path::new("/p/a.ets")).is_none());
        assert!(inputs.is_absent_file(Path::new("/p/a.ets")));
        assert!(
            !inputs.set_absent_file(Path::new("/p/a.ets")),
            "already absent"
        );
        assert_eq!(inputs.absent_count(), 1);
        assert!(inputs.set_file(Path::new("/p/a.ets"), text("a"), None, None));
        assert!(
            !inputs.is_absent_file(Path::new("/p/a.ets")),
            "a present input is not absent"
        );
        assert_eq!(
            inputs.revision_of(Path::new("/p/a.ets")),
            Some(first + 2),
            "the counter keeps counting across removal"
        );
    }

    #[test]
    fn directory_inputs_round_trip_and_track_changes() {
        let mut inputs = Inputs::new();
        let dir = Path::new("/p/src");
        let listing = DirListing::new(vec![dir.join("a.ets")], Vec::new(), Vec::new());
        assert!(inputs.set_dir(dir, listing.clone()));
        assert!(!inputs.set_dir(dir, listing));
        assert_eq!(inputs.dir(dir).expect("listing").files.len(), 1);
        assert_eq!(inputs.dir_count(), 1);
        assert_eq!(inputs.revision_of(dir), Some(1));
    }

    /// The revocation rule, stated as the store's own behaviour: a listing is a
    /// newer observation of the names inside the directory it lists, so it
    /// revokes the absences it contradicts — and only those.
    #[test]
    fn a_published_listing_revokes_the_absences_it_contradicts() {
        let parent = Path::new("/p/src");
        let file = parent.join("a.ets");
        let dir = parent.join("sub");
        let dangling = parent.join("dangling");
        let mut inputs = Inputs::new();
        inputs.set_absent_file(&file);
        inputs.set_absent_dir(&file);
        inputs.set_absent_file(&dir);
        inputs.set_absent_dir(&dir);
        inputs.set_absent_file(&dangling);
        inputs.set_absent_dir(&dangling);

        assert!(inputs.set_dir(
            parent,
            DirListing::new(
                vec![file.clone()],
                vec![dir.clone()],
                vec![dangling.clone()],
            )
        ));

        assert!(
            !inputs.is_absent_file(&file),
            "a name held as a file exists as a file"
        );
        assert!(
            inputs.is_absent_dir(&file),
            "a file is still not a directory: that record is not contradicted"
        );
        assert!(
            !inputs.is_absent_file(&dir),
            "a name held as a directory exists, so 'nothing there' is refuted"
        );
        assert!(!inputs.is_absent_dir(&dir), "and it exists as a directory");
        assert!(
            inputs.is_absent_file(&dangling) && inputs.is_absent_dir(&dangling),
            "a dangling symlink proves neither existence nor kind"
        );

        // The revoked directory question is a real question again: the provider
        // answers it, and the read is counted.
        let io = MemLoaderIo::new();
        io.add_dir(&dir);
        let view = LayeredView::new(&inputs, &io);
        assert_eq!(
            view.answer_dir(&dir),
            DirAnswer::Listed(DirListing::default()),
            "the provider, not the revoked record, answers the directory question"
        );
        assert_eq!(view.misses(), 1);
    }

    /// The revocation is a change even when the listing itself is unchanged and
    /// even though the revoked path has no content revision to move: the caller
    /// must be able to tell that the store state changed.
    #[test]
    fn revoking_an_absence_is_reported_as_a_change() {
        let parent = Path::new("/p/src");
        let file = parent.join("a.ets");
        let listing = DirListing::new(vec![file.clone()], Vec::new(), Vec::new());
        let mut inputs = Inputs::new();
        inputs.set_dir(parent, listing.clone());
        inputs.set_absent_file(&file);
        assert!(inputs.is_absent_file(&file));

        assert!(
            inputs.set_dir(parent, listing.clone()),
            "the second listing revokes the later absence, which is a change"
        );
        assert!(!inputs.is_absent_file(&file));
        assert!(
            !inputs.set_dir(parent, listing),
            "applying it again changes nothing"
        );
        assert_eq!(
            inputs.dir_count(),
            1,
            "and the directory was not duplicated"
        );
    }

    /// Order, not priority: an absence applied *after* the listing that holds
    /// the name is the newer observation and stands. The two questions about a
    /// path stay separate throughout.
    #[test]
    fn an_absence_applied_after_the_listing_stands() {
        let parent = Path::new("/p/src");
        let file = parent.join("a.ets");
        let mut inputs = Inputs::new();
        inputs.set_dir(
            parent,
            DirListing::new(vec![file.clone()], Vec::new(), Vec::new()),
        );
        assert!(inputs.set_absent_file(&file));
        assert!(inputs.is_absent_file(&file));
        assert_eq!(
            inputs.text(&file),
            None,
            "the negative answer is the newest observation"
        );

        // And the other order in a fresh store: the listing wins again.
        let mut inputs = Inputs::new();
        inputs.set_absent_file(&file);
        inputs.set_dir(
            parent,
            DirListing::new(vec![file.clone()], Vec::new(), Vec::new()),
        );
        assert!(!inputs.is_absent_file(&file));
    }

    #[test]
    fn pure_inputs_view_answers_only_what_it_holds() {
        let mut inputs = Inputs::new();
        inputs.set_file(
            Path::new("/p/a.ets"),
            text("a"),
            None,
            Some(LanguageKind::ArkTs),
        );
        inputs.set_dir(
            Path::new("/p"),
            DirListing::new(vec![PathBuf::from("/p/a.ets")], Vec::new(), Vec::new()),
        );
        let view: &dyn InputView = &inputs;
        assert_eq!(view.text(Path::new("/p/a.ets")).as_deref(), Some("a"));
        assert!(view.is_file(Path::new("/p/a.ets")));
        assert!(!view.is_file(Path::new("/p/missing.ets")));
        assert!(view.is_dir(Path::new("/p")));
        assert!(view.text(Path::new("/p/missing.ets")).is_none());
    }

    #[test]
    fn layered_view_prefers_inputs_and_reads_the_provider_on_a_miss() {
        let io = MemLoaderIo::new();
        io.add_file("/p/disk.ets", "disk")
            .add_file("/p/both.ets", "from disk");
        let mut inputs = Inputs::new();
        inputs.set_file(Path::new("/p/both.ets"), text("from inputs"), None, None);
        let view = LayeredView::new(&inputs, &io);

        assert_eq!(
            view.text(Path::new("/p/both.ets")).as_deref(),
            Some("from inputs")
        );
        assert_eq!(view.text(Path::new("/p/disk.ets")).as_deref(), Some("disk"));
        assert!(view.text(Path::new("/p/missing.ets")).is_none());
        assert_eq!(view.misses(), 2, "one provider read plus one failure");
        assert_eq!(
            io.text_reads(),
            vec![
                PathBuf::from("/p/disk.ets"),
                PathBuf::from("/p/missing.ets")
            ]
        );
    }

    #[test]
    fn a_child_of_a_published_file_is_answered_without_a_probe() {
        // The SDK declaration shape in miniature: `@ohos.ability` resolves to a
        // *file*, and the entry ladder then asks whether there is anything
        // inside it. A published file has no children.
        let io = MemLoaderIo::new();
        let mut inputs = Inputs::new();
        inputs.set_file(Path::new("/p/a.d.ts"), text("export {};\n"), None, None);
        let view = LayeredView::new(&inputs, &io);

        assert_eq!(view.answer_dir(Path::new("/p/a.d.ts")), DirAnswer::Missing);
        assert!(view.dir(Path::new("/p/a.d.ts/index.ets")).is_none());
        assert!(view.text(Path::new("/p/a.d.ts/oh-package.json5")).is_none());
        assert!(
            !inputs.has_no_text(Path::new("/p/a.d.ts")),
            "the published file itself is text, not a proven absence"
        );
        assert_eq!(
            view.text(Path::new("/p/a.d.ts")).as_deref(),
            Some("export {};\n")
        );
        assert_eq!(view.misses(), 0, "the provider was never consulted");
    }

    #[test]
    fn a_published_listing_answers_the_kind_of_its_entries() {
        let io = MemLoaderIo::new();
        let mut inputs = Inputs::new();
        inputs.set_dir(
            Path::new("/p"),
            DirListing::new(
                vec![PathBuf::from("/p/file.ets")],
                vec![PathBuf::from("/p/dir")],
                vec![PathBuf::from("/p/dangling")],
            ),
        );
        let view = LayeredView::new(&inputs, &io);

        // Not in the listing: neither a file nor a directory, no read.
        assert_eq!(view.answer_dir(Path::new("/p/gone")), DirAnswer::Missing);
        assert!(view.text(Path::new("/p/gone")).is_none());
        // Listed as a file: not a directory, no read.
        assert_eq!(
            view.answer_dir(Path::new("/p/file.ets")),
            DirAnswer::Missing
        );
        // Listed as a directory: its own listing is still unknown, so the
        // provider is asked (and answers).
        assert!(view.dir(Path::new("/p/dir")).is_none());
        assert!(view.text(Path::new("/p/dir")).is_none());
        // Listed as neither (a dangling symlink): left to the provider.
        assert_eq!(
            view.answer_dir(Path::new("/p/dangling")),
            DirAnswer::Missing
        );
        assert_eq!(
            view.misses(),
            2,
            "only the two the listing kind does not settle were read"
        );
    }

    #[test]
    fn layered_view_consults_documents_first() {
        #[derive(Debug)]
        struct Docs;
        impl InputView for Docs {
            fn dir(&self, _dir: &Path) -> Option<DirListing> {
                None
            }

            fn text(&self, file: &Path) -> Option<Arc<str>> {
                (file == Path::new("/p/both.ets")).then(|| text("from the editor"))
            }
        }

        let io = MemLoaderIo::new();
        io.add_file("/p/both.ets", "from disk");
        let mut inputs = Inputs::new();
        inputs.set_file(Path::new("/p/both.ets"), text("from inputs"), None, None);
        let docs = Docs;
        let view = LayeredView::with_documents(&docs, &inputs, &io);
        assert_eq!(
            view.text(Path::new("/p/both.ets")).as_deref(),
            Some("from the editor")
        );
        assert_eq!(view.misses(), 0, "the overlay answered");
    }

    #[test]
    fn layered_view_reports_zero_misses_when_inputs_hold_everything() {
        let io = MemLoaderIo::new();
        let mut inputs = Inputs::new();
        inputs.set_file(Path::new("/p/a.ets"), text("a"), None, None);
        inputs.set_dir(
            Path::new("/p"),
            DirListing::new(vec![PathBuf::from("/p/a.ets")], Vec::new(), Vec::new()),
        );
        let view = LayeredView::new(&inputs, &io);
        assert!(view.is_file(Path::new("/p/a.ets")));
        assert_eq!(view.text(Path::new("/p/a.ets")).as_deref(), Some("a"));
        assert_eq!(view.misses(), 0);
        assert_eq!(io.read_count(), 0, "the provider was never consulted");
    }

    #[test]
    fn parse_config_for_matches_the_snapshot_derivation() {
        use crate::base_db::{SourceRootConfig, parse_config_for};
        use crate::syntax::SyntaxFeature;
        let root = SourceRootConfig {
            api_level: Some(12),
            syntax_features: SourceRootConfig::arkts()
                .syntax_features
                .without(SyntaxFeature::ArkUiDsl),
            ..SourceRootConfig::arkts()
        };
        let config = parse_config_for(LanguageKind::ArkTs, Some(root));
        assert_eq!(config.api_level, Some(12));
        assert!(!config.supports(SyntaxFeature::ArkUiDsl));
        // The root's feature set reaches ArkTS only; other modes stay inert.
        let ts = parse_config_for(LanguageKind::TypeScript, Some(root));
        assert_eq!(ts.language_mode, crate::syntax::LanguageMode::TypeScript);
        assert_eq!(ts.features, crate::syntax::SyntaxFeatureSet::NONE);
        // No root: the language default, never another root's config.
        let bare = parse_config_for(LanguageKind::TypeScript, None);
        assert_eq!(bare, crate::syntax::ParseConfig::typescript());
    }

    /// The one derivation: declaration, then the published input, then the
    /// extension — and an undeclared path answers exactly what it answered
    /// before the overlay existed.
    #[test]
    fn language_of_prefers_the_declaration_then_the_input_then_the_extension() {
        let mut inputs = Inputs::new();
        assert_eq!(
            inputs.language_of(Path::new("/p/a.ets")),
            Some(LanguageKind::ArkTs),
            "no input, no declaration: the extension"
        );
        assert_eq!(inputs.language_of(Path::new("/p/oh-package.json5")), None);

        inputs.set_file(
            Path::new("/p/a.ets"),
            text("a"),
            None,
            Some(LanguageKind::JavaScript),
        );
        assert_eq!(
            inputs.language_of(Path::new("/p/a.ets")),
            Some(LanguageKind::JavaScript),
            "a published input records the language it was published with"
        );

        inputs.set_declared_language(Path::new("/p/a.ets"), Some(LanguageKind::TypeScript));
        assert_eq!(
            inputs.language_of(Path::new("/p/a.ets")),
            Some(LanguageKind::TypeScript),
            "the declaration outranks both"
        );
        assert_eq!(
            inputs.language_of(Path::new("/p/b.ets")),
            Some(LanguageKind::ArkTs),
            "and says nothing about any other path"
        );
    }

    /// The overlay's central invariant: a declared path is stored under the
    /// declared language however it is published, and moving the declaration
    /// moves exactly that path's input revision.
    #[test]
    fn a_declaration_survives_every_publication_and_moves_only_its_path() {
        let mut inputs = Inputs::new();
        inputs.set_file(Path::new("/p/a.ts"), text("a"), None, None);
        inputs.set_file(Path::new("/p/b.ts"), text("b"), None, None);
        let a_first = inputs.revision_of(Path::new("/p/a.ts")).expect("a");
        let b_first = inputs.revision_of(Path::new("/p/b.ts")).expect("b");
        assert_eq!(
            inputs.language_of(Path::new("/p/a.ts")),
            Some(LanguageKind::TypeScript)
        );

        assert!(inputs.set_declared_language(Path::new("/p/a.ts"), Some(LanguageKind::ArkTs)));
        assert_eq!(
            inputs.file(Path::new("/p/a.ts")).expect("a").language,
            Some(LanguageKind::ArkTs)
        );
        assert_eq!(
            inputs.revision_of(Path::new("/p/a.ts")),
            Some(a_first + 1),
            "the declaration is part of the input's identity"
        );
        assert_eq!(
            inputs.revision_of(Path::new("/p/b.ts")),
            Some(b_first),
            "and moves no other input"
        );
        assert_eq!(
            inputs.language_of(Path::new("/p/b.ts")),
            Some(LanguageKind::TypeScript)
        );

        // Republishing the same bytes (a preload, a reload, a watcher) keeps the
        // declaration instead of reverting to the extension...
        assert!(
            !inputs.set_file(Path::new("/p/a.ts"), text("a"), None, None),
            "and the republished input is not even a change"
        );
        assert!(inputs.set_file(Path::new("/p/a.ts"), text("a2"), None, None));
        assert_eq!(
            inputs.file(Path::new("/p/a.ts")).expect("a").language,
            Some(LanguageKind::ArkTs)
        );

        // ...an absence does not clear it either...
        inputs.set_absent_file(Path::new("/p/a.ts"));
        assert_eq!(
            inputs.declared_language(Path::new("/p/a.ts")),
            Some(LanguageKind::ArkTs)
        );
        assert!(inputs.set_file(Path::new("/p/a.ts"), text("a3"), None, None));
        assert_eq!(
            inputs.language_of(Path::new("/p/a.ts")),
            Some(LanguageKind::ArkTs)
        );

        // ...and only an explicit withdrawal restores the derivation.
        assert!(inputs.set_declared_language(Path::new("/p/a.ts"), None));
        assert_eq!(inputs.declared_language(Path::new("/p/a.ts")), None);
        assert_eq!(
            inputs.file(Path::new("/p/a.ts")).expect("a").language,
            Some(LanguageKind::TypeScript),
            "withdrawing restores the extension derivation"
        );
        assert!(
            !inputs.set_declared_language(Path::new("/p/a.ts"), None),
            "withdrawing nothing is not a change"
        );
        assert!(
            inputs.set_declared_language(Path::new("/p/a.ts"), Some(LanguageKind::ArkTs)),
            "re-declaring after a withdrawal is a change"
        );
        assert!(
            !inputs.set_declared_language(Path::new("/p/a.ts"), Some(LanguageKind::ArkTs)),
            "but declaring the same language again is not"
        );
    }

    /// A declaration does not need a published input: it is store state for the
    /// path, and the first publication of that path obeys it.
    #[test]
    fn a_declaration_for_an_unpublished_path_is_kept_and_applied() {
        let mut inputs = Inputs::new();
        assert!(inputs.set_declared_language(Path::new("/p/late.ts"), Some(LanguageKind::ArkTs)));
        assert_eq!(
            inputs.language_of(Path::new("/p/late.ts")),
            Some(LanguageKind::ArkTs),
            "a path with no text still derives the declared language"
        );
        assert!(!inputs.is_published_file(Path::new("/p/late.ts")));
        assert_eq!(inputs.declared_language_paths().count(), 1);

        assert!(inputs.set_file(Path::new("/p/late.ts"), text("late"), None, None));
        assert_eq!(
            inputs.file(Path::new("/p/late.ts")).expect("late").language,
            Some(LanguageKind::ArkTs)
        );
        assert_eq!(inputs.file_count(), 1);
    }
}
