//! Declared module/package dependency facts, resolved against **this** project.
//!
//! HarmonyOS declares an HSP dependency in two places: a `build-profile.json5`
//! module entry's `dependencies` names a project-relative `srcPath`, and the
//! module's own `src/main/module.json5` `dependencies` names a `moduleName`.
//! The parsers keep both as declared ([`crate::manifest`]); this module is the
//! one place that resolves either spelling against the project's own module
//! list. It is pure: the caller supplies the parsed manifests and the module
//! list, and reads no file here.
//!
//! The resolution is deliberately total: a declaration that names a module this
//! project does not have is still reported, with [`ModuleDependency::root`]
//! left `None`. A consumer must not read "no root" as "no dependency" — it is a
//! dependency the project cannot place, which is the difference between a
//! dependency that contributes no resources and one whose resources are
//! unknown.

use std::path::{Path, PathBuf};

use crate::manifest::{BuildProfile, ModuleDependencySpelling, ModuleManifest};
use crate::paths::module_root;

/// One module of the project, as the dependency resolver needs it: the identity
/// (`name`) and the directory a `srcPath` spelling names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleDirectory {
    pub name: String,
    pub root: PathBuf,
}

/// One declared HSP dependency of a module, resolved against **this** project.
///
/// [`Self::name`] is the scope identity the rest of the codebase keys on, so it
/// is the **resolved module's real name** whenever [`Self::root`] is `Some` —
/// even when the manifest spelled the edge as a `srcPath` whose last segment
/// disagrees with that name. When the declaration placed no module, `name` is
/// the spelling the manifest wrote, and `root` is `None`: an unplaced edge is
/// never silently attributed to a module that merely shares the spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleDependency {
    /// The dependency's identity as this project placed it: the resolved
    /// module's real name when the declaration resolved to one, and the name the
    /// manifest wrote when it did not.
    pub name: String,
    /// The declaration exactly as the manifest wrote it: the `srcPath`
    /// (`./features/phone`) or the `moduleName` (`phone`), before resolution.
    /// A consumer that reports a declaration must quote this, not the resolved
    /// name.
    pub spelling_text: String,
    /// The dependency's module directory, or `None` when the declaration names
    /// a module this project does not declare.
    pub root: Option<PathBuf>,
    /// Which manifest declared the edge. The order is the **priority order** a
    /// consumer reads: a `build-profile.json5` `srcPath` edge is this project's
    /// own statement about the project graph, a `module.json5` `moduleName`
    /// edge is the module's, so the project-wide spelling is read first.
    pub spelling: ModuleDependencySpelling,
}

