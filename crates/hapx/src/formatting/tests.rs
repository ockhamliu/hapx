// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Tests for formatting discovery and the pure plan.
//!
//! Hermetic temp fixtures cover the real filesystem, symlinks and discovery.
//! An in-memory recording filesystem covers permission, budget, cancellation
//! and non-UTF-8 names deterministically, without relying on the test runner's
//! user or platform encoding.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fs, io,
    path::{Component, Path, PathBuf},
};

#[cfg(unix)]
use std::ffi::OsString;

use super::{
    documents::{DocumentKind, FormatBackend, default_format_options},
    filesystem::{
        PlanDirEntry, PlanFileSystem, PlanFileType, PlanMetadata, ReadError, SystemPlanFileSystem,
    },
    plan::{FormatPlan, FormatSelection, PlanLimits, discover, discover_with_limits, plan_project},
};
use crate::project::{Module, Project};

// ---------------------------------------------------------------------------
// Real filesystem fixtures
// ---------------------------------------------------------------------------

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn real_project(root: &Path) -> Project {
    Project::load_root(root.canonicalize().unwrap()).unwrap()
}

fn default_project(root: &Path) {
    write(
        root,
        "build-profile.json5",
        "{ modules: [ { name: 'entry', srcPath: './entry' }, { name: 'shared', srcPath: './libs/shared' } ] }",
    );
    write(root, "entry/src/main/ets/Index.ets", "// entry");
    write(
        root,
        "entry/src/main/module.json5",
        "{ module: { type: 'entry' } }",
    );
    write(root, "entry/src/ohosTest/ets/IndexTest.ets", "// test");
    write(root, "entry/src/test/ets/Unit.ts", "// unit");
    write(root, "libs/shared/src/main/ets/Util.ts", "// shared");
    write(root, "libs/shared/oh-package.json5", "{ name: 'shared' }");
    write(
        root,
        "AppScope/app.json5",
        "{ app: { bundleName: 'demo' } }",
    );
    write(
        root,
        "AppScope/resources/base/element/string.json",
        "{ string: [] }",
    );
    write(root, "oh-package.json5", "{}");
    write(root, "code-linter.json5", "{}");
    write(root, "hvigorfile.ts", "// hvigor");
    write(root, "hvigor/hvigor-config.json5", "{}");
    write(root, "docs/notes.json", "{}");
    write(root, "README.md", "readme");
    write(
        root,
        "entry/build/default/ets/Generated.ets",
        "// generated",
    );
}

fn plan_real(
    project: &Project,
    selection: &FormatSelection,
    cwd: &Path,
) -> anyhow::Result<FormatPlan> {
    plan_project(
        project,
        selection,
        cwd,
        &SystemPlanFileSystem,
        PlanLimits::default(),
        &|| false,
    )
}

fn planned_paths(plan: &FormatPlan) -> Vec<String> {
    plan.documents()
        .iter()
        .map(|document| {
            document
                .relative_path()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect()
}

fn planned_kinds(plan: &FormatPlan) -> Vec<DocumentKind> {
    plan.documents()
        .iter()
        .map(|document| document.kind())
        .collect()
}

fn error_text(result: anyhow::Result<FormatPlan>) -> String {
    format!("{:#}", result.unwrap_err())
}

fn default_paths() -> Vec<&'static str> {
    vec![
        "AppScope/app.json5",
        "AppScope/resources/base/element/string.json",
        "build-profile.json5",
        "code-linter.json5",
        "entry/src/main/ets/Index.ets",
        "entry/src/main/module.json5",
        "entry/src/ohosTest/ets/IndexTest.ets",
        "entry/src/test/ets/Unit.ts",
        "hvigor/hvigor-config.json5",
        "hvigorfile.ts",
        "libs/shared/oh-package.json5",
        "libs/shared/src/main/ets/Util.ts",
        "oh-package.json5",
    ]
}

// ---------------------------------------------------------------------------
// Recording in-memory filesystem
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
    Directory,
    File(String),
    Symlink,
}

#[derive(Default)]
struct MemoryFileSystem {
    nodes: BTreeMap<PathBuf, Node>,
    read_dir_failures: BTreeMap<PathBuf, io::ErrorKind>,
    reads: RefCell<Vec<PathBuf>>,
}

impl MemoryFileSystem {
    fn ensure_dir(&mut self, path: &Path) {
        let mut cursor = PathBuf::new();
        for component in path.components() {
            cursor.push(component.as_os_str());
            self.nodes.entry(cursor.clone()).or_insert(Node::Directory);
        }
    }

    fn symlink(&mut self, path: &str) -> &mut Self {
        if let Some(parent) = Path::new(path).parent() {
            self.ensure_dir(parent);
        }
        self.nodes.insert(PathBuf::from(path), Node::Symlink);
        self
    }

    fn file(&mut self, path: &str, contents: &str) -> &mut Self {
        self.file_path(PathBuf::from(path), contents)
    }

    fn file_path(&mut self, path: PathBuf, contents: &str) -> &mut Self {
        if let Some(parent) = path.parent() {
            self.ensure_dir(parent);
        }
        self.nodes.insert(path, Node::File(contents.to_owned()));
        self
    }

