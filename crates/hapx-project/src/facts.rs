//! Pure project facts both consumers derive from the parsed manifests.
//!
//! These are the rules the language server's `ProjectModel` would otherwise own alone
//! and that the CLI's project model must not restate: where a module's source
//! root is, what language it defaults to, and the deterministic module order a
//! stable model uses. Discovery (`arkts-lsp::project::discover`) supplies the
//! one observation the source-root rule needs — whether a directory exists —
//! through an injected predicate, so this module reads no files.

use std::path::{Path, PathBuf};

use crate::manifest::{BuildProfile, ModuleManifest, ModuleRef};

/// The language a module's source files default to.
///
/// This is the project-model fact, not the language service's file-kind type:
/// `arkts-lsp` maps it onto its own `text::LanguageKind` and keeps its
/// declaration-file variants for individual files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceLanguage {
    ArkTs,
    TypeScript,
}

/// Source root for a module, in priority order:
/// 1. `module.json5` `srcEntry` (`src/main/ets/...`, `src/main/ts/...`, or
///    DevEco's `./ets/...` form relative to `src/main`);
/// 2. an existing `src/main/ets`;
/// 3. an existing `src/main/ts`;
/// 4. `src/main/ets` (the caller issues a warning when it does not exist).
///
/// `is_dir` is the caller's observation of one path; the rule itself is pure.
pub fn resolve_source_root(
    module_root: &Path,
    manifest: Option<&ModuleManifest>,
    is_dir: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(src_entry) = manifest.and_then(|manifest| manifest.src_entry.as_deref()) {
        let entry = Path::new(src_entry);
        for language in ["ets", "ts"] {
            let from_src_main = Path::new("src/main").join(language);
            let from_src_main_rel = Path::new(".").join(language);
            if entry.starts_with(&from_src_main) || entry.starts_with(&from_src_main_rel) {
                return module_root.join("src/main").join(language);
            }
        }
    }
    let ets = module_root.join("src/main/ets");
    if is_dir(&ets) {
        return ets;
    }
    let ts = module_root.join("src/main/ts");
    if is_dir(&ts) {
        return ts;
    }
    module_root.join("src/main/ets")
}

/// Module language: `module.json5` `language` (`ets`/`ts`) wins; otherwise the
/// source root directory name; `ArkTs` is the final default.
pub fn resolve_language(manifest: Option<&ModuleManifest>, source_root: &Path) -> SourceLanguage {
    if let Some(kind) = manifest
        .and_then(|manifest| manifest.language.as_deref())
        .and_then(language_kind)
    {
        return kind;
    }
    let dir = source_root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("ets");
    language_kind(dir).unwrap_or(SourceLanguage::ArkTs)
}

fn language_kind(name: &str) -> Option<SourceLanguage> {
    match name {
        "ets" => Some(SourceLanguage::ArkTs),
        "ts" => Some(SourceLanguage::TypeScript),
        _ => None,
    }
}

/// `build-profile.json5` module entries in their stable model order: by module
/// name, keeping each entry's declaration index for diagnostics.
///
/// The strict parser rejects duplicate names, so this is a total order over a
/// valid profile; the index is what lets an error name `modules[i]`.
pub fn module_refs_in_name_order(profile: &BuildProfile) -> Vec<(usize, &ModuleRef)> {
    let mut modules: Vec<(usize, &ModuleRef)> = profile.modules.iter().enumerate().collect();
    modules.sort_by(|(_, left), (_, right)| left.name.cmp(&right.name));
    modules
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(src_entry: Option<&str>, language: Option<&str>) -> ModuleManifest {
        ModuleManifest {
            src_entry: src_entry.map(str::to_owned),
            language: language.map(str::to_owned),
            ..ModuleManifest::default()
        }
    }

    #[test]
    fn src_entry_selects_the_language_directory() {
        let root = Path::new("/p/entry");
        assert_eq!(
            resolve_source_root(
                root,
                Some(&manifest(Some("src/main/ts/Entry.ets"), None)),
                |_| false
            ),
            PathBuf::from("/p/entry/src/main/ts")
        );
        assert_eq!(
            resolve_source_root(root, Some(&manifest(Some("./ets/Entry.ets"), None)), |_| {
                false
            }),
            PathBuf::from("/p/entry/src/main/ets")
        );
    }

    #[test]
    fn an_observed_ets_root_wins_over_ts_and_the_default_is_ets() {
        let root = Path::new("/p/entry");
        assert_eq!(
            resolve_source_root(root, None, |path| {
                path == Path::new("/p/entry/src/main/ets")
            }),
            PathBuf::from("/p/entry/src/main/ets")
        );
        assert_eq!(
            resolve_source_root(root, None, |path| {
                path == Path::new("/p/entry/src/main/ts")
            }),
            PathBuf::from("/p/entry/src/main/ts")
        );
        assert_eq!(
            resolve_source_root(root, None, |_| false),
            PathBuf::from("/p/entry/src/main/ets")
        );
    }

    #[test]
    fn the_manifest_language_wins_then_the_source_root_name() {
        let root = Path::new("/p/entry/src/main/ts");
        assert_eq!(
            resolve_language(Some(&manifest(None, Some("ets"))), root),
            SourceLanguage::ArkTs
        );
        assert_eq!(
            resolve_language(Some(&manifest(None, Some("unknown"))), root),
            SourceLanguage::TypeScript
        );
        assert_eq!(
            resolve_language(None, Path::new("/p/entry/src/main/ets")),
            SourceLanguage::ArkTs
        );
        assert_eq!(
            resolve_language(None, Path::new("/p/entry/src")),
            SourceLanguage::ArkTs
        );
    }

    #[test]
    fn module_order_is_by_name_and_keeps_the_declaration_index() {
        let profile = BuildProfile {
            modules: vec![
                ModuleRef {
                    name: "phone".into(),
                    src_path: "./phone".into(),
                    targets: Vec::new(),
                    dependencies: Vec::new(),
                },
                ModuleRef {
                    name: "entry".into(),
                    src_path: "./entry".into(),
                    targets: Vec::new(),
                    dependencies: Vec::new(),
                },
            ],
            ..BuildProfile::default()
        };
        let ordered = module_refs_in_name_order(&profile);
        assert_eq!(ordered[0].0, 1);
        assert_eq!(ordered[0].1.name, "entry");
        assert_eq!(ordered[1].0, 0);
        assert_eq!(ordered[1].1.name, "phone");
    }
}
