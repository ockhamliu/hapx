mod artifacts;
pub(crate) mod ide_selection;
mod metadata;
mod metadata_graph;
#[cfg(test)]
mod parity;
pub(crate) mod selection;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Module {
    pub name: String,
    pub source_dir: PathBuf,
    pub targets: Vec<String>,
}

/// The project-level decisions a selection validates against, read once.
///
/// Products and build modes are the CLI's lenient projections
/// ([`hapx_project::compat`]); target bindings keep each target's
/// `applyToProducts` so the shared rule
/// ([`hapx_project::target_selection`]) decides which product builds it. A
/// consumer gets one snapshot of the project file, not one read per question.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectFacts {
    pub products: Vec<String>,
    pub build_modes: Vec<String>,
    /// Module name → target name → effective `applyToProducts` binding.
    pub targets: BTreeMap<String, BTreeMap<String, Option<Vec<String>>>>,
}

#[derive(Debug, Clone)]
pub struct Project {
    pub root: PathBuf,
    pub modules: Vec<Module>,
    pub bundle_name: Option<String>,
}

/// The selected modules' local dependency closure, plus the declared local
/// edges that could not be placed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct DependencyClosure {
    pub modules: Vec<String>,
    /// One sentence per required local edge that names no project module; the
    /// caller must surface these as incomplete-project issues.
    pub unresolved: Vec<String>,
}

impl Project {
    pub fn discover(from: &Path) -> Result<Self> {
        Self::load(discover_root(from)?)
    }

    pub fn load(root: PathBuf) -> Result<Self> {
        let profile = read_json5(&root.join("build-profile.json5"))?;
        Ok(Self::from_profile(root, &profile))
    }

    /// Load an explicit project root.
    ///
    /// Unlike [`Project::load`], the root `build-profile.json5` must declare
    /// the `modules` array that upward discovery also requires. A directory
    /// named with `--project-path` must not silently mean less than a
    /// discovered project.
    pub fn load_root(root: PathBuf) -> Result<Self> {
        let profile = read_json5(&root.join("build-profile.json5"))?;
        if !hapx_project::compat::has_modules_array(&profile) {
            bail!(
                "{} does not declare a modules array in build-profile.json5",
                root.display()
            );
        }
        Ok(Self::from_profile(root, &profile))
    }

    fn from_profile(root: PathBuf, profile: &Value) -> Self {
        // The CLI's historical acceptance is the lenient projection, not the
        // language server's strict typed model: entries without a
        // name are skipped, a missing srcPath defaults to the module name, and
        // duplicates are kept in declaration order. That rule lives once in
        // `hapx_project::compat`; this adapter only turns it into the CLI's
        // `Module` shape.
        let modules = hapx_project::compat::build_profile_modules(profile)
            .into_iter()
            .map(|module| Module {
                name: module.name,
                source_dir: hapx_project::compat::module_directory(&root, &module.src_path),
                targets: module.targets,
            })
            .collect();
        let bundle_name = read_json5(&root.join("AppScope/app.json5"))
            .ok()
            .and_then(|app| hapx_project::compat::app_bundle_name(&app));
        Self {
            root,
            modules,
            bundle_name,
        }
    }

    /// The modules whose `build-profile.json5` products opt in to static ETS.
    ///
    /// Formatting is the only consumer of this formatting-time default, so the
    /// profile is read here rather than carried on [`Project`]: that keeps the
    /// CLI/LSP project projection (and its pinned parity snapshot) unchanged.
    /// `hapx --lang` overrides the returned set.
    pub fn static_ets_modules(&self) -> BTreeSet<String> {
        read_json5(&self.root.join("build-profile.json5"))
            .ok()
            .map(|profile| hapx_project::compat::static_ets_modules(&profile))
            .unwrap_or_default()
    }

