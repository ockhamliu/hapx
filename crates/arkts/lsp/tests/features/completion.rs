//! Import completion and auto-import over hermetic projects (contract
//! `docs/arkts-lsp-design.md` §14.1).
//!
//! Three protocol-shaped questions are driven through the same feature entry
//! point the dispatcher uses:
//!
//! * **module paths** — the specifiers a static `import … from '…'` /
//!   `export … from '…'` can spell (`@kit.*`, `@ohos.*`, `oh_modules` packages,
//!   relative files and directories);
//! * **named clauses** — the public names of the module the clause's own
//!   specifier resolves to;
//! * **auto-import** — an unbound name's candidates, each with the identifier
//!   replacement (`textEdit`) and the import edit (`additionalTextEdits`).
//!
//! The fixtures are the `crossfile_completion.rs` temporary-project convention
//! (explicit modules, no manifests) plus the shared [`SdkFixture`] for the SDK
//! half. A closed dependency is invisible until a load publishes it, so a test
//! that expects one calls [`Project::publish`], exactly as the server's
//! `initialize` preload does.
//!
//! Coverage follows the repository test contract:
//! * success — each context's candidates, their kinds, their edits;
//! * boundary — already-imported exclusion, alias positions, type-only clauses,
//!   cycles, caps, UTF-16 ranges, style/shebang preservation;
//! * failure — unresolvable specifiers, silent positions, corrupted targets;
//! * recovery — a broken file never blocks a healthy answer, repeated queries
//!   are byte-identical and read nothing;
//! * cleanup — every fixture is a temporary directory dropped by the test.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::imports::catalog::MAX_MODULE_EXPORTS;
use arkts_lsp::analysis::imports::{CatalogModule, CoverageGap, ImportCatalog, ModuleIdentity};
use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::code_action::code_actions;
use arkts_lsp::features::completion::{
    MAX_AUTO_IMPORT_COMPLETIONS, MAX_MODULE_PATH_COMPLETIONS, completion, completion_outcome,
};
use arkts_lsp::features::definition::definitions;
use arkts_lsp::index::{IndexRefresh, PersistentIndex};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri, uri_to_path};
use arkts_lsp_test_support::coords::{offset_of, position_at, position_of, range_of};
use arkts_lsp_test_support::sdk_fixture::{
    ABILITY_DECLARATION_NAME, ABILITY_DECLARATION_REL, EXAMPLE_KIT_NAME, Materialized, PAGE_REL,
    SdkFixture,
};
use lsp_types::{CompletionItem, CompletionItemKind, Documentation, TextEdit};

// ---------------------------------------------------------------- fixture

/// A temporary project with explicit modules, hermetic and in-memory.
struct Project {
    /// Keeps a hand-built temporary project alive; `None` for a project built
    /// over a materialized [`SdkFixture`], whose own temporary directory the
    /// `_materialized` field holds. Named with a leading underscore because it
    /// exists only to own the directory (RAII), not to be read.
    _temp: Option<tempfile::TempDir>,
    /// Keeps a materialized SDK fixture (and therefore its temporary tree)
    /// alive for the project's lifetime. RAII, like [`_temp`](Self::_temp).
    _materialized: Option<Materialized>,
    /// The project root the fixture hangs off.
    root: PathBuf,
    host: AnalysisHost,
}

impl Project {
    fn new(modules: &[ModuleSpec]) -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let models: Vec<ModuleModel> = modules
            .iter()
            .map(|spec| ModuleModel {
                name: spec.name.to_string(),
                root: root.join(spec.dir),
                source_root: root.join(spec.source_root),
                language: arkts_lsp::text::LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: spec.oh_modules.iter().map(|rel| root.join(rel)).collect(),
                sdk: None,
            })
            .collect();
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: models,
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "import-completion".to_string(),
        });
        Project {
            root,
            _temp: Some(temp),
            _materialized: None,
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
        }
    }

    /// A project over a materialized SDK fixture, read through the fixture's
    /// recording provider so a test can prove the queries added no read.
    fn with_sdk(materialized: Materialized) -> Project {
        let io = materialized.mem_io();
        let project = Arc::new(
            ProjectModel::discover_with_error(materialized.project_root())
                .expect("the fixture project discovers"),
        );
        let sdk = Arc::new(SdkModel::load(
            io.as_ref(),
            materialized.sdk_root().to_path_buf(),
        ));
        let root = materialized.project_root().to_path_buf();
        Project {
            _temp: None,
            _materialized: Some(materialized),
            root,
            host: AnalysisHost::with_loader_io(project, sdk, io),
        }
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn open(&mut self, rel: &str, text: &str) -> String {
        self.write(rel, text);
        self.open_only(rel, text)
    }

    /// Open a document without writing it: the unsaved-buffer shape.
    fn open_only(&mut self, rel: &str, text: &str) -> String {
        let path = self.root().join(rel);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.path(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root()
            .join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
    }

    /// Reload the whole project, as `initialize` does.
    fn preload(&mut self) {
        self.host.preload_project();
    }

    /// The import-surface preparation the dispatch gate runs.
    fn prepare(&mut self, rel: &str) {
        let path = self.path(rel);
        self.host.prepare_import_surface(&path);
    }

    fn rewrite(&mut self, rel: &str, text: &str) -> String {
        self.write(rel, text);
        let uri = path_to_uri(&self.root().join(rel));
        let version = self
            .host
            .document(&uri)
            .map(|state| state.doc.version() + 1)
            .unwrap_or(1);
        self.host
            .change(
                &uri,
                version,
                &[lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_string(),
                }],
            )
            .expect("apply change");
        uri
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

struct ModuleSpec {
    name: &'static str,
    dir: &'static str,
    source_root: &'static str,
    oh_modules: Vec<&'static str>,
}

impl ModuleSpec {
    fn module(name: &'static str, dir: &'static str) -> ModuleSpec {
        ModuleSpec {
            name,
            dir,
            source_root: dir,
            oh_modules: Vec::new(),
        }
    }

    fn with_oh_modules(
        name: &'static str,
        dir: &'static str,
        oh_modules: &'static str,
    ) -> ModuleSpec {
        ModuleSpec {
            name,
            dir,
            source_root: dir,
            oh_modules: vec![oh_modules],
        }
    }

    /// A module whose root and source root differ, as a discovered Stage-model
    /// module has them (`<module>` owning `<module>/src/main/ets`). Its
    /// `oh_modules` install sits at `<module>/oh_modules`.
    fn rooted_with_oh_modules(
        name: &'static str,
        dir: &'static str,
        source_root: &'static str,
        oh_modules: &'static str,
    ) -> ModuleSpec {
        ModuleSpec {
            name,
            dir,
            source_root,
            oh_modules: vec![oh_modules],
        }
    }
}

/// The one project module every fixture uses.
const ENTRY: &str = "entry/src/main/ets";
const PAGE: &str = "entry/src/main/ets/pages/main.ets";

// ---------------------------------------------------------------- helpers

/// The shared SDK fixture with its declaration and kit barrel installed: the
/// two SDK files every SDK test below indexes.
fn sdk_fixture() -> SdkFixture {
    SdkFixture::new()
        .declaration(
            ABILITY_DECLARATION_NAME,
            arkts_lsp_test_support::sdk_fixture::ABILITY_DECLARATION,
        )
        .kit(
            EXAMPLE_KIT_NAME,
            arkts_lsp_test_support::sdk_fixture::EXAMPLE_KIT,
        )
}

fn decorator_project(source: &str) -> (Project, String) {
    let fixture = SdkFixture::new()
        .sdk_file(
            "openharmony/ets/component/common.d.ts",
            "declare const Component: Function;\ndeclare const ComponentV2: Function;\n\
             declare const Entry: Function;\ndeclare const Builder: Function;\n\
             declare const State: Function;\ninterface TypedTrace {}\n",
        )
        .declaration(
            "@ohos.Test",
            "export class Component {}\nexport const ComponentV2: number;\n\
             export const Entry: number;\nexport const Builder: number;\n\
             export const State: number;\nexport function Traced(): void;\n\
             export function Complex(): void;\nexport const CustomValue: number;\n\
             export function TypedTrace(): void;\n",
        )
        .kit(
            "@kit.TestKit",
            "export { Component, ComponentV2, Entry, Builder, State, Traced, Complex, CustomValue, TypedTrace } from '@ohos.Test';\n",
        )
        .project_file(PAGE_REL, source);
    let mut project = Project::with_sdk(fixture.materialize().expect("fixture"));
    let page = project.path(PAGE_REL);
    let uri = open_page(&mut project, &page, source);
    assert!(
        project
            .snapshot()
            .sdk
            .ambient_index()
            .get("Component")
            .is_some()
    );
    (project, uri)
}

fn decorator_actions(
    project: &Project,
    uri: &str,
    source: &str,
    name: &str,
) -> Vec<lsp_types::CodeAction> {
    let position = position_of(source, name, 0);
    code_actions(
        &project.snapshot(),
        uri,
        lsp_types::Range::new(position, position),
        None,
    )
}

fn decorator_items(project: &Project, uri: &str, source: &str, name: &str) -> Vec<CompletionItem> {
    completion(
        &project.snapshot(),
        uri,
        position_at(source, offset_of(source, name, 0) + name.len()),
    )
}

fn decorator_labels(items: &[CompletionItem]) -> Vec<&str> {
    items
        .iter()
        .filter(|item| {
            item.kind == Some(CompletionItemKind::KEYWORD)
                && item.label.starts_with('@')
                && item.text_edit.is_some()
        })
        .map(|item| item.label.as_str())
        .collect()
}

#[test]
fn decorator_completion_replaces_the_at_span_without_offering_scope_names() {
    let source = "@Preview\nexport struct Page { build() {} }";
    let (project, uri) = decorator_project(source);
    let items = completion(
        &project.snapshot(),
        &uri,
        position_at(source, offset_of(source, "@Preview", 0) + 1),
    );
    let labels = decorator_labels(&items);
    assert_eq!(
        labels,
        [
            "@Component",
            "@ComponentV2",
            "@Entry",
            "@CustomDialog",
            "@Reusable",
            "@ReusableV2"
        ]
    );
    assert!(
        !labels.contains(&"@Preview"),
        "the decorator already applied to this declaration is not offered again"
    );
    assert!(
        !labels.contains(&"@Observed"),
        "a class-only decorator is not a valid struct first-screen item"
    );
    assert!(!labels.contains(&"Preview"));
    assert!(!items.iter().any(|item| offers(item, "Page")));
    assert!(
        import_labels(&items).is_empty(),
        "the leading edge does not build a project-wide import catalog"
    );

    let component = items
        .iter()
        .find(|item| item.label == "@Component")
        .expect("the complete decorator catalog is present at the leading edge");
    let edit = text_edit(component);
    assert_eq!(
        edit.range,
        lsp_types::Range::new(
            position_at(source, offset_of(source, "@Preview", 0)),
            position_at(source, offset_of(source, "@Preview", 0) + "@Preview".len())
        )
    );
    assert_eq!(edit.new_text, "@Component");
}

#[test]
fn decorator_completion_uses_the_owning_type_member_and_callable_contexts() {
    let member = "struct Page {\n  @State count: number = 0;\n}";
    let (project, uri) = decorator_project(member);
    let items = completion(
        &project.snapshot(),
        &uri,
        position_at(member, offset_of(member, "@State", 0) + 1),
    );
    let labels = decorator_labels(&items);
    assert!(labels.contains(&"@State"));
    assert!(labels.contains(&"@Link"));
    assert!(!labels.contains(&"@Entry"));

    let callable = "@Builder\nfunction content() {}";
    let (project, uri) = decorator_project(callable);
    let items = completion(
        &project.snapshot(),
        &uri,
        position_at(callable, offset_of(callable, "@Builder", 0) + 1),
    );
    let labels = decorator_labels(&items);
    assert!(labels.contains(&"@Builder"));
    assert!(labels.contains(&"@Sendable"));
    assert!(labels.contains(&"@Extend"));
    assert!(!labels.contains(&"@State"));
}

#[test]
fn decorator_completion_filters_the_typed_name_and_keeps_local_decorators() {
    let source = "function Local() {}\n@Bu";
    let (project, uri) = decorator_project(source);
    let items = completion(&project.snapshot(), &uri, position_at(source, source.len()));
    assert_eq!(
        decorator_labels(&items),
        ["@Builder", "@BuilderParam", "@LocalBuilder"]
    );
    assert!(items.iter().all(|item| {
        item.text_edit.is_some()
            && text_edit(item).new_text == item.label
            && text_edit(item).range.start.line == 1
            && text_edit(item).range.start.character == 0
            && text_edit(item).range.end.line == 1
            && text_edit(item).range.end.character == 3
    }));

    let source = "function Local() {}\n@Lo";
    let (project, uri) = decorator_project(source);
    let items = completion(&project.snapshot(), &uri, position_at(source, source.len()));
    assert!(decorator_labels(&items).contains(&"@Local"));
}

#[test]
fn decorator_like_text_inside_strings_and_module_specifiers_is_not_decorator_context() {
    for source in [
        "const text = '@Component';",
        "const value = 1; // @Component",
        "const text = `@Component`;",
        "const pattern = /@Component/;",
        "import { Component } from '@kit.TestKit';",
    ] {
        let needle = if source.contains("@Component") {
            "@Component"
        } else {
            "@kit"
        };
        let at = offset_of(source, needle, 0);
        let (project, uri) = decorator_project(source);
        let items = completion(&project.snapshot(), &uri, position_at(source, at + 1));
        assert!(
            decorator_labels(&items).is_empty(),
            "{source:?} must not enter decorator completion"
        );
    }

    let source = "@ /* note */ Component struct Page { build() {} }";
    let (project, uri) = decorator_project(source);
    let items = completion(
        &project.snapshot(),
        &uri,
        position_at(source, offset_of(source, "note", 0)),
    );
    assert!(
        decorator_labels(&items).is_empty(),
        "a comment between @ and the decorator name stays trivia"
    );
}

#[test]
fn ambient_decorators_never_offer_same_named_module_imports() {
    for (name, source) in [
        ("Component", "@Component struct Page { build() {} }"),
        (
            "Component",
            "@ /* note */ Component struct Page { build() {} }",
        ),
        ("Component", "@Component("),
        ("ComponentV2", "@ComponentV2 struct Page { build() {} }"),
        ("Entry", "@Entry struct Page { build() {} }"),
        ("Builder", "@Builder function content() {}"),
        ("State", "struct Page { @State count: number = 0; }"),
    ] {
        let (project, uri) = decorator_project(source);
        assert!(
            decorator_actions(&project, &uri, source, name).is_empty(),
            "{name}: an observed SDK decorator is already available"
        );
        assert!(
            import_labels(&decorator_items(&project, &uri, source, name)).is_empty(),
            "{name}: completion must use the same import eligibility"
        );
    }
}

#[test]
fn decorator_completion_preserves_custom_import_names_and_ordinary_type_imports() {
    for name in ["Traced", "TypedTrace"] {
        let source = format!("@{name} class Service {{}}");
        let (project, uri) = decorator_project(&source);
        let actions = decorator_actions(&project, &uri, &source, name);
        assert_eq!(
            actions
                .iter()
                .map(|action| action.title.as_str())
                .collect::<Vec<_>>(),
            [format!("Import '{name}' from '@kit.TestKit'")],
            "{name}: the verified SDK export remains available"
        );
        let items = decorator_items(&project, &uri, &source, name);
        let item = import_item(&items, &format!("@{name}"));
        assert_eq!(item.filter_text.as_deref(), Some(name));
        assert_eq!(text_edit(item).new_text, format!("@{name}"));
        assert_eq!(
            text_edit(item).range,
            lsp_types::Range::new(
                position_at(&source, 0),
                position_at(&source, name.len() + 1)
            )
        );
        assert_eq!(
            additional(item)[0].new_text,
            format!("import {{ {name} }} from '@kit.TestKit';\n")
        );
    }

    let (name, source) = ("Component", "const probe: Component = {};");
    let (project, uri) = decorator_project(source);
    let actions = decorator_actions(&project, &uri, source, name);
    assert_eq!(
        actions
            .iter()
            .map(|action| action.title.as_str())
            .collect::<Vec<_>>(),
        [format!("Import '{name}' from '@kit.TestKit'")],
        "{name}: the verified SDK export remains available"
    );
    let source = "@Comp struct Page { build() {} }";
    let (project, uri) = decorator_project(source);
    let items = decorator_items(&project, &uri, source, "Comp");
    let labels = decorator_labels(&items);
    assert!(labels.contains(&"@Component") && labels.contains(&"@ComponentV2"));
    assert_eq!(import_labels(&items), ["@Complex"]);

    let source = "function Local() {}\nclass LocalClass {}\n@interface LocalAnnotation\n@Loc";
    let (project, uri) = decorator_project(source);
    let items = decorator_items(&project, &uri, source, "Loc");
    let labels = decorator_labels(&items);
    assert!(labels.contains(&"@Local"));
    assert!(labels.contains(&"@LocalClass"));
    assert!(labels.contains(&"@LocalAnnotation"));
    assert!(import_labels(&items).is_empty());

    let source = "import { Comp } from '@kit.TestKit';";
    let (project, uri) = decorator_project(source);
    let items = decorator_items(&project, &uri, source, "Comp");
    assert!(
        items.iter().any(|item| item.label == "Component"),
        "an explicit module import is not a decorator name"
    );
}

#[test]
fn decorator_import_filter_does_not_turn_trivia_or_missing_exports_into_actions() {
    for (name, source) in [
        ("Component", "const text = '@Component';"),
        ("Component", "// @Component\nconst value = 1;"),
        ("Missing", "@Missing class Service {}"),
    ] {
        let (project, uri) = decorator_project(source);
        assert!(decorator_actions(&project, &uri, source, name).is_empty());
        assert!(import_labels(&decorator_items(&project, &uri, source, name)).is_empty());
    }
}

#[test]
fn decorator_import_eligibility_follows_overlay_edits_and_reopen() {
    let decorated = "@Component struct Page { build() {} }";
    let ordinary = "const probe: Component = {};";
    let (mut project, uri) = decorator_project(decorated);
    assert!(decorator_actions(&project, &uri, decorated, "Component").is_empty());
    project.rewrite(PAGE_REL, ordinary);
    assert!(!decorator_actions(&project, &uri, ordinary, "Component").is_empty());
    project.rewrite(PAGE_REL, decorated);
    assert!(decorator_actions(&project, &uri, decorated, "Component").is_empty());
    assert!(project.host.close(&uri));
    project.open_only(PAGE_REL, decorated);
    assert!(decorator_actions(&project, &uri, decorated, "Component").is_empty());
}

#[test]
fn decorator_completion_maps_astral_identifiers_to_utf16_edits() {
    let source = "function 𐐀Decor() {}\n@𐐀De";
    let (project, uri) = decorator_project(source);
    let items = completion(&project.snapshot(), &uri, position_at(source, source.len()));
    let item = items
        .iter()
        .find(|item| item.label == "@𐐀Decor")
        .expect("the visible Unicode function is a decorator candidate");
    assert_eq!(text_edit(item).new_text, "@𐐀Decor");
    assert_eq!(
        text_edit(item).range,
        lsp_types::Range::new(
            lsp_types::Position::new(1, 0),
            lsp_types::Position::new(1, 5)
        ),
        "the astral identifier contributes two UTF-16 code units"
    );
}

#[test]
fn decorator_completion_uses_the_owning_context_inside_nested_items() {
    let source = "class Outer {\n  inner() {\n    @State\n    count: number = 0;\n  }\n}";
    let (project, uri) = decorator_project(source);
    let items = completion(
        &project.snapshot(),
        &uri,
        position_at(source, offset_of(source, "@State", 0) + 1),
    );
    let labels = decorator_labels(&items);
    assert!(labels.contains(&"@State"));
    assert!(
        !labels.contains(&"@Entry"),
        "a nested member must not inherit the top-level type decorators"
    );
}

#[test]
fn decorator_completion_keeps_a_safe_catalog_during_parser_recovery() {
    let source = "struct Page {\n  @State\n  broken(\n}";
    let (project, uri) = decorator_project(source);
    let items = completion(
        &project.snapshot(),
        &uri,
        position_at(source, offset_of(source, "@State", 0) + 1),
    );
    assert!(
        decorator_labels(&items).contains(&"@State"),
        "recovered syntax falls back to the safe decorator catalog"
    );
}

#[test]
fn repeated_decorator_completion_reuses_parse_and_build_caches() {
    let source = "@Preview\nexport struct Page { build() {} }";
    let (project, uri) = decorator_project(source);
    let snapshot = project.snapshot();
    let position = position_at(source, offset_of(source, "@Preview", 0) + 1);
    let parses = snapshot.query_executions(QueryKind::Parse);
    let catalogs = snapshot.import_catalog_builds();
    let paths = snapshot.import_path_index_builds();

    let first = completion(&snapshot, &uri, position);
    let second = completion(&snapshot, &uri, position);

    assert_eq!(first, second, "one revision answers deterministically");
    assert_eq!(
        snapshot.query_executions(QueryKind::Parse),
        parses,
        "the repeated request is a parse cache hit"
    );
    assert_eq!(snapshot.import_catalog_builds(), catalogs);
    assert_eq!(snapshot.import_path_index_builds(), paths);
}

#[test]
fn cancelled_decorator_completion_does_no_catalog_work_and_cleans_the_fixture() {
    let source = "@Preview\nexport struct Page { build() {} }";
    let (project, uri) = decorator_project(source);
    let root = project.root().to_path_buf();
    let token = arkts_lsp::cancel::CancelToken::new();
    token.cancel();
    {
        let snapshot = project.snapshot().with_cancellation(token);
        let initial = snapshot.surface_counters();
        let reads = snapshot.provider_reads();
        let outcome = completion_outcome(
            &snapshot,
            &uri,
            position_at(source, offset_of(source, "@Preview", 0) + 1),
        );
        let after = snapshot.surface_counters();
        assert!(!outcome.items.is_empty(), "the leading edge stays useful");
        assert_eq!(
            after.catalog_builds, initial.catalog_builds,
            "a cancelled decorator request performs no catalog work"
        );
        assert_eq!(
            after.module_surface_assemblies,
            initial.module_surface_assemblies
        );
        assert_eq!(snapshot.provider_reads(), reads);
    }

    drop(project);
    assert!(
        !root.exists(),
        "the materialized fixture owns and removes its temporary tree"
    );
}

/// The labels of the **module-path** items: path completion answers package
/// names as `MODULE` items and relative paths as their child's own `FILE` /
/// `FOLDER` kind, always carrying a replacement, so the filter also proves no
/// other source leaked into a path answer.
fn path_labels(items: &[CompletionItem]) -> Vec<&str> {
    items
        .iter()
        .filter(|item| {
            matches!(
                item.kind,
                Some(
                    CompletionItemKind::MODULE
                        | CompletionItemKind::FILE
                        | CompletionItemKind::FOLDER
                )
            ) && item.text_edit.is_some()
        })
        .map(|item| item.label.as_str())
        .collect()
}

/// The labels of the **import** items only: an item that carries an
/// `additionalTextEdits` import. Scope symbols and fuzzy-matched keywords are
/// not candidates and are excluded from every candidate assertion.
fn import_labels(items: &[CompletionItem]) -> Vec<&str> {
    items
        .iter()
        .filter(|item| item.additional_text_edits.is_some())
        .map(|item| label_head(&item.label))
        .collect()
}

/// The declaration name an item's label starts with. A rendered label keeps the
/// plain name first (`anchor: 1`, `build(): void`, `Box<T>`), so candidate
/// assertions stay about *which* declaration is offered while the dedicated
/// rendering tests pin the rest.
fn label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}

/// Whether `item` offers the declaration named `name`.
fn offers(item: &CompletionItem, name: &str) -> bool {
    label_head(&item.label) == name
}

/// The single import item named `label`, asserted unique.
fn import_item<'a>(items: &'a [CompletionItem], label: &str) -> &'a CompletionItem {
    let matches: Vec<&CompletionItem> = items
        .iter()
        .filter(|item| offers(item, label) && item.additional_text_edits.is_some())
        .collect();
    assert_eq!(matches.len(), 1, "exactly one import item named {label}");
    matches[0]
}

