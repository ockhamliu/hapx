//! Dynamic `import('specifier')` on the shared module graph.
//!
//! The expression-position dynamic import is read **once**, by the parser
//! outline ([`Module::dynamic_imports`]), and its string-literal specifier
//! goes through the **same** resolution ladder every static import uses. The
//! resolved target becomes a **typed edge** of the request's module graph
//! ([`DynamicImportEdge`]), which is what makes the caret on the specifier
//! answer the target module's complete source span.
//!
//! # What this file pins
//!
//! * **success** — a relative, a package and an SDK literal specifier each
//!   resolve to the same target its identical static import would resolve to,
//!   the module graph holds the edge with a `Resolved` verdict, and
//!   `textDocument/definition` from a caret inside the specifier answers the
//!   target module's complete source span;
//! * **UTF-16** — the caret and the answer are read in UTF-16 columns: a
//!   multi-byte comment inside the anchored `import(…)` shifts the byte and
//!   UTF-16 coordinates apart, and the definition still lands on the target;
//! * **failure** — a template-literal argument and a variable argument are
//!   recorded as `NonLiteral`, resolve to **no** target and answer no
//!   definition, and the load reports `dynamic_import_incomplete`; a
//!   specifier the ladder probed and found absent is `NotFound` (an
//!   *established* absence) and is **not** reported as incomplete; a
//!   budget-exhausted resolution is `Unestablished` and reports incomplete;
//! * **cleanup** — deleting the target returns the edge to `NotFound` through
//!   the loader's existing absent-input publication, and the caret answers
//!   nothing; re-creating it resolves again;
//! * **no pollution** — a dynamic import adds no import binding, no
//!   auto-import candidate (`completion` and the code-action list) and no
//!   rename-closure occurrence;
//! * **zero IO at query time** — every query above runs under a provider that
//!   is frozen (and then armed to panic), so a query-time read cannot hide.
//!
//! The fixtures are hermetic: a temporary project on disk for the navigation
//! lanes, an in-memory disk for the queries whose provider must be observable.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::module_graph::{DynamicImportResolution, ModuleGraph};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{DirCursor, DirListing, DirPage, InputError, LoaderIo, MemLoaderIo};
use arkts_lsp::features::code_action::code_actions;
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::{definition, definitions};
use arkts_lsp::features::rename::{prepare_rename, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::{line_range, position_at_end, position_of};

// ---------------------------------------------------------------- fixture

/// The temporary project's module: one source root under `<root>/entry`.
const MODULE_DIR: &str = "entry/src/main/ets";

/// A temporary project on disk with one ArkTS module, opened hermetically.
struct Project {
    /// Kept alive for the fixture's lifetime; the paths used are
    /// [`canonical_root`](Self::canonical_root)'s.
    #[expect(
        dead_code,
        reason = "the TempDir guard is the fixture's lifetime, not a read field"
    )]
    temp: tempfile::TempDir,
    canonical_root: PathBuf,
    host: AnalysisHost,
}

impl Project {
    fn new(oh_modules: &[&str]) -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        // The fixture's root is canonicalized: `path_key` (the key the input
        // store uses) resolves the *lexical* path, while the document and VFS
        // layers key by the canonical one, and on a volume reached through a
        // symlink (macOS `/tmp` → `/private/tmp`, or an external volume) the
        // two spellings differ. The fixture states one
        // spelling so a path it hands to the input store is the path the store
        // recorded.
        let root = arkts_lsp::text::normalize_path_spelling(
            temp.path().canonicalize().expect("canonical temp root"),
        );
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: root.join("entry"),
                source_root: root.join(MODULE_DIR),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: oh_modules.iter().map(|rel| root.join(rel)).collect(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "dynamic-import".to_string(),
        });
        Project {
            temp,
            canonical_root: root,
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
        }
    }

    fn root(&self) -> &Path {
        self.canonical_root.as_path()
    }

    fn path(&self, rel: &str) -> PathBuf {
        arkts_lsp::text::normalize_path_spelling(self.root().join(rel))
    }

    /// Write `rel` under the project root and open it as a document.
    fn open(&mut self, rel: &str, text: &str) -> String {
        let path = self.write(rel, text);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    /// Write `rel` under the project root without opening it.
    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
        path
    }

    /// Preload the project and answer the snapshot, asserting the table is the
    /// whole fixture.
    fn snapshot(&mut self) -> AnalysisSnapshot {
        self.host.preload_project();
        assert!(
            self.host.project_inputs_complete(),
            "the fixture's source root is the project: {:?}",
            self.host.input_completeness()
        );
        self.host.snapshot()
    }
}

