//! Ambient/global standard-library name resolution, task package S5b.
//!
//! The SDK publishes an **ambient/global** surface: names HarmonyOS makes
//! visible without an import (`Text`, `Column`, `Resource`) and the members of
//! a component's `<Name>Attribute` class (`Text('x').fontSize(12)`). These
//! tests pin the contract that resolves such a name into the SDK declaration
//! file — `textDocument/definition` and `textDocument/hover` — and that rename
//! refuses it because the SDK is read-only input.
//!
//! Coverage, one contract per test:
//!
//! * success — a bare component name (`Text`, `Column`) navigates into
//!   `component/*.d.ts`, a global type name (`Resource`) into
//!   `api/global/resource.d.ts`, and a component attribute (`fontSize`,
//!   `width`) into the attribute class that declares it;
//! * precedence — an in-file declaration shadows the ambient name, and a
//!   property spelling (`obj.fontSize`, `o['Text']`) is never an ambient read;
//! * failure — a name no published ambient file declares, a declaration in
//!   `api/@ohos.*.d.ts` (not an ambient area), an SDK file the loader
//!   registered but never published, and an unknown component attribute all
//!   answer nothing (fail closed);
//! * budget — a snapshot that published every input answers definition with
//!   `provider_reads()` unchanged at zero, twice in a row, and one module
//!   graph builds the ambient index once;
//! * consistency — `definition` answers exactly the location
//!   `ModuleGraph::resolve_ambient` names;
//! * rename — an SDK-owned declaration is refused in every table state, with
//!   the SDK-owned message and no edit, through both `rename` and
//!   `prepare_rename`.
//!
//! The fixture is hermetic: an in-memory SDK tree under a temporary-shaped
//! root (`MemLoaderIo`), whose ambient files are **also published as frozen
//! inputs** through an `InputTransaction`. Publishing explicitly is deliberate:
//! S5b consumes the frozen input table, not the loader-side bootstrap another
//! lane owns, so the test states the exact inputs the query may read.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::analysis::{ModuleGraph, QueryKind};
use arkts_lsp::base_db::{InputTransaction, MemLoaderIo};
use arkts_lsp::features::RequestContext;
use arkts_lsp::features::definition::{definition, definitions};
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{
    IncompleteProject, RenameError, index_first_path, prepare_rename, rename,
    rename_requires_complete_project,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{position_of, range_of};
use arkts_lsp_test_support::protocol::path_uri;
use arkts_lsp_test_support::snapshot::single_module_project;

// ---------------------------------------------------------------- the SDK tree

const SDK_ROOT: &str = "/ambient-sdk/sdk";
const SDK_SUBROOT: &str = "/ambient-sdk/sdk/openharmony/ets";
const TEXT_DTS: &str = "/ambient-sdk/sdk/openharmony/ets/component/text.d.ts";
const COLUMN_DTS: &str = "/ambient-sdk/sdk/openharmony/ets/component/column.d.ts";
const RESOURCE_DTS: &str = "/ambient-sdk/sdk/openharmony/ets/api/global/resource.d.ts";
const GLOBAL_DTS: &str = "/ambient-sdk/sdk/openharmony/ets/global.d.ts";
/// An `api/@ohos.*.d.ts` declaration: indexed by the SDK package scan, but
/// **not** part of the ambient/global surface.
const OHOS_DTS: &str = "/ambient-sdk/sdk/openharmony/ets/api/@ohos.notambient.d.ts";
/// An SDK-shaped ambient file the loader **registers** but the fixture never
/// publishes: the index must not read it through the provider.
const UNPUBLISHED_DTS: &str = "/ambient-sdk/sdk/openharmony/ets/component/unpublished.d.ts";

const TEXT_DTS_TEXT: &str = "\
declare const Text: TextInterface;
declare interface TextInterface {
  (content?: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
  fontSize(value: number | string | Resource): TextAttribute;
  width(value: number | string): TextAttribute;
}
declare class CommonMethod<T> {
  width(value: number | string): T;
}
";

const COLUMN_DTS_TEXT: &str = "\
declare const Column: ColumnInterface;
declare interface ColumnInterface {
  (): ColumnAttribute;
}
declare class ColumnAttribute extends CommonMethod<ColumnAttribute> {
  width(value: number | string): ColumnAttribute;
  height(value: number | string): ColumnAttribute;
}
";

const RESOURCE_DTS_TEXT: &str = "\
export interface Resource {
  id: number;
  type: number;
}
";

const GLOBAL_DTS_TEXT: &str = "declare const GlobalThing: number;\n";

const OHOS_DTS_TEXT: &str = "declare const OhosOnly: number;\n";

const UNPUBLISHED_DTS_TEXT: &str = "declare const UnpublishedGlobal: number;\n";

/// The re-export fixture's declaration file and the barrel that only renames
/// one of its declarations. The barrel declares nothing itself, so `Renamed`
/// is ambient **only** because the re-export edge published the declaration's
/// own site under the alias.
const HIDDEN_DTS: &str = "/ambient-sdk/sdk/openharmony/ets/component/hidden.d.ts";
const HIDDEN_DTS_TEXT: &str = "export declare const Revealed: number;\n";
const BARREL_DTS: &str = "/ambient-sdk/sdk/openharmony/ets/component/barrel.d.ts";
const BARREL_DTS_TEXT: &str = "export { Revealed as Renamed } from './hidden';\n";

/// The ambient files the fixture publishes as frozen inputs. The
/// `@ohos.notambient.d.ts` and `unpublished.d.ts` files are **not** here on
/// purpose: the first is not an ambient area, the second tests that a
/// registered-but-unpublished SDK file stays out of the surface.
const PUBLISHED_AMBIENT: &[(&str, &str)] = &[
    (TEXT_DTS, TEXT_DTS_TEXT),
    (COLUMN_DTS, COLUMN_DTS_TEXT),
    (RESOURCE_DTS, RESOURCE_DTS_TEXT),
    (GLOBAL_DTS, GLOBAL_DTS_TEXT),
];

// ---------------------------------------------------------------- the project

const PROJECT_ROOT: &str = "/ambient-sdk/project";
const ETS_ROOT: &str = "/ambient-sdk/project/entry/src/main/ets";
const PAGE: &str = "/ambient-sdk/project/entry/src/main/ets/pages/Index.ets";

// ------------------------------------------------------------------- fixture

struct Fixture {
    host: AnalysisHost,
}

impl Fixture {
    fn new() -> Fixture {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(TEXT_DTS, TEXT_DTS_TEXT)
            .add_file(COLUMN_DTS, COLUMN_DTS_TEXT)
            .add_file(RESOURCE_DTS, RESOURCE_DTS_TEXT)
            .add_file(GLOBAL_DTS, GLOBAL_DTS_TEXT)
            .add_file(OHOS_DTS, OHOS_DTS_TEXT)
            .add_file(UNPUBLISHED_DTS, UNPUBLISHED_DTS_TEXT);
        let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
        assert_eq!(
            sdk.declaration_subroot(),
            Some(Path::new(SDK_SUBROOT)),
            "the fixture's winning subroot is the modern openharmony/ets shape"
        );
        let project = single_module_project(
            Path::new(PROJECT_ROOT),
            Path::new(ETS_ROOT),
            &[],
            SdkVersions {
                compile: Some("5.0.0(12)".to_string()),
                compatible: None,
                target: None,
            },
            "ambient-stdlib",
        );
        let mut host = AnalysisHost::with_loader_io(project, sdk, io);
        // Publish the ambient surface as frozen inputs. No source root is
        // declared for them: a `.d.ts` path derives its language from its name,
        // which is all the declaration parse needs.
        let mut transaction = InputTransaction::new();
        for (path, text) in PUBLISHED_AMBIENT {
            transaction.set_file(*path, Arc::from(*text), None, None);
        }
        host.apply(transaction);
        Fixture { host }
    }

    /// Open `text` as a document at `path` and answer its URI.
    fn open(&mut self, path: &str, text: &str) -> String {
        let uri = path_to_uri(Path::new(path));
        self.host
            .open(Document::from_path(uri.clone(), Path::new(path), 1, text));
        uri
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

// ------------------------------------------------------------------- helpers

fn location(uri: &str, source: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: range_of(source, needle, occurrence),
    }
}

// --------------------------------------------------------- bare ambient names

const PAGE_COMPONENTS: &str = "\
@Component
struct Page {
  build() {
    Column() {
      Text('x').fontSize(12)
    }
    .width(4)
  }
}
";

/// **Contract.** A bare component name with no import (`Text`, `Column`)
/// navigates into the SDK declaration file its ambient declaration lives in,
/// at the declaration's own name token — `component/text.d.ts` and
/// `component/column.d.ts` respectively.
#[test]
fn a_bare_component_name_navigates_into_the_sdk_component_file() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_COMPONENTS);
    let snapshot = fixture.snapshot();

    let text_uri = path_uri(TEXT_DTS);
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE_COMPONENTS, "Text", 0)),
        Some(location(&text_uri, TEXT_DTS_TEXT, "Text", 0)),
        "bare `Text` navigates to its ambient declaration"
    );
    let column_uri = path_uri(COLUMN_DTS);
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE_COMPONENTS, "Column", 0)),
        Some(location(&column_uri, COLUMN_DTS_TEXT, "Column", 0)),
        "bare `Column` navigates to its ambient declaration"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the preload froze the SDK; the ambient answer reads no provider"
    );
}

