//! Pure projection from project discovery into analysis source-root inputs.
//!
//! The project model deliberately keeps filesystem paths and manifest values,
//! while the analysis database consumes compact identities and parser config.
//! This module is the boundary between those two representations.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::base_db::{SourceRootConfig, SourceRootId, SourceRootRegistry};
use crate::project::SdkVersions;
use crate::project::model::ProjectModel;
use crate::text::LanguageKind;

#[derive(Clone, Debug, Eq, PartialEq)]
struct ProjectSourceRoot {
    id: SourceRootId,
    path: PathBuf,
    config: SourceRootConfig,
}

/// Deterministic source-root plan derived without filesystem access.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ProjectSourceRoots {
    roots: Vec<ProjectSourceRoot>,
}

impl ProjectSourceRoots {
    pub(crate) fn from_project(project: &ProjectModel) -> Self {
        // A source directory is one analysis root even if malformed project
        // metadata names it more than once. BTreeMap also makes collision
        // resolution independent of manifest/module traversal order.
        let mut configs = BTreeMap::new();
        for module in &project.modules {
            configs.insert(
                module.source_root.clone(),
                config_for_language(
                    module.language,
                    module.sdk.as_ref().unwrap_or(&project.sdk),
                    module_uses_static_ets(project, &module.name),
                ),
            );
        }

        let mut occupied = HashSet::new();
        let roots = configs
            .into_iter()
            .map(|(path, config)| {
                let key = stable_root_key(&project.root, &path);
                let mut raw = root_hash(&key);
                while !occupied.insert(raw) {
                    raw = raw.wrapping_add(1);
                }
                ProjectSourceRoot {
                    id: SourceRootId::from_raw(raw),
                    path,
                    config,
                }
            })
            .collect();
        Self { roots }
    }

    /// The registry carries both the resolved config and the root's directory,
    /// so a path that is not interned yet (a closed file the loader is about
    /// to read) resolves to the same root as an open document at that path.
    pub(crate) fn registry(&self) -> SourceRootRegistry {
        let mut registry = SourceRootRegistry::new();
        for root in &self.roots {
            registry.set_config(root.id, root.config);
            registry.set_root_path(root.id, root.path.clone());
        }
        registry
    }

    /// The plan's source-root directories, sorted and deduplicated: the seed
    /// set a project preload enumerates (roadmap R1).
    pub(crate) fn root_paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self.roots.iter().map(|root| root.path.clone()).collect();
        paths.sort();
        paths.dedup();
        paths
    }

    /// The deepest source root owns a file. Equal paths are deduplicated when
    /// the plan is built, so ownership does not depend on iterator tie rules.
    pub(crate) fn root_for_path(&self, file: &Path) -> Option<SourceRootId> {
        self.roots
            .iter()
            .filter(|root| file.starts_with(&root.path))
            .max_by_key(|root| root.path.components().count())
            .map(|root| root.id)
    }
}

fn config_for_language(
    language: LanguageKind,
    sdk: &SdkVersions,
    ets_static: bool,
) -> SourceRootConfig {
    let mut config = match language {
        LanguageKind::ArkTs | LanguageKind::DeclarationArkTs => {
            if ets_static {
                SourceRootConfig::ets_static()
            } else {
                SourceRootConfig::arkts()
            }
        }
        LanguageKind::TypeScript | LanguageKind::DeclarationTypeScript => {
            SourceRootConfig::typescript()
        }
        LanguageKind::JavaScript => SourceRootConfig::javascript(),
    };
    // compileSdkVersion describes the grammar/toolchain used to compile the
    // source. API level remains metadata only: feature flags are not inferred
    // from it until a verified ArkTS compatibility table exists.
    config.api_level = sdk.compile.as_deref().and_then(parse_api_level);
    config
}

/// Whether a module's `.ets` sources explicitly use the static ETS grammar.
///
/// The session's explicit CLI/initialize choice wins. Without one, the project
/// opts in through `products[].arkTSVersion: "1.2"`; the decision is
/// conservative per module and shared with every other project consumer.
fn module_uses_static_ets(project: &ProjectModel, module: &str) -> bool {
    match project.effective.language_mode_override {
        Some(crate::syntax::LanguageMode::EtsStatic) => return true,
        Some(crate::syntax::LanguageMode::ArkTs) => return false,
        Some(_) => return false,
        None => {}
    }
    let products = project.products.iter().filter_map(|product| {
        let facts = project.effective.products.get(&product.name)?;
        Some((product.modules.as_slice(), facts.ark_ts_version.as_deref()))
    });
    crate::project::manifest::module_opts_into_static_ets(products, module)
}