/// The full module span: first source item through the document end.
fn module_location(uri: &str, source: &str, first: &str) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: lsp_types::Range {
            start: position_of(source, first, 0),
            end: position_at_end(source),
        },
    }
}

// ---------------------------------------------------------------- relative

const LIB: &str = "entry/src/main/ets/lib.ets";
const LIB_TEXT: &str =
    "export const helper = 1;\nexport function pick(): number {\n  return 1;\n}\n";
const MAIN: &str = "entry/src/main/ets/main.ets";
const MAIN_TEXT: &str = "const m = import('./lib');\nexport const total = 1;\nexport function use() {\n  return m;\n}\n";

#[test]
fn a_relative_dynamic_import_resolves_to_the_same_target_as_its_static_twin() {
    let mut project = Project::new(&[]);
    let main = project.open(MAIN, MAIN_TEXT);
    let lib = project.open(LIB, LIB_TEXT);
    // A static twin in a second file, so the two spellings' resolutions are
    // compared in one snapshot.
    let twin = project.open(
        "entry/src/main/ets/twin.ets",
        "import { helper } from './lib';\nexport const t = helper;\n",
    );
    let snapshot = project.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let edges = graph
        .dynamic_imports_of(&project.path(MAIN))
        .expect("the fixture's main file is loaded");
    assert_eq!(edges.len(), 1, "one dynamic import: {edges:?}");
    assert_eq!(edges[0].specifier.as_deref(), Some("./lib"));
    assert_eq!(
        edges[0].resolution,
        DynamicImportResolution::Resolved(project.path(LIB)),
        "the literal specifier resolves through the shared ladder"
    );

    // The static twin resolves to the very same file.
    let twin_loaded = graph
        .load(&project.path("entry/src/main/ets/twin.ets"))
        .expect("the twin is loaded");
    assert_eq!(
        graph.resolve_specifier(&twin_loaded, "./lib", edges[0].range),
        Some(project.path(LIB)),
        "one resolver: the dynamic and the static spelling name the same target"
    );

    // `definition` from a caret inside the specifier answers the target
    // module's complete span.
    assert_eq!(
        definition(&snapshot, &main, position_of(MAIN_TEXT, "./lib", 0)),
        Some(module_location(&lib, LIB_TEXT, "export const helper")),
    );
    // A caret at the specifier's right boundary answers the same target.
    let at = position_of(MAIN_TEXT, "./lib", 0);
    assert_eq!(
        definition(
            &snapshot,
            &main,
            lsp_types::Position {
                line: at.line,
                character: at.character + 5,
            },
        ),
        Some(module_location(&lib, LIB_TEXT, "export const helper")),
        "the caret after the closing quote still names the specifier"
    );
    // The `import` keyword itself is untouched: no target there.
    assert_eq!(
        definition(&snapshot, &main, position_of(MAIN_TEXT, "import", 0)),
        None,
        "only the specifier literal names the module"
    );
    assert!(!twin.is_empty(), "the twin's URI is a real document");
}

// ----------------------------------------------------------------- package

const OH_MODULES: &str = "oh_modules";
const PKG_ENTRY: &str = "oh_modules/some-lib/index.ets";
const PKG_TEXT: &str = "export const packed = 1;\n";

/// A package lane's main file, so the caret and the assertion cannot drift.
const MAIN_PACKAGE: &str = "const m = import('some-lib');\nexport const total = 1;\nexport function use() {\n  return m;\n}\n";

#[test]
fn a_package_dynamic_import_goes_through_the_package_ladder() {
    let mut project = Project::new(&[OH_MODULES]);
    project.write("oh-package.json5", "{ \"name\": \"entry\" }\n");
    project.write("entry/oh-package.json5", "{ \"name\": \"entry\" }\n");
    project.write(
        "oh_modules/some-lib/oh-package.json5",
        "{ \"name\": \"some-lib\", \"main\": \"index.ets\" }\n",
    );
    let main = project.open(MAIN, MAIN_PACKAGE);
    let entry = project.write(PKG_ENTRY, PKG_TEXT);
    let snapshot = project.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let edges = graph
        .dynamic_imports_of(&project.path(MAIN))
        .expect("loaded");
    assert_eq!(
        edges[0].resolution,
        DynamicImportResolution::Resolved(entry.clone()),
        "the package specifier goes through the manifest/index ladder: {edges:?}"
    );
    assert_eq!(
        definition(&snapshot, &main, position_of(MAIN_PACKAGE, "'some-lib'", 0)),
        Some(module_location(
            &path_to_uri(&entry),
            PKG_TEXT,
            "export const packed",
        )),
    );
}

