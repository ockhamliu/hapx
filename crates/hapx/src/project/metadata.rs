//! The strict, read-only project projection behind `hapx metadata`.
//!
//! [`Project::load`](super::Project::load) is the CLI's **lenient** reader: it
//! skips module entries without a name, defaults a missing `srcPath`, keeps
//! duplicate names and swallows an absent `AppScope/app.json5`. That is the
//! build/run acceptance contract and this command must not change it.
//!
//! `hapx metadata` needs the opposite: a malformed project must be reported,
//! not projected as a smaller one. This module therefore re-parses the same
//! documents through [`hapx_project::manifest`]'s strict model (the one the
//! language server already uses) and builds the document from those typed
//! facts. It reads files; the DTO, selection and ordering live in
//! [`crate::metadata`], and the command layer only calls it and writes.
//!
//! # What is read
//!
//! * `<root>/build-profile.json5` — required; strict parse (module names and
//!   `srcPath`s required, duplicate names rejected).
//! * `<root>/AppScope/app.json5` — optional; only `bundleName`, `versionName`
//!   and `versionCode` are projected. Signing configuration is never read.
//! * `<module>/build-profile.json5` — optional; validated as JSON5 because the
//!   document points at it, but its contents are not otherwise projected.
//! * `<module>/src/main/module.json5` — optional; `module.type` is the
//!   `kind`.
//! * `<root>/oh-package.json5` and `<module>/oh-package.json5` — optional; a
//!   module without one contributes no package and no invented version.
//!
//! `srcPath`s are confined with [`hapx_project::paths::module_root`], the
//! repository's one lexical confinement rule. With `--no-deps` nothing here
//! reads `oh_modules` or a lock document, scans build output, resolves a
//! toolchain, touches the network or writes a file. The default run adds the
//! offline dependency graph through [`GraphLoader`](super::metadata_graph).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow};
use hapx_project::{
    layout,
    manifest::{
        BuildProfile, ModuleRef, OhPackage, ProductRef, parse_app_json5, parse_build_profile,
        parse_module_json5, parse_oh_package,
    },
    paths::module_root,
    target_selection::{merged_target_bindings, target_selected},
};

use crate::metadata::{
    Application, Dependency, DependencyKind, Diagnostic, Metadata, ModuleCandidate, ModuleEntry,
    Package, PackageSource, Product, SdkDeclaration, Selection, Target, declared_alias, graph,
    package_id,
};

use super::{Project, metadata_graph::GraphLoader, read_json5};

impl Project {
    /// Build the complete `hapx metadata` document for the effective selection.
    ///
    /// The document is fully constructed (and cross-reference validated) before
    /// the caller writes anything, so a failure cannot leave partial JSON on
    /// stdout.
    pub(crate) fn metadata(
        &self,
        requested: &[String],
        from: &Path,
        with_dependencies: bool,
    ) -> Result<Metadata> {
        self.metadata_with_reads(requested, from, with_dependencies, None)
    }

