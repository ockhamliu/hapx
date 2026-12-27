//! Atomic input transactions: the one way text, roots and listings enter the
//! database (roadmap R1, ra-architecture §2.2).
//!
//! A loader discovers files and directories through [`LoaderIo`], gathers them
//! into an [`InputTransaction`], and the state owner applies the whole batch in
//! one step: either every change is visible in the next snapshot or none is.
//! Applying reports an [`InputDelta`] with the inputs whose content actually
//! changed, so a caller can see precisely what a load invalidated.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::base_db::shard::ShardCopy;
use crate::base_db::{Inputs, SourceRootId};
use crate::text::LanguageKind;

/// One change in a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputChange {
    /// Set a file's text and parse identity. `source_root` is the deepest
    /// source root that owns the path; `language` is the loader's path-derived
    /// language (`None` for an input that is not source text).
    SetFile {
        path: PathBuf,
        text: Arc<str>,
        source_root: Option<SourceRootId>,
        language: Option<LanguageKind>,
    },
    /// Set a file's text **generation** and parse identity: the
    /// same change as [`SetFile`](Self::SetFile) for a caller that already
    /// holds a [`FileText`] — a mapped one from the seam, an overlay one from
    /// an open document — instead of a shared `Arc<str>`.
    SetFileText {
        path: PathBuf,
        text: crate::text::FileText,
        source_root: Option<SourceRootId>,
        language: Option<LanguageKind>,
    },
    /// Set or withdraw a file's media-preview bytes (a bounded binary read of
    /// an image the resource loader published). This is not a text input: the
    /// path keeps no `FileInput`, and `None` is the explicit observation
    /// "visited, but not previewable" — it removes a previous generation's
    /// preview rather than leaving it displayed.
    SetFilePreview {
        path: PathBuf,
        bytes: Option<Arc<[u8]>>,
    },
    /// Set one directory listing.
    SetDir {
        path: PathBuf,
        listing: crate::base_db::DirListing,
    },
    /// Record that a path was probed and does not exist as a file: any file
    /// input for it is dropped and the absence is remembered, so later queries
    /// answer without asking the provider again.
    SetAbsentFile { path: PathBuf },
    /// Record that a path was probed and does not exist as a directory.
    SetAbsentDir { path: PathBuf },
    /// Declare the language a client reported for a path (`didOpen`'s
    /// `languageId`), or withdraw the declaration with `None`.
    ///
    /// A declaration is sticky by path: it outlives `didClose`, every later
    /// publication of the path re-applies it, and no other path is affected
    /// (see [`Inputs`] and its module docs).
    SetDeclaredLanguage {
        path: PathBuf,
        language: Option<LanguageKind>,
    },
}

impl InputChange {
    /// The path this change is about.
    pub fn path(&self) -> &std::path::Path {
        match self {
            InputChange::SetFile { path, .. }
            | InputChange::SetFileText { path, .. }
            | InputChange::SetFilePreview { path, .. }
            | InputChange::SetDir { path, .. }
            | InputChange::SetAbsentFile { path }
            | InputChange::SetAbsentDir { path }
            | InputChange::SetDeclaredLanguage { path, .. } => path,
        }
    }
}

/// A batch of input changes applied together.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputTransaction {
    changes: Vec<InputChange>,
}

impl InputTransaction {
    pub fn new() -> InputTransaction {
        InputTransaction::default()
    }

    /// Add a file change.
    pub fn set_file(
        &mut self,
        path: impl Into<PathBuf>,
        text: Arc<str>,
        source_root: Option<SourceRootId>,
        language: Option<LanguageKind>,
    ) -> &mut InputTransaction {
        self.changes.push(InputChange::SetFile {
            path: path.into(),
            text,
            source_root,
            language,
        });
        self
    }

    /// Add a file change for a caller that holds the text **generation**
    /// no shared allocation is materialised in between, so a
    /// mapped generation reaches the store as the mapping it is.
    pub fn set_file_text(
        &mut self,
        path: impl Into<PathBuf>,
        text: crate::text::FileText,
        source_root: Option<SourceRootId>,
        language: Option<LanguageKind>,
    ) -> &mut InputTransaction {
        self.changes.push(InputChange::SetFileText {
            path: path.into(),
            text,
            source_root,
            language,
        });
        self
    }