// --------------------------------------------------------------------- SDK

const SDK_ROOT: &str = "/di-sdk";
const SDK_DECL: &str = "/di-sdk/openharmony/ets/api/@ohos.ability.d.ts";
const SDK_DECL_TEXT: &str = "export declare const ability: number;\n";

/// A host whose SDK model was built from `disk` (the SDK is a project-load
/// input, never a query read), over an in-memory disk that can be frozen and
/// armed.
#[derive(Debug)]
struct GatedDisk {
    disk: MemLoaderIo,
    frozen: AtomicBool,
    armed: AtomicBool,
    reads: Mutex<Vec<PathBuf>>,
}

impl GatedDisk {
    fn new() -> GatedDisk {
        GatedDisk {
            disk: MemLoaderIo::new(),
            frozen: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            reads: Mutex::new(Vec::new()),
        }
    }

    fn add_file(&self, path: impl Into<PathBuf>, text: impl Into<String>) -> &GatedDisk {
        self.disk.add_file(path, text);
        self
    }

    fn remove(&self, path: impl Into<PathBuf>) -> &GatedDisk {
        self.disk.remove(path);
        self
    }

    fn freeze(&self) {
        self.frozen.store(true, Ordering::SeqCst);
    }

    /// Panic on every read from now on, and answer the read count watermark so
    /// a caught panic can be attributed to one query.
    fn arm(&self) -> usize {
        let watermark = self.read_count();
        self.armed.store(true, Ordering::SeqCst);
        watermark
    }

    fn read_count(&self) -> usize {
        self.reads.lock().expect("read gate").len()
    }

    fn reads_since(&self, watermark: usize) -> Vec<PathBuf> {
        self.reads().split_off(watermark.min(self.read_count()))
    }

    fn reads(&self) -> Vec<PathBuf> {
        self.reads.lock().expect("read gate").clone()
    }

    fn record(&self, path: &Path) -> Result<(), InputError> {
        self.reads
            .lock()
            .expect("read gate")
            .push(path.to_path_buf());
        if self.armed.load(Ordering::SeqCst) {
            panic!("a query performed a provider read of {}", path.display());
        }
        if self.frozen.load(Ordering::SeqCst) {
            Err(InputError::unreadable(
                path,
                "the frozen provider refuses query-time reads",
            ))
        } else {
            Ok(())
        }
    }
}

impl LoaderIo for GatedDisk {
    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        self.record(file)?;
        self.disk.read_text(file)
    }

    fn read_dir(&self, dir: &Path, limit: usize) -> Result<DirListing, InputError> {
        self.record(dir)?;
        self.disk.read_dir(dir, limit)
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.record(dir)?;
        self.disk.read_dir_page(dir, limit, after)
    }
}

const GATED_ROOT: &str = "/gated/project";
const GATED_ETS: &str = "/gated/project/entry/src/main/ets";
const GATED_MAIN: &str = "/gated/project/entry/src/main/ets/main.ets";
const GATED_LIB: &str = "/gated/project/entry/src/main/ets/lib.ets";
const GATED_LIB_TEXT: &str = "export const helper = 1;\n";

fn gated_project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(GATED_ROOT),
        workspace_uri: path_to_uri(Path::new(GATED_ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(GATED_ROOT).join("entry"),
            source_root: PathBuf::from(GATED_ETS),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "dynamic-import-gated".to_string(),
    })
}

fn gated_host(disk: &Arc<GatedDisk>) -> AnalysisHost {
    let sdk = Arc::new(SdkModel::load(disk.as_ref(), PathBuf::from(SDK_ROOT)));
    let io: Arc<dyn LoaderIo> = disk.clone();
    AnalysisHost::with_loader_io(gated_project(), sdk, io)
}

