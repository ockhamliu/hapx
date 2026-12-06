//! The engineering selection every project command shares.
//!
//! One command-line shape, one precedence rule, one validation pass and one
//! effective value: the flags are declared once ([`SelectionArgs`]) and turned
//! into an immutable, validated [`ProjectSelection`] once, before any external
//! tool runs, so no command can drift on the first default somebody changed.
//!
//! # Precedence
//!
//! Each dimension resolves independently: an explicit CLI value wins, then the
//! selection `build`, `run` and `install` read from DevEco Studio when
//! `--use-ide` is set ([`crate::project::ide_selection`]), then the existing
//! project default/inference rule. Explicit modules replace the IDE module set;
//! they never merge with it. The IDE files are read lazily, only for the
//! dimensions no CLI flag supplied, so a fully explicit command never touches
//! them.
//!
//! The rules themselves are not restated here:
//!
//! * product, build-mode and target names come from the CLI's lenient
//!   projection of `build-profile.json5` ([`crate::project::ProjectFacts`]),
//! * which product builds a target is
//!   [`hapx_project::target_selection::target_selected`]'s decision, applied
//!   to the merged `applyToProducts` binding of each target,
//! * module-spec and working-directory inference stay
//!   [`Project::modules_from`]/[`Project::module_specs`], so `hapx sync` from a
//!   module subdirectory selects what `hapx build` selects from there.
//!
//! # Scope
//!
//! A selection names what the caller wants prepared and built. It does **not**
//! narrow the official tools' project-wide steps: `ohpm install --all` installs
//! the whole project and Hvigor's `--sync` synchronizes the project
//! configuration. Keeping those two scopes separate is deliberate; a
//! selection can never make hapx claim that only the chosen modules were
//! installed or synchronized.
//!
//! The **implicit** selection (no `--modules`) is the selected product's
//! effective module set: a module whose every declared target binds another
//! product is not passed to Hvigor for this product, because Hvigor rejects the
//! whole build for a module the product never compiles. An
//! explicit bare module the product does not build is rejected before any
//! external process starts, and a module with no declared targets is left to
//! Hvigor.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use anyhow::{Result, bail};
use clap::Args;
use clap_complete::{ArgValueCompleter, CompletionCandidate};

use crate::{
    completion::complete,
    project::{
        Project,
        ide_selection::{self, IdeNeeds, IdeSelection},
    },
};

/// The product a target without `applyToProducts` is built for.
///
/// Re-exported from the one rule module so the CLI default and hvigor's rule
/// cannot disagree.
pub(crate) const DEFAULT_PRODUCT: &str = hapx_project::target_selection::DEFAULT_PRODUCT;

/// The build mode hvigor assumes when the caller names none.
pub(crate) const DEFAULT_BUILD_MODE: &str = "debug";

pub(crate) fn complete_modules(current: &OsStr) -> Vec<CompletionCandidate> {
    complete(current, crate::project::completion_modules())
}

pub(crate) fn complete_products(current: &OsStr) -> Vec<CompletionCandidate> {
    complete(current, crate::project::completion_products())
}

pub(crate) fn complete_build_modes(current: &OsStr) -> Vec<CompletionCandidate> {
    complete(current, crate::project::completion_build_modes())
}

/// The product/modules/build-mode flags every preparing command accepts.
///
/// `build`, `sync`, `check`, `install` and `run` flatten this same struct, so
/// the defaults, the completion candidates, the accepted spellings and the
/// validation model are one definition rather than five that have to be kept in
/// step. Registry is deliberately **not** here: it belongs to dependency
/// preparation ([`crate::prepare::DependencyArgs`]), so a pure engineering
/// selection never carries a package-source override.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectionArgs {
    /// Product defined in build-profile.json5 (default: default)
    #[arg(
        long,
        add = ArgValueCompleter::new(complete_products),
        help_heading = "Engineering selection"
    )]
    pub product: Option<String>,

    /// Modules to select, as module or module@target
    ///
    /// Accepts repeated `--modules` flags and comma-separated lists. What the
    /// selection applies to is command-specific; each command's long help
    /// states its own inference and scope. It never narrows ohpm's project-wide
    /// installation or Hvigor's project-wide configuration synchronization.
    #[arg(
        long,
        num_args = 1..,
        add = ArgValueCompleter::new(complete_modules),
        help_heading = "Engineering selection"
    )]
    pub modules: Vec<String>,

    /// Build mode defined in build-profile.json5 (default: debug)
    #[arg(
        long,
        add = ArgValueCompleter::new(complete_build_modes),
        help_heading = "Engineering selection"
    )]
    pub build_mode: Option<String>,
}

/// One selected module and, when the caller named one, one target of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModuleSelection {
    pub name: String,
    pub target: Option<String>,
}

impl ModuleSelection {
    /// The spelling hvigor's `-p module=` and the user both use.
    pub(crate) fn spec(&self) -> String {
        match &self.target {
            Some(target) => format!("{}@{target}", self.name),
            None => self.name.clone(),
        }
    }
}

