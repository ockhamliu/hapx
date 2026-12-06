//! Pure unit tests for import, package, and SDK resolution (design §8.1, §12).
//!
//! Everything is built from explicit inputs: temporary fixture trees (never
//! user directories), an explicitly constructed [`ProjectModel`], and no
//! network, threads, or SDK installation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use arkts_lsp::index::memory::DirCache;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::{
    BUILTIN_SPECIFIERS, INDEX_NAMES, ImportResolution, ImportResolutionError, ModuleTarget,
    PackageIndex, RELATIVE_SUFFIXES, SdkModel, is_scoped_package, package_entry, resolve_import,
    unscoped,
};
use arkts_lsp::text::{LanguageKind, TextRange, path_to_uri};
use arkts_lsp_test_support::fixtures::{fixture_root_in, load_cases_in};

// ---------------------------------------------------------------- fixtures

/// A hermetic temporary directory used as a project root.
struct Fixture {
    temp: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture {
            temp: tempfile::tempdir().expect("tempdir"),
        }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    /// Write `rel` (creating parents) and return its absolute path.
    fn file(&self, rel: &str, contents: &str) -> PathBuf {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, contents).expect("write file");
        path
    }

    /// Create directory `rel` and return its absolute path.
    fn dir(&self, rel: &str) -> PathBuf {
        let path = self.root().join(rel);
        std::fs::create_dir_all(&path).expect("create dir");
        path
    }
}

fn module(name: &str, root: &Path) -> ModuleModel {
    ModuleModel {
        name: name.to_string(),
        root: root.to_path_buf(),
        source_root: root.join("src/main/ets"),
        language: LanguageKind::ArkTs,
        dependencies: BTreeMap::new(),
        oh_modules_roots: Vec::new(),
        sdk: None,
    }
}

fn project(root: &Path, modules: Vec<ModuleModel>) -> ProjectModel {
    ProjectModel {
        effective: Default::default(),
        root: root.to_path_buf(),
        workspace_uri: path_to_uri(root),
        modules,
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: String::new(),
    }
}

/// The standard fixture project: one `entry` module rooted at `<root>/entry`.
fn entry_project(fx: &Fixture) -> ProjectModel {
    let entry = fx.root().join("entry");
    project(fx.root(), vec![module("entry", &entry)])
}

/// `<root>/entry/src/main/ets/pages/Index.ets`, the importing file used by
/// (nearly) every case.
fn entry_file(project: &ProjectModel) -> PathBuf {
    project.root.join("entry/src/main/ets/pages/Index.ets")
}

fn specifier_range() -> TextRange {
    TextRange::new(0u32.into(), 1u32.into())
}

fn resolve(
    project: &ProjectModel,
    packages: &PackageIndex,
    specifier: &str,
) -> Result<ImportResolution, ImportResolutionError> {
    resolve_import(
        project,
        &SdkModel::empty(),
        packages,
        specifier,
        &entry_file(project),
        specifier_range(),
    )
}

fn resolve_with_sdk(
    project: &ProjectModel,
    sdk: &SdkModel,
    specifier: &str,
) -> Result<ImportResolution, ImportResolutionError> {
    resolve_import(
        project,
        sdk,
        &PackageIndex::scan(&[]),
        specifier,
        &entry_file(project),
        specifier_range(),
    )
}

fn no_packages() -> PackageIndex {
    PackageIndex::scan(&[])
}

/// The file targets of a resolution, in order. A relative specifier resolves
/// to files, so a directory target here is a bug in the resolver.
fn found(result: Result<ImportResolution, ImportResolutionError>) -> Vec<PathBuf> {
    match result {
        Ok(ImportResolution::Found(targets)) => targets
            .into_iter()
            .map(|target| match target {
                ModuleTarget::File(path) => path,
                ModuleTarget::Directory(path) => {
                    panic!(
                        "expected a file target, got the directory {}",
                        path.display()
                    )
                }
            })
            .collect(),
        other => panic!("expected Found, got {other:?}"),
    }
}

fn not_found(result: Result<ImportResolution, ImportResolutionError>) -> Vec<PathBuf> {
    match result {
        Ok(ImportResolution::NotFound(paths)) => paths,
        other => panic!("expected NotFound, got {other:?}"),
    }
}

/// The single typed target a package or SDK specifier resolves to.
fn target(result: Result<ImportResolution, ImportResolutionError>) -> ModuleTarget {
    match result {
        Ok(ImportResolution::Found(mut targets)) => {
            assert_eq!(
                targets.len(),
                1,
                "a package specifier resolves to exactly one target, got {targets:?}"
            );
            targets.pop().expect("one target")
        }
        other => panic!("expected a resolved target, got {other:?}"),
    }
}

fn error(result: Result<ImportResolution, ImportResolutionError>) -> String {
    match result {
        Err(err) => err.message,
        other => panic!("expected ImportResolutionError, got {other:?}"),
    }
}

/// The candidate list `resolve_import` must produce for a relative target.
fn expected_candidates(target: &Path) -> Vec<PathBuf> {
    let mut out = vec![target.to_path_buf()];
    out.extend(
        RELATIVE_SUFFIXES
            .iter()
            .map(|suffix| PathBuf::from(format!("{}{suffix}", target.display()))),
    );
    out.extend(INDEX_NAMES.iter().map(|index| target.join(index)));
    out
}

// ------------------------------------------------- relative specifier rules

#[test]
fn relative_extension_is_used_as_written() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    let helper = fx.file("entry/src/main/ets/pages/helper.ets", "export const x = 1;");
    assert_eq!(
        found(resolve(&project, &no_packages(), "./helper.ets")),
        vec![helper]
    );
}

#[test]
fn relative_candidates_follow_suffix_priority() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    let pages = fx.dir("entry/src/main/ets/pages");
    let ets = fx.file("entry/src/main/ets/pages/helper.ets", "");
    let ts = fx.file("entry/src/main/ets/pages/helper.ts", "");
    let d_ets = fx.file("entry/src/main/ets/pages/deep.d.ets", "");
    let d_ts = fx.file("entry/src/main/ets/pages/legacy.d.ts", "");
    // `Found` holds every existing candidate in priority order; the first is
    // the selected file.
    assert_eq!(
        found(resolve(&project, &no_packages(), "./helper")),
        vec![ets.clone(), ts.clone()]
    );
    assert_eq!(
        found(resolve(&project, &no_packages(), "./deep")),
        vec![d_ets.clone()]
    );
    assert_eq!(
        found(resolve(&project, &no_packages(), "./legacy")),
        vec![d_ts.clone()]
    );
    assert_ne!(ets, ts);
    assert_ne!(d_ets, d_ts);
    assert!(pages.is_dir());
}