    /// Add a media-preview byte change.
    pub fn set_file_preview(
        &mut self,
        path: impl Into<PathBuf>,
        bytes: Option<Arc<[u8]>>,
    ) -> &mut InputTransaction {
        self.changes.push(InputChange::SetFilePreview {
            path: path.into(),
            bytes,
        });
        self
    }

    /// Add a directory change.
    pub fn set_dir(
        &mut self,
        path: impl Into<PathBuf>,
        listing: crate::base_db::DirListing,
    ) -> &mut InputTransaction {
        self.changes.push(InputChange::SetDir {
            path: path.into(),
            listing,
        });
        self
    }

    /// Record a path as an absent file.
    pub fn set_absent_file(&mut self, path: impl Into<PathBuf>) -> &mut InputTransaction {
        self.changes
            .push(InputChange::SetAbsentFile { path: path.into() });
        self
    }

    /// Record a path as an absent directory.
    pub fn set_absent_dir(&mut self, path: impl Into<PathBuf>) -> &mut InputTransaction {
        self.changes
            .push(InputChange::SetAbsentDir { path: path.into() });
        self
    }

    /// Declare the language `path` is read as (`didOpen`'s `languageId`), or
    /// withdraw the declaration with `None`.
    ///
    /// The declaration is part of the batch: it becomes visible with the rest
    /// of the transaction's changes or not at all, and a later step in the same
    /// batch can move it again — the last step wins, exactly as it does for
    /// text and absence.
    pub fn declare_language(
        &mut self,
        path: impl Into<PathBuf>,
        language: Option<LanguageKind>,
    ) -> &mut InputTransaction {
        self.changes.push(InputChange::SetDeclaredLanguage {
            path: path.into(),
            language,
        });
        self
    }

    pub fn changes(&self) -> &[InputChange] {
        &self.changes
    }