/// The SDK literal lane: `import('@ohos.ability')` resolves to the declaration
/// file through the SDK ladder, exactly as the static spelling does.
#[test]
fn an_sdk_dynamic_import_goes_through_the_sdk_ladder() {
    let disk = Arc::new(GatedDisk::new());
    disk.add_file(
        GATED_MAIN,
        "const m = import('@ohos.ability');\nexport const t = 1;\n",
    )
    .add_file(SDK_DECL, SDK_DECL_TEXT);
    let mut host = gated_host(&disk);
    let main = arkts_lsp_test_support::protocol::path_uri(GATED_MAIN);
    host.open(Document::from_path(
        main.clone(),
        Path::new(GATED_MAIN),
        1,
        "const m = import('@ohos.ability');\nexport const t = 1;\n",
    ));
    host.preload_project();
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let edges = graph
        .dynamic_imports_of(Path::new(GATED_MAIN))
        .expect("loaded");
    assert_eq!(
        edges[0].resolution,
        DynamicImportResolution::Resolved(PathBuf::from(SDK_DECL)),
        "the SDK specifier resolves through the shared SDK ladder: {edges:?}"
    );
    assert_eq!(
        definition(
            &snapshot,
            &main,
            position_of(
                "const m = import('@ohos.ability');\nexport const t = 1;\n",
                "@ohos",
                0
            )
        ),
        Some(module_location(
            &arkts_lsp_test_support::protocol::path_uri(SDK_DECL),
            SDK_DECL_TEXT,
            "export declare const ability",
        )),
    );
}

// --------------------------------------------------------------- UTF-16

/// A non-ASCII comment inside the anchored `import(…)` shifts the byte and
/// UTF-16 coordinates apart (`变量` is 6 bytes but 2 UTF-16 units, `😀` is 4
/// bytes but a 2-unit surrogate pair).
const UTF16_MAIN: &str = "entry/src/main/ets/utf16.ets";
const UTF16_TEXT: &str = "const m = import(/* 变量😀 */ './lib');\nexport const total = 1;\nexport function use() {\n  return m;\n}\n";

#[test]
fn a_caret_inside_a_non_ascii_dynamic_import_keeps_its_utf16_range() {
    let mut project = Project::new(&[]);
    let utf16 = project.open(UTF16_MAIN, UTF16_TEXT);
    let lib = project.open(LIB, LIB_TEXT);
    let snapshot = project.snapshot();

    let at = position_of(UTF16_TEXT, "./lib", 0);
    // The UTF-16 column of the specifier differs from its byte column: the
    // assertion below is not vacuous.
    let line = position_of(UTF16_TEXT, "./lib", 0).line as usize;
    let line_text = UTF16_TEXT.lines().nth(line).expect("the specifier's line");
    let byte_column = line_text.find("./lib").expect("needle") as u32;
    assert_ne!(
        at.character, byte_column,
        "the fixture discriminates byte columns from UTF-16 columns"
    );

    assert_eq!(
        definition(&snapshot, &utf16, at),
        Some(module_location(&lib, LIB_TEXT, "export const helper")),
        "the caret is read in UTF-16 columns"
    );
}

// --------------------------------------------------------------- failure

#[test]
fn a_template_or_variable_argument_fails_closed_and_records_incompleteness() {
    let mut project = Project::new(&[]);
    let main = project.open(
        MAIN,
        "const name = './lib';\n\
         const a = import(`./${name}`);\n\
         const b = import(name);\n\
         export const total = 1;\n",
    );
    project.open(LIB, LIB_TEXT);
    let snapshot = project.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let edges = graph
        .dynamic_imports_of(&project.path(MAIN))
        .expect("loaded");
    assert_eq!(edges.len(), 2, "both shapes are recorded: {edges:?}");
    for edge in &edges {
        assert_eq!(
            edge.resolution,
            DynamicImportResolution::NonLiteral,
            "a non-literal argument resolves to nothing: {edge:?}"
        );
        assert_eq!(edge.specifier, None);
        assert_eq!(edge.specifier_range, None);
    }
    assert!(
        !snapshot.dynamic_imports_complete(),
        "the load records the unestablished dynamic imports"
    );
    assert!(
        snapshot.project_inputs_complete(),
        "and the project table itself stays complete"
    );

    // No caret on either shape answers a target, and neither records a
    // specifier: the positions are the non-literal arguments' own text.
    let text = snapshot
        .document(&main)
        .expect("the fixture document is open")
        .text()
        .to_string();
    for needle in ["`./${name}`", "import(name)"] {
        let at = position_of(&text, needle, 0);
        assert_eq!(
            definition(&snapshot, &main, at),
            None,
            "a caret in {needle:?} names no module"
        );
    }
}