    fn fail_read_dir(&mut self, path: &str, kind: io::ErrorKind) -> &mut Self {
        self.read_dir_failures.insert(PathBuf::from(path), kind);
        self
    }

    fn read_count(&self) -> usize {
        self.reads.borrow().len()
    }

    fn record(&self, path: &Path) {
        self.reads.borrow_mut().push(path.to_path_buf());
    }
}

impl PlanFileSystem for MemoryFileSystem {
    fn metadata(&self, path: &Path) -> io::Result<PlanMetadata> {
        let Some(node) = self.nodes.get(path) else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        let file_type = match node {
            Node::Directory => PlanFileType::Directory,
            Node::File(_) => PlanFileType::File,
            Node::Symlink => PlanFileType::Symlink,
        };
        Ok(PlanMetadata { file_type })
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<PlanDirEntry>> {
        self.record(path);
        if let Some(kind) = self.read_dir_failures.get(path) {
            return Err(io::Error::from(*kind));
        }
        if !matches!(self.nodes.get(path), Some(Node::Directory)) {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        let mut entries = Vec::new();
        for (candidate, node) in &self.nodes {
            if candidate == path || candidate.parent() != Some(path) {
                continue;
            }
            let Some(name) = candidate.file_name() else {
                continue;
            };
            let file_type = match node {
                Node::Directory => PlanFileType::Directory,
                Node::File(_) => PlanFileType::File,
                Node::Symlink => PlanFileType::Symlink,
            };
            entries.push(PlanDirEntry {
                name: name.to_os_string(),
                file_type,
            });
        }
        Ok(entries)
    }

    fn read_to_string(&self, path: &Path, max_bytes: u64) -> Result<String, ReadError> {
        self.record(path);
        match self.nodes.get(path) {
            Some(Node::File(contents)) => {
                if contents.len() as u64 > max_bytes {
                    Err(ReadError::TooLarge)
                } else {
                    Ok(contents.clone())
                }
            }
            Some(Node::Directory) => {
                Err(ReadError::Io(io::Error::from(io::ErrorKind::IsADirectory)))
            }
            _ => Err(ReadError::Io(io::Error::from(io::ErrorKind::NotFound))),
        }
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        let mut normalized = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    normalized.pop();
                }
                other => normalized.push(other.as_os_str()),
            }
        }
        Ok(normalized)
    }
}

fn memory_project(root: &str, modules: &[(&str, &str)]) -> Project {
    let root = PathBuf::from(root);
    Project {
        root: root.clone(),
        modules: modules
            .iter()
            .map(|(name, source)| Module {
                name: (*name).to_owned(),
                source_dir: root.join(source),
                targets: Vec::new(),
            })
            .collect(),
        bundle_name: None,
    }
}

fn plan_memory(
    project: &Project,
    selection: &FormatSelection,
    cwd: &Path,
    limits: PlanLimits,
    cancelled: &dyn Fn() -> bool,
    filesystem: &MemoryFileSystem,
) -> anyhow::Result<FormatPlan> {
    plan_project(project, selection, cwd, filesystem, limits, cancelled)
}

fn all_selection() -> FormatSelection {
    FormatSelection {
        all: true,
        ..FormatSelection::default()
    }
}

// ---------------------------------------------------------------------------
// Project-root, module and whole-project selection
// ---------------------------------------------------------------------------

#[test]
fn project_root_selects_every_module_and_root_configuration() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let project = real_project(root);

    let plan = plan_real(
        &project,
        &FormatSelection::default(),
        &root.canonicalize().unwrap(),
    )
    .unwrap();

    assert_eq!(planned_paths(&plan), default_paths());
    assert_eq!(plan.project_root(), root.canonicalize().unwrap());
    assert!(!plan.is_empty());
    assert!(
        planned_paths(&plan)
            .iter()
            .all(|path| path != "docs/notes.json")
    );
    assert!(
        planned_paths(&plan)
            .iter()
            .all(|path| !path.starts_with("entry/build/"))
    );
}

#[test]
fn a_module_directory_selects_only_that_module() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let project = real_project(root);
    let cwd = root.canonicalize().unwrap().join("entry/src/main/ets");

    let plan = plan_real(&project, &FormatSelection::default(), &cwd).unwrap();

    assert_eq!(
        planned_paths(&plan),
        [
            "entry/src/main/ets/Index.ets",
            "entry/src/main/module.json5",
            "entry/src/ohosTest/ets/IndexTest.ets",
            "entry/src/test/ets/Unit.ts",
        ]
    );
}

#[test]
fn all_selects_the_whole_project_including_files_outside_modules() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let project = real_project(root);

    let plan = plan_real(&project, &all_selection(), &root.canonicalize().unwrap()).unwrap();

    let mut expected = default_paths();
    expected.insert(4, "docs/notes.json");
    assert_eq!(planned_paths(&plan), expected);
}