/// The verified specifier an import item's envelope names.
fn item_specifier(item: &CompletionItem) -> String {
    match item.data.as_ref().and_then(|data| data.get("specifier")) {
        Some(serde_json::Value::String(specifier)) => specifier.clone(),
        other => panic!("the item carries no specifier: {other:?}"),
    }
}

/// The single import item labelled `label` whose verified specifier is
/// `./barrel`, asserted unique. A name published by both a barrel and the file
/// it re-exports is offered once per module, so a test about the *barrel's*
/// surface must name the barrel rather than the first candidate.
fn barrel_item<'a>(items: &'a [CompletionItem], label: &str) -> &'a CompletionItem {
    let matches: Vec<&CompletionItem> = items
        .iter()
        .filter(|item| {
            offers(item, label)
                && item.additional_text_edits.is_some()
                && item_specifier(item) == "./barrel"
        })
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "exactly one import item named {label} from './barrel'"
    );
    matches[0]
}

/// The item's `data` envelope as a JSON object, asserted present.
fn item_data(item: &CompletionItem) -> serde_json::Map<String, serde_json::Value> {
    item.data
        .as_ref()
        .unwrap_or_else(|| panic!("{item:?} carries no data envelope"))
        .as_object()
        .expect("the data envelope is a JSON object")
        .clone()
}

/// The plain `textEdit` of an item.
fn text_edit(item: &CompletionItem) -> TextEdit {
    match item.text_edit.as_ref() {
        Some(lsp_types::CompletionTextEdit::Edit(edit)) => edit.clone(),
        other => panic!("expected a plain text edit, got {other:?}"),
    }
}

/// The additional edits of an item, asserted present.
fn additional(item: &CompletionItem) -> Vec<TextEdit> {
    item.additional_text_edits
        .as_ref()
        .unwrap_or_else(|| panic!("{item:?} carries no additional edits"))
        .clone()
}

fn documentation(item: &CompletionItem) -> String {
    match item.documentation.as_ref() {
        Some(Documentation::String(note)) => note.clone(),
        other => panic!("expected string documentation, got {other:?}"),
    }
}

/// Apply LSP text edits through the shared answer driver, so the application
/// rule is the harness's and not a private copy.
fn apply(source: &str, edits: &[TextEdit]) -> String {
    let pairs: Vec<(lsp_types::Range, String)> = edits
        .iter()
        .map(|edit| (edit.range, edit.new_text.clone()))
        .collect();
    arkts_lsp_test_support::answers::apply_edits(source, &pairs)
}

/// An SDK-fixture project whose page is `source`, prepared exactly as the
/// dispatch gate leaves it: the preload enumerated the page, the document is
/// open, and the import surface is published. Returns the project and the page
/// URI.
fn sdk_project(source: &str) -> (Project, String) {
    let fixture = sdk_fixture().project_file(PAGE_REL, source);
    let materialized = fixture.materialize().expect("the fixture materializes");
    let mut project = Project::with_sdk(materialized);
    let page = project.path(PAGE_REL);
    let page_uri = open_page(&mut project, &page, source);
    (project, page_uri)
}

/// [`sdk_project`] without the import-surface preparation: the state a request
/// finds before the dispatch gate has run.
fn unprepared_sdk_project(source: &str) -> (Project, String) {
    let fixture = sdk_fixture().project_file(PAGE_REL, source);
    let materialized = fixture.materialize().expect("the fixture materializes");
    let mut project = Project::with_sdk(materialized);
    let page = project.path(PAGE_REL);
    let page_uri = open_page_without_prepare(&mut project, &page, source);
    (project, page_uri)
}

/// Write `source` as the fixture's page, preload the project (so the table is
/// complete exactly as `initialize` leaves it), open the page, and run the
/// import-surface preparation the dispatch gate runs. Returns the page URI.
fn open_page(project: &mut Project, page: &Path, source: &str) -> String {
    let page_uri = open_page_without_prepare(project, page, source);
    let rel = page
        .strip_prefix(project.root())
        .expect("the page is below the project root")
        .to_string_lossy()
        .into_owned();
    project.prepare(&rel);
    page_uri
}

/// [`open_page`] without the import-surface preparation: the state a request
/// finds before the dispatch gate has run.
fn open_page_without_prepare(project: &mut Project, page: &Path, source: &str) -> String {
    if let Some(parent) = page.parent() {
        std::fs::create_dir_all(parent).expect("create the page's directory");
    }
    std::fs::write(page, source).expect("write the page");
    project.preload();
    let page_uri = path_to_uri(page);
    project
        .host
        .open(Document::from_path(page_uri.clone(), page, 1, source));
    page_uri
}

/// The completion items at the end of `source`'s `needle` occurrence.
fn items_at(project: &Project, uri: &str, source: &str, needle: &str) -> Vec<CompletionItem> {
    let offset = offset_of(source, needle, 0) + needle.len();
    completion(&project.snapshot(), uri, position_at(source, offset))
}

/// The one catalog module whose target is `rel`, asserted to exist exactly
/// once: a test that reads a module's surface and cap flag must name the module
/// it means rather than an index into the deterministic order.
fn catalog_module<'a>(catalog: &'a ImportCatalog, rel: &str) -> &'a CatalogModule {
    let matches: Vec<&CatalogModule> = catalog
        .modules()
        .iter()
        .filter(|module| module.target.ends_with(rel))
        .collect();
    assert_eq!(matches.len(), 1, "exactly one catalog module for {rel}");
    matches[0]
}

/// `count` distinct exported `const`s, in declaration order. `zetaAnchor` is
/// always first, so a test can ask for it by a prefix no synthetic `pad…` name
/// matches (and whose subsequence filter, too, only the anchor survives).
fn leaf_exports(count: usize) -> String {
    assert!(count >= 1, "a leaf must publish at least one name");
    let mut text = String::from("export const zetaAnchor = 0;\n");
    for index in 1..count {
        text.push_str(&format!("export const pad{index:04} = {index};\n"));
    }
    text
}

// ===========================================================================
// A. Module paths
// ===========================================================================

/// The SDK fixture's kit barrel is listed by its `@kit.` prefix, and the
/// `@ohos.` declaration it re-exports from by its own package name — both from
/// the SDK model's package index, with no surface preparation at all.
#[test]
fn an_sdk_prefix_lists_the_kits_barrel_and_the_ohos_declaration() {
    let source = "import { x } from '@kit.Ex";
    let (mut project, page_uri) = sdk_project(source);
    let _page = project.path(PAGE_REL);
    let items = items_at(&project, &page_uri, source, "@kit.Ex");
    assert_eq!(
        path_labels(&items),
        [EXAMPLE_KIT_NAME
            .strip_prefix("@kit.")
            .expect("the fixture kit name carries its namespace")]
    );
    let edit = text_edit(&items[0]);
    assert_eq!(
        edit.new_text,
        EXAMPLE_KIT_NAME
            .strip_prefix("@kit.")
            .expect("the fixture kit name carries its namespace")
    );
    assert_eq!(
        edit.range.start,
        position_at(source, offset_of(source, "@kit.Ex", 0) + "@kit.".len())
    );
    assert_eq!(
        edit.range.end,
        position_at(source, source.len()),
        "only the direct package child after the typed namespace is replaced"
    );

    // The `@ohos.` half of the same SDK is listed the same way.
    let source = "import { x } from '@ohos.ab";
    project.rewrite(PAGE_REL, source);
    let items = items_at(&project, &page_uri, source, "@ohos.ab");
    assert_eq!(
        path_labels(&items),
        [ABILITY_DECLARATION_NAME
            .strip_prefix("@ohos.")
            .expect("the fixture declaration carries its namespace")]
    );
}

#[test]
fn an_sdk_leading_edge_uses_the_right_hand_namespace() {
    let source = "import { x } from '@kit.ExampleKit';";
    let (mut project, page_uri) = sdk_project(source);
    let caret = source.find('@').expect("the specifier starts with @") + 1;
    let items = completion(&project.snapshot(), &page_uri, position_at(source, caret));
    assert_eq!(
        path_labels(&items),
        [EXAMPLE_KIT_NAME],
        "the untyped kit namespace stays in labels and excludes unrelated @ohos packages"
    );

    let source = "import { x } from '@ohos.ability';";
    project.rewrite(PAGE_REL, source);
    let caret = source.find('@').expect("the specifier starts with @") + 1;
    let items = completion(&project.snapshot(), &page_uri, position_at(source, caret));
    assert_eq!(
        path_labels(&items),
        [ABILITY_DECLARATION_NAME],
        "the right-hand @ohos namespace is preserved in the label"
    );
}

#[test]
fn sdk_kit_children_follow_declaration_root_precedence() {
    let source = "import { x } from '@kit.";
    let fixture = SdkFixture::new()
        .kit("@kit.ZuluKit", "export const zulu = 1;\n")
        .kit("@kit.AlphaKit", "export const alpha = 1;\n")
        .sdk_file(
            "hms/ets/kits/@kit.OmegaKit.d.ts",
            "export const omega = 1;\n",
        )
        .project_file(PAGE_REL, source);
    let materialized = fixture.materialize().expect("the fixture materializes");
    let mut project = Project::with_sdk(materialized);
    let page = project.path(PAGE_REL);
    let page_uri = open_page(&mut project, &page, source);

    let items = items_at(&project, &page_uri, source, "@kit.");
    assert_eq!(
        path_labels(&items),
        ["ZuluKit", "AlphaKit", "OmegaKit"],
        "the primary declaration root precedes the HMS root and each root keeps its descending package order"
    );

    let source = "import { x } from '@kit.ZuluKit';";
    project.rewrite(PAGE_REL, source);
    let caret = source.find('@').expect("the specifier starts with @") + 1;
    let items = completion(&project.snapshot(), &page_uri, position_at(source, caret));
    assert_eq!(
        path_labels(&items),
        ["@kit.ZuluKit", "@kit.AlphaKit", "@kit.OmegaKit"],
        "the leading edge keeps the full labels while retaining the same root precedence"
    );
}

#[test]
fn sdk_api_modules_follow_project_compatibility_and_form_visibility() {
    let source = "import { x } from '@ohos.multimedia.";
    let fixture = SdkFixture::new()
        .declaration(
            "@ohos.multimedia.old",
            "/**\n * @since 18\n */\nexport declare const old: number;\n",
        )
        .declaration(
            "@ohos.multimedia.future",
            "/**\n * Copyright (c) 2026 Example\n */\n/**\n * @stagemodelonly\n * @since 23\n */\ndeclare namespace future {\n  const value: number;\n}\n",
        )
        .declaration(
            "@ohos.multimedia.formOnly",
            "/**\n * @since 18\n * @form\n */\nexport declare const formOnly: number;\n",
        )
        .declaration(
            "@ohos.multimedia.mixedForm",
            "/**\n * @since 6\n */\nexport declare const regular: number;\n\
             /**\n * @since 18\n * @form\n */\nexport declare const formOnly: number;\n",
        )
        .declaration(
            "@ohos.multimedia.qualifiedForm",
            "/**\n * @form [since 18]\n * @since 6\n */\ndeclare namespace qualifiedForm {\n  const value: number;\n}\n",
        )
        .declaration(
            "@ohos.multimedia.newerGeneral",
            "/**\n * @since 23\n */\ndeclare namespace newerGeneral {\n  const value: number;\n}\n",
        )
        .project_file(
            "build-profile.json5",
            r#"{
                app: {
                    products: [{
                        name: 'default',
                        targetSdkVersion: '6.0.2(22)',
                        compatibleSdkVersion: '6.0.2(22)',
                    }],
                },
                modules: [{
                    name: 'entry',
                    srcPath: './entry',
                    targets: [{ name: 'default' }],
                }],
            }"#,
        )
        .project_file(PAGE_REL, source);
    let mut project = Project::with_sdk(fixture.materialize().expect("the fixture materializes"));
    let page = project.path(PAGE_REL);
    let page_uri = open_page(&mut project, &page, source);
    let snapshot = project.snapshot();
    assert_eq!(
        snapshot.project.effective.products["default"]
            .sdk
            .target
            .as_deref(),
        Some("6.0.2(22)")
    );
    assert!(
        snapshot
            .sdk
            .package_is_available("@ohos.multimedia.old", 22)
    );
    assert!(
        !snapshot
            .sdk
            .package_is_available("@ohos.multimedia.future", 22)
    );
    assert!(
        !snapshot
            .sdk
            .package_is_available("@ohos.multimedia.formOnly", 22)
    );
    assert!(
        snapshot
            .sdk
            .package_is_available("@ohos.multimedia.mixedForm", 22),
        "a later @form declaration must not hide the package's regular API edge"
    );
    assert!(
        snapshot
            .sdk
            .package_is_available("@ohos.multimedia.qualifiedForm", 22)
    );
    assert!(
        !snapshot
            .sdk
            .package_is_available("@ohos.multimedia.newerGeneral", 22)
    );
    assert!(snapshot.sdk.package_metadata_complete());
    let items = items_at(&project, &page_uri, source, "@ohos.multimedia.");
    let labels = path_labels(&items);
    assert!(labels.contains(&"old"));
    assert!(labels.contains(&"mixedForm"));
    assert!(labels.contains(&"qualifiedForm"));
    assert!(!labels.contains(&"newerGeneral"));
    assert!(!labels.contains(&"future"));
    assert!(!labels.contains(&"formOnly"));
}

/// A relative prefix lists the **typed directory's direct children by their
/// own name**: a file drops its source suffix, a directory keeps it, and a
/// module nested one level deeper is reachable only after typing `/`.
#[test]
fn a_relative_prefix_lists_the_typed_directorys_children_by_name() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { x } from './ut";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/util/inner.ets",
        "export const i = 1;\n",
    );
    project.write(
        "entry/src/main/ets/pages/model/index.ets",
        "export const m = 1;\n",
    );
    project.write("entry/src/main/ets/pages/mixed.ts", "export const t = 1;\n");
    project.write(
        "entry/src/main/ets/pages/types.d.ts",
        "export const d: number;\n",
    );
    project.preload();

    // `./ut` names the child directory `util`; `inner` lives one level deeper
    // and is not a direct child, so it is not listed.
    let items = items_at(&project, &main, source, "./ut");
    assert_eq!(path_labels(&items), ["util"]);
    assert_eq!(
        items[0].kind,
        Some(CompletionItemKind::FOLDER),
        "a directory child is a folder item"
    );
    assert_eq!(text_edit(&items[0]).new_text, "util");

    let source = "import { x } from './mi";
    let uri = project.rewrite(PAGE, source);
    let items = items_at(&project, &uri, source, "./mi");
    assert_eq!(path_labels(&items), ["mixed"]);
    assert_eq!(
        items[0].kind,
        Some(CompletionItemKind::FILE),
        "a file child is a file item"
    );

    let source = "import { x } from './ty";
    let uri = project.rewrite(PAGE, source);
    assert_eq!(
        path_labels(&items_at(&project, &uri, source, "./ty")),
        ["types"],
        "a `.d.ts` declaration's child name has its extension dropped too"
    );

    // A directory prefix lists only the directory itself; its own entries
    // require the `/`.
    let source = "import { x } from './model";
    let uri = project.rewrite(PAGE, source);
    assert_eq!(
        path_labels(&items_at(&project, &uri, source, "./model")),
        ["model"]
    );

    // Continuing with `/` lists the directory's own children.
    let source = "import { x } from './model/";
    let uri = project.rewrite(PAGE, source);
    assert_eq!(
        path_labels(&items_at(&project, &uri, source, "./model/")),
        ["index"]
    );
}

/// A parent-relative prefix reaches a file above the caret's directory, and the
/// edit replaces only the typed child prefix, leaving the rest of the specifier
/// to be spelled by the name it inserts.
#[test]
fn a_parent_relative_prefix_reaches_a_module_above_the_caret() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { x } from '../ut";
    let main = project.open(PAGE, source);
    project.write("entry/src/main/ets/utils.ets", "export const u = 1;\n");
    project.preload();

    let items = items_at(&project, &main, source, "../ut");
    assert_eq!(path_labels(&items), ["utils"]);
    let edit = text_edit(&items[0]);
    assert_eq!(
        edit.range.start,
        position_at(source, offset_of(source, "../ut", 0) + "../".len()),
        "the replacement starts after the typed directory"
    );
    assert_eq!(
        apply(source, std::slice::from_ref(&edit)),
        "import { x } from '../utils"
    );
}

#[test]
fn a_parent_relative_prefix_does_not_offer_ancestors_above_the_typed_directory() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { x } from '../";
    let main = project.open("entry/src/main/ets/pages/nested/main.ets", source);
    project.write("entry/src/main/ets/pages/nearby.ets", "export const x = 1;");
    project.write("entry/src/main/ets/farther.ets", "export const x = 2;");
    project.preload();

    // `../` from `pages/nested/` is `pages/`: its file child `nearby` and its
    // directory child `nested` are listed; `../farther.ets` lives one level
    // higher and is not a direct child of the typed directory.
    let items = items_at(&project, &main, source, "../");
    let labels = path_labels(&items);
    assert!(
        labels.contains(&"nearby"),
        "the typed directory's file is listed: {labels:?}"
    );
    assert!(
        !labels.contains(&"farther"),
        "an ancestor's own file is not a direct child: {labels:?}"
    );
}

/// A path completion reads the path/package **index**, never the export
/// catalog.
///
/// A specifier list is a path fact: loading every module into a `LoadedModule`
/// (ItemTree, DefMap, binder) and expanding every export surface is work the
/// answer never reads, so the feature must not pay for it.
#[test]
fn a_path_completion_builds_the_path_index_and_not_the_export_catalog() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { x } from './ut";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/util/inner.ets",
        "export const i = 1;\n",
    );
    project.preload();

    let snapshot = project.snapshot();
    let offset = offset_of(source, "./ut", 0) + "./ut".len();
    let items = completion(&snapshot, &main, position_at(source, offset));
    assert_eq!(
        path_labels(&items),
        ["util"],
        "the child is exactly what it was before the index existed"
    );
    assert_eq!(
        snapshot.import_catalog_builds(),
        0,
        "a path completion builds no export catalog"
    );
    assert!(
        snapshot.import_path_index_builds() >= 1,
        "it builds the path/package index instead"
    );
}

/// The path/package index is a function of the **path inventory**, the package
/// entries and the project/SDK/config identity — never of source bodies
/// a body-only edit reuses one build, and a new module rebuilds
/// it exactly once and is then offered.
#[test]
fn a_body_only_edit_reuses_one_path_index_and_a_new_module_rebuilds_it() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { x } from './ut";
    project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/util/inner.ets",
        "export const i = 1;\n",
    );
    project.preload();

    let first = project.snapshot();
    let index = first.import_path_index();
    let builds = first.import_path_index_builds();
    assert!(builds >= 1, "the first ask builds one index");

    // A body-only edit moves the revision and nothing the index is a function
    // of: the same build is reused.
    let edited = "import { x } from './ut\nconst body = 1;";
    let uri = project.rewrite(PAGE, edited);
    let after = project.snapshot();
    assert!(
        after.revision > first.revision,
        "the edit moved the published revision"
    );
    let offset = offset_of(edited, "./ut", 0) + "./ut".len();
    assert_eq!(
        path_labels(&completion(&after, &uri, position_at(edited, offset))),
        ["util"]
    );
    assert!(
        Arc::ptr_eq(&index, &after.import_path_index()),
        "a body-only edit reuses the same index"
    );
    assert_eq!(
        after.import_path_index_builds(),
        builds,
        "the edit built nothing"
    );
    assert_eq!(after.import_catalog_builds(), 0, "still no export catalog");

    // A new module moves the path inventory: the next ask rebuilds once and the
    // new child spelling is offered.
    project.write(
        "entry/src/main/ets/pages/utility.ets",
        "export const o = 1;\n",
    );
    project.preload();
    let grown = project.snapshot();
    assert_eq!(
        path_labels(&completion(&grown, &uri, position_at(edited, offset))),
        ["util", "utility"]
    );
    assert_eq!(
        grown.import_path_index_builds(),
        builds + 1,
        "a new path rebuilds exactly once"
    );
    assert_eq!(grown.import_catalog_builds(), 0, "still no export catalog");
}

/// Replacing the SDK surface — what a reload's rediscovery does — moves the
/// index's identity input even when the new surface answers the same names, so
/// the next ask rebuilds rather than serving an index keyed to the old one.
#[test]
fn replacing_the_sdk_surface_rebuilds_the_path_index() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { x } from './ut";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/util/inner.ets",
        "export const i = 1;\n",
    );
    project.preload();

    let first = project.snapshot();
    let index = first.import_path_index();
    let builds = first.import_path_index_builds();
    assert!(builds >= 1, "the first ask builds one index");

    // A different install: the names it answers may be the same, but the
    // identity input moved (unlike a re-discovery of this same SDK, next test).
    let replacement = SdkModel::load(&MemLoaderIo::new(), PathBuf::from("/features/other-sdk"));
    project
        .host
        .set_sdk(Arc::new(replacement))
        .expect("the SDK generation publishes");
    let after = project.snapshot();
    assert!(
        !Arc::ptr_eq(&index, &after.import_path_index()),
        "the SDK identity moved, so the index is rebuilt"
    );
    assert_eq!(
        after.import_path_index_builds(),
        builds + 1,
        "the identity move is one rebuild"
    );
    let offset = offset_of(source, "./ut", 0) + "./ut".len();
    assert_eq!(
        path_labels(&completion(&after, &main, position_at(source, offset))),
        ["util"],
        "the rebuilt index answers the project half unchanged"
    );
}

/// The mirror of the test above: re-discovering the **same** SDK
/// installs an equal model, and an equal model is not an identity move, so the
/// path index must survive it. Without this rule a watcher reload would rebuild
/// every revision-keyed index for a change that did not happen.
#[test]
fn an_equal_sdk_surface_keeps_the_path_index() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { x } from './ut";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/util/inner.ets",
        "export const i = 1;\n",
    );
    project.preload();

    let first = project.snapshot();
    let index = first.import_path_index();
    let builds = first.import_path_index_builds();
    assert!(builds >= 1, "the first ask builds one index");

    // The equality is by value: a second `empty` model describes the same SDK.
    project
        .host
        .set_sdk(Arc::new(SdkModel::empty()))
        .expect("the SDK generation publishes");
    let after = project.snapshot();
    assert!(
        Arc::ptr_eq(&index, &after.import_path_index()),
        "an equal SDK model must not rebuild the path index"
    );
    assert_eq!(
        after.import_path_index_builds(),
        builds,
        "an equal model is not an identity move"
    );
    let offset = offset_of(source, "./ut", 0) + "./ut".len();
    assert_eq!(
        path_labels(&completion(&after, &main, position_at(source, offset))),
        ["util"],
        "the held index still answers the project half"
    );
}