#[test]
fn relative_exact_name_beats_suffixed_candidates() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    // A declaration-ish file with no source extension, e.g. a hand-written
    // module without a suffix.
    let exact = fx.file("entry/src/main/ets/pages/helper", "export const x = 1;");
    let suffixed = fx.file("entry/src/main/ets/pages/helper.ets", "");
    assert_eq!(
        found(resolve(&project, &no_packages(), "./helper")),
        vec![exact, suffixed]
    );
}

#[test]
fn relative_directory_index_resolves() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    let index_ets = fx.file("entry/src/main/ets/pages/feature/index.ets", "");
    assert_eq!(
        found(resolve(&project, &no_packages(), "./feature")),
        vec![index_ets]
    );

    let fx_ts = Fixture::new();
    let project_ts = entry_project(&fx_ts);
    let index_ts = fx_ts.file("entry/src/main/ets/pages/feature/index.ts", "");
    assert_eq!(
        found(resolve(&project_ts, &no_packages(), "./feature")),
        vec![index_ts]
    );
}

#[test]
fn relative_directory_without_index_reports_candidates() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    fx.file("entry/src/main/ets/pages/feature/helper.ets", "");
    let target = fx.root().join("entry/src/main/ets/pages/feature");
    let candidates = not_found(resolve(&project, &no_packages(), "./feature"));
    assert_eq!(candidates, expected_candidates(&target));
    assert_eq!(
        candidates.len(),
        1 + RELATIVE_SUFFIXES.len() + INDEX_NAMES.len()
    );
    assert_eq!(candidates[0], target);
}

#[test]
fn relative_missing_file_reports_candidates() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    let target = fx.root().join("entry/src/main/ets/pages/gone");
    let candidates = not_found(resolve(&project, &no_packages(), "./gone"));
    assert_eq!(candidates, expected_candidates(&target));
}

#[test]
fn relative_parent_and_dot_specifiers_resolve() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    let helper = fx.file("entry/src/main/ets/helper.ets", "");
    let ets_index = fx.file("entry/src/main/ets/index.ets", "");
    let pages_index = fx.file("entry/src/main/ets/pages/index.ets", "");
    assert_eq!(
        found(resolve(&project, &no_packages(), "../helper")),
        vec![helper]
    );
    // `.` and `..` resolve like their `./`-prefixed forms.
    assert_eq!(
        found(resolve(&project, &no_packages(), ".")),
        vec![pages_index]
    );
    assert_eq!(
        found(resolve(&project, &no_packages(), "..")),
        vec![ets_index]
    );
}

#[test]
fn relative_import_may_reach_the_project_root() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    // `entry/src/main/ets/pages` -> five levels up is the project root.
    let root_file = fx.file("shared.ets", "");
    assert_eq!(
        found(resolve(&project, &no_packages(), "../../../../../shared")),
        vec![root_file]
    );
}

#[test]
fn relative_import_escaping_the_project_is_an_error() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    let message = error(resolve(
        &project,
        &no_packages(),
        "../../../../../../outside/util",
    ));
    assert!(message.contains("escapes the project root"), "{message}");
    assert!(message.contains("outside/util"), "{message}");
}

/// An SDK declaration's relative import is bounded on **both** sides: the
/// importing file and the target must be SDK-owned. A one-sided (importer-only)
/// bound makes a declaration a key to the filesystem.
#[test]
fn sdk_declaration_escaping_its_roots_is_an_error() {
    let fx = Fixture::new();
    let proj_root = fx.dir("proj");
    let project = project(&proj_root, vec![module("entry", &proj_root.join("entry"))]);
    let decl = fx.file("sdk/default/openharmony/ets/api/@ohos.probe.d.ts", "");
    // Five levels up from `.../openharmony/ets/api` is the fixture root, so the
    // target lands outside both the declaration trees and the project root. The
    // file really exists, so only the containment bound can reject it.
    let target = fx.file("outside/util.ets", "export const X = 1;\n");
    assert!(target.is_file());
    // The SDK sees both sibling declaration roots, so it is built after the
    // fixture tree exists.
    let sdk = SdkModel::new(fx.root().join("sdk/default"));
    assert!(sdk.owns_declaration_path(&decl));
    assert!(!sdk.owns_declaration_path(&target));
    let message = error(resolve_import(
        &project,
        &sdk,
        &no_packages(),
        "../../../../../outside/util",
        &decl,
        specifier_range(),
    ));
    assert!(message.contains("escapes the project root"), "{message}");
}

/// An SDK declaration may cross between the platform's own sibling roots: the
/// two-sided bound exempts a target that is itself SDK-owned.
#[test]
fn sdk_declaration_may_cross_its_sibling_roots() {
    let fx = Fixture::new();
    let proj_root = fx.dir("proj");
    let project = project(&proj_root, vec![module("entry", &proj_root.join("entry"))]);
    let decl = fx.file("sdk/default/openharmony/ets/api/@ohos.probe.d.ts", "");
    let target = fx.file(
        "sdk/default/hms/ets/api/@hms.fake.d.ets",
        "export declare const fake: number;\n",
    );
    let sdk = SdkModel::new(fx.root().join("sdk/default"));
    // The precondition that makes this test meaningful: both sides are owned by
    // the same SDK even though they live under different declaration roots.
    assert!(sdk.owns_declaration_path(&decl));
    assert!(sdk.owns_declaration_path(&target));
    assert_eq!(
        found(resolve_import(
            &project,
            &sdk,
            &no_packages(),
            "../../../hms/ets/api/@hms.fake",
            &decl,
            specifier_range(),
        )),
        vec![target]
    );
}

