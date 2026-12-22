//! Static ETS package identity and package scope.
//!
//! ArkTS static (`LanguageMode::EtsStatic`) adds a compilation-unit identity
//! that ArkTS 1.1 does not have: a module may declare `package a.b;`, and every
//! module of one package is one package-level scope:
//!
//! * a package module's top-level declarations are visible by bare name in
//!   every other module of the same package, **exported or not**;
//! * a folder import (`import { x } from './pkg'`) names the package its
//!   `.ets` modules declare, so `x` may be exported by any module of that
//!   folder. The folder is selected before the ordinary same-stem file ladder,
//!   and only its own validated direct `.ets` children are imported;
//! * package identity is scoped to one compilation unit. HAPX models that as
//!   the owning project module's source root, so two independent modules that
//!   both write `package app` never share a scope;
//! * a package folder must contain package modules of one package. A folder
//!   that mixes package headers, has a non-static `.ets` child, or has a `.ets`
//!   file with no header has no package answer here; the index fails closed
//!   rather than guessing one of the identities.
//!
//! The index is built lazily per [`crate::analysis::module_graph::ModuleGraph`]
//! from the snapshot's **published** file table, through the module graph's one
//! loaded module (the host's semantic memo), so a query performs no provider
//! read and no second lowering. Package scope is only consulted for a file
//! whose own [`ItemTree`] carries a package header, which is why the ordinary
//! ArkTS 1.1/TypeScript/JavaScript paths cannot observe any of it.
//!
//! Members are read from each file's lowered `DefMap`, not from its raw item
//! rows: a legal function-overload group or class/interface merge canonicalizes
//! to the binder's own group identity and stays one member. Only **distinct**
//! canonical identities (or a real `DefMap` conflict) in one package are
//! **ambiguous**. The binding layer refuses to pick one: definition answers
//! nothing, references answer nothing, and `prepareRename` answers `null`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::def_map::{DefMap, Space};
use crate::analysis::item_tree::{ItemTree, SymbolSpaces};
use crate::analysis::scope::{Scope, canonical_identity};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::base_db::path_key;
use crate::resolution::imports::INDEX_NAMES;
use crate::syntax::LanguageMode;
use crate::text::TextRange;

/// What one package-scope name lookup found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageMemberLookup {
    /// One declaration of the requested name and meaning space.
    Found {
        path: PathBuf,
        name_range: TextRange,
    },
    /// Two or more declarations occupy the requested space; this layer refuses
    /// to choose.
    Ambiguous,
    /// The package declares no such name in the requested space.
    NotFound,
}

/// One top-level declaration of one package module.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PackageItem {
    path: PathBuf,
    name: String,
    name_range: TextRange,
    spaces: SymbolSpaces,
}

/// The package identity key: one compilation unit (project module source root)
/// plus the written package name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PackageKey {
    module: Option<PathBuf>,
    name: String,
}

#[derive(Debug, Default)]
struct PackageGroup {
    files: Vec<PathBuf>,
    items: Vec<PackageItem>,
    /// Names whose declarations in this package had a real DefMap conflict,
    /// with the meaning spaces the conflict occupies.
    conflicts: BTreeMap<String, SymbolSpaces>,
}

/// The facts one package module's lowering contributes to the index.
///
/// The module graph already loads a file's `ItemTree`, `DefMap` and binder
/// scope through the host's semantic memo; passing them in keeps the package
/// index on that one lowering instead of lowering a file a second time.
pub struct PackageModuleFacts {
    tree: Arc<ItemTree>,
    def_map: Arc<DefMap>,
    scope: Arc<Scope>,
}

impl PackageModuleFacts {
    /// The facts of one loaded module.
    pub fn new(tree: Arc<ItemTree>, def_map: Arc<DefMap>, scope: Arc<Scope>) -> Self {
        PackageModuleFacts {
            tree,
            def_map,
            scope,
        }
    }
}

/// The static ETS package index of one snapshot.
#[derive(Debug, Default)]
pub struct StaticPackageIndex {
    groups: BTreeMap<PackageKey, PackageGroup>,
    /// Normalized path → package key.
    by_path: BTreeMap<PathBuf, PackageKey>,
    /// Every `.ets` file the table publishes, static or not. A folder import
    /// is only a package folder when **every** direct `.ets` child is a static
    /// package module of one package.
    ets_paths: BTreeSet<PathBuf>,
}