const PAGE_RESOURCE: &str = "let resource: Resource;\n";

/// **Contract.** A global **type** name the SDK declares in its
/// `api/global` area navigates into that area's declaration file, at the
/// declaration's name token.
#[test]
fn a_global_type_name_navigates_into_the_sdk_api_global_file() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_RESOURCE);
    let snapshot = fixture.snapshot();

    let resource_uri = path_uri(RESOURCE_DTS);
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE_RESOURCE, "Resource", 0)),
        Some(location(&resource_uri, RESOURCE_DTS_TEXT, "Resource", 0)),
        "`Resource` navigates into api/global/resource.d.ts"
    );
    assert_eq!(snapshot.provider_reads(), 0, "no provider read");
}

/// **Contract.** A top-level declaration directly under the SDK subroot
/// (`global.d.ts`) is ambient too. This is the third ambient area, so a name
/// declared there resolves exactly like a component-area one.
#[test]
fn a_top_level_sdk_declaration_is_ambient() {
    let mut fixture = Fixture::new();
    let source = "const value = GlobalThing;\n";
    let page = fixture.open(PAGE, source);
    let snapshot = fixture.snapshot();

    let global_uri = path_uri(GLOBAL_DTS);
    assert_eq!(
        definition(&snapshot, &page, position_of(source, "GlobalThing", 0)),
        Some(location(&global_uri, GLOBAL_DTS_TEXT, "GlobalThing", 0)),
        "a declaration directly under the subroot is ambient"
    );
}