#[test]
fn explicit_project_path_without_a_range_selects_the_whole_project() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let project = real_project(root);
    let cwd = root.canonicalize().unwrap().join("entry/src/main/ets");

    let plan = plan_real(
        &project,
        &FormatSelection {
            project_path: Some(root.canonicalize().unwrap()),
            ..FormatSelection::default()
        },
        &cwd,
    )
    .unwrap();

    assert!(planned_paths(&plan).contains(&"docs/notes.json".to_owned()));
}

#[test]
fn module_selection_expands_repeated_comma_values_and_uses_src_path() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let project = real_project(root);

    let plan = plan_real(
        &project,
        &FormatSelection {
            modules: vec![
                " shared, entry ".to_owned(),
                "entry".to_owned(),
                "shared".to_owned(),
            ],
            ..FormatSelection::default()
        },
        &root.canonicalize().unwrap(),
    )
    .unwrap();

    assert_eq!(
        planned_paths(&plan),
        [
            "entry/src/main/ets/Index.ets",
            "entry/src/main/module.json5",
            "entry/src/ohosTest/ets/IndexTest.ets",
            "entry/src/test/ets/Unit.ts",
            "libs/shared/oh-package.json5",
            "libs/shared/src/main/ets/Util.ts",
        ]
    );
    assert!(
        planned_paths(&plan)
            .iter()
            .all(|path| path != "build-profile.json5" && path != "AppScope/app.json5")
    );
}

#[test]
fn explicit_project_path_combines_with_module_selection() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let project = real_project(root);

    let plan = plan_real(
        &project,
        &FormatSelection {
            project_path: Some(root.canonicalize().unwrap()),
            modules: vec!["shared".to_owned()],
            ..FormatSelection::default()
        },
        &root.canonicalize().unwrap().join("entry"),
    )
    .unwrap();

    assert_eq!(
        planned_paths(&plan),
        [
            "libs/shared/oh-package.json5",
            "libs/shared/src/main/ets/Util.ts",
        ]
    );
}

#[test]
fn explicit_paths_are_relative_to_the_effective_cwd_and_combine_with_project_path() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let project = real_project(root);
    let cwd = root.canonicalize().unwrap().join("entry");

    let plan = plan_real(
        &project,
        &FormatSelection {
            project_path: Some(root.canonicalize().unwrap()),
            paths: vec![
                PathBuf::from("src/main/ets"),
                PathBuf::from("../docs/notes.json"),
            ],
            ..FormatSelection::default()
        },
        &cwd,
    )
    .unwrap();

    assert_eq!(
        planned_paths(&plan),
        ["docs/notes.json", "entry/src/main/ets/Index.ets"]
    );
}

#[test]
fn overlapping_paths_are_deduplicated_and_sorted() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let project = real_project(root);
    let cwd = root.canonicalize().unwrap();

    let plan = plan_real(
        &project,
        &FormatSelection {
            paths: vec![
                PathBuf::from("entry"),
                PathBuf::from("entry/src/main"),
                PathBuf::from("entry/src/main/ets/Index.ets"),
                PathBuf::from("./entry/../entry"),
            ],
            ..FormatSelection::default()
        },
        &cwd,
    )
    .unwrap();

    assert_eq!(
        planned_paths(&plan),
        [
            "entry/src/main/ets/Index.ets",
            "entry/src/main/module.json5",
            "entry/src/ohosTest/ets/IndexTest.ets",
            "entry/src/test/ets/Unit.ts",
        ]
    );
}

#[test]
fn an_empty_directory_selection_returns_an_empty_plan() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    write(root, "empty/.keep", "");
    let project = real_project(root);

    let plan = plan_real(
        &project,
        &FormatSelection {
            paths: vec![PathBuf::from("empty")],
            ..FormatSelection::default()
        },
        &root.canonicalize().unwrap(),
    )
    .unwrap();

    assert!(plan.is_empty());
    assert!(plan.documents().is_empty());
}

// ---------------------------------------------------------------------------
// File types, fixed options and backend dispatch
// ---------------------------------------------------------------------------

#[test]
fn document_kinds_cover_declarations_and_a_fixed_ascii_case_policy() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write(root, "build-profile.json5", "{ modules: [] }");
    for name in [
        "a.ets", "b.d.ets", "c.ts", "d.d.ts", "e.js", "f.json", "g.json5", "h.jsonc", "i.xml",
        "j.ETS", "k.Json5", "l.XML",
    ] {
        write(root, &format!("kinds/{name}"), "x");
    }
    let project = real_project(root);

    let plan = plan_real(
        &project,
        &FormatSelection {
            paths: vec![PathBuf::from("kinds")],
            ..FormatSelection::default()
        },
        &root.canonicalize().unwrap(),
    )
    .unwrap();

    assert_eq!(
        planned_kinds(&plan),
        [
            DocumentKind::ArkTs,
            DocumentKind::ArkTs,
            DocumentKind::TypeScript,
            DocumentKind::TypeScript,
            DocumentKind::JavaScript,
            DocumentKind::Json,
            DocumentKind::Json5,
            DocumentKind::Jsonc,
            DocumentKind::Xml,
            DocumentKind::ArkTs,
            DocumentKind::Json5,
            DocumentKind::Xml,
        ]
    );
    for document in plan.documents() {
        let options = document.options();
        assert_eq!(options, default_format_options(document.kind()));
        assert_eq!(
            options.indent_width,
            match document.kind() {
                DocumentKind::JavaScript | DocumentKind::Xml => 4,
                _ => 2,
            },
            "{} uses the backend's corpus default",
            document.relative_path().display()
        );
        assert_eq!(
            options.line_width,
            match document.kind() {
                DocumentKind::Json | DocumentKind::Json5 | DocumentKind::Jsonc => 80,
                _ => 120,
            }
        );
        assert_eq!(
            document.kind().backend(),
            match document.kind() {
                DocumentKind::ArkTs
                | DocumentKind::EtsStatic
                | DocumentKind::TypeScript
                | DocumentKind::JavaScript => FormatBackend::Source,
                DocumentKind::Json | DocumentKind::Json5 | DocumentKind::Jsonc =>
                    FormatBackend::Configuration,
                DocumentKind::Xml => FormatBackend::Xml,
            }
        );
    }
}

