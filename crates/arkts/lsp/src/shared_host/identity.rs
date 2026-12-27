//! The identity of one shared project context.
//!
//! A shared host serves several LSP connections. Two connections may name the
//! same project path and still mean different projects — a different SDK, a
//! different product/target/build mode, another dependency configuration — so a
//! path, a Git commit or a session-local revision is never the identity of a
//! reusable base view.
//!
//! [`ProjectContextIdentity`] is that identity. It is built from the facts the
//! native workspace host already resolves: the canonical project
//! root, the toolchain/SDK selection, the effective project manifest digest
//! (which folds product, target, build mode, module layout and source sets) and
//! the two loaded content generations — the SDK mapping and the dependency
//! plan. No local [`FileId`](crate::base_db::FileId), host revision or session
//! number takes part.

use std::path::{Path, PathBuf};

use crate::analysis::dependency_plan::DependencyPlan;
use crate::config::ServerConfig;
use crate::project::model::ProjectModel;
use crate::project::scope::canonical_identity;
use crate::resolution::sdk::SdkModel;
use crate::syntax::LanguageMode;

/// A stable, orderable spelling of an explicit grammar selection.
///
/// The identity types derive `Ord`/`Hash`; [`LanguageMode`] itself derives
/// neither ordering nor a stable representation, so the identities store this
/// rank. Only explicit overrides take part: project inference is already folded
/// into the manifest digest.
fn language_mode_rank(mode: Option<LanguageMode>) -> u8 {
    match mode {
        None => 0,
        Some(LanguageMode::ArkTs) => 1,
        Some(LanguageMode::EtsStatic) => 2,
        Some(LanguageMode::TypeScript) => 3,
        Some(LanguageMode::JavaScript) => 4,
    }
}

/// The explicit mode a base is loaded with: the project override wins, and a
/// scoped configuration's own choice fills the case before the override is
/// applied.
fn effective_language_mode(config: &ServerConfig, project: &ProjectModel) -> Option<LanguageMode> {
    project
        .effective
        .language_mode_override
        .or(config.language_mode())
}

fn language_mode_from_rank(rank: u8) -> Option<LanguageMode> {
    match rank {
        0 => None,
        1 => Some(LanguageMode::ArkTs),
        2 => Some(LanguageMode::EtsStatic),
        3 => Some(LanguageMode::TypeScript),
        4 => Some(LanguageMode::JavaScript),
        _ => None,
    }
}

/// Identity of one reusable project base view.
///
/// Two connections whose identities are equal share one base; any differing
/// field keeps their bases apart. The value is deliberately **not** derived
/// from a connection's workspace roots: two workspace roots that resolve the
/// same project produce the same identity, so an overlapping root cannot load
/// the project twice.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectContextIdentity {
    root: PathBuf,
    sdk_root: PathBuf,
    deveco_root: Option<PathBuf>,
    project_digest: String,
    sdk_generation: String,
    dependency_generation: String,
    /// Stable orderable rank of the explicit grammar selection. `None` is
    /// project inference; a forced mode is a different base even under the
    /// same manifest.
    language_mode: u8,
}

impl ProjectContextIdentity {
    /// The identity of the base view `config` resolves for `project`.
    ///
    /// `config` must already be scoped to the project root (the host's
    /// per-project toolchain selection), `sdk` the model loaded for it and
    /// `plan` the dependency plan its last load published.
    pub fn of(
        config: &ServerConfig,
        project: &ProjectModel,
        sdk: &SdkModel,
        plan: &DependencyPlan,
    ) -> ProjectContextIdentity {
        ProjectContextIdentity {
            root: canonical_identity(&project.root),
            sdk_root: canonical_identity(&config.sdk_root),
            deveco_root: config.deveco_root().map(canonical_identity),
            project_digest: project.config_digest.clone(),
            sdk_generation: sdk.identity().to_owned(),
            dependency_generation: plan.generation().as_str().to_owned(),
            language_mode: language_mode_rank(effective_language_mode(config, project)),
        }
    }

    /// The canonical project root this base serves.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The canonical SDK root the base was loaded against.
    pub fn sdk_root(&self) -> &Path {
        &self.sdk_root
    }

