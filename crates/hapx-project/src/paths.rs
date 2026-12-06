//! Pure path arithmetic shared by the CLI and the language server.
//!
//! Nothing here touches the filesystem: [`normalize_lexically`] removes `.`
//! and `..` textually, [`module_root`] confines a manifest `srcPath` to the
//! project root, and [`relative`] renders a stable root-relative display path.
//! The one filesystem-resolving operation in either consumer — the project
//! walk and its symlink identity — stays in `arkts-lsp::project::discover`.

use std::path::{Component, Path, PathBuf};

/// Remove `.` and `..` components textually: no filesystem access, so the same
/// inputs always produce the same target. A `..` above the root is kept, which
/// makes a project-escape check work for absolute paths.
///
/// This is the workspace's one lexical normalization, so a path spelled by a
/// manifest (`srcPath`) and a specifier spelled by an import are confined
/// against a root by the same rule and agree on what "inside" means. The check
/// it feeds is **lexical**: symlinks are not resolved, so a path that stays
/// inside its root as written may still name something outside it.
///
/// The language server re-exports this at its existing seam; it remains the
/// single implementation rather than a copy per consumer.
pub fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                // `/..` is `/`; `C:\..` is `C:\`.
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::ParentDir) | None => out.push(Component::ParentDir.as_os_str()),
                Some(Component::CurDir) => {}
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The module directory a manifest-declared `srcPath` names, or `None` when the
/// spelling leaves the project root.
///
/// A `srcPath` is project input like any other, so it is confined the way a
/// relative import is: the joined path is normalized lexically (no filesystem
/// access, so one manifest always yields one module root) and must stay below
/// the project root. That rejects `..` escapes and absolute prefixes —
/// `root.join` would otherwise *replace* the root with an absolute `srcPath`,
/// and every downstream consumer would answer about a tree outside the project.
///
/// The check is lexical, not physical: a `srcPath` that stays inside the root as
/// written may still name something outside it through a symlink. Resolving that
/// would need a filesystem identity for every module root, which discovery
/// deliberately does not take (it reads only the manifests).
pub fn module_root(root: &Path, src_path: &str) -> Option<PathBuf> {
    let root = normalize_lexically(root);
    let joined = normalize_lexically(&root.join(src_path));
    joined.starts_with(&root).then_some(joined)
}

/// Root-relative display path with forward slashes (deterministic). Falls back
/// to the full path when `path` is not below `root`.
pub fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_normalization_removes_dot_segments_and_keeps_escapes() {
        assert_eq!(
            normalize_lexically(Path::new("/p/a/./b/../c")),
            PathBuf::from("/p/a/c")
        );
        assert_eq!(
            normalize_lexically(Path::new("/p/../outside")),
            PathBuf::from("/outside")
        );
        assert_eq!(
            normalize_lexically(Path::new("a/../../b")),
            PathBuf::from("../b")
        );
    }

    #[test]
    fn a_src_path_is_confined_lexically() {
        let root = Path::new("/p/project");
        assert_eq!(
            module_root(root, "./entry"),
            Some(PathBuf::from("/p/project/entry"))
        );
        assert_eq!(
            module_root(root, "libs/foo"),
            Some(PathBuf::from("/p/project/libs/foo"))
        );
        assert_eq!(module_root(root, "../outside"), None);
        assert_eq!(module_root(root, "/etc"), None);
        assert_eq!(
            module_root(root, "entry/.."),
            Some(PathBuf::from("/p/project"))
        );
    }

    #[test]
    fn relative_paths_are_stable_and_slash_separated() {
        assert_eq!(
            relative(Path::new("/p/project"), Path::new("/p/project/entry/src")),
            "entry/src"
        );
        assert_eq!(
            relative(Path::new("/p/project"), Path::new("/elsewhere/file")),
            "/elsewhere/file"
        );
    }
}