#[test]
fn unicode_and_space_paths_are_preserved() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write(
        root,
        "build-profile.json5",
        "{ modules: [{ name: 'app', srcPath: './我的 模块' }] }",
    );
    write(root, "我的 模块/src/main/ets/文件 名.ets", "// unicode");
    let project = real_project(root);

    let plan = plan_real(
        &project,
        &FormatSelection::default(),
        &root.canonicalize().unwrap(),
    )
    .unwrap();

    assert!(plan.documents().iter().any(
        |document| document.relative_path() == Path::new("我的 模块/src/main/ets/文件 名.ets")
    ));
}

// ---------------------------------------------------------------------------
// Ignore, hard exclude and confinement rules
// ---------------------------------------------------------------------------

#[test]
fn gitignore_and_nested_gitignore_rules_are_respected() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    write(
        root,
        ".gitignore",
        "ignored/\n*.generated.ts\n!keep.generated.ts\n",
    );
    write(root, "ignored/hidden.ets", "// ignored");
    write(root, "entry/ignored/hidden.ets", "// ignored");
    write(
        root,
        "entry/src/main/ets/Generated.generated.ts",
        "// ignored",
    );
    write(root, "entry/src/main/ets/keep.generated.ts", "// kept");
    write(root, "entry/.gitignore", "secret/\n");
    write(root, "entry/secret/hidden.ets", "// ignored");
    let project = real_project(root);

    let plan = plan_real(&project, &all_selection(), &root.canonicalize().unwrap()).unwrap();

    let paths = planned_paths(&plan);
    assert!(paths.contains(&"entry/src/main/ets/keep.generated.ts".to_owned()));
    assert!(!paths.iter().any(|path| path.contains("ignored")));
    assert!(
        !paths
            .iter()
            .any(|path| path.contains("Generated.generated"))
    );
    assert!(!paths.iter().any(|path| path.contains("secret")));

    let ignored = error_text(plan_real(
        &project,
        &FormatSelection {
            paths: vec![PathBuf::from("ignored/hidden.ets")],
            ..FormatSelection::default()
        },
        &root.canonicalize().unwrap(),
    ));
    assert!(ignored.contains("is ignored"), "{ignored}");

    let kept = plan_real(
        &project,
        &FormatSelection {
            paths: vec![PathBuf::from("entry/src/main/ets/keep.generated.ts")],
            ..FormatSelection::default()
        },
        &root.canonicalize().unwrap(),
    )
    .unwrap();
    assert_eq!(
        planned_paths(&kept),
        ["entry/src/main/ets/keep.generated.ts"]
    );
}

#[test]
fn hard_excluded_directories_are_never_traversed_or_explicitly_selected() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write(root, "build-profile.json5", "{ modules: [] }");
    write(root, ".gitignore", "!build/**\n!node_modules/**\n");
    write(root, "src/main.ets", "// source");
    for (directory, file) in [
        (".git", "cache.ts"),
        (".idea", "workspace.ets"),
        (".hvigor", "cache.json5"),
        ("node_modules/pkg", "index.d.ts"),
        ("oh_modules/pkg", "index.ts"),
        ("build/default", "generated.ets"),
        ("target/debug", "generated.ts"),
    ] {
        write(root, &format!("{directory}/{file}"), "// generated");
    }
    let project = real_project(root);

    let plan = plan_real(&project, &all_selection(), &root.canonicalize().unwrap()).unwrap();

    assert_eq!(
        planned_paths(&plan),
        ["build-profile.json5", "src/main.ets"]
    );

    for path in ["build/default/generated.ets", "node_modules/pkg/index.d.ts"] {
        let error = error_text(plan_real(
            &project,
            &FormatSelection {
                paths: vec![PathBuf::from(path)],
                ..FormatSelection::default()
            },
            &root.canonicalize().unwrap(),
        ));
        assert!(error.contains("excluded directory"), "{error}");
    }
}