/// Where one effective dimension came from, for `--verbose`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionSource {
    CommandLine,
    Ide,
    Default,
    Inferred,
}

impl SelectionSource {
    fn label(self) -> &'static str {
        match self {
            Self::CommandLine => "command line",
            Self::Ide => "DevEco Studio selection",
            Self::Default => "project default",
            Self::Inferred => "inferred",
        }
    }
}

/// The immutable, validated engineering selection of one invocation.
///
/// Built once, before any external process starts; preparation and assembly
/// consume it read-only. Every requested product, build mode, module and target
/// was validated against the project's own manifests here, so a rejected input
/// fails before the first side effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectSelection {
    pub root: PathBuf,
    pub product: String,
    pub build_mode: String,
    pub modules: Vec<ModuleSelection>,
    pub product_source: SelectionSource,
    pub build_mode_source: SelectionSource,
    pub modules_source: SelectionSource,
    /// The one IDE snapshot this invocation consumed, if any.
    pub ide: Option<IdeSelection>,
}

impl ProjectSelection {
    /// Resolve without consulting DevEco Studio (`sync`, `check` and callers
    /// that already hold the effective values).
    pub(crate) fn resolve(project: &Project, args: &SelectionArgs, from: &Path) -> Result<Self> {
        Self::resolve_with_ide(project, args, from, false)
    }

    /// Validate a request against the project and resolve the effective modules.
    ///
    /// Each dimension follows the precedence documented on this module. When
    /// `use_ide` is set, only dimensions no CLI flag supplied are read from the
    /// IDE, so a fully explicit command performs no IDE read.
    ///
    /// Module inference is [`Project::modules_from`]'s rule (an explicit
    /// `--modules` value wins, a working directory inside a module selects it,
    /// and the project root selects every module), and spec validation is
    /// [`Project::module_specs`]'s. On top of that this rejects a product the
    /// profile does not declare, a build mode the profile does not accept, and
    /// an explicit `module@target` the selected product does not build.
    pub(crate) fn resolve_with_ide(
        project: &Project,
        args: &SelectionArgs,
        from: &Path,
        use_ide: bool,
    ) -> Result<Self> {
        let needs = IdeNeeds {
            product: args.product.is_none(),
            build_mode: args.build_mode.is_none(),
            modules: args.modules.is_empty(),
        };
        let ide = if use_ide && needs.any() {
            let module_names = project
                .modules
                .iter()
                .map(|module| module.name.clone())
                .collect::<Vec<_>>();
            Some(ide_selection::discover(
                &project.root,
                &module_names,
                needs,
            )?)
        } else {
            None
        };

        let (product, product_source) = match &args.product {
            Some(product) => (product.clone(), SelectionSource::CommandLine),
            None => match ide
                .as_ref()
                .and_then(|ide| ide.project.as_ref()?.product.clone())
            {
                Some(product) => (product, SelectionSource::Ide),
                None => (DEFAULT_PRODUCT.to_owned(), SelectionSource::Default),
            },
        };
        let (build_mode, build_mode_source) = match &args.build_mode {
            Some(build_mode) => (build_mode.clone(), SelectionSource::CommandLine),
            None => match ide
                .as_ref()
                .and_then(|ide| ide.project.as_ref()?.build_mode.clone())
            {
                Some(build_mode) => (build_mode, SelectionSource::Ide),
                None => (DEFAULT_BUILD_MODE.to_owned(), SelectionSource::Default),
            },
        };

        let (requested, modules_source) = if !args.modules.is_empty() {
            (args.modules.clone(), SelectionSource::CommandLine)
        } else if let Some(modules) = ide.as_ref().and_then(|ide| ide.modules.as_ref()) {
            (
                modules
                    .modules
                    .iter()
                    .map(|module| format!("{}@{}", module.name, module.target))
                    .collect(),
                SelectionSource::Ide,
            )
        } else {
            (project.modules_from(&[], from), SelectionSource::Inferred)
        };

        let facts = project.facts()?;
        validate_product(&facts.products, &product)?;
        validate_build_mode(&facts.build_modes, &build_mode, build_mode_source)?;
        let specs = project.module_specs(&requested)?;
        let strict = modules_source == SelectionSource::CommandLine;
        let mut modules = Vec::with_capacity(specs.len());
        for spec in &specs {
            let (name, target) = match spec.split_once('@') {
                Some((name, target)) => (name, Some(target)),
                None => (spec.as_str(), None),
            };
            let applies = match target {
                Some(target) => target_applies_to_product(&facts.targets, name, target, &product),
                None => module_builds_product(&facts.targets, name, &product),
            };
            if !applies {
                if strict {
                    // An explicit module or module@target is a user request;
                    // silently dropping it would build something else.
                    if let Some(target) = target {
                        validate_target_product(&facts.targets, name, target, &product)?;
                    }
                    bail!(
                        "module '{name}' has no target that applies to product '{product}'; select an explicit module@target or a product that builds it"
                    );
                }
                // Both the implicit project selection and the IDE's complete
                // module set are product-scoped: a module the product does not
                // build is not passed to Hvigor.
                continue;
            }
            modules.push(ModuleSelection {
                name: name.to_owned(),
                target: target.map(str::to_owned),
            });
        }

        Ok(Self {
            root: project.root.clone(),
            product,
            build_mode,
            modules,
            product_source,
            build_mode_source,
            modules_source,
            ide,
        })
    }