impl StaticPackageIndex {
    /// Build the index from the snapshot's published file table.
    pub fn build(
        snapshot: &AnalysisSnapshot,
        load: impl Fn(&Path) -> Option<PackageModuleFacts>,
    ) -> StaticPackageIndex {
        let mut index = StaticPackageIndex::default();
        for path in snapshot.known_paths() {
            if snapshot.cancelled() {
                break;
            }
            if !is_ets_source(snapshot, &path) {
                continue;
            }
            index.ets_paths.insert(path.clone());
            if !is_static_ets_source(snapshot, &path) {
                continue;
            }
            let Some(facts) = load(&path) else {
                continue;
            };
            let tree = &facts.tree;
            let Some(package) = tree.package.as_ref() else {
                continue;
            };
            let key = PackageKey {
                module: snapshot
                    .project
                    .module_for_file(&path)
                    .map(|module| path_key(&module.source_root)),
                name: package.name.clone(),
            };
            let group = index.groups.entry(key.clone()).or_default();
            if !group.files.contains(&path) {
                group.files.push(path.clone());
                group.files.sort();
            }
            for conflict in facts.def_map.conflicts() {
                let bits = match conflict.space {
                    Space::Value => SymbolSpaces::VALUE,
                    Space::Type => SymbolSpaces::TYPE,
                    Space::Namespace => SymbolSpaces::NAMESPACE,
                };
                let entry = group
                    .conflicts
                    .entry(conflict.name.clone())
                    .or_insert(SymbolSpaces::default());
                *entry = *entry | bits;
            }
            // One name may occupy several spaces. A legal merge (function
            // overloads, class + interface, class + namespace) canonicalizes
            // to one declaration identity through the binder's own group rule;
            // only **distinct** canonical identities in one package are a
            // real duplicate.
            let mut by_name: BTreeMap<&str, BTreeMap<(u32, u32), SymbolSpaces>> = BTreeMap::new();
            for item in &tree.items {
                let Some(name) = item.name.as_deref() else {
                    continue;
                };
                for space in [Space::Value, Space::Type, Space::Namespace] {
                    let Some(group_ids) = facts.def_map.lookup(space, name) else {
                        continue;
                    };
                    let Some(first) = group_ids.first().and_then(|id| tree.get(*id)) else {
                        continue;
                    };
                    let identity = canonical_identity(&facts.scope, first.name_range);
                    let bits = match space {
                        Space::Value => SymbolSpaces::VALUE,
                        Space::Type => SymbolSpaces::TYPE,
                        Space::Namespace => SymbolSpaces::NAMESPACE,
                    };
                    let entry = by_name
                        .entry(name)
                        .or_default()
                        .entry((u32::from(identity.start()), u32::from(identity.end())))
                        .or_default();
                    *entry = *entry | bits;
                }
            }
            for (name, identities) in by_name {
                for ((start, end), spaces) in identities {
                    group.items.push(PackageItem {
                        path: path.clone(),
                        name: name.to_string(),
                        name_range: TextRange::new(start.into(), end.into()),
                        spaces,
                    });
                }
            }
            index.by_path.insert(path_key(&path), key);
        }
        index
    }

    /// Look `name` up in the package of `path`, restricted to `spaces`.
    pub fn member(&self, path: &Path, name: &str, spaces: SymbolSpaces) -> PackageMemberLookup {
        let Some(key) = self.by_path.get(&path_key(path)) else {
            return PackageMemberLookup::NotFound;
        };
        let Some(group) = self.groups.get(key) else {
            return PackageMemberLookup::NotFound;
        };
        if group
            .conflicts
            .get(name)
            .is_some_and(|conflict| conflict.intersects(spaces))
        {
            return PackageMemberLookup::Ambiguous;
        }
        let mut found: Option<(PathBuf, TextRange)> = None;
        for item in &group.items {
            if item.name != name || !item.spaces.contains(spaces) {
                continue;
            }
            if let Some((path, name_range)) = &found {
                if *path != item.path || *name_range != item.name_range {
                    return PackageMemberLookup::Ambiguous;
                }
                continue;
            }
            found = Some((item.path.clone(), item.name_range));
        }
        match found {
            Some((path, name_range)) => PackageMemberLookup::Found { path, name_range },
            None => PackageMemberLookup::NotFound,
        }
    }

    /// Every module of the package `path` belongs to, including `path` itself.
    pub fn files_of(&self, path: &Path) -> Vec<PathBuf> {
        let Some(key) = self.by_path.get(&path_key(path)) else {
            return Vec::new();
        };
        self.groups
            .get(key)
            .map(|group| group.files.clone())
            .unwrap_or_default()
    }

    /// The modules a folder import of `dir` names.
    ///
    /// `module` is the importing file's project module (its source root), so a
    /// package of another module is never borrowed. `None` when the folder has
    /// no `.ets` file, has an index/barrel entry (the ordinary relative ladder
    /// already owns that shape), or any direct `.ets` child is not a static
    /// package module of the same package.
    pub fn folder_files(&self, dir: &Path, module: Option<&Path>) -> Option<Vec<PathBuf>> {
        let dir_key = path_key(dir);
        let children: Vec<&PathBuf> = self
            .ets_paths
            .iter()
            .filter(|path| path.parent().map(path_key).as_ref() == Some(&dir_key))
            .collect();
        let first = *children.first()?;
        if children.iter().any(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| INDEX_NAMES.contains(&name))
        }) {
            return None;
        }
        let first_key = self.by_path.get(&path_key(first))?;
        let expected_module = module.map(path_key);
        if first_key.module.as_deref() != expected_module.as_deref() {
            return None;
        }
        for child in &children {
            if self.by_path.get(&path_key(child)) != Some(first_key) {
                return None;
            }
        }
        Some(children.into_iter().cloned().collect())
    }
}

/// Whether `path` is an `.ets` source at all (static or not).
fn is_ets_source(snapshot: &AnalysisSnapshot, path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()) == Some("ets")
        && !snapshot.sdk.owns_declaration_path(path)
}

/// Whether `path` is an `.ets` source the explicit static grammar parses.
fn is_static_ets_source(snapshot: &AnalysisSnapshot, path: &Path) -> bool {
    is_ets_source(snapshot, path)
        && snapshot
            .parse_config_for_path(path)
            .is_some_and(|config| config.language_mode == LanguageMode::EtsStatic)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A direct `.ets` child the table did not accept as a static package
    /// module — a non-static/headerless/unpublished file — makes the folder
    /// fail closed instead of importing the children that did index.
    #[test]
    fn a_folder_child_outside_the_static_package_table_fails_closed() {
        let dir = PathBuf::from("lib");
        let mut index = StaticPackageIndex::default();
        index.ets_paths.insert(dir.join("a.ets"));
        assert!(index.folder_files(&dir, None).is_none());
    }
}
