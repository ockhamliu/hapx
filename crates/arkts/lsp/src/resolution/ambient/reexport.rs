//! The re-export fixpoint over one scan's recorded files: relative target
//! resolution and the cycle/frame budget.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::base_db::{InputView, normalize_lexically};
use crate::resolution::imports::{INDEX_NAMES, RELATIVE_SUFFIXES};
use crate::syntax::lex;
use crate::text::TextRange;

use super::model::*;
use super::scan::*;
use super::*;

/// Ambient files between two cancellation reads while the SDK scan lexes them.
///
/// Lexing one declaration file is tens of microseconds to milliseconds; 64
/// files is a bound on the stop, not a per-file tax on the normal path.
const AMBIENT_CANCEL_CHECK_FILES: usize = 64;

/// Re-export frames between two cancellation reads in the fixpoint.
const AMBIENT_CANCEL_CHECK_FRAMES: usize = 256;

impl AmbientNameIndex {
    /// Read and index the declaration names of `files`, in the given order.
    ///
    /// `unlistable` is the caller's record of the ambient areas whose listing
    /// failed ([`SdkModel::load`] is the only caller that knows);
    /// [`unreadable`](AmbientDiscovery::unreadable) is this scan's own record
    /// of the candidates whose text the view could not answer.
    pub fn scan(
        view: &dyn InputView,
        files: &[PathBuf],
        unlistable: Vec<PathBuf>,
    ) -> AmbientNameIndex {
        Self::scan_with_cancellation(view, files, unlistable, &|| false)
            .expect("an uncancellable ambient scan always produces an index")
    }