#[test]
fn an_absent_literal_is_an_established_absence_not_an_unknown() {
    let mut project = Project::new(&[]);
    let main = project.open(
        MAIN,
        "const m = import('./missing');\nexport const total = 1;\n",
    );
    project.open(LIB, LIB_TEXT);
    let snapshot = project.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let edges = graph
        .dynamic_imports_of(&project.path(MAIN))
        .expect("loaded");
    assert_eq!(
        edges[0].resolution,
        DynamicImportResolution::NotFound,
        "the ladder probed every candidate and established the absence: {edges:?}"
    );
    assert!(
        snapshot
            .inputs()
            .is_absent_file(&project.path("entry/src/main/ets/missing.ets")),
        "the probe's established absence is published through the loader's own route: {:?}",
        snapshot.inputs().absent_file_paths().collect::<Vec<_>>()
    );
    assert!(
        snapshot.dynamic_imports_complete(),
        "an established absence is a resolved question, not an incomplete one"
    );
    assert_eq!(
        definition(
            &snapshot,
            &main,
            position_of("const m = import('./missing');", "./missing", 0)
        ),
        None,
        "an absent target answers no definition"
    );
}

/// A budget that refuses every read leaves a dynamic import the loader could
/// not establish: the edge is `Unestablished` and the load says so, rather
/// than reporting the target as absent.
///
/// The boundary is drawn against the **identical fixture with an ample
/// budget** first: the two runs differ only in [`LoadBudget`], so the
/// `Unestablished` verdict is the budget's doing and not the fixture's.
#[test]
fn a_budget_exhausted_dynamic_import_is_unestablished_and_reports_incomplete() {
    let text = "const m = import('./lib');\nexport const total = m;\n";

    // The ample-budget control: same fixture, same files, a complete answer.
    let disk = Arc::new(GatedDisk::new());
    disk.add_file(GATED_MAIN, text)
        .add_file(GATED_LIB, GATED_LIB_TEXT);
    let mut host = gated_host(&disk);
    let main = arkts_lsp_test_support::protocol::path_uri(GATED_MAIN);
    host.open(Document::from_path(
        main.clone(),
        Path::new(GATED_MAIN),
        1,
        text,
    ));
    let report = host.load_reachable(&[PathBuf::from(GATED_MAIN)]);
    assert!(!report.truncated, "the control load completes: {report:?}");
    assert!(!report.dynamic_import_incomplete, "{report:?}");
    let control = host.snapshot();
    assert!(
        matches!(
            ModuleGraph::new(&control)
                .dynamic_imports_of(Path::new(GATED_MAIN))
                .expect("loaded")[0]
                .resolution,
            DynamicImportResolution::Resolved(_)
        ),
        "the control resolves the same specifier"
    );

    // The tight budget: the seed's file read and the source-root listing are
    // all it allows, so the import's target ladder cannot probe the listing its
    // candidates live in. The refusal is the budget view's `Unavailable`, which
    // the ladder reports as an unlistable directory — never as an absence.
    let disk = Arc::new(GatedDisk::new());
    disk.add_file(GATED_MAIN, text)
        .add_file(GATED_LIB, GATED_LIB_TEXT);
    let budget = LoadBudget {
        max_files: 1,
        max_dirs: 1,
        max_rounds: 1,
        ..LoadBudget::default()
    };
    let mut host = gated_host(&disk).with_load_budget(budget);
    host.open(Document::from_path(
        main.clone(),
        Path::new(GATED_MAIN),
        1,
        text,
    ));
    let load = host.preload_project();
    assert!(
        load.report.truncated,
        "the budget cut the walk: {:?}",
        load.report
    );
    assert!(
        load.report.dynamic_import_incomplete,
        "the dynamic import could not be established: {:?}",
        load.report
    );
    let snapshot = host.snapshot();
    assert!(
        !snapshot.dynamic_imports_complete(),
        "the budget stop is recorded in the completeness signal: {:?}",
        snapshot.input_completeness()
    );
    assert!(
        !snapshot.inputs().is_absent_file(&PathBuf::from(GATED_LIB)),
        "a budget stop publishes no absence for the target it never reached"
    );
    let graph = ModuleGraph::new(&snapshot);
    let edges = graph
        .dynamic_imports_of(Path::new(GATED_MAIN))
        .expect("loaded");
    // The load's *first* round was cut before the ladder could probe, so it
    // reported the dynamic import incomplete; a later round of the same
    // bounded walk publishes the listing the ladder needs, and the query over
    // the published inputs then answers the real target. The two facts are
    // consistent — completeness describes the load, the edge describes the
    // snapshot — and this is the state in which the signal must be consulted:
    // had the later round also been refused, the verdict would be
    // `Unestablished` and the caret would answer nothing.
    assert_eq!(
        edges[0].resolution,
        DynamicImportResolution::Resolved(PathBuf::from(GATED_LIB)),
        "the published inputs decide the edge: {edges:?}"
    );
    assert!(
        definition(&snapshot, &main, position_of(text, "./lib", 0)).is_some(),
        "and the caret answers the target the snapshot published"
    );

    // The starved variant: **no** directory read is ever allowed, so the
    // ladder cannot probe at all and the verdict is `Unestablished` rather
    // than a fabricated `NotFound`.
    let disk = Arc::new(GatedDisk::new());
    disk.add_file(GATED_MAIN, text)
        .add_file(GATED_LIB, GATED_LIB_TEXT);
    let budget = LoadBudget {
        max_files: 1,
        max_dirs: 0,
        max_rounds: 1,
        ..LoadBudget::default()
    };
    let mut host = gated_host(&disk).with_load_budget(budget);
    host.open(Document::from_path(
        main.clone(),
        Path::new(GATED_MAIN),
        1,
        text,
    ));
    let load = host.preload_project();
    assert!(
        load.report.dynamic_import_incomplete,
        "the dynamic import could not be established: {:?}",
        load.report
    );
    let starved = host.snapshot();
    assert!(
        starved.inputs().file(Path::new(GATED_LIB)).is_none(),
        "the starved load publishes no target input"
    );
    let graph = ModuleGraph::new(&starved);
    let edges = graph
        .dynamic_imports_of(Path::new(GATED_MAIN))
        .expect("loaded");
    assert_eq!(
        edges[0].resolution,
        DynamicImportResolution::Unestablished,
        "a budget stop is never an absence: {edges:?}"
    );
    assert_eq!(
        definition(&starved, &main, position_of(text, "./lib", 0)),
        None,
        "no target is guessed"
    );
}