// ---------------------------------------------------- precedence and guards

const PAGE_SHADOW: &str = "const Text = 1;\nconst t = Text;\n";

/// **Contract.** An **in-file** declaration of an ambient name shadows it: the
/// use of `Text` resolves to the file's own `const Text`, not into the SDK.
/// The ambient surface is a fallback, never an override.
#[test]
fn an_in_file_declaration_shadows_the_ambient_name() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_SHADOW);
    let snapshot = fixture.snapshot();

    let expected = Some(location(&page, PAGE_SHADOW, "Text", 0));
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE_SHADOW, "Text", 1)),
        expected,
        "the use binds the file's own declaration"
    );
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE_SHADOW, "Text", 0)),
        expected,
        "and so does the declaration's own token"
    );
    assert_eq!(snapshot.provider_reads(), 0, "no provider read");
}

const PAGE_PROPERTY_GUARD: &str = "\
const obj = { fontSize: 1 };
const value = obj.fontSize;
";

/// **Contract.** Ambient resolution never claims a **property spelling**:
/// `obj.fontSize` is a property read, not the SDK's `TextAttribute.fontSize`,
/// so its definition is not the SDK attribute declaration.
#[test]
fn a_property_spelling_is_not_an_ambient_read() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_PROPERTY_GUARD);
    let snapshot = fixture.snapshot();

    let attribute = location(&path_uri(TEXT_DTS), TEXT_DTS_TEXT, "fontSize", 0);
    assert_ne!(
        definition(
            &snapshot,
            &page,
            position_of(PAGE_PROPERTY_GUARD, "fontSize", 1)
        ),
        Some(attribute),
        "a same-named property spelling does not resolve to the SDK attribute"
    );
}

const PAGE_STRING_KEY_GUARD: &str = "\
const o = { Text: 1 };
const value = o['Text'];
";

/// **Contract.** A **string key** (`o['Text']`) is a property spelling, not a
/// global read: the ambient `Text` must not claim it.
#[test]
fn a_string_key_is_not_an_ambient_read() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_STRING_KEY_GUARD);
    let snapshot = fixture.snapshot();

    let ambient = location(&path_uri(TEXT_DTS), TEXT_DTS_TEXT, "Text", 0);
    let at = position_of(PAGE_STRING_KEY_GUARD, "Text", 1);
    assert_ne!(
        definition(&snapshot, &page, at),
        Some(ambient),
        "a string key does not resolve to the ambient declaration"
    );
}

// --------------------------------------------------------- fail-closed cases

const PAGE_UNKNOWN: &str = "const value = NoSuchGlobal;\n";

/// **Contract.** A name **no published ambient file declares** answers nothing
/// (`definitions` is empty). The ambient surface never invents a declaration.
#[test]
fn an_unpublished_ambient_name_answers_nothing() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_UNKNOWN);
    let snapshot = fixture.snapshot();

    assert!(
        definitions(
            &snapshot,
            &page,
            position_of(PAGE_UNKNOWN, "NoSuchGlobal", 0)
        )
        .is_empty(),
        "an unknown global resolves nowhere"
    );
    assert_eq!(snapshot.provider_reads(), 0, "a miss reads no provider");
}

const PAGE_OHOS: &str = "const value = OhosOnly;\n";

/// **Contract.** An `api/@ohos.*.d.ts` declaration is **not** an ambient
/// global: it is importable as a package, but a bare use of its name resolves
/// nowhere. The ambient areas are the only ones indexed.
#[test]
fn an_ohos_api_declaration_is_not_an_ambient_global() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_OHOS);
    let snapshot = fixture.snapshot();

    assert!(
        snapshot.file_input(Path::new(OHOS_DTS)).is_none(),
        "the @ohos declaration itself is not even a published input"
    );
    assert!(
        definitions(&snapshot, &page, position_of(PAGE_OHOS, "OhosOnly", 0)).is_empty(),
        "an api/@ohos.*.d.ts name is not ambient"
    );
    assert_eq!(snapshot.provider_reads(), 0, "no provider read");
}