    /// [`scan`](Self::scan) observing a cancellation predicate.
    ///
    /// `None` means the predicate fired during the file walk or the re-export
    /// fixpoint: a partial index is not returned, because half an ambient
    /// surface would make some names resolve and others silently not. The
    /// checkpoint density is [`AMBIENT_CANCEL_CHECK_FILES`] files and
    /// [`AMBIENT_CANCEL_CHECK_FRAMES`] re-export frames — a fraction of the
    /// lexing the loop does, and never one read per token.
    pub fn scan_with_cancellation(
        view: &dyn InputView,
        files: &[PathBuf],
        unlistable: Vec<PathBuf>,
        cancel: &(dyn Fn() -> bool + Sync),
    ) -> Option<AmbientNameIndex> {
        let mut scanned_files: Vec<ScannedFile> = Vec::new();
        let mut unreadable = Vec::new();
        let mut corrupt = Vec::new();
        let mut unmodelled_identifiers = Vec::new();
        let mut scanned = 0usize;
        let mut truncated = false;
        let mut heritage_truncated = false;
        let mut references_truncated = false;
        let mut next_check = 0usize;
        for path in files {
            if scanned >= next_check {
                next_check = scanned.saturating_add(AMBIENT_CANCEL_CHECK_FILES);
                if cancel() {
                    return None;
                }
            }
            if scanned >= MAX_AMBIENT_SCAN_FILES {
                truncated = true;
                break;
            }
            let Some(text) = view.text(path) else {
                unreadable.push(path.clone());
                continue;
            };
            scanned += 1;
            let lexed = lex(&text);
            if !lexed.errors.is_empty() {
                corrupt.push(path.clone());
            }
            if lexed.tokens.iter().any(|token| {
                token.kind == crate::syntax::TokenKind::Ident
                    && text[u32::from(token.range.start()) as usize
                        ..u32::from(token.range.end()) as usize]
                        .contains('\\')
            }) {
                unmodelled_identifiers.push(path.clone());
            }
            let surface =
                scan_ambient_text(&text, &mut heritage_truncated, &mut references_truncated);
            scanned_files.push(ScannedFile {
                path: path.clone(),
                surface,
            });
        }

        // The names this scan recorded as **`type` declarations**: the bootstrap
        // plan's alias closure follows a file's type-name candidates only when
        // the candidate actually names an alias, so a reference to a class or
        // an interface does not drag its declaring file in.
        let alias_names: BTreeSet<String> = scanned_files
            .iter()
            .flat_map(|file| file.surface.declarations.iter())
            .filter(|declaration| declaration.kind == "type")
            .map(|declaration| declaration.name.clone())
            .collect();

        // Re-export targets may only be files this scan already read: the
        // surface is closed over its own recorded candidate set, exactly like
        // the bootstrap plan is closed over `ambient_files`.
        let candidates: BTreeSet<PathBuf> =
            scanned_files.iter().map(|file| file.path.clone()).collect();
        let index_of: BTreeMap<PathBuf, usize> = scanned_files
            .iter()
            .enumerate()
            .map(|(index, file)| (file.path.clone(), index))
            .collect();

        let mut declarations: BTreeMap<String, Vec<(PathBuf, TextRange)>> = BTreeMap::new();
        let mut declarations_truncated = false;
        // Every file's own exported-name map, seeded from its local
        // declarations. A re-export propagates a target's canonical site into
        // the re-exporting file's map, which is what makes a chain
        // (`a` -> `b` -> declaration) reach the declaration in one fixpoint.
        let mut exported: Vec<BTreeMap<String, (PathBuf, TextRange)>> = scanned_files
            .iter()
            .map(|file| {
                file.surface
                    .declarations
                    .iter()
                    .map(|declaration| {
                        (
                            declaration.name.clone(),
                            (file.path.clone(), declaration.range),
                        )
                    })
                    .collect()
            })
            .collect();
        for file in &scanned_files {
            for declaration in &file.surface.declarations {
                push_site(
                    &mut declarations,
                    &mut declarations_truncated,
                    declaration.name.clone(),
                    file.path.clone(),
                    declaration.range,
                );
            }
        }

        let mut reexport_truncated = false;
        let mut frames = 0usize;
        let mut converged = false;
        for _ in 0..MAX_AMBIENT_REEXPORT_PASSES {
            // One checkpoint per pass: a pass re-reads no text, but it can
            // walk a large edge set, so the pass boundary alone is not enough
            // — the frame checkpoints below bound the individual pass too.
            if cancel() {
                return None;
            }
            let mut changed = false;
            'pass: for file_index in 0..scanned_files.len() {
                let path = scanned_files[file_index].path.clone();
                let edges = scanned_files[file_index].surface.edges.clone();
                let stars = scanned_files[file_index].surface.stars.clone();
                for edge in &edges {
                    if frames >= MAX_AMBIENT_REEXPORT_FRAMES {
                        reexport_truncated = true;
                        break 'pass;
                    }
                    frames += 1;
                    if frames.is_multiple_of(AMBIENT_CANCEL_CHECK_FRAMES) && cancel() {
                        return None;
                    }
                    let Some(target) = resolve_candidate(&candidates, &path, &edge.specifier)
                    else {
                        continue;
                    };
                    let Some(target_index) = index_of.get(&target).copied() else {
                        continue;
                    };
                    let Some((site_path, site_range)) =
                        exported[target_index].get(&edge.imported).cloned()
                    else {
                        continue;
                    };
                    if add_export(
                        &mut exported[file_index],
                        &mut declarations,
                        &mut declarations_truncated,
                        &edge.exported,
                        site_path,
                        site_range,
                    ) {
                        changed = true;
                    }
                }
                for specifier in &stars {
                    if frames >= MAX_AMBIENT_REEXPORT_FRAMES {
                        reexport_truncated = true;
                        break 'pass;
                    }
                    frames += 1;
                    if frames.is_multiple_of(AMBIENT_CANCEL_CHECK_FRAMES) && cancel() {
                        return None;
                    }
                    let Some(target) = resolve_candidate(&candidates, &path, specifier) else {
                        continue;
                    };
                    let Some(target_index) = index_of.get(&target).copied() else {
                        continue;
                    };
                    let additions: Vec<(String, (PathBuf, TextRange))> = exported[target_index]
                        .iter()
                        .map(|(name, site)| (name.clone(), site.clone()))
                        .collect();
                    for (name, (site_path, site_range)) in additions {
                        if name == "default" {
                            continue;
                        }
                        if add_export(
                            &mut exported[file_index],
                            &mut declarations,
                            &mut declarations_truncated,
                            &name,
                            site_path,
                            site_range,
                        ) {
                            changed = true;
                        }
                    }
                }
            }
            if reexport_truncated {
                break;
            }
            if !changed {
                converged = true;
                break;
            }
        }
        if !converged && !reexport_truncated {
            reexport_truncated = true;
        }