/// The HSP modules `owner` declares a dependency on, resolved against the
/// project's module list.
///
/// `profile` is the parsed project `build-profile.json5` and `owner_manifest`
/// the parsed `src/main/module.json5` of `owner`; either may be absent when the
/// caller could not read it, which contributes nothing — exactly as a missing
/// manifest did before the extraction.
///
/// # Order
///
/// `(spelling, name)`, deduplicated by the resolved name: the project-wide
/// `srcPath` edges first, then the by-name edges, each group in name order, and
/// a declaration that placed a module keeping the entry over an unplaced
/// spelling of the same name. The order is a pure function of the manifests, so
/// two loads of the same project produce the same list regardless of how the
/// documents were written.
pub fn module_dependencies(
    root: &Path,
    modules: &[ModuleDirectory],
    owner: &ModuleDirectory,
    profile: Option<&BuildProfile>,
    owner_manifest: Option<&ModuleManifest>,
) -> Vec<ModuleDependency> {
    let mut declared: Vec<(ModuleDependencySpelling, String, Option<PathBuf>, String)> = Vec::new();

    if let Some(profile) = profile
        && let Some(entry) = profile
            .modules
            .iter()
            .find(|entry| entry.name == owner.name)
    {
        for dependency in &entry.dependencies {
            let Some(declared_name) = dependency.declared() else {
                continue;
            };
            let spelling = dependency
                .src_path
                .clone()
                .or_else(|| dependency.module_name.clone())
                .unwrap_or_else(|| declared_name.clone());
            // A `srcPath` names a project **directory**, while a resource
            // scope is keyed by the module's **name**, and the two are not
            // required to agree. Resolve the directory to the module that owns
            // it and adopt that module's real name; a directory no module owns
            // stays unplaced, keeping the manifest's own spelling so a report
            // can quote what was written.
            let placed = dependency
                .src_path
                .as_deref()
                .and_then(|src| module_root(root, src))
                .and_then(|root| modules.iter().find(|candidate| candidate.root == root));
            let name = placed.map_or(declared_name, |candidate| candidate.name.clone());
            let root = placed.map(|candidate| candidate.root.clone());
            declared.push((ModuleDependencySpelling::ProjectPath, name, root, spelling));
        }
    }

    if let Some(manifest) = owner_manifest {
        for dependency in &manifest.dependencies {
            let Some(declared_name) = dependency.declared() else {
                continue;
            };
            let spelling = dependency
                .module_name
                .clone()
                .or_else(|| dependency.src_path.clone())
                .unwrap_or_else(|| declared_name.clone());
            let root = modules
                .iter()
                .find(|candidate| candidate.name == declared_name)
                .map(|candidate| candidate.root.clone());
            declared.push((
                ModuleDependencySpelling::ModuleName,
                declared_name,
                root,
                spelling,
            ));
        }
    }

    declared.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let mut resolved: Vec<ModuleDependency> = Vec::with_capacity(declared.len());
    for (spelling, name, root, spelling_text) in declared {
        match resolved.iter_mut().find(|seen| seen.name == name) {
            // One name, one dependency. A declaration that placed a module wins
            // over one that did not: the unplaced spelling of a name stops
            // naming a module the moment another manifest names it for real, so
            // the resolved edge is never the one dropped.
            Some(seen) if seen.root.is_none() && root.is_some() => {
                seen.root = root;
                seen.spelling = spelling;
                seen.spelling_text = spelling_text;
            }
            Some(_) => {}
            None => resolved.push(ModuleDependency {
                name,
                root,
                spelling,
                spelling_text,
            }),
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{ModuleDependencyRef, ModuleRef};

    fn directory(name: &str, root: &str) -> ModuleDirectory {
        ModuleDirectory {
            name: name.into(),
            root: PathBuf::from(root),
        }
    }

    fn profile(dependencies: Vec<ModuleDependencyRef>) -> BuildProfile {
        BuildProfile {
            modules: vec![ModuleRef {
                name: "entry".into(),
                src_path: "./entry".into(),
                targets: Vec::new(),
                dependencies,
            }],
            ..BuildProfile::default()
        }
    }

    #[test]
    fn both_spellings_resolve_and_unplaced_edges_are_kept() {
        let modules = vec![
            directory("entry", "/p/entry"),
            directory("phone", "/p/features/phone"),
        ];
        let owner = directory("entry", "/p/entry");
        let profile = profile(vec![ModuleDependencyRef {
            src_path: Some("./features/phone".into()),
            module_name: None,
        }]);
        let manifest = ModuleManifest {
            name: "entry".into(),
            dependencies: vec![ModuleDependencyRef {
                src_path: None,
                module_name: Some("missing".into()),
            }],
            ..ModuleManifest::default()
        };

        let resolved = module_dependencies(
            Path::new("/p"),
            &modules,
            &owner,
            Some(&profile),
            Some(&manifest),
        );

        assert_eq!(
            resolved,
            vec![
                ModuleDependency {
                    name: "phone".into(),
                    spelling_text: "./features/phone".into(),
                    root: Some(PathBuf::from("/p/features/phone")),
                    spelling: ModuleDependencySpelling::ProjectPath,
                },
                ModuleDependency {
                    name: "missing".into(),
                    spelling_text: "missing".into(),
                    root: None,
                    spelling: ModuleDependencySpelling::ModuleName,
                },
            ]
        );
    }

    #[test]
    fn a_placed_declaration_wins_over_an_unplaced_one_of_the_same_name() {
        let modules = vec![directory("entry", "/p/entry")];
        let owner = directory("entry", "/p/entry");
        let manifest = ModuleManifest {
            dependencies: vec![ModuleDependencyRef {
                module_name: Some("phone".into()),
                ..ModuleDependencyRef::default()
            }],
            ..ModuleManifest::default()
        };
        let profile = profile(vec![ModuleDependencyRef {
            src_path: Some("./features/phone".into()),
            module_name: Some("phone".into()),
        }]);
        let modules = {
            let mut modules = modules;
            modules.push(directory("phone", "/p/features/phone"));
            modules
        };

        let resolved = module_dependencies(
            Path::new("/p"),
            &modules,
            &owner,
            Some(&profile),
            Some(&manifest),
        );

        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved[0].root.as_deref(),
            Some(Path::new("/p/features/phone"))
        );
        assert_eq!(resolved[0].spelling, ModuleDependencySpelling::ProjectPath);
    }

    #[test]
    fn an_escaping_src_path_stays_unplaced() {
        let modules = vec![directory("entry", "/p/entry")];
        let owner = directory("entry", "/p/entry");
        let profile = profile(vec![ModuleDependencyRef {
            src_path: Some("../outside".into()),
            module_name: None,
        }]);

        let resolved = module_dependencies(Path::new("/p"), &modules, &owner, Some(&profile), None);

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "outside");
        assert!(resolved[0].root.is_none());
    }
}