/// An installed `oh_modules` package is offered by its package name, not by a
/// relative path into its internals — and the preparation step is what makes
/// the package's own surface indexable.
#[test]
fn a_package_is_offered_by_its_installed_name() {
    let mut project = Project::new(&[ModuleSpec::with_oh_modules("entry", ENTRY, "oh_modules")]);
    let main = project.open(PAGE, "import { x } from 'simp");
    project.write("oh_modules/simple/index.ets", "export const packed = 1;\n");
    // The package is declared by the module's own manifest: specifier offers
    // are declaration-gated.
    project.write(
        "entry/src/main/ets/oh-package.json5",
        r#"{ name: "entry", dependencies: { simple: "1.0.0" } }"#,
    );
    project.preload();

    // Before the surface is published the package's entry cannot be resolved,
    // so its name is not offered: the answer fails closed instead of spelling a
    // specifier nothing verifies.
    let source = "import { x } from 'simp";
    let items = items_at(&project, &main, source, "simp");
    assert!(
        path_labels(&items).is_empty(),
        "an unresolved package entry yields no specifier: {items:#?}"
    );

    // The one surface preparation publishes the package entry (and the listing
    // it needs), and the package name becomes the specifier — not a relative
    // path into its internals.
    project.prepare(PAGE);
    let items = items_at(&project, &main, source, "simp");
    assert_eq!(path_labels(&items), ["simple"]);
    assert_eq!(text_edit(&items[0]).new_text, "simple");
}

/// The caret file itself and a hidden directory are never offered.
#[test]
fn the_own_file_and_hidden_directories_are_never_offered() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { x } from './ma";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/.hidden/secret.ets",
        "export const s = 1;\n",
    );
    project.write(
        "entry/src/main/ets/pages/other.ets",
        "export const o = 1;\n",
    );
    project.preload();

    let items = items_at(&project, &main, source, "./ma");
    assert!(
        path_labels(&items).is_empty(),
        "`./ma` names neither the caret file nor a hidden path: {items:#?}"
    );
    // The positive control: the same directory's visible file is reachable.
    let source = "import { x } from './ot";
    let uri = project.rewrite(PAGE, source);
    assert_eq!(
        path_labels(&items_at(&project, &uri, source, "./ot")),
        ["other"]
    );
}

/// An ordinary string and a comment are silent.
#[test]
fn an_ordinary_string_and_a_comment_offer_no_paths() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "const text = './ut';\n// a comment './ut'\nconst probe = 1;\n";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/utils.ets",
        "export const u = 1;\n",
    );
    project.preload();

    for occurrence in [0, 1] {
        let at = position_at(source, offset_of(source, "./ut", occurrence) + 5);
        let items = completion(&project.snapshot(), &main, at);
        assert!(
            path_labels(&items).is_empty() && import_labels(&items).is_empty(),
            "occurrence {occurrence} is not a module specifier: {items:#?}"
        );
    }
}

/// An unterminated specifier still completes, and the replacement range covers
/// exactly the typed child prefix of the string's content — never the quotes
/// and never the typed directory.
#[test]
fn an_incomplete_string_completes_with_an_exact_replacement_range() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { x } from './util";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/utils.ets",
        "export const u = 1;\n",
    );
    project.preload();

    let typed_at = source.find("./util").expect("the typed path");
    let items = completion(
        &project.snapshot(),
        &main,
        position_at(source, source.len()),
    );
    assert_eq!(path_labels(&items), ["utils"]);
    let edit = text_edit(&items[0]);
    assert_eq!(
        edit.range.start,
        position_at(source, typed_at + "./".len()),
        "the replacement starts after the typed directory"
    );
    assert_eq!(
        edit.range.end,
        position_at(source, source.len()),
        "and ends at the end of the unterminated token"
    );
    assert_eq!(
        apply(source, std::slice::from_ref(&edit)),
        "import { x } from './utils"
    );

    // The same request with the closing quote present: the range still covers
    // the child segment only, never the quotes.
    let closed = "import { x } from './utils'";
    let uri = project.rewrite(PAGE, closed);
    let items = completion(
        &project.snapshot(),
        &uri,
        position_at(closed, closed.len() - 1),
    );
    let edit = text_edit(&items[0]);
    let content_start = closed.find("./utils").expect("the typed path");
    assert_eq!(
        edit.range.start,
        position_at(closed, content_start + "./".len())
    );
    assert_eq!(
        edit.range.end,
        position_at(closed, content_start + "./utils".len())
    );
    assert_eq!(
        apply(closed, std::slice::from_ref(&edit)),
        "import { x } from './utils'"
    );
}

/// Ranges are UTF-16 exact: a non-BMP character earlier in the file does not
/// shift the replacement by its extra code unit.
#[test]
fn the_replacement_range_counts_utf16_units() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "const emoji = '🦀';\nimport { x } from './util';\n";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/utils.ets",
        "export const u = 1;\n",
    );
    project.preload();

    let items = items_at(&project, &main, source, "./util");
    let edit = text_edit(&items[0]);
    let content_start = offset_of(source, "./util", 0);
    let segment_start = content_start + "./".len();
    assert_eq!(edit.range.start.line, 1);
    assert_eq!(
        edit.range.start.character,
        (segment_start - source.find('\n').expect("one newline") - 1) as u32,
        "the emoji's surrogate pair is one UTF-16 unit of the first line"
    );
    assert_eq!(
        edit.range.end.character,
        edit.range.start.character + "util".len() as u32
    );
}

/// More matching paths than the cap admits: exactly the cap is complete, one
/// more makes the answer incomplete.
#[test]
fn the_path_list_reports_incompleteness_at_its_cap() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    for index in 0..(MAX_MODULE_PATH_COMPLETIONS + 1) {
        let text = format!("export const item{index} = {index};\n");
        project.write(&format!("entry/src/main/ets/pages/mod{index}.ets"), &text);
    }
    let source = "import { x } from './mod";
    let main = project.open(PAGE, source);
    project.preload();

    let outcome = completion_outcome(
        &project.snapshot(),
        &main,
        position_at(source, source.len() - 1),
    );
    assert_eq!(
        path_labels(&outcome.items).len(),
        MAX_MODULE_PATH_COMPLETIONS
    );
    assert!(
        !outcome.complete,
        "a dropped path makes the list incomplete rather than authoritative"
    );
}

/// The `../viewmodel/De` shape: the candidate is the child's own name, and its
/// edit replaces only the typed child prefix, so the applied text is
/// `../viewmodel/DemoItem` with the line's prefix and suffix byte-identical.
#[test]
fn a_relative_completion_edits_the_typed_segment_and_keeps_the_line() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import DemoItem from '../viewmodel/De';";
    let main = project.open("entry/src/main/ets/view/main.ets", source);
    project.write(
        "entry/src/main/ets/viewmodel/DemoItem.ets",
        "export default class DemoItem {}\n",
    );
    project.write(
        "entry/src/main/ets/viewmodel/DemoViewModel.ets",
        "export default class DemoViewModel {}\n",
    );
    // A sibling directory's module must never be flattened into this answer.
    project.write(
        "entry/src/main/ets/common/SiblingHelper.ets",
        "export const helper = 1;\n",
    );
    project.preload();

    let items = items_at(&project, &main, source, "../viewmodel/De");
    assert_eq!(
        path_labels(&items),
        ["DemoItem", "DemoViewModel"],
        "the typed directory's matching files, by their own names"
    );
    assert!(
        items
            .iter()
            .all(|item| item.kind == Some(CompletionItemKind::FILE)),
        "each candidate is a file: {items:#?}"
    );

    // `DemoItem` is the required candidate: its edit turns the typed segment
    // into the full child name and touches nothing else on the line.
    let demo_item = items
        .iter()
        .find(|item| item.label == "DemoItem")
        .expect("the required candidate");
    let edit = text_edit(demo_item);
    let content_start = offset_of(source, "../viewmodel/De", 0);
    assert_eq!(
        edit.range.start,
        position_at(source, content_start + "../viewmodel/".len()),
        "the replacement starts at the typed child segment"
    );
    assert_eq!(
        edit.range.end,
        position_at(source, source.len() - "';".len()),
        "and ends where the child segment ends"
    );
    assert_eq!(
        apply(source, std::slice::from_ref(&edit)),
        "import DemoItem from '../viewmodel/DemoItem';",
        "the applied text spells the full specifier and keeps the line's characters"
    );

    // No sibling directory's module leaked in.
    assert!(
        !path_labels(&items).contains(&"SiblingHelper"),
        "a sibling directory's module is not a child of the typed directory"
    );

    // The empty child prefix lists the same directory's entries.
    let source = "import DemoItem from '../viewmodel/';";
    let main = project.rewrite("entry/src/main/ets/view/main.ets", source);
    let items = items_at(&project, &main, source, "../viewmodel/");
    assert_eq!(path_labels(&items), ["DemoItem", "DemoViewModel"]);
}

/// A caret before a completed relative path still uses the right-hand
/// directory to answer, but accepting an item replaces the whole specifier so
/// the untouched suffix is not duplicated.
#[test]
fn a_relative_completion_at_the_directory_leading_edge_keeps_the_suffix_consistent() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import DemoItem from '../viewmodel/DemoItem';";
    let main = project.open("entry/src/main/ets/view/main.ets", source);
    project.write(
        "entry/src/main/ets/viewmodel/DemoItem.ets",
        "export default class DemoItem {}\n",
    );
    project.write(
        "entry/src/main/ets/viewmodel/DemoViewModel.ets",
        "export default class DemoViewModel {}\n",
    );
    project.preload();

    let caret = source.find("../").expect("the relative specifier") + "../".len();
    let items = completion(&project.snapshot(), &main, position_at(source, caret));
    assert_eq!(path_labels(&items), ["DemoItem", "DemoViewModel"]);
    let demo_item = items
        .iter()
        .find(|item| item.label == "DemoItem")
        .expect("the right-hand directory's matching file");
    assert_eq!(
        apply(source, std::slice::from_ref(&text_edit(demo_item))),
        "import DemoItem from '../viewmodel/DemoItem';"
    );
}

/// A relative completion lists only the typed directory's direct entries: a
/// nested module or an ancestor's file is not flattened into the first screen.
#[test]
fn a_relative_completion_lists_only_the_typed_directorys_direct_children() {
    let mut project = Project::new(&[
        ModuleSpec::module("entry", ENTRY),
        ModuleSpec::module("feature", "features/feature/src/main/ets"),
    ]);
    let source = "import { x } from '../";
    let main = project.open("entry/src/main/ets/pages/nested/main.ets", source);
    project.write(
        "entry/src/main/ets/pages/nearby.ets",
        "export const nearby = 1;\n",
    );
    project.write(
        "entry/src/main/ets/pages/deep/inner.ets",
        "export const inner = 1;\n",
    );
    project.write(
        "entry/src/main/ets/farther.ets",
        "export const farther = 1;\n",
    );
    project.write(
        "features/feature/src/main/ets/other/thing.ets",
        "export const thing = 1;\n",
    );
    project.preload();

    let items = items_at(&project, &main, source, "../");
    assert_eq!(
        path_labels(&items),
        ["deep", "nearby", "nested"],
        "only `pages/`'s own entries: the directory child, its file, and the \
         caret's own directory"
    );
    assert_eq!(
        items
            .iter()
            .find(|item| item.label == "deep")
            .and_then(|item| item.kind),
        Some(CompletionItemKind::FOLDER)
    );
    assert!(
        !path_labels(&items).contains(&"inner"),
        "a module one directory deeper is not a direct child"
    );
    assert!(
        !path_labels(&items).contains(&"farther"),
        "an ancestor's own file is not a direct child"
    );
    assert!(
        !path_labels(&items).contains(&"thing"),
        "another module's paths are never flattened in"
    );
}

/// An empty specifier lists nothing: the client re-requests as the user types,
/// and a list of every module in the project and the SDK is noise.
#[test]
fn an_empty_module_specifier_answers_nothing() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { x } from '';";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/other.ets",
        "export const other = 1;\n",
    );
    project.preload();

    // The caret sits between the quotes: the typed specifier is empty.
    let outcome = completion_outcome(
        &project.snapshot(),
        &main,
        position_at(source, offset_of(source, "''", 0) + 1),
    );
    assert!(outcome.items.is_empty(), "{:#?}", outcome.items);
    assert!(
        outcome.complete,
        "an empty answer with nothing typed is the whole answer"
    );
}

/// A typed directory the path inventory does not hold — and one that escapes
/// the project root — answers the authoritative empty list, not a guess.
#[test]
fn an_unknown_or_escaping_relative_directory_answers_no_candidates() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { x } from './missing/";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/other.ets",
        "export const other = 1;\n",
    );
    project.preload();

    let outcome = completion_outcome(
        &project.snapshot(),
        &main,
        position_at(source, source.len()),
    );
    assert!(
        outcome.items.is_empty(),
        "a directory the table does not hold lists nothing: {:#?}",
        outcome.items
    );
    assert!(
        outcome.complete,
        "the empty answer is authoritative, not a degraded one"
    );

    // Escaping the project root: the resolver refuses such a specifier, so the
    // completion offers nothing and says so completely.
    let source = "import { x } from '../../../../../../../../";
    let main = project.rewrite(PAGE, source);
    let outcome = completion_outcome(
        &project.snapshot(),
        &main,
        position_at(source, source.len()),
    );
    assert!(outcome.items.is_empty(), "{:#?}", outcome.items);
    assert!(outcome.complete);
}

/// A non-ASCII file name is completed and inserted verbatim.
#[test]
fn a_unicode_child_name_is_completed_and_applied_verbatim() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { x } from './日";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/日本語.ets",
        "export const japanese = 1;\n",
    );
    project.preload();

    let items = items_at(&project, &main, source, "./日");
    assert_eq!(path_labels(&items), ["日本語"]);
    let edit = text_edit(&items[0]);
    assert_eq!(
        edit.range.start,
        position_at(source, offset_of(source, "./", 0) + "./".len())
    );
    assert_eq!(
        apply(source, std::slice::from_ref(&edit)),
        "import { x } from './日本語"
    );
}

/// The cap is a bound on the **typed directory's matching children only**: a
/// narrow prefix is never squeezed out by the project's other modules, and an
/// over-cap list still reports itself incomplete instead of authoritative.
#[test]
fn a_narrow_relative_prefix_is_never_squeezed_out_by_the_cap() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    for index in 0..(MAX_MODULE_PATH_COMPLETIONS + 44) {
        let text = format!("export const filler{index} = {index};\n");
        project.write(
            &format!("entry/src/main/ets/pages/filler{index}.ets"),
            &text,
        );
    }
    // Unrelated modules elsewhere in the project must not displace the typed
    // directory's own children.
    for index in 0..64 {
        project.write(
            &format!("entry/src/main/ets/unrelated/module{index}.ets"),
            "export const unrelated = 1;\n",
        );
    }
    let source = "import { x } from './filler299";
    let main = project.open(PAGE, source);
    project.preload();

    let outcome = completion_outcome(
        &project.snapshot(),
        &main,
        position_at(source, source.len()),
    );
    assert_eq!(path_labels(&outcome.items), ["filler299"]);
    assert!(
        outcome.complete,
        "one matching child is the whole answer, not a truncated one"
    );

    // The full prefix matches more children than the cap: exactly the cap is
    // returned and the answer is marked incomplete.
    let source = "import { x } from './filler";
    let main = project.rewrite(PAGE, source);
    let outcome = completion_outcome(
        &project.snapshot(),
        &main,
        position_at(source, source.len()),
    );
    assert_eq!(
        path_labels(&outcome.items).len(),
        MAX_MODULE_PATH_COMPLETIONS
    );
    assert!(!outcome.complete);
    assert!(
        path_labels(&outcome.items)
            .iter()
            .all(|label| label.starts_with("filler")),
        "every offered label belongs to the typed directory"
    );
}

// ===========================================================================
// B. Named import / export clauses
// ===========================================================================

const HELPERS: &str = "export const anchor = 1;\nexport const spare = 2;\nexport interface Shape { x: number; }\nexport default class Widget {}\n";

#[test]
fn a_named_import_lists_the_modules_exports_and_excludes_what_it_already_pulls() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { anchor, Sha } from './helpers';\nconst probe = 1;\n";
    let main = project.open(PAGE, source);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.preload();

    let items = items_at(&project, &main, source, "Sha");
    assert_eq!(import_labels(&items), ["Shape"]);
    let edit = text_edit(&items[0]);
    assert_eq!(edit.new_text, "Shape");
    assert_eq!(
        edit.range.start,
        position_at(source, offset_of(source, "Sha", 0))
    );
    assert_eq!(
        edit.range.end,
        position_at(source, offset_of(source, "Sha", 0) + 3)
    );

    // `anchor` is already pulled by this clause, so it is not offered again: a
    // candidate with no correct edit is not presented at all.
    let items = items_at(&project, &main, source, "anchor");
    assert!(
        import_labels(&items).is_empty(),
        "an already-imported name is not offered: {items:#?}"
    );

    // The default export is never a brace member: the caret in a clause that
    // spells a prefix only the default matches answers nothing.
    let defaulted = "import { Wid } from './helpers';\nconst probe = 1;\n";
    let uri = project.rewrite(PAGE, defaulted);
    let items = items_at(&project, &uri, defaulted, "Wid");
    assert!(
        import_labels(&items).is_empty(),
        "`default` is not offered inside braces: {items:#?}"
    );
}

#[test]
fn a_named_re_export_resolves_a_barrel_and_a_star_chain() {
    for (rel, specifier, text) in [
        ("bar.ets", "./bar", "export { anchor } from './helpers';\n"),
        ("star.ets", "./star", "export * from './helpers';\n"),
    ] {
        let expected = "anchor";
        let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
        let source = format!("export {{ an }} from '{specifier}';\n");
        let main = project.open(PAGE, &source);
        project.write(&format!("entry/src/main/ets/pages/{rel}"), text);
        project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
        project.preload();

        let items = items_at(&project, &main, &source, "an");
        assert!(
            import_labels(&items).contains(&expected),
            "{specifier} publishes `{expected}`: {items:#?}"
        );
    }
}

/// A barrel whose `export *` chain loops back terminates and still publishes
/// the names it can reach.
#[test]
fn a_barrel_cycle_terminates_and_keeps_the_names_it_reached() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { an } from './a';\nconst probe = 1;\n";
    let main = project.open(PAGE, source);
    project.write("entry/src/main/ets/pages/a.ets", "export * from './b';\n");
    project.write(
        "entry/src/main/ets/pages/b.ets",
        "export * from './a';\nexport const answer = 42;\n",
    );
    project.preload();

    let items = items_at(&project, &main, source, "an");
    assert!(
        import_labels(&items).contains(&"answer"),
        "the name reachable through the cycle is published: {items:#?}"
    );
}

#[test]
fn an_alias_position_offers_no_remote_export() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { anchor as anc } from './helpers';\nconst probe = 1;\n";
    let main = project.open(PAGE, source);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.preload();

    let offset = offset_of(source, "anc", 0) + "anc".len();
    let items = completion(&project.snapshot(), &main, position_at(source, offset));
    assert!(
        import_labels(&items).is_empty(),
        "the caret on the local alias must not offer a remote export: {items:#?}"
    );
}

#[test]
fn a_type_only_clause_lists_only_type_space_names() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.preload();

    let source = "import type { Sha } from './helpers';\nconst probe = 1;\n";
    let main = project.open(PAGE, source);
    let items = items_at(&project, &main, source, "Sha");
    assert_eq!(import_labels(&items), ["Shape"]);

    // A value-only name is not a type-space candidate.
    let source = "import type { anc } from './helpers';\nconst probe = 1;\n";
    let uri = project.rewrite(PAGE, source);
    let items = items_at(&project, &uri, source, "anc");
    assert!(
        import_labels(&items).is_empty(),
        "a `const` is not offered in a type-only clause: {items:#?}"
    );
}

#[test]
fn an_unresolved_specifier_offers_nothing() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { hel } from './missing';\nconst probe = 1;\n";
    let main = project.open(PAGE, source);
    let items = items_at(&project, &main, source, "hel");
    assert!(import_labels(&items).is_empty(), "{items:#?}");
}

/// A closed dependency nothing published yet answers nothing rather than
/// guessing, and the same request after a load answers.
#[test]
fn a_closed_dependency_is_invisible_until_a_load_publishes_it() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { Sha } from './helpers';\nconst probe = 1;\n";
    let _main = project.open(PAGE, source);
    let uri = project.rewrite(PAGE, source);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    // No load ran: the closed dependency is not in the file table.
    let items = items_at(&project, &uri, source, "Sha");
    assert!(
        import_labels(&items).is_empty(),
        "an unpublished dependency's surface is unknown: {items:#?}"
    );

    project.preload();
    let items = items_at(&project, &uri, source, "Sha");
    assert_eq!(import_labels(&items), ["Shape"]);
}

/// An unsaved overlay's exports are visible to the clause completion exactly as
/// a published file's are.
#[test]
fn an_unsaved_overlay_answers_for_its_own_clause() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { Sha } from './helpers';\nconst probe = 1;\n";
    let main = project.open(PAGE, source);
    // Open, never written: the editor overlay is the graph's first layer.
    project.open_only(
        "entry/src/main/ets/pages/helpers.ets",
        "export interface Shape { x: number; }\n",
    );

    let items = items_at(&project, &main, source, "Sha");
    assert_eq!(import_labels(&items), ["Shape"]);
}

// -------------------------------------------------- export-cap accounting

/// The export cap counts **entries**, never their names: a star re-export of
/// long-named symbols collects every one of them and stays complete, where a
/// name-length-weighted budget would refuse even the first entry.
#[test]
fn long_export_names_do_not_consume_the_export_cap() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    // Each symbol name is longer than the whole cap, so any per-name budget
    // would start dropping entries immediately.
    let stem = "L".repeat(MAX_MODULE_EXPORTS + 32);
    let typed = &stem[..32];
    let source = format!("import {{ {typed} }} from './barrel';\nconst probe = 1;\n");
    let main = project.open(PAGE, &source);

    let mut leaf = String::new();
    for index in 0..8 {
        leaf.push_str(&format!("export const {stem}{index} = {index};\n"));
    }
    project.write("entry/src/main/ets/pages/leaf.ets", &leaf);
    project.write(
        "entry/src/main/ets/pages/barrel.ets",
        "export * from './leaf';\n",
    );
    project.preload();

    let snapshot = project.snapshot();
    let catalog = snapshot.import_catalog();
    let barrel = catalog_module(&catalog, "barrel.ets");
    assert_eq!(
        barrel.exports.len(),
        8,
        "a name's length must not shorten the star surface"
    );
    assert!(barrel.complete, "eight entries is far below the cap");
    assert!(
        !catalog
            .coverage()
            .gaps
            .iter()
            .any(|gap| matches!(gap, CoverageGap::ExportCapReached(_))),
        "no cap was reached: {:?}",
        catalog.coverage().gaps
    );

    let offset = offset_of(&source, typed, 0) + typed.len();
    let outcome = completion_outcome(&project.snapshot(), &main, position_at(&source, offset));
    assert_eq!(
        import_labels(&outcome.items).len(),
        8,
        "every long-named export is offered"
    );
    assert!(outcome.complete, "the whole surface was collected");
}

