//! `workspace/willRenameFiles`: keep static relative import and re-export
//! specifiers pointing at the renamed files.
//!
//! The request is answered from the snapshot's frozen file table only: every
//! static `import ... from '…'` and `export ... from '…'` clause in an
//! in-project source file is read from the module graph's own load, its
//! specifier is resolved by the shared resolver, and the clause is rewritten
//! only when the importing file or the resolved target file is one of the
//! `FileRename` entries of this request.
//!
//! # What is rewritten
//!
//! * The **content** of the specifier literal (quotes excluded) — the same
//!   span `textDocument/documentLink` links — so a client that applies the
//!   `WorkspaceEdit` keeps its own quote style and statement shape.
//! * A specifier whose target is renamed: `../common/Util` →
//!   `../common/Core` when `Util.ets` becomes `Core.ets`.
//! * Every relative specifier of an importer that is itself renamed, because
//!   its relation to every unchanged target moves with it.
//! * Extension/index elision is preserved when the new target still admits it:
//!   `./helpers` (resolving `helpers/index.ets`) keeps the directory spelling
//!   when the entry is now `tools/index.ets`, and spells `./helpers/tools` when
//!   the entry loses the index name. Every candidate is re-resolved against
//!   the post-rename path set; a candidate another file would shadow falls
//!   back to the fully spelled relative path, and a target outside the project
//!   root or escaping it is left alone.
//! * Multiple entries of one request are applied together: a moved importer and
//!   a renamed target in the same request compose, and a swap reads the old
//!   table for both sides.
//!
//! # What is deliberately not rewritten
//!
//! * A bare package or workspace-package specifier: its spelling is not a
//!   relative path and is not computed from the file table.
//! * Dynamic `import('…')` expressions and `require('…')` calls.
//! * Installed packages and SDK declarations: read-only inputs, never edit
//!   targets.
//! * Directory renames: the request names only the directory, no child file is
//!   matched, so the answer is `null`. The advertised filter matches files.
//! * A specifier literal carrying an escape sequence (its bytes do not equal
//!   the parsed specifier), or a computed new specifier that would need a
//!   string escape (`'`, `"`, `\` or a control character in a file name): the
//!   clause is skipped rather than guessed at.
//!
//! # Completeness
//!
//! The answer is the whole edit set for the snapshot's **file table**. An edit
//! set that may leave an importer outside that table stale is worse than no
//! edit, so — like `textDocument/rename` — the request refuses with
//! [`FileRenameError`] while [`AnalysisSnapshot::project_inputs_complete`] is
//! false. The request layer first gives the host one bounded attempt to earn
//! the table (`PooledPrepared` with the project-first gate), and the pure
//! compute this module exposes never reads the provider.
//!
//! An unknown target (a `FileRename` whose old file is not in the table, or a
//! file no relative clause resolves to) has no edit and answers `None`; an
//! empty edit is never fabricated.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use lsp_types::{RenameFilesParams, TextEdit, WorkspaceEdit};

use crate::analysis::snapshot::AnalysisSnapshot;
use crate::base_db::{normalize_lexically, path_key};
use crate::features::lsp_projection::to_lsp_range;
use crate::features::request::RequestContext;
use crate::resolution::imports::{INDEX_NAMES, RELATIVE_SUFFIXES, is_relative};
use crate::text::{LanguageKind, TextRange, uri_to_path};

/// Why `workspace/willRenameFiles` did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileRenameError {
    /// The snapshot's file table is not proven to be the whole project, so an
    /// importer outside it could not be enumerated.
    IncompleteProject(String),
}

impl std::fmt::Display for FileRenameError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IncompleteProject(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for FileRenameError {}

/// How a rewritten specifier spelled its target.
///
/// The new specifier keeps the old clause's level of explicitness: an explicit
/// extension stays explicit, a suffix-elided spelling stays elided, and a
/// directory-entry spelling (`./dir` for `dir/index.ets`) stays a directory
/// while the new entry still has an index name. A candidate is still verified
/// against the post-rename path set before it is returned, so a collision can
/// only make the answer more explicit, never wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Spelling {
    /// The specifier named the target file path exactly (extension included).
    Exact,
    /// The specifier named the target with its source suffix elided.
    SuffixElided,
    /// The specifier named the target's directory (its index file).
    IndexElided,
}