#[test]
fn absolute_and_empty_specifiers_are_errors() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    let message = error(resolve(&project, &no_packages(), "/etc/passwd"));
    assert!(message.contains("absolute import specifier"), "{message}");
    assert_eq!(
        error(resolve(&project, &no_packages(), "")),
        "empty import specifier"
    );
}

#[test]
fn relative_import_outside_any_module_is_an_error() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    let outside = fx.file("entry/src/main/resources/base/element.ets", "");
    assert!(outside.is_file());
    let err = resolve_import(
        &project,
        &SdkModel::empty(),
        &no_packages(),
        "./other",
        &outside,
        specifier_range(),
    )
    .expect_err("file outside every module source root must be rejected");
    assert!(err.message.contains("does not belong to any module"));
}

#[test]
fn relative_import_uses_the_deepest_matching_module() {
    let fx = Fixture::new();
    let entry = fx.root().join("entry");
    let generated = entry.join("src/main/ets/generated");
    let project = project(
        fx.root(),
        vec![
            module("entry", &entry),
            ModuleModel {
                name: "generated".to_string(),
                root: generated.clone(),
                source_root: generated.clone(),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            },
        ],
    );
    let helper = fx.file("entry/src/main/ets/generated/helper.ets", "");
    let from = generated.join("Index.ets");
    let resolution = resolve_import(
        &project,
        &SdkModel::empty(),
        &no_packages(),
        "./helper",
        &from,
        specifier_range(),
    )
    .expect("resolves inside the nested module");
    assert_eq!(
        resolution,
        ImportResolution::Found(vec![ModuleTarget::File(helper)])
    );
}

#[test]
fn relative_resolution_is_deterministic() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    fx.file("entry/src/main/ets/pages/helper.ets", "");
    for specifier in ["./helper", "./missing"] {
        let first = resolve(&project, &no_packages(), specifier);
        let second = resolve(&project, &no_packages(), specifier);
        assert_eq!(first, second);
    }
}

// ----------------------------------------------------------- package lookups

#[test]
fn package_missing_is_not_found_without_candidates() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    let packages = PackageIndex::scan(&[fx.root().join("entry/oh_modules")]);
    assert_eq!(
        not_found(resolve(&project, &packages, "not-installed")),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        not_found(resolve(&project, &packages, "@scope/nope")),
        Vec::<PathBuf>::new()
    );
}

#[test]
fn package_from_oh_modules_resolves_to_its_directory() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    let root = fx.dir("entry/oh_modules");
    let plain = fx.file("entry/oh_modules/some-lib/index.d.ets", "");
    let scoped = fx.file("entry/oh_modules/@scope/pkg/index.d.ets", "");
    let packages = PackageIndex::scan(&[root]);
    assert_eq!(
        target(resolve(&project, &packages, "some-lib")),
        ModuleTarget::Directory(plain.parent().unwrap().to_path_buf())
    );
    assert_eq!(
        target(resolve(&project, &packages, "@scope/pkg")),
        ModuleTarget::Directory(scoped.parent().unwrap().to_path_buf())
    );
}

#[test]
fn package_entry_reads_oh_package_main() {
    let fx = Fixture::new();
    let dir = fx.dir("oh_modules/with-main");
    let entry = fx.file(
        "oh_modules/with-main/src/Index.ets",
        "export const x = 1;\n",
    );
    // JSON5: comments and a trailing comma are legal, so the manifest proves
    // the json5 crate is used rather than a strict JSON parser.
    fx.file(
        "oh_modules/with-main/oh-package.json5",
        "{\n  // package manifest\n  name: 'with-main',\n  main: './src/Index.ets',\n}\n",
    );
    assert_eq!(package_entry(&dir), Some(entry));
}

#[test]
fn package_entry_resolves_main_stem_and_directory() {
    let fx = Fixture::new();
    // `main` without an extension resolves through the file-suffix ladder.
    let stem_dir = fx.dir("oh_modules/stem-main");
    let stem = fx.file("oh_modules/stem-main/lib/entry.ets", "");
    fx.file(
        "oh_modules/stem-main/oh-package.json5",
        "{ main: './lib/entry' }\n",
    );
    assert_eq!(package_entry(&stem_dir), Some(stem));

    // `main` naming a directory resolves through the index ladder.
    let dir_main = fx.dir("oh_modules/dir-main");
    let index = fx.file("oh_modules/dir-main/lib/index.d.ets", "");
    fx.file(
        "oh_modules/dir-main/oh-package.json5",
        "{ main: './lib' }\n",
    );
    assert_eq!(package_entry(&dir_main), Some(index));
}

#[test]
fn package_entry_falls_back_to_index_when_main_is_unusable() {
    let cases: &[(&str, Option<&str>)] = &[
        // No manifest at all.
        ("no-manifest", None),
        // Manifest without a `main` field.
        ("no-main", Some("{ name: 'no-main' }\n")),
        // Empty `main` is unusable.
        ("empty-main", Some("{ main: '   ' }\n")),
        // `main` naming a file that does not exist.
        ("missing-target", Some("{ main: './nope/Index.ets' }\n")),
    ];
    for (name, manifest) in cases {
        let fx = Fixture::new();
        let dir = fx.dir(&format!("oh_modules/{name}"));
        let index = fx.file(&format!("oh_modules/{name}/index.ets"), "");
        if let Some(text) = manifest {
            fx.file(&format!("oh_modules/{name}/oh-package.json5"), text);
        }
        assert_eq!(package_entry(&dir), Some(index), "case {name}");
    }

    // A manifest whose `main` cannot be typed at all is a **corrupt** manifest:
    // the declaration is refused as a fact and the package does not fall back
    // to another entry.
    {
        let fx = Fixture::new();
        let dir = fx.dir("oh_modules/non-string-main");
        fx.file("oh_modules/non-string-main/index.ets", "");
        fx.file(
            "oh_modules/non-string-main/oh-package.json5",
            "{ main: ['a'] }\n",
        );
        assert_eq!(package_entry(&dir), None);
    }

    // A `main` that escapes the package (a `..` path or an absolute spelling)
    // is **clamped**: the declared entry is refused and reported, so the
    // package does not silently answer with a different file. DevEco 26.0.0.851
    // accepts such an entry; hapx is deliberately stricter here (documented
    // divergence, ).
    for (name, manifest) in [
        ("escaping-main", "{ main: '../outside.ets' }\n"),
        ("absolute-main", "{ main: '/tmp/Index.ets' }\n"),
    ] {
        let fx = Fixture::new();
        let dir = fx.dir(&format!("oh_modules/{name}"));
        fx.file(&format!("oh_modules/{name}/index.ets"), "");
        fx.file(&format!("oh_modules/{name}/oh-package.json5"), manifest);
        assert_eq!(package_entry(&dir), None, "case {name}");
    }
}