    /// [`Self::metadata`] with an optional recorder for every path the
    /// projection consults: the phase-1 manifests it reads, plus — in the
    /// default mode — each lock document and `oh_modules` entry the graph
    /// proves. The production command passes `None`. The no-deps test asserts
    /// the recorder saw the phase-1 reads while no lock/`oh_modules` path
    /// appears at all, which measures the fast path instead of arguing from a
    /// reader that was never constructed.
    pub(crate) fn metadata_with_reads(
        &self,
        requested: &[String],
        from: &Path,
        with_dependencies: bool,
        mut reads: Option<&mut Vec<PathBuf>>,
    ) -> Result<Metadata> {
        let root = self.root.clone();
        let manifest_path = root.join("build-profile.json5");
        consult(&mut reads, &manifest_path);
        let profile = read_profile(&manifest_path)?;
        let candidates = module_candidates(&root, &profile)?;
        let selection = crate::metadata::select(&candidates, requested, from)?;
        let project_module_roots: BTreeSet<PathBuf> = candidates
            .iter()
            .map(|candidate| candidate.root.clone())
            .collect();

        let mut diagnostics = Vec::new();
        consult(&mut reads, &root.join("AppScope/app.json5"));
        let application = read_application(&root, &mut diagnostics)?;
        let products = project_products(&profile, &selection);

        let mut packages = Vec::new();
        consult(&mut reads, &root.join("oh-package.json5"));
        let root_package = read_package(&root.join("oh-package.json5"), PackageSource::Root)?;
        if let Some(package) = &root_package {
            packages.push(package.clone());
        }

        let mut selected_packages = BTreeMap::new();
        let mut modules = Vec::new();
        for name in selection.names() {
            let candidate = candidates
                .iter()
                .find(|candidate| candidate.name == name)
                .with_context(|| format!("selected module '{name}' has no project entry"))?;
            let module = profile
                .modules
                .iter()
                .find(|module| module.name == name)
                .with_context(|| format!("selected module '{name}' has no project entry"))?;
            consult(&mut reads, &candidate.root.join("build-profile.json5"));
            consult(&mut reads, &layout::module_manifest_path(&candidate.root));
            consult(&mut reads, &candidate.root.join("oh-package.json5"));
            let (entry, package) = project_module(module, candidate, &selection, &mut diagnostics)?;
            modules.push(entry);
            if let Some(package) = package {
                selected_packages.insert(
                    name.to_owned(),
                    graph::PackageEvidence::new(package.clone()),
                );
                packages.push(package);
            }
        }

        let mut installed_package_roots = BTreeSet::new();
        let resolve = if with_dependencies {
            let module_directories = candidates
                .iter()
                .map(|candidate| hapx_project::dependencies::ModuleDirectory {
                    name: candidate.name.clone(),
                    root: candidate.root.clone(),
                })
                .collect();
            let mut loader = GraphLoader::new(
                &root,
                &profile,
                module_directories,
                selected_packages,
                root_package.map(graph::PackageEvidence::new),
                reads,
            );
            let mut graph = graph::build(&mut loader, &selection.names(), selection.whole_project)?;
            installed_package_roots = loader.installed_package_roots();
            if selection
                .selected_modules
                .iter()
                .any(|module| module.target.is_some())
            {
                // A target names a build variant; this offline projection has
                // no evidence that dependencies are target-scoped, so it keeps
                // the declared edges and says so instead of guessing a filter.
                graph.resolve.issues.push(crate::metadata::ResolveIssue::warning(
                    "target-filter-unverified",
                    "module@target narrows targets only; dependency edges stay at declaration scope because target-scoped dependency filtering is not verifiable offline",
                    None,
                ));
            }
            for package in graph.packages {
                if !packages.iter().any(|existing| existing.id == package.id) {
                    packages.push(package);
                }
            }
            Some(graph.resolve)
        } else {
            None
        };

        packages.sort_by(|left, right| left.id.cmp(&right.id));
        let workspace_members = packages
            .iter()
            .filter(|package| package.source != PackageSource::Installed)
            .map(|package| package.id.clone())
            .collect::<Vec<_>>();
        let metadata = Metadata {
            workspace_root: display(&root),
            manifest_path: display(&manifest_path),
            selected_modules: selection.selected_modules.clone(),
            application,
            products,
            modules,
            packages,
            workspace_members,
            resolve,
            diagnostics,
        };
        crate::metadata::finish(metadata, &project_module_roots, &installed_package_roots)
    }
}

/// Record one path the projection consults, when a recorder is attached.
fn consult(reads: &mut Option<&mut Vec<PathBuf>>, path: &Path) {
    if let Some(reads) = reads.as_deref_mut() {
        reads.push(path.to_path_buf());
    }
}

/// Read and strictly validate the project `build-profile.json5`.
fn read_profile(path: &Path) -> Result<BuildProfile> {
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    parse_build_profile(&text, path).map_err(|error| anyhow!("{error}"))
}

/// One selection candidate per strict module entry, with its confined root.
///
/// Every entry is confined here, including unselected ones: an escaping
/// `srcPath` is invalid project configuration whether or not the current
/// selection names it.
fn module_candidates(root: &Path, profile: &BuildProfile) -> Result<Vec<ModuleCandidate>> {
    let mut candidates = Vec::with_capacity(profile.modules.len());
    for module in &profile.modules {
        let module_root = module_root(root, &module.src_path).ok_or_else(|| {
            anyhow!(
                "module '{}' has a srcPath that escapes the workspace root: {}",
                module.name,
                module.src_path
            )
        })?;
        let targets = merged_target_bindings(&module.targets)
            .into_keys()
            .collect::<Vec<_>>();
        candidates.push(ModuleCandidate {
            name: module.name.clone(),
            root: module_root,
            targets,
        });
    }
    Ok(candidates)
}