    /// The DevEco Studio root whose schemas the base was loaded with.
    pub fn deveco_root(&self) -> Option<&Path> {
        self.deveco_root.as_deref()
    }

    /// The project manifest digest (product/target/build mode/module/source-set
    /// facts).
    pub fn project_digest(&self) -> &str {
        &self.project_digest
    }

    /// The SDK mapping generation.
    pub fn sdk_generation(&self) -> &str {
        &self.sdk_generation
    }

    /// The dependency-plan configuration generation.
    pub fn dependency_generation(&self) -> &str {
        &self.dependency_generation
    }

    /// The explicit grammar selection this base was loaded with, if any.
    pub fn language_mode(&self) -> Option<LanguageMode> {
        language_mode_from_rank(self.language_mode)
    }

    /// The cheap pre-load key a host consults before it reads a project.
    ///
    /// Every field here is available from the scoped configuration and a
    /// manifest discovery; the two loaded generations are what a hit is
    /// validated against ([`ProjectContextIdentity`] itself), so the key is
    /// never mistaken for the identity.
    pub fn probe(&self) -> ProjectProbeKey {
        ProjectProbeKey {
            root: self.root.clone(),
            sdk_root: self.sdk_root.clone(),
            deveco_root: self.deveco_root.clone(),
            project_digest: self.project_digest.clone(),
            language_mode: self.language_mode,
        }
    }

    /// One-line stable summary for `arkts/workspaceStatus`.
    pub fn summary(&self) -> String {
        format!(
            "root={} | sdk-root={} | deveco-root={} | project={} | mode={} | sdk={} | dependencies={}",
            self.root.display(),
            self.sdk_root.display(),
            self.deveco_root
                .as_ref()
                .map(|root| root.display().to_string())
                .unwrap_or_else(|| "-".to_string()),
            self.project_digest,
            self.language_mode().map(LanguageMode::name).unwrap_or("-"),
            self.sdk_generation,
            self.dependency_generation,
        )
    }
}

/// The part of [`ProjectContextIdentity`] a host can know **before** it loads a
/// project: the two paths a configuration selects and the manifest digest.
///
/// A base registry consults this key first. A hit still hands out the identity's
/// loaded generations, and a later observation that moves either of them
/// replaces the base instead of pretending the old one is current.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectProbeKey {
    root: PathBuf,
    sdk_root: PathBuf,
    deveco_root: Option<PathBuf>,
    project_digest: String,
    language_mode: u8,
}