const PAGE_UNPUBLISHED: &str = "const value = UnpublishedGlobal;\n";

/// **Contract.** An SDK-shaped file the loader **registered** but the input
/// table never published contributes nothing: its name resolves nowhere and
/// the index does not read it through the provider (fail closed, zero IO).
#[test]
fn a_registered_but_unpublished_sdk_file_is_not_ambient() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_UNPUBLISHED);
    let snapshot = fixture.snapshot();

    assert!(
        snapshot.file_input(Path::new(UNPUBLISHED_DTS)).is_none(),
        "the unpublished file is not a frozen input"
    );
    assert!(
        definitions(
            &snapshot,
            &page,
            position_of(PAGE_UNPUBLISHED, "UnpublishedGlobal", 0)
        )
        .is_empty(),
        "a name only an unpublished file declares stays unresolved"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the index must not read an ambient candidate through the provider"
    );
}

// ------------------------------------------------- component attribute names

/// **Contract.** A **component attribute** navigates into the SDK attribute
/// class that declares it. `Text('x').fontSize(12)` — a call chain with no
/// trailing block, so not an ArkUI HIR component — resolves `fontSize` to
/// `TextAttribute.fontSize` in `component/text.d.ts`.
#[test]
fn a_component_attribute_navigates_into_the_sdk_attribute_class() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_COMPONENTS);
    let snapshot = fixture.snapshot();

    let text_uri = path_uri(TEXT_DTS);
    assert_eq!(
        definition(
            &snapshot,
            &page,
            position_of(PAGE_COMPONENTS, "fontSize", 0)
        ),
        Some(location(&text_uri, TEXT_DTS_TEXT, "fontSize", 0)),
        "`Text('x').fontSize` navigates to TextAttribute.fontSize"
    );
    assert_eq!(snapshot.provider_reads(), 0, "no provider read");
}

/// **Contract.** An **after-block** attribute of a trailing-block component
/// (`Column() { … }.width(4)`) navigates into that component's attribute class
/// through the ArkUI HIR, which is the only reader that can place the token in
/// the component's chain.
#[test]
fn an_after_block_component_attribute_navigates_into_the_sdk() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_COMPONENTS);
    let snapshot = fixture.snapshot();

    let column_uri = path_uri(COLUMN_DTS);
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE_COMPONENTS, "width", 0)),
        Some(location(&column_uri, COLUMN_DTS_TEXT, "width", 0)),
        "`Column() {{ … }}.width` navigates to ColumnAttribute.width"
    );
}

const PAGE_UNKNOWN_ATTRIBUTE: &str = "\
@Component
struct Page {
  build() {
    Column() {
      Text('x').noSuchAttribute(1)
    }
  }
}
";

/// **Contract.** An attribute the SDK's attribute class does not declare
/// answers nothing (fail closed): `noSuchAttribute` is not invented.
#[test]
fn an_unknown_component_attribute_answers_nothing() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_UNKNOWN_ATTRIBUTE);
    let snapshot = fixture.snapshot();

    assert!(
        definitions(
            &snapshot,
            &page,
            position_of(PAGE_UNKNOWN_ATTRIBUTE, "noSuchAttribute", 0)
        )
        .is_empty(),
        "an attribute no SDK class declares resolves nowhere"
    );
}

const PAGE_UNKNOWN_COMPONENT_ATTRIBUTE: &str = "\
@Component
struct Page {
  build() {
    Column() {
      NoSuchComponent('x').fontSize(1)
    }
  }
}
";

/// **Contract.** An attribute on a callee that names no ambient component
/// answers nothing: the `<Name>Attribute` convention finds no class, so the
/// access stays an unprovable property read.
#[test]
fn an_attribute_of_an_unknown_component_answers_nothing() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_UNKNOWN_COMPONENT_ATTRIBUTE);
    let snapshot = fixture.snapshot();

    assert!(
        definitions(
            &snapshot,
            &page,
            position_of(PAGE_UNKNOWN_COMPONENT_ATTRIBUTE, "fontSize", 0)
        )
        .is_empty(),
        "an unknown component's attribute resolves nowhere"
    );
}

// ------------------------------------------------------------------- budget

/// **Contract.** Repeating the ambient query over one frozen snapshot reads
/// nothing from the provider — before, after the first answer, and after a
/// second one.
#[test]
fn ambient_definition_reads_no_provider_twice_in_a_row() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_COMPONENTS);
    let snapshot = fixture.snapshot();
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the fixture published its inputs"
    );

    let text_uri = path_uri(TEXT_DTS);
    let expected = Some(location(&text_uri, TEXT_DTS_TEXT, "Text", 0));
    let at = position_of(PAGE_COMPONENTS, "Text", 0);
    assert_eq!(definition(&snapshot, &page, at), expected);
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the first ambient definition reads no provider"
    );
    assert_eq!(definition(&snapshot, &page, at), expected);
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "and a repeated ambient definition does not read again"
    );
}