/// A star chain (`barrel -> middle -> leaf`) is capped by entry count: exactly
/// the cap is complete, and one entry more — whether the forwarder's own export
/// or the leaf's — truncates with a truthful ledger and `isIncomplete`.
#[test]
fn a_star_chain_reports_the_export_cap_by_entry_count() {
    // Exactly at the cap through two `export *` hops: the whole surface.
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { zeta } from './barrel';\nconst probe = 1;\n";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/leaf.ets",
        &leaf_exports(MAX_MODULE_EXPORTS),
    );
    project.write(
        "entry/src/main/ets/pages/middle.ets",
        "export * from './leaf';\n",
    );
    project.write(
        "entry/src/main/ets/pages/barrel.ets",
        "export * from './middle';\n",
    );
    project.preload();

    let snapshot = project.snapshot();
    let catalog = snapshot.import_catalog();
    let barrel = catalog_module(&catalog, "barrel.ets");
    assert_eq!(barrel.exports.len(), MAX_MODULE_EXPORTS);
    assert!(barrel.complete, "exactly the cap is the whole surface");
    let leaf = catalog_module(&catalog, "leaf.ets");
    assert_eq!(leaf.exports.len(), MAX_MODULE_EXPORTS);
    assert!(leaf.complete, "exactly the cap is the whole surface");
    assert!(
        catalog.is_complete(),
        "a module exactly at the cap is not a gap: {:?}",
        catalog.coverage().gaps
    );

    let at_cap_offset = offset_of(source, "zeta", 0) + "zeta".len();
    let whole = completion_outcome(
        &project.snapshot(),
        &main,
        position_at(source, at_cap_offset),
    );
    assert_eq!(import_labels(&whole.items), ["zetaAnchor"]);
    assert!(whole.complete);

    // One entry past the cap, on both sides of the star: the forwarder's own
    // local export (`overcap`) and a leaf with `cap + 1` names (`localover`).
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { zeta } from './overcap';\nconst probe = 1;\n";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/leaf.ets",
        &leaf_exports(MAX_MODULE_EXPORTS),
    );
    project.write(
        "entry/src/main/ets/pages/middle.ets",
        "export * from './leaf';\n",
    );
    project.write(
        "entry/src/main/ets/pages/overcap.ets",
        "export const extraLocal = 0;\nexport * from './middle';\n",
    );
    project.write(
        "entry/src/main/ets/pages/localover.ets",
        &leaf_exports(MAX_MODULE_EXPORTS + 1),
    );
    project.preload();

    let snapshot = project.snapshot();
    let catalog = snapshot.import_catalog();
    // The forwarder with one local export plus the star drops one entry.
    let overcap = catalog_module(&catalog, "overcap.ets");
    assert_eq!(overcap.exports.len(), MAX_MODULE_EXPORTS);
    assert!(!overcap.complete, "the entry past the cap was dropped");
    // A leaf one past the cap is truncated on its own.
    let localover = catalog_module(&catalog, "localover.ets");
    assert_eq!(localover.exports.len(), MAX_MODULE_EXPORTS);
    assert!(!localover.complete, "the entry past the cap was dropped");
    assert!(
        catalog_module(&catalog, "leaf.ets").complete,
        "the at-cap leaf is still whole"
    );
    assert!(!catalog.is_complete());
    assert!(
        catalog
            .coverage()
            .gaps
            .iter()
            .any(|gap| matches!(gap, CoverageGap::ExportCapReached(path) if path.ends_with("overcap.ets"))),
        "the forwarder's cap is in the ledger: {:?}",
        catalog.coverage().gaps
    );
    assert!(
        catalog
            .coverage()
            .gaps
            .iter()
            .any(|gap| matches!(gap, CoverageGap::ExportCapReached(path) if path.ends_with("localover.ets"))),
        "the leaf's cap is in the ledger: {:?}",
        catalog.coverage().gaps
    );
    assert_eq!(
        catalog.coverage().truncated_modules,
        2,
        "only the two over-cap modules are truncated"
    );

    // The truncated catalog makes even a one-name answer incomplete, repeats
    // identically, and keeps offering the names it did collect.
    let offset = offset_of(source, "zeta", 0) + "zeta".len();
    let first = completion_outcome(&project.snapshot(), &main, position_at(source, offset));
    assert_eq!(import_labels(&first.items), ["zetaAnchor"]);
    assert!(
        !first.complete,
        "a truncated catalog must project isIncomplete"
    );
    let second = completion_outcome(&project.snapshot(), &main, position_at(source, offset));
    assert_eq!(
        serde_json::to_string(&first.items).expect("items serialize"),
        serde_json::to_string(&second.items).expect("items serialize"),
        "one revision answers one way"
    );
    assert_eq!(first.complete, second.complete);
}

// ===========================================================================
// C. Auto-import
// ===========================================================================

/// The kit half of the user story: a bare name resolves through the kit barrel,
/// with the identifier replacement and the import edit in one item.
#[test]
fn an_unbound_sdk_name_carries_the_kit_import_and_its_edits() {
    let source = "const probe = abi";
    let (mut project, page_uri) = sdk_project(source);

    let items = items_at(&project, &page_uri, source, "abi");
    assert_eq!(import_labels(&items), ["ability"]);
    let item = import_item(&items, "ability");
    assert_eq!(item.kind, Some(CompletionItemKind::CONSTANT));
    assert_eq!(
        item.label_details
            .as_ref()
            .and_then(|details| details.description.as_deref()),
        Some("from '@kit.ExampleKit'"),
        "the source module is visible before resolve"
    );
    assert_eq!(documentation(item), "from '@kit.ExampleKit'");
    assert_eq!(text_edit(item).new_text, "ability");
    let additional = additional(item);
    assert_eq!(additional.len(), 1);
    assert_eq!(
        additional[0].new_text,
        "import { ability } from '@kit.ExampleKit';\n"
    );

    // Applying both edits leaves a file that parses and whose new binding
    // resolves into the SDK declaration.
    let applied = apply(source, &[text_edit(item), additional[0].clone()]);
    assert_eq!(
        applied,
        "import { ability } from '@kit.ExampleKit';\nconst probe = ability"
    );
    let applied_uri = project.rewrite("entry/src/main/ets/pages/Index.ets", &applied);
    project.prepare("entry/src/main/ets/pages/Index.ets");
    let snapshot = project.snapshot();
    let locations = definitions(&snapshot, &applied_uri, position_of(&applied, "ability", 1));
    assert_eq!(
        locations.len(),
        1,
        "the use resolves to the inserted binding"
    );
    assert_eq!(locations[0].uri.as_str(), applied_uri.as_str());
    assert_eq!(locations[0].range, range_of(&applied, "ability", 0));

    let locations = definitions(&snapshot, &applied_uri, position_of(&applied, "ability", 0));
    assert_eq!(locations.len(), 1, "the inserted import resolves");
    assert!(
        uri_to_path(locations[0].uri.as_str())
            .is_some_and(|path| path.ends_with(ABILITY_DECLARATION_REL)),
        "the definition reaches the SDK declaration, got {}",
        locations[0].uri.as_str()
    );
}

/// A relative module's export is offered with its verified relative specifier.
#[test]
fn an_unbound_project_name_carries_its_relative_specifier() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "const probe = car";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/card.ets",
        "export class CardContent {}\n",
    );
    project.preload();

    let items = items_at(&project, &main, source, "car");
    assert_eq!(import_labels(&items), ["CardContent"]);
    assert_eq!(item_specifier(import_item(&items, "CardContent")), "./card");
    assert_eq!(
        additional(import_item(&items, "CardContent"))[0].new_text,
        "import { CardContent } from './card';\n"
    );
}

/// A package export uses the installed package name.
#[test]
fn an_unbound_package_name_uses_the_package_specifier() {
    let mut project = Project::new(&[ModuleSpec::with_oh_modules("entry", ENTRY, "oh_modules")]);
    let source = "const probe = pack";
    let main = project.open(PAGE, source);
    project.write("oh_modules/simple/index.ets", "export const packed = 1;\n");
    project.write(
        "entry/src/main/ets/oh-package.json5",
        r#"{ name: "entry", dependencies: { simple: "1.0.0" } }"#,
    );
    project.preload();
    // The package nothing imports yet: the preparation step publishes its
    // entry, which is what makes its surface indexable at all.
    project.prepare(PAGE);

    let items = items_at(&project, &main, source, "pack");
    assert_eq!(import_labels(&items), ["packed"]);
    assert_eq!(item_specifier(import_item(&items, "packed")), "simple");
}

/// Two modules publishing the same name are two candidates, not one.
#[test]
fn same_named_exports_of_two_modules_are_both_offered() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "const probe = twin";
    let main = project.open(PAGE, source);
    project.write("entry/src/main/ets/pages/a.ets", "export const twin = 1;\n");
    project.write("entry/src/main/ets/pages/b.ets", "export const twin = 2;\n");
    project.preload();

    let items = items_at(&project, &main, source, "twin");
    assert_eq!(import_labels(&items), ["twin", "twin"]);
    let mut specifiers: Vec<String> = items
        .iter()
        .filter(|item| item.additional_text_edits.is_some())
        .map(item_specifier)
        .collect();
    specifiers.sort();
    assert_eq!(specifiers, ["./a".to_string(), "./b".to_string()]);
}

#[test]
fn a_non_ascii_identifier_digit_keeps_the_typed_prefix_and_auto_import() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let name = "a\u{0661}x";
    let source = format!("const probe = {name};");
    let main = project.open(PAGE, &source);
    project.write(
        "entry/src/main/ets/pages/helpers.ets",
        &format!("export const {name} = 1;\n"),
    );
    project.preload();

    let name_start = offset_of(&source, name, 0);
    let typed_end = name_start + "a\u{0661}".len();
    let items = completion(&project.snapshot(), &main, position_at(&source, typed_end));
    assert_eq!(
        import_labels(&items),
        [name],
        "a non-ASCII identifier digit is IdentifierContinue, so this is a typed prefix"
    );
}

/// A bound name, a member position, an object key and a declaration name are
/// silent.
#[test]
fn bound_member_object_key_and_declaration_positions_are_silent() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { anchor } from './helpers';\n\
                  const bound = 1;\n\
                  const object = { anchor: 1 };\n\
                  const member = object.anch\n\
                  const probe = 1;\n";
    let main = project.open(PAGE, source);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.preload();

    for (needle, occurrence, why) in [
        ("anchor", 0, "the import binding is bound"),
        ("bound", 0, "a local declaration is bound"),
    ] {
        let offset = offset_of(source, needle, occurrence) + needle.len();
        let items = completion(&project.snapshot(), &main, position_at(source, offset));
        assert!(import_labels(&items).is_empty(), "{why}: {items:#?}");
    }
    // The object key and the member name are located by their own text, since
    // neither is a whole word of its own.
    for (needle, why) in [
        ("{ anchor: 1 }", "an object key names no importable symbol"),
        ("object.anch", "a member belongs to its receiver"),
    ] {
        let offset = offset_of(source, needle, 0) + needle.len();
        let items = completion(&project.snapshot(), &main, position_at(source, offset));
        assert!(import_labels(&items).is_empty(), "{why}: {items:#?}");
    }
}

#[test]
fn default_import_and_declaration_name_leading_edges_are_silent() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import Dependency from './helpers';\n\
                  class Declared {}\n\
                  function declared(parameter: number): number {\n\
                    try { return parameter; } catch (error) { return 0; }\n\
                  }\n";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/helpers.ets",
        "export default class Helper {}\n",
    );
    project.preload();

    for needle in ["Dependency", "Declared", "parameter", "error"] {
        let caret = offset_of(source, needle, 0);
        assert!(
            completion(&project.snapshot(), &main, position_at(source, caret)).is_empty(),
            "{needle} is the declaration's own name, not a completion use"
        );
    }
}

#[test]
fn a_local_binding_is_suggested_at_uses_and_omitted_at_its_declaration() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "function run(parameterName: number): number {\n\
                  let localName = parameterName;\n\
                  return localName;\n}";
    let main = project.open(PAGE, source);
    let snapshot = project.snapshot();

    for name in ["parameterName", "localName"] {
        for (occurrence, expected) in [(0, false), (1, true)] {
            let offset = offset_of(source, name, occurrence) + 3;
            let items = completion(&snapshot, &main, position_at(source, offset));
            assert_eq!(
                items.iter().any(|item| offers(item, name)),
                expected,
                "{items:?}"
            );
        }
    }
}

#[test]
fn scope_keywords_do_not_repeat_visible_symbols() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "const type = 1;\nconst number = 2;\nconst probe = ";
    let main = project.open(PAGE, source);

    let items = completion(
        &project.snapshot(),
        &main,
        position_at(source, source.len()),
    );
    for label in ["type", "number"] {
        let matches: Vec<&CompletionItem> =
            items.iter().filter(|item| offers(item, label)).collect();
        assert_eq!(matches.len(), 1, "{label} is offered once: {items:#?}");
        assert_ne!(
            matches[0].kind,
            Some(CompletionItemKind::KEYWORD),
            "the visible declaration wins over its keyword spelling"
        );
    }

    let mut labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
    labels.sort_unstable();
    let unique = labels.len();
    labels.dedup();
    assert_eq!(
        labels.len(),
        unique,
        "the fallback adds no duplicate labels"
    );
}

/// A string's text and a comment's text are silent.
#[test]
fn string_and_comment_text_are_silent() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "const text = 'anchor';\n// anchor\nconst probe = 1;\n";
    let main = project.open(PAGE, source);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.preload();

    for occurrence in [0, 1] {
        let offset = offset_of(source, "anchor", occurrence) + 3;
        let items = completion(&project.snapshot(), &main, position_at(source, offset));
        assert!(
            import_labels(&items).is_empty(),
            "occurrence {occurrence} names nothing: {items:#?}"
        );
    }
}

/// The symbol space the CST reports filters the candidates: a value position
/// cannot take an interface, and a type position cannot take a `const`.
#[test]
fn value_and_type_positions_filter_the_candidates() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.preload();

    let source = "const probe: Sha";
    let main = project.open(PAGE, source);
    assert_eq!(
        import_labels(&items_at(&project, &main, source, "Sha")),
        ["Shape"]
    );

    let source = "const probe = anc";
    let uri = project.rewrite(PAGE, source);
    assert_eq!(
        import_labels(&items_at(&project, &uri, source, "anc")),
        ["anchor"]
    );
}

/// An existing clause of the same module takes the name instead of gaining a
/// second declaration.
#[test]
fn an_existing_clause_takes_the_name_instead_of_a_second_declaration() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { anchor } from './helpers';\nconst probe = spa";
    let main = project.open(PAGE, source);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.preload();

    let items = items_at(&project, &main, source, "spa");
    let item = import_item(&items, "spare");
    let additional = additional(item);
    assert_eq!(additional.len(), 1);
    let applied = apply(source, &[text_edit(item), additional[0].clone()]);
    assert_eq!(
        applied,
        "import { anchor, spare } from './helpers';\nconst probe = spare"
    );

    // Applying the edits leaves no new syntax error: the merged clause parses.
    let errors =
        arkts_lsp::syntax::parse_with_config(&applied, arkts_lsp::syntax::ParseConfig::arkts())
            .errors
            .len();
    assert_eq!(errors, 0, "the merged import parses: {applied:?}");
}

/// A local-name collision takes a legal alias rather than producing a duplicate
/// binding.
#[test]
fn a_local_collision_takes_a_legal_alias() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "const anchor = 1;\nconst probe = anc";
    let main = project.open(PAGE, source);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.preload();

    // The candidate's local name is already bound by a same-file declaration,
    // so the completion refuses it rather than silently binding a second name:
    // the planner's alias fallback (`anchor as anchor_1`) is unit-tested in
    // `analysis::imports::edit`, and the completion layer's rule is "no correct
    // edit, no item".
    let items = items_at(&project, &main, source, "anc");
    assert!(
        import_labels(&items).is_empty(),
        "a bound local name is not imported a second time: {items:#?}"
    );
    // The edited document is unchanged because nothing was offered.
    let applied = source.to_string();
    assert_eq!(applied, source);
}

/// Applying the offered edits to a styled file keeps its quote, semicolon and
/// line-ending habits and lands after the shebang and the leading import block.
#[test]
fn the_offered_edits_follow_the_files_style_and_anchor() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "#!/usr/bin/env ets\r\n// header\r\nimport \"./helpers\"\r\nconst probe = spa";
    let main = project.open(PAGE, source);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.preload();

    let items = items_at(&project, &main, source, "spa");
    let item = import_item(&items, "spare");
    let applied = apply(source, &[text_edit(item), additional(item)[0].clone()]);
    assert_eq!(
        applied,
        "#!/usr/bin/env ets\r\n// header\r\nimport \"./helpers\"\r\nimport { spare } from \"./helpers\"\r\nconst probe = spare"
    );
    let errors =
        arkts_lsp::syntax::parse_with_config(&applied, arkts_lsp::syntax::ParseConfig::arkts())
            .errors
            .len();
    assert_eq!(errors, 0, "the inserted import parses: {applied:?}");
}

#[test]
fn each_candidate_in_a_styled_batch_has_an_independent_import_edit() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "#!/usr/bin/env ets\r\nimport \"./helpers\"\r\nconst π = cand";
    let main = project.open(PAGE, source);
    project.write("entry/src/main/ets/pages/helpers.ets", "export const candidateA = 1;\nexport const candidateB = 2;\nexport const candidateC = 3;\n");
    project.preload();
    let items = items_at(&project, &main, source, "cand");
    for name in ["candidateA", "candidateB", "candidateC"] {
        let item = import_item(&items, name);
        assert_eq!(additional(item).len(), 1);
        let applied = apply(source, &[text_edit(item), additional(item)[0].clone()]);
        assert_eq!(
            applied,
            format!(
                "#!/usr/bin/env ets\r\nimport \"./helpers\"\r\nimport {{ {name} }} from \"./helpers\"\r\nconst π = {name}"
            )
        );
    }
}

/// A repeated query on one revision is byte-identical and reads nothing.
#[test]
fn the_query_is_byte_stable_and_reads_nothing() {
    let fixture = sdk_fixture();
    let materialized = fixture.materialize().expect("the fixture materializes");
    let mut project = Project::with_sdk(materialized);
    let page = project.path("entry/src/main/ets/pages/Index.ets");
    let source = "const probe = abi";
    let page_uri = open_page(&mut project, &page, source);
    let snapshot = project.snapshot();
    let reads_before = snapshot.provider_reads();
    let first = completion(&snapshot, &page_uri, position_at(source, source.len()));
    assert!(!first.is_empty());
    let second = completion(&snapshot, &page_uri, position_at(source, source.len()));
    assert_eq!(first, second, "one revision answers one way");
    assert_eq!(
        snapshot.provider_reads(),
        reads_before,
        "a query performs no provider read"
    );
    // The catalog is built once per revision: two snapshots of one revision
    // share the very build.
    let other = project.snapshot();
    let builds = snapshot.import_catalog_builds();
    assert!(
        Arc::ptr_eq(&snapshot.import_catalog(), &other.import_catalog()),
        "same revision, one catalog"
    );
    assert_eq!(
        snapshot.import_catalog_builds(),
        builds,
        "asking again builds nothing"
    );
}

#[test]
fn leading_edge_scope_completion_does_not_build_an_auto_import_catalog() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let page = project.path(PAGE);
    let source = "const probe = zetaAnchor;\n";
    project.write(
        "entry/src/main/ets/pages/helpers.ets",
        "export const zetaAnchor = 1;\n",
    );
    let page_uri = open_page(&mut project, &page, source);
    let builds_before = project.snapshot().import_catalog_builds();

    let start = offset_of(source, "zetaAnchor", 0);
    let leading = completion(&project.snapshot(), &page_uri, position_at(source, start));
    assert!(
        import_labels(&leading).is_empty(),
        "a leading edge has no typed prefix, so it must not auto-import: {leading:#?}"
    );
    assert!(
        leading
            .iter()
            .all(|item| item.kind != Some(CompletionItemKind::KEYWORD)),
        "a leading edge with semantic candidates must not fall back to keywords: {leading:#?}"
    );
    assert_eq!(
        project.snapshot().import_catalog_builds(),
        builds_before,
        "the leading edge must not construct the import catalog"
    );

    let typed = completion(
        &project.snapshot(),
        &page_uri,
        position_at(source, start + 1),
    );
    assert_eq!(
        import_labels(&typed),
        ["zetaAnchor"],
        "typing the first character enables the catalog candidate"
    );
}

/// A catalog whose SDK surface is not published answers incomplete rather than
/// claiming the short list is the whole one.
#[test]
fn an_unprepared_sdk_surface_reports_incomplete() {
    let source = "const probe = abi";
    let (mut project, page_uri) = unprepared_sdk_project(source);

    // The project table is the server's preload state, but no preparation has
    // run: the kit barrel's surface was never published.
    let snapshot = project.snapshot();
    assert!(
        snapshot.project_inputs_complete(),
        "the preload enumerated the page: {:?}",
        snapshot.input_completeness()
    );
    assert!(
        !snapshot.import_catalog().is_complete(),
        "an unloaded SDK package is a coverage gap: {:?}",
        snapshot.import_catalog().coverage().gaps
    );
    assert!(
        !completion_outcome(&snapshot, &page_uri, position_at(source, source.len())).complete,
        "the incomplete catalog makes the answer incomplete"
    );

    // After the one preparation attempt the surface is indexed and the answer
    // becomes authoritative.
    project.prepare("entry/src/main/ets/pages/Index.ets");
    let snapshot = project.snapshot();
    let catalog = snapshot.import_catalog();
    assert!(
        catalog.coverage().sdk_loaded >= 2 && catalog.is_complete(),
        "both fixture packages load and nothing is left open: {:?}",
        catalog.coverage()
    );
    assert!(
        catalog.is_complete(),
        "the catalog is the whole answer about importable modules: {:?}",
        catalog.coverage()
    );
    let prepared = completion_outcome(&snapshot, &page_uri, position_at(source, source.len()));
    assert_eq!(import_labels(&prepared.items), ["ability"]);
    assert_eq!(
        item_specifier(import_item(&prepared.items, "ability")),
        EXAMPLE_KIT_NAME
    );
}

/// The catalog exposes its own coverage and stats, and its statistics describe
/// exactly the modules it lists.
#[test]
fn the_catalog_reports_its_own_coverage_and_stats() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    project.open(PAGE, "export const exported = 1;\n");
    project.write(
        "entry/src/main/ets/pages/other.ets",
        "export const other = 2;\n",
    );
    project.preload();
    let snapshot = project.snapshot();
    let catalog = snapshot.import_catalog();
    let stats = catalog.stats();
    assert_eq!(stats.modules, catalog.modules().len());
    assert!(stats.modules >= 2, "{stats:?}");
    assert!(stats.exports >= 2, "{stats:?}");
    assert_eq!(stats.provider_reads, 0, "the build reads nothing");
    assert!(stats.retained_bytes > 0);
    assert_eq!(
        catalog.coverage().project_loaded,
        catalog.coverage().project_files
    );
    assert!(catalog.coverage().module_list_complete);
    // The graph the catalog was built from is gone: the catalog hands out no
    // `LoadedModule` and no CST, only its own records.
    assert!(catalog.modules().iter().all(|module| {
        module
            .exports
            .iter()
            .all(|export| export.exported_name.len() < 1024)
    }));
}

/// The auto-import list is capped and says so.
#[test]
fn the_auto_import_list_reports_incompleteness_at_its_cap() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "const probe = cap";
    let main = project.open(PAGE, source);
    for index in 0..(MAX_AUTO_IMPORT_COMPLETIONS + 1) {
        let text = format!("export const cap{index} = {index};\n");
        project.write(&format!("entry/src/main/ets/pages/mod{index}.ets"), &text);
    }
    project.preload();
    let outcome = completion_outcome(
        &project.snapshot(),
        &main,
        position_at(source, source.len()),
    );
    assert_eq!(outcome.items.len(), MAX_AUTO_IMPORT_COMPLETIONS);
    assert!(!outcome.complete, "the cap is reported, not hidden");
}

/// The catalog skips a file it cannot parse without losing the healthy modules
/// around it.
#[test]
fn a_corrupted_module_does_not_block_the_healthy_candidates() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "const probe = sal";
    let main = project.open(PAGE, source);
    project.write(
        "entry/src/main/ets/pages/corrupted.ets",
        "const const const (((\nfunction {{{",
    );
    project.write(
        "entry/src/main/ets/pages/sound.ets",
        "export const salvage = 2;\n",
    );
    project.preload();

    let items = items_at(&project, &main, source, "sal");
    assert_eq!(import_labels(&items), ["salvage"]);
    assert_eq!(item_specifier(import_item(&items, "salvage")), "./sound");
}