    /// Resolve formatting's module selection.
    ///
    /// Values may be comma-separated and repeated, surrounding whitespace is
    /// ignored, and duplicates collapse in first-seen order. Every name must
    /// match `build-profile.json5` `modules[].name`. `module@target` is
    /// rejected because formatting has no target dimension; no product or
    /// build-mode selection exists either.
    pub fn module_names(&self, requested: &[String]) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for raw in requested.iter().flat_map(|value| value.split(',')) {
            let name = raw.trim();
            if name.is_empty() {
                bail!("module name must not be empty");
            }
            let (name, target) = module_spec_parts(name);
            if target.is_some() {
                bail!(
                    "module '{raw}' must be selected by name without @target; formatting has no module target, product, or build mode"
                );
            }
            if !self.modules.iter().any(|module| module.name == name) {
                bail!("module '{name}' was not found");
            }
            if !names.iter().any(|existing| existing == name) {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    /// The product/build-mode/target facts one selection validates against.
    ///
    /// Read from the project-level `build-profile.json5` with the CLI's lenient
    /// projection, so a selection never invents a product the project did not
    /// declare or a binding the manifest did not write. Target bindings are the
    /// merged effective binding ([`hapx_project::target_selection`]), not a
    /// second per-target rule.
    pub fn facts(&self) -> Result<ProjectFacts> {
        let profile_path = self.root.join("build-profile.json5");
        let profile = read_json5(&profile_path)?;
        Ok(ProjectFacts {
            products: hapx_project::compat::product_names(&profile),
            build_modes: declared_build_modes(&self.root),
            targets: self
                .modules
                .iter()
                .map(|module| {
                    let targets = hapx_project::compat::module_target_refs(&profile, &module.name);
                    (
                        module.name.clone(),
                        hapx_project::target_selection::merged_target_bindings(&targets),
                    )
                })
                .collect(),
        })
    }

    /// The selected modules plus their declared local dependency closure.
    ///
    /// The edges are the project's own module dependencies
    /// (`build-profile.json5` `dependencies[].srcPath`/`moduleName`), each
    /// module's `module.json5` `dependencies`, and package dependencies whose
    /// name resolves to a project module's `oh-package.json5` name. Resolution
    /// is against this project's module list only; an edge that names nothing
    /// here is not guessed into some other module. The traversal is a visited
    /// set over a queue, so a cycle terminates, and the result is sorted for a
    /// stable report/coverage order.
    pub(crate) fn dependency_closure(&self, selected: &[String]) -> DependencyClosure {
        let profile = read_json5(&self.root.join("build-profile.json5")).ok();
        let mut required: BTreeMap<String, Vec<String>> = profile
            .as_ref()
            .map(hapx_project::compat::module_dependency_spellings)
            .unwrap_or_default();
        let mut package_edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut package_names: BTreeMap<String, String> = BTreeMap::new();

        for module in &self.modules {
            if let Ok(manifest) = read_json5(&module.source_dir.join("src/main/module.json5")) {
                required
                    .entry(module.name.clone())
                    .or_default()
                    .extend(hapx_project::compat::dependency_spellings(&manifest));
            }
            if let Ok(package) = read_json5(&module.source_dir.join("oh-package.json5")) {
                if let Some(name) = package.get("name").and_then(Value::as_str) {
                    package_names.insert(name.to_owned(), module.name.clone());
                }
                for section in [
                    "dependencies",
                    "devDependencies",
                    "optionalDependencies",
                    "dynamicDependencies",
                ] {
                    if let Some(dependencies) = package.get(section).and_then(Value::as_object) {
                        package_edges
                            .entry(module.name.clone())
                            .or_default()
                            .extend(dependencies.keys().cloned());
                    }
                }
            }
        }

        let resolve = |spelling: &str| -> Option<&str> {
            self.modules
                .iter()
                .find(|module| module.name == spelling)
                .or_else(|| {
                    let path = hapx_project::compat::module_directory(&self.root, spelling);
                    self.modules.iter().find(|module| module.source_dir == path)
                })
                .map(|module| module.name.as_str())
                .or_else(|| package_names.get(spelling).map(String::as_str))
        };

        let mut reached: BTreeSet<String> = BTreeSet::new();
        let mut unresolved: Vec<String> = Vec::new();
        let mut queue: VecDeque<String> = selected.iter().cloned().collect();
        while let Some(name) = queue.pop_front() {
            if !reached.insert(name.clone()) {
                continue;
            }
            // A required project-module edge that names no module is a
            // declared dependency the analysis cannot reach: record it so the
            // run is incomplete rather than silently shrinking the scope.
            if let Some(dependencies) = required.get(&name) {
                for dependency in dependencies {
                    match resolve(dependency) {
                        Some(resolved) => queue.push_back(resolved.to_owned()),
                        None => unresolved.push(format!(
                            "module `{name}` declares local dependency `{dependency}` but no project module has that name or path"
                        )),
                    }
                }
            }
            // Package dependencies are local only when their name resolves to
            // a project module; an external ohpm package is not an unresolved
            // local edge.
            if let Some(dependencies) = package_edges.get(&name) {
                for dependency in dependencies {
                    if let Some(resolved) = resolve(dependency) {
                        queue.push_back(resolved.to_owned());
                    }
                }
            }
        }
        unresolved.sort();
        unresolved.dedup();
        DependencyClosure {
            modules: reached.into_iter().collect(),
            unresolved,
        }
    }

    pub fn module_specs(&self, requested: &[String]) -> Result<Vec<String>> {
        if requested.is_empty() {
            return Ok(self
                .modules
                .iter()
                .map(|module| module.name.clone())
                .collect());
        }
        let mut specs = Vec::new();
        for raw in requested.iter().flat_map(|value| value.split(',')) {
            let (name, target) = module_spec_parts(raw);
            let module = self
                .modules
                .iter()
                .find(|module| module.name == name)
                .with_context(|| format!("module '{name}' was not found"))?;
            if let Some(target) = target
                && !module.targets.is_empty()
                && !module.targets.iter().any(|value| value == target)
            {
                bail!("target '{target}' was not found in module '{name}'")
            }
            specs.push(raw.to_owned());
        }
        Ok(specs)
    }

    /// Module specs to install, resolving the implicit selection without guessing.
    ///
    /// An explicit `--modules` value and a current directory inside a module keep
    /// their existing meaning. At the project root the only installable module is
    /// selected; several candidates, no candidate, or a module whose manifest
    /// cannot be classified fail instead of installing an assumed module.
    pub fn install_specs(&self, requested: &[String], from: &Path) -> Result<Vec<String>> {
        if !requested.is_empty() {
            return self.module_specs(requested);
        }
        if let Some(module) = self.module_at(from) {
            return Ok(vec![module.name.clone()]);
        }
        let mut candidates = Vec::new();
        for module in &self.modules {
            match module_kind(module) {
                Ok(kind) if installable_extension(&kind).is_some() => {
                    candidates.push(module.name.clone());
                }
                Ok(_) => {}
                Err(error) => bail!(
                    "cannot determine whether module '{}' is installable: {error:#}; select the modules to install with --modules",
                    module.name
                ),
            }
        }
        match candidates.as_slice() {
            [module] => Ok(vec![module.clone()]),
            [] => bail!(
                "no installable modules were found in this project; only entry, feature, and shared modules produce installable HAP/HSP packages"
            ),
            candidates => bail!(
                "multiple installable modules are available ({}); select one with --modules",
                candidates.join(", ")
            ),
        }
    }

    pub fn modules_from(&self, requested: &[String], from: &Path) -> Vec<String> {
        if !requested.is_empty() {
            return requested.to_vec();
        }
        self.module_at(from)
            .map(|module| vec![module.name.clone()])
            .unwrap_or_default()
    }

    pub fn module_at(&self, from: &Path) -> Option<&Module> {
        let from = from
            .canonicalize()
            .map(arkts_lsp::text::normalize_path_spelling)
            .unwrap_or_else(|_| from.to_path_buf());
        self.modules
            .iter()
            .filter(|module| {
                let source = module
                    .source_dir
                    .canonicalize()
                    .map(arkts_lsp::text::normalize_path_spelling)
                    .unwrap_or_else(|_| module.source_dir.clone());
                from.starts_with(source)
            })
            .max_by_key(|module| module.source_dir.components().count())
    }

    pub fn run_target(
        &self,
        requested: &[String],
        requested_ability: Option<&str>,
    ) -> Result<(Vec<String>, String, String)> {
        let requested_specs = (!requested.is_empty())
            .then(|| self.module_specs(requested))
            .transpose()?;
        let selected_names = requested_specs.as_ref().map(|specs| {
            specs
                .iter()
                .map(|spec| spec.split('@').next().unwrap_or(spec).to_owned())
                .collect::<Vec<_>>()
        });
        let targets = self
            .modules
            .iter()
            .filter(|module| {
                selected_names
                    .as_ref()
                    .is_none_or(|names| names.contains(&module.name))
            })
            .flat_map(|module| {
                module_abilities(module)
                    .into_iter()
                    .map(|ability| (module.name.clone(), ability))
            })
            .filter(|(_, ability)| requested_ability.is_none_or(|name| ability == name))
            .collect::<Vec<_>>();

        match targets.as_slice() {
            [(module, ability)] => Ok((
                requested_specs.unwrap_or_else(|| vec![module.clone()]),
                module.clone(),
                ability.clone(),
            )),
            [] => match requested_ability {
                Some(ability) => bail!(
                    "UIAbility '{ability}' was not found{}",
                    requested_specs.as_ref().map_or_else(
                        || " in this project".to_owned(),
                        |specs| format!(" in selected modules: {}", specs.join(", "))
                    )
                ),
                None => bail!(
                    "no UIAbility was found{}",
                    requested_specs.as_ref().map_or_else(
                        || " in this project".to_owned(),
                        |specs| format!(" in selected modules: {}", specs.join(", "))
                    )
                ),
            },
            targets => {
                let choices = targets
                    .iter()
                    .map(|(module, ability)| format!("{module}/{ability}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                if requested_ability.is_some() {
                    bail!(
                        "UIAbility is declared by multiple selected modules ({choices}); select one with --modules"
                    )
                }
                bail!(
                    "multiple UIAbilities are available ({choices}); specify --ability or narrow the selection with --modules"
                )
            }
        }
    }
}

/// Split a module selector into its name and optional `@target`.
///
/// The syntax is shared by build/run/install specs and formatting's
/// name-only selection so the two cannot drift; formatting rejects the target
/// half separately.
fn module_spec_parts(spec: &str) -> (&str, Option<&str>) {
    spec.split_once('@')
        .map_or((spec, None), |(name, target)| (name, Some(target)))
}

/// Package extension produced by an installable module type.
///
/// `entry` and `feature` modules build a HAP; `shared` modules build an HSP.
/// Every other type, such as a `har` library, has nothing to install.
pub(crate) fn installable_extension(kind: &str) -> Option<&'static str> {
    match kind {
        "entry" | "feature" => Some("hap"),
        "shared" => Some("hsp"),
        _ => None,
    }
}

pub fn completion_modules() -> Vec<String> {
    current_project()
        .into_iter()
        .flat_map(|project| {
            project.modules.into_iter().flat_map(|module| {
                let mut values = vec![module.name.clone()];
                values.extend(
                    module
                        .targets
                        .into_iter()
                        .map(|target| format!("{}@{target}", module.name)),
                );
                values
            })
        })
        .collect()
}

pub fn completion_products() -> Vec<String> {
    let mut values = profile_names("products");
    if values.is_empty() {
        values.push("default".to_owned());
    }
    values
}

pub fn completion_build_modes() -> Vec<String> {
    let project = current_project();
    build_modes_for(project.as_ref())
}

fn build_modes_for(project: Option<&Project>) -> Vec<String> {
    project
        .map(|project| declared_build_modes(&project.root))
        .unwrap_or_default()
}

/// The project's declared build-mode vocabulary, through the **shared**
/// [`hapx_project::manifest::build_modes_of`] rule.
///
/// Completion and selection both validate against that one function, which the
/// strict manifest parser also uses; there is no second spelling here. A
/// project that declares no set accepts no explicit mode (its default `debug`
/// is the resolver's fallback, not a declaration). A read failure answers the
/// empty vocabulary: an explicit `--build-mode` then fails with the actionable
/// "not declared" error instead of silently selecting one.
fn declared_build_modes(root: &Path) -> Vec<String> {
    read_json5(&root.join("build-profile.json5"))
        .map(|document| hapx_project::manifest::build_modes_of(&document))
        .unwrap_or_default()
}

pub fn completion_abilities() -> Vec<String> {
    current_project()
        .into_iter()
        .flat_map(|project| {
            project
                .modules
                .into_iter()
                .flat_map(|module| module_abilities(&module))
        })
        .collect()
}

fn current_project() -> Option<Project> {
    Project::discover(&std::env::current_dir().ok()?).ok()
}

pub(crate) fn discover_root(from: &Path) -> Result<PathBuf> {
    find_root(from)?.context("not in a valid HarmonyOS project (a project-level build-profile.json5 containing a modules array was not found)")
}

/// Discover an optional project while preserving candidate manifest read/parse errors.
pub(crate) fn find_root(from: &Path) -> Result<Option<PathBuf>> {
    let mut cursor = root_search_start(from);
    let mut invalid_profile = None;
    loop {
        let profile_path = cursor.join("build-profile.json5");
        if profile_path.is_file() {
            match read_json5(&profile_path) {
                Ok(profile) if hapx_project::compat::has_modules_array(&profile) => {
                    return Ok(Some(cursor));
                }
                Ok(_) => {}
                Err(error) => invalid_profile = Some(error),
            }
        }
        if !cursor.pop() {
            break;
        }
    }
    if let Some(error) = invalid_profile {
        return Err(error);
    }
    Ok(None)
}

/// The spelling the upward manifest search starts from.
///
/// Unix resolves symlinks first: a workspace opened through a symlink must
/// discover the manifest of the directory it really names. Windows keeps the
/// caller's absolute spelling instead. `canonicalize` there expands an 8.3
/// temporary path (`RUNNER~1`) to its long form, and the analysis keys files
/// lexically, so canonicalizing only the root would give the root and the
/// files it publishes two different identities.
fn root_search_start(from: &Path) -> PathBuf {
    #[cfg(not(windows))]
    {
        from.canonicalize().unwrap_or_else(|_| from.to_path_buf())
    }
    #[cfg(windows)]
    {
        std::path::absolute(from).unwrap_or_else(|_| from.to_path_buf())
    }
}

fn profile_names(section: &str) -> Vec<String> {
    let Some(project) = current_project() else {
        return Vec::new();
    };
    profile_names_for(&project, section)
}

fn profile_names_for(project: &Project, section: &str) -> Vec<String> {
    read_json5(&project.root.join("build-profile.json5"))
        .ok()
        .map(|profile| hapx_project::compat::profile_names(&profile, section))
        .unwrap_or_default()
}

/// Manifest-declared module type, or a diagnostic when the manifest cannot answer.
fn module_kind(module: &Module) -> Result<String> {
    let manifest_path = module.source_dir.join("src/main/module.json5");
    hapx_project::compat::module_type(&read_json5(&manifest_path)?)
        .with_context(|| format!("module type is missing from {}", manifest_path.display()))
}

fn module_abilities(module: &Module) -> Vec<String> {
    read_json5(&module.source_dir.join("src/main/module.json5"))
        .map(|value| hapx_project::compat::module_abilities(&value))
        .unwrap_or_default()
}

pub fn read_json5(path: &Path) -> Result<Value> {
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    json5::from_str(&text).with_context(|| format!("invalid JSON5 in {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_the_project_root_past_a_module_build_profile() {
        let directory = tempfile::tempdir().unwrap();
        let project_root = directory.path().join("project");
        let nested = project_root.join("entry/src/main");
        fs::create_dir_all(&nested).unwrap();
        fs::write(project_root.join("build-profile.json5"), "{ modules: [] }").unwrap();
        fs::write(
            project_root.join("entry/build-profile.json5"),
            "{ targets: [] }",
        )
        .unwrap();

        #[cfg(windows)]
        let expected = std::path::absolute(&project_root).unwrap();
        #[cfg(not(windows))]
        let expected = project_root.canonicalize().unwrap();
        assert_eq!(Project::discover(&nested).unwrap().root, expected);
        assert!(
            Project::discover(directory.path().join("missing").as_path())
                .unwrap_err()
                .to_string()
                .contains(
                    "project-level build-profile.json5 containing a modules array was not found"
                )
        );
    }

    #[test]
    fn discovery_requires_a_modules_array_in_the_project_build_profile() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory.path().join("hvigor")).unwrap();
        fs::write(directory.path().join("hvigor/hvigor-config.json5"), "{}").unwrap();
        fs::write(
            directory.path().join("build-profile.json5"),
            "{ modules: {} }",
        )
        .unwrap();

        let error = Project::discover(directory.path()).unwrap_err().to_string();

        assert!(error.contains(
            "project-level build-profile.json5 containing a modules array was not found"
        ));
    }

    #[test]
    fn discovery_skips_an_invalid_module_build_profile() {
        let directory = tempfile::tempdir().unwrap();
        let project_root = directory.path().join("project");
        let module = project_root.join("entry");
        fs::create_dir_all(&module).unwrap();
        fs::write(project_root.join("build-profile.json5"), "{ modules: [] }").unwrap();
        fs::write(module.join("build-profile.json5"), "{ broken:").unwrap();

        #[cfg(windows)]
        let expected = std::path::absolute(&project_root).unwrap();
        #[cfg(not(windows))]
        let expected = project_root.canonicalize().unwrap();
        assert_eq!(Project::discover(&module).unwrap().root, expected);
    }

    #[test]
    fn discovery_reports_an_invalid_build_profile_when_no_root_is_found() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("build-profile.json5"), "{ broken:").unwrap();