/// `workspace/willRenameFiles` for one snapshot.
///
/// `Ok(None)` when no static relative specifier needs to change (including a
/// request naming a target the file table does not know). `Err` while the
/// project file table is not proven complete; the request layer maps that to a
/// `RequestFailed` error so a rename never proceeds on a partial edit set.
pub fn will_rename_files(
    snapshot: &AnalysisSnapshot,
    params: &RenameFilesParams,
) -> Result<Option<WorkspaceEdit>, FileRenameError> {
    if !snapshot.project_inputs_complete() {
        return Err(FileRenameError::IncompleteProject(
            incomplete_project_message(snapshot),
        ));
    }
    Ok(compute(snapshot, params))
}

/// The request without the completeness gate, for the caller that has already
/// proved the table complete (the protocol handler runs the gate inside
/// [`will_rename_files`] too, so the two cannot drift).
fn compute(snapshot: &AnalysisSnapshot, params: &RenameFilesParams) -> Option<WorkspaceEdit> {
    let renames: Vec<RenamePair> = params
        .files
        .iter()
        .filter_map(|file| {
            let old = normalize_lexically(&uri_to_path(&file.old_uri)?);
            let new = normalize_lexically(&uri_to_path(&file.new_uri)?);
            (path_key(&old) != path_key(&new)).then_some(RenamePair { old, new })
        })
        .collect();
    if renames.is_empty() {
        return None;
    }
    // Rename identities are compared by the snapshot's load-time canonical
    // spelling (a symlinked workspace root must not hide a rename from the
    // resolution answer), while the new spelling is the client's own path.
    let mut renamed: HashMap<PathBuf, PathBuf> = HashMap::with_capacity(renames.len());
    for rename in &renames {
        renamed.insert(snapshot.canonical_path(&rename.old), rename.new.clone());
    }
    // The post-rename path set: the published table with every renamed old
    // path removed and every new path added. Specifier verification resolves
    // against this set only, so a candidate that a different file would shadow
    // after the operation is rejected before it can become an edit.
    let renamed_identities: HashSet<PathBuf> = renames
        .iter()
        .map(|rename| snapshot.canonical_path(&rename.old))
        .collect();
    let mut world: HashSet<PathBuf> = snapshot
        .known_paths()
        .into_iter()
        .filter(|path| !renamed_identities.contains(&snapshot.canonical_path(path)))
        .map(|path| path_key(&path))
        .collect();
    for rename in &renames {
        world.insert(path_key(&rename.new));
    }

    // One request context: the graph that resolves the clauses and the graph
    // the rest of a request's features would read are the same one.
    let context = RequestContext::new(snapshot);
    let graph = context.graph();
    let mut groups: Vec<(lsp_types::Uri, Vec<TextEdit>)> = Vec::new();

    for path in snapshot.known_paths() {
        if snapshot.sdk.owns_declaration_path(&path) {
            continue;
        }
        if graph.package_owner(&path).is_some() {
            // An installed package's own files are read-only inputs: an edit
            // inside its directory would not survive the next install anyway.
            continue;
        }
        if !path.starts_with(&snapshot.project.root) {
            continue;
        }
        if LanguageKind::from_path(&path).is_none() {
            continue;
        }
        let Some(module) = graph.load(&path) else {
            continue;
        };
        let moved_importer = renamed.get(&snapshot.canonical_path(&path)).cloned();
        let mut edits: Vec<TextEdit> = Vec::new();

        let clauses = module
            .tree
            .import_clauses
            .iter()
            .map(|clause| (clause.specifier.as_str(), clause.specifier_range))
            .chain(
                module
                    .tree
                    .export_clauses
                    .iter()
                    .map(|clause| (clause.specifier.as_str(), clause.specifier_range)),
            );
        for (specifier, literal_range) in clauses {
            if specifier.is_empty() || !is_relative(specifier) {
                continue;
            }
            let Some(literal_range) = literal_range else {
                continue;
            };
            let Some(content) = specifier_content(literal_range, specifier) else {
                continue;
            };
            let Some(target) = graph.resolve_specifier(&module, specifier, literal_range) else {
                continue;
            };
            let target_rename = renamed.get(&snapshot.canonical_path(&target)).cloned();
            if moved_importer.is_none() && target_rename.is_none() {
                continue;
            }
            let new_importer = moved_importer.as_deref().unwrap_or(path.as_path());
            let Some(new_dir) = new_importer.parent() else {
                continue;
            };
            let new_target = target_rename.as_deref().unwrap_or(target.as_path());
            // The resolver confines relative imports to the project root. A
            // rename that moves either end out of that root has no specifier
            // the resolver would accept, so no edit is guessed for it.
            let project_root = normalize_lexically(&snapshot.project.root);
            if !new_importer.starts_with(&project_root) || !new_target.starts_with(&project_root) {
                continue;
            }
            let Some(new_specifier) =
                rewritten_specifier(specifier, &path, &target, new_dir, new_target, &world)
            else {
                continue;
            };
            if new_specifier == specifier {
                continue;
            }
            if new_specifier.chars().any(|character| {
                character == '\'' || character == '"' || character == '\\' || character.is_control()
            }) {
                continue;
            }
            edits.push(TextEdit {
                range: to_lsp_range(&module.document, content),
                new_text: new_specifier,
            });
        }
        if edits.is_empty() {
            continue;
        }
        edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
        let Ok(uri) = module.uri.parse::<lsp_types::Uri>() else {
            continue;
        };
        match groups.iter_mut().find(|(existing, _)| existing == &uri) {
            Some((_, grouped)) => grouped.extend(edits),
            None => groups.push((uri, edits)),
        }
    }

    if groups.is_empty() {
        return None;
    }
    Some(WorkspaceEdit {
        changes: Some(groups.into_iter().collect()),
        document_changes: None,
        change_annotations: None,
    })
}