#[test]
fn a_gitignored_module_is_skipped_by_the_default_range_but_rejected_when_explicit() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    write(root, ".gitignore", "libs/\n");
    let project = real_project(root);

    let implicit = plan_real(
        &project,
        &FormatSelection::default(),
        &root.canonicalize().unwrap(),
    )
    .unwrap();
    assert!(
        planned_paths(&implicit)
            .iter()
            .all(|path| !path.starts_with("libs/"))
    );

    let error = error_text(plan_real(
        &project,
        &FormatSelection {
            modules: vec!["shared".to_owned()],
            ..FormatSelection::default()
        },
        &root.canonicalize().unwrap(),
    ));
    assert!(
        error.contains("module 'shared' source directory is ignored"),
        "{error}"
    );
}

// ---------------------------------------------------------------------------
// Failure: missing or invalid project, module and path
// ---------------------------------------------------------------------------

#[test]
fn discover_reports_missing_and_invalid_project_roots() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let missing = root.join("missing");

    let error = error_text(discover(
        &FormatSelection {
            project_path: Some(missing.clone()),
            ..FormatSelection::default()
        },
        root,
    ));
    assert!(
        error.contains("--project-path must point to an existing directory"),
        "{error}"
    );

    let bare = root.join("bare");
    fs::create_dir_all(&bare).unwrap();
    let error = error_text(discover(
        &FormatSelection {
            project_path: Some(bare),
            ..FormatSelection::default()
        },
        root,
    ));
    assert!(error.contains("invalid HarmonyOS project"), "{error}");

    let broken = root.join("broken");
    write(&broken, "build-profile.json5", "{ modules: [");
    let error = error_text(discover(
        &FormatSelection {
            project_path: Some(broken),
            ..FormatSelection::default()
        },
        root,
    ));
    assert!(error.contains("invalid JSON5"), "{error}");

    let no_modules = root.join("no-modules");
    write(&no_modules, "build-profile.json5", "{ app: {} }");
    let error = error_text(discover(
        &FormatSelection {
            project_path: Some(no_modules),
            ..FormatSelection::default()
        },
        root,
    ));
    assert!(
        error.contains("does not declare a modules array"),
        "{error}"
    );
}

#[test]
fn discover_uses_upward_discovery_from_a_module_subdirectory() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let cwd = root.canonicalize().unwrap().join("entry/src/main");

    let plan = discover(&FormatSelection::default(), &cwd).unwrap();

    assert_eq!(
        planned_paths(&plan),
        [
            "entry/src/main/ets/Index.ets",
            "entry/src/main/module.json5",
            "entry/src/ohosTest/ets/IndexTest.ets",
            "entry/src/test/ets/Unit.ts",
        ]
    );
}

#[test]
fn discover_rejects_a_cwd_outside_the_project_root_and_modules() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let cwd = root.canonicalize().unwrap().join("docs");

    let error = error_text(discover(&FormatSelection::default(), &cwd));

    assert!(
        error.contains("neither the project root nor inside a module"),
        "{error}"
    );
}

#[test]
fn missing_modules_targets_and_empty_names_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let project = real_project(root);
    let cwd = root.canonicalize().unwrap();

    let missing = error_text(plan_real(
        &project,
        &FormatSelection {
            modules: vec!["missing".to_owned()],
            ..FormatSelection::default()
        },
        &cwd,
    ));
    assert!(
        missing.contains("module 'missing' was not found"),
        "{missing}"
    );

    let target = error_text(plan_real(
        &project,
        &FormatSelection {
            modules: vec!["entry@default".to_owned()],
            ..FormatSelection::default()
        },
        &cwd,
    ));
    assert!(target.contains("without @target"), "{target}");

    let empty = error_text(plan_real(
        &project,
        &FormatSelection {
            modules: vec!["  ".to_owned()],
            ..FormatSelection::default()
        },
        &cwd,
    ));
    assert!(empty.contains("module name must not be empty"), "{empty}");
}

#[test]
fn missing_and_unsupported_explicit_paths_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let project = real_project(root);
    let cwd = root.canonicalize().unwrap();

    let missing = error_text(plan_real(
        &project,
        &FormatSelection {
            paths: vec![PathBuf::from("missing/file.ets")],
            ..FormatSelection::default()
        },
        &cwd,
    ));
    assert!(
        missing.contains("selected path does not exist"),
        "{missing}"
    );

    let unsupported = error_text(plan_real(
        &project,
        &FormatSelection {
            paths: vec![PathBuf::from("README.md")],
            ..FormatSelection::default()
        },
        &cwd,
    ));
    assert!(
        unsupported.contains("unsupported file type"),
        "{unsupported}"
    );
}

#[test]
fn a_module_with_a_missing_source_directory_is_reported() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write(
        root,
        "build-profile.json5",
        "{ modules: [{ name: 'ghost', srcPath: './ghost' }] }",
    );
    let project = real_project(root);

    let error = error_text(plan_real(
        &project,
        &FormatSelection::default(),
        &root.canonicalize().unwrap(),
    ));

    assert!(
        error.contains("module 'ghost' source directory is missing"),
        "{error}"
    );
}