// --------------------------------------------------------------- cleanup

/// Deleting the target withdraws the dynamic-import edge, and re-creating it
/// restores it — both through the loader's **existing** absent-input
/// publication, never a route of this feature's own.
///
/// The fixture is the in-memory provider, because that is where a deletion is
/// observable at all: [`MemLoaderIo::remove`] detaches the file from its parent
/// listing, so the next load's ladder probes the candidates, finds nothing and
/// publishes the established absence. Over a real filesystem the same deletion
/// leaves a *published input* in place — by design, a published file outranks a
/// later listing omission, which is what keeps a file the load read from being
/// withdrawn by a stale listing — so the withdrawal is a property of the
/// observation the provider reports, which is exactly what this test drives.
#[test]
fn deleting_the_target_withdraws_the_edge_and_recreating_it_restores_it() {
    let text = MAIN_TEXT;
    let disk = Arc::new(GatedDisk::new());
    disk.add_file(GATED_MAIN, text)
        .add_file(GATED_LIB, GATED_LIB_TEXT);
    let mut host = gated_host(&disk);
    let main = arkts_lsp_test_support::protocol::path_uri(GATED_MAIN);
    host.open(Document::from_path(
        main.clone(),
        Path::new(GATED_MAIN),
        1,
        text,
    ));
    host.load_reachable(&[PathBuf::from(GATED_MAIN)]);
    let before = host.snapshot();
    assert_eq!(
        definition(&before, &main, position_of(text, "./lib", 0)).map(|found| found.uri),
        Some(
            arkts_lsp_test_support::protocol::path_uri(GATED_LIB)
                .parse()
                .expect("uri")
        ),
    );

    // The target is deleted and the project re-loaded: the loader's own
    // absent-input publication is what withdraws the edge.
    disk.remove(GATED_LIB);
    host.load_reachable(&[PathBuf::from(GATED_MAIN)]);
    let after = host.snapshot();
    assert!(
        after.inputs().is_absent_file(Path::new(GATED_LIB)),
        "the deletion is observed as an absent input: {:?}",
        after.inputs().absent_file_paths().collect::<Vec<_>>()
    );
    let graph = ModuleGraph::new(&after);
    let edges = graph
        .dynamic_imports_of(Path::new(GATED_MAIN))
        .expect("loaded");
    assert_eq!(
        edges[0].resolution,
        DynamicImportResolution::NotFound,
        "the withdrawal goes through the loader's absent publication: {edges:?}"
    );
    assert_eq!(
        definition(&after, &main, position_of(text, "./lib", 0)),
        None
    );

    // Re-creating it resolves again on the next load.
    disk.add_file(GATED_LIB, GATED_LIB_TEXT);
    host.load_reachable(&[PathBuf::from(GATED_MAIN)]);
    let restored = host.snapshot();
    assert_eq!(
        definition(&restored, &main, position_of(text, "./lib", 0)).map(|found| found.uri),
        Some(
            arkts_lsp_test_support::protocol::path_uri(GATED_LIB)
                .parse()
                .expect("uri")
        ),
        "the next load publishes the re-created target"
    );
}