#[test]
fn package_entry_normalizes_a_lexically_noisy_directory() {
    let fx = Fixture::new();
    let entry = fx.file(
        "oh_modules/with-main/src/Index.ets",
        "export const x = 1;\n",
    );
    // An index file exists too: the `main` entry must still win.
    fx.file("oh_modules/with-main/index.ets", "export const x = 0;\n");
    fx.file(
        "oh_modules/with-main/oh-package.json5",
        "{ main: './src/Index.ets' }\n",
    );
    // A directory argument carrying lexical noise (`other/..`) still names the
    // package, so `main` must be honored rather than silently rejected by the
    // out-of-package guard and falling back to the index probe.
    fx.dir("oh_modules/other");
    let noisy = fx.root().join("oh_modules/other/../with-main");
    assert_eq!(package_entry(&noisy), Some(entry));
}

#[test]
fn package_entry_refuses_a_malformed_manifest() {
    let fx = Fixture::new();
    let dir = fx.dir("oh_modules/broken");
    // An index candidate exists, and it must **not** be used: a present but
    // unreadable manifest is an entry fact, not "declares no entry".
    fx.file("oh_modules/broken/index.d.ets", "");
    fx.file(
        "oh_modules/broken/oh-package.json5",
        "{ main: './src/Index.ets', \n", // unterminated object
    );
    assert_eq!(package_entry(&dir), None);
}

#[test]
fn package_entry_without_any_entry_does_not_resolve() {
    let fx = Fixture::new();
    let dir = fx.dir("oh_modules/empty-package");
    fx.file(
        "oh_modules/empty-package/oh-package.json5",
        "{ main: './missing.ets' }\n",
    );
    assert_eq!(package_entry(&dir), None);
    assert_eq!(package_entry(&fx.root().join("oh_modules/absent")), None);
}

/// The `main` boundary is a *lexical* containment check: the normalized target
/// must stay inside the normalized package directory. Noise that normalizes
/// back inside is accepted (`sub/../lib`, an absolute spelling of the package's
/// own file); anything that normalizes outside is unusable and takes the index
/// ladder.
#[test]
fn package_entry_applies_lexical_containment_to_main() {
    let fx = Fixture::new();
    let dir = fx.dir("oh_modules/lexical-main");
    let entry = fx.file(
        "oh_modules/lexical-main/lib/Index.ets",
        "export const x = 1;\n",
    );
    let index = fx.file("oh_modules/lexical-main/index.ets", "export const x = 0;\n");

    // Lexical noise that stays inside resolves to the same file.
    fx.file(
        "oh_modules/lexical-main/oh-package.json5",
        "{ main: './sub/../lib/Index.ets' }\n",
    );
    assert_eq!(package_entry(&dir), Some(entry.clone()));

    // An absolute spelling of a path *inside* the package is the same target:
    // the check is containment, not the spelling.
    fx.file(
        "oh_modules/lexical-main/oh-package.json5",
        &format!(
            "{{ main: '{}' }}\n",
            entry.display().to_string().replace('\\', "\\\\")
        ),
    );
    assert_eq!(package_entry(&dir), Some(entry.clone()));

    // `..` that normalizes outside the package is refused, even when the named
    // file exists: the package does not fall back to a different entry, so an
    // escaping declaration cannot silently answer with the index. (DevEco
    // accepts the escape; hapx clamps — documented divergence.)
    let outside = fx.file("oh_modules/outside.ets", "export const x = 2;\n");
    assert!(outside.starts_with(fx.root().join("oh_modules")));
    fx.file(
        "oh_modules/lexical-main/oh-package.json5",
        "{ main: './lib/../../outside.ets' }\n",
    );
    assert_eq!(package_entry(&dir), None);
    let _ = index;
}

/// Symlinks: `main` is resolved with the lexical spelling (the returned path is
/// the one inside the package directory) and never canonicalized, matching the
/// resolver's lexical module identity. A symlink may therefore name content
/// outside the package; the identity handed to the module graph stays inside
/// it. A package directory that is itself a symlink (the ohpm shared-store
/// layout) keeps working, precisely because nothing is canonicalized.
#[cfg(unix)]
#[test]
fn package_entry_keeps_the_lexical_main_spelling_through_symlinks() {
    use std::os::unix::fs::symlink;

    let fx = Fixture::new();
    let dir = fx.dir("oh_modules/linked-main");
    let target = fx.file("outside/real.ets", "export const outside = 1;\n");
    let link = dir.join("link.ets");
    symlink(&target, &link).expect("symlink");
    fx.file(
        "oh_modules/linked-main/oh-package.json5",
        "{ main: './link.ets' }\n",
    );

    let entry = package_entry(&dir).expect("the symlinked main resolves");
    assert_eq!(
        entry, link,
        "the resolved identity is the lexical path, not the link target"
    );
    assert!(
        entry.starts_with(&dir),
        "the returned path stays lexically inside the package directory"
    );
    assert_eq!(
        std::fs::read_to_string(&entry).expect("the link target is readable"),
        "export const outside = 1;\n",
        "symlinks are followed when the file is read, like everywhere in the resolver"
    );

    // A directory symlink pointing outside: the in-package spelling is what
    // resolves (`<pkg>/linkdir/index.ets`), never the canonical target.
    let outside_dir = fx.dir("outside/pkg");
    fx.file("outside/pkg/index.ets", "export const linked = 1;\n");
    symlink(&outside_dir, dir.join("linkdir")).expect("dir symlink");
    fx.file(
        "oh_modules/linked-main/oh-package.json5",
        "{ main: './linkdir' }\n",
    );
    assert_eq!(package_entry(&dir), Some(dir.join("linkdir/index.ets")));

    // The ohpm shared-store shape: the *package directory itself* is a
    // symlink into a store. The index ladder answers under the package
    // spelling, so rejecting symlinks would break installed packages.
    let store = fx.dir("store/linked-package");
    fx.file(
        "store/linked-package/index.ets",
        "export const stored = 1;\n",
    );
    let package_link = fx.root().join("oh_modules/from-store");
    symlink(&store, &package_link).expect("package symlink");
    assert_eq!(
        package_entry(&package_link),
        Some(package_link.join("index.ets"))
    );
}