/// The new specifier for one resolved clause, or `None` when it cannot be
/// proven to resolve to the new target in the post-rename path set.
///
/// `old_importer` and `old_target` are the pre-rename paths `old_specifier`
/// resolved through; `new_dir` is the importing file's post-rename directory
/// and `new_target` the target's post-rename path.
fn rewritten_specifier(
    old_specifier: &str,
    old_importer: &Path,
    old_target: &Path,
    new_dir: &Path,
    new_target: &Path,
    world: &HashSet<PathBuf>,
) -> Option<String> {
    let spelling = old_spelling(old_specifier, old_importer, old_target)?;
    let preferred = respelled(spelling, new_dir, new_target)?;
    if selected_file(world, new_dir, &preferred)
        .is_some_and(|selected| selected == path_key(new_target))
    {
        return Some(preferred);
    }
    // The preferred spelling is shadowed in the post-rename table (another
    // suffix or another index now wins the ladder): fall back to the fully
    // spelled relative path, whose first candidate is the target itself.
    let exact = relative_to(new_dir, new_target)?;
    selected_file(world, new_dir, &exact)
        .is_some_and(|selected| selected == path_key(new_target))
        .then_some(exact)
}

/// How `old_specifier` spelled `old_target` from `old_importer`, when that
/// spelling is one of the resolver's ladder forms.
fn old_spelling(old_specifier: &str, old_importer: &Path, old_target: &Path) -> Option<Spelling> {
    let from_dir = old_importer.parent()?;
    let joined = normalize_lexically(&from_dir.join(old_specifier));
    if same_path(&joined, old_target) {
        return Some(Spelling::Exact);
    }
    if RELATIVE_SUFFIXES
        .iter()
        .any(|suffix| same_path(&append_suffix(&joined, suffix), old_target))
    {
        return Some(Spelling::SuffixElided);
    }
    if INDEX_NAMES
        .iter()
        .any(|index| same_path(&joined.join(index), old_target))
    {
        return Some(Spelling::IndexElided);
    }
    None
}

/// The relative path components from `from_dir` to `target`, including `..`
/// where the target is above the directory. `None` when the two paths have
/// different roots or a non-UTF-8 component (nothing can be spelled then).
fn relative_to(from_dir: &Path, target: &Path) -> Option<String> {
    let from_parts = path_parts(from_dir)?;
    let target_parts = path_parts(target)?;
    let common = from_parts
        .iter()
        .zip(target_parts.iter())
        .take_while(|(from, target)| from == target)
        .count();
    if common == 0 {
        return None;
    }
    let ups = from_parts.len() - common;
    let downs = &target_parts[common..];
    Some(relative_specifier_parts(ups, downs))
}