/// **Contract.** One module graph builds the ambient index **once**: a second
/// `resolve_ambient` answers the same declaration with no new
/// `ModuleGraphLoad` execution and no new loaded module.
#[test]
fn the_ambient_index_is_built_once_per_graph() {
    let mut fixture = Fixture::new();
    let _page = fixture.open(PAGE, PAGE_COMPONENTS);
    let snapshot = fixture.snapshot();

    let graph = ModuleGraph::new(&snapshot);
    let first = graph
        .resolve_ambient("Text")
        .expect("the fixture publishes the Text declaration");
    let after_first = snapshot.query_executions(QueryKind::ModuleGraphLoad);
    assert_eq!(
        after_first,
        graph.loaded_count(),
        "every full load is one counted execution"
    );
    assert!(after_first > 0, "the index build loaded ambient files");
    assert_eq!(graph.seam_reads(), 0, "the index build read no provider");

    let second = graph
        .resolve_ambient("Text")
        .expect("the second ask answers from the memo");
    assert_eq!(first.path, second.path, "the same declaration");
    assert_eq!(first.name_range, second.name_range, "the same name token");
    assert_eq!(
        snapshot.query_executions(QueryKind::ModuleGraphLoad),
        after_first,
        "a repeated ask loads nothing new"
    );
    assert_eq!(
        graph.loaded_count(),
        after_first,
        "and the loaded-module count is unchanged"
    );
}

// -------------------------------------------------------------- consistency

/// **Contract.** `textDocument/definition` answers exactly the location
/// `ModuleGraph::resolve_ambient` names — the public model and the protocol
/// projection agree on the file and the name token.
#[test]
fn definition_agrees_with_the_module_graph_ambient_answer() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_RESOURCE);
    let snapshot = fixture.snapshot();

    let resolved = ModuleGraph::new(&snapshot)
        .resolve_ambient("Resource")
        .expect("the fixture publishes Resource");
    let expected = lsp_types::Location {
        uri: resolved.uri.parse().expect("valid URI"),
        range: range_of(RESOURCE_DTS_TEXT, "Resource", 0),
    };
    assert_eq!(
        resolved.path,
        PathBuf::from(RESOURCE_DTS),
        "the declaration path is the api/global file"
    );
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE_RESOURCE, "Resource", 0)),
        Some(expected),
        "definition answers the module graph's ambient declaration"
    );
}

// ------------------------------------------------------------------- hover

/// **Contract.** Hover on an ambient name describes its **SDK declaration**
/// with the declaring file's name — the provenance the plan requires — for
/// both a bare component name and a component attribute.
#[test]
fn hover_on_an_ambient_name_describes_the_sdk_declaration() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_COMPONENTS);
    let snapshot = fixture.snapshot();

    for (name, occurrence) in [("Text", 0), ("fontSize", 0), ("width", 0)] {
        let hovered = hover(
            &snapshot,
            &page,
            position_of(PAGE_COMPONENTS, name, occurrence),
        )
        .unwrap_or_else(|| panic!("hover answers for {name}"));
        let lsp_types::HoverContents::Markup(markup) = hovered.contents else {
            panic!("hover uses markdown contents");
        };
        assert!(
            markup.value.contains(name),
            "the hover names the declaration: {}",
            markup.value
        );
        assert!(
            markup.value.contains(".d.ts"),
            "the hover reports the SDK file as provenance: {}",
            markup.value
        );
    }
    assert_eq!(snapshot.provider_reads(), 0, "hover reads no provider");
}

// ------------------------------------------------------------------ rename

const MESSAGE_TEXT: &str = "cannot rename 'Text': the declaration is owned by the SDK, which is read-only input; rename is limited to project symbols";
const MESSAGE_ATTRIBUTE: &str = "cannot rename 'fontSize': the declaration is owned by the SDK, which is read-only input; rename is limited to project symbols";

/// **Contract.** Rename refuses an SDK-owned declaration in every table state:
/// `rename` answers the SDK-owned [`RenameError::IncompleteProject`] message
/// (never a `WorkspaceEdit`, so no SDK file is edited) and `prepare_rename`
/// answers `None`, for a bare name and for a component attribute alike.
#[test]
fn rename_refuses_a_sdk_owned_declaration() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_COMPONENTS);
    let snapshot = fixture.snapshot();

    for (name, occurrence, message) in [
        ("Text", 0, MESSAGE_TEXT),
        ("fontSize", 0, MESSAGE_ATTRIBUTE),
    ] {
        let at = position_of(PAGE_COMPONENTS, name, occurrence);
        match rename(&snapshot, &page, at, "Renamed") {
            Err(RenameError::IncompleteProject(IncompleteProject(found))) => assert_eq!(
                found, message,
                "rename refuses the SDK-owned `{name}` with the SDK message"
            ),
            other => panic!("expected the SDK refusal for `{name}`, got {other:?}"),
        }
        assert_eq!(
            prepare_rename(&snapshot, &page, at),
            None,
            "prepareRename advertises no rename for the SDK-owned `{name}`"
        );
    }
}