    /// The same effective product/build mode narrowed to `specs`, revalidated
    /// against the project.
    ///
    /// `run` and `install` use this after resolving the ability or deployable
    /// modules, so preparation, assembly, artifact lookup and deployment all
    /// consume one selection instead of re-reading the IDE or re-defaulting
    /// the product.
    pub(crate) fn narrowed(
        &self,
        project: &Project,
        specs: &[String],
        from: &Path,
    ) -> Result<Self> {
        let build_mode = match self.build_mode_source {
            // The resolver's fallback is not a user request: re-resolving with
            // it as an explicit flag would demand a declaration a project
            // without `buildModeSet` never made.
            SelectionSource::Default => None,
            _ => Some(self.build_mode.clone()),
        };
        let mut narrowed = Self::resolve(
            project,
            &SelectionArgs {
                product: Some(self.product.clone()),
                modules: specs.to_vec(),
                build_mode,
            },
            from,
        )?;
        narrowed.product_source = self.product_source;
        narrowed.build_mode_source = self.build_mode_source;
        narrowed.modules_source = self.modules_source;
        narrowed.ide = self.ide.clone();
        Ok(narrowed)
    }

    /// The modules the analysis checks: the selected modules plus their
    /// declared local dependency closure.
    ///
    /// The selection itself is this type's; the closure rule is
    /// [`Project::dependency_closure`], so `check` and the preparing commands
    /// cannot drift on which modules participate. Sorted by name for a stable
    /// coverage field.
    pub(crate) fn analysis_closure(&self, project: &Project) -> crate::project::DependencyClosure {
        let selected: Vec<String> = self
            .modules
            .iter()
            .map(|module| module.name.clone())
            .collect();
        project.dependency_closure(&selected)
    }

    /// The selected module specs in declaration order, as `module` or
    /// `module@target`.
    pub(crate) fn specs(&self) -> Vec<String> {
        self.modules.iter().map(ModuleSelection::spec).collect()
    }

    /// The `--verbose` account of the effective selection and each dimension's
    /// source. The selected values are also in the command's normal output
    /// contract; the source lines only explain where they came from.
    pub(crate) fn describe(&self) -> Vec<String> {
        let specs = self.specs();
        let mut lines = vec![
            format!("project {}", self.root.display()),
            format!("product {}", self.product),
            format!("build mode {}", self.build_mode),
            format!(
                "modules {}",
                if specs.is_empty() {
                    "(none)".to_owned()
                } else {
                    specs.join(", ")
                }
            ),
            format!("source product {}", self.product_source.label()),
            format!("source build mode {}", self.build_mode_source.label()),
            format!("source modules {}", self.modules_source.label()),
        ];
        if let Some(ide) = &self.ide {
            lines.extend(ide.describe());
        }
        lines
    }

    /// The two scopes, stated together so neither can be mistaken for the other.
    pub(crate) fn describe_scope(&self) -> Vec<String> {
        vec![
            "install scope project-wide (ohpm install --all); --modules does not limit the installation"
                .to_owned(),
            "sync scope project-wide (Hvigor configuration sync); --modules does not limit the synchronization"
                .to_owned(),
            format!(
                "assembly scope {}",
                if self.modules.is_empty() {
                    "(none)".to_owned()
                } else {
                    self.specs().join(", ")
                }
            ),
        ]
    }
}

/// Whether any declared target of `module` applies to `product`.
///
/// A module with no declared targets is left to Hvigor (there is no binding to
/// filter on); a module whose declared targets all bind other products is not
/// part of this product's effective build.
fn module_builds_product(
    targets: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, Option<Vec<String>>>,
    >,
    module: &str,
    product: &str,
) -> bool {
    let Some(bindings) = targets.get(module) else {
        return true;
    };
    if bindings.is_empty() {
        return true;
    }
    bindings.iter().any(|(target, binding)| {
        hapx_project::target_selection::target_selected(target, binding.as_deref(), product, None)
    })
}