/// A dangling symlink, a self-referential one, and a two-link cycle are all
/// simply "not a file": `main` naming one is unusable and the index ladder
/// answers, without panicking and without recursion.
#[cfg(unix)]
#[test]
fn package_entry_treats_symlink_loops_as_unusable_main() {
    use std::os::unix::fs::symlink;

    fn dangling(dir: &Path) {
        symlink(dir.join("absent.ets"), dir.join("dangling.ets")).expect("symlink");
    }
    fn self_loop(dir: &Path) {
        symlink(dir.join("self.ets"), dir.join("self.ets")).expect("symlink");
    }
    fn two_link_cycle(dir: &Path) {
        symlink(dir.join("pong.ets"), dir.join("ping.ets")).expect("symlink");
        symlink(dir.join("ping.ets"), dir.join("pong.ets")).expect("symlink");
    }

    for (name, main, make_link) in [
        ("dangling", "./dangling.ets", dangling as fn(&Path)),
        ("self-loop", "./self.ets", self_loop),
        ("two-link-cycle", "./ping.ets", two_link_cycle),
    ] {
        let fx = Fixture::new();
        let dir = fx.dir(&format!("oh_modules/{name}"));
        let index = fx.file(&format!("oh_modules/{name}/index.ets"), "");
        make_link(&dir);
        fx.file(
            &format!("oh_modules/{name}/oh-package.json5"),
            &format!("{{ main: '{main}' }}\n"),
        );
        assert_eq!(package_entry(&dir), Some(index), "case {name}");

        // Without an index file the package does not resolve at all.
        let fx = Fixture::new();
        let dir = fx.dir(&format!("oh_modules/{name}-bare"));
        make_link(&dir);
        fx.file(
            &format!("oh_modules/{name}-bare/oh-package.json5"),
            &format!("{{ main: '{main}' }}\n"),
        );
        assert_eq!(package_entry(&dir), None, "case {name}-bare");
    }
}

#[test]
fn builtin_specifier_is_recognized_last() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    for specifier in BUILTIN_SPECIFIERS {
        assert_eq!(
            resolve(&project, &no_packages(), specifier),
            Ok(ImportResolution::Builtin)
        );
    }
    // An installed package with the same name still wins over the builtin.
    let root = fx.dir("entry/oh_modules");
    fx.file("entry/oh_modules/arkts/index.d.ets", "");
    let packages = PackageIndex::scan(std::slice::from_ref(&root));
    assert_eq!(
        target(resolve(&project, &packages, "arkts")),
        ModuleTarget::Directory(root.join("arkts"))
    );
}

#[test]
fn sdk_package_wins_over_installed_package() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    let root = fx.dir("entry/oh_modules");
    fx.file("entry/oh_modules/@ohos.fake/index.d.ets", "");
    let sdk_file = fx.file("sdk/ets/api/@ohos.fake.d.ts", "");
    let sdk = SdkModel::new(fx.root().join("sdk"));
    let packages = PackageIndex::scan(&[root]);
    assert_eq!(
        resolve_import(
            &project,
            &sdk,
            &packages,
            "@ohos.fake",
            &entry_file(&project),
            specifier_range()
        ),
        Ok(ImportResolution::Found(vec![ModuleTarget::File(sdk_file)])),
        "the declaration wins over the same-named installed package directory"
    );
}

// ------------------------------------------------------------- SDK indexing

#[test]
fn sdk_missing_or_non_directory_root_is_empty() {
    let fx = Fixture::new();
    let missing = SdkModel::new(fx.root().join("no-sdk"));
    assert!(!missing.is_available());
    assert_eq!(missing.identity(), "");
    assert!(missing.packages().is_empty());
    assert_eq!(missing.root, fx.root().join("no-sdk"));

    let file = fx.file("sdk-file", "");
    let not_a_dir = SdkModel::new(file.clone());
    assert!(!not_a_dir.is_available());
    assert_eq!(not_a_dir.root, file);
}

#[test]
fn sdk_indexes_api_component_top_level_and_kits() {
    let fx = Fixture::new();
    let api = fx.file("sdk/ets/api/@ohos.fake.d.ts", "");
    let api_ets = fx.file("sdk/ets/api/@ohos.other.d.ets", "");
    let component = fx.file("sdk/ets/component/common.d.ts", "");
    let global = fx.file("sdk/ets/global.d.ts", "");
    let kit = fx.file("sdk/ets/kits/@kit.FakeKit.d.ts", "");
    let kit_dir = fx.file("sdk/ets/kits/FakeDir/index.d.ets", "");
    let bare_dir = fx.dir("sdk/ets/kits/FakeBare");
    fx.file("sdk/ets/kits/FakeBare/readme.txt", "");
    fx.file("sdk/ets/notdecl.json", "");
    fx.file("sdk/ets/api/@internal/deep.d.ts", "");

    let sdk = SdkModel::new(fx.root().join("sdk"));
    assert!(sdk.is_available());
    assert_eq!(
        sdk.packages(),
        vec![
            "@kit.FakeKit",
            "@ohos.fake",
            "@ohos.other",
            "FakeBare",
            "FakeDir",
            "common",
            "global",
        ]
    );
    assert_eq!(sdk.resolve_package("@ohos.fake"), Some(&api));
    assert_eq!(sdk.resolve_package("@ohos.other"), Some(&api_ets));
    assert_eq!(sdk.resolve_package("@kit.FakeKit"), Some(&kit));
    assert_eq!(sdk.resolve_package("FakeDir"), Some(&kit_dir));
    assert_eq!(sdk.resolve_package("FakeBare"), Some(&bare_dir));
    assert_eq!(sdk.resolve_package("common"), Some(&component));
    assert_eq!(sdk.resolve_package("global"), Some(&global));
    // `api/` is never walked recursively.
    assert_eq!(sdk.resolve_package("deep"), None);
    assert_eq!(sdk.resolve_package("@internal"), None);
    assert_eq!(sdk.resolve_package("notdecl"), None);
}