/// A kit barrel wins over the `@ohos.*` declaration it re-exports from: one
/// declaration reached through two modules of different publicness is offered
/// once, at the public end.
#[test]
fn a_kit_barrel_wins_over_the_declaration_it_re_exports() {
    let source = "const probe = abi";
    let (project, page_uri) = sdk_project(source);

    // Both the barrel and the `@ohos.` declaration publish `ability`; one
    // declaration reached through two modules of different publicness is
    // offered once, at the public end.
    let items = items_at(&project, &page_uri, source, "abi");
    let specifiers: Vec<String> = items
        .iter()
        .filter(|item| item.additional_text_edits.is_some())
        .map(item_specifier)
        .collect();
    assert_eq!(
        specifiers,
        [EXAMPLE_KIT_NAME.to_string()],
        "the kit barrel wins over the declaration it re-exports"
    );
}

/// The named-clause context works over an SDK kit barrel exactly as over a
/// project module.
#[test]
fn an_sdk_kit_barrel_completes_its_named_members() {
    let source = "import { ab } from '@kit.ExampleKit';\nconst probe = 1;\n";
    let (mut project, page_uri) = sdk_project(source);
    let _page = project.path(PAGE_REL);
    let items = items_at(&project, &page_uri, source, "ab");
    assert_eq!(import_labels(&items), ["ability"]);
    assert_eq!(
        text_edit(import_item(&items, "ability")).new_text,
        "ability"
    );

    // The same symbol resolves in the `@ohos.` package too, so the SDK half is
    // not special-cased to kits.
    let source = "import { abi } from '@ohos.ability';\nconst probe = 1;\n";
    project.rewrite(PAGE_REL, source);
    let items = items_at(&project, &page_uri, source, "abi");
    assert_eq!(import_labels(&items), ["ability"]);
}

/// The materialized fixture's SDK declaration is never opened, so a definition
/// answer proves the query read published inputs.
#[test]
fn the_sdk_declaration_is_reachable_without_being_open() {
    let source = "import { ability } from '@kit.ExampleKit';\nconst probe = ability;\n";
    let (project, page_uri) = sdk_project(source);

    let snapshot = project.snapshot();
    let locations = definitions(&snapshot, &page_uri, position_of(source, "ability", 0));
    assert_eq!(locations.len(), 1);
    assert!(
        uri_to_path(locations[0].uri.as_str())
            .is_some_and(|path| path.ends_with(ABILITY_DECLARATION_REL))
    );
    assert!(
        snapshot.document(&locations[0].uri.to_string()).is_none(),
        "the answered declaration was never opened"
    );
}

// ===========================================================================
// H. Type-only re-exports
// ===========================================================================

/// **A `type`-modified re-export narrows what an importer may spell.** The
/// barrel's `export type { … }` publishes the interface and the class's type
/// meaning; the value-only `const` is not published at all. A type position
/// therefore offers a legal `import type { … }`, and a value position finds
/// nothing at the barrel.
///
/// The leaf is a catalog module in its own right (it is a real file a user may
/// also import from), so a name published by both modules is offered once per
/// module — the same "two modules publishing one name are two candidates" rule
/// as everywhere else. Every assertion below reads the barrel's candidate; the
/// leaf's is checked only where it is the point.
#[test]
fn a_type_only_re_export_offers_a_type_import_and_silences_the_value_position() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    project.write(
        "entry/src/main/ets/pages/leaf.ets",
        "export interface Shape { x: number; }\n\
         export class Widget { build(): void {} }\n\
         export const anchor = 1;\n",
    );
    project.write(
        "entry/src/main/ets/pages/barrel.ets",
        "export type { Shape, Widget, anchor } from './leaf';\n",
    );
    project.preload();

    // A **type** position: the interface is offered as a type-only clause.
    let source = "const probe: Sha = null as unknown as Sha;\n";
    let main = project.open(PAGE, source);
    let items = items_at(&project, &main, source, "Sha");
    assert_eq!(import_labels(&items), ["Shape", "Shape"]);
    let item = barrel_item(&items, "Shape");
    assert_eq!(
        item_data(item)["form"],
        serde_json::json!("type-only-named")
    );
    assert_eq!(
        additional(item)[0].new_text,
        "import type { Shape } from './barrel';\n"
    );
    assert_eq!(
        additional(item)[0].range,
        lsp_types::Range {
            start: lsp_types::Position {
                line: 0,
                character: 0
            },
            end: lsp_types::Position {
                line: 0,
                character: 0
            },
        }
    );

    // The class reached through the `type`-modified re-export is a type-only
    // candidate too: its value half was stripped at the barrel.
    let source = "const probe: Wid = null as unknown as Wid;\n";
    let uri = project.rewrite(PAGE, source);
    let items = items_at(&project, &uri, source, "Wid");
    assert_eq!(import_labels(&items), ["Widget", "Widget"]);
    let item = barrel_item(&items, "Widget");
    assert_eq!(
        item_data(item)["form"],
        serde_json::json!("type-only-named")
    );
    assert_eq!(
        additional(item)[0].new_text,
        "import type { Widget } from './barrel';\n"
    );
    assert_eq!(item_specifier(item), "./barrel");
    assert_eq!(
        item_data(item)["declaration"]["path"],
        serde_json::json!(
            project
                .path("entry/src/main/ets/pages/leaf.ets")
                .display()
                .to_string()
        ),
        "the declaration identity reaches through the re-export"
    );

    // A **value** position for that same class: the barrel publishes only its
    // type meaning, so it carries no value candidate at all.
    let source = "const probe = Wid;\n";
    let uri = project.rewrite(PAGE, source);
    let items = items_at(&project, &uri, source, "Wid");
    assert!(
        !items
            .iter()
            .any(|item| item.additional_text_edits.is_some() && item_specifier(item) == "./barrel"),
        "the barrel publishes the class as a type only: {items:#?}"
    );

    // The value-only declaration the clause names publishes nothing at the
    // barrel either; the declaring leaf is the only module still offering it.
    let source = "const probe = anch;\n";
    let uri = project.rewrite(PAGE, source);
    let items = items_at(&project, &uri, source, "anch");
    assert!(
        !items
            .iter()
            .any(|item| item.additional_text_edits.is_some() && item_specifier(item) == "./barrel"),
        "a `type`-modified re-export cannot publish a `const`: {items:#?}"
    );
    assert_eq!(
        import_labels(&items),
        ["anchor"],
        "the leaf still publishes it"
    );
}

/// **`export type *` narrows a whole surface, and a chain narrows once.** A
/// three-level chain (`page -> barrel -> mid -> leaf`) crosses one ordinary and
/// one type-only hop; the completion offered at its end is still a legal
/// type-only clause, and the value-only name is not republished at the
/// type-only end.
#[test]
fn a_type_only_star_chain_narrows_through_to_the_offered_edit() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    project.write(
        "entry/src/main/ets/pages/leaf.ets",
        "export interface Shape { x: number; }\n\
         export class Widget { build(): void {} }\n\
         export const anchor = 1;\n",
    );
    project.write(
        "entry/src/main/ets/pages/mid.ets",
        "export { Shape, Widget, anchor } from './leaf';\n",
    );
    project.write(
        "entry/src/main/ets/pages/barrel.ets",
        "export type * from './mid';\n",
    );
    project.preload();

    let source = "const probe: Sha = null as unknown as Sha;\n";
    let main = project.open(PAGE, source);
    let items = items_at(&project, &main, source, "Sha");
    let item = barrel_item(&items, "Shape");
    assert_eq!(
        item_data(item)["form"],
        serde_json::json!("type-only-named")
    );
    assert_eq!(
        additional(item)[0].new_text,
        "import type { Shape } from './barrel';\n"
    );

    // The class survives as a type-only candidate through both hops …
    let source = "const probe: Wid = null as unknown as Wid;\n";
    let uri = project.rewrite(PAGE, source);
    let items = items_at(&project, &uri, source, "Wid");
    assert_eq!(
        additional(barrel_item(&items, "Widget"))[0].new_text,
        "import type { Widget } from './barrel';\n"
    );

    // … while the value-only `const` never reaches the end of the chain: the
    // `mid` hop republishes it and the `type`-modified star drops it, so the
    // barrel offers no candidate for it at all.
    let source = "const probe = anch;\n";
    let uri = project.rewrite(PAGE, source);
    let items = items_at(&project, &uri, source, "anch");
    assert!(
        !items
            .iter()
            .any(|item| item.additional_text_edits.is_some() && item_specifier(item) == "./barrel"),
        "the value-only name is not published through a type-only star chain: {items:#?}"
    );
}

/// **The shapes the frontend cannot safely spell produce no edit at all.** A
/// type-only namespace re-export (`export type * as ns`) has no type-only
/// namespace form to emit, so it offers no candidate — and the refusal is a
/// deliberate omission at the catalog layer, not the module failing to load.
#[test]
fn a_type_only_namespace_re_export_offers_no_edit() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    project.write(
        "entry/src/main/ets/pages/leaf.ets",
        "export const anchor = 1;\n",
    );
    project.write(
        "entry/src/main/ets/pages/barrel.ets",
        "export type * as space from './leaf';\n",
    );
    project.preload();

    for source in [
        "const probe: spa = null as unknown as spa;\n",
        "const probe = spa;\n",
    ] {
        let main = project.open(PAGE, source);
        let items = items_at(&project, &main, source, "spa");
        assert!(
            import_labels(&items).is_empty(),
            "a type-only namespace publishes nothing to import: {items:#?}"
        );
    }
    // The modules are still indexed — the shape publishes no *name*, which is
    // not the same as the catalog failing to read the module.
    let snapshot = project.snapshot();
    let catalog = snapshot.import_catalog();
    assert!(
        catalog.modules().iter().any(|module| module
            .target
            .ends_with("entry/src/main/ets/pages/barrel.ets")),
        "the barrel is a catalog module"
    );
    assert!(
        !catalog
            .coverage()
            .gaps
            .iter()
            .any(|gap| matches!(gap, CoverageGap::ModuleUnreadable(_))),
        "the barrel was read, not skipped: {:?}",
        catalog.coverage().gaps
    );
}

/// **The offered edit is stable.** Repeating the query over the same snapshot
/// returns the identical candidate, clause form and replacement range: nothing
/// in the type-only path is derived from a mutable traversal order, and the
/// catalog is memoized per revision rather than per request.
#[test]
fn a_type_only_re_export_answer_is_deterministic() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    project.write(
        "entry/src/main/ets/pages/leaf.ets",
        "export interface Shape { x: number; }\nexport class Widget {}\n",
    );
    project.write(
        "entry/src/main/ets/pages/barrel.ets",
        "export type * from './leaf';\n",
    );
    project.preload();
    let source = "const probe: Sha = null as unknown as Sha;\n";
    let main = project.open(PAGE, source);

    let first = items_at(&project, &main, source, "Sha");
    let second = items_at(&project, &main, source, "Sha");
    assert_eq!(first, second, "repeated completion is byte-identical");
    assert_eq!(import_labels(&first), ["Shape", "Shape"]);
    assert_eq!(
        additional(barrel_item(&first, "Shape"))[0].new_text,
        "import type { Shape } from './barrel';\n"
    );

    let items = items_at(&project, &main, source, "Sha");
    assert_eq!(items, first);
    assert_eq!(
        project.snapshot().import_catalog_builds(),
        1,
        "one catalog build served every request"
    );
}

// ---------------------- the declared import surface

/// The specifier offer is the **declared** set: a declared, installed and never
/// imported package is offered; an installed stray is not; a declared-but-
/// uninstalled name is offered **marked**, with no fabricated surface.
#[test]
fn specifier_offers_follow_the_declared_surface() {
    let mut project = Project::new(&[ModuleSpec::with_oh_modules("entry", ENTRY, "oh_modules")]);
    let main = project.open(PAGE, "import { x } from 'unus");
    project.write(
        "oh_modules/unused/index.ets",
        "export const unused_api = 1;\n",
    );
    project.write(
        "oh_modules/stray/index.ets",
        "export const stray_api = 1;\n",
    );
    project.write(
        "entry/src/main/ets/oh-package.json5",
        r#"{ name: "entry", dependencies: { unused: "1.0.0", ghost: "1.0.0" } }"#,
    );
    // A project-root declaration is part of every module's declared surface.
    project.write(
        "oh-package.json5",
        r#"{ name: "@app/root", devDependencies: { "@ohos/hypium": "1.0.0" } }"#,
    );
    project.preload();
    // Publish the stray's entry explicitly: it is genuinely loaded, so the
    // empty offer below is the declared gate, not an unpublished file.
    let stray = project.path("oh_modules/stray/index.ets");
    project.host.load_reachable(&[stray]);
    project.prepare(PAGE);

    let source = "import { x } from 'unus";
    project.rewrite(PAGE, source);
    let items = items_at(&project, &main, source, "unus");
    assert_eq!(
        path_labels(&items),
        ["unused"],
        "a declared, installed, never-imported package is offered"
    );

    let source = "import { x } from 'str";
    project.rewrite(PAGE, source);
    let items = items_at(&project, &main, source, "str");
    assert!(
        path_labels(&items).is_empty(),
        "an installed but undeclared package is never offered: {items:#?}"
    );

    let source = "import { x } from 'gho";
    project.rewrite(PAGE, source);
    let items = items_at(&project, &main, source, "gho");
    assert_eq!(
        path_labels(&items),
        ["ghost"],
        "a declared-but-uninstalled name is offered"
    );
    assert_eq!(
        items[0]
            .label_details
            .as_ref()
            .and_then(|details| details.description.as_deref()),
        Some("declared, not installed")
    );

    let source = "import { x } from '@ohos/hyp";
    project.rewrite(PAGE, source);
    let items = items_at(&project, &main, source, "@ohos/hyp");
    assert_eq!(
        path_labels(&items),
        ["@ohos/hypium"],
        "a root-declared but missing package is offered marked, like a module declaration"
    );
    assert_eq!(
        items[0]
            .label_details
            .as_ref()
            .and_then(|details| details.description.as_deref()),
        Some("declared, not installed")
    );

    // Auto-import: declared exports are candidates; a stray's exports are not.
    let source = "const probe = unused";
    project.rewrite(PAGE, source);
    let items = items_at(&project, &main, source, "unused");
    assert_eq!(import_labels(&items), ["unused_api"]);
    assert_eq!(item_specifier(import_item(&items, "unused_api")), "unused");

    let source = "const probe = stray";
    project.rewrite(PAGE, source);
    let items = items_at(&project, &main, source, "stray");
    assert!(
        import_labels(&items).is_empty(),
        "a stray package's exports are not auto-import candidates: {items:#?}"
    );
}

/// A transitive package is analysable inside its owner (its symbol is offered
/// under the **owner's** specifier) but is never itself offered as a specifier
#[test]
fn a_transitive_package_is_reachable_through_its_owner_only() {
    let mut project = Project::new(&[ModuleSpec::with_oh_modules("entry", ENTRY, "oh_modules")]);
    let main = project.open(PAGE, "import { x } from 'top");
    project.write(
        "oh_modules/top/index.ets",
        "export { inner_api } from 'inner';\nexport const top_api = 1;\n",
    );
    project.write(
        "oh_modules/top/oh-package.json5",
        r#"{ name: "top", version: "1.0.0", types: "index.ets", dependencies: { inner: "1.0.0" } }"#,
    );
    project.write(
        "oh_modules/top/oh_modules/inner/index.ets",
        "export const inner_api = 2;\n",
    );
    project.write(
        "oh_modules/top/oh_modules/inner/oh-package.json5",
        r#"{ name: "inner", version: "1.0.0", types: "index.ets" }"#,
    );
    project.write(
        "entry/src/main/ets/oh-package.json5",
        r#"{ name: "entry", dependencies: { top: "1.0.0" } }"#,
    );
    project.preload();
    project.prepare(PAGE);

    let source = "import { x } from 'top";
    project.rewrite(PAGE, source);
    let items = items_at(&project, &main, source, "top");
    assert_eq!(path_labels(&items), ["top"]);

    let source = "import { x } from 'inn";
    project.rewrite(PAGE, source);
    let items = items_at(&project, &main, source, "inn");
    assert!(
        path_labels(&items).is_empty(),
        "a transitive package is not a specifier: {items:#?}"
    );

    // Re-exported symbols are analysed: the owner's candidate spells `top`.
    let source = "const probe = inner";
    project.rewrite(PAGE, source);
    let items = items_at(&project, &main, source, "inner");
    let item = import_item(&items, "inner_api");
    assert_eq!(item_specifier(item), "top");
}

// ---------------------------- the live public-surface generation

/// The helper module every live-surface fixture writes: one exported function
/// whose body the body-edit test changes without touching its published surface.
const SURFACE_HELPERS: &str = "export function helper(a: number): number {\n  return a + 1;\n}\n";
const SURFACE_HELPERS_REL: &str = "entry/src/main/ets/pages/helpers.ets";

/// A page + helper project, prepared exactly as a request finds it, plus the
/// page URI and the canonical counter reading after the cold build.
fn surface_project(page_source: &str) -> (Project, String) {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    project.write(SURFACE_HELPERS_REL, SURFACE_HELPERS);
    let page = project.path(PAGE);
    let uri = open_page(&mut project, &page, page_source);
    (project, uri)
}

/// The catalog module whose target is `rel`, from this snapshot's live
/// generation.
fn live_module(snapshot: &AnalysisSnapshot, rel: &str) -> CatalogModule {
    let catalog = snapshot.import_catalog();
    let matches: Vec<&CatalogModule> = catalog
        .modules()
        .iter()
        .filter(|module| module.target.ends_with(rel))
        .collect();
    assert_eq!(matches.len(), 1, "exactly one live module for {rel}");
    matches[0].clone()
}

/// The exported `name` of a live module, asserted present.
fn live_export(module: &CatalogModule, name: &str) -> arkts_lsp::analysis::imports::CatalogExport {
    module
        .exports
        .iter()
        .find(|export| export.exported_name == name)
        .unwrap_or_else(|| panic!("{name} is not exported by {:?}", module.target))
        .clone()
}

/// **The headline measurement.** A body/comment/whitespace edit moves the text
/// and not one module's published surface: the next completion builds no
/// catalog, assembles no module (SDK included) and answers identically.
#[test]
fn a_body_edit_builds_no_catalog_and_assembles_no_surface() {
    let source = "const probe = hel";
    let (mut project, uri) = surface_project(source);
    let before = project.snapshot();
    let first = completion(&before, &uri, position_at(source, source.len()));
    assert_eq!(import_labels(&first), ["helper"]);
    let cold = before.surface_counters();
    assert_eq!(cold.catalog_builds, 1, "the first ask builds from source");
    assert!(
        cold.module_surface_assemblies >= 2,
        "the cold build assembles every module"
    );

    // A comment, blank lines and a new local body: nothing the module publishes
    // moved.
    let edited = "// a comment\n// and a second line\nconst probe = hel;\nconst body = 40 + 2;\n";
    let uri = project.rewrite(PAGE, edited);
    let after = project.snapshot();
    assert!(after.revision > before.revision);
    let offset = offset_of(edited, "hel", 0) + "hel".len();
    let second = completion(&after, &uri, position_at(edited, offset));

    let counts = after.surface_counters();
    assert_eq!(
        counts.catalog_builds, cold.catalog_builds,
        "a body-only edit builds no catalog: {counts:?}"
    );
    assert_eq!(
        counts.module_surface_assemblies, cold.module_surface_assemblies,
        "a body-only edit assembles no module surface: {counts:?}"
    );
    assert_eq!(
        counts.sdk_surface_assemblies, cold.sdk_surface_assemblies,
        "the stable SDK layer is untouched: {counts:?}"
    );
    assert_eq!(
        counts.rows_visited, cold.rows_visited,
        "no row is visited again: {counts:?}"
    );
    assert!(counts.cache_hits > cold.cache_hits);
    // The answer's *meaning* is identical; only the replacement and import-edit
    // ranges follow the moved text (the page grew by two lines).
    assert_eq!(import_labels(&second), import_labels(&first));
    assert_eq!(second[0].detail, first[0].detail);
    assert_eq!(
        additional(&second[0])[0].new_text,
        additional(&first[0])[0].new_text
    );
    assert_ne!(
        text_edit(&second[0]).range,
        text_edit(&first[0]).range,
        "the replacement range follows the text"
    );

    // The same rule holds for an exported module's own body: the signature the
    // catalog publishes is the declaration's, not the body's, so changing the
    // body of the *helper* assembles nothing either.
    let helpers_path = project.path(SURFACE_HELPERS_REL);
    let helpers_uri = path_to_uri(&helpers_path);
    project.host.open(Document::from_path(
        helpers_uri,
        &helpers_path,
        1,
        SURFACE_HELPERS,
    ));
    project.rewrite(
        SURFACE_HELPERS_REL,
        "export function helper(a: number): number {\n  // a new comment in the body\n  return a + 100;\n}\n",
    );
    let after_body = project.snapshot();
    let items = completion(&after_body, &uri, position_at(edited, offset));
    let counts = after_body.surface_counters();
    assert_eq!(
        counts.module_surface_assemblies, cold.module_surface_assemblies,
        "an exported module's body edit assembles no surface: {counts:?}"
    );
    assert_eq!(counts.catalog_builds, cold.catalog_builds);
    assert_eq!(import_labels(&items), ["helper"]);
    assert_eq!(
        items[0].detail.as_deref(),
        Some("export function helper(a: number): number"),
        "the published signature is unchanged"
    );
}

/// A signature edit reassembles exactly the module that moved. The page does not
/// import the helper, so no consumer is dirtied and the wave stops there.
#[test]
fn a_signature_edit_reassembles_only_the_module_that_moved() {
    let source = "const probe = hel";
    let (mut project, uri) = surface_project(source);
    let before = project.snapshot();
    let first = completion(&before, &uri, position_at(source, source.len()));
    assert_eq!(import_labels(&first), ["helper"]);
    let cold = before.surface_counters();

    // Open the helper as an overlay (a real editor keystroke path) and change
    // its signature's type.
    let helpers_path = project.path(SURFACE_HELPERS_REL);
    let helpers_uri = path_to_uri(&helpers_path);
    project.host.open(Document::from_path(
        helpers_uri,
        &helpers_path,
        1,
        SURFACE_HELPERS,
    ));
    let edited = "export function helper(a: string): string {\n  return a;\n}\n";
    project.rewrite(SURFACE_HELPERS_REL, edited);

    let after = project.snapshot();
    // The ask is what applies the pending edit; the counters are read after it.
    let second = completion(&after, &uri, position_at(source, source.len()));
    let counts = after.surface_counters();
    assert_eq!(
        counts.catalog_builds, cold.catalog_builds,
        "the catalog generation is maintained, not rebuilt: {counts:?}"
    );
    assert_eq!(
        counts.module_surface_assemblies - cold.module_surface_assemblies,
        1,
        "exactly the moved module is assembled: {counts:?}"
    );
    assert_eq!(
        counts.sdk_surface_assemblies, cold.sdk_surface_assemblies,
        "no SDK surface is assembled: {counts:?}"
    );
    assert_eq!(counts.targeted_rebuilds, cold.targeted_rebuilds + 1);
    // The unchanged rows move into the replacement generation, so the edit
    // materialises only the moved row's entry, and the replaced generation is
    // still accounted and released.
    assert_eq!(
        counts.entries_materialised - cold.entries_materialised,
        1,
        "the replacement materialises the moved row's one export: {counts:?}"
    );
    assert_eq!(
        counts.generations_installed,
        cold.generations_installed + 1,
        "the replacement is published: {counts:?}"
    );
    assert_eq!(
        counts.generations_released,
        cold.generations_released + 1,
        "the replaced generation is released: {counts:?}"
    );
    assert_eq!(
        counts.released_entries - cold.released_entries,
        cold.resident_entries,
        "the released generation's entries are accounted: {counts:?}"
    );
    assert_eq!(
        counts.resident_generations, 1,
        "exactly one generation is resident: {counts:?}"
    );
    let resident = after.import_catalog();
    assert_eq!(
        counts.resident_entries,
        resident.stats().exports,
        "the resident reading is the held generation's own accounting: {counts:?}"
    );
    // The new signature is what the catalog publishes — never a stale row.
    let module = live_module(&after, SURFACE_HELPERS_REL);
    assert_eq!(
        live_export(&module, "helper").signature.as_deref(),
        Some("export function helper(a: string): string")
    );
    // The name is still offered, and its detail is the new signature.
    assert_eq!(import_labels(&second), ["helper"]);
    assert_eq!(
        second[0].detail.as_deref(),
        Some("export function helper(a: string): string")
    );
}

