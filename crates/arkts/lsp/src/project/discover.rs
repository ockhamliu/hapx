//! File traversal for project discovery.
//!
//! Traversal is deterministic: file lists are sorted before returning so
//! filesystem order never affects analysis results (design §12.2). It is also
//! **bounded** ([`WalkReport`]): the walk runs at `initialize` and on every
//! manifest-change event, on the state-owner thread, so a pathological tree
//! must not be able to make it recurse without limit, loop through symlinks, or
//! enumerate a project without end.

use std::collections::{BTreeSet, BinaryHeap};
use std::path::{Path, PathBuf};

use super::target_selection;

/// Extensions treated as HarmonyOS sources/declarations.
pub const SOURCE_EXTENSIONS: &[&str] = &["ets", "ts", "json5", "json"];

/// The manifests whose content defines the project plan.
///
/// [`ProjectModel::discover`](crate::project::model::ProjectModel::discover)
/// reads exactly these: `build-profile.json5` at the project root,
/// `<module>/src/main/module.json5` and `<module>/oh-package.json5`, plus the
/// project's `tsconfig.json` compiler configuration. A change to one of them
/// can move a module, a source root, a dependency set or a checker setting, so
/// it is the trigger for project rediscovery rather than a single-file input
/// update. An inherited tsconfig base is handled by the compiler-settings
/// resolver and watched by path, because it need not be named `tsconfig.json`.
pub const PROJECT_MANIFESTS: &[&str] = &[
    "build-profile.json5",
    "module.json5",
    "oh-package.json5",
    "tsconfig.json",
];

/// Whether `path` is one of the manifests discovery reads ([`PROJECT_MANIFESTS`]).
///
/// Matching is by file name at any depth, because two of the three live inside
/// a module directory whose shape discovery only learns by reading them.
pub fn is_project_manifest(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| PROJECT_MANIFESTS.contains(&name))
}

/// Directories that are never traversed: version control, IDE state,
/// hvigor build caches, build outputs, test-only sources, and Node-style
/// dependency trees. `oh_modules`/`.ohpm` are deliberately **not** skipped:
/// package resolution needs them.
///
/// The test-only entry is [`target_selection::OHOS_TEST_TARGET`], the same name
/// the target-selection rule refuses to select for any product build: the walk
/// skips the directory and the plan never claims it, so neither can disagree
/// about what "test-only" means.
const SKIPPED_DIRS: &[&str] = &[
    ".git",
    ".idea",
    ".hvigor",
    "build",
    target_selection::OHOS_TEST_TARGET,
    "node_modules",
];

/// Deepest directory level one walk descends to, below the root (the root is
/// level 0).
///
/// A fixed invariant of the walk, not a tunable resource policy — the same
/// shape as [`MAX_INPUT_FILE_BYTES`](crate::base_db::MAX_INPUT_FILE_BYTES): a
/// legal HarmonyOS project's deepest source file sits about a dozen levels below
/// the root (root, module, `src/main/ets`, package directories), so a cap of 64
/// is five times the deepest real tree and is reached only by a deliberately
/// pathological one. The tunable budget an operator owns is the *loader's*
/// ([`LoadBudget`](crate::analysis::loader::LoadBudget), `--max-files`/
/// `--max-dirs`/`--max-rounds`), which governs the reads that answer queries;
/// this walk reads no file contents at all.
const MAX_WALK_DEPTH: usize = 64;

/// Entries one walk may visit, the root included.
///
/// Fixed for the same reason as [`MAX_WALK_DEPTH`]: it is the bound that keeps
/// one enumeration's memory finite, not a policy about how much of a project is
/// worth looking at. It bounds both what the walk *visits* and what it *holds*:
/// a directory's listing is streamed under the remaining budget, so neither a
/// single directory's children nor the pending work stack can grow past this
/// cap (see [`walk_and_collect`]). A project past it still discovers — the
/// enumeration is not what discovery decides anything with — and the
/// [`WalkReport`] says the list is a prefix.
const MAX_WALK_ENTRIES: usize = 100_000;