/// Accept only the documented HarmonyOS version spelling `x.y.z(API)` (or a
/// bare numeric API). Other vendor strings remain unresolved rather than
/// silently selecting the wrong grammar.
fn parse_api_level(value: &str) -> Option<u32> {
    crate::config_lang::schema::overlay::SdkApiLevel::parse(value).map(|level| level.0)
}

fn stable_root_key(project_root: &Path, source_root: &Path) -> String {
    source_root
        .strip_prefix(project_root)
        .unwrap_or(source_root)
        .to_string_lossy()
        .replace('\\', "/")
}

fn root_hash(key: &str) -> u32 {
    let mut digest = Sha256::new();
    digest.update(b"arkts-source-root-v1\0");
    digest.update(key.as_bytes());
    let bytes: [u8; 4] = digest.finalize()[..4]
        .try_into()
        .expect("SHA-256 prefix has four bytes");
    u32::from_le_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::project::model::ModuleModel;
    use crate::syntax::{LanguageMode, SyntaxFeatureSet};

    use super::*;

    fn module(name: &str, root: &str, language: LanguageKind) -> ModuleModel {
        ModuleModel {
            name: name.to_string(),
            root: PathBuf::from(root)
                .parent()
                .expect("module root")
                .to_path_buf(),
            source_root: PathBuf::from(root),
            language,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }
    }

    fn project(modules: Vec<ModuleModel>) -> ProjectModel {
        ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace"),
            workspace_uri: "file:///workspace".to_string(),
            modules,
            products: Vec::new(),
            sdk: SdkVersions {
                compile: Some("5.0.0(12)".to_string()),
                compatible: Some("4.1.0(11)".to_string()),
                target: Some("5.0.0(12)".to_string()),
            },
            issues: Vec::new(),
            config_digest: "test".to_string(),
        }
    }

    #[test]
    fn ids_are_stable_across_module_order_and_checkout_location() {
        let first = ProjectSourceRoots::from_project(&project(vec![
            module("b", "/workspace/b/src/main/ets", LanguageKind::ArkTs),
            module("a", "/workspace/a/src/main/ts", LanguageKind::TypeScript),
        ]));
        let mut moved = project(vec![
            module("a", "/other/a/src/main/ts", LanguageKind::TypeScript),
            module("b", "/other/b/src/main/ets", LanguageKind::ArkTs),
        ]);
        moved.root = PathBuf::from("/other");
        let second = ProjectSourceRoots::from_project(&moved);

        let first_a = first.root_for_path(Path::new("/workspace/a/src/main/ts/file.ts"));
        let second_a = second.root_for_path(Path::new("/other/a/src/main/ts/file.ts"));
        assert_eq!(first_a, second_a);
    }

    #[test]
    fn adding_an_unrelated_root_does_not_renumber_existing_roots() {
        let before = ProjectSourceRoots::from_project(&project(vec![module(
            "entry",
            "/workspace/entry/src/main/ets",
            LanguageKind::ArkTs,
        )]));
        let after = ProjectSourceRoots::from_project(&project(vec![
            module("added", "/workspace/aaa/src/main/ets", LanguageKind::ArkTs),
            module(
                "entry",
                "/workspace/entry/src/main/ets",
                LanguageKind::ArkTs,
            ),
        ]));

        let file = Path::new("/workspace/entry/src/main/ets/page.ets");
        assert_eq!(before.root_for_path(file), after.root_for_path(file));
    }

    #[test]
    fn deepest_root_wins_and_registry_contains_resolved_inputs() {
        let roots = ProjectSourceRoots::from_project(&project(vec![
            module("outer", "/workspace/src", LanguageKind::ArkTs),
            module(
                "inner",
                "/workspace/src/generated",
                LanguageKind::TypeScript,
            ),
        ]));
        let inner = roots
            .root_for_path(Path::new("/workspace/src/generated/model.ts"))
            .expect("inner root");
        let config = roots.registry().config(inner).expect("root config");
        assert_eq!(
            config,
            SourceRootConfig {
                api_level: Some(12),
                ..SourceRootConfig::typescript()
            }
        );
    }

    #[test]
    fn api_level_parser_is_strict_and_does_not_map_features() {
        assert_eq!(parse_api_level("12"), Some(12));
        assert_eq!(parse_api_level("5.0.0(12)"), Some(12));
        assert_eq!(parse_api_level("5.0.0 (12)"), Some(12));
        assert_eq!(parse_api_level("5.0.0"), None);
        assert_eq!(parse_api_level("latest"), None);

        let config = config_for_language(
            LanguageKind::ArkTs,
            &SdkVersions {
                compile: Some("5.0.0(12)".to_string()),
                ..SdkVersions::default()
            },
            false,
        );
        assert_eq!(config.api_level, Some(12));
        assert_eq!(
            config.syntax_features,
            SourceRootConfig::arkts().syntax_features
        );
    }

    #[test]
    fn a_matching_ark_ts_version_opts_a_module_into_static_ets() {
        let mut model = project(vec![
            module(
                "entry",
                "/workspace/entry/src/main/ets",
                LanguageKind::ArkTs,
            ),
            module(
                "plain",
                "/workspace/plain/src/main/ets",
                LanguageKind::ArkTs,
            ),
            module(
                "typed",
                "/workspace/typed/src/main/ts",
                LanguageKind::TypeScript,
            ),
        ]);
        model.products = vec![
            crate::project::model::ProductModel {
                name: "default".to_string(),
                modules: vec!["entry".to_string(), "typed".to_string()],
            },
            crate::project::model::ProductModel {
                name: "plain".to_string(),
                modules: vec!["plain".to_string()],
            },
        ];
        model.effective.products.insert(
            "default".to_string(),
            crate::project::model::ProductEffectiveContext {
                ark_ts_version: Some("1.2".to_string()),
                ..Default::default()
            },
        );
        model.effective.products.insert(
            "plain".to_string(),
            crate::project::model::ProductEffectiveContext {
                ark_ts_version: Some("1.1".to_string()),
                ..Default::default()
            },
        );

        let roots = ProjectSourceRoots::from_project(&model);
        let entry = roots
            .root_for_path(Path::new("/workspace/entry/src/main/ets/page.ets"))
            .expect("entry root");
        let config = roots.registry().config(entry).expect("entry config");
        assert_eq!(config.default_language_mode, LanguageMode::EtsStatic);
        assert_eq!(config.api_level, Some(12));
        assert_eq!(config.syntax_features, SyntaxFeatureSet::NONE);

        let plain = roots
            .root_for_path(Path::new("/workspace/plain/src/main/ets/page.ets"))
            .expect("plain root");
        let config = roots.registry().config(plain).expect("plain config");
        assert_eq!(config.default_language_mode, LanguageMode::ArkTs);
        assert_eq!(config.syntax_features, SyntaxFeatureSet::ARKTS_DEFAULT);

        let typed = roots
            .root_for_path(Path::new("/workspace/typed/src/main/ts/model.ts"))
            .expect("typed root");
        let config = roots.registry().config(typed).expect("typed config");
        assert_eq!(config.default_language_mode, LanguageMode::TypeScript);
        assert_eq!(config.syntax_features, SyntaxFeatureSet::NONE);
    }

    #[test]
    fn an_explicit_language_mode_override_wins_over_the_project_declaration() {
        let mut model = project(vec![module(
            "entry",
            "/workspace/entry/src/main/ets",
            LanguageKind::ArkTs,
        )]);
        model.products = vec![crate::project::model::ProductModel {
            name: "default".to_string(),
            modules: vec!["entry".to_string()],
        }];
        model.effective.products.insert(
            "default".to_string(),
            crate::project::model::ProductEffectiveContext {
                ark_ts_version: Some("1.2".to_string()),
                ..Default::default()
            },
        );

        let forced_arkts = ProjectSourceRoots::from_project(
            &model
                .clone()
                .with_language_mode_override(Some(LanguageMode::ArkTs)),
        );
        let entry = forced_arkts
            .root_for_path(Path::new("/workspace/entry/src/main/ets/page.ets"))
            .expect("entry root");
        assert_eq!(
            forced_arkts
                .registry()
                .config(entry)
                .expect("entry config")
                .default_language_mode,
            LanguageMode::ArkTs,
            "an explicit arkts selection overrides a static project opt-in"
        );

        let mut ordinary = model.clone();
        ordinary.effective.products.insert(
            "default".to_string(),
            crate::project::model::ProductEffectiveContext::default(),
        );
        let forced_static = ProjectSourceRoots::from_project(
            &ordinary.with_language_mode_override(Some(LanguageMode::EtsStatic)),
        );
        let entry = forced_static
            .root_for_path(Path::new("/workspace/entry/src/main/ets/page.ets"))
            .expect("entry root");
        assert_eq!(
            forced_static
                .registry()
                .config(entry)
                .expect("entry config")
                .default_language_mode,
            LanguageMode::EtsStatic,
            "an explicit ets-static selection overrides an ordinary project"
        );
    }
}