/// The kind of an SDK package is decided while the listing is read, and it
/// travels with the target: a declaration is a [`ModuleTarget::File`], a
/// directory-based kit with no index declaration is a
/// [`ModuleTarget::Directory`]. No consumer has to probe the path to find out
/// (`docs/arkts-lsp-design.md`).
#[test]
fn sdk_targets_state_whether_they_are_files_or_directories() {
    let fx = Fixture::new();
    let api = fx.file("sdk/ets/api/@ohos.fake.d.ts", "");
    let kit = fx.file("sdk/ets/kits/@kit.FakeKit.d.ts", "");
    let kit_dir = fx.file("sdk/ets/kits/FakeDir/index.d.ets", "");
    let bare_dir = fx.dir("sdk/ets/kits/FakeBare");
    let sdk = SdkModel::new(fx.root().join("sdk"));
    assert_eq!(
        sdk.resolve_target("@ohos.fake"),
        Some(&ModuleTarget::File(api))
    );
    assert_eq!(
        sdk.resolve_target("@kit.FakeKit"),
        Some(&ModuleTarget::File(kit))
    );
    assert_eq!(
        sdk.resolve_target("FakeDir"),
        Some(&ModuleTarget::File(kit_dir))
    );
    assert_eq!(
        sdk.resolve_target("FakeBare"),
        Some(&ModuleTarget::Directory(bare_dir.clone())),
        "a kit directory with no index declaration is a directory target, not a file"
    );
    assert_eq!(sdk.resolve_target("@ohos.notThere"), None);
    // The raw accessor still reports the path the model indexed.
    assert_eq!(sdk.resolve_package("FakeBare"), Some(&bare_dir));
}

/// The model keeps the subroot it indexed, so a later stage (the ambient
/// bootstrap) can find `component/` and the top-level declarations without
/// re-deriving the layout from the root.
#[test]
fn sdk_exposes_the_declaration_subroot_it_indexed() {
    let fx = Fixture::new();
    fx.file("sdk/ets/api/@ohos.fake.d.ts", "");
    let sdk = SdkModel::new(fx.root().join("sdk"));
    let subroot = fx.root().join("sdk/ets");
    assert_eq!(sdk.declaration_subroot(), Some(subroot.as_path()));

    let nested = Fixture::new();
    nested.file("sdk/openharmony/ets/api/@ohos.fake.d.ts", "");
    let sdk = SdkModel::new(nested.root().join("sdk"));
    let subroot = nested.root().join("sdk/openharmony/ets");
    assert_eq!(sdk.declaration_subroot(), Some(subroot.as_path()));

    assert_eq!(SdkModel::empty().declaration_subroot(), None);
    let none = Fixture::new();
    none.dir("sdk/ets-not-a-subroot");
    assert_eq!(
        SdkModel::new(none.root().join("sdk")).declaration_subroot(),
        None,
        "a root without an accepted subroot exposes none"
    );
}

#[test]
fn sdk_prefers_the_most_specific_subroot() {
    let fx = Fixture::new();
    let inner = fx.file("sdk/openharmony/ets/api/@ohos.inner.d.ts", "");
    fx.file("sdk/ets/api/@ohos.outer.d.ts", "");
    let sdk = SdkModel::new(fx.root().join("sdk"));
    assert_eq!(sdk.packages(), vec!["@ohos.inner"]);
    assert_eq!(sdk.resolve_package("@ohos.inner"), Some(&inner));
    assert_eq!(sdk.resolve_package("@ohos.outer"), None);

    // `<root>/ets` is used when the nested subroots are absent.
    let fx_ets = Fixture::new();
    let ets = fx_ets.file("sdk/ets/api/@ohos.outer.d.ts", "");
    let sdk_ets = SdkModel::new(fx_ets.root().join("sdk"));
    assert_eq!(sdk_ets.resolve_package("@ohos.outer"), Some(&ets));

    // `<root>/openharmony` alone still exposes its `ets` tree.
    let fx_oh = Fixture::new();
    let nested = fx_oh.file("sdk/openharmony/ets/api/@ohos.nested.d.ts", "");
    let sdk_oh = SdkModel::new(fx_oh.root().join("sdk"));
    assert_eq!(sdk_oh.resolve_package("@ohos.nested"), Some(&nested));
}

#[test]
fn sdk_identity_depends_on_root_spelling_and_packages() {
    let fx = Fixture::new();
    fx.file("a/sdk/ets/api/@ohos.one.d.ts", "");
    fx.file("b/sdk/ets/api/@ohos.two.d.ts", "");
    fx.file("c/sdk/ets/api/@ohos.one.d.ts", "");
    fx.file("d/sdk/ets/api/@ohos.one.d.ts", "");
    let a = SdkModel::new(fx.root().join("a/sdk"));
    let b = SdkModel::new(fx.root().join("b/sdk"));
    let c = SdkModel::new(fx.root().join("c/sdk"));
    let d = SdkModel::new(fx.root().join("d/sdk"));
    // Same basename, different declarations -> different identity.
    assert_ne!(a.identity(), b.identity());
    // Same basename and same packages, but two *different* declaration roots ->
    // still a different identity: the digest covers the declaration-root
    // surface (each root's spelling and completeness), not only the merged
    // package table ( identity contract).
    assert_ne!(c.identity(), d.identity());
    // The same root regenerated is stable.
    assert_eq!(
        c.identity(),
        SdkModel::new(fx.root().join("c/sdk")).identity()
    );
    assert!(a.identity().starts_with("sdk:"));
}