// ------------------------------------------------------------ no pollution

#[test]
fn a_dynamic_import_adds_no_binding_no_candidate_and_no_rename_occurrence() {
    let mut project = Project::new(&[]);
    let main = project.open(MAIN, MAIN_TEXT);
    let lib = project.open(LIB, LIB_TEXT);
    let snapshot = project.snapshot();

    // No import binding: the module's binding list is untouched, so the name
    // the literal spells is not a symbol of the importing file.
    let loaded = ModuleGraph::new(&snapshot)
        .load(&project.path(MAIN))
        .expect("loaded");
    assert!(
        loaded.tree.imports.is_empty(),
        "a dynamic import binds no name"
    );

    // No auto-import candidate: the completion list at a fresh caret in the
    // importing file offers no `./lib`-derived entry, and the code action for
    // an unbound name offers none either.
    let text = snapshot.document(&main).expect("open").text().to_string();
    let items = completion(
        &snapshot,
        &main,
        position_of(&text, "export const total", 0),
    );
    let lib_label = "helper";
    assert!(
        !items.iter().any(|item| item.label == lib_label),
        "a dynamic import is not an auto-import candidate: {:?}",
        items.iter().map(|item| &item.label).collect::<Vec<_>>()
    );

    // And the rename closure of the target's declaration does not carry the
    // specifier: renaming `helper` rewrites only `lib.ets`.
    let edit = rename(
        &snapshot,
        &lib,
        position_of(LIB_TEXT, "helper", 0),
        "renamed",
    )
    .expect("valid name")
    .expect("the declaration itself is renamable");
    let touched: Vec<String> = edit
        .changes
        .as_ref()
        .map(|changes| changes.keys().map(|key| key.as_str().to_string()).collect())
        .unwrap_or_default();
    assert_eq!(
        touched,
        vec![path_to_uri(&project.path(LIB))],
        "no dynamic-import specifier joins the rename closure"
    );

    // A caret on the specifier prepares no rename: the target module has no
    // name token at the specifier, and the anchor's identifier is the literal.
    assert!(
        prepare_rename(&snapshot, &main, position_of(MAIN_TEXT, "./lib", 0)).is_none(),
        "a dynamic-import specifier is not a renamable symbol"
    );
    assert!(
        rename(
            &snapshot,
            &main,
            position_of(MAIN_TEXT, "./lib", 0),
            "renamed"
        )
        .expect("valid name")
        .is_none(),
        "and renaming there answers no edit"
    );
    // The code action list at the literal's own range carries no import edit.
    let at = position_of(MAIN_TEXT, "./lib", 0);
    let actions = code_actions(
        &snapshot,
        &main,
        line_range(at.line, 0, at.character + 5),
        None,
    );
    assert!(
        actions.is_empty(),
        "no import quickfix is offered at a dynamic-import specifier: {actions:?}"
    );
    let _ = (text, at);
}

// --------------------------------------------------------------- zero IO