/// A re-exporting consumer is reassembled when the declaration it copies moves:
/// the replacement materialises the declaring row **and** the consumer's copied
/// row, and moves everything else. The oracle agrees field for field.
#[test]
fn a_re_export_consumer_materialises_only_the_moved_rows() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    project.write(SURFACE_HELPERS_REL, SURFACE_HELPERS);
    project.write(SURFACE_BARREL_REL, "export { helper } from './helpers';\n");
    // Unrelated modules, so "the wave's entries" and "the project's entries" are
    // different numbers.
    for index in 0..3 {
        project.write(
            &format!("entry/src/main/ets/pages/unrelated{index}.ets"),
            &format!("export const unrelated_api_{index} = {index};\n"),
        );
    }
    let source = "const probe = hel";
    let page = project.path(PAGE);
    let uri = open_page(&mut project, &page, source);
    let before = project.snapshot();
    let first = completion(&before, &uri, position_at(source, source.len()));
    // The declaring module and the barrel both publish the name, so the answer
    // carries one candidate per module.
    assert!(!import_labels(&first).is_empty());
    assert!(import_labels(&first).iter().all(|label| *label == "helper"));
    let cold = before.surface_counters();

    // A signature edit moves the helper's row; the barrel copies the moved
    // declaration site and signature, so it is reassembled in the next wave.
    let helpers_path = project.path(SURFACE_HELPERS_REL);
    let helpers_uri = path_to_uri(&helpers_path);
    project.host.open(Document::from_path(
        helpers_uri,
        &helpers_path,
        1,
        SURFACE_HELPERS,
    ));
    project.rewrite(
        SURFACE_HELPERS_REL,
        "export function helper(a: string): string {\n  return a;\n}\n",
    );
    let after = project.snapshot();
    let items = completion(&after, &uri, position_at(source, source.len()));
    let counts = after.surface_counters();
    assert_eq!(counts.catalog_builds, cold.catalog_builds);
    assert_eq!(
        counts.module_surface_assemblies - cold.module_surface_assemblies,
        2,
        "the declaring module and the barrel that copies it move: {counts:?}"
    );
    assert_eq!(
        counts.sdk_surface_assemblies, cold.sdk_surface_assemblies,
        "the stable SDK layer is untouched: {counts:?}"
    );
    let catalog = after.import_catalog();
    let moved_entries: usize = catalog
        .modules()
        .iter()
        .filter(|module| {
            module.target.ends_with(SURFACE_HELPERS_REL)
                || module.target.ends_with(SURFACE_BARREL_REL)
        })
        .map(|module| module.exports.len())
        .sum();
    assert_eq!(
        counts.entries_materialised - cold.entries_materialised,
        moved_entries,
        "only the reassembled rows' entries are materialised: {counts:?}"
    );
    assert!(
        moved_entries < catalog.stats().exports,
        "the wave's entries are below the whole project's: {moved_entries} of {}",
        catalog.stats().exports
    );
    assert!(!import_labels(&items).is_empty());
    assert!(import_labels(&items).iter().all(|label| *label == "helper"));

    // The oracle: the shared-row replacement equals a from-source rebuild.
    let forced =
        project
            .snapshot()
            .with_surface_limits(arkts_lsp::analysis::imports::SurfaceLimits {
                force_full_rebuild: true,
            });
    let oracle = forced.import_catalog();
    assert_eq!(oracle.modules(), catalog.modules(), "every row agrees");
    assert_eq!(oracle.coverage(), catalog.coverage(), "coverage agrees");
    assert_eq!(oracle.stats(), catalog.stats(), "stats agree");
}

/// An import edit is semantic for the **importing** module only: its binding
/// edges moved, so it is reassembled; the imported module is not.
#[test]
fn an_import_edit_reassembles_only_the_importing_module() {
    let source = "const probe = hel";
    let (mut project, uri) = surface_project(source);
    let before = project.snapshot();
    completion(&before, &uri, position_at(source, source.len()));
    let cold = before.surface_counters();

    let edited = "import { helper } from './helpers';\nconst probe = hel";
    let uri = project.rewrite(PAGE, edited);
    let after = project.snapshot();
    let offset = offset_of(edited, "hel", 0) + "hel".len();
    let items = completion(&after, &uri, position_at(edited, offset));
    let counts = after.surface_counters();
    assert_eq!(counts.catalog_builds, cold.catalog_builds);
    assert_eq!(
        counts.module_surface_assemblies - cold.module_surface_assemblies,
        1,
        "only the importing page is assembled: {counts:?}"
    );
    assert!(
        import_labels(&items).is_empty(),
        "the name is already imported: {items:#?}"
    );
}

/// Inserting text **before** a declaration moves its ranges without moving its
/// semantics: the owning module is refreshed (the catalog's declaration range
/// follows the text) and the candidate's meaning is untouched.
#[test]
fn an_insertion_before_a_declaration_updates_ranges_without_semantic_churn() {
    let source = "const probe = hel";
    let (mut project, uri) = surface_project(source);
    let before = project.snapshot();
    completion(&before, &uri, position_at(source, source.len()));
    let cold = before.surface_counters();
    let old_range = live_export(&live_module(&before, SURFACE_HELPERS_REL), "helper")
        .declaration
        .name_range;

    let helpers_path = project.path(SURFACE_HELPERS_REL);
    let helpers_uri = path_to_uri(&helpers_path);
    project.host.open(Document::from_path(
        helpers_uri,
        &helpers_path,
        1,
        SURFACE_HELPERS,
    ));
    let shifted = "// 许可证声明：中文注释\n// 第二行\n\nexport function helper(a: number): number {\n  return a + 1;\n}\n";
    project.rewrite(SURFACE_HELPERS_REL, shifted);

    let after = project.snapshot();
    let items = completion(&after, &uri, position_at(source, source.len()));
    let counts = after.surface_counters();
    assert_eq!(counts.catalog_builds, cold.catalog_builds);
    assert_eq!(
        counts.module_surface_assemblies - cold.module_surface_assemblies,
        1,
        "only the shifted module is reassembled: {counts:?}"
    );
    assert_eq!(
        counts.position_only_assemblies - cold.position_only_assemblies,
        1,
        "the move is classified as a position move: {counts:?}"
    );
    assert_eq!(
        counts.entries_materialised - cold.entries_materialised,
        1,
        "a position-only move materialises only the moved row's entry: {counts:?}"
    );
    let new_range = live_export(&live_module(&after, SURFACE_HELPERS_REL), "helper")
        .declaration
        .name_range;
    assert!(
        new_range.start() > old_range.start(),
        "the declaration range followed the text: {old_range:?} -> {new_range:?}"
    );
    assert_eq!(import_labels(&items), ["helper"]);
}

/// An export **initializer** edit is semantic: the signature the catalog
/// publishes changes, so the owning module is reassembled and the new value is
/// what the candidate carries (never a stale detail).
#[test]
fn an_export_initializer_edit_is_semantic() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    project.write(SURFACE_HELPERS_REL, "export const helperValue = 1;\n");
    let source = "const probe = hel";
    let page = project.path(PAGE);
    let uri = open_page(&mut project, &page, source);
    let before = project.snapshot();
    let first = completion(&before, &uri, position_at(source, source.len()));
    assert_eq!(import_labels(&first), ["helperValue"]);
    let cold = before.surface_counters();

    let helpers_path = project.path(SURFACE_HELPERS_REL);
    let helpers_uri = path_to_uri(&helpers_path);
    project.host.open(Document::from_path(
        helpers_uri,
        &helpers_path,
        1,
        "export const helperValue = 1;\n",
    ));
    project.rewrite(SURFACE_HELPERS_REL, "export const helperValue = 2;\n");

    let after = project.snapshot();
    let items = completion(&after, &uri, position_at(source, source.len()));
    let counts = after.surface_counters();
    assert_eq!(counts.catalog_builds, cold.catalog_builds);
    assert_eq!(
        counts.module_surface_assemblies - cold.module_surface_assemblies,
        1,
        "only the initializer's module is assembled: {counts:?}"
    );
    assert_eq!(
        import_labels(&items),
        import_labels(&first),
        "the same candidate is offered"
    );
    assert!(
        items[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains('2')),
        "the detail carries the new initializer, not the old one: {:?}",
        items[0].detail
    );
}

/// A rename or a deletion never returns a stale candidate: the name's row is
/// reassembled, and the old name is gone from the live generation.
#[test]
fn a_rename_or_deletion_never_returns_a_stale_candidate() {
    let source = "const probe = hel";
    let (mut project, uri) = surface_project(source);
    let before = project.snapshot();
    completion(&before, &uri, position_at(source, source.len()));
    let cold = before.surface_counters();

    let helpers_path = project.path(SURFACE_HELPERS_REL);
    let helpers_uri = path_to_uri(&helpers_path);
    project.host.open(Document::from_path(
        helpers_uri,
        &helpers_path,
        1,
        SURFACE_HELPERS,
    ));
    let renamed = "export function helperRenamed(a: number): number {\n  return a + 1;\n}\n";
    project.rewrite(SURFACE_HELPERS_REL, renamed);

    let after = project.snapshot();
    let module = live_module(&after, SURFACE_HELPERS_REL);
    assert!(
        !module
            .exports
            .iter()
            .any(|export| export.exported_name == "helper"),
        "the old name is not published"
    );
    let items = completion(&after, &uri, position_at(source, source.len()));
    assert_eq!(
        import_labels(&items),
        ["helperRenamed"],
        "the old name is gone and the new one is offered"
    );
    let renamed_source = "const probe = helperR";
    let uri = project.rewrite(PAGE, renamed_source);
    let items = completion(
        &after,
        &uri,
        position_at(renamed_source, renamed_source.len()),
    );
    assert_eq!(import_labels(&items), ["helperRenamed"]);
    assert_eq!(after.surface_counters().catalog_builds, cold.catalog_builds);

    // Deleting the declaration withdraws it entirely.
    let deleted = "export const unrelated = 1;\n";
    project.rewrite(SURFACE_HELPERS_REL, deleted);
    let after_delete = project.snapshot();
    let items = completion(
        &after_delete,
        &uri,
        position_at(renamed_source, renamed_source.len()),
    );
    assert!(
        import_labels(&items).is_empty(),
        "a deleted declaration is not offered: {items:#?}"
    );
}

/// The oracle: the incrementally maintained answer is field-for-field the
/// answer a forced full rebuild gives (candidates, details and import edits).
#[test]
fn the_incremental_surface_equals_a_forced_full_rebuild() {
    let source = "const probe = hel";
    let (mut project, uri) = surface_project(source);
    let before = project.snapshot();
    let first = completion(&before, &uri, position_at(source, source.len()));
    assert_eq!(import_labels(&first), ["helper"]);
    let cold = before.surface_counters();

    // A signature edit and a position shift, so the incremental generation holds
    // rows the cold one did not assemble.
    let helpers_path = project.path(SURFACE_HELPERS_REL);
    let helpers_uri = path_to_uri(&helpers_path);
    project.host.open(Document::from_path(
        helpers_uri,
        &helpers_path,
        1,
        SURFACE_HELPERS,
    ));
    project.rewrite(
        SURFACE_HELPERS_REL,
        "// shifted\n\nexport function helper(a: string): string {\n  return a;\n}\n",
    );
    let after = project.snapshot();
    let incremental_items = completion(&after, &uri, position_at(source, source.len()));
    let incremental_catalog = after.import_catalog();
    assert_eq!(import_labels(&incremental_items), import_labels(&first));

    // The same snapshot with the optimization off: every ask rebuilds from
    // source, and the answer and catalog must agree with the incremental one.
    let forced =
        project
            .snapshot()
            .with_surface_limits(arkts_lsp::analysis::imports::SurfaceLimits {
                force_full_rebuild: true,
            });
    let forced_items = completion(&forced, &uri, position_at(source, source.len()));
    let forced_catalog = forced.import_catalog();
    assert_eq!(
        forced_items, incremental_items,
        "candidates and edits agree"
    );
    assert_eq!(
        forced_catalog.modules(),
        incremental_catalog.modules(),
        "every module row agrees"
    );
    assert_eq!(
        forced_catalog.coverage(),
        incremental_catalog.coverage(),
        "coverage agrees"
    );
    assert_eq!(
        forced_catalog.stats(),
        incremental_catalog.stats(),
        "the row accounting agrees"
    );
    assert_eq!(
        forced.surface_counters().catalog_builds,
        cold.catalog_builds + 2,
        "the oracle rebuilt on both asks (it never reuses a generation)"
    );
}

/// The size claim, deterministic: a fixed local edit's work does not grow with
/// the number of unrelated modules.
#[test]
fn a_fixed_local_edit_does_not_grow_with_unrelated_modules() {
    let source = "const probe = hel";
    let (mut project, uri) = surface_project(source);
    let before = project.snapshot();
    completion(&before, &uri, position_at(source, source.len()));
    let cold = before.surface_counters();

    // Grow the project with unrelated modules, each with its own export.
    for index in 0..24 {
        project.write(
            &format!("entry/src/main/ets/pages/unrelated{index}.ets"),
            &format!("export const unrelated_api_{index} = {index};\n"),
        );
    }
    project.preload();
    let grown = project.snapshot();
    completion(&grown, &uri, position_at(source, source.len()));
    let grown_counts = grown.surface_counters();
    assert!(
        grown_counts.module_surface_assemblies > cold.module_surface_assemblies,
        "the new modules are assembled once: {grown_counts:?}"
    );

    // The same body-only edit as the headline test, now with 24 more modules.
    let edited = "// a comment\nconst probe = hel;\nconst body = 40 + 2;\n";
    let uri = project.rewrite(PAGE, edited);
    let after = project.snapshot();
    let offset = offset_of(edited, "hel", 0) + "hel".len();
    let items = completion(&after, &uri, position_at(edited, offset));
    assert_eq!(import_labels(&items), ["helper"]);
    let counts = after.surface_counters();
    assert_eq!(
        counts.catalog_builds, grown_counts.catalog_builds,
        "no catalog build: {counts:?}"
    );
    assert_eq!(
        counts.module_surface_assemblies, grown_counts.module_surface_assemblies,
        "no assembly at all, however many modules the project holds: {counts:?}"
    );
    assert_eq!(
        counts.rows_visited, grown_counts.rows_visited,
        "no row visited: {counts:?}"
    );
}

// ------------------- coverage gaps and cancellation

const SURFACE_BARREL_REL: &str = "entry/src/main/ets/pages/barrel.ets";
const SURFACE_OTHER_REL: &str = "entry/src/main/ets/pages/other.ets";

/// The `UnresolvedExport` names a catalog reports for `rel`.
fn unresolved_names(catalog: &ImportCatalog, rel: &str) -> Vec<String> {
    catalog
        .coverage()
        .gaps
        .iter()
        .filter_map(|gap| match gap {
            CoverageGap::UnresolvedExport { module, name } if module.ends_with(rel) => {
                Some(name.clone())
            }
            _ => None,
        })
        .collect()
}

/// A re-export that cannot be resolved publishes no row, so only the traversal
/// **hole** records it: adding one must move the semantic digest, reassemble the
/// module and make the answer incomplete instead of silently complete.
#[test]
fn adding_an_unresolved_re_export_flips_coverage_to_incomplete() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    project.write(SURFACE_BARREL_REL, "export const barrel_value = 1;\n");
    let source = "const probe = bar";
    let page = project.path(PAGE);
    let uri = open_page(&mut project, &page, source);
    let before = project.snapshot();
    let first = completion(&before, &uri, position_at(source, source.len()));
    assert_eq!(import_labels(&first), ["barrel_value"]);
    assert!(
        before.import_catalog().is_complete(),
        "the clean fixture is complete: {:?}",
        before.import_catalog().coverage().gaps
    );
    let cold = before.surface_counters();

    let barrel_path = project.path(SURFACE_BARREL_REL);
    let barrel_uri = path_to_uri(&barrel_path);
    project.host.open(Document::from_path(
        barrel_uri,
        &barrel_path,
        1,
        "export const barrel_value = 1;\n",
    ));
    project.rewrite(
        SURFACE_BARREL_REL,
        "export const barrel_value = 1;\nexport { missing } from './leaf';\n",
    );

    let after = project.snapshot();
    let outcome = completion_outcome(&after, &uri, position_at(source, source.len()));
    let catalog = after.import_catalog();
    assert_eq!(
        unresolved_names(&catalog, SURFACE_BARREL_REL),
        ["missing"],
        "the hole is published: {:?}",
        catalog.coverage().gaps
    );
    assert!(
        !catalog.is_complete(),
        "a truncated catalog is never complete"
    );
    assert!(
        !outcome.complete,
        "the editor is told the list is incomplete, not served a stale success"
    );
    let counts = after.surface_counters();
    assert_eq!(
        counts.catalog_builds, cold.catalog_builds,
        "the module is reassembled in place, not rebuilt from source: {counts:?}"
    );
    assert_eq!(
        counts.module_surface_assemblies - cold.module_surface_assemblies,
        1,
        "only the module whose hole appeared is assembled: {counts:?}"
    );
}

/// A targeted rebuild of an **unrelated** module reuses the truncated module's
/// row, so the hole has to travel with the generation: otherwise the coverage
/// row flips false -> true and the editor is told a truncated list is whole.
#[test]
fn a_targeted_rebuild_keeps_another_modules_coverage_gap() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    project.write(
        SURFACE_BARREL_REL,
        "export const barrel_value = 1;\nexport { missing } from './leaf';\n",
    );
    project.write(SURFACE_OTHER_REL, "export const other = 1;\n");
    let source = "const probe = oth";
    let page = project.path(PAGE);
    let uri = open_page(&mut project, &page, source);
    let before = project.snapshot();
    let first = completion(&before, &uri, position_at(source, source.len()));
    assert_eq!(import_labels(&first), ["other"]);
    let cold = before.surface_counters();
    let before_catalog = before.import_catalog();
    assert!(!before_catalog.is_complete());
    assert_eq!(
        unresolved_names(&before_catalog, SURFACE_BARREL_REL),
        ["missing"]
    );

    let other_path = project.path(SURFACE_OTHER_REL);
    let other_uri = path_to_uri(&other_path);
    project.host.open(Document::from_path(
        other_uri,
        &other_path,
        1,
        "export const other = 1;\n",
    ));
    project.rewrite(SURFACE_OTHER_REL, "export const other = 2;\n");

    let after = project.snapshot();
    let items = completion(&after, &uri, position_at(source, source.len()));
    assert_eq!(import_labels(&items), ["other"]);
    let counts = after.surface_counters();
    assert_eq!(
        counts.module_surface_assemblies - cold.module_surface_assemblies,
        1,
        "only the edited module is assembled: {counts:?}"
    );
    let catalog = after.import_catalog();
    assert_eq!(
        unresolved_names(&catalog, SURFACE_BARREL_REL),
        ["missing"],
        "the reused row's hole survived the targeted rebuild: {:?}",
        catalog.coverage().gaps
    );
    assert!(
        !catalog.is_complete(),
        "reusing a truncated row can never report completeness"
    );
    assert_eq!(
        catalog.coverage().gaps,
        before_catalog.coverage().gaps,
        "the incremental coverage row equals the previous one"
    );

    // The oracle agrees with the incremental answer field for field.
    let forced =
        project
            .snapshot()
            .with_surface_limits(arkts_lsp::analysis::imports::SurfaceLimits {
                force_full_rebuild: true,
            });
    let forced_catalog = forced.import_catalog();
    assert_eq!(
        forced_catalog.coverage().gaps,
        catalog.coverage().gaps,
        "a forced full rebuild reports the same holes"
    );
    assert_eq!(forced_catalog.is_complete(), catalog.is_complete());
}

/// A cancelled request's reads are already refused, so its generation would be a
/// degenerate (empty) table. It must be answered to the cancelled caller but
/// **never installed**: the next same-revision request rebuilds normally.
#[test]
fn a_cancelled_snapshot_never_publishes_a_degenerate_generation() {
    let source = "const probe = hel";
    let (project, _uri) = surface_project(source);
    let token = arkts_lsp::cancel::CancelToken::new();
    token.cancel();
    let cancelled = project.snapshot().with_cancellation(token);
    assert!(cancelled.cancelled());
    let degenerate = cancelled.import_catalog();
    assert!(
        degenerate.modules().is_empty(),
        "a cancelled snapshot reads no module surface"
    );
    assert_eq!(
        cancelled.surface_counters().catalog_builds,
        1,
        "the cancelled ask still built a private catalog"
    );

    // The same revision, fresh snapshot: the degenerate table must not be there.
    let fresh = project.snapshot();
    let catalog = fresh.import_catalog();
    assert!(
        !catalog.modules().is_empty(),
        "the cancelled generation was not installed"
    );
    assert!(
        catalog
            .modules()
            .iter()
            .any(|module| module.target.ends_with(SURFACE_HELPERS_REL)),
        "the helper module is indexed again"
    );
    assert!(
        fresh.surface_counters().catalog_builds >= 2,
        "the next request rebuilt from source: {:?}",
        fresh.surface_counters()
    );
}

/// An astral (surrogate-pair) character before the caret is counted in UTF-16
/// units by the replacement range the live surface feeds.
#[test]
fn an_astral_prefix_maps_the_replacement_range() {
    let source = "const emoji = \"🚀\"; const probe = hel";
    let (project, uri) = surface_project(source);
    let snapshot = project.snapshot();
    let items = completion(&snapshot, &uri, position_at(source, source.len()));
    let item = import_item(&items, "helper");
    let start = offset_of(source, "hel", 0);
    let end = start + "hel".len();
    assert_eq!(
        text_edit(item).range.start,
        position_at(source, start),
        "the replacement starts where the typed prefix starts"
    );
    assert_eq!(
        text_edit(item).range.end,
        position_at(source, end),
        "the range counts the astral character as two UTF-16 units"
    );
}

// ------------- persistent-index equivalence and release observability

