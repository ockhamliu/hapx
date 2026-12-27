//! IO-free source-root configuration and file membership inputs.
//!
//! Project discovery is responsible for resolving manifests and compiler
//! options. It records the resulting values here so parser and semantic
//! queries can consume stable inputs without touching the filesystem.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::syntax::{LanguageMode, ParseConfig, SyntaxFeatureSet};
use crate::text::LanguageKind;

use super::{FileId, SourceRootId};

/// Syntax inputs shared by files in one source root.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SourceRootConfig {
    pub default_language_mode: LanguageMode,
    pub api_level: Option<u32>,
    pub syntax_features: SyntaxFeatureSet,
}

impl SourceRootConfig {
    pub const fn arkts() -> Self {
        Self {
            default_language_mode: LanguageMode::ArkTs,
            api_level: None,
            syntax_features: SyntaxFeatureSet::ARKTS_DEFAULT,
        }
    }

    /// A root whose `.ets` files opt in to the explicit static ETS grammar.
    ///
    /// Only an explicit project or CLI declaration produces this value; no
    /// path-derived configuration constructs it. `syntax_features` is the
    /// static capability set, which starts empty and is extended only by the
    /// static-mode syntax work.
    pub const fn ets_static() -> Self {
        Self {
            default_language_mode: LanguageMode::EtsStatic,
            api_level: None,
            syntax_features: SyntaxFeatureSet::NONE,
        }
    }

    pub const fn typescript() -> Self {
        Self {
            default_language_mode: LanguageMode::TypeScript,
            api_level: None,
            syntax_features: SyntaxFeatureSet::NONE,
        }
    }

    pub const fn javascript() -> Self {
        Self {
            default_language_mode: LanguageMode::JavaScript,
            api_level: None,
            syntax_features: SyntaxFeatureSet::NONE,
        }
    }
}

impl Default for SourceRootConfig {
    fn default() -> Self {
        Self::arkts()
    }
}

/// The parser inputs for a file of `language` owned by a source root.
///
/// This is the ONE derivation open and closed files share (roadmap R1): an
/// open document contributes the language the editor reported, a closed file
/// the language its path spells, and both take API level and ArkTS feature
/// capability from the same [`SourceRootConfig`]. The file's open/closed state
/// therefore cannot change how it parses while the root stays the same.
///
/// The root may also opt a `.ets` source in to static ETS. That opt-in is the
/// root's explicit `default_language_mode` value (never the path): an ArkTS
/// language kind owned by a static root parses as
/// [`ParseConfig::ets_static`], while TypeScript and JavaScript files in the
/// same root keep their own grammar and the ordinary ArkTS default is
/// unchanged.
pub fn parse_config_for(language: LanguageKind, root: Option<SourceRootConfig>) -> ParseConfig {
    let base = match language {
        LanguageKind::ArkTs | LanguageKind::DeclarationArkTs => {
            match root.map(|root| root.default_language_mode) {
                Some(LanguageMode::EtsStatic) => ParseConfig::ets_static(),
                _ => ParseConfig::arkts(),
            }
        }
        LanguageKind::TypeScript | LanguageKind::DeclarationTypeScript => ParseConfig::typescript(),
        LanguageKind::JavaScript => ParseConfig::javascript(),
    };
    let Some(root) = root else {
        return base;
    };
    let features = if matches!(
        base.language_mode,
        LanguageMode::ArkTs | LanguageMode::EtsStatic
    ) {
        root.syntax_features
    } else {
        SyntaxFeatureSet::NONE
    };
    ParseConfig {
        language_mode: base.language_mode,
        api_level: root.api_level,
        features,
    }
}

/// Point-in-time mapping of source roots and their member files.
///
/// Cloning the registry is intentionally cheap enough for analysis snapshots:
/// later project reloads mutate only the live copy.
#[derive(Clone, Debug, Default)]
pub struct SourceRootRegistry {
    configs: HashMap<SourceRootId, SourceRootConfig>,
    file_roots: HashMap<FileId, SourceRootId>,
    /// The root's directory, when the plan knows it. Recorded so a path can be
    /// assigned to its root before the file is interned (a closed file the
    /// loader has not seen yet resolves to the same root and config as an open
    /// document at that path).
    root_paths: BTreeMap<SourceRootId, PathBuf>,
}