/// Whether the named target of `module` is built for `product`, using the one
/// shared target-selection rule. A module that declares no targets has no
/// binding to check; the caller treats it as part of the product (the same
/// choice [`module_builds_product`] makes).
fn target_applies_to_product(
    targets: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, Option<Vec<String>>>,
    >,
    module: &str,
    target: &str,
    product: &str,
) -> bool {
    let Some(binding) = targets
        .get(module)
        .and_then(|bindings| bindings.get(target))
    else {
        return module_builds_product(targets, module, product);
    };
    hapx_project::target_selection::target_selected(
        target,
        binding.as_deref(),
        product,
        Some(target),
    )
}

fn validate_product(declared: &[String], product: &str) -> Result<()> {
    if declared.iter().any(|name| name == product) {
        return Ok(());
    }
    if declared.is_empty() {
        if product == DEFAULT_PRODUCT {
            return Ok(());
        }
        bail!(
            "product '{product}' was not found in build-profile.json5; this project declares no products, so only '{DEFAULT_PRODUCT}' can be built"
        );
    }
    bail!(
        "product '{product}' was not found in build-profile.json5; available products: {}",
        declared.join(", ")
    )
}

/// Validate one build mode against the model's declared vocabulary.
///
/// The vocabulary is exactly `BuildProfile.build_modes` (the owner's parse of
/// `app.buildModeSet` or a top-level `buildModeSet`); nothing is appended here,
/// because an implicit `debug`/`release` would accept a mode the applicability
/// context then rejects, turning a user error into a silent empty 8xxx report.
///
/// The one exception is the resolver's own fallback: when no flag or IDE value
/// named a mode, `build_mode` is the documented default `debug` and the source
/// is [`SelectionSource::Default`]. That is not a request and never reaches the
/// applicability context; a project without `buildModeSet` still builds with
/// hvigor's default. Every other undeclared value is an actionable error.
fn validate_build_mode(
    declared: &[String],
    build_mode: &str,
    source: SelectionSource,
) -> Result<()> {
    if declared.iter().any(|name| name == build_mode) {
        return Ok(());
    }
    if source == SelectionSource::Default && build_mode == DEFAULT_BUILD_MODE {
        return Ok(());
    }
    let available = if declared.is_empty() {
        "the project declares no app/top-level buildModeSet".to_owned()
    } else {
        format!("available build modes: {}", declared.join(", "))
    };
    bail!(
        "build mode '{build_mode}' is not declared by the project; {available}; omit --build-mode to use the default '{DEFAULT_BUILD_MODE}' or add the mode to buildModeSet"
    )
}