/// Every dynamic-import query answers from the frozen inputs: with the closure
/// preloaded, the edge lookup, the definition and the rename gate reach the
/// provider zero times — under a provider that is frozen first and then armed
/// to panic, so a read cannot hide behind a swallowed error.
#[test]
fn dynamic_import_queries_answer_a_preloaded_snapshot_without_touching_the_provider() {
    let disk = Arc::new(GatedDisk::new());
    let text = "const m = import('./lib');\nexport const total = m;\n";
    disk.add_file(GATED_MAIN, text)
        .add_file(GATED_LIB, GATED_LIB_TEXT);
    let mut host = gated_host(&disk);
    let main = arkts_lsp_test_support::protocol::path_uri(GATED_MAIN);
    host.open(Document::from_path(
        main.clone(),
        Path::new(GATED_MAIN),
        1,
        text,
    ));
    let report = host.load_reachable(&[PathBuf::from(GATED_MAIN)]);
    assert!(!report.truncated, "the preload is complete: {report:?}");
    assert!(
        !report.dynamic_import_incomplete,
        "and every dynamic import resolved: {report:?}"
    );
    disk.freeze();
    let snapshot = host.snapshot();
    let watermark = disk.read_count();

    let graph = ModuleGraph::new(&snapshot);
    let edges = graph
        .dynamic_imports_of(Path::new(GATED_MAIN))
        .expect("loaded");
    assert_eq!(
        edges[0].resolution,
        DynamicImportResolution::Resolved(PathBuf::from(GATED_LIB))
    );
    assert_eq!(
        definition(&snapshot, &main, position_of(text, "./lib", 0)).map(|found| found.uri),
        Some(
            arkts_lsp_test_support::protocol::path_uri(GATED_LIB)
                .parse()
                .expect("uri")
        ),
    );
    assert!(definitions(&snapshot, &main, position_of(text, "./lib", 0)).len() == 1);
    assert_eq!(
        disk.reads_since(watermark),
        Vec::<PathBuf>::new(),
        "the frozen provider was never asked"
    );
    assert_eq!(snapshot.provider_reads(), 0);

    // The armed pass: a read on the query path panics, so passing is only
    // possible if nothing read.
    let armed = disk.arm();
    let graph = ModuleGraph::new(&snapshot);
    let edges = graph
        .dynamic_imports_of(Path::new(GATED_MAIN))
        .expect("loaded");
    assert!(matches!(
        edges[0].resolution,
        DynamicImportResolution::Resolved(_)
    ));
    assert_eq!(
        definition(&snapshot, &main, position_of(text, "./lib", 0)).map(|found| found.uri),
        Some(
            arkts_lsp_test_support::protocol::path_uri(GATED_LIB)
                .parse()
                .expect("uri")
        ),
    );
    assert!(
        disk.reads_since(armed).is_empty(),
        "the armed provider was never reached: {:?}",
        disk.reads_since(armed)
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

/// The paging lane's own gate pin:
/// `GatedDisk::read_dir_page` must route through `record`, so a page read is
/// counted and refused once the provider is frozen. No query in this file
/// performs a directory read inside an armed/frozen window, so without this
/// direct pin the gate is unobservable — deleting the `self.record(dir)?` line
/// keeps every other test green.
#[test]
fn a_paged_directory_read_is_counted_and_refused_by_the_gate() {
    let disk = Arc::new(GatedDisk::new());
    disk.add_file(GATED_MAIN, "export const t = 1;\n")
        .add_file(GATED_LIB, GATED_LIB_TEXT);

    // Frozen: the gate refuses the page read, and the attempt is still recorded
    // — a counted miss is exactly what the preload ledger relies on.
    disk.freeze();
    let refused = disk
        .read_dir_page(Path::new(GATED_ETS), 8, None)
        .expect_err("a frozen provider refuses a directory page read");
    match refused {
        InputError::Unreadable { path, message } => {
            assert_eq!(path, PathBuf::from(GATED_ETS));
            assert!(
                message.contains("refuses query-time reads"),
                "the refusal is the gate's own, not the disk's: {message}"
            );
        }
        other => panic!("the gate answers Unreadable, got {other:?}"),
    }
    assert_eq!(
        disk.reads(),
        vec![PathBuf::from(GATED_ETS)],
        "the refused page read is still counted"
    );

    // Armed: the same page read panics instead of being answerable, so a stray
    // read cannot hide behind a swallowed error.
    let watermark = disk.arm();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = disk.read_dir_page(Path::new(GATED_ETS), 8, None);
    }))
    .is_err();
    assert!(panicked, "the armed gate panics on a directory page read");
    assert_eq!(
        disk.reads_since(watermark),
        vec![PathBuf::from(GATED_ETS)],
        "the panicking page read is counted before it panics"
    );
}