/// R5-CHECK-SDK-AVAILABILITY-LIE: this test used to pin the **old** meaning of
/// `is_available()` — "the root path exists" — by name and by assertion. An
/// available SDK is one whose scan indexed a package: a root that is a
/// directory but declares nothing declares no environment to resolve against,
/// and every caller that treats availability as "the API-gated rules ran" would
/// otherwise report a clean project over an SDK the model never read.
///
/// The two directions are both pinned, so a revert to either half of the old
/// lie fails here: availability must be false while the root really is a
/// directory ([`SdkModel::root_is_dir`]), and the identity stays a cache key
/// rather than becoming an availability flag.
#[test]
fn sdk_root_without_declarations_is_not_available() {
    let fx = Fixture::new();
    fx.dir("sdk/ets");
    let sdk = SdkModel::new(fx.root().join("sdk"));
    assert!(
        !sdk.is_available(),
        "a root that declares no package is not an available SDK"
    );
    assert!(
        sdk.root_is_dir(),
        "even though the root is a real, readable directory"
    );
    assert!(sdk.packages().is_empty());
    assert!(
        !sdk.identity().is_empty(),
        "identity is still the root's name plus the package digest, not an availability flag"
    );
}

#[test]
fn sdk_packages_resolve_through_imports() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    let ohos = fx.file("sdk/ets/api/@ohos.fake.d.ts", "");
    let kit = fx.file("sdk/ets/kits/@kit.FakeKit.d.ts", "");
    let sdk = SdkModel::new(fx.root().join("sdk"));
    assert_eq!(
        resolve_with_sdk(&project, &sdk, "@ohos.fake"),
        Ok(ImportResolution::Found(vec![ModuleTarget::File(ohos)]))
    );
    assert_eq!(
        resolve_with_sdk(&project, &sdk, "@kit.FakeKit"),
        Ok(ImportResolution::Found(vec![ModuleTarget::File(kit)]))
    );
    // An SDK-shaped name the SDK does not declare is not a package, and has no
    // candidate path to suggest.
    assert_eq!(
        not_found(resolve_with_sdk(&project, &sdk, "@ohos.notThere")),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        not_found(resolve_with_sdk(&project, &sdk, "@kit.NotAKit")),
        Vec::<PathBuf>::new()
    );
    // Without an SDK the same specifier stays unresolved.
    assert_eq!(
        not_found(resolve(&project, &no_packages(), "@ohos.fake")),
        Vec::<PathBuf>::new()
    );
}

// ----------------------------------------------------------- package index

/// Build the standard `oh_modules` layout used by the package tests.
fn oh_modules_fixture(fx: &Fixture) -> PathBuf {
    fx.file("oh_modules/some-lib/index.d.ets", "");
    fx.file("oh_modules/some-lib/ets/nested/deep.ets", "");
    fx.file("oh_modules/@scope/pkg/index.d.ets", "");
    fx.file("oh_modules/some-lib+1.0.0/some-lib/index.d.ets", "");
    fx.file("oh_modules/direct+2.0.0/index.d.ets", "");
    fx.file(
        "oh_modules/@ohos+hypium@1.0.0/oh_modules/@ohos/hypium/index.d.ets",
        "",
    );
    fx.file(
        "oh_modules/.ohpm/@ohos+store@1.0.0/oh_modules/@ohos/store/index.d.ets",
        "",
    );
    fx.file("oh_modules/stray.txt", "");
    fx.dir("oh_modules")
}

#[test]
fn package_scan_handles_plain_scoped_and_ohpm_layouts() {
    let fx = Fixture::new();
    let root = oh_modules_fixture(&fx);
    let index = PackageIndex::scan(std::slice::from_ref(&root));
    assert_eq!(index.roots, vec![root.clone()]);
    // Plain, scoped, `+`-container (nested and direct), and `oh_modules`-nested
    // ohpm layouts are all flattened to names.
    assert_eq!(
        index.names(),
        vec!["@ohos/hypium", "@scope/pkg", "direct", "some-lib",]
    );
    assert_eq!(index.len(), 4);
    assert!(!index.is_empty());
    assert_eq!(index.resolve("some-lib"), Some(&root.join("some-lib")));
    assert_eq!(index.resolve("@scope/pkg"), Some(&root.join("@scope/pkg")));
    assert!(
        index.resolve("some-lib+1.0.0").is_none(),
        "the version suffix is not part of the package name"
    );
    // The nested `some-lib+1.0.0/some-lib` child was seen first (sorted order:
    // `some-lib` < `some-lib+1.0.0`), so the plain directory wins.
    assert_eq!(
        index.resolve("direct"),
        Some(&root.join("direct+2.0.0")),
        "a container holding the declarations itself is the package dir"
    );
    assert_eq!(
        index.resolve("@ohos/hypium"),
        Some(&root.join("@ohos+hypium@1.0.0/oh_modules/@ohos/hypium"))
    );
    // Hidden `.ohpm` store and non-directory entries are ignored.
    assert_eq!(index.resolve("@ohos/store"), None);
    assert_eq!(index.resolve("stray.txt"), None);
    // Children of a plain package are not packages themselves.
    assert_eq!(index.resolve("nested"), None);
    assert_eq!(index.resolve("deep"), None);
}

#[test]
fn package_scan_prefers_the_nested_child_of_a_container() {
    let fx = Fixture::new();
    fx.file("oh_modules/nested+1.0.0/nested/index.d.ets", "");
    fx.file("oh_modules/nested+1.0.0/README.md", "");
    let root = fx.dir("oh_modules");
    let index = PackageIndex::scan(std::slice::from_ref(&root));
    assert_eq!(
        index.resolve("nested"),
        Some(&root.join("nested+1.0.0/nested"))
    );
}

#[test]
fn package_scan_is_deterministic_and_first_root_wins() {
    let fx = Fixture::new();
    fx.file("first/dup/index.d.ets", "");
    fx.file("first/only-first/index.d.ets", "");
    fx.file("second/dup/index.d.ets", "");
    fx.file("second/only-second/index.d.ets", "");
    let first = fx.root().join("first");
    let second = fx.root().join("second");
    let index = PackageIndex::scan(&[first.clone(), second.clone()]);
    assert_eq!(index.resolve("dup"), Some(&first.join("dup")));
    assert_eq!(
        index.resolve("only-second"),
        Some(&second.join("only-second"))
    );
    assert_eq!(
        index,
        PackageIndex::scan(&[first, second]),
        "scanning is a pure function of the roots"
    );
}