#[test]
fn illegal_combinations_are_rejected_before_any_io() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let project = real_project(root);
    let cwd = root.canonicalize().unwrap();
    let cases = [
        FormatSelection {
            all: true,
            modules: vec!["entry".to_owned()],
            ..FormatSelection::default()
        },
        FormatSelection {
            all: true,
            paths: vec![PathBuf::from("entry")],
            ..FormatSelection::default()
        },
        FormatSelection {
            modules: vec!["entry".to_owned()],
            paths: vec![PathBuf::from("entry")],
            ..FormatSelection::default()
        },
    ];
    for selection in cases {
        let error = error_text(plan_real(&project, &selection, &cwd));
        assert!(error.contains("cannot be combined"), "{error}");
    }
}

// ---------------------------------------------------------------------------
// Symlinks and confinement
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn directory_symlinks_are_not_followed_and_file_symlinks_are_rejected() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = directory.path();
    write(root, "build-profile.json5", "{ modules: [] }");
    write(root, "entry/real.ets", "// real");
    write(outside.path(), "outside.ets", "// outside");
    symlink(root.join("entry/real.ets"), root.join("entry/link.ets")).unwrap();
    symlink(outside.path(), root.join("entry/linked-dir")).unwrap();
    let project = real_project(root);
    let cwd = root.canonicalize().unwrap();

    let plan = plan_real(&project, &all_selection(), &cwd).unwrap();
    assert_eq!(
        planned_paths(&plan),
        ["build-profile.json5", "entry/real.ets"]
    );

    let file_link = error_text(plan_real(
        &project,
        &FormatSelection {
            paths: vec![PathBuf::from("entry/link.ets")],
            ..FormatSelection::default()
        },
        &cwd,
    ));
    assert!(file_link.contains("symbolic link"), "{file_link}");

    let escaped = error_text(plan_real(
        &project,
        &FormatSelection {
            paths: vec![PathBuf::from("entry/linked-dir/outside.ets")],
            ..FormatSelection::default()
        },
        &cwd,
    ));
    assert!(escaped.contains("outside the project"), "{escaped}");
}

#[test]
fn memory_symlinks_are_skipped_in_traversal_and_rejected_as_paths() {
    let mut filesystem = MemoryFileSystem::default();
    filesystem
        .file("/project/real.ets", "// real")
        .symlink("/project/link.ets");
    let project = memory_project("/project", &[]);

    let plan = plan_memory(
        &project,
        &all_selection(),
        Path::new("/project"),
        PlanLimits::default(),
        &|| false,
        &filesystem,
    )
    .unwrap();
    assert_eq!(planned_paths(&plan), ["real.ets"]);

    let error = error_text(plan_memory(
        &project,
        &FormatSelection {
            paths: vec![PathBuf::from("link.ets")],
            ..FormatSelection::default()
        },
        Path::new("/project"),
        PlanLimits::default(),
        &|| false,
        &filesystem,
    ));
    assert!(error.contains("symbolic link"), "{error}");
}

#[test]
fn canonical_paths_outside_the_project_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = directory.path();
    write(root, "build-profile.json5", "{ modules: [] }");
    write(outside.path(), "outside.ets", "// outside");
    let project = real_project(root);

    let error = error_text(plan_real(
        &project,
        &FormatSelection {
            paths: vec![outside.path().join("outside.ets")],
            ..FormatSelection::default()
        },
        &root.canonicalize().unwrap(),
    ));

    assert!(error.contains("outside the project"), "{error}");
}

// ---------------------------------------------------------------------------
// Bounded traversal, permission and cancellation
// ---------------------------------------------------------------------------

#[test]
fn permission_errors_fail_closed_without_creating_or_modifying_files() {
    let mut filesystem = MemoryFileSystem::default();
    filesystem
        .file("/project/build-profile.json5", "{ modules: [] }")
        .file("/project/entry/src/main.ets", "// source")
        .fail_read_dir("/project/entry/src", io::ErrorKind::PermissionDenied);
    let before = filesystem.nodes.clone();
    let project = memory_project("/project", &[("entry", "entry")]);

    let error = error_text(plan_memory(
        &project,
        &FormatSelection::default(),
        Path::new("/project"),
        PlanLimits::default(),
        &|| false,
        &filesystem,
    ));

    assert!(error.contains("failed to read directory"), "{error}");
    assert!(error.contains("permission denied"), "{error}");
    assert_eq!(filesystem.nodes, before);
    assert_eq!(filesystem.read_count(), 5);
}

#[test]
fn the_entry_budget_is_inclusive_and_reports_the_limit() {
    let mut filesystem = MemoryFileSystem::default();
    filesystem
        .file("/project/a.ets", "// a")
        .file("/project/b.ets", "// b")
        .file("/project/c.ets", "// c");
    let before = filesystem.nodes.clone();
    let project = memory_project("/project", &[]);

    let plan = plan_memory(
        &project,
        &all_selection(),
        Path::new("/project"),
        PlanLimits {
            max_entries: 3,
            ..PlanLimits::default()
        },
        &|| false,
        &filesystem,
    )
    .unwrap();
    assert_eq!(planned_paths(&plan).len(), 3);

    let error = error_text(plan_memory(
        &project,
        &all_selection(),
        Path::new("/project"),
        PlanLimits {
            max_entries: 2,
            ..PlanLimits::default()
        },
        &|| false,
        &filesystem,
    ));
    assert!(error.contains("entry budget exceeded"), "{error}");
    assert!(error.contains("limit 2"), "{error}");
    assert_eq!(filesystem.nodes, before);
}