/// Entries between two reads of a walk's cancellation predicate.
///
/// The predicate is a relaxed atomic load; 256 entries amortise it below the
/// `is_dir` probe every iteration already performs, while a large tree still
/// stops within a bounded number of entries instead of at the end. This is a
/// checkpoint **density**, not a budget: it bounds response time, never what a
/// complete walk sees.
pub const CANCEL_CHECK_ENTRIES: usize = 256;

/// What one walk may spend, in the shape of
/// [`LoadBudget`](crate::analysis::loader::LoadBudget).
///
/// [`Default`] is the fixed invariant production runs under — discovery and the
/// checker both take [`WalkBudget::default`] and no CLI flag or config field
/// plumbs another value — and the type exists so the bound is a value the walk
/// is *given* rather than a constant hidden in its body: a test can pin a bound
/// small enough to reach with a hermetic fixture, and a future caller whose tree
/// is genuinely larger can raise it in one named place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkBudget {
    /// Deepest level descended to, below the root. A directory at the cap is
    /// visited but not listed.
    pub max_depth: usize,
    /// Entries visited, the root included. Reaching it stops the walk.
    pub max_entries: usize,
}

impl Default for WalkBudget {
    fn default() -> WalkBudget {
        WalkBudget {
            max_depth: MAX_WALK_DEPTH,
            max_entries: MAX_WALK_ENTRIES,
        }
    }
}

/// What one walk enumerated, under which bounds, and whether a cap cut it short.
///
/// The walk's counterpart of [`LoadReport::truncated`](crate::analysis::loader::LoadReport::truncated):
/// a caller that reads a whole project out of a file list must be able to tell a
/// complete enumeration from a prefix of one, and a truncated walk is never
/// allowed to look complete.
///
/// [`cancelled`](Self::cancelled) is a **different** fact from
/// [`truncated`](Self::truncated): a budget cap stops the walk because the tree
/// is too large, while a cancellation stops it because the caller no longer
/// wants the answer. The two are reported separately so a cancelled walk can
/// never be rendered as "the project is too big", and so a budget-truncated walk
/// is never mistaken for an interrupted one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkReport {
    /// Entries visited, the root included: directories (descended into or not)
    /// and the files the visitor was called for.
    pub entries: usize,
    /// The walk stopped at a prefix: it reached [`WalkBudget::max_depth`] or
    /// spent [`WalkBudget::max_entries`], so entries below the cut were not
    /// visited.
    pub truncated: bool,
    /// The walk stopped at a prefix because its cancellation predicate fired.
    ///
    /// The predicate is read at the start and then every
    /// [`CANCEL_CHECK_ENTRIES`] entries, never per entry: one relaxed atomic
    /// load per 256 visits is below the cost of the `is_dir` probe already on
    /// the same iteration, while still bounding the stop to a fraction of a
    /// large tree.
    pub cancelled: bool,
    /// The bounds this walk ran under, so the report explains itself.
    pub budget: WalkBudget,
    /// The most entries the **work stack** ever held at once, the root
    /// included.
    ///
    /// Measurement state for the stack's own bound — no answer reads it. The
    /// stack is trimmed to what the budget can still visit, so this is bounded
    /// by [`WalkBudget::max_entries`] for every budget that lets the walk make
    /// progress (a zero-entry budget still pushes the root, so it reports 1);
    /// a test pins it with a directory far wider than its budget.
    ///
    /// **What it does not measure: the per-directory listing.** The listing is
    /// streamed under the remaining budget, so the retained heap is bounded too
    /// — but that is a property of the loop's shape, not something this field
    /// observes. A `read_dir → collect → sort → take(remaining)` that
    /// materialises the whole directory and truncates it *before* the push
    /// keeps this value at its streamed level and leaves every assertion green.
    /// The listing-materialisation bound is therefore registered as an
    /// **unpinned residual** in design §12.3, with that shape as its evidence.
    /// This field pins the stack and the sorted prefix, and claims no more.
    pub peak_pending: usize,
}

impl WalkReport {
    /// The warning a truncated walk is reported with, naming both bounds so an
    /// operator can tell a cap from a broken tree. Only meaningful when
    /// [`truncated`](Self::truncated).
    pub fn truncation_message(&self) -> String {
        format!(
            "project enumeration stopped at a prefix after {} entries \
             (depth cap {}, entry cap {}): the project file list is incomplete",
            self.entries, self.budget.max_depth, self.budget.max_entries
        )
    }
}