#[test]
fn package_scan_tolerates_missing_roots() {
    let fx = Fixture::new();
    let missing = fx.root().join("nope/oh_modules");
    let index = PackageIndex::scan(std::slice::from_ref(&missing));
    assert!(index.is_empty());
    assert_eq!(index.names(), Vec::<&str>::new());
    assert_eq!(index.resolve("anything"), None);
    assert_eq!(index.roots, vec![missing]);
}

#[test]
fn package_name_helpers() {
    assert!(is_scoped_package("@scope/pkg"));
    assert!(!is_scoped_package("pkg"));
    assert!(!is_scoped_package("@scope"));
    assert_eq!(unscoped("@scope/pkg"), "pkg");
    assert_eq!(unscoped("pkg"), "pkg");
}

// ---------------------------------------------------------- directory cache

#[test]
fn dir_cache_splits_and_sorts_entries() {
    let fx = Fixture::new();
    fx.file("dir/a.ets", "");
    fx.file("dir/b.ets", "");
    fx.dir("dir/zeta");
    fx.dir("dir/alpha");
    let mut cache = DirCache::new();
    let cached = cache.read(&fx.root().join("dir")).expect("read");
    assert_eq!(
        cached.files,
        vec![fx.root().join("dir/a.ets"), fx.root().join("dir/b.ets")]
    );
    assert_eq!(
        cached.dirs,
        vec![fx.root().join("dir/alpha"), fx.root().join("dir/zeta")]
    );
}

#[test]
fn dir_cache_reads_each_directory_once() {
    let fx = Fixture::new();
    let dir = fx.dir("dir");
    let mut cache = DirCache::new();
    assert!(cache.get(&dir).is_none());
    let before = cache.read(&dir).expect("read").files.clone();
    fx.file("dir/late.ets", "");
    let after = cache.read(&dir).expect("cached read").files.clone();
    assert_eq!(before, after, "a cached listing never changes");
    assert!(cache.get(&dir).is_some());
    // A fresh cache observes the new file.
    let mut fresh = DirCache::new();
    let listed = fresh.read(&dir).expect("read").files.clone();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].file_name().unwrap().to_str(), Some("late.ets"));
}

#[test]
fn dir_cache_does_not_cache_failures() {
    let fx = Fixture::new();
    let missing = fx.root().join("later");
    let mut cache = DirCache::new();
    assert!(cache.read(&missing).is_err());
    assert!(cache.get(&missing).is_none());
    fx.dir("later");
    assert!(cache.read(&missing).is_ok(), "failures are retried");
}

#[test]
fn dir_cache_reports_missing_directories_as_errors() {
    let fx = Fixture::new();
    let file = fx.file("plain.txt", "");
    let mut cache = DirCache::new();
    assert!(cache.read(&file).is_err(), "a file is not a directory");
    assert!(cache.read(&fx.root().join("nope")).is_err());
}

// ----------------------------------------------------------- fixture corpus

/// The committed fixture corpus must stay well formed: the direct fixture
/// assertions rely on this layout and do not use `expected.json`.
#[test]
fn fixtures_are_well_formed() {
    let cases = load_cases_in(&fixture_root_in(env!("CARGO_MANIFEST_DIR"), "resolution"));
    assert!(
        cases.len() >= 20,
        "expected at least 20 resolution fixtures, found {}",
        cases.len()
    );

    let mut entries = BTreeSet::new();
    for case in &cases {
        let name = case
            .file_name()
            .expect("case dir name")
            .to_string_lossy()
            .to_string();
        let text = std::fs::read_to_string(case.join("case.json")).expect("read case.json");
        let value: serde_json::Value =
            serde_json::from_str(&text).expect("case.json is strict JSON");
        assert_eq!(value["request"], "resolution", "fixture {name}");
        let tags = value["tags"].as_array().expect("tags array");
        assert!(tags.iter().any(|tag| tag == "resolution"), "fixture {name}");
        let entry = value["entry"]
            .as_str()
            .unwrap_or_else(|| panic!("fixture {name}: `entry` is required"));
        let project = case.join("project");
        assert!(
            project.join("build-profile.json5").is_file(),
            "fixture {name}: build-profile.json5 is missing"
        );
        let entry_file = project.join(entry);
        assert!(
            entry_file.is_file(),
            "fixture {name}: entry {entry} is missing"
        );
        assert!(
            entries.insert(entry_file),
            "fixture {name}: duplicate entry"
        );
        assert!(
            !case.join("expected.json").exists(),
            "fixture {name}: fixture tests use direct assertions, not expected.json"
        );
    }
}

#[test]
fn test_source_relative_imports_resolve_without_granting_resource_ownership() {
    let fx = Fixture::new();
    let project = entry_project(&fx);
    let target = fx.file("entry/src/main/ets/Model.ts", "export const value = 1;");
    for (source, specifier) in [
        ("entry/src/test/Model.test.ets", "../main/ets/Model"),
        (
            "entry/src/ohosTest/ets/test/Model.test.ets",
            "../../../main/ets/Model",
        ),
    ] {
        let from = fx.file(source, "");
        assert!(project.module_for_file(&from).is_none());
        assert_eq!(
            found(resolve_import(
                &project,
                &SdkModel::empty(),
                &no_packages(),
                specifier,
                &from,
                specifier_range()
            )),
            vec![target.clone()]
        );
        let escaped = resolve_import(
            &project,
            &SdkModel::empty(),
            &no_packages(),
            "../../../../../../outside",
            &from,
            specifier_range(),
        )
        .expect_err("project escape stays rejected");
        assert!(escaped.message.contains("escapes the project root"));
        assert!(matches!(
            resolve_import(
                &project,
                &SdkModel::empty(),
                &no_packages(),
                "./missing",
                &from,
                specifier_range()
            ),
            Ok(ImportResolution::NotFound(_))
        ));
    }
    for source in [
        "entry/src/testing/other.ets",
        "entry/src/test/../testing/other.ets",
        "entry/src/ohosTest/resources/other.ets",
        "other/src/test/other.ets",
    ] {
        let from = fx.file(source, "");
        assert!(
            resolve_import(
                &project,
                &SdkModel::empty(),
                &no_packages(),
                "./other",
                &from,
                specifier_range()
            )
            .is_err()
        );
    }
}