/// **Contract.** The SDK refusal is **table-independent** — it does not wait
/// for a completeness gate — and it does not touch the SDK: the snapshot's
/// inputs are byte-identical before and after the refused attempts.
#[test]
fn the_sdk_rename_refusal_is_table_independent_and_leaves_the_sdk_untouched() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_COMPONENTS);
    let snapshot = fixture.snapshot();
    let before = snapshot
        .text_for_path(Path::new(TEXT_DTS))
        .expect("the SDK file is a published input");

    assert!(
        !snapshot.project_inputs_complete(),
        "the fixture publishes no project enumeration, so the table gate would fire for a project symbol"
    );
    let at = position_of(PAGE_COMPONENTS, "Text", 0);
    assert!(rename(&snapshot, &page, at, "Renamed").is_err());
    assert_eq!(prepare_rename(&snapshot, &page, at), None);
    assert_eq!(
        snapshot.text_for_path(Path::new(TEXT_DTS)).as_deref(),
        Some(before.as_ref()),
        "the refused rename left the SDK input untouched"
    );
}

// ------------------------------------------- closed SDK declaration (item 1)

/// **Contract.** The SDK declaration is a **closed** published input — the
/// client never `didOpen`s it — and a caret request *on it* answers exactly as
/// it would on an open buffer: `references` covers the page's ambient use and
/// the declaration, `hover` renders the declaration the SDK owns, and `rename`
/// stays refused.
#[test]
fn a_closed_sdk_declaration_answers_references_and_hover() {
    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_COMPONENTS);
    let snapshot = fixture.snapshot();
    let text_uri = path_uri(TEXT_DTS);
    assert!(
        !snapshot.is_open(&text_uri),
        "the SDK declaration is a published input, not an open document"
    );

    let declaration = position_of(TEXT_DTS_TEXT, "Text", 0);
    let locations = references(&snapshot, &text_uri, declaration, true);
    assert!(
        locations.contains(&location(&text_uri, TEXT_DTS_TEXT, "Text", 0)),
        "the declaration itself is in the set (include_declaration): {locations:?}"
    );
    assert!(
        locations.contains(&location(&page, PAGE_COMPONENTS, "Text", 0)),
        "the page's ambient use is in the set: {locations:?}"
    );

    let hover = hover(&snapshot, &text_uri, declaration).expect("the declaration has a hover");
    let markdown = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("expected markdown hover, got {other:?}"),
    };
    assert!(
        markdown.contains("declared at line 0, character 14"),
        "the hover comes from the declaration itself: {markdown:?}"
    );

    assert!(
        matches!(
            rename(&snapshot, &text_uri, declaration, "renamed"),
            Err(RenameError::IncompleteProject(_))
        ),
        "the SDK-owned declaration is refused from the closed file too"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "closed SDK declaration requests read no provider"
    );
}