impl SourceRootRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a source root or replace its resolved configuration.
    pub fn set_config(&mut self, root_id: SourceRootId, config: SourceRootConfig) {
        self.configs.insert(root_id, config);
    }

    pub fn config(&self, root_id: SourceRootId) -> Option<SourceRootConfig> {
        self.configs.get(&root_id).copied()
    }

    /// Record the directory a source root covers.
    pub fn set_root_path(&mut self, root_id: SourceRootId, path: impl Into<PathBuf>) {
        self.root_paths.insert(root_id, path.into());
    }

    pub fn root_path(&self, root_id: SourceRootId) -> Option<&Path> {
        self.root_paths.get(&root_id).map(PathBuf::as_path)
    }

    /// The deepest source root containing `file`, ties broken by path then id
    /// so the answer never depends on map iteration order. This is the rule
    /// the project plan applies to open documents; applying it to a path
    /// directly gives a closed file the root (and therefore the
    /// [`parse_config_for`] inputs) an open document at the same path gets.
    pub fn root_for_path(&self, file: &Path) -> Option<SourceRootId> {
        self.root_paths
            .iter()
            .filter(|(_, path)| file.starts_with(path))
            .max_by(|(a_id, a_path), (b_id, b_path)| {
                a_path
                    .components()
                    .count()
                    .cmp(&b_path.components().count())
                    .then_with(|| a_path.cmp(b_path))
                    .then_with(|| a_id.cmp(b_id))
            })
            .map(|(root_id, _)| *root_id)
    }

    /// Associate a file with a source root, returning its previous root.
    pub fn set_file_root(
        &mut self,
        file_id: FileId,
        root_id: SourceRootId,
    ) -> Option<SourceRootId> {
        self.file_roots.insert(file_id, root_id)
    }

    pub fn file_root(&self, file_id: FileId) -> Option<SourceRootId> {
        self.file_roots.get(&file_id).copied()
    }

    pub fn config_for_file(&self, file_id: FileId) -> Option<SourceRootConfig> {
        self.file_root(file_id).and_then(|root| self.config(root))
    }

    pub fn root_count(&self) -> usize {
        self.configs.len()
    }

    pub fn file_count(&self) -> usize {
        self.file_roots.len()
    }

    /// Stable identity of every parse input this registry contributes.
    ///
    /// The registry is rebuilt when a snapshot is captured, so allocation
    /// identity moves even when the same roots and assignments are republished.
    /// This digest names the semantic value instead.
    pub(crate) fn semantic_identity(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};

        let mut hash = Sha256::new();
        hash.update(b"arkts-source-root-registry-v1");

        let mut configs: Vec<_> = self.configs.iter().collect();
        configs.sort_by_key(|(root, _)| **root);
        hash.update((configs.len() as u64).to_le_bytes());
        for (root, config) in configs {
            hash.update(root.raw().to_le_bytes());
            hash.update(match config.default_language_mode {
                LanguageMode::ArkTs => [0],
                LanguageMode::TypeScript => [1],
                LanguageMode::JavaScript => [2],
                LanguageMode::EtsStatic => [3],
            });
            hash.update([u8::from(config.api_level.is_some())]);
            hash.update(config.api_level.unwrap_or(0).to_le_bytes());
            hash.update(config.syntax_features.bits().to_le_bytes());
        }

        hash.update((self.root_paths.len() as u64).to_le_bytes());
        for (root, path) in &self.root_paths {
            hash.update(root.raw().to_le_bytes());
            let path = path.as_os_str().as_encoded_bytes();
            hash.update((path.len() as u64).to_le_bytes());
            hash.update(path);
        }

        let mut files: Vec<_> = self.file_roots.iter().collect();
        files.sort_by_key(|(file, _)| **file);
        hash.update((files.len() as u64).to_le_bytes());
        for (file, root) in files {
            hash.update(file.raw().to_le_bytes());
            hash.update(root.raw().to_le_bytes());
        }
        hash.finalize().into()
    }
}

#[cfg(test)]
mod tests {
    use crate::syntax::SyntaxFeature;

    use super::*;