/// The specifier for a target path's parent directory when that path is a
/// directory entry (`index.ets` &c.), else the suffix-elided spelling of the
/// target itself.
fn respelled(spelling: Spelling, new_dir: &Path, new_target: &Path) -> Option<String> {
    match spelling {
        Spelling::Exact => relative_to(new_dir, new_target),
        Spelling::SuffixElided => {
            relative_to(new_dir, new_target).map(|specifier| strip_source_suffix(&specifier))
        }
        Spelling::IndexElided => {
            let name = new_target.file_name()?.to_str()?;
            if INDEX_NAMES.contains(&name)
                && let Some(directory) = new_target.parent()
            {
                relative_to(new_dir, directory)
            } else {
                // The entry lost its index name: the clause still needs to
                // name a file, so keep the suffix-elided form instead.
                relative_to(new_dir, new_target).map(|specifier| strip_source_suffix(&specifier))
            }
        }
    }
}

/// `./`- or `../`-prefixed POSIX specifier for `downs` below `ups` directories.
fn relative_specifier_parts(ups: usize, downs: &[&str]) -> String {
    if ups == 0 && downs.is_empty() {
        return ".".to_string();
    }
    let mut parts: Vec<&str> = vec![".."; ups];
    parts.extend_from_slice(downs);
    let joined = parts.join("/");
    if ups == 0 {
        format!("./{joined}")
    } else {
        joined
    }
}

/// The suffix-free spelling of a relative specifier, when its last segment
/// carries a resolver suffix.
fn strip_source_suffix(specifier: &str) -> String {
    for suffix in [".d.ets", ".d.ts", ".ets", ".ts"] {
        if let Some(stem) = specifier.strip_suffix(suffix) {
            return stem.to_string();
        }
    }
    specifier.to_string()
}

/// `<dir>/helper` + `.ets` -> `<dir>/helper.ets` (never `helper/.ets`).
fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    match path.file_name() {
        Some(name) => {
            let mut name = name.to_os_string();
            name.push(suffix);
            path.with_file_name(name)
        }
        None => path.to_path_buf(),
    }
}

/// Whether a relative specifier selects `target` in the post-rename path set,
/// following the shared resolver's own candidate ladder.
fn selected_file(world: &HashSet<PathBuf>, from_dir: &Path, specifier: &str) -> Option<PathBuf> {
    let base = normalize_lexically(&from_dir.join(specifier));
    let candidates = std::iter::once(base.clone())
        .chain(
            RELATIVE_SUFFIXES
                .iter()
                .map(|suffix| append_suffix(&base, suffix)),
        )
        .chain(INDEX_NAMES.iter().map(|index| base.join(index)));
    candidates
        .map(|candidate| path_key(&candidate))
        .find(|candidate| world.contains(candidate))
}

/// The text between a specifier literal's quotes, from the literal's own
/// span and the parsed specifier string. `None` when the two do not agree
/// (an escape sequence, or a range the parser recovered differently).
fn specifier_content(literal: TextRange, specifier: &str) -> Option<TextRange> {
    let length = u32::try_from(specifier.len()).ok()?;
    if u32::from(literal.len()) != length.checked_add(2)? {
        return None;
    }
    Some(TextRange::new(
        (u32::from(literal.start()) + 1).into(),
        (u32::from(literal.end()) - 1).into(),
    ))
}

fn path_parts(path: &Path) -> Option<Vec<&str>> {
    path.components()
        .map(|component| match component {
            Component::Normal(part) => part.to_str(),
            Component::RootDir => Some("/"),
            Component::CurDir => Some("."),
            Component::ParentDir => Some(".."),
            Component::Prefix(prefix) => prefix.as_os_str().to_str(),
        })
        .collect()
}

fn same_path(left: &Path, right: &Path) -> bool {
    path_key(left) == path_key(right)
}

/// One `FileRename` entry reduced to its two paths.
#[derive(Debug, Clone)]
struct RenamePair {
    old: PathBuf,
    new: PathBuf,
}