/// Whether `path` is a project file (manifest, source, declaration).
///
/// Matching is purely by the final extension, so `.d.ets`/`.d.ts`
/// declarations (whose extension is `ets`/`ts`) are covered as well.
pub fn is_source_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| SOURCE_EXTENSIONS.contains(&extension))
}

/// Collect project files below `root`, sorted, with the walk's [`WalkReport`].
///
/// Skips hidden directories (`.git`, `.idea`, `.hvigor`), `build`/`ohosTest`
/// outputs, and Node-style `node_modules` (but keeps `oh_modules`). The report
/// is returned rather than dropped: a bounded walk may stop at a prefix, and a
/// caller that treats the list as the project's files must check
/// [`WalkReport::truncated`] first. `budget` bounds the walk; production passes
/// [`WalkBudget::default`].
pub fn collect_files(
    root: &Path,
    budget: WalkBudget,
) -> Result<(Vec<PathBuf>, WalkReport), std::io::Error> {
    collect_files_with_cancellation(root, budget, &|| false)
}

/// [`collect_files`] observing a cancellation predicate.
///
/// The predicate is read at the same checkpoints as
/// [`walk_and_collect_with_cancellation`]; a walk it stops returns the files it
/// visited before the stop and a [`WalkReport::cancelled`] report. A caller
/// that cannot use a prefix must check the report before treating the list as
/// the project's file list.
pub fn collect_files_with_cancellation(
    root: &Path,
    budget: WalkBudget,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Result<(Vec<PathBuf>, WalkReport), std::io::Error> {
    if !root.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("project root is not a directory: {}", root.display()),
        ));
    }
    let mut files = Vec::new();
    let mut visitor = |path: &Path| {
        if path.is_file() && is_source_file(path) {
            files.push(path.to_path_buf());
        }
    };
    let report = walk_and_collect_with_cancellation(root, &mut visitor, budget, cancel);
    debug_assert!(
        files.windows(2).all(|pair| pair[0] <= pair[1]),
        "files are sorted"
    );
    Ok((files, report))
}

/// Traverse `root` eagerly calling `visitor` for every entry, within `budget`,
/// and report what the walk covered; used by tests.
///
/// The root itself is visited first, then descendants depth-first in sorted
/// order. Skipped directories are neither visited nor descended into. Order and
/// the set of visited paths are deterministic for a fixed tree: an entry's
/// position comes from its name, never from filesystem order.
///
/// The walk is total and bounded, for the same reason the crate's analysis
/// walks are (see `analysis::type_members::duplicate_member_diagnostics`):
///
/// * **an explicit work stack**, not recursion: a tree's depth is bounded only
///   by the platform's path handling — measured at 325 levels of two-character
///   names (or 488 one-character names) under a ~47-byte temporary root on
///   macOS, where an absolute path may not exceed 1024 bytes, and thousands on
///   a platform with longer paths — and this walk runs on the
///   state-owner thread at `initialize` and again on every manifest-change
///   event, where a stack overflow is a crash rather than a diagnostic. Depth
///   costs heap here, so the budget's depth bound cannot overflow whatever it is
///   set to;
/// * **a directory is entered at most once per identity**
///   ([`visit_identity`]), so a symlink cycle — a directory holding a link back
///   to an ancestor — terminates instead of walking ever-longer spellings of the
///   same directory, and two links to one directory are enumerated once;
/// * **[`WalkBudget`]**, so what a pathological tree can cost is finite, with
///   the hit reported in the returned [`WalkReport`] rather than hidden. The
///   bound covers *memory*, not only visits: a directory's listing is streamed
///   under the remaining budget, only the smallest children the walk could still
///   visit are retained, and the work stack is trimmed to the same budget, so a
///   single wide directory can neither materialise its whole listing nor push it
///   all. The listing bound is a property of the loop's shape, not of a field
///   an answer reads: [`WalkReport::peak_pending`] observes the stack only, and
///   design §12.3 registers the listing-materialisation bound as an unpinned
///   residual.
pub fn walk_and_collect<F: FnMut(&Path)>(
    root: &Path,
    visitor: &mut F,
    budget: WalkBudget,
) -> WalkReport {
    walk_and_collect_with_cancellation(root, visitor, budget, &|| false)
}