    pub fn len(&self) -> usize {
        self.changes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Apply every change; the store revision moves once when anything
    /// changed. Applying the same transaction twice is a no-op the second
    /// time: unchanged content keeps its revision.
    ///
    /// The returned [`InputDelta`] records the *steps* that changed something,
    /// not the store's net state after the batch: a later step may undo an
    /// earlier one (see [`InputDelta`]).
    pub fn apply(&self, inputs: &mut Inputs) -> InputDelta {
        let mut changed_files = Vec::new();
        let mut changed_dirs = Vec::new();
        let mut absent = Vec::new();
        let mut declared = Vec::new();
        for change in &self.changes {
            match change {
                InputChange::SetFile {
                    path,
                    text,
                    source_root,
                    language,
                } => {
                    if inputs.set_file(path, text.clone(), *source_root, *language) {
                        changed_files.push(path.clone());
                    }
                }
                InputChange::SetFileText {
                    path,
                    text,
                    source_root,
                    language,
                } => {
                    if inputs.set_file_text(path, text.clone(), *source_root, *language) {
                        changed_files.push(path.clone());
                    }
                }
                InputChange::SetFilePreview { path, bytes } => {
                    if inputs.set_file_preview(path, bytes.clone()) {
                        changed_files.push(path.clone());
                    }
                }
                InputChange::SetDir { path, listing } => {
                    if inputs.set_dir(path, listing.clone()) {
                        changed_dirs.push(path.clone());
                    }
                }
                InputChange::SetAbsentFile { path } => {
                    if inputs.set_absent_file(path) {
                        absent.push(path.clone());
                    }
                }
                InputChange::SetAbsentDir { path } => {
                    if inputs.set_absent_dir(path) {
                        absent.push(path.clone());
                    }
                }
                InputChange::SetDeclaredLanguage { path, language } => {
                    if inputs.set_declared_language(path, *language) {
                        declared.push(path.clone());
                    }
                }
            }
        }
        let revision = if changed_files.is_empty()
            && changed_dirs.is_empty()
            && absent.is_empty()
            && declared.is_empty()
        {
            inputs.revision()
        } else {
            inputs.touch();
            inputs.revision()
        };
        InputDelta {
            revision,
            store_work: inputs.take_publish_work(),
            changed_files,
            changed_dirs,
            absent,
            declared,
        }
    }
}

/// What a transaction's *steps* changed, grouped by kind in application order
/// (the lists are never reordered).
///
/// This is **not** the store's net state. Each list names a step that changed
/// the store at the moment that step ran, and a later step in the same
/// transaction can undo an earlier one: `SetFile(P)` followed by
/// `SetAbsentFile(P)` reports `P` in both [`changed_files`](Self::changed_files)
/// and [`absent`](Self::absent), while the store ends up holding no file input
/// for `P` and `is_absent_file(P)` answers `true`. A cache consumer must
/// reconcile these lists against the store — or against a snapshot captured
/// after the apply — and must not read `changed_files` as "the files that are
/// there now": a path may appear in several lists, and the *last* step wins.
///
/// [`is_empty`](Self::is_empty) is unaffected: it answers "did any step change
/// anything", which is what the host's revision bump keys on.
///
/// Equality is **content equality**: what the transaction changed and the
/// revision it left behind, never the work ledger below — the same rule
/// [`ShardedMap`](super::ShardedMap)'s own `PartialEq` states.
#[derive(Debug, Clone, Default)]
pub struct InputDelta {
    /// The store revision after the transaction.
    pub revision: u64,
    /// The copy-on-write work this batch performed on the input store (issue
    /// how many shards were duplicated because an older generation still
    /// held them, and how many metadata entries those shards held.
    ///
    /// It is a **work** report, not a change report: a batch that changed
    /// nothing copies nothing, and a batch whose write landed in a store nobody
    /// else holds copies nothing either. [`is_empty`](Self::is_empty) keeps
    /// answering about the changes, so a caller that only cares what moved is
    /// unaffected. Measurement state never reaches equality: see the type's own
    /// documentation.
    pub store_work: ShardCopy,
    pub changed_files: Vec<PathBuf>,
    pub changed_dirs: Vec<PathBuf>,
    /// Paths this transaction recorded as absent (probed and not found).
    pub absent: Vec<PathBuf>,
    /// Paths whose declared language a step set or withdrew. A declaration is
    /// store state even when the path has no published input yet, so a caller
    /// must see it: it decides what a later publication of that path stores,
    /// and therefore that path's `ParseConfig`.
    pub declared: Vec<PathBuf>,
}

/// Content equality: the steps, the revision and nothing else.
///
/// `store_work` is measurement state, so it takes no part in
/// equality — two transactions that changed the same things at the same
/// revision are the same delta whatever each cost to write (
/// This is the rule
/// [`ShardedMap`](super::ShardedMap)'s own `PartialEq` already states about its
/// ledger.
impl PartialEq for InputDelta {
    fn eq(&self, other: &InputDelta) -> bool {
        self.revision == other.revision
            && self.changed_files == other.changed_files
            && self.changed_dirs == other.changed_dirs
            && self.absent == other.absent
            && self.declared == other.declared
    }
}

impl Eq for InputDelta {}

impl InputDelta {
    pub fn is_empty(&self) -> bool {
        self.changed_files.is_empty()
            && self.changed_dirs.is_empty()
            && self.absent.is_empty()
            && self.declared.is_empty()
    }

    /// Whether this transaction recorded the path as absent. A step, not the
    /// net state: `SetFile(P)` followed by `SetAbsentFile(P)` answers `true`
    /// here while the store holds no file input for `P`.
    pub fn recorded_absent(&self, path: &Path) -> bool {
        self.absent.iter().any(|absent| absent == path)
    }

    /// Whether a step of this transaction set or withdrew the path's declared
    /// language. A step, not the net state: a later step may move it again.
    pub fn changed_declaration(&self, path: &Path) -> bool {
        self.declared.iter().any(|declared| declared == path)
    }