/// The public application projection, or `None` (with a diagnostic) when
/// `AppScope/app.json5` is absent.
fn read_application(root: &Path, diagnostics: &mut Vec<Diagnostic>) -> Result<Option<Application>> {
    let path = layout::app_scope_manifest_path(root);
    if !path.exists() {
        diagnostics.push(Diagnostic::warning(
            "AppScope/app.json5 was not found; application fields are null",
            Some(display(&path)),
        ));
        return Ok(None);
    }
    let text =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let app = parse_app_json5(&text, &path).map_err(|error| anyhow!("{error}"))?;
    Ok(Some(Application {
        bundle_name: nonempty(app.bundle_name),
        version_name: nonempty(app.version_name),
        version_code: app.version_code,
    }))
}

/// Every project product with its module references projected to the current
/// selection. Products are project context, so all of them are reported even
/// when a selection leaves their module list empty.
///
/// A product relates to a selected module when either the product itself names
/// it (the simplified `products[].modules` spelling) or one of the module's
/// targets is built for the product. The second half is hvigor's verified rule
/// ([`target_selected`]): a target with no `applyToProducts` belongs to the
/// `default` product only, `ohosTest` belongs to no product-scoped build, and a
/// declared binding names its products exactly. Nothing here invents a
/// relationship for a target the manifests left unbound.
fn project_products(profile: &BuildProfile, selection: &Selection) -> Vec<Product> {
    let selected = selection.names();
    profile
        .products
        .iter()
        .map(|product| Product {
            name: product.name.clone(),
            modules: profile
                .modules
                .iter()
                .filter(|module| selected.contains(&module.name.as_str()))
                .filter(|module| product_has_module(product, module))
                .map(|module| module.name.clone())
                .collect(),
            sdk: SdkDeclaration {
                compile: product.sdk.compile.clone(),
                compatible: product.sdk.compatible.clone(),
                target: product.sdk.target.clone(),
            },
        })
        .collect()
}

/// Whether `product` builds `module`, by either declaration spelling.
fn product_has_module(product: &ProductRef, module: &ModuleRef) -> bool {
    if product.modules.iter().any(|name| name == &module.name) {
        return true;
    }
    merged_target_bindings(&module.targets)
        .iter()
        .any(|(target, binding)| target_selected(target, binding.as_deref(), &product.name, None))
}