/// [`walk_and_collect`] observing a cancellation predicate at the walk's
/// checkpoint density ([`CANCEL_CHECK_ENTRIES`]).
///
/// The predicate is read once at the start and then every
/// [`CANCEL_CHECK_ENTRIES`] visited entries. A fired predicate stops the walk
/// where it is: the visitor has seen the entries before the stop, the work
/// stack is dropped, and the report says [`WalkReport::cancelled`] — never
/// `truncated`, because a budget cap and a cancellation are different facts.
/// The walk owns no cancellation *decision*: it only calls the predicate the
/// caller supplied.
pub fn walk_and_collect_with_cancellation<F: FnMut(&Path)>(
    root: &Path,
    visitor: &mut F,
    budget: WalkBudget,
    cancel: &(dyn Fn() -> bool + Sync),
) -> WalkReport {
    let mut report = WalkReport {
        entries: 0,
        truncated: false,
        cancelled: false,
        budget,
        peak_pending: 1,
    };
    let mut visited: BTreeSet<PathBuf> = BTreeSet::new();
    // `(path, depth)`: the entry's kind is decided where it is popped, so a
    // directory whose listing the budget never reaches costs no probe.
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    // The next entry count at which the predicate is read. The first check is
    // at zero, so a token already set stops the walk before it visits the root.
    let mut next_check = 0usize;
    while let Some((entry, depth)) = stack.pop() {
        if report.entries >= next_check {
            next_check = report.entries.saturating_add(CANCEL_CHECK_ENTRIES);
            if cancel() {
                report.cancelled = true;
                break;
            }
        }
        let is_dir = entry.is_dir();
        // The skip list is applied where children are **listed**
        // ([`is_visitable_child`]), never to a popped entry: the root is popped
        // like any other entry, so a check here would also fire on the **walk
        // root** and a project whose root directory is called `build`,
        // `node_modules` or `ohosTest` would enumerate nothing at all — its
        // `build-profile.json5` would then look missing and discovery would
        // fail. The root is visited whatever its name. Applying the list at
        // listing time also keeps the streaming property: only the handful of
        // children whose name is on the list need the probe that tells a
        // directory from a file. An ordinary **file** named `build` is not a
        // directory, so `is_visitable_child` keeps it.
        if report.entries >= budget.max_entries {
            report.truncated = true;
            break;
        }
        report.entries += 1;
        visitor(&entry);
        if !is_dir {
            continue;
        }
        if !visited.insert(visit_identity(&entry)) {
            continue;
        }
        if depth >= budget.max_depth {
            // A directory at the cap is visited but not listed, and that is a
            // truncation only when it holds something: an **empty** directory
            // at the cap left nothing out, and reporting otherwise is a false
            // "the project file list is incomplete".
            if directory_holds_an_entry(&entry) {
                report.truncated = true;
            }
            continue;
        }
        // Stream the listing under the remaining budget. Only the children the
        // walk could still visit are retained, and the whole listing is never
        // materialised: a bounded max-heap keeps the *smallest* `remaining`
        // names, so the retained set is the sorted prefix the walk would have
        // visited, whatever order the filesystem lists the directory in.
        let remaining = budget.max_entries - report.entries;
        let mut kept: BinaryHeap<PathBuf> = BinaryHeap::new();
        let mut left_out = false;
        match std::fs::read_dir(&entry) {
            Ok(entries) => {
                for child in entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path())
                {
                    if !is_visitable_child(&child) {
                        continue;
                    }
                    if kept.len() < remaining {
                        kept.push(child);
                    } else if remaining == 0 {
                        // Nothing can be retained, so one visitable child is
                        // already proof of truncation and the rest of the
                        // listing need not be read.
                        left_out = true;
                        break;
                    } else if kept.peek().is_some_and(|largest| child < *largest) {
                        kept.pop();
                        kept.push(child);
                        left_out = true;
                    } else {
                        left_out = true;
                    }
                }
            }
            Err(_) => continue,
        }
        if left_out {
            report.truncated = true;
        }
        let children: Vec<PathBuf> = kept.into_sorted_vec();
        // Pending work is capped at what the budget can still visit. The new
        // children come *before* everything already on the stack in
        // depth-first order, so the entries that can never be popped are the
        // stack's far end, and that is what is dropped: the visited set stays
        // the sorted prefix.
        let cap = remaining;
        if stack.len() + children.len() > cap {
            let excess = stack.len() + children.len() - cap;
            drop(stack.drain(0..excess));
            report.truncated = true;
        }
        // Reverse push keeps the sorted depth-first order: the stack pops the
        // last push first.
        for child in children.into_iter().rev() {
            stack.push((child, depth + 1));
        }
        report.peak_pending = report.peak_pending.max(stack.len());
    }
    report
}