/// **Contract — degradation over an incomplete ambient surface.**
///
/// One ambient declaration file the model could not read makes the surface
/// explicitly incomplete: an unresolved ambient name is then *unknown*, not
/// absent. The observable signal is
/// [`AnalysisSnapshot::sdk_ambient_complete`], and it must be `false` while the
/// project-table claim stays untouched. The answers that *are* provable do not
/// change, and nothing is fabricated:
///
/// * `Text` — declared by a file the model did read — still navigates and still
///   answers references from its published declaration;
/// * the unreadable file's `GlobalThing` resolves to nothing, and the snapshot
///   says why its empty answer is not proof;
/// * rename of the SDK-owned declaration refuses exactly as it does over a
///   complete surface: the refusal never depends on the table state.
#[test]
fn an_incomplete_ambient_surface_is_observable_and_never_fabricates() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(TEXT_DTS, TEXT_DTS_TEXT)
        .add_file(COLUMN_DTS, COLUMN_DTS_TEXT)
        .add_file(RESOURCE_DTS, RESOURCE_DTS_TEXT)
        .add_file(GLOBAL_DTS, GLOBAL_DTS_TEXT)
        .add_file(OHOS_DTS, OHOS_DTS_TEXT)
        .add_file(UNPUBLISHED_DTS, UNPUBLISHED_DTS_TEXT);
    io.fail(GLOBAL_DTS, "the declaration file could not be read");
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    assert!(
        !sdk.ambient_index().is_complete(),
        "the model records the unreadable declaration file"
    );
    assert!(
        sdk.ambient_index().get("Text").is_some(),
        "the readable declarations are still indexed"
    );
    let project = single_module_project(
        Path::new(PROJECT_ROOT),
        Path::new(ETS_ROOT),
        &[],
        SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        "ambient-stdlib-incomplete",
    );
    let mut fixture = Fixture {
        host: AnalysisHost::with_loader_io(project, sdk, io),
    };
    let mut transaction = InputTransaction::new();
    for (path, text) in PUBLISHED_AMBIENT {
        transaction.set_file(*path, Arc::from(*text), None, None);
    }
    fixture.host.apply(transaction);

    let page = fixture.open(PAGE, PAGE_COMPONENTS);
    let snapshot = fixture.snapshot();
    assert!(
        !snapshot.sdk_ambient_complete(),
        "the snapshot must not claim a complete SDK ambient surface"
    );
    // This fixture never runs a project load, so the completeness *record* has
    // no bootstrap statement to make; the model observation is the half that
    // answers. The snapshot predicate is the conjunction of the two, which is
    // exactly why it — and not the record alone — is what a query must ask.
    assert!(
        snapshot.input_completeness().sdk_ambient_complete(),
        "no load ran, so the record itself reports nothing about the bootstrap"
    );
    assert!(
        !snapshot.sdk.ambient_index().is_complete(),
        "the model observation is the half that is false"
    );

    // Provable answers are unchanged.
    let text_uri = path_uri(TEXT_DTS);
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE_COMPONENTS, "Text", 0)),
        Some(location(&text_uri, TEXT_DTS_TEXT, "Text", 0)),
        "a declaration the model did read still navigates"
    );
    assert!(
        references(
            &snapshot,
            &text_uri,
            position_of(TEXT_DTS_TEXT, "Text", 0),
            true
        )
        .contains(&location(&page, PAGE_COMPONENTS, "Text", 0)),
        "and its uses are still in the reference set"
    );
    assert!(
        matches!(
            rename(
                &snapshot,
                &text_uri,
                position_of(TEXT_DTS_TEXT, "Text", 0),
                "renamed"
            ),
            Err(RenameError::IncompleteProject(_))
        ),
        "the SDK-owned refusal is state-independent"
    );

    // The unknown name is not fabricated: the empty answer stays empty, and the
    // snapshot's completeness predicate is what says it is not proof.
    let source = "const value = GlobalThing;\n";
    let global_page = fixture.open(PAGE, source);
    let snapshot = fixture.snapshot();
    assert_eq!(
        definition(
            &snapshot,
            &global_page,
            position_of(source, "GlobalThing", 0)
        ),
        None,
        "a name from an unreadable file resolves to nothing"
    );
    assert!(
        references(
            &snapshot,
            &global_page,
            position_of(source, "GlobalThing", 0),
            true
        )
        .is_empty(),
        "and no reference is invented for it"
    );
    assert!(
        !snapshot.sdk_ambient_complete(),
        "the empty answer is only trustworthy with this predicate true"
    );
}

// ------------------------------------------------------ re-exported names

/// **Contract — a re-exported ambient name resolves to its declaring file.**
///
/// `barrel.d.ts` declares nothing: it renames `Revealed`, declared in
/// `hidden.d.ts`, as `Renamed`. A bare use of the **barrel's** alias must
/// navigate to the declaration's own name token in `hidden.d.ts` — a re-export
/// is a spelling of the declaration, never a new declaration at the barrel —
/// and it must do so with no provider read.
#[test]
fn a_reexported_ambient_name_navigates_to_its_declaring_file() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(TEXT_DTS, TEXT_DTS_TEXT)
        .add_file(COLUMN_DTS, COLUMN_DTS_TEXT)
        .add_file(RESOURCE_DTS, RESOURCE_DTS_TEXT)
        .add_file(GLOBAL_DTS, GLOBAL_DTS_TEXT)
        .add_file(OHOS_DTS, OHOS_DTS_TEXT)
        .add_file(UNPUBLISHED_DTS, UNPUBLISHED_DTS_TEXT)
        .add_file(HIDDEN_DTS, HIDDEN_DTS_TEXT)
        .add_file(BARREL_DTS, BARREL_DTS_TEXT);
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    assert!(
        sdk.ambient_index().is_complete(),
        "the fixture's ambient surface is fully observed"
    );
    assert!(
        sdk.ambient_index().get("Renamed").is_some(),
        "the barrel's alias is indexed"
    );
    let project = single_module_project(
        Path::new(PROJECT_ROOT),
        Path::new(ETS_ROOT),
        &[],
        SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        "ambient-stdlib-reexport",
    );
    let mut fixture = Fixture {
        host: AnalysisHost::with_loader_io(project, sdk, io),
    };
    let mut transaction = InputTransaction::new();
    for (path, text) in PUBLISHED_AMBIENT {
        transaction.set_file(*path, Arc::from(*text), None, None);
    }
    transaction.set_file(HIDDEN_DTS, Arc::from(HIDDEN_DTS_TEXT), None, None);
    transaction.set_file(BARREL_DTS, Arc::from(BARREL_DTS_TEXT), None, None);
    fixture.host.apply(transaction);

    let source = "const value = Renamed;\n";
    let page = fixture.open(PAGE, source);
    let snapshot = fixture.snapshot();
    assert_eq!(
        definition(&snapshot, &page, position_of(source, "Renamed", 0)),
        Some(location(
            &path_uri(HIDDEN_DTS),
            HIDDEN_DTS_TEXT,
            "Revealed",
            0
        )),
        "the alias navigates to the declaration it renames, in the declaring file"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a re-exported ambient name reads no provider"
    );
}