/// Project one selected module: its paths, kind, source roots, targets and,
/// when it has one, its package.
fn project_module(
    module: &ModuleRef,
    candidate: &ModuleCandidate,
    selection: &Selection,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(ModuleEntry, Option<Package>)> {
    let root = &candidate.root;

    let build_profile = root.join("build-profile.json5");
    let build_profile_path = if build_profile.exists() {
        // The document points consumers at this file, so a corrupt one is a
        // project error rather than a silently null path.
        read_json5(&build_profile)?;
        Some(display(&build_profile))
    } else {
        diagnostics.push(Diagnostic::warning(
            "module build profile was not found; build_profile_path is null",
            Some(display(&build_profile)),
        ));
        None
    };

    let manifest = layout::module_manifest_path(root);
    let (kind, manifest_path) = if manifest.exists() {
        let text = fs::read_to_string(&manifest)
            .with_context(|| format!("failed to read {}", manifest.display()))?;
        let parsed = parse_module_json5(&text, &manifest).map_err(|error| anyhow!("{error}"))?;
        (nonempty(parsed.module_type), Some(display(&manifest)))
    } else {
        diagnostics.push(Diagnostic::warning(
            "module manifest was not found; kind is null",
            Some(display(&manifest)),
        ));
        (None, None)
    };

    let mut source_sets = candidate.targets.clone();
    source_sets.push(layout::MAIN_SOURCE_SET.to_owned());
    source_sets.sort();
    source_sets.dedup();
    let source_roots = source_sets
        .iter()
        .filter_map(|source_set| {
            let path = layout::source_set_root(root, source_set);
            path.is_dir().then(|| display(&path))
        })
        .collect();

    let restriction = selection.target_restriction(&candidate.name);
    let targets = merged_target_bindings(&module.targets)
        .into_iter()
        .filter(|(name, _)| restriction.is_none_or(|names| names.contains(name)))
        .map(|(name, apply_to_products)| Target {
            name,
            apply_to_products,
        })
        .collect();

    let entry = ModuleEntry {
        name: candidate.name.clone(),
        root: display(root),
        build_profile_path,
        manifest_path,
        kind,
        source_roots,
        targets,
    };
    let package = read_package(&root.join("oh-package.json5"), PackageSource::Module)?;
    Ok((entry, package))
}

/// Read one optional `oh-package.json5` into a package record.
pub(crate) fn read_package(path: &Path, source: PackageSource) -> Result<Option<Package>> {
    if !path.exists() {
        return Ok(None);
    }
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    Ok(Some(package_from_text(&text, path, source)?))
}

/// Project already-read `oh-package.json5` text into the document's package
/// record. Pure: the graph loader reads the text through its bounded,
/// recording reader and shares this one projection.
pub(crate) fn package_from_text(text: &str, path: &Path, source: PackageSource) -> Result<Package> {
    let package: OhPackage = parse_oh_package(text, path).map_err(|error| anyhow!("{error}"))?;
    Ok(Package {
        id: package_id(path),
        name: nonempty(Some(package.name)),
        version: nonempty(Some(package.version)),
        manifest_path: display(path),
        source,
        dependencies: package
            .declared
            .iter()
            .map(|declared| Dependency {
                name: declared.name.clone(),
                alias: declared_alias(declared.constraint.as_deref()),
                constraint: declared.constraint.clone(),
                kind: DependencyKind::from_category(declared.category),
                manifest_path: display(&declared.site.path),
            })
            .collect(),
    })
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

/// Absolute path rendering for the document. Paths are produced from the
/// canonical workspace root, so no `..` or relative component remains.
fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn profile(text: &str) -> BuildProfile {
        parse_build_profile(text, Path::new("/p/build-profile.json5")).unwrap()
    }

    #[test]
    fn an_escaping_src_path_is_invalid_configuration() {
        let document = profile("{ modules: [{ name: 'entry', srcPath: '../outside' }] }");
        let error = module_candidates(Path::new("/p"), &document)
            .unwrap_err()
            .to_string();
        assert!(error.contains("escapes the workspace root"), "{error}");
    }

    #[test]
    fn a_module_root_is_the_declared_src_path_below_the_project_root() {
        let document = profile(
            "{ modules: [{ name: 'shared', srcPath: './libs/shared', targets: [{ name: 'default' }, { name: 'tablet' }] }] }",
        );
        let candidates = module_candidates(Path::new("/p"), &document).unwrap();
        assert_eq!(
            candidates[0].root,
            std::path::PathBuf::from("/p/libs/shared")
        );
        assert_eq!(candidates[0].targets, ["default", "tablet"]);
    }

    #[test]
    fn products_project_only_the_selected_modules_and_keep_their_declared_sdk() {
        let document = profile(
            r#"{
                modules: [
                    { name: 'entry', srcPath: './entry' },
                    { name: 'shared', srcPath: './shared' },
                ],
                products: [
                    { name: 'tablet', modules: ['entry', 'shared'], targetSdkVersion: '6.0.2(22)' },
                    { name: 'phone', modules: ['entry'] },
                ],
            }"#,
        );
        let selection = crate::metadata::select(
            &module_candidates(Path::new("/p"), &document).unwrap(),
            &["entry".to_owned()],
            Path::new("/p"),
        )
        .unwrap();
        let products = project_products(&document, &selection);
        assert_eq!(
            products[0].modules,
            ["entry"],
            "an unselected module reference is projected away"
        );
        assert_eq!(products[0].sdk.target.as_deref(), Some("6.0.2(22)"));
        assert_eq!(products[1].modules, ["entry"]);
        assert_eq!(products[1].sdk, SdkDeclaration::default());
    }

    #[test]
    fn products_relate_to_modules_through_target_bindings() {
        let document = profile(
            r#"{
                modules: [{
                    name: 'entry',
                    srcPath: './entry',
                    targets: [
                        { name: 'default' },
                        { name: 'tablet', applyToProducts: ['tablet'] },
                        { name: 'ohosTest' },
                    ],
                }],
                products: [{ name: 'default' }, { name: 'tablet' }],
            }"#,
        );
        let selection = crate::metadata::select(
            &module_candidates(Path::new("/p"), &document).unwrap(),
            &[],
            Path::new("/p"),
        )
        .unwrap();
        let products = project_products(&document, &selection);
        assert_eq!(
            products[0].modules,
            ["entry"],
            "an unbound target belongs to the default product"
        );
        assert_eq!(products[1].modules, ["entry"]);
    }

    #[test]
    fn an_absent_application_is_reported_without_inventing_fields() {
        let directory = tempfile::tempdir().unwrap();
        let mut diagnostics = Vec::new();
        let application = read_application(directory.path(), &mut diagnostics).unwrap();
        assert!(application.is_none());
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("AppScope/app.json5"));
    }

    #[test]
    fn the_application_projection_keeps_three_public_fields() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory.path().join("AppScope")).unwrap();
        fs::write(
            directory.path().join("AppScope/app.json5"),
            r#"{
                app: {
                    bundleName: 'com.example.demo',
                    versionName: '1.2.3',
                    versionCode: 7,
                    signingConfigs: [{ password: 'secret', certificate: './a.cer' }],
                },
            }"#,
        )
        .unwrap();
        let application = read_application(directory.path(), &mut Vec::new())
            .unwrap()
            .unwrap();
        assert_eq!(application.bundle_name.as_deref(), Some("com.example.demo"));
        assert_eq!(application.version_name.as_deref(), Some("1.2.3"));
        assert_eq!(application.version_code, Some(7));
    }

    #[test]
    fn a_package_without_a_name_keeps_the_field_null() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("oh-package.json5");
        // The DevEco project-root spelling: no name, only dependency lists.
        fs::write(
            &path,
            r#"{
                modelVersion: '26.0.0',
                description: 'Please describe the basic information.',
                version: '1.0.0',
                devDependencies: { '@ohos/hypium': '1.0.25' },
            }"#,
        )
        .unwrap();
        let package = read_package(&path, PackageSource::Root).unwrap().unwrap();
        assert_eq!(package.name, None, "no name is invented");
        assert_eq!(package.version.as_deref(), Some("1.0.0"));
        assert_eq!(package.source, PackageSource::Root);
        assert_eq!(package.dependencies.len(), 1);
    }

    #[test]
    fn a_package_keeps_declared_kinds_constraints_and_alias_forms() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("oh-package.json5");
        fs::write(
            &path,
            r#"{
                name: 'entry',
                version: '1.0.0',
                dependencies: { 'dayjs': '^1.11.11', 'alias': 'npm:real@^2.0.0' },
                devDependencies: { 'test-lib': '1.0.0' },
            }"#,
        )
        .unwrap();
        let package = read_package(&path, PackageSource::Module).unwrap().unwrap();
        assert_eq!(package.name.as_deref(), Some("entry"));
        assert_eq!(package.version.as_deref(), Some("1.0.0"));
        assert_eq!(package.source, PackageSource::Module);
        assert_eq!(package.dependencies.len(), 3);
        let alias = package
            .dependencies
            .iter()
            .find(|dependency| dependency.name == "alias")
            .unwrap();
        assert_eq!(alias.alias.as_deref(), Some("real"));
        assert_eq!(alias.constraint.as_deref(), Some("npm:real@^2.0.0"));
        assert_eq!(alias.kind, DependencyKind::Normal);
        let dev = package
            .dependencies
            .iter()
            .find(|dependency| dependency.name == "test-lib")
            .unwrap();
        assert_eq!(dev.kind, DependencyKind::Dev);
    }
}