fn incomplete_project_message(snapshot: &AnalysisSnapshot) -> String {
    let completeness = snapshot.input_completeness();
    let mut cause = String::new();
    if completeness.truncated {
        cause.push_str(", the load was truncated");
    }
    if completeness.failures > 0 {
        cause.push_str(&format!(
            ", {} path(s) could not be read",
            completeness.failures
        ));
    }
    format!(
        "cannot update imports for the file rename: the project file table is incomplete ({} of \
         {} check targets loaded{cause}), so an importer outside it cannot be proven to be \
         included in the edit; retry after the project is preloaded",
        completeness.loaded, completeness.targets
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(paths: &[&str]) -> HashSet<PathBuf> {
        paths.iter().map(|path| path_key(Path::new(path))).collect()
    }

    #[test]
    fn relative_paths_spell_siblings_parents_and_directories() {
        assert_eq!(
            relative_to(
                Path::new("/p/src/pages"),
                Path::new("/p/src/common/Util.ets")
            ),
            Some("../common/Util.ets".to_string())
        );
        assert_eq!(
            relative_to(Path::new("/p/src"), Path::new("/p/src/util.ets")),
            Some("./util.ets".to_string())
        );
        assert_eq!(relative_specifier_parts(0, &["util.ets"]), "./util.ets");
        assert_eq!(
            relative_specifier_parts(2, &["common", "Util.ets"]),
            "../../common/Util.ets"
        );
        assert_eq!(relative_specifier_parts(0, &[]), ".");
        assert_eq!(relative_specifier_parts(1, &[]), "..");
        assert_eq!(
            relative_to(Path::new("/p/src"), Path::new("/q/util.ets")),
            Some("../../q/util.ets".to_string()),
            "cross-root arithmetic still yields a lexical relative path; the caller \
             checks the project containment before using it"
        );
    }

    #[test]
    fn the_old_spelling_follows_the_resolvers_three_forms() {
        let importer = Path::new("/p/src/pages/Index.ets");
        assert_eq!(
            old_spelling("./helpers", importer, Path::new("/p/src/pages/helpers.ets")),
            Some(Spelling::SuffixElided)
        );
        assert_eq!(
            old_spelling(
                "./helpers.ets",
                importer,
                Path::new("/p/src/pages/helpers.ets")
            ),
            Some(Spelling::Exact)
        );
        assert_eq!(
            old_spelling(
                "./helpers",
                importer,
                Path::new("/p/src/pages/helpers/index.ets")
            ),
            Some(Spelling::IndexElided)
        );
        assert_eq!(
            old_spelling(
                "./helpers/index",
                importer,
                Path::new("/p/src/pages/helpers/index.ets")
            ),
            Some(Spelling::SuffixElided)
        );
        assert_eq!(
            old_spelling(
                "../common/../common/Util",
                importer,
                Path::new("/p/src/common/Util.ets")
            ),
            Some(Spelling::SuffixElided)
        );
        assert_eq!(
            old_spelling(
                "./elsewhere",
                importer,
                Path::new("/p/src/pages/helpers.ets")
            ),
            None
        );
    }

    #[test]
    fn a_renamed_target_keeps_the_old_spelling_shape() {
        let world = set(&["/p/src/common/Core.ets", "/p/src/common/index.ets"]);
        assert_eq!(
            rewritten_specifier(
                "../common/Util",
                Path::new("/p/src/pages/Index.ets"),
                Path::new("/p/src/common/Util.ets"),
                Path::new("/p/src/pages"),
                Path::new("/p/src/common/Core.ets"),
                &world,
            ),
            Some("../common/Core".to_string())
        );
        assert_eq!(
            rewritten_specifier(
                "../common/Util.ets",
                Path::new("/p/src/pages/Index.ets"),
                Path::new("/p/src/common/Util.ets"),
                Path::new("/p/src/pages"),
                Path::new("/p/src/common/Core.ets"),
                &world,
            ),
            Some("../common/Core.ets".to_string())
        );
    }

    #[test]
    fn an_index_entry_keeps_directory_spelling_only_while_it_is_one() {
        let index_world = set(&["/p/src/common/tools/index.ets"]);
        assert_eq!(
            rewritten_specifier(
                "../common/Util",
                Path::new("/p/src/pages/Index.ets"),
                Path::new("/p/src/common/Util.ets"),
                Path::new("/p/src/pages"),
                Path::new("/p/src/common/tools/index.ets"),
                &index_world,
            ),
            Some("../common/tools/index".to_string()),
            "the suffix-elided spelling keeps naming the new entry's file name"
        );
        let world = set(&["/p/src/common/tools/index.ets"]);
        assert_eq!(
            rewritten_specifier(
                "../common",
                Path::new("/p/src/pages/Index.ets"),
                Path::new("/p/src/common/index.ets"),
                Path::new("/p/src/pages"),
                Path::new("/p/src/common/tools/index.ets"),
                &world,
            ),
            Some("../common/tools".to_string())
        );
        let world = set(&["/p/src/common/tools.ets"]);
        assert_eq!(
            rewritten_specifier(
                "../common",
                Path::new("/p/src/pages/Index.ets"),
                Path::new("/p/src/common/index.ets"),
                Path::new("/p/src/pages"),
                Path::new("/p/src/common/tools.ets"),
                &world,
            ),
            Some("../common/tools".to_string()),
            "an entry that lost its index name is spelled by its file name"
        );
    }

    #[test]
    fn a_shadowed_candidate_falls_back_to_the_fully_spelled_path() {
        let world = set(&["/p/src/common/Util.ts", "/p/src/common/Core.ts"]);
        assert_eq!(
            rewritten_specifier(
                "../common/Util",
                Path::new("/p/src/pages/Index.ets"),
                Path::new("/p/src/common/Util.ets"),
                Path::new("/p/src/pages"),
                Path::new("/p/src/common/Core.ts"),
                &world,
            ),
            Some("../common/Core".to_string()),
            "no sibling shadows Core"
        );
        let shadowed = set(&["/p/src/common/Core.ets", "/p/src/common/Core.ts"]);
        assert_eq!(
            rewritten_specifier(
                "../common/Util",
                Path::new("/p/src/pages/Index.ets"),
                Path::new("/p/src/common/Util.ets"),
                Path::new("/p/src/pages"),
                Path::new("/p/src/common/Core.ts"),
                &shadowed,
            ),
            Some("../common/Core.ts".to_string()),
            "Core.ets would shadow the suffix-elided Core that now names the new target"
        );
    }

    #[test]
    fn a_moved_importer_spells_every_relative_clause_from_its_new_directory() {
        let world = set(&["/p/src/common/Util.ets", "/p/src/common/index.ets"]);
        assert_eq!(
            rewritten_specifier(
                "../common/Util",
                Path::new("/p/src/pages/Index.ets"),
                Path::new("/p/src/common/Util.ets"),
                Path::new("/p/src/pages/deep"),
                Path::new("/p/src/common/Util.ets"),
                &world,
            ),
            Some("../../common/Util".to_string())
        );
        assert_eq!(
            rewritten_specifier(
                "../common",
                Path::new("/p/src/pages/Index.ets"),
                Path::new("/p/src/common/index.ets"),
                Path::new("/p/src/pages/deep"),
                Path::new("/p/src/common/index.ets"),
                &world,
            ),
            Some("../../common".to_string())
        );
    }

    #[test]
    fn a_specifier_whose_literal_disagrees_with_its_text_is_never_edited() {
        let literal = TextRange::new(10u32.into(), 18u32.into());
        assert_eq!(
            specifier_content(literal, "./util"),
            Some(TextRange::new(11u32.into(), 17u32.into()))
        );
        assert_eq!(specifier_content(literal, "./u\\u0074il"), None);
    }

    #[test]
    fn an_incomplete_project_table_refuses_instead_of_a_partial_edit() {
        use crate::analysis::host::AnalysisHost;
        use crate::project::SdkVersions;
        use crate::project::model::ProjectModel;
        use crate::resolution::sdk::SdkModel;

        let project = std::sync::Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/guard/project"),
            workspace_uri: "file:///guard/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "guard".to_string(),
        });
        let host = AnalysisHost::new(project, std::sync::Arc::new(SdkModel::empty()));
        let snapshot = host.snapshot();
        assert!(
            !snapshot.project_inputs_complete(),
            "a host that never preloaded is the incomplete table"
        );
        let params = RenameFilesParams {
            files: vec![lsp_types::FileRename {
                old_uri: "file:///guard/project/a.ets".to_string(),
                new_uri: "file:///guard/project/b.ets".to_string(),
            }],
        };
        let error = will_rename_files(&snapshot, &params).expect_err("the table is not proof");
        assert!(matches!(error, FileRenameError::IncompleteProject(_)));
        assert!(
            error.to_string().contains("incomplete"),
            "the refusal names the incomplete table: {error}"
        );
    }

    #[test]
    fn selected_file_follows_the_suffix_then_index_ladder() {
        let world = set(&["/p/src/util.ts", "/p/src/util/index.ets"]);
        assert_eq!(
            selected_file(&world, Path::new("/p/src"), "./util"),
            Some(path_key(Path::new("/p/src/util.ts")))
        );
        let world = set(&["/p/src/util/index.ets"]);
        assert_eq!(
            selected_file(&world, Path::new("/p/src"), "./util"),
            Some(path_key(Path::new("/p/src/util/index.ets")))
        );
    }
}