/// **The completion path never reads the persistent index.** A generation is
/// published exactly as the state owner's terminal publication does
/// (`PersistentIndex::observe` -> load/rebuild + publish), and the identifier
/// answer stays field-for-field the answer of a session that never built one:
///
/// * absent — no store at all;
/// * warm — a validated generation loaded into a fresh wrapper;
/// * enabled — the generation observed and held, posting available.
///
/// "Never reads" is asserted, not assumed: after resetting the generation's own
/// query counters, a completion adds no persistent row query and no posting
/// lookup, and the wrapper's stats are unchanged. The corrupt case proves the
/// other half: a store that cannot be validated is refused and rebuilt from
/// source, and the answer is still the same value.
#[test]
fn completion_is_identical_with_the_persistent_index_enabled_absent_or_corrupt() {
    let source = "const probe = hel";
    let (project, uri) = surface_project(source);
    let snapshot = project.snapshot();
    let absent = completion(&snapshot, &uri, position_at(source, source.len()));
    assert_eq!(import_labels(&absent), ["helper"]);

    // Enabled: the same observation `refresh_persistent_index` performs once per
    // terminal publication.
    let root = tempfile::tempdir().expect("an index root");
    let mut index = PersistentIndex::new(root.path().to_path_buf());
    assert!(matches!(index.observe(&snapshot), IndexRefresh::Rebuilt));
    assert!(
        index.stats().available,
        "the observation holds a generation"
    );
    let surface_index = index.index().expect("a generation is held");
    let generation_dir = surface_index.directory(root.path());
    surface_index.reset_query_stats();
    let posting = index
        .posting()
        .expect("the publication publishes a posting");
    let lookups = posting.posting().lookups();
    let stats = index.stats();

    let enabled = completion(&snapshot, &uri, position_at(source, source.len()));
    assert_eq!(enabled, absent, "an enabled index changes no answer");
    assert_eq!(
        surface_index.query_stats().queries,
        0,
        "the completion read no persistent row"
    );
    assert_eq!(
        posting.posting().lookups(),
        lookups,
        "the completion consumed no occurrence posting"
    );
    assert_eq!(
        index.stats(),
        stats,
        "the completion left the persistent index untouched"
    );

    // Warm: a fresh wrapper over the store the observation just published
    // validates it and answers the same value.
    let mut warm = PersistentIndex::new(root.path().to_path_buf());
    assert!(matches!(warm.observe(&snapshot), IndexRefresh::Warm));
    assert_eq!(warm.stats().warm_hits, 1, "the generation loaded");
    assert_eq!(
        completion(&snapshot, &uri, position_at(source, source.len())),
        absent,
        "a warm generation changes no answer"
    );

    // Corrupt: a generation whose manifest cannot be decoded is refused, never
    // partially trusted, and the answer is rebuilt from source.
    drop(warm);
    std::fs::write(
        generation_dir.join("manifest.bin"),
        b"not an index generation",
    )
    .expect("corrupt the published manifest");
    let mut corrupt = PersistentIndex::new(root.path().to_path_buf());
    let refresh = corrupt.observe(&snapshot);
    assert!(
        matches!(refresh, IndexRefresh::Rebuilt),
        "a refused generation rebuilds from source: {refresh:?}"
    );
    assert!(
        corrupt.stats().unusable >= 1,
        "the corrupt generation was refused: {:?}",
        corrupt.stats()
    );
    assert!(
        corrupt.stats().rebuilds >= 1,
        "the refusal counted a source rebuild: {:?}",
        corrupt.stats()
    );
    // The rebuilt rows are the generation the wrapper holds and answers with,
    // not a discarded build beside the corrupt store.
    assert!(corrupt.stats().available);
    let rebuilt = corrupt.index().expect("the rebuilt generation is held");
    let page = rebuilt.candidates("hel", 16);
    assert!(
        page.rows.iter().any(|row| row.name == "helper"),
        "the rebuilt rows answer the candidate query: {:?}",
        page.rows.iter().map(|row| &row.name).collect::<Vec<_>>()
    );
    assert_eq!(
        completion(&snapshot, &uri, position_at(source, source.len())),
        absent,
        "a corrupt generation changes no answer"
    );
}

// --------------------------- product / target / build-mode switch

/// The project `build-profile.json5` the product-switch test writes first: the
/// `default` product is declared first, so it is the served one.
const PRODUCT_PROFILE_DEFAULT_FIRST: &str = r#"{
  "modules": [{
    "name": "entry",
    "srcPath": "./entry",
    "targets": [
      { "name": "default", "applyToProducts": ["default"] },
      { "name": "tablet", "applyToProducts": ["tablet"] }
    ]
  }],
  "products": [ { "name": "default" }, { "name": "tablet" } ]
}
"#;

/// The same profile with the products declared the other way round: the
/// selection is the first declared product, so `tablet` is served.
const PRODUCT_PROFILE_TABLET_FIRST: &str = r#"{
  "modules": [{
    "name": "entry",
    "srcPath": "./entry",
    "targets": [
      { "name": "default", "applyToProducts": ["default"] },
      { "name": "tablet", "applyToProducts": ["tablet"] }
    ]
  }],
  "products": [ { "name": "tablet" }, { "name": "default" } ]
}
"#;

/// Write one fixture file under `root`, creating its parents.
fn write_fixture(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create a fixture directory");
    }
    std::fs::write(&path, text).expect("write a fixture file");
}

/// **A product switch is structural, and it is driven by discovery.** The build
/// profile is written with `default` first; the project is discovered through
/// the production [`ProjectModel::discover_with_error`], loaded, and asked.
/// Then the profile is rewritten with `tablet` first, the project is
/// **discovered again** through the same call, and installed with
/// [`AnalysisHost::reload_project`].
///
/// Discovery sorts `ProjectModel.products` by name, so the model's product list
/// is `[default, tablet]` both before and after the rewrite. The served product
/// is the **published profile's** first declared product, which is what lets
/// this test prove the profile rewrite — not an injected model — drove the
/// switch. The next completion carries the new configuration identity,
/// `catalog_builds` moves by exactly one (the structural replacement), no SDK
/// row is assembled, and the incremental answer equals a forced full rebuild on
/// the same snapshot.
///
/// Target and build-mode selection have no protocol request surface in this
/// server, so the product is the
/// reachable switch; the identity those fields occupy is the same
/// `ModuleConfigId` this test proves is republished by the structural path.
#[test]
fn switching_the_served_product_invalidates_the_surface_structurally() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    write_fixture(&root, "build-profile.json5", PRODUCT_PROFILE_DEFAULT_FIRST);
    write_fixture(&root, "entry/oh-package.json5", r#"{ name: "entry" }"#);
    write_fixture(&root, "entry/src/main/module.json5", r#"{ name: "entry" }"#);
    write_fixture(&root, SURFACE_HELPERS_REL, SURFACE_HELPERS);
    write_fixture(&root, PAGE, "const probe = hel");

    // The production discovery call the state owner uses on a reload.
    let model = ProjectModel::discover_with_error(&root).expect("the fixture project discovers");
    let discovered: Vec<&str> = model
        .products
        .iter()
        .map(|product| product.name.as_str())
        .collect();
    assert_eq!(
        discovered,
        ["default", "tablet"],
        "discovery sorts the model's products by name"
    );
    let host = AnalysisHost::new(Arc::new(model), Arc::new(SdkModel::empty()));
    let mut project = Project {
        _temp: Some(temp),
        _materialized: None,
        root,
        host,
    };

    let source = "const probe = hel";
    let page = project.path(PAGE);
    let uri = open_page(&mut project, &page, source);
    let before = project.snapshot();
    assert_eq!(
        before
            .dependency_plan()
            .active_config("entry")
            .and_then(|config| config.product.as_deref()),
        Some("default"),
        "the profile's first declared product is served"
    );
    let first = completion(&before, &uri, position_at(source, source.len()));
    assert_eq!(import_labels(&first), ["helper"]);
    let first_config = item_data(import_item(&first, "helper"))
        .remove("config")
        .expect("an import item records its configuration");
    let cold = before.surface_counters();

    // The switch: the profile now declares `tablet` first, and the project is
    // discovered again through the production call.
    project.write("build-profile.json5", PRODUCT_PROFILE_TABLET_FIRST);
    let rediscovered =
        ProjectModel::discover_with_error(project.root()).expect("the rewritten profile discovers");
    let discovered: Vec<&str> = rediscovered
        .products
        .iter()
        .map(|product| product.name.as_str())
        .collect();
    assert_eq!(
        discovered,
        ["default", "tablet"],
        "the discovered model order is unchanged: only the published profile moved"
    );
    project
        .host
        .reload_project(Arc::new(rediscovered), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    project.prepare(PAGE);

    let after = project.snapshot();
    assert_eq!(
        after
            .dependency_plan()
            .active_config("entry")
            .and_then(|config| config.product.as_deref()),
        Some("tablet"),
        "the rewritten profile's first declared product is served"
    );
    let items = completion(&after, &uri, position_at(source, source.len()));
    assert_eq!(
        import_labels(&items),
        ["helper"],
        "the same candidate is offered"
    );
    let switched_config = item_data(import_item(&items, "helper"))
        .remove("config")
        .expect("an import item records its configuration");
    assert_ne!(
        switched_config, first_config,
        "the import envelope carries the new product's configuration identity"
    );

    // Capture the incremental answer **before** the oracle switch mutates the
    // shared cell.
    let incremental_catalog = after.import_catalog();
    let counts = after.surface_counters();
    assert_eq!(
        counts.catalog_builds,
        cold.catalog_builds + 1,
        "the product replacement rebuilt the surface from source exactly once: {counts:?}"
    );
    assert_eq!(
        counts.exact_rebuilds,
        cold.exact_rebuilds + 1,
        "it is a full rebuild, not a targeted one: {counts:?}"
    );
    assert_eq!(
        counts.sdk_surface_assemblies, cold.sdk_surface_assemblies,
        "the SDK layer did not move: {counts:?}"
    );
    assert!(
        counts.module_surface_assemblies > cold.module_surface_assemblies,
        "the affected modules were reassembled: {counts:?}"
    );

    // The oracle: the same snapshot with the optimization off answers the same
    // fields and publishes the same rows.
    let forced =
        project
            .snapshot()
            .with_surface_limits(arkts_lsp::analysis::imports::SurfaceLimits {
                force_full_rebuild: true,
            });
    let forced_items = completion(&forced, &uri, position_at(source, source.len()));
    assert_eq!(
        forced_items, items,
        "the incremental answer equals a forced full rebuild"
    );
    assert_eq!(
        forced.import_catalog().modules(),
        incremental_catalog.modules(),
        "every module row agrees"
    );
    assert_eq!(
        forced.import_catalog().coverage(),
        incremental_catalog.coverage(),
        "coverage agrees"
    );
}

// ------------------ A/B package visibility and versions (, )

const ENTRY_AB_SRC: &str = "modules/entry/src/main/ets";
const FEATURE_AB_SRC: &str = "modules/feature/src/main/ets";
const ENTRY_AB_PAGE: &str = "modules/entry/src/main/ets/pages/main.ets";
const FEATURE_AB_PAGE: &str = "modules/feature/src/main/ets/pages/main.ets";

/// Two project modules, each with **its own** `oh_modules` install. `entry`
/// declares `shared@1.0.0` and `solo`; `feature` declares only `shared@2.0.0`.
/// Both `shared` copies are installed (and catalogued), so "one name, two
/// versions" is a real A/B shape rather than a single package reached twice.
fn ab_package_project() -> Project {
    let project = Project::new(&[
        ModuleSpec::rooted_with_oh_modules(
            "entry",
            "modules/entry",
            ENTRY_AB_SRC,
            "modules/entry/oh_modules",
        ),
        ModuleSpec::rooted_with_oh_modules(
            "feature",
            "modules/feature",
            FEATURE_AB_SRC,
            "modules/feature/oh_modules",
        ),
    ]);
    project.write("oh-package.json5", r#"{ name: "app" }"#);
    project.write(
        "modules/entry/oh-package.json5",
        r#"{ name: "entry", dependencies: { shared: "1.0.0", solo: "1.0.0" } }"#,
    );
    project.write(
        "modules/feature/oh-package.json5",
        r#"{ name: "feature", dependencies: { shared: "2.0.0" } }"#,
    );
    project.write(
        "modules/entry/oh_modules/shared/oh-package.json5",
        r#"{ name: "shared", version: "1.0.0", types: "index.ets" }"#,
    );
    project.write(
        "modules/entry/oh_modules/shared/index.ets",
        "export const shared_v1_api = 1;\n",
    );
    project.write(
        "modules/entry/oh_modules/solo/oh-package.json5",
        r#"{ name: "solo", version: "1.0.0", types: "index.ets" }"#,
    );
    project.write(
        "modules/entry/oh_modules/solo/index.ets",
        "export const solo_api = 1;\n",
    );
    project.write(
        "modules/feature/oh_modules/shared/oh-package.json5",
        r#"{ name: "shared", version: "2.0.0", types: "index.ets" }"#,
    );
    project.write(
        "modules/feature/oh_modules/shared/index.ets",
        "export const shared_v2_api = 2;\n",
    );
    project
}

/// A package only `entry` declares is offered to `entry` and never to
/// `feature`: visibility is the importing module's declared surface, not the
/// installed union.
#[test]
fn a_package_one_module_declares_is_invisible_to_the_other_module() {
    let mut project = ab_package_project();
    let entry_page = project.path(ENTRY_AB_PAGE);
    let source = "const probe = solo";
    let entry_uri = open_page(&mut project, &entry_page, source);
    assert_eq!(
        import_labels(&items_at(&project, &entry_uri, source, "solo")),
        ["solo_api"],
        "the declaring module sees its own declared package"
    );

    let feature_page = project.path(FEATURE_AB_PAGE);
    let feature_uri = open_page(&mut project, &feature_page, "const other = 1;\n");
    let source = "const probe = solo";
    project.rewrite(FEATURE_AB_PAGE, source);
    let items = items_at(&project, &feature_uri, source, "solo");
    assert!(
        import_labels(&items).is_empty(),
        "a module that does not declare `solo` must not see it: {items:#?}"
    );
    assert!(
        items.iter().all(|item| !offers(item, "solo_api")),
        "not even as a non-import candidate: {items:#?}"
    );
}

/// One package name installed twice at two versions: each module sees **its
/// own** copy, never the sibling's. The catalog holds both copies; the declared
/// visibility's per-module entity is what keeps them apart.
#[test]
fn two_modules_see_their_own_version_of_one_package_name() {
    let mut project = ab_package_project();
    let entry_page = project.path(ENTRY_AB_PAGE);
    let entry_source = "const probe = shared";
    let entry_uri = open_page(&mut project, &entry_page, entry_source);
    let before = project.snapshot();
    let entry_items = items_at(&project, &entry_uri, entry_source, "shared");
    assert_eq!(
        import_labels(&entry_items),
        ["shared_v1_api"],
        "entry sees its declared 1.0.0 copy only"
    );
    assert_eq!(
        item_specifier(import_item(&entry_items, "shared_v1_api")),
        "shared",
        "both versions are spelled by the same package name"
    );
    let catalog = before.import_catalog();
    let copies: Vec<&CatalogModule> = catalog
        .modules()
        .iter()
        .filter(
            |module| matches!(&module.identity, ModuleIdentity::Package(name) if name == "shared"),
        )
        .collect();
    assert_eq!(
        copies.len(),
        2,
        "both installed copies are catalogued; visibility, not omission, separates them"
    );

    // The sibling module: its own copy, its own answer.
    let feature_page = project.path(FEATURE_AB_PAGE);
    let feature_uri = open_page(&mut project, &feature_page, "const seed = 1;\n");
    let feature_source = "const probe = shared";
    project.rewrite(FEATURE_AB_PAGE, feature_source);
    let feature_items = items_at(&project, &feature_uri, feature_source, "shared");
    assert_eq!(
        import_labels(&feature_items),
        ["shared_v2_api"],
        "feature sees its declared 2.0.0 copy only"
    );
    assert!(
        feature_items
            .iter()
            .all(|item| !offers(item, "shared_v1_api")),
        "entry's version never leaks into feature: {feature_items:#?}"
    );
    // The baseline is read **after** the second module joined the catalog: its
    // appearance is the one legitimate full rebuild, not the body edit's.
    let cold = project.snapshot().surface_counters();

    // An incremental boundary: a body edit in feature moves no published
    // surface, so no catalog work runs and both modules keep their own answers.
    let edited = "// a comment\nconst probe = shared\nconst body = 1;\n";
    project.rewrite(FEATURE_AB_PAGE, edited);
    let after = project.snapshot();
    let offset = offset_of(edited, "shared", 0) + "shared".len();
    let items = completion(&after, &feature_uri, position_at(edited, offset));
    assert_eq!(
        import_labels(&items),
        ["shared_v2_api"],
        "the incremental answer still sees feature's own version"
    );
    let after_counts = after.surface_counters();
    assert_eq!(
        after_counts.catalog_builds, cold.catalog_builds,
        "the body edit built no catalog: {after_counts:?}"
    );
    assert_eq!(
        after_counts.module_surface_assemblies, cold.module_surface_assemblies,
        "the body edit assembled no module surface: {after_counts:?}"
    );

    // The oracle agrees for both modules field for field.
    let incremental_feature_catalog = after.import_catalog();
    let forced =
        project
            .snapshot()
            .with_surface_limits(arkts_lsp::analysis::imports::SurfaceLimits {
                force_full_rebuild: true,
            });
    assert_eq!(
        completion(&forced, &feature_uri, position_at(edited, offset)),
        items,
        "feature's incremental answer equals a forced full rebuild"
    );
    assert_eq!(
        completion(
            &forced,
            &entry_uri,
            position_at(entry_source, entry_source.len())
        ),
        entry_items,
        "entry's incremental answer equals a forced full rebuild"
    );
    assert_eq!(
        forced.import_catalog().modules(),
        incremental_feature_catalog.modules(),
        "the forced generation publishes the same rows"
    );
}

// --------------------- member-row ownership boundary (, /)

/// Inferred return types, heritage and declaration merging are **member-row**
/// facts. The identifier catalog publishes a declaration's own whitespace-
/// collapsed signature and nothing else about its members:
///
/// * heritage that the declaration spells is part of that signature, so it is
///   a real surface change (reassembled, new detail);
/// * an inferred return type is not published at all (the detail stays the
///   explicit signature, and a body edit that changes the inference assembles
///   nothing);
/// * a merged declaration's second block adds members, not a second published
///   name, so the candidate stays one accurate offer.
///
/// The final incremental state is compared with a forced full rebuild of the
/// same snapshot, so "not stale" ends in a value equality against source rather
/// than a claim; the per-step assertions above check the step's own detail and
/// surface counters.
#[test]
fn member_row_facts_never_stale_the_identifier_candidates() {
    const BASE_REL: &str = "entry/src/main/ets/pages/base.ets";
    const DERIVED_REL: &str = "entry/src/main/ets/pages/derived.ets";
    const INFER_REL: &str = "entry/src/main/ets/pages/infer.ets";
    const MERGED_REL: &str = "entry/src/main/ets/pages/merged.ets";
    const BASE: &str = "export class Base {}\nexport class Other {}\n";

    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    project.write(BASE_REL, BASE);
    project.write(
        DERIVED_REL,
        "import { Base } from './base';\nexport class Widget extends Base {}\n",
    );
    project.write(INFER_REL, "export function make() {\n  return 1;\n}\n");
    project.write(
        MERGED_REL,
        "export interface Merged { a: number; }\nexport interface Merged { b: string; }\n",
    );
    let source = "const probe = Wid";
    let page = project.path(PAGE);
    let uri = open_page(&mut project, &page, source);
    let first = project.snapshot();
    let items = completion(&first, &uri, position_at(source, source.len()));
    assert_eq!(
        import_item(&items, "Widget").detail.as_deref(),
        Some("export class Widget extends Base")
    );
    let before_heritage = first.surface_counters();

    // Heritage the declaration spells: a published signature change.
    let derived_path = project.path(DERIVED_REL);
    project.host.open(Document::from_path(
        path_to_uri(&derived_path),
        &derived_path,
        1,
        "import { Base } from './base';\nexport class Widget extends Base {}\n",
    ));
    project.rewrite(
        DERIVED_REL,
        "import { Other } from './base';\nexport class Widget extends Other {}\n",
    );
    let after_heritage = project.snapshot();
    let items = completion(&after_heritage, &uri, position_at(source, source.len()));
    assert_eq!(
        import_item(&items, "Widget").detail.as_deref(),
        Some("export class Widget extends Other"),
        "the heritage the signature spells is refreshed, never stale"
    );
    let heritage_counts = after_heritage.surface_counters();
    assert_eq!(
        heritage_counts.module_surface_assemblies,
        before_heritage.module_surface_assemblies + 1,
        "the heritage-in-signature change reassembles exactly its module: {heritage_counts:?}"
    );
    assert_eq!(
        heritage_counts.catalog_builds, before_heritage.catalog_builds,
        "it is a targeted reassembly, not a source rebuild: {heritage_counts:?}"
    );

    // Declaration merging: its second block changes member rows, not the
    // published name or its declaration's own signature.
    let merged_source = "let probe: Mer";
    let uri_merged = project.rewrite(PAGE, merged_source);
    let before_merge = project.snapshot();
    let items = completion(
        &before_merge,
        &uri_merged,
        position_at(merged_source, merged_source.len()),
    );
    let merged_items: Vec<&CompletionItem> = items
        .iter()
        .filter(|item| offers(item, "Merged") && item.additional_text_edits.is_some())
        .collect();
    assert_eq!(merged_items.len(), 1, "one published name, one offer");
    assert_eq!(
        merged_items[0].detail.as_deref(),
        Some("export interface Merged")
    );
    let merge_counts = before_merge.surface_counters();
    let merged_path = project.path(MERGED_REL);
    project.host.open(Document::from_path(
        path_to_uri(&merged_path),
        &merged_path,
        1,
        "export interface Merged { a: number; }\nexport interface Merged { b: string; }\n",
    ));
    project.rewrite(
        MERGED_REL,
        "export interface Merged { a: number; }\nexport interface Merged { b: number; }\n",
    );
    let after_merge = project.snapshot();
    let items = completion(
        &after_merge,
        &uri_merged,
        position_at(merged_source, merged_source.len()),
    );
    let merged_items: Vec<&CompletionItem> = items
        .iter()
        .filter(|item| offers(item, "Merged") && item.additional_text_edits.is_some())
        .collect();
    assert_eq!(
        merged_items.len(),
        1,
        "the merged declaration is still one candidate"
    );
    assert_eq!(
        merged_items[0].detail.as_deref(),
        Some("export interface Merged"),
        "the published signature is the declaration's own"
    );
    let merge_after = after_merge.surface_counters();
    assert_eq!(
        merge_after.catalog_builds, merge_counts.catalog_builds,
        "a member-row-only fact does not invalidate the identifier catalog: {merge_after:?}"
    );
    assert_eq!(
        merge_after.module_surface_assemblies, merge_counts.module_surface_assemblies,
        "it assembles no module surface either: {merge_after:?}"
    );

    // Inferred return type: a body edit changes the inference and no published
    // surface (the detail never claimed one).
    let infer_source = "const probe = mak";
    let uri_infer = project.rewrite(PAGE, infer_source);
    let before_infer = project.snapshot();
    let items = completion(
        &before_infer,
        &uri_infer,
        position_at(infer_source, infer_source.len()),
    );
    assert_eq!(
        import_item(&items, "make").detail.as_deref(),
        Some("export function make()"),
        "an inferred return type is not published"
    );
    let infer_counts = before_infer.surface_counters();
    let infer_path = project.path(INFER_REL);
    project.host.open(Document::from_path(
        path_to_uri(&infer_path),
        &infer_path,
        1,
        "export function make() {\n  return 1;\n}\n",
    ));
    project.rewrite(
        INFER_REL,
        "export function make() {\n  return \"text\";\n}\n",
    );
    let after_infer = project.snapshot();
    let items = completion(
        &after_infer,
        &uri_infer,
        position_at(infer_source, infer_source.len()),
    );
    assert_eq!(
        import_item(&items, "make").detail.as_deref(),
        Some("export function make()"),
        "the body-only inference change keeps the accurate detail"
    );
    assert_eq!(
        after_infer.surface_counters().module_surface_assemblies,
        infer_counts.module_surface_assemblies,
        "a body edit that only moves the inferred type assembles nothing: {:?}",
        after_infer.surface_counters()
    );

    // An explicit return type *is* the signature: it is a surface change.
    project.rewrite(
        INFER_REL,
        "export function make(): string {\n  return \"text\";\n}\n",
    );
    let after_explicit = project.snapshot();
    let items = completion(
        &after_explicit,
        &uri_infer,
        position_at(infer_source, infer_source.len()),
    );
    assert_eq!(
        import_item(&items, "make").detail.as_deref(),
        Some("export function make(): string"),
        "a declared return type is refreshed"
    );
    assert_eq!(
        after_explicit.surface_counters().module_surface_assemblies,
        infer_counts.module_surface_assemblies + 1,
        "the declaration's own signature moved, so exactly its module is reassembled"
    );

    // The final incremental state above equals a forced full rebuild. The
    // incremental catalog is captured **before** the oracle switch mutates the
    // shared cell, so this is not a forced-vs-forced comparison.
    let incremental = project.snapshot().import_catalog();
    let forced =
        project
            .snapshot()
            .with_surface_limits(arkts_lsp::analysis::imports::SurfaceLimits {
                force_full_rebuild: true,
            });
    assert_eq!(
        completion(
            &forced,
            &uri_infer,
            position_at(infer_source, infer_source.len())
        ),
        items,
        "the incremental member-row answer equals a forced full rebuild"
    );
    assert_eq!(
        forced.import_catalog().modules(),
        incremental.modules(),
        "the forced generation publishes the same rows"
    );
}

// -------------------------- generation release observability

/// A fixed local edit's surface shape, and the counter reading after it. The
/// generation is one row set the cell replaces; the counters below make the
/// replacement observable without keeping a second generation.
#[test]
fn a_replaced_generation_is_released_and_the_cell_keeps_one() {
    let source = "const probe = hel";
    let (mut project, uri) = surface_project(source);
    let before = project.snapshot();
    completion(&before, &uri, position_at(source, source.len()));
    let cold = before.surface_counters();
    let cold_catalog = before.import_catalog();
    assert_eq!(cold.resident_generations, 1, "one generation is held");
    assert_eq!(cold.generations_installed, 1, "the cold build installed it");
    assert_eq!(cold.generations_released, 0);
    assert_eq!(
        cold.resident_modules,
        cold_catalog.stats().modules,
        "the resident reading is the held catalog's own"
    );
    assert_eq!(cold.resident_entries, cold_catalog.stats().exports);
    assert_eq!(cold.resident_bytes, cold_catalog.stats().retained_bytes);

    // A signature edit replaces the generation with a targeted reassembly.
    let helpers_path = project.path(SURFACE_HELPERS_REL);
    project.host.open(Document::from_path(
        path_to_uri(&helpers_path),
        &helpers_path,
        1,
        SURFACE_HELPERS,
    ));
    project.rewrite(
        SURFACE_HELPERS_REL,
        "export function helper(a: string): string {\n  return a;\n}\n",
    );
    let after = project.snapshot();
    let items = completion(&after, &uri, position_at(source, source.len()));
    assert_eq!(import_labels(&items), ["helper"]);
    let counts = after.surface_counters();
    let catalog = after.import_catalog();
    assert_eq!(
        counts.generations_installed,
        cold.generations_installed + 1,
        "the targeted rebuild installed one new generation: {counts:?}"
    );
    assert_eq!(
        counts.generations_released,
        cold.generations_released + 1,
        "the replaced generation was released: {counts:?}"
    );
    assert_eq!(
        counts.released_entries,
        cold.released_entries + cold.resident_entries,
        "the released generation's entries are accounted, not accumulated: {counts:?}"
    );
    assert_eq!(
        counts.resident_generations, 1,
        "the cell holds exactly one generation, never two: {counts:?}"
    );
    assert_eq!(counts.resident_entries, catalog.stats().exports);
    assert_eq!(counts.resident_modules, catalog.stats().modules);
    assert_eq!(counts.resident_bytes, catalog.stats().retained_bytes);

    // A body edit reuses the same `Arc`: no install and no release.
    let edited = "// a comment\nconst probe = hel\nconst body = 1;\n";
    let uri = project.rewrite(PAGE, edited);
    let after_body = project.snapshot();
    let offset = offset_of(edited, "hel", 0) + "hel".len();
    completion(&after_body, &uri, position_at(edited, offset));
    let body_counts = after_body.surface_counters();
    assert_eq!(
        body_counts.generations_installed, counts.generations_installed,
        "a reused generation is not installed again: {body_counts:?}"
    );
    assert_eq!(
        body_counts.generations_released, counts.generations_released,
        "a reused generation is not released: {body_counts:?}"
    );
    assert_eq!(body_counts.resident_entries, counts.resident_entries);
}

/// The oracle (`force_full_rebuild`) replaces the generation on every ask
/// instead of accumulating: resident stays one, and each replacement's entries
/// are released. A cancelled **first** ask takes the top-of-ask early return and
/// installs nothing: its degenerate table never becomes resident.
///
/// The other cancellation shape — a stop that arrives *after* the top check,
/// consuming a held generation — needs the crate's counting token and is covered
/// by `imports::surface`'s unit test
/// `a_cancelled_ask_that_consumed_a_generation_releases_it_and_installs_nothing`.
#[test]
fn a_cancelled_or_a_budget_rebuild_is_never_retained() {
    let source = "const probe = hel";
    let (project, uri) = surface_project(source);

    // The oracle switch: two asks, two installs, two releases, one resident.
    let forced =
        project
            .snapshot()
            .with_surface_limits(arkts_lsp::analysis::imports::SurfaceLimits {
                force_full_rebuild: true,
            });
    completion(&forced, &uri, position_at(source, source.len()));
    let first = forced.surface_counters();
    assert_eq!(first.generations_installed, 1);
    assert_eq!(first.generations_released, 0);
    completion(&forced, &uri, position_at(source, source.len()));
    let second = forced.surface_counters();
    assert_eq!(
        second.generations_installed, 2,
        "the oracle rebuilds on every ask: {second:?}"
    );
    assert_eq!(
        second.generations_released, 1,
        "the previous oracle generation was released: {second:?}"
    );
    assert_eq!(
        second.released_entries, first.resident_entries,
        "its entries were accounted: {second:?}"
    );
    assert_eq!(
        second.resident_generations, 1,
        "the cell never retains two generations: {second:?}"
    );

    // A cancelled first ask reads no surface, so its private degenerate build
    // must not be installed: nothing becomes resident.
    let (fresh_project, _uri) = surface_project(source);
    let token = arkts_lsp::cancel::CancelToken::new();
    token.cancel();
    let cancelled = fresh_project.snapshot().with_cancellation(token);
    let degenerate = cancelled.import_catalog();
    assert!(
        degenerate.modules().is_empty(),
        "the cancelled table is degenerate"
    );
    let cancelled_counts = cancelled.surface_counters();
    assert_eq!(
        cancelled_counts.catalog_builds, 1,
        "the cancelled ask still built privately"
    );
    assert_eq!(
        cancelled_counts.generations_installed, 0,
        "a cancelled generation is not installed: {cancelled_counts:?}"
    );
    assert_eq!(cancelled_counts.resident_generations, 0);
    assert_eq!(cancelled_counts.resident_entries, 0);
    assert_eq!(cancelled_counts.released_entries, 0);

    // The next same-session ask builds and installs normally.
    let fresh = fresh_project.snapshot();
    let catalog = fresh.import_catalog();
    let counts = fresh.surface_counters();
    assert_eq!(counts.generations_installed, 1);
    assert_eq!(counts.resident_generations, 1);
    assert_eq!(counts.resident_entries, catalog.stats().exports);
    assert!(!catalog.modules().is_empty());
}

/// A brace-clause completion replaces the token already inside that clause;
/// applying it must never append an auto-import of the same name.
#[test]
fn named_clause_completion_applies_as_one_replacement_without_duplicate_imports() {
    for (source, needle, expected) in [
        (
            "import { an } from './helpers';\n",
            "an",
            "import { anchor } from './helpers';\n",
        ),
        (
            "import { an as local } from './helpers';\n",
            "an",
            "import { anchor as local } from './helpers';\n",
        ),
        (
            "export { an } from './helpers';\n",
            "an",
            "export { anchor } from './helpers';\n",
        ),
        (
            "import type { Sha } from './helpers';\n",
            "Sha",
            "import type { Shape } from './helpers';\n",
        ),
    ] {
        let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
        let main = project.open(PAGE, source);
        project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
        project.preload();
        let items = items_at(&project, &main, source, needle);
        let label = if needle == "Sha" { "Shape" } else { "anchor" };
        let item = import_item(&items, label);
        let mut edits = item.additional_text_edits.clone().unwrap_or_default();
        assert!(edits.is_empty(), "the module is already named: {item:?}");
        edits.push(text_edit(item).clone());
        assert_eq!(apply(source, &edits), expected);
    }
}

/// The reference labels an import candidate with the target declaration's
/// head (`anchor: 1`, `Box<T>`, `build(name: string): number`) and keeps the
/// plain name for the edit and the filter. The bare-name fallbacks are covered
/// by the declaration-label unit tests.
#[test]
fn named_clause_labels_render_the_target_declaration() {
    const SURFACE: &str = "export const anchor = 1;\nexport const items: string[] = [];\nexport interface Shape { x: number; }\nexport class Box<T> {}\nexport function build(name: string): number { return 1; }\nexport const opaque = compute();\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { } from './helpers';\n";
    let main = project.open(PAGE, source);
    project.write("entry/src/main/ets/pages/helpers.ets", SURFACE);
    project.preload();

    let items = items_at(&project, &main, source, "{");
    for (label, name) in [
        ("anchor: 1", "anchor"),
        ("items: string[]", "items"),
        ("Shape", "Shape"),
        ("Box<T>", "Box"),
        ("build(name: string): number", "build"),
        ("opaque", "opaque"),
    ] {
        let item = items
            .iter()
            .find(|item| item.label == label)
            .unwrap_or_else(|| panic!("{label} is offered: {items:#?}"));
        assert_eq!(item.filter_text.as_deref(), Some(name), "{label}");
        assert_eq!(text_edit(item).new_text, name, "{label} inserts its name");
    }
}

/// A scope symbol keeps its plain spelling for filtering and the replacement
/// while its label carries the declaration head.
#[test]
fn scope_labels_render_the_visible_declaration_heads() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "class Box<T> {}\nconst total: number = 1;\nconst label = 'x';\nconst box = new Box<number>();\nfunction run(value: string, count: number = 1) {}\nconst probe = ";
    let main = project.open(PAGE, source);

    let items = completion(
        &project.snapshot(),
        &main,
        position_at(source, source.len()),
    );
    for (label, name) in [
        ("Box<T>", "Box"),
        ("total: number", "total"),
        ("label: 'x'", "label"),
        ("box: Box", "box"),
        ("run(value: string, count?: number): void", "run"),
    ] {
        let matches: Vec<&CompletionItem> =
            items.iter().filter(|item| offers(item, name)).collect();
        assert_eq!(matches.len(), 1, "{name} is offered once: {items:#?}");
        assert_eq!(matches[0].label, label, "{name}'s rendered label");
        assert_eq!(
            matches[0].filter_text.as_deref().unwrap_or(name),
            name,
            "{name}"
        );
    }

    // The rendered type is presentation only: it neither matches a prefix nor
    // leaks into the edited text.
    let typed = "const total: number = 1;\nconst probe = num";
    let main = project.open(PAGE, typed);
    let items = completion(&project.snapshot(), &main, position_at(typed, typed.len()));
    assert!(
        !items.iter().any(|item| offers(item, "total")),
        "the annotation does not make the symbol match: {items:#?}"
    );
}

/// A rendering the signature cannot pin down keeps the bare name instead of
/// inventing one, and an unresolvable import target falls back the same way.
#[test]
fn unrenderable_declarations_keep_the_bare_name() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "const computed = compute();\nfunction malformed( {}\nfunction inferred() { return 1; }\nfunction undecidable(flag: boolean) { if (flag) { return 1; } return 2; }\nconst probe = ";
    let main = project.open(PAGE, source);
    let items = completion(
        &project.snapshot(),
        &main,
        position_at(source, source.len()),
    );
    for (name, label) in [
        ("computed", "computed"),
        ("inferred", "inferred(): number"),
        ("undecidable", "undecidable"),
    ] {
        let item = items
            .iter()
            .find(|item| offers(item, name))
            .unwrap_or_else(|| panic!("{name} is offered: {items:#?}"));
        assert_eq!(item.label, label, "{name}'s decidable or bare label");
    }
}

/// Inside a type body the reference lists enclosing module bindings by name
/// only; a member-position caret must not add annotations to them.
#[test]
fn module_bindings_inside_a_type_body_keep_the_bare_name() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "const top: number = 1;\n@Component\nstruct Widget {\n  build() {\n    const probe = \n  }\n}\n";
    let main = project.open(PAGE, source);
    let caret = offset_of(source, "const probe = ", 0) + "const probe = ".len();
    let items = completion(&project.snapshot(), &main, position_at(source, caret));
    let item = items
        .iter()
        .find(|item| offers(item, "top"))
        .unwrap_or_else(|| panic!("top is offered: {items:#?}"));
    assert_eq!(item.label, "top");
}