/// Whether the walk would visit `child`: every entry except a **directory**
/// whose name is on [`SKIPPED_DIRS`].
///
/// The name alone decides for every other entry, so the probe that tells a
/// skipped directory from a file that happens to share its name runs only for
/// the handful of names on the list — not once per child, which is what made a
/// wide directory cost a `stat` per entry.
///
/// `pub(crate)` because the scope scan
/// ([`crate::project::scope`]) traverses the workspace under exactly this skip
/// policy: a second, hand-written copy of the list is how the two walks would
/// start disagreeing about what a project tree contains.
pub(crate) fn is_visitable_child(path: &Path) -> bool {
    !is_skipped_dir(path) || !path.is_dir()
}

/// Whether `dir` holds at least one entry, read without materialising the
/// listing.
///
/// A directory the filesystem refuses to list answers `true`: the walk cannot
/// claim it left nothing out, and the conservative answer is the honest one.
fn directory_holds_an_entry(dir: &Path) -> bool {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(_) => true,
    }
}

/// Identity of a directory for cycle detection.
///
/// A lexical key — the entry's own spelling — cannot terminate a symlink cycle:
/// `<root>/a/link -> <root>` is entered as `<root>/a/link`, then as
/// `<root>/a/link/a/link`, and every round has a *new* spelling, so a lexical
/// visited set never matches and the walk is bounded only by the path length
/// limit. The identity a cycle cannot change is the directory the filesystem
/// resolves the path to, which [`std::fs::canonicalize`] returns portably: one
/// code path on every platform, no `cfg(unix)` device/inode pair to keep in
/// step, and it collapses every spelling of one directory (a symlink, a link to
/// a link, an alias) to one key.
///
/// What it does **not** catch: two paths that name one physical directory
/// without a symlink between them — a bind mount, which `canonicalize` reports
/// as the path it was given — are two keys, and a cycle built from one is left
/// to the caps. A directory `canonicalize` refuses (a self-referential link, a
/// path it cannot resolve) falls back to its lexical spelling, which is the
/// weaker key, so it too is left to the caps. The caps are therefore not
/// redundant with this set: they are what makes the walk terminate for the
/// cases identity cannot see.
fn visit_identity(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn is_skipped_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| SKIPPED_DIRS.contains(&name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_extensions_include_declarations() {
        for name in [
            "Index.ets",
            "util.ts",
            "types.d.ets",
            "types.d.ts",
            "module.json5",
            "oh-package.json5",
            "case.json",
        ] {
            assert!(is_source_file(Path::new(name)), "{name} should match");
        }
        for name in ["README.md", "hvigorfile.ts.build", "logo.png", ".gitignore"] {
            assert!(!is_source_file(Path::new(name)), "{name} should not match");
        }
    }

    /// The manifests a watcher must treat as a project-identity change, at any
    /// depth: `build-profile.json5` at the root and the per-module manifests
    /// discovery only finds by reading the directory structure.
    #[test]
    fn project_manifests_are_matched_by_name_at_any_depth() {
        for path in [
            "/p/build-profile.json5",
            "/p/tsconfig.json",
            "/p/entry/src/main/module.json5",
            "/p/entry/oh-package.json5",
            "/p/oh_modules/dep/oh-package.json5",
        ] {
            assert!(is_project_manifest(Path::new(path)), "{path} should match");
        }
        for path in [
            "/p/hvigorfile.ts",
            "/p/entry/src/main/ets/module.ets",
            "/p/oh-package-lock.json5",
            "/p/src/build-profile.json",
            "/p/build-profile.json5.bak",
        ] {
            assert!(
                !is_project_manifest(Path::new(path)),
                "{path} should not match"
            );
        }
    }
}