    #[test]
    fn associates_files_with_root_configuration() {
        let root = SourceRootId::from_raw(4);
        let file = FileId::from_raw(9);
        let config = SourceRootConfig {
            default_language_mode: LanguageMode::ArkTs,
            api_level: Some(12),
            syntax_features: SyntaxFeatureSet::ARKTS_DEFAULT.without(SyntaxFeature::ArkUiDsl),
        };
        let mut registry = SourceRootRegistry::new();

        registry.set_config(root, config);
        assert_eq!(registry.set_file_root(file, root), None);

        assert_eq!(registry.file_root(file), Some(root));
        assert_eq!(registry.config_for_file(file), Some(config));
        assert_eq!(registry.root_count(), 1);
        assert_eq!(registry.file_count(), 1);
    }

    #[test]
    fn configuration_and_membership_can_be_updated_independently() {
        let first_root = SourceRootId::from_raw(1);
        let second_root = SourceRootId::from_raw(2);
        let file = FileId::from_raw(3);
        let mut registry = SourceRootRegistry::new();
        registry.set_config(first_root, SourceRootConfig::typescript());
        registry.set_config(second_root, SourceRootConfig::javascript());
        registry.set_file_root(file, first_root);

        let updated = SourceRootConfig {
            api_level: Some(18),
            ..SourceRootConfig::typescript()
        };
        registry.set_config(first_root, updated);
        assert_eq!(registry.config_for_file(file), Some(updated));

        assert_eq!(registry.set_file_root(file, second_root), Some(first_root));
        assert_eq!(
            registry.config_for_file(file),
            Some(SourceRootConfig::javascript())
        );
        assert_eq!(registry.file_count(), 1);
    }

    #[test]
    fn clone_is_a_point_in_time_snapshot() {
        let root = SourceRootId::from_raw(7);
        let file = FileId::from_raw(11);
        let mut live = SourceRootRegistry::new();
        live.set_config(root, SourceRootConfig::arkts());
        live.set_file_root(file, root);
        let snapshot = live.clone();

        live.set_config(root, SourceRootConfig::typescript());
        live.set_file_root(file, SourceRootId::from_raw(8));

        assert_eq!(snapshot.file_root(file), Some(root));
        assert_eq!(
            snapshot.config_for_file(file),
            Some(SourceRootConfig::arkts())
        );
        assert_eq!(live.config_for_file(file), None);
    }

    #[test]
    fn semantic_identity_tracks_values_not_allocations_or_map_order() {
        let root = SourceRootId::from_raw(7);
        let file = FileId::from_raw(9);
        let mut first = SourceRootRegistry::new();
        first.set_config(root, SourceRootConfig::arkts());
        first.set_root_path(root, "/project/ets");
        first.set_file_root(file, root);

        let mut second = SourceRootRegistry::new();
        second.set_file_root(file, root);
        second.set_root_path(root, "/project/ets");
        second.set_config(root, SourceRootConfig::arkts());
        assert_eq!(first.semantic_identity(), second.semantic_identity());

        second.set_config(
            root,
            SourceRootConfig {
                api_level: Some(18),
                ..SourceRootConfig::arkts()
            },
        );
        assert_ne!(first.semantic_identity(), second.semantic_identity());
    }

    #[test]
    fn missing_root_configuration_is_not_implicitly_defaulted() {
        let file = FileId::from_raw(1);
        let root = SourceRootId::from_raw(5);
        let mut registry = SourceRootRegistry::new();
        registry.set_file_root(file, root);

        assert_eq!(registry.config(root), None);
        assert_eq!(registry.config_for_file(file), None);
    }

    #[test]
    fn root_for_path_assigns_the_deepest_root_deterministically() {
        let outer = SourceRootId::from_raw(1);
        let inner = SourceRootId::from_raw(2);
        let mut registry = SourceRootRegistry::new();
        registry.set_root_path(outer, "/workspace/src");
        registry.set_root_path(inner, "/workspace/src/generated");
        registry.set_config(outer, SourceRootConfig::arkts());
        registry.set_config(inner, SourceRootConfig::typescript());

        assert_eq!(
            registry.root_for_path(Path::new("/workspace/src/page.ets")),
            Some(outer)
        );
        assert_eq!(
            registry.root_for_path(Path::new("/workspace/src/generated/model.ts")),
            Some(inner)
        );
        assert_eq!(registry.root_for_path(Path::new("/elsewhere/a.ets")), None);
        assert_eq!(
            registry.root_path(inner),
            Some(Path::new("/workspace/src/generated"))
        );
    }