#[test]
fn the_depth_budget_is_inclusive_and_reports_the_limit() {
    let mut filesystem = MemoryFileSystem::default();
    filesystem
        .file("/project/a/b/c/deep.ets", "// deep")
        .file("/project/top.ets", "// top");
    let project = memory_project("/project", &[]);

    let plan = plan_memory(
        &project,
        &all_selection(),
        Path::new("/project"),
        PlanLimits {
            max_depth: 3,
            ..PlanLimits::default()
        },
        &|| false,
        &filesystem,
    )
    .unwrap();
    assert_eq!(planned_paths(&plan), ["a/b/c/deep.ets", "top.ets"]);

    let error = error_text(plan_memory(
        &project,
        &all_selection(),
        Path::new("/project"),
        PlanLimits {
            max_depth: 2,
            ..PlanLimits::default()
        },
        &|| false,
        &filesystem,
    ));
    assert!(error.contains("depth budget exceeded"), "{error}");
    assert!(error.contains("limit 2"), "{error}");
}

#[test]
fn the_read_budget_bounds_gitignore_reads() {
    let mut filesystem = MemoryFileSystem::default();
    filesystem
        .file("/project/.gitignore", "*.generated.ts\n")
        .file("/project/keep.ets", "// keep");
    let project = memory_project("/project", &[]);

    let error = error_text(plan_memory(
        &project,
        &all_selection(),
        Path::new("/project"),
        PlanLimits {
            max_read_bytes: 4,
            ..PlanLimits::default()
        },
        &|| false,
        &filesystem,
    ));
    assert!(error.contains("read budget exceeded"), "{error}");
    assert!(error.contains("limit 4 bytes"), "{error}");
}

#[test]
fn cancellation_is_checked_before_project_discovery() {
    let error = error_text(discover_with_limits(
        &all_selection(),
        Path::new("/does/not/exist"),
        PlanLimits::default(),
        &|| true,
    ));

    assert!(error.contains("cancelled"), "{error}");
}

#[test]
fn cancellation_stops_the_plan_without_producing_a_partial_result() {
    let mut filesystem = MemoryFileSystem::default();
    filesystem.file("/project/a.ets", "// a");
    let project = memory_project("/project", &[]);
    let cancelled = Cell::new(false);
    let check = || cancelled.get();

    cancelled.set(true);
    let error = error_text(plan_memory(
        &project,
        &all_selection(),
        Path::new("/project"),
        PlanLimits::default(),
        &check,
        &filesystem,
    ));
    assert!(error.contains("cancelled"), "{error}");
}

#[test]
fn a_failed_real_discovery_leaves_the_project_byte_for_byte_unchanged() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let project = real_project(root);
    let before = snapshot(root);

    let error = error_text(plan_real(
        &project,
        &FormatSelection {
            paths: vec![PathBuf::from("missing")],
            ..FormatSelection::default()
        },
        &root.canonicalize().unwrap(),
    ));
    assert!(error.contains("does not exist"), "{error}");
    assert_eq!(snapshot(root), before);
}

// ---------------------------------------------------------------------------
// Boundaries: non-UTF-8 names, wide trees and custom source sets
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn non_utf8_file_and_directory_names_are_skipped_or_rejected_deterministically() {
    use std::os::unix::ffi::OsStringExt;

    let mut filesystem = MemoryFileSystem::default();
    filesystem
        .file("/project/entry/good.ets", "// good")
        .file_path(
            PathBuf::from("/project/entry").join(OsString::from_vec(b"bad\xff.ets".to_vec())),
            "// bad name",
        );
    let bad_directory =
        PathBuf::from("/project/entry").join(OsString::from_vec(b"dir\xff".to_vec()));
    filesystem
        .nodes
        .insert(bad_directory.clone(), Node::Directory);
    filesystem.file_path(bad_directory.join("hidden.ets"), "// hidden");
    let project = memory_project("/project", &[("entry", "entry")]);

    let plan = plan_memory(
        &project,
        &all_selection(),
        Path::new("/project"),
        PlanLimits::default(),
        &|| false,
        &filesystem,
    )
    .unwrap();
    assert_eq!(planned_paths(&plan), ["entry/good.ets"]);

    let bad_file =
        PathBuf::from("/project/entry").join(OsString::from_vec(b"bad\xff.ets".to_vec()));
    let error = error_text(plan_memory(
        &project,
        &FormatSelection {
            paths: vec![bad_file],
            ..FormatSelection::default()
        },
        Path::new("/project"),
        PlanLimits::default(),
        &|| false,
        &filesystem,
    ));
    assert!(error.contains("not valid UTF-8"), "{error}");
}