    /// Whether a step of this transaction moved the file's content revision. A
    /// step, not the net state: a later `SetAbsentFile(P)` in the same batch
    /// drops the input again.
    pub fn changed_file(&self, path: &Path) -> bool {
        self.changed_files.iter().any(|changed| changed == path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_db::{DirListing, Inputs};

    fn text(value: &str) -> Arc<str> {
        Arc::from(value)
    }

    #[test]
    fn a_transaction_applies_every_change_atomically() {
        let mut inputs = Inputs::new();
        let mut tx = InputTransaction::new();
        tx.set_file("/p/main.ets", text("main"), None, Some(LanguageKind::ArkTs));
        tx.set_file(
            "/p/helper.ets",
            text("helper"),
            None,
            Some(LanguageKind::ArkTs),
        );
        tx.set_dir(
            "/p",
            DirListing::new(vec![PathBuf::from("/p/main.ets")], Vec::new(), Vec::new()),
        );
        assert_eq!(tx.len(), 3);

        let delta = tx.apply(&mut inputs);
        assert_eq!(delta.changed_files.len(), 2);
        assert_eq!(delta.changed_dirs.len(), 1);
        assert_eq!(inputs.file_count(), 2);
        assert_eq!(inputs.dir_count(), 1);
        assert_eq!(delta.revision, 1);
    }

    #[test]
    fn reapplying_an_identical_transaction_changes_nothing() {
        let mut inputs = Inputs::new();
        let mut tx = InputTransaction::new();
        tx.set_file("/p/a.ets", text("a"), None, None);
        let first = tx.apply(&mut inputs);
        assert!(!first.is_empty());

        let second = tx.apply(&mut inputs);
        assert!(second.is_empty(), "identical content is not a change");
        assert_eq!(second.revision, first.revision);
        assert_eq!(inputs.revision_of(Path::new("/p/a.ets")), Some(1));
    }

    #[test]
    fn a_body_only_change_leaves_the_other_files_revisions_alone() {
        let mut inputs = Inputs::new();
        let mut install = InputTransaction::new();
        install.set_file("/p/main.ets", text("import './lib';\n"), None, None);
        install.set_file("/p/lib.ets", text("export const x = 1;\n"), None, None);
        install.apply(&mut inputs);
        let main_revision = inputs.revision_of(Path::new("/p/main.ets"));
        let lib_revision = inputs.revision_of(Path::new("/p/lib.ets"));

        let mut edit = InputTransaction::new();
        edit.set_file(
            "/p/main.ets",
            text("import './lib';\nconst y = 2;\n"),
            None,
            None,
        );
        let delta = edit.apply(&mut inputs);
        assert!(delta.changed_file(Path::new("/p/main.ets")));
        assert!(!delta.changed_file(Path::new("/p/lib.ets")));
        assert_eq!(
            inputs.revision_of(Path::new("/p/lib.ets")),
            lib_revision,
            "an unrelated edit must not move a dependency's input revision"
        );
        assert!(inputs.revision_of(Path::new("/p/main.ets")) > main_revision);
    }

    #[test]
    fn absence_is_reported_drops_the_input_and_is_idempotent() {
        let mut inputs = Inputs::new();
        let mut install = InputTransaction::new();
        install.set_file("/p/a.ets", text("a"), None, None);
        install.apply(&mut inputs);

        let mut absent = InputTransaction::new();
        absent.set_absent_file("/p/a.ets");
        absent.set_absent_file("/p/never-existed.ets");
        let delta = absent.apply(&mut inputs);
        assert!(delta.recorded_absent(Path::new("/p/a.ets")));
        assert!(delta.recorded_absent(Path::new("/p/never-existed.ets")));
        assert!(inputs.file(Path::new("/p/a.ets")).is_none());
        assert!(inputs.is_absent_file(Path::new("/p/a.ets")));
        assert_eq!(delta.revision, inputs.revision());

        let again = absent.apply(&mut inputs);
        assert!(again.is_empty(), "the same absence is not a new change");
    }

    #[test]
    fn a_file_that_reappears_clears_the_absence() {
        let mut inputs = Inputs::new();
        let mut absent = InputTransaction::new();
        absent.set_absent_file("/p/a.ets");
        absent.apply(&mut inputs);
        assert!(inputs.is_absent_file(Path::new("/p/a.ets")));

        let mut install = InputTransaction::new();
        install.set_file("/p/a.ets", text("a"), None, None);
        let delta = install.apply(&mut inputs);
        assert!(delta.changed_file(Path::new("/p/a.ets")));
        assert!(!inputs.is_absent_file(Path::new("/p/a.ets")));
        assert_eq!(inputs.text(Path::new("/p/a.ets")).as_deref(), Some("a"));
    }

    /// Order decides across kinds too: an absence and a listing that
    /// contradicts it inside one transaction (roadmap R1 `R1-INPUT-POLICY`).
    /// The delta keeps reporting the *steps* that changed the store, so the
    /// absence step is reported even when the later listing undoes it.
    #[test]
    fn an_absence_and_a_contradicting_listing_are_ordered_within_one_transaction() {
        let parent = Path::new("/p/src");
        let file = parent.join("a.ets");
        let listing = DirListing::new(vec![file.clone()], Vec::new(), Vec::new());

        // Absence first, listing second: the listing is the newer observation.
        let mut inputs = Inputs::new();
        let mut absent_then_listed = InputTransaction::new();
        absent_then_listed.set_absent_file(&file);
        absent_then_listed.set_dir(parent, listing.clone());
        let delta = absent_then_listed.apply(&mut inputs);
        assert!(
            delta.recorded_absent(&file),
            "the absence step changed the store when it ran: {delta:?}"
        );
        assert!(
            delta.changed_dirs.contains(&parent.to_path_buf()),
            "and so did the listing: {delta:?}"
        );
        assert!(
            !inputs.is_absent_file(&file),
            "the later listing revoked the earlier absence"
        );

        // Listing first, absence second: the absence is the newer observation.
        let mut inputs = Inputs::new();
        let mut listed_then_absent = InputTransaction::new();
        listed_then_absent.set_dir(parent, listing);
        listed_then_absent.set_absent_file(&file);
        listed_then_absent.apply(&mut inputs);
        assert!(inputs.is_absent_file(&file), "the later absence stands");
        assert!(inputs.text(&file).is_none());
    }

    /// A transaction whose only effect is revoking an absence is a change: the
    /// caller must see it in the delta, and the store revision must move.
    #[test]
    fn a_transaction_that_only_revokes_an_absence_is_a_change() {
        let parent = Path::new("/p/src");
        let file = parent.join("a.ets");
        let listing = DirListing::new(vec![file.clone()], Vec::new(), Vec::new());
        let mut inputs = Inputs::new();
        let mut install = InputTransaction::new();
        install.set_dir(parent, listing.clone());
        install.apply(&mut inputs);

        let mut absent = InputTransaction::new();
        absent.set_absent_file(&file);
        absent.apply(&mut inputs);
        assert!(inputs.is_absent_file(&file));

        let revision = inputs.revision();
        let mut revoke = InputTransaction::new();
        revoke.set_dir(parent, listing);
        let delta = revoke.apply(&mut inputs);
        assert!(!inputs.is_absent_file(&file));
        assert!(!delta.is_empty(), "the revocation is a change: {delta:?}");
        assert!(delta.changed_dirs.contains(&parent.to_path_buf()));
        assert!(inputs.revision() > revision, "and it moves the store");
    }

    /// A declaration is a transaction step like every other one: it is reported
    /// by the delta, it moves the store, applying it twice changes nothing, and
    /// it needs no published input to exist.
    #[test]
    fn a_declaration_is_a_transaction_step_that_the_delta_reports() {
        let mut inputs = Inputs::new();
        assert!(inputs.set_file(Path::new("/p/a.ets"), text("a"), None, None));

        let mut declared = InputTransaction::new();
        declared.declare_language("/p/a.ets", Some(LanguageKind::TypeScript));
        declared.declare_language("/p/absent.ts", Some(LanguageKind::ArkTs));
        let delta = declared.apply(&mut inputs);
        assert!(delta.changed_declaration(Path::new("/p/a.ets")));
        assert!(
            delta.changed_declaration(Path::new("/p/absent.ts")),
            "a path with no published input can still be declared"
        );
        assert!(!delta.is_empty());
        assert_eq!(delta.revision, inputs.revision());
        assert_eq!(
            inputs.file(Path::new("/p/a.ets")).expect("a").language,
            Some(LanguageKind::TypeScript)
        );
        assert!(inputs.file(Path::new("/p/absent.ts")).is_none());

        let again = declared.apply(&mut inputs);
        assert!(again.is_empty(), "the same declarations are not a change");

        let mut withdrawn = InputTransaction::new();
        withdrawn.declare_language("/p/a.ets", None);
        assert!(
            withdrawn
                .apply(&mut inputs)
                .changed_declaration(Path::new("/p/a.ets"))
        );
        assert_eq!(
            inputs.language_of(Path::new("/p/a.ets")),
            Some(LanguageKind::ArkTs),
            "withdrawing restores the extension derivation"
        );
    }

    /// Order decides within one batch: a `SetFile` after a declaration is
    /// published under the declared language, and a declaration after a
    /// `SetFile` re-derives the input that is already there.
    #[test]
    fn a_declaration_and_a_file_change_are_ordered_within_one_transaction() {
        let mut declared_first = InputTransaction::new();
        declared_first.declare_language("/p/a.ts", Some(LanguageKind::ArkTs));
        declared_first.set_file("/p/a.ts", text("a"), None, Some(LanguageKind::TypeScript));
        let mut inputs = Inputs::new();
        declared_first.apply(&mut inputs);
        assert_eq!(
            inputs.file(Path::new("/p/a.ts")).expect("a").language,
            Some(LanguageKind::ArkTs),
            "the declaration is applied to the file published after it"
        );

        let mut declared_last = InputTransaction::new();
        declared_last.set_file("/p/a.ts", text("a"), None, Some(LanguageKind::TypeScript));
        declared_last.declare_language("/p/a.ts", Some(LanguageKind::ArkTs));
        let mut inputs = Inputs::new();
        let delta = declared_last.apply(&mut inputs);
        assert_eq!(
            inputs.file(Path::new("/p/a.ts")).expect("a").language,
            Some(LanguageKind::ArkTs),
            "and to the file that was already published"
        );
        assert!(delta.changed_file(Path::new("/p/a.ts")));
        assert!(delta.changed_declaration(Path::new("/p/a.ts")));
    }

    /// Two deltas that describe the same change are equal even when one of them
    /// had to copy a shard and the other wrote in place: the work ledger is
    /// measurement state and never reaches equality (, matching
    /// `ShardedMap`'s own rule).
    #[test]
    fn equality_ignores_the_work_ledger() {
        let install = |inputs: &mut Inputs| {
            let mut tx = InputTransaction::new();
            tx.set_file("/p/main.ets", text("one"), None, Some(LanguageKind::ArkTs));
            let delta = tx.apply(inputs);
            assert!(!delta.is_empty(), "the corpus is published");
        };
        let mut shared = Inputs::new();
        let mut sole = Inputs::new();
        install(&mut shared);
        install(&mut sole);

        // `shared` keeps a pinned generation, so its edit copies a populated
        // shard; `sole` is the writer's own store and copies nothing.
        let _pinned = shared.clone();
        let mut edit = InputTransaction::new();
        edit.set_file("/p/main.ets", text("two"), None, Some(LanguageKind::ArkTs));
        let copied = edit.apply(&mut shared);
        let in_place = edit.apply(&mut sole);
        assert!(
            copied.store_work.copied_entries > 0,
            "the pinned store copies a shard: {:?}",
            copied.store_work
        );
        assert!(
            in_place.store_work.is_empty(),
            "the sole-owner store copies nothing: {:?}",
            in_place.store_work
        );
        assert_eq!(
            copied, in_place,
            "the same change is the same delta whatever it cost to write"
        );
    }
}