    #[test]
    fn a_closed_path_gets_the_same_config_as_an_open_file_in_its_root() {
        let root = SourceRootId::from_raw(9);
        let config = SourceRootConfig {
            api_level: Some(12),
            syntax_features: SourceRootConfig::arkts()
                .syntax_features
                .without(SyntaxFeature::ArkUiDsl),
            ..SourceRootConfig::arkts()
        };
        let mut registry = SourceRootRegistry::new();
        registry.set_root_path(root, "/workspace/entry/src/main/ets");
        registry.set_config(root, config);

        let path = Path::new("/workspace/entry/src/main/ets/page.ets");
        let assigned = registry.root_for_path(path).expect("root");
        let closed = parse_config_for(
            LanguageKind::from_path(path).expect("language"),
            registry.config(assigned),
        );
        // The open document derives its language from the editor; the root
        // supplies the rest, so both spellings agree.
        let open = parse_config_for(LanguageKind::ArkTs, registry.config(assigned));
        assert_eq!(closed, open);
        assert_eq!(closed.api_level, Some(12));
        assert!(!closed.supports(SyntaxFeature::ArkUiDsl));
    }

    #[test]
    fn parse_config_for_falls_back_to_language_defaults_without_a_root() {
        assert_eq!(
            parse_config_for(LanguageKind::TypeScript, None),
            ParseConfig::typescript()
        );
        assert_eq!(
            parse_config_for(LanguageKind::DeclarationArkTs, None),
            ParseConfig::arkts()
        );
        assert_eq!(
            parse_config_for(LanguageKind::JavaScript, None),
            ParseConfig::javascript()
        );
    }

    #[test]
    fn a_static_root_opts_only_its_ets_sources_into_the_static_grammar() {
        let root = SourceRootConfig {
            api_level: Some(20),
            ..SourceRootConfig::ets_static()
        };
        let expected = ParseConfig {
            language_mode: LanguageMode::EtsStatic,
            api_level: Some(20),
            features: SyntaxFeatureSet::NONE,
        };
        assert_eq!(
            parse_config_for(LanguageKind::ArkTs, Some(root)),
            expected,
            "an ArkTS source in a static root explicitly selects the static grammar"
        );
        assert_eq!(
            parse_config_for(LanguageKind::DeclarationArkTs, Some(root)),
            expected,
            "the `.d.ets` spelling shares its `.ets` root's explicit selection"
        );
        assert_eq!(
            parse_config_for(LanguageKind::TypeScript, Some(root)),
            ParseConfig {
                api_level: Some(20),
                ..ParseConfig::typescript()
            },
            "a TypeScript source in the same root keeps the TypeScript grammar"
        );
        assert_eq!(
            parse_config_for(LanguageKind::JavaScript, Some(root)),
            ParseConfig {
                api_level: Some(20),
                ..ParseConfig::javascript()
            }
        );
        assert_eq!(
            parse_config_for(LanguageKind::ArkTs, Some(SourceRootConfig::arkts())),
            ParseConfig::arkts(),
            "the default root remains ArkTS 1.1: static is never inferred from `.ets`"
        );
    }

    #[test]
    fn a_static_root_has_its_own_semantic_identity() {
        let root = SourceRootId::from_raw(3);
        let file = FileId::from_raw(8);
        let mut arkts = SourceRootRegistry::new();
        arkts.set_config(root, SourceRootConfig::arkts());
        arkts.set_root_path(root, "/workspace/entry/src/main/ets");
        arkts.set_file_root(file, root);

        let mut static_ets = SourceRootRegistry::new();
        static_ets.set_config(root, SourceRootConfig::ets_static());
        static_ets.set_root_path(root, "/workspace/entry/src/main/ets");
        static_ets.set_file_root(file, root);

        assert_ne!(
            arkts.semantic_identity(),
            static_ets.semantic_identity(),
            "the same text and path in two grammars are two parse identities"
        );
        static_ets.set_config(root, SourceRootConfig::arkts());
        assert_eq!(arkts.semantic_identity(), static_ets.semantic_identity());
    }
}