#[test]
fn wide_directories_are_bounded_by_the_entry_budget() {
    let mut filesystem = MemoryFileSystem::default();
    for index in 0..500 {
        filesystem.file(&format!("/project/file-{index:03}.ets"), "// wide");
    }
    let project = memory_project("/project", &[]);

    let plan = plan_memory(
        &project,
        &all_selection(),
        Path::new("/project"),
        PlanLimits::default(),
        &|| false,
        &filesystem,
    )
    .unwrap();
    assert_eq!(plan.documents().len(), 500);
    assert_eq!(
        plan.documents()[0].relative_path(),
        Path::new("file-000.ets")
    );
    assert_eq!(
        plan.documents()[499].relative_path(),
        Path::new("file-499.ets")
    );

    let error = error_text(plan_memory(
        &project,
        &all_selection(),
        Path::new("/project"),
        PlanLimits {
            max_entries: 499,
            ..PlanLimits::default()
        },
        &|| false,
        &filesystem,
    ));
    assert!(error.contains("entry budget exceeded"), "{error}");
}

#[test]
fn custom_src_paths_and_multiple_source_sets_are_all_included() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write(
        root,
        "build-profile.json5",
        "{ modules: [{ name: 'feature', srcPath: './features/feature' }] }",
    );
    write(root, "features/feature/src/main/ets/Main.ets", "// main");
    write(
        root,
        "features/feature/src/ohosTest/ets/Ohos.ets",
        "// ohos",
    );
    write(root, "features/feature/src/test/ets/Test.ts", "// test");
    write(root, "features/feature/src/mock/ets/Mock.ts", "// mock");
    let project = real_project(root);

    let plan = plan_real(
        &project,
        &FormatSelection::default(),
        &root.canonicalize().unwrap(),
    )
    .unwrap();

    assert_eq!(
        planned_paths(&plan),
        [
            "build-profile.json5",
            "features/feature/src/main/ets/Main.ets",
            "features/feature/src/mock/ets/Mock.ts",
            "features/feature/src/ohosTest/ets/Ohos.ets",
            "features/feature/src/test/ets/Test.ts",
        ]
    );
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn visit(root: &Path, path: &Path, snapshot: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return;
        };
        let relative = path.strip_prefix(root).unwrap().to_path_buf();
        if metadata.is_dir() {
            snapshot.insert(relative, None);
            let mut entries = fs::read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect::<Vec<_>>();
            entries.sort();
            for entry in entries {
                visit(root, &entry, snapshot);
            }
        } else {
            snapshot.insert(relative, Some(fs::read(path).unwrap()));
        }
    }

    let mut snapshot = BTreeMap::new();
    visit(root, root, &mut snapshot);
    snapshot
}

/// `hapx --lang ets-static` changes exactly the `.ets` documents' plan kind;
/// `.ts` and `.js` keep their own grammar, and the default selection keeps the
/// ordinary ArkTS 1.1 kind. The explicit `arkts` value restores the default.
#[test]
fn explicit_language_mode_moves_only_ets_documents_to_the_static_grammar() {
    use arkts_lsp::syntax::LanguageMode;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    default_project(root);
    let project = real_project(root);

    let default = plan_real(
        &project,
        &FormatSelection {
            all: true,
            ..FormatSelection::default()
        },
        root,
    )
    .unwrap();
    let forced_static = plan_real(
        &project,
        &FormatSelection {
            all: true,
            language_mode: Some(LanguageMode::EtsStatic),
            ..FormatSelection::default()
        },
        root,
    )
    .unwrap();
    let forced_arkts = plan_real(
        &project,
        &FormatSelection {
            all: true,
            language_mode: Some(LanguageMode::ArkTs),
            ..FormatSelection::default()
        },
        root,
    )
    .unwrap();

    assert_eq!(planned_paths(&default), planned_paths(&forced_static));
    for (plain, static_ets, arkts) in default
        .documents()
        .iter()
        .zip(forced_static.documents())
        .zip(forced_arkts.documents())
        .map(|((plain, static_ets), arkts)| (plain, static_ets, arkts))
    {
        let name = plain.relative_path();
        let is_ets = name.extension().is_some_and(|ext| ext == "ets");
        assert_eq!(
            static_ets.kind(),
            if is_ets {
                DocumentKind::EtsStatic
            } else {
                plain.kind()
            },
            "{} follows the explicit `.ets` grammar only when it is an `.ets` document",
            name.display()
        );
        assert_eq!(arkts.kind(), plain.kind(), "{}", name.display());
        assert_eq!(
            static_ets.options(),
            {
                let mut options = plain.options();
                if is_ets {
                    options = default_format_options(DocumentKind::EtsStatic);
                }
                options
            },
            "{} keeps the ArkTS corpus options",
            name.display()
        );
    }
    assert!(
        forced_static
            .documents()
            .iter()
            .any(|document| document.kind() == DocumentKind::EtsStatic),
        "the fixture contains `.ets` documents"
    );
    assert!(
        forced_static
            .documents()
            .iter()
            .any(|document| document.kind() == DocumentKind::TypeScript),
        "the fixture also contains a TypeScript document that stayed TypeScript"
    );
}