#[cfg(test)]
mod graph_read_tests {
    use super::*;
    use std::fs;

    const PROFILE: &str = r#"{
        modules: [{ name: 'entry', srcPath: './entry', targets: [{ name: 'default' }] }],
    }"#;

    const ENTRY_PACKAGE: &str = r#"{
        name: 'entry',
        version: '1.0.0',
        dependencies: { dayjs: '^1.11.11' },
    }"#;

    const PROJECT_LOCK: &str = r#"{
        name: 'entry',
        version: '1.0.0',
        lockfileVersion: 3,
        requires: true,
        packages: {
            '': { name: 'entry', version: '1.0.0' },
            'oh_modules/dayjs': { version: '1.11.13', resolved: 'https://example.invalid/dayjs.tgz' },
        },
    }"#;

    const STORE_LOCK: &str = r#"{
        lockfileVersion: 1,
        packages: { dayjs: { version: '1.11.13' } },
    }"#;

    const DAYJS_PACKAGE: &str = r#"{ name: 'dayjs', version: '1.11.13' }"#;

    /// A project whose dependency inputs are present and readable.
    fn project() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir_all(root.join("entry/src/main")).unwrap();
        fs::write(root.join("build-profile.json5"), PROFILE).unwrap();
        fs::write(root.join("entry/oh-package.json5"), ENTRY_PACKAGE).unwrap();
        fs::write(
            root.join("entry/src/main/module.json5"),
            r#"{ module: { name: 'entry', type: 'entry' } }"#,
        )
        .unwrap();
        fs::write(root.join("entry/oh-package-lock.json5"), PROJECT_LOCK).unwrap();
        fs::create_dir_all(root.join("entry/oh_modules/dayjs")).unwrap();
        fs::write(
            root.join("entry/oh_modules/dayjs/oh-package.json5"),
            DAYJS_PACKAGE,
        )
        .unwrap();
        fs::create_dir_all(root.join("entry/oh_modules/.ohpm")).unwrap();
        fs::write(root.join("entry/oh_modules/.ohpm/lock.json5"), STORE_LOCK).unwrap();
        directory
    }

    fn is_dependency_input(path: &Path) -> bool {
        path.file_name()
            .is_some_and(|name| name == "oh-package-lock.json5" || name == "lock.json5")
            || path
                .components()
                .any(|component| component.as_os_str() == "oh_modules")
    }

    #[test]
    fn no_deps_performs_zero_lock_or_oh_modules_reads() {
        let directory = project();
        let root = directory.path().canonicalize().unwrap();
        let project = Project::load(root.clone()).unwrap();

        let mut reads = Vec::new();
        let document = project
            .metadata_with_reads(&[], &root, false, Some(&mut reads))
            .unwrap();
        assert!(document.resolve.is_none());
        // The recorder observes what the phase-1 projection consults, so an
        // empty dependency set is a measurement rather than an argument from a
        // reader that was never constructed.
        assert!(
            reads
                .iter()
                .any(|path| path.ends_with("build-profile.json5")),
            "the recorder must see the project manifest: {reads:?}"
        );
        assert!(
            reads.iter().any(|path| path.ends_with("oh-package.json5")),
            "the recorder must see the package manifests: {reads:?}"
        );
        assert!(
            reads.iter().all(|path| !is_dependency_input(path)),
            "--no-deps consulted a lock or oh_modules path: {reads:?}"
        );
    }

    #[test]
    fn the_default_run_reads_and_reports_the_graph() {
        let directory = project();
        let root = directory.path().canonicalize().unwrap();
        let project = Project::load(root.clone()).unwrap();

        let mut reads = Vec::new();
        let document = project
            .metadata_with_reads(&[], &root, true, Some(&mut reads))
            .unwrap();
        let resolve = document.resolve.expect("the default run builds a graph");
        assert!(resolve.complete, "{:?}", resolve.issues);
        let dependency_reads = reads
            .iter()
            .filter(|path| is_dependency_input(path))
            .count();
        assert!(
            dependency_reads > 0,
            "the default run must actually read lock/oh_modules evidence: {reads:?}"
        );
        assert!(
            reads
                .iter()
                .any(|path| path.ends_with("oh-package-lock.json5")),
            "the project lock is read: {reads:?}"
        );
        // The recorded evidences are each read once: one scope listing, one
        // project lock and one installed manifest.
        assert_eq!(
            dependency_reads, 3,
            "lock/oh_modules reads must be exactly the proved evidence: {reads:?}"
        );
        assert_eq!(
            reads
                .iter()
                .filter(|path| path.ends_with("oh-package-lock.json5"))
                .count(),
            1,
            "a lock is read once per scope, not once per edge: {reads:?}"
        );
        assert_eq!(
            reads
                .iter()
                .filter(|path| path.ends_with("dayjs/oh-package.json5"))
                .count(),
            1,
            "an installed manifest is read once, not once per edge: {reads:?}"
        );
        assert!(document.packages.iter().any(|package| {
            package.source == PackageSource::Installed && package.name.as_deref() == Some("dayjs")
        }));
    }
}