        let error = Project::discover(directory.path()).unwrap_err().to_string();

        assert!(error.contains("invalid JSON5 in"));
        assert!(error.contains("build-profile.json5"));
    }

    #[test]
    fn configured_build_modes_come_from_the_project_build_profile() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory.path().join("hvigor")).unwrap();
        fs::write(
            directory.path().join("build-profile.json5"),
            "{ app: { buildModeSet: [{ name: 'benchmark' }] }, modules: [] }",
        )
        .unwrap();
        fs::write(
            directory.path().join("hvigor/hvigor-config.json5"),
            "{ buildModeSet: [{ name: 'ignored' }] }",
        )
        .unwrap();

        let project = Project::discover(directory.path()).unwrap();
        let modes = build_modes_for(Some(&project));

        assert_eq!(
            modes,
            ["benchmark"],
            "the declaration is the whole vocabulary; no implicit debug/release"
        );
    }

    #[test]
    fn loads_only_well_formed_modules_and_applies_source_defaults() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("build-profile.json5"),
            "{ modules: [{ name: 'entry' }, { srcPath: './missing-name' }, 'invalid'] }",
        )
        .unwrap();

        let project = Project::load(directory.path().to_path_buf()).unwrap();

        assert_eq!(project.modules.len(), 1);
        assert_eq!(project.modules[0].name, "entry");
        assert_eq!(
            project.modules[0].source_dir,
            directory.path().join("entry")
        );
        assert!(project.modules[0].targets.is_empty());
        assert_eq!(project.bundle_name, None);
    }

    #[test]
    fn module_specs_expand_comma_lists_and_default_to_all_modules() {
        let project = Project {
            root: PathBuf::from("/project"),
            modules: vec![
                Module {
                    name: "entry".to_owned(),
                    source_dir: PathBuf::from("/project/entry"),
                    targets: vec!["default".to_owned()],
                },
                Module {
                    name: "shared".to_owned(),
                    source_dir: PathBuf::from("/project/shared"),
                    targets: Vec::new(),
                },
            ],
            bundle_name: None,
        };

        assert_eq!(project.module_specs(&[]).unwrap(), ["entry", "shared"]);
        assert_eq!(
            project
                .module_specs(&["entry@default,shared@release".to_owned()])
                .unwrap(),
            ["entry@default", "shared@release"]
        );
        assert!(project.module_specs(&["missing".to_owned()]).is_err());
    }

    fn selection_project() -> Project {
        Project {
            root: PathBuf::from("/project"),
            modules: vec![
                Module {
                    name: "entry".to_owned(),
                    source_dir: PathBuf::from("/project/entry"),
                    targets: vec!["default".to_owned()],
                },
                Module {
                    name: "shared".to_owned(),
                    source_dir: PathBuf::from("/project/shared"),
                    targets: Vec::new(),
                },
            ],
            bundle_name: None,
        }
    }

    #[test]
    fn module_names_accept_repeated_comma_values_with_trimming_and_deduplication() {
        let project = selection_project();

        assert_eq!(
            project
                .module_names(&[
                    " entry, shared ".to_owned(),
                    "entry".to_owned(),
                    "shared".to_owned(),
                ])
                .unwrap(),
            ["entry", "shared"]
        );
        assert!(project.module_names(&[]).unwrap().is_empty());
    }

    #[test]
    fn module_names_reject_targets_empty_names_and_unknown_modules() {
        let project = selection_project();

        let target = project
            .module_names(&["entry@default".to_owned()])
            .unwrap_err()
            .to_string();
        assert!(target.contains("without @target"), "{target}");

        let empty = project
            .module_names(&["  ".to_owned()])
            .unwrap_err()
            .to_string();
        assert!(empty.contains("must not be empty"), "{empty}");

        let missing = project
            .module_names(&["ghost".to_owned()])
            .unwrap_err()
            .to_string();
        assert!(
            missing.contains("module 'ghost' was not found"),
            "{missing}"
        );
    }

    #[test]
    fn load_root_requires_a_modules_array_while_load_stays_lenient() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("build-profile.json5"), "{ app: {} }").unwrap();
        let root = directory.path().canonicalize().unwrap();

        let error = Project::load_root(root.clone()).unwrap_err().to_string();

        assert!(
            error.contains("does not declare a modules array"),
            "{error}"
        );
        assert!(Project::load(root).is_ok());
    }

    #[test]
    fn invalid_json5_errors_include_the_source_path() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("broken.json5");
        fs::write(&path, "{ invalid:").unwrap();

        let error = read_json5(&path).unwrap_err().to_string();

        assert!(error.contains("invalid JSON5"));
        assert!(error.contains("broken.json5"));
    }

    #[test]
    fn loads_json5_project_metadata_and_module_targets() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory.path().join("AppScope")).unwrap();
        fs::write(
            directory.path().join("build-profile.json5"),
            r#"
            {
                modules: [{ name: 'entry', srcPath: './entry', targets: [{ name: 'default' }] }],
            }
            "#,
        )
        .unwrap();
        fs::write(
            directory.path().join("AppScope/app.json5"),
            "{ app: { bundleName: 'com.example.demo' } }",
        )
        .unwrap();

        let project = Project::load(directory.path().to_path_buf()).unwrap();

        assert_eq!(project.bundle_name.as_deref(), Some("com.example.demo"));
        assert_eq!(
            project.module_specs(&["entry@default".into()]).unwrap(),
            ["entry@default"]
        );
        assert!(project.module_specs(&["entry@release".into()]).is_err());
    }

    #[test]
    fn infers_the_module_from_any_of_its_subdirectories() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("build-profile.json5"),
            "{ modules: [{ name: 'phone', srcPath: './features/phone' }, { name: 'wearable' }] }",
        )
        .unwrap();
        let nested = directory.path().join("features/phone/src/main/ets/pages");
        fs::create_dir_all(&nested).unwrap();
        let project = Project::load(directory.path().to_path_buf()).unwrap();

        assert_eq!(project.modules_from(&[], &nested), ["phone"]);
        assert!(project.modules_from(&[], directory.path()).is_empty());
        assert_eq!(
            project.modules_from(&["wearable@release".into()], &nested),
            ["wearable@release"]
        );
    }

    fn project_with_module_types(modules: &[(&str, &str)]) -> (tempfile::TempDir, Project) {
        let directory = tempfile::tempdir().unwrap();
        let module_profiles = modules
            .iter()
            .map(|(name, _)| format!("{{ name: '{name}', srcPath: './{name}' }}"))
            .collect::<Vec<_>>()
            .join(",");
        fs::write(
            directory.path().join("build-profile.json5"),
            format!("{{ modules: [{module_profiles}] }}"),
        )
        .unwrap();
        for (name, kind) in modules {
            let manifest = directory.path().join(name).join("src/main/module.json5");
            fs::create_dir_all(manifest.parent().unwrap()).unwrap();
            fs::write(manifest, format!("{{ module: {{ type: '{kind}' }} }}")).unwrap();
        }
        let project = Project::load(directory.path().to_path_buf()).unwrap();
        (directory, project)
    }

    #[test]
    fn install_specs_auto_selects_the_only_installable_module_at_the_project_root() {
        for modules in [
            vec![("entry", "entry")],
            vec![("entry", "entry"), ("library", "har")],
            vec![("entry", "entry"), ("one", "har"), ("two", "har")],
        ] {
            let (directory, project) = project_with_module_types(&modules);

            assert_eq!(
                project.install_specs(&[], directory.path()).unwrap(),
                ["entry"]
            );
        }
    }

    #[test]
    fn install_specs_counts_feature_and_shared_modules_as_installable() {
        for kind in ["feature", "shared"] {
            let (directory, project) =
                project_with_module_types(&[("phone", kind), ("library", "har")]);

            assert_eq!(
                project.install_specs(&[], directory.path()).unwrap(),
                ["phone"]
            );
        }
    }

    #[test]
    fn install_specs_does_not_require_a_ui_ability() {
        let (directory, project) = project_with_module_types(&[("entry", "entry")]);

        // `run` needs an Ability to start; installing only needs the package.
        assert!(project.run_target(&[], None).is_err());
        assert_eq!(
            project.install_specs(&[], directory.path()).unwrap(),
            ["entry"]
        );
    }

    #[test]
    fn install_specs_requires_an_explicit_choice_between_multiple_installable_modules() {
        let (directory, project) = project_with_module_types(&[
            ("entry", "entry"),
            ("feature", "feature"),
            ("library", "har"),
        ]);

        let error = project
            .install_specs(&[], directory.path())
            .unwrap_err()
            .to_string();

        assert!(error.contains("entry, feature"));
        assert!(error.contains("--modules"));
    }

    #[test]
    fn install_specs_reports_a_project_without_installable_modules() {
        let (directory, project) =
            project_with_module_types(&[("first", "har"), ("second", "har")]);

        let error = project
            .install_specs(&[], directory.path())
            .unwrap_err()
            .to_string();

        assert!(error.contains("no installable modules"));
        assert!(error.contains("entry, feature, and shared"));
    }

    #[test]
    fn install_specs_keeps_module_inference_and_explicit_selections() {
        let (directory, project) = project_with_module_types(&[
            ("phone", "entry"),
            ("wearable", "entry"),
            ("library", "har"),
        ]);
        let nested = directory.path().join("phone/src/main/ets/pages");
        fs::create_dir_all(&nested).unwrap();

        assert_eq!(project.install_specs(&[], &nested).unwrap(), ["phone"]);
        assert_eq!(
            project
                .install_specs(&["library".into()], directory.path())
                .unwrap(),
            ["library"]
        );
        assert_eq!(
            project
                .install_specs(&["phone@default".into()], directory.path())
                .unwrap(),
            ["phone@default"]
        );
        assert_eq!(
            project
                .install_specs(&["phone,wearable".into()], directory.path())
                .unwrap(),
            ["phone", "wearable"]
        );
        assert!(
            project
                .install_specs(&["missing".into()], directory.path())
                .is_err()
        );
    }

    #[test]
    fn install_specs_fails_when_a_module_manifest_cannot_be_classified() {
        let (directory, project) =
            project_with_module_types(&[("entry", "entry"), ("broken", "har")]);
        fs::write(
            directory.path().join("broken/src/main/module.json5"),
            "{ broken:",
        )
        .unwrap();

        let error = format!(
            "{:#}",
            project.install_specs(&[], directory.path()).unwrap_err()
        );

        assert!(error.contains("cannot determine whether module 'broken' is installable"));
        assert!(error.contains("invalid JSON5"));

        fs::write(directory.path().join("broken/src/main/module.json5"), "{}").unwrap();
        let error = project
            .install_specs(&[], directory.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot determine whether module 'broken' is installable"));
        assert!(error.contains("module type is missing"));
    }

    fn project_with_abilities(modules: &[(&str, &[&str])]) -> (tempfile::TempDir, Project) {
        let directory = tempfile::tempdir().unwrap();
        let module_profiles = modules
            .iter()
            .map(|(name, _)| format!("{{ name: '{name}', srcPath: './{name}' }}"))
            .collect::<Vec<_>>()
            .join(",");
        fs::write(
            directory.path().join("build-profile.json5"),
            format!("{{ modules: [{module_profiles}] }}"),
        )
        .unwrap();
        for (name, abilities) in modules {
            let source = directory.path().join(name).join("src/main");
            fs::create_dir_all(&source).unwrap();
            let abilities = abilities
                .iter()
                .map(|ability| format!("{{ name: '{ability}' }}"))
                .collect::<Vec<_>>()
                .join(",");
            fs::write(
                source.join("module.json5"),
                format!("{{ module: {{ type: 'entry', abilities: [{abilities}] }} }}"),
            )
            .unwrap();
        }
        let project = Project::load(directory.path().to_path_buf()).unwrap();
        (directory, project)
    }

    #[test]
    fn run_target_auto_selects_the_only_ability_and_its_module() {
        let (_directory, project) =
            project_with_abilities(&[("entry", &["EntryAbility"]), ("library", &[])]);

        let (specs, module, ability) = project.run_target(&[], None).unwrap();

        assert_eq!(specs, ["entry"]);
        assert_eq!(module, "entry");
        assert_eq!(ability, "EntryAbility");
    }

    #[test]
    fn run_target_requires_a_choice_when_multiple_abilities_exist() {
        let (_directory, project) = project_with_abilities(&[
            ("phone", &["EntryAbility"]),
            ("wearable", &["WearableAbility"]),
        ]);

        let error = project.run_target(&[], None).unwrap_err().to_string();

        assert!(error.contains("phone/EntryAbility"));
        assert!(error.contains("wearable/WearableAbility"));
        assert!(error.contains("specify --ability"));
    }

    #[test]
    fn run_target_auto_selects_within_an_explicit_module() {
        let (_directory, project) = project_with_abilities(&[
            ("phone", &["EntryAbility"]),
            ("wearable", &["WearableAbility"]),
        ]);

        let (specs, module, ability) = project.run_target(&["phone".into()], None).unwrap();

        assert_eq!(specs, ["phone"]);
        assert_eq!(module, "phone");
        assert_eq!(ability, "EntryAbility");
    }

    #[test]
    fn run_target_uses_an_explicit_ability_to_select_its_module() {
        let (_directory, project) = project_with_abilities(&[
            ("phone", &["EntryAbility"]),
            ("wearable", &["WearableAbility"]),
        ]);

        let (specs, module, ability) = project.run_target(&[], Some("WearableAbility")).unwrap();

        assert_eq!(specs, ["wearable"]);
        assert_eq!(module, "wearable");
        assert_eq!(ability, "WearableAbility");
    }

    #[test]
    fn run_target_rejects_an_ability_outside_the_selected_modules() {
        let (_directory, project) = project_with_abilities(&[
            ("phone", &["EntryAbility"]),
            ("wearable", &["WearableAbility"]),
        ]);

        let error = project
            .run_target(&["phone".into()], Some("WearableAbility"))
            .unwrap_err()
            .to_string();

        assert!(error.contains("was not found in selected modules: phone"));
    }

    #[test]
    fn run_target_rejects_a_duplicate_ability_name_without_one_module() {
        let (_directory, project) =
            project_with_abilities(&[("phone", &["EntryAbility"]), ("tablet", &["EntryAbility"])]);

        let error = project
            .run_target(&[], Some("EntryAbility"))
            .unwrap_err()
            .to_string();

        assert!(error.contains("multiple selected modules"));
        assert!(error.contains("phone/EntryAbility"));
        assert!(error.contains("tablet/EntryAbility"));
    }
}