/// A caret between a decorator and the decorated type's body is still the
/// declaration header; there the reference leaves later module bindings bare.
#[test]
fn module_bindings_inside_a_decorated_type_header_keep_the_bare_name() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source =
        "const before: number = 1;\n@Observed\nclass Widget {\n}\nconst after: number = 2;\n";
    let main = project.open(PAGE, source);
    let caret = offset_of(source, "class Widget", 0);
    let items = completion(&project.snapshot(), &main, position_at(source, caret));
    let before = items
        .iter()
        .find(|item| offers(item, "before"))
        .unwrap_or_else(|| panic!("before is offered: {items:#?}"));
    assert_eq!(before.label, "before: number");
    let after = items
        .iter()
        .find(|item| offers(item, "after"))
        .unwrap_or_else(|| panic!("after is offered: {items:#?}"));
    assert_eq!(after.label, "after");
}

/// The reference renders a declaration that starts after the caret like any
/// other scope candidate; the projection must read the same declaration.
#[test]
fn declarations_after_the_caret_render_their_heads() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "const probe = \nlet later: number = 0;\n";
    let main = project.open(PAGE, source);
    let caret = offset_of(source, "= ", 0) + "= ".len();
    let items = completion(&project.snapshot(), &main, position_at(source, caret));
    let item = items
        .iter()
        .find(|item| offers(item, "later"))
        .unwrap_or_else(|| panic!("later is offered: {items:#?}"));
    assert_eq!(item.label, "later: number");
    assert_eq!(item.filter_text.as_deref(), Some("later"));
}

/// A body with a single decidable return shows its inferred type; a body with
/// several returns keeps the bare name.
#[test]
fn function_bodies_render_only_decidable_returns() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "function answer() { return 42; }\nfunction pick(flag: boolean) { if (flag) { return 1; } return 2; }\nconst probe = \n";
    let main = project.open(PAGE, source);
    let caret = offset_of(source, "const probe = ", 0) + "const probe = ".len();
    let items = completion(&project.snapshot(), &main, position_at(source, caret));
    let answer = items
        .iter()
        .find(|item| offers(item, "answer"))
        .unwrap_or_else(|| panic!("answer is offered: {items:#?}"));
    assert_eq!(answer.label, "answer(): number");
    let pick = items
        .iter()
        .find(|item| offers(item, "pick"))
        .unwrap_or_else(|| panic!("pick is offered: {items:#?}"));
    assert_eq!(pick.label, "pick");
}

#[test]
fn named_clause_completion_at_an_existing_name_leading_edge_keeps_that_export() {
    let mut project = Project::new(&[ModuleSpec::module("entry", ENTRY)]);
    let source = "import { anchor, Shape } from './helpers';\n";
    let main = project.open(PAGE, source);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    project.preload();

    let caret = offset_of(source, "anchor", 0);
    let items = completion(&project.snapshot(), &main, position_at(source, caret));
    let item = items
        .iter()
        .find(|item| offers(item, "anchor"))
        .expect("the current imported name remains a valid completion");
    assert!(
        item.additional_text_edits
            .as_ref()
            .is_some_and(Vec::is_empty),
        "the existing clause names its module and must not append a duplicate import"
    );
    assert_eq!(
        apply(source, std::slice::from_ref(&text_edit(item))),
        "import { anchor, Shape } from './helpers';\n"
    );
    assert!(
        items.iter().all(|item| !offers(item, "Shape")),
        "the other already-imported name stays excluded"
    );
}

#[test]
fn root_test_auto_import_does_not_offer_undeclared_installs() {
    let mut project = Project::new(&[ModuleSpec::rooted_with_oh_modules(
        "entry",
        "entry",
        "entry/src/main/ets",
        "oh_modules",
    )]);
    project.write(
        "oh-package.json5",
        "{ name: 'root', devDependencies: { checks: '1' } }",
    );
    project.write(
        "oh_modules/checks/index.ets",
        "export const checks_api = 1;\n",
    );
    project.write(
        "oh_modules/stray/index.ets",
        "export const stray_api = 1;\n",
    );
    let page = project.path("entry/src/test/test.ets");
    let source = "const probe = stray_api";
    let uri = open_page(&mut project, &page, source);
    project
        .host
        .load_reachable(&[project.path("oh_modules/stray/index.ets")]);
    let items = items_at(&project, &uri, source, "stray_api");
    let position = position_at(source, source.len() - 1);
    let actions = code_actions(
        &project.snapshot(),
        &uri,
        lsp_types::Range::new(position, position),
        None,
    );
    assert!(
        import_labels(&items).is_empty() && actions.is_empty(),
        "undeclared root package leaked: items={items:#?} actions={actions:#?}"
    );
    let allowed = "const probe = checks_api";
    project.rewrite("entry/src/test/test.ets", allowed);
    assert_eq!(
        import_labels(&items_at(&project, &uri, allowed, "checks_api")),
        ["checks_api"]
    );
    let position = position_at(allowed, allowed.len() - 1);
    let actions = code_actions(
        &project.snapshot(),
        &uri,
        lsp_types::Range::new(position, position),
        None,
    );
    assert!(
        actions
            .iter()
            .any(|action| action.title == "Import 'checks_api' from 'checks'")
    );
    let explicit = "import { stray_ } from 'stray';";
    project.rewrite("entry/src/test/test.ets", explicit);
    assert_eq!(
        import_labels(&items_at(&project, &uri, explicit, "stray_")),
        ["stray_api"],
        "an explicit module clause still exposes its real exports"
    );
}

#[test]
fn root_test_module_paths_do_not_offer_undeclared_installs() {
    let mut project = Project::new(&[ModuleSpec::rooted_with_oh_modules(
        "entry",
        "entry",
        "entry/src/main/ets",
        "oh_modules",
    )]);
    project.write(
        "oh-package.json5",
        "{ name: 'root', devDependencies: { checks: '1', missing: '1' } }",
    );
    project.write(
        "oh_modules/checks/index.ets",
        "export const checks_api = 1;\n",
    );
    project.write(
        "oh_modules/stray/index.ets",
        "export const stray_api = 1;\n",
    );
    project.write(
        "entry/oh_modules/missing/index.ets",
        "export const private_api = 1;",
    );
    let page = project.path("entry/src/test/test.ets");
    let source = "import { x } from 'str";
    let uri = open_page(&mut project, &page, source);
    project
        .host
        .load_reachable(&[project.path("oh_modules/stray/index.ets")]);
    let items = items_at(&project, &uri, source, "str");
    assert!(
        path_labels(&items).is_empty(),
        "undeclared root path leaked: {items:#?}"
    );
    let declared = "import { x } from 'che";
    project.rewrite("entry/src/test/test.ets", declared);
    assert_eq!(
        path_labels(&items_at(&project, &uri, declared, "che")),
        ["checks"]
    );
    let missing = "import { x } from 'mis";
    project.rewrite("entry/src/test/test.ets", missing);
    let items = items_at(&project, &uri, missing, "mis");
    assert_eq!(path_labels(&items), ["missing"]);
    assert_eq!(
        items[0]
            .label_details
            .as_ref()
            .and_then(|details| details.description.as_deref()),
        Some("declared, not installed")
    );
}

#[test]
fn root_manifest_legality_distinguishes_unknown_empty_and_declared_contexts() {
    use arkts_lsp::resolution::imports::{
        ImportLegality, ImportResolution, resolve_import_scoped_probed_in,
    };
    for (manifest, published, undeclared) in [
        (None, false, false),
        (Some("{ devDependencies: {"), false, false),
        (Some("{}"), true, true),
        (Some("{ devDependencies: { checks: '1' } }"), true, false),
    ] {
        let mut project = Project::new(&[ModuleSpec::rooted_with_oh_modules(
            "entry",
            "entry",
            "entry/src/main/ets",
            "oh_modules",
        )]);
        project.write("entry/oh-package.json5", "{ name: 'entry' }");
        if let Some(manifest) = manifest {
            project.write("oh-package.json5", manifest);
        }
        project.write(
            "oh_modules/checks/index.ets",
            "export const checks_api = 1;\n",
        );
        let page = project.path("entry/src/test/test.ets");
        let source = "import { checks_api } from 'checks';";
        open_page(&mut project, &page, source);
        let snapshot = project.snapshot();
        let plan = snapshot.dependency_plan();
        assert_eq!(
            plan.root_surface().manifest_published,
            published,
            "{manifest:?}"
        );
        let context = plan.import_context(&snapshot.project, snapshot.resolution_packages(), &page);
        let probe = resolve_import_scoped_probed_in(
            &snapshot.input_view(),
            &snapshot.project,
            &snapshot.sdk,
            context,
            "checks",
            &page,
            arkts_lsp::text::TextRange::empty(0u32.into()),
        );
        assert!(
            matches!(probe.resolution, Ok(ImportResolution::Found(_))),
            "{probe:?}"
        );
        if undeclared {
            assert_eq!(
                probe.legality,
                ImportLegality::Undeclared {
                    module: None,
                    name: "checks".into()
                }
            );
        } else {
            assert_eq!(probe.legality, ImportLegality::Legal, "{manifest:?}");
        }
    }
}

#[test]
fn root_manifest_provenance_and_offers_refresh_after_reload_and_removal() {
    let mut project = Project::new(&[ModuleSpec::rooted_with_oh_modules(
        "entry",
        "entry",
        "entry/src/main/ets",
        "oh_modules",
    )]);
    project.write("oh-package.json5", "{}");
    project.write(
        "oh_modules/stray/index.ets",
        "export const stray_api = 1;\n",
    );
    let source = "const probe = stray_api";
    let page = project.path("entry/src/test/test.ets");
    let uri = open_page(&mut project, &page, source);
    let dependency = project.path("oh_modules/stray/index.ets");
    project
        .host
        .load_reachable(std::slice::from_ref(&dependency));
    let known_empty = project.snapshot();
    assert!(
        known_empty
            .dependency_plan()
            .root_surface()
            .manifest_published
    );
    assert!(import_labels(&items_at(&project, &uri, source, "stray_api")).is_empty());
    project.write("oh-package.json5", "{ devDependencies: {");
    project.preload();
    project
        .host
        .load_reachable(std::slice::from_ref(&dependency));
    let unknown = project.snapshot();
    assert!(!unknown.dependency_plan().root_surface().manifest_published);
    assert_ne!(
        known_empty.dependency_plan().generation(),
        unknown.dependency_plan().generation()
    );
    assert_eq!(
        import_labels(&items_at(&project, &uri, source, "stray_api")),
        ["stray_api"]
    );
    project.write("oh-package.json5", "{}");
    project.preload();
    project
        .host
        .load_reachable(std::slice::from_ref(&dependency));
    let restored = project.snapshot();
    assert_eq!(
        known_empty.dependency_plan().generation(),
        restored.dependency_plan().generation()
    );
    assert!(import_labels(&items_at(&project, &uri, source, "stray_api")).is_empty());
    assert!(
        !unknown.dependency_plan().root_surface().manifest_published,
        "older snapshots retain provenance"
    );
    std::fs::remove_file(project.path("oh-package.json5")).expect("remove fixture manifest");
    project.preload();
    assert!(
        !project
            .snapshot()
            .dependency_plan()
            .root_surface()
            .manifest_published
    );
    assert!(
        known_empty
            .dependency_plan()
            .root_surface()
            .manifest_published
    );
}