        Some(AmbientNameIndex {
            declarations,
            heritage: scanned_files
                .iter()
                .map(|file| (file.path.clone(), file.surface.heritage.clone()))
                .collect(),
            aliases: scanned_files
                .iter()
                .map(|file| {
                    let aliases = file
                        .surface
                        .referenced
                        .iter()
                        .filter(|name| alias_names.contains(*name))
                        .cloned()
                        .collect();
                    (file.path.clone(), aliases)
                })
                .collect(),
            discovery: AmbientDiscovery {
                candidates: files.len(),
                scanned,
                unreadable,
                unlistable,
                corrupt,
                unmodelled_identifiers,
                truncated,
                reexport_truncated,
                declarations_truncated,
                heritage_truncated,
                references_truncated,
            },
        })
    }
}

/// Record `(name, path, range)` in the declaration map, and in the caller's
/// per-file export map. Returns whether the name was new there.
pub(super) fn add_export(
    exported: &mut BTreeMap<String, (PathBuf, TextRange)>,
    declarations: &mut BTreeMap<String, Vec<(PathBuf, TextRange)>>,
    truncated: &mut bool,
    name: &str,
    path: PathBuf,
    range: TextRange,
) -> bool {
    if let std::collections::btree_map::Entry::Vacant(entry) = exported.entry(name.to_string()) {
        entry.insert((path.clone(), range));
        push_site(declarations, truncated, name.to_string(), path, range);
        true
    } else {
        false
    }
}

/// Append one declaration site to a name's merged group, recording the
/// [`MAX_AMBIENT_DECLARATIONS`] cut when a new name would exceed it.
pub(super) fn push_site(
    declarations: &mut BTreeMap<String, Vec<(PathBuf, TextRange)>>,
    truncated: &mut bool,
    name: String,
    path: PathBuf,
    range: TextRange,
) {
    match declarations.get_mut(&name) {
        Some(sites) => {
            if !sites
                .iter()
                .any(|(held, held_range)| held == &path && *held_range == range)
            {
                sites.push((path, range));
            }
        }
        None => {
            if declarations.len() >= MAX_AMBIENT_DECLARATIONS {
                *truncated = true;
                return;
            }
            declarations.insert(name, vec![(path, range)]);
        }
    }
}

/// Resolve a re-export specifier against the recorded ambient candidate set.
///
/// Only a **relative** specifier can name another ambient file: an ambient area
/// is read one level deep, and a package/module specifier (`@ohos.*`, a kit, an
/// `oh_modules` package) names a module that is not ambient, so it contributes
/// nothing. The ladder is the shared one
/// ([`RELATIVE_SUFFIXES`], [`INDEX_NAMES`]) and the lookup is against the
/// candidate set, never the filesystem.
pub(super) fn resolve_candidate(
    candidates: &BTreeSet<PathBuf>,
    from: &Path,
    specifier: &str,
) -> Option<PathBuf> {
    if !(specifier == "."
        || specifier == ".."
        || specifier.starts_with("./")
        || specifier.starts_with("../"))
    {
        return None;
    }
    let base = normalize_lexically(&from.parent()?.join(specifier));
    let mut tried = Vec::with_capacity(1 + RELATIVE_SUFFIXES.len() + INDEX_NAMES.len());
    tried.push(base.clone());
    for suffix in RELATIVE_SUFFIXES {
        tried.push(append_suffix(&base, suffix));
    }
    for index in INDEX_NAMES {
        tried.push(base.join(index));
    }
    tried
        .into_iter()
        .find(|candidate| candidates.contains(candidate))
}

/// `<dir>/helper` + `.ets` -> `<dir>/helper.ets` (never `helper/.ets`), the
/// same spelling [`crate::resolution::imports`]'s ladder uses.
pub(super) fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    match path.file_name() {
        Some(file_name) => {
            let mut name = file_name.to_os_string();
            name.push(suffix);
            path.with_file_name(name)
        }
        None => path.to_path_buf(),
    }
}