/// A read-only SDK decision must not enumerate unrelated project files just
/// to reject the edit. Compare work across table sizes, not wall-clock time.
#[test]
fn sdk_rename_refusal_does_not_scan_unrelated_project_files() {
    for name in ["Text", "fontSize"] {
        let mut baseline = None;
        for noise in [0, 32, 128] {
            let mut fixture = Fixture::new();
            let page = fixture.open(PAGE, PAGE_COMPONENTS);
            for index in 0..noise {
                fixture.open(
                    &format!("{ETS_ROOT}/noise_{index}.ets"),
                    &format!("export const noise_{index} = {index};\n"),
                );
            }
            let snapshot = fixture.snapshot();
            let at = position_of(PAGE_COMPONENTS, name, 0);
            let before = snapshot.query_executions(QueryKind::ModuleGraphLoad);
            let result = rename(&snapshot, &page, at, "Renamed");
            assert!(matches!(result, Err(RenameError::IncompleteProject(_))));
            assert_eq!(prepare_rename(&snapshot, &page, at), None);
            assert!(!rename_requires_complete_project(&snapshot, &page, at));
            let published = RequestContext::new(&snapshot);
            assert_eq!(index_first_path(&snapshot, &published, &page, at), None);
            let loads = snapshot.query_executions(QueryKind::ModuleGraphLoad) - before;
            match baseline {
                None => baseline = Some(loads),
                Some(expected) => {
                    assert_eq!(loads, expected, "{name}: unrelated files must not add work")
                }
            }
            assert_eq!(snapshot.provider_reads(), 0);
        }
    }
}

/// SDK ownership remains the actionable refusal even when another use is in a
/// damaged shorthand group; the client never receives a misleading edit.
#[test]
fn sdk_ownership_refusal_precedes_damaged_shorthand() {
    let mut fixture = Fixture::new();
    let text = "const value = Text;\nconst damaged = { Text\n";
    let page = fixture.open(PAGE, text);
    let snapshot = fixture.snapshot();
    let at = position_of(text, "Text", 0);
    assert_eq!(
        definition(&snapshot, &page, at),
        Some(location(&path_uri(TEXT_DTS), TEXT_DTS_TEXT, "Text", 0))
    );
    match rename(&snapshot, &page, at, "Changed") {
        Err(RenameError::IncompleteProject(IncompleteProject(message))) => {
            assert_eq!(message, MESSAGE_TEXT);
        }
        other => panic!("SDK ownership must refuse the damaged edit: {other:?}"),
    }
    assert_eq!(prepare_rename(&snapshot, &page, at), None);
    assert_eq!(snapshot.provider_reads(), 0);
}

#[test]
fn ambient_reference_candidates_preserve_the_exact_walk() {
    use arkts_lsp::analysis::member_candidates::MemberCandidateLimits;

    let mut fixture = Fixture::new();
    let page = fixture.open(PAGE, PAGE_COMPONENTS);
    let shadow_text = "const Text = 1; const local = Text;";
    let shadow = fixture.open(&format!("{ETS_ROOT}/Shadow.ets"), shadow_text);
    for i in 0..16 {
        fixture.open(
            &format!("{ETS_ROOT}/Unrelated{i}.ets"),
            "const Textual = 1;",
        );
    }
    let indexed = fixture.snapshot();
    let uri = path_uri(TEXT_DTS);
    let pos = position_of(TEXT_DTS_TEXT, "Text", 0);
    let before_indexed = indexed.member_candidate_stats();
    let actual = references(&indexed, &uri, pos, true);
    let indexed_work = indexed.member_candidate_stats();
    let indexed_lex = indexed_work.query_lex_files - before_indexed.query_lex_files;
    // The project member index narrows project spellers, then the ambient
    // declaration group adds every SDK site. This identity
    // therefore consults the index twice: once for project text and once for
    // the declaration group. The exact walk must still answer the same set.
    assert_eq!(
        indexed_work.lookups, 2,
        "the ambient query consults the project and declaration indexes"
    );
    let exact = fixture
        .snapshot()
        .with_member_candidate_limits(MemberCandidateLimits::new(0));
    let before_exact = exact.member_candidate_stats();
    let expected = references(&exact, &uri, pos, true);
    let exact_lex = exact.member_candidate_stats().query_lex_files - before_exact.query_lex_files;
    assert_eq!(actual, expected);
    assert!(actual.contains(&location(&page, PAGE_COMPONENTS, "Text", 0)));
    assert!(actual.iter().all(|loc| loc.uri.as_str() != shadow));
    assert!(
        indexed_lex < exact_lex,
        "the indexed walk reads only project spellers ({indexed_lex}) while the \
         exact walk reads the whole table ({exact_lex})"
    );
}
