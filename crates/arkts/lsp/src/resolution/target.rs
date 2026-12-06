//! Typed module targets: the resolution layer's answer to "what did this
//! specifier name?" (`docs/arkts-lsp-design.md`).
//!
//! Before this type, [`ImportResolution::Package`](crate::resolution::imports::ImportResolution)
//! carried a bare [`PathBuf`](std::path::PathBuf) that meant two different
//! things depending on which resolver produced it: the SDK model returned a
//! declaration **file**, while the `oh_modules` package index returned a
//! package **directory** whose entry still had to be read from a manifest or
//! a listing. The consumer could not tell them apart — the module graph asked
//! [`package_entry_in`](crate::resolution::imports::package_entry_in) for both,
//! which probes a declaration file as a directory and answers "not found",
//! so a resolved SDK import could not be navigated.
//!
//! [`ModuleTarget`] makes the kind part of the value:
//!
//! * [`File`](Self::File) is a target the resolver already established as a
//!   specific file (an SDK declaration, one entry of a relative candidate
//!   ladder);
//! * [`Directory`](Self::Directory) is a package directory whose entry is
//!   still to be resolved through the existing `oh-package.json5`/index
//!   ladder.
//!
//! Both the loader and the module graph resolve a target through the one
//! [`ModuleTarget::resolve_entry`] rule against an explicit
//! [`InputView`](crate::base_db::InputView), so no query layer has to guess a
//! target's kind with its own filesystem metadata probe.

use std::path::{Path, PathBuf};

use crate::base_db::InputView;

use super::imports::package_entry_in;

/// A resolved module target with its kind stated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModuleTarget {
    /// A specific file the resolver established exists (SDK declaration,
    /// relative candidate, already-resolved source entry).
    File(PathBuf),
    /// A package directory whose entry file still has to be resolved through
    /// its `oh-package.json5` `main` or its index ladder.
    Directory(PathBuf),
}

impl ModuleTarget {
    /// The path the target names: the file itself, or the package directory.
    pub fn path(&self) -> &Path {
        match self {
            ModuleTarget::File(path) | ModuleTarget::Directory(path) => path,
        }
    }

    /// The target as a file path, when it is one.
    pub fn as_file(&self) -> Option<&Path> {
        match self {
            ModuleTarget::File(path) => Some(path),
            ModuleTarget::Directory(_) => None,
        }
    }

    /// The target as a package directory, when it is one.
    pub fn as_directory(&self) -> Option<&Path> {
        match self {
            ModuleTarget::Directory(path) => Some(path),
            ModuleTarget::File(_) => None,
        }
    }

    /// The entry file of this target through `view`.
    ///
    /// This is **the** loader/query rule for a typed target: a
    /// [`File`](Self::File) answers itself (resolution already established
    /// it), while a [`Directory`](Self::Directory) goes through the shared
    /// package-entry ladder
    /// ([`package_entry_in`](crate::resolution::imports::package_entry_in)).
    /// Both routes read only through `view`, so frozen inputs answer a query
    /// without a provider read and the loader's budgeted view accounts for
    /// every probe.
    pub fn resolve_entry(&self, view: &dyn InputView) -> Option<PathBuf> {
        match self {
            ModuleTarget::File(path) => Some(path.clone()),
            ModuleTarget::Directory(dir) => package_entry_in(view, dir),
        }
    }

    /// Whether the target is a known file (no directory probe is needed).
    pub fn is_file(&self) -> bool {
        matches!(self, ModuleTarget::File(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_db::MemLoaderIo;

    #[test]
    fn a_file_target_answers_itself_and_never_probes_a_directory() {
        let io = MemLoaderIo::new();
        io.add_file("/sdk/ets/api/@ohos.example.d.ts", "");
        let view = crate::base_db::SeamView::new(&io);
        let target = ModuleTarget::File(PathBuf::from("/sdk/ets/api/@ohos.example.d.ts"));
        assert_eq!(
            target.resolve_entry(&view),
            Some(PathBuf::from("/sdk/ets/api/@ohos.example.d.ts"))
        );
        assert!(target.is_file());
        assert_eq!(target.as_directory(), None);
        assert!(
            io.dir_reads().is_empty(),
            "a file target must not probe a listing: {:?}",
            io.dir_reads()
        );
    }

    #[test]
    fn a_directory_target_resolves_its_entry_through_the_package_ladder() {
        let io = MemLoaderIo::new();
        io.add_file(
            "/p/oh_modules/lib/oh-package.json5",
            "{ main: './src/main.ets' }",
        )
        .add_file("/p/oh_modules/lib/src/main.ets", "");
        let view = crate::base_db::SeamView::new(&io);
        let target = ModuleTarget::Directory(PathBuf::from("/p/oh_modules/lib"));
        assert_eq!(
            target.resolve_entry(&view),
            Some(PathBuf::from("/p/oh_modules/lib/src/main.ets"))
        );
        assert!(!target.is_file());
        assert_eq!(target.as_file(), None);
        assert_eq!(target.path(), Path::new("/p/oh_modules/lib"));
    }
}