/// Reject an explicit `module@target` no product-scoped build of `product`
/// selects, using the shared target-selection rule.
fn validate_target_product(
    targets: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, Option<Vec<String>>>,
    >,
    module: &str,
    target: &str,
    product: &str,
) -> Result<()> {
    let binding = targets
        .get(module)
        .and_then(|bindings| bindings.get(target));
    // A target under a declared-but-unbound name keeps `None` — "the default
    // product's" — and one bound to nothing keeps `Some(&[])`. The shared rule
    // is what interprets both.
    let selected = hapx_project::target_selection::target_selected(
        target,
        binding.and_then(|binding| binding.as_deref()),
        product,
        Some(target),
    );
    if selected {
        return Ok(());
    }
    let reason = match binding {
        Some(Some(products)) if products.is_empty() => {
            "its applyToProducts binds it to no product".to_owned()
        }
        Some(Some(products)) => format!("its applyToProducts lists {}", products.join(", ")),
        _ => format!("it is only built for product '{DEFAULT_PRODUCT}'"),
    };
    bail!("target '{target}' of module '{module}' does not apply to product '{product}': {reason}")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn project(root: &Path, profile: &str) -> Project {
        fs::write(root.join("build-profile.json5"), profile).unwrap();
        Project::load(root.to_path_buf()).unwrap()
    }

    /// A project whose entry module declares a `default` target bound to the
    /// `default` product and a `tablet` target bound to `tablet` only.
    fn tablet_project() -> (tempfile::TempDir, Project) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let project = project(
            root,
            r#"{
                app: {
                    products: [{ name: 'default' }, { name: 'tablet' }],
                    buildModeSet: [{ name: 'debug' }, { name: 'benchmark' }],
                },
                modules: [{
                    name: 'entry',
                    srcPath: './entry',
                    targets: [
                        { name: 'default', applyToProducts: ['default'] },
                        { name: 'tablet', applyToProducts: ['tablet'] },
                        { name: 'unbound' },
                    ],
                }, {
                    name: 'library',
                    srcPath: './library',
                    targets: [{ name: 'harTarget', applyToProducts: ['default', 'tablet'] }],
                }],
            }"#,
        );
        fs::create_dir_all(root.join("entry/src/main")).unwrap();
        fs::write(
            root.join("entry/src/main/module.json5"),
            "{ module: { type: 'entry' } }",
        )
        .unwrap();
        fs::create_dir_all(root.join("library/src/main")).unwrap();
        fs::write(
            root.join("library/src/main/module.json5"),
            "{ module: { type: 'har' } }",
        )
        .unwrap();
        (directory, project)
    }

    fn args(product: &str, modules: &[&str], build_mode: &str) -> SelectionArgs {
        SelectionArgs {
            product: Some(product.to_owned()),
            modules: modules.iter().map(|value| (*value).to_owned()).collect(),
            build_mode: Some(build_mode.to_owned()),
        }
    }

    fn defaults() -> SelectionArgs {
        SelectionArgs {
            product: None,
            modules: Vec::new(),
            build_mode: None,
        }
    }

    #[test]
    fn defaults_select_every_module_at_the_project_root() {
        let (directory, project) = tablet_project();

        let selection =
            ProjectSelection::resolve(&project, &args("default", &[], "debug"), directory.path())
                .unwrap();

        assert_eq!(selection.product, "default");
        assert_eq!(selection.build_mode, "debug");
        assert_eq!(selection.root, project.root);
        assert_eq!(
            selection.modules,
            [
                ModuleSelection {
                    name: "entry".into(),
                    target: None
                },
                ModuleSelection {
                    name: "library".into(),
                    target: None
                },
            ]
        );
        assert_eq!(selection.specs(), ["entry", "library"]);
    }

    #[test]
    fn explicit_multi_module_target_selection_is_kept_in_order() {
        let (directory, project) = tablet_project();

        let selection = ProjectSelection::resolve(
            &project,
            &args(
                "default",
                &["entry@default,library@harTarget", "entry@unbound"],
                "benchmark",
            ),
            directory.path(),
        )
        .unwrap();

        assert_eq!(
            selection.specs(),
            ["entry@default", "library@harTarget", "entry@unbound"]
        );
        assert_eq!(
            selection
                .modules
                .iter()
                .map(|module| module.name.as_str())
                .collect::<Vec<_>>(),
            ["entry", "library", "entry"]
        );
    }

    #[test]
    fn a_target_the_product_does_not_build_is_rejected() {
        let (directory, project) = tablet_project();

        let error = ProjectSelection::resolve(
            &project,
            &args("default", &["entry@tablet"], "debug"),
            directory.path(),
        )
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("target 'tablet' of module 'entry'"),
            "{error}"
        );
        assert!(
            error.contains("does not apply to product 'default'"),
            "{error}"
        );
        assert!(error.contains("applyToProducts lists tablet"), "{error}");

        // The same target is accepted for the product that binds it.
        assert!(
            ProjectSelection::resolve(
                &project,
                &args("tablet", &["entry@tablet"], "debug"),
                directory.path()
            )
            .is_ok()
        );
    }

    #[test]
    fn an_unbound_target_is_the_default_products() {
        let (directory, project) = tablet_project();

        assert!(
            ProjectSelection::resolve(
                &project,
                &args("default", &["entry@unbound"], "debug"),
                directory.path()
            )
            .is_ok()
        );
        let error = ProjectSelection::resolve(
            &project,
            &args("tablet", &["entry@unbound"], "debug"),
            directory.path(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("only built for product 'default'"),
            "{error}"
        );
    }

    #[test]
    fn unknown_products_build_modes_modules_and_targets_are_rejected() {
        let (directory, project) = tablet_project();
        let from = directory.path();

        let cases = [
            (
                args("missing", &[], "debug"),
                "product 'missing' was not found in build-profile.json5; available products: default, tablet",
            ),
            (
                args("default", &[], "missing"),
                "build mode 'missing' is not declared by the project; available build modes: debug, benchmark; omit --build-mode to use the default 'debug' or add the mode to buildModeSet",
            ),
            (
                args("default", &["missing"], "debug"),
                "module 'missing' was not found",
            ),
            (
                args("default", &["entry@missing"], "debug"),
                "target 'missing' was not found in module 'entry'",
            ),
        ];
        for (request, expected) in cases {
            let error = ProjectSelection::resolve(&project, &request, from)
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "unexpected error: {error}");
        }
    }

    #[test]
    fn a_project_without_declared_products_accepts_only_the_default_name() {
        let directory = tempfile::tempdir().unwrap();
        let project = project(
            directory.path(),
            "{ app: { buildModeSet: [{ name: 'debug' }] }, modules: [{ name: 'entry' }] }",
        );
        let from = directory.path();

        assert!(ProjectSelection::resolve(&project, &args("default", &[], "debug"), from).is_ok());
        let error = ProjectSelection::resolve(&project, &args("beta", &[], "debug"), from)
            .unwrap_err()
            .to_string();
        assert!(error.contains("declares no products"), "{error}");
    }

    #[test]
    fn a_module_subdirectory_infers_the_module_like_build() {
        let (directory, project) = tablet_project();
        let nested = directory.path().join("entry/src/main/ets/pages");
        fs::create_dir_all(&nested).unwrap();

        let selection =
            ProjectSelection::resolve(&project, &args("default", &[], "debug"), &nested).unwrap();

        assert_eq!(selection.specs(), ["entry"]);
        // An explicit selection still wins over the working directory.
        let explicit =
            ProjectSelection::resolve(&project, &args("default", &["library"], "debug"), &nested)
                .unwrap();
        assert_eq!(explicit.specs(), ["library"]);
    }

    #[test]
    fn paths_with_spaces_are_preserved_in_the_effective_selection() {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("project with spaces");
        fs::create_dir_all(root.join("entry")).unwrap();
        let project = project(
            &root,
            "{ app: { buildModeSet: [{ name: 'debug' }] }, modules: [{ name: 'entry', srcPath: './entry' }] }",
        );

        let selection =
            ProjectSelection::resolve(&project, &args("default", &["entry"], "debug"), &root)
                .unwrap();

        assert_eq!(
            selection.root.canonicalize().unwrap(),
            root.canonicalize().unwrap()
        );
        assert_eq!(selection.specs(), ["entry"]);
    }

    #[test]
    fn the_verbose_account_names_the_selection_and_both_scopes() {
        let (directory, project) = tablet_project();
        let selection = ProjectSelection::resolve(
            &project,
            &args("tablet", &["entry@tablet"], "benchmark"),
            directory.path(),
        )
        .unwrap();

        let lines = selection.describe().join("\n");
        assert!(lines.contains("product tablet"), "{lines}");
        assert!(lines.contains("build mode benchmark"), "{lines}");
        assert!(lines.contains("modules entry@tablet"), "{lines}");

        let scope = selection.describe_scope().join("\n");
        assert!(scope.contains("install scope project-wide"), "{scope}");
        assert!(scope.contains("sync scope project-wide"), "{scope}");
        assert!(scope.contains("assembly scope entry@tablet"), "{scope}");
        assert!(
            !scope.to_lowercase().contains("only entry"),
            "the scope must not claim the installation is module-limited: {scope}"
        );
    }

    /// The implicit selection is the product's effective module set.
    ///
    /// A module whose every declared target binds another product must not be
    /// passed to Hvigor for this product: Hvigor rejects the whole build for a
    /// module the product never compiles. A module without any
    /// declared target has no binding to filter on and stays in the selection.
    #[test]
    fn the_implicit_selection_keeps_only_modules_the_product_builds() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let project = project(
            root,
            r#"{
                app: {
                    products: [{ name: 'default' }, { name: 'tablet' }],
                    buildModeSet: [{ name: 'debug' }],
                },
                modules: [
                    { name: 'entry', srcPath: './entry', targets: [{ name: 'default', applyToProducts: ['default'] }] },
                    { name: 'tablet_lib', srcPath: './tablet_lib', targets: [{ name: 'default', applyToProducts: ['tablet'] }] },
                    { name: 'unbound', srcPath: './unbound' },
                ],
            }"#,
        );
        for name in ["entry", "tablet_lib", "unbound"] {
            fs::create_dir_all(root.join(name).join("src/main")).unwrap();
        }

        let default =
            ProjectSelection::resolve(&project, &args("default", &[], "debug"), root).unwrap();
        assert_eq!(default.specs(), ["entry", "unbound"]);

        let tablet =
            ProjectSelection::resolve(&project, &args("tablet", &[], "debug"), root).unwrap();
        assert_eq!(tablet.specs(), ["tablet_lib", "unbound"]);

        // An explicit bare module the product does not build is rejected before
        // Hvigor starts, rather than left to fail as a configuration error.
        let error =
            ProjectSelection::resolve(&project, &args("default", &["tablet_lib"], "debug"), root)
                .unwrap_err()
                .to_string();
        assert!(
            error.contains("module 'tablet_lib' has no target that applies to product 'default'"),
            "{error}"
        );
        assert!(
            ProjectSelection::resolve(
                &project,
                &args("tablet", &["tablet_lib@default"], "debug"),
                root
            )
            .is_ok()
        );
    }

    /// One resolution contract for the spellings all five commands accept.
    ///
    /// The table records the resolved selection, not the raw flags, so a shared
    /// default or parsing change is visible here regardless of which command
    /// produced it. Deployment eligibility and the analysis closure are
    /// deliberately absent: they stay with their own owners.
    #[test]
    fn the_selection_contract_is_stable_across_input_spellings() {
        let (directory, project) = tablet_project();
        let nested = directory.path().join("entry/src/main");
        let cases = [
            (
                "defaults",
                defaults(),
                directory.path(),
                vec!["entry", "library"],
            ),
            (
                "explicit product and build mode",
                args("tablet", &[], "benchmark"),
                directory.path(),
                vec!["entry", "library"],
            ),
            (
                "module with target",
                args("tablet", &["entry@tablet"], "debug"),
                directory.path(),
                vec!["entry@tablet"],
            ),
            (
                "comma list",
                args("default", &["entry@default,library@harTarget"], "debug"),
                directory.path(),
                vec!["entry@default", "library@harTarget"],
            ),
            (
                "repeated flags",
                args("default", &["entry", "library"], "debug"),
                directory.path(),
                vec!["entry", "library"],
            ),
            (
                "module subdirectory",
                args("default", &[], "debug"),
                nested.as_path(),
                vec!["entry"],
            ),
        ];

        for (label, request, from, expected) in cases {
            let selection = ProjectSelection::resolve(&project, &request, from)
                .unwrap_or_else(|error| panic!("{label}: {error}"));
            assert_eq!(selection.specs(), expected, "{label}");
            assert_eq!(
                selection.product,
                request.product.as_deref().unwrap_or(DEFAULT_PRODUCT),
                "{label}"
            );
            assert_eq!(
                selection.build_mode,
                request.build_mode.as_deref().unwrap_or(DEFAULT_BUILD_MODE),
                "{label}"
            );
        }
    }

    #[test]
    fn an_empty_project_has_an_explicit_empty_selection() {
        let directory = tempfile::tempdir().unwrap();
        let project = project(
            directory.path(),
            "{ app: { buildModeSet: [{ name: 'debug' }] }, modules: [] }",
        );

        let selection =
            ProjectSelection::resolve(&project, &args("default", &[], "debug"), directory.path())
                .unwrap();

        assert!(selection.specs().is_empty());
        assert!(selection.describe().join("\n").contains("modules (none)"));
        assert!(
            selection
                .describe_scope()
                .join("\n")
                .contains("assembly scope (none)")
        );
    }

    fn write_ide_selection(root: &Path, product: &str, build_mode: &str, modules: &[(&str, &str)]) {
        let project_path = root.join(crate::project::ide_selection::PROJECT_CACHE_PATH);
        fs::create_dir_all(project_path.parent().unwrap()).unwrap();
        fs::write(
            &project_path,
            format!(
                r#"{{
                    "CommonInfo": {{
                        "project.ide.version": "26.0.0.851",
                        "current.select.product": "{product}",
                        "current.select.buildMode": "{build_mode}"
                    }}
                }}"#
            ),
        )
        .unwrap();
        let module_dir = root.join(crate::project::ide_selection::MODULE_CACHE_DIR);
        fs::create_dir_all(&module_dir).unwrap();
        for (name, target) in modules {
            fs::write(
                module_dir.join(format!("{name}.cache.json")),
                format!(r#"{{ "CommonInfo": {{ "current.select.target": "{target}" }} }}"#),
            )
            .unwrap();
        }
    }

    #[test]
    fn ide_selection_supplies_each_uncovered_dimension() {
        let (directory, project) = tablet_project();
        write_ide_selection(
            directory.path(),
            "tablet",
            "benchmark",
            &[("entry", "tablet"), ("library", "harTarget")],
        );

        let selection =
            ProjectSelection::resolve_with_ide(&project, &defaults(), directory.path(), true)
                .unwrap();

        assert_eq!(selection.product, "tablet");
        assert_eq!(selection.build_mode, "benchmark");
        assert_eq!(selection.specs(), ["entry@tablet", "library@harTarget"]);
        assert_eq!(selection.product_source, SelectionSource::Ide);
        assert_eq!(selection.build_mode_source, SelectionSource::Ide);
        assert_eq!(selection.modules_source, SelectionSource::Ide);
        assert!(selection.ide.is_some());
    }

    #[test]
    fn ide_selection_is_read_from_the_discovered_project_root_inside_a_module() {
        let (directory, _) = tablet_project();
        write_ide_selection(
            directory.path(),
            "tablet",
            "benchmark",
            &[("entry", "tablet"), ("library", "harTarget")],
        );
        let nested = directory.path().join("entry/src/main/ets/pages");
        fs::create_dir_all(&nested).unwrap();
        let project = Project::discover(&nested).unwrap();

        let selection =
            ProjectSelection::resolve_with_ide(&project, &defaults(), &nested, true).unwrap();

        assert_eq!(selection.root, project.root);
        assert_eq!(selection.product, "tablet");
        assert_eq!(selection.build_mode, "benchmark");
        assert_eq!(selection.specs(), ["entry@tablet", "library@harTarget"]);
        assert_eq!(selection.modules_source, SelectionSource::Ide);
    }

    #[test]
    fn explicit_flags_win_per_dimension_without_merging_modules() {
        let (directory, project) = tablet_project();
        write_ide_selection(
            directory.path(),
            "tablet",
            "benchmark",
            &[("entry", "tablet"), ("library", "harTarget")],
        );

        // Explicit product/build mode: only modules come from the IDE, and the
        // entry target belongs to tablet, so it is not part of default's set.
        let selection = ProjectSelection::resolve_with_ide(
            &project,
            &args("default", &[], "debug"),
            directory.path(),
            true,
        )
        .unwrap();
        assert_eq!(selection.product, "default");
        assert_eq!(selection.build_mode, "debug");
        assert_eq!(selection.specs(), ["library@harTarget"]);
        assert_eq!(selection.product_source, SelectionSource::CommandLine);
        assert_eq!(selection.build_mode_source, SelectionSource::CommandLine);
        assert_eq!(selection.modules_source, SelectionSource::Ide);

        // Explicit modules replace the IDE set rather than merging with it.
        let selection = ProjectSelection::resolve_with_ide(
            &project,
            &args("default", &["library"], "debug"),
            directory.path(),
            true,
        )
        .unwrap();
        assert_eq!(selection.specs(), ["library"]);
        assert_eq!(selection.modules_source, SelectionSource::CommandLine);
    }

    #[test]
    fn a_fully_explicit_request_never_reads_the_ide_files() {
        let (directory, project) = tablet_project();
        // Corrupt files prove the successful result cannot have read them.
        write_ide_selection(directory.path(), "tablet", "benchmark", &[]);
        fs::write(
            directory
                .path()
                .join(crate::project::ide_selection::PROJECT_CACHE_PATH),
            "broken",
        )
        .unwrap();

        let selection = ProjectSelection::resolve_with_ide(
            &project,
            &args("default", &["entry"], "debug"),
            directory.path(),
            true,
        )
        .unwrap();

        assert_eq!(selection.specs(), ["entry"]);
        assert_eq!(selection.product_source, SelectionSource::CommandLine);
        assert_eq!(selection.modules_source, SelectionSource::CommandLine);
        assert!(selection.ide.is_none());
    }

    #[test]
    fn without_use_ide_corrupt_or_missing_files_are_ignored() {
        let (directory, project) = tablet_project();
        write_ide_selection(directory.path(), "tablet", "benchmark", &[]);
        fs::write(
            directory
                .path()
                .join(crate::project::ide_selection::PROJECT_CACHE_PATH),
            "broken",
        )
        .unwrap();

        let selection = ProjectSelection::resolve(&project, &defaults(), directory.path()).unwrap();

        assert_eq!(selection.product, "default");
        assert_eq!(selection.build_mode, "debug");
        assert_eq!(selection.specs(), ["entry", "library"]);
        assert_eq!(selection.product_source, SelectionSource::Default);
        assert!(selection.ide.is_none());
    }

    #[test]
    fn an_ide_selection_that_does_not_match_the_project_fails() {
        let (directory, project) = tablet_project();
        write_ide_selection(
            directory.path(),
            "missing",
            "debug",
            &[("entry", "default"), ("library", "harTarget")],
        );

        let error =
            ProjectSelection::resolve_with_ide(&project, &defaults(), directory.path(), true)
                .unwrap_err()
                .to_string();
        assert!(error.contains("product 'missing' was not found"), "{error}");

        write_ide_selection(
            directory.path(),
            "default",
            "missing",
            &[("entry", "default"), ("library", "harTarget")],
        );
        let error =
            ProjectSelection::resolve_with_ide(&project, &defaults(), directory.path(), true)
                .unwrap_err()
                .to_string();
        assert!(
            error.contains("build mode 'missing' is not declared by the project"),
            "{error}"
        );
    }

    #[test]
    fn verbose_sources_name_the_ide_files_and_per_dimension_origin() {
        let (directory, project) = tablet_project();
        write_ide_selection(
            directory.path(),
            "tablet",
            "benchmark",
            &[("entry", "tablet"), ("library", "harTarget")],
        );

        let selection =
            ProjectSelection::resolve_with_ide(&project, &defaults(), directory.path(), true)
                .unwrap();
        let lines = selection.describe().join("\n");

        assert!(
            lines.contains("source product DevEco Studio selection"),
            "{lines}"
        );
        assert!(
            lines.contains("source build mode DevEco Studio selection"),
            "{lines}"
        );
        assert!(
            lines.contains("source modules DevEco Studio selection"),
            "{lines}"
        );
        assert!(lines.contains("ide project cache"), "{lines}");
        assert!(lines.contains("project.cache.json"), "{lines}");
        assert!(lines.contains("ide module target caches"), "{lines}");
    }

    #[test]
    fn narrowing_preserves_the_effective_product_and_build_mode() {
        let (directory, project) = tablet_project();
        write_ide_selection(
            directory.path(),
            "tablet",
            "benchmark",
            &[("entry", "tablet"), ("library", "harTarget")],
        );
        let selection =
            ProjectSelection::resolve_with_ide(&project, &defaults(), directory.path(), true)
                .unwrap();

        let narrowed = selection
            .narrowed(&project, &["entry@tablet".to_owned()], directory.path())
            .unwrap();

        assert_eq!(narrowed.product, "tablet");
        assert_eq!(narrowed.build_mode, "benchmark");
        assert_eq!(narrowed.specs(), ["entry@tablet"]);
        assert_eq!(narrowed.product_source, SelectionSource::Ide);
        assert_eq!(narrowed.modules_source, SelectionSource::Ide);
        assert!(narrowed.ide.is_some());
    }
}