impl ProjectProbeKey {
    /// The key of `project` under `config`, without loading the SDK or the
    /// dependency plan.
    pub fn of(config: &ServerConfig, project: &ProjectModel) -> ProjectProbeKey {
        ProjectProbeKey {
            root: canonical_identity(&project.root),
            sdk_root: canonical_identity(&config.sdk_root),
            deveco_root: config.deveco_root().map(canonical_identity),
            project_digest: project.config_digest.clone(),
            language_mode: language_mode_rank(effective_language_mode(config, project)),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn project_digest(&self) -> &str {
        &self.project_digest
    }

    /// Whether `identity` is still the base this key was resolved to.
    pub fn matches(&self, identity: &ProjectContextIdentity) -> bool {
        *self == identity.probe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(root: &str) -> ProjectModel {
        ProjectModel {
            effective: Default::default(),
            root: PathBuf::from(root),
            workspace_uri: format!("file://{root}"),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: Default::default(),
            issues: Vec::new(),
            config_digest: "manifests-a".to_string(),
        }
    }

    fn context(
        root: &str,
        sdk_root: &str,
        deveco_root: Option<&str>,
        digest: &str,
        sdk_generation: &str,
        dependency_generation: &str,
    ) -> ProjectContextIdentity {
        ProjectContextIdentity {
            root: PathBuf::from(root),
            sdk_root: PathBuf::from(sdk_root),
            deveco_root: deveco_root.map(PathBuf::from),
            project_digest: digest.to_string(),
            sdk_generation: sdk_generation.to_string(),
            dependency_generation: dependency_generation.to_string(),
            language_mode: 0,
        }
    }

    fn base() -> ProjectContextIdentity {
        context("/w/a", "/sdk", None, "d1", "s", "p1")
    }

    #[test]
    fn a_different_root_is_a_different_context() {
        assert_ne!(
            base(),
            ProjectContextIdentity {
                root: PathBuf::from("/w/b"),
                ..base()
            }
        );
    }

    #[test]
    fn a_different_sdk_or_toolchain_is_a_different_context() {
        assert_ne!(
            base(),
            ProjectContextIdentity {
                sdk_root: PathBuf::from("/sdk-2"),
                ..base()
            }
        );
        assert_ne!(
            base(),
            ProjectContextIdentity {
                deveco_root: Some(PathBuf::from("/deveco")),
                ..base()
            }
        );
        assert_ne!(
            base(),
            ProjectContextIdentity {
                sdk_generation: "s2".to_string(),
                ..base()
            }
        );
    }

    #[test]
    fn a_different_product_target_or_dependency_configuration_is_a_different_context() {
        // Product/target/build mode/source sets are folded into the manifest
        // digest by the project model, so a different digest is a different
        // configuration.
        assert_ne!(
            base(),
            ProjectContextIdentity {
                project_digest: "d2".to_string(),
                ..base()
            }
        );
        assert_ne!(
            base(),
            ProjectContextIdentity {
                dependency_generation: "p2".to_string(),
                ..base()
            }
        );
    }

    #[test]
    fn an_explicit_language_mode_is_a_different_context_and_probe() {
        let static_identity = ProjectContextIdentity {
            language_mode: language_mode_rank(Some(LanguageMode::EtsStatic)),
            ..base()
        };
        assert_ne!(base(), static_identity);
        assert_ne!(base().probe(), static_identity.probe());
        assert_eq!(base().language_mode(), None);
        assert_eq!(
            static_identity.language_mode(),
            Some(LanguageMode::EtsStatic)
        );
        assert!(base().summary().contains("mode=-"));
        assert!(static_identity.summary().contains("mode=ets-static"));
    }

    #[test]
    fn the_identity_is_built_from_the_scoped_configuration_not_the_spelling() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).expect("project root");
        let sdk = temp.path().join("sdk");
        std::fs::create_dir_all(&sdk).expect("sdk root");
        let config = ServerConfig::new(root.clone(), sdk.clone(), temp.path().join("cache"))
            .with_project_environment_resolver(std::sync::Arc::new(FixedEnvironment {
                sdk_root: sdk.clone(),
            }));
        let scoped = config.for_project(&root).expect("scoped configuration");
        let model = project(root.to_str().expect("utf-8 path"));
        let identity = ProjectContextIdentity::of(
            &scoped,
            &model,
            &SdkModel::empty(),
            &DependencyPlan::default(),
        );
        assert_eq!(
            identity.root(),
            root.canonicalize().expect("canonical root")
        );
        assert_eq!(
            identity.sdk_root(),
            sdk.canonicalize().expect("canonical sdk")
        );
        assert_eq!(identity.deveco_root(), None);
        assert_eq!(identity.project_digest(), "manifests-a");
    }

    #[test]
    fn the_probe_key_selects_the_same_axes_without_loaded_generations() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).expect("project root");
        let sdk = temp.path().join("sdk");
        std::fs::create_dir_all(&sdk).expect("sdk root");
        let config = ServerConfig::new(root.clone(), sdk, temp.path().join("cache"));
        let model = project(root.to_str().expect("utf-8 path"));
        let probe = ProjectProbeKey::of(&config, &model);
        let identity = ProjectContextIdentity::of(
            &config,
            &model,
            &SdkModel::empty(),
            &DependencyPlan::default(),
        );
        assert!(probe.matches(&identity));
        assert_eq!(probe.project_digest(), "manifests-a");
        assert_eq!(probe.root(), root.canonicalize().expect("canonical root"));
    }

    #[derive(Debug)]
    struct FixedEnvironment {
        sdk_root: PathBuf,
    }

    impl crate::project::environment::ProjectEnvironmentResolver for FixedEnvironment {
        fn resolve(
            &self,
            _project_root: &Path,
        ) -> Result<crate::project::environment::ProjectEnvironment, String> {
            Ok(crate::project::environment::ProjectEnvironment {
                sdk_root: self.sdk_root.clone(),
                deveco_root: None,
                cache_root: std::env::temp_dir(),
            })
        }
    }
}
