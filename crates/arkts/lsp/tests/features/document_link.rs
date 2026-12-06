//! `textDocument/documentLink` over the shared resolution and resource facts
//!
//! Every answer here is driven through the production routing entry
//! ([`arkts_lsp::features::routing::document_links`]) on a preloaded or
//! `didOpen`-seeded [`AnalysisHost`] over a hermetic [`MemLoaderIo`]: imports
//! resolve through the real module graph, `$r`/`$rawfile` targets through the
//! resource index, and configuration fields through the frozen path index. The
//! tests pin:
//!
//! * success — a relative import, an SDK import, a re-export, an `app.string`,
//!   an `app.media` and a `$rawfile` reference, and a configuration path plus a
//!   `$type:name` resource, each with its own value range and target;
//! * boundary — duplicate/overlapping answers collapse in the projection
//!   (unit-tested beside it), UTF-16 coordinates, a closed source document, an
//!   unclaimed/non-file URI;
//! * failure — an unresolved specifier, a missing resource and a dynamic
//!   resource never produce a fabricated link; an unprovable configuration path
//!   is silent;
//! * cleanup — deleting an import target or a configuration path target stops
//!   the link on the next generation instead of leaving a stale one.

#[path = "../support/configuration.rs"]
mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::routing;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::protocol::path_uri;

const ROOT: &str = "/c/routing";
const ETS: &str = "/c/routing/entry/src/main/ets";
const PAGE: &str = "/c/routing/entry/src/main/ets/pages/Index.ets";
const UTIL: &str = "/c/routing/entry/src/main/ets/pages/util.ets";
const MODULE_MANIFEST: &str = "/c/routing/entry/src/main/module.json5";
const PROJECT_PROFILE: &str = "/c/routing/build-profile.json5";
const ENTRY_PACKAGE: &str = "/c/routing/entry/oh-package.json5";
const RAW_NOTES: &str = "/c/routing/entry/src/main/resources/rawfile/notes.txt";
const SDK_ROOT: &str = "/c/routing/sdk";
const SDK_DECL: &str = "/c/routing/sdk/openharmony/ets/api/@ohos.ability.d.ts";

const UTIL_TEXT: &str = "export const util = 1;\n";
const SDK_DECL_TEXT: &str = "export declare const ability: number;\n";
const RAW_NOTES_TEXT: &str = "notes\n";
const PROJECT_PROFILE_TEXT: &str = "{\n  \"apiType\": \"stage\",\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\" }\n  ]\n}\n";
const ENTRY_PACKAGE_TEXT: &str = "{\n  \"name\": \"entry\", \"version\": \"1.0.0\"\n}\n";

/// One relative import, one SDK import and one re-export: every static
/// specifier shape the source reader links.
const IMPORT_PAGE: &str = "\
import { util } from './util';
import { ability } from '@ohos.ability';
export { util as again } from './util';
const total = util + ability;
";

/// Every resolved resource family, with a CJK identifier before the first call
/// so its UTF-16 coordinate differs from its byte offset.
const RESOURCE_PAGE: &str = "\
const 标题 = $r('app.string.app_name');
const media = $r('app.media.icon');
const raw = $rawfile('notes.txt');
";

/// The module manifest: a proven `srcEntry` path and a resolved
/// `$type:name` resource (the same `app_name` the element fixture declares).
const MANIFEST_TEXT: &str = "{\n  \"module\": {\n    \"name\": \"entry\",\n    \"description\": \"$string:app_name\",\n    \"srcEntry\": \"./ets/pages/Index.ets\"\n  }\n}\n";

/// The source host's project: the module root is the source tree, the shape the
/// module graph's relative-import ladder resolves against.
fn source_project() -> Arc<ProjectModel> {
    let module_root = PathBuf::from(ETS);
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: module_root.clone(),
            source_root: module_root,
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "document-link-imports".to_string(),
    })
}

/// A source host over the import fixture: no resource/config surface, so the
/// only targets are the module graph's selected specifiers.
fn source_host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    AnalysisHost::with_loader_io(
        source_project(),
        Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT))),
        io,
    )
}

fn source_io() -> Arc<MemLoaderIo> {
    let io = MemLoaderIo::new();
    io.add_dir(ETS)
        .add_file(PAGE, IMPORT_PAGE)
        .add_file(UTIL, UTIL_TEXT)
        .add_file(SDK_DECL, SDK_DECL_TEXT);
    Arc::new(io)
}

/// The configuration/resource provider: [`support::io`] plus the import, SDK,
/// rawfile and configuration targets this suite links.
fn resource_io() -> Arc<MemLoaderIo> {
    let io = support::io();
    io.add_file(PAGE, RESOURCE_PAGE)
        .add_file(RAW_NOTES, RAW_NOTES_TEXT)
        .add_file(MODULE_MANIFEST, MANIFEST_TEXT)
        .add_file(PROJECT_PROFILE, PROJECT_PROFILE_TEXT)
        .add_file(ENTRY_PACKAGE, ENTRY_PACKAGE_TEXT)
        .add_file(SDK_DECL, SDK_DECL_TEXT);
    io
}

/// The preloaded configuration/resource host.
fn resource_host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    let project = support::project();
    let mut host = AnalysisHost::with_loader_io(
        project,
        Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT))),
        io,
    )
    .with_deveco_root(Some(PathBuf::from(support::DEVECO)))
    .with_schema_reader(Arc::new(support::schema_reader(support::MODULE_SCHEMA)))
    .with_schema_plan(support::plan(support::MODULE_SCHEMA));
    host.preload_project();
    host
}

fn document_links(host: &AnalysisHost, path: &Path) -> Vec<lsp_types::DocumentLink> {
    let params = lsp_types::DocumentLinkParams {
        text_document: lsp_types::TextDocumentIdentifier {
            uri: path_uri(path.to_str().expect("a UTF-8 fixture path"))
                .parse()
                .expect("a valid URI"),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    routing::document_links(&host.snapshot(), &params)
}

fn target(link: &lsp_types::DocumentLink) -> &str {
    link.target
        .as_ref()
        .expect("a complete document link has a target")
        .as_str()
}

/// The text inside `link`'s UTF-16 range of an ASCII-only line.
fn text_in<'a>(text: &'a str, link: &lsp_types::DocumentLink) -> &'a str {
    let line = text
        .lines()
        .nth(link.range.start.line as usize)
        .expect("the range's line");
    let byte = |character: u32| {
        line.char_indices()
            .nth(character as usize)
            .map(|(byte, _)| byte)
            .unwrap_or(line.len())
    };
    let start = byte(link.range.start.character);
    let end = byte(link.range.end.character).max(start);
    &line[start..end]
}

#[test]
fn static_imports_and_sdk_declarations_are_linked_in_source_order() {
    let io = source_io();
    let mut host = source_host(io.clone());
    host.open_document(Document::from_lsp(path_uri(PAGE), "ets", 1, IMPORT_PAGE));
    let snapshot = host.snapshot();
    io.clear_log();

    let links = document_links(&host, Path::new(PAGE));
    assert_eq!(links.len(), 3, "{links:#?}");
    let util = path_to_uri(Path::new(UTIL));
    let sdk = path_to_uri(Path::new(SDK_DECL));
    assert_eq!(
        links.iter().map(target).collect::<Vec<_>>(),
        vec![util.as_str(), sdk.as_str(), util.as_str()],
        "one link per specifier, in source order"
    );
    assert_eq!(text_in(IMPORT_PAGE, &links[0]), "./util");
    assert_eq!(text_in(IMPORT_PAGE, &links[1]), "@ohos.ability");
    assert_eq!(text_in(IMPORT_PAGE, &links[2]), "./util");
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a document-link query reads no provider path"
    );
    assert_eq!(io.read_count(), 0, "the provider saw no read");
}

#[test]
fn resolved_resource_families_are_linked_and_utf16_ranges_are_used() {
    let io = resource_io();
    let mut host = resource_host(io.clone());
    host.open_document(Document::from_lsp(path_uri(PAGE), "ets", 1, RESOURCE_PAGE));
    io.clear_log();

    let links = document_links(&host, Path::new(PAGE));
    assert_eq!(links.len(), 3, "{links:#?}");
    assert_eq!(
        links.iter().map(target).collect::<Vec<_>>(),
        vec![
            path_to_uri(Path::new(support::ELEMENT)).as_str(),
            path_to_uri(Path::new(support::MEDIA)).as_str(),
            path_to_uri(Path::new(RAW_NOTES)).as_str(),
        ]
    );
    assert_eq!(text_in(RESOURCE_PAGE, &links[0]), "app.string.app_name");
    assert_eq!(text_in(RESOURCE_PAGE, &links[1]), "app.media.icon");
    assert_eq!(text_in(RESOURCE_PAGE, &links[2]), "notes.txt");

    // UTF-16 rather than bytes: the link starts at the value inside the
    // literal, after the CJK identifier (11 UTF-16 units, 13 bytes) and `$r('`.
    let utf16 = "const 标题 = $r('".encode_utf16().count() as u32;
    assert_eq!(links[0].range.start.character, utf16);
    assert_ne!(
        links[0].range.start.character as usize,
        "const 标题 = $r('".len()
    );
    assert_eq!(io.read_count(), 0, "the provider saw no read");
}

#[test]
fn unresolved_and_dynamic_references_get_no_link() {
    let io = resource_io();
    let mut host = resource_host(io);
    let text = "import { gone } from './missing';\nconst a = $r('app.string.missing');\nconst b = $rawfile('../escape.txt');\nconst c = $r(`app.string.${title}`);\n";
    host.open_document(Document::from_lsp(path_uri(PAGE), "ets", 1, text));
    assert!(
        document_links(&host, Path::new(PAGE)).is_empty(),
        "nothing is linked from an unresolved specifier or resource"
    );
}

#[test]
fn a_closed_source_document_still_answers_from_its_published_input() {
    let io = source_io();
    let mut host = source_host(io);
    host.open_document(Document::from_lsp(path_uri(PAGE), "ets", 1, IMPORT_PAGE));
    assert!(host.close(&path_uri(PAGE)), "the page was open");
    let links = document_links(&host, Path::new(PAGE));
    assert!(
        links
            .iter()
            .any(|link| target(link) == path_to_uri(Path::new(UTIL))),
        "a closed source document still links its published import target: {links:#?}"
    );
}

#[test]
fn an_unclaimed_or_non_file_uri_answers_nothing() {
    let io = resource_io();
    let mut host = resource_host(io);
    host.open_document(Document::from_lsp(path_uri(PAGE), "ets", 1, RESOURCE_PAGE));
    for uri in [
        "untitled:Untitled-1",
        "file:///c/routing/entry/src/main/ets/notes.txt",
        "https://example.invalid/page.ets",
    ] {
        let params = lsp_types::DocumentLinkParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri.parse().expect("a valid URI"),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        assert!(
            routing::document_links(&host.snapshot(), &params).is_empty(),
            "{uri} is not a source or configuration document"
        );
    }
}

#[test]
fn a_deleted_import_target_stops_being_linked_on_the_next_generation() {
    let io = source_io();
    {
        let mut host = source_host(io.clone());
        host.open_document(Document::from_lsp(path_uri(PAGE), "ets", 1, IMPORT_PAGE));
        assert!(
            document_links(&host, Path::new(PAGE))
                .iter()
                .any(|link| target(link) == path_to_uri(Path::new(UTIL))),
            "the published target is linked"
        );
    }
    assert!(io.remove(UTIL), "the target is removed from the provider");
    let mut host = source_host(io);
    host.open_document(Document::from_lsp(path_uri(PAGE), "ets", 1, IMPORT_PAGE));
    assert!(
        document_links(&host, Path::new(PAGE))
            .iter()
            .all(|link| target(link) != path_to_uri(Path::new(UTIL))),
        "no stale link survives the deleted target"
    );
}

#[test]
fn configuration_paths_and_resource_references_are_linked() {
    let io = resource_io();
    let mut host = resource_host(io);
    host.open_document(Document::from_lsp(
        path_uri(MODULE_MANIFEST),
        "json5",
        1,
        MANIFEST_TEXT,
    ));
    let manifest_links = document_links(&host, Path::new(MODULE_MANIFEST));
    assert_eq!(
        manifest_links.iter().map(target).collect::<Vec<_>>(),
        vec![
            path_to_uri(Path::new(support::ELEMENT)).as_str(),
            path_to_uri(Path::new(PAGE)).as_str(),
        ],
        "the resource reference first, then the proven srcEntry target"
    );
    assert_eq!(
        text_in(MANIFEST_TEXT, &manifest_links[0]),
        "$string:app_name"
    );
    assert_eq!(
        text_in(MANIFEST_TEXT, &manifest_links[1]),
        "./ets/pages/Index.ets"
    );

    // The project-level build profile's `srcPath` names the module directory;
    // the shared definition rule prefers that directory's `oh-package.json5`.
    host.open_document(Document::from_lsp(
        path_uri(PROJECT_PROFILE),
        "json5",
        1,
        PROJECT_PROFILE_TEXT,
    ));
    let profile_links = document_links(&host, Path::new(PROJECT_PROFILE));
    assert_eq!(profile_links.len(), 1, "{profile_links:#?}");
    assert_eq!(
        target(&profile_links[0]),
        path_to_uri(Path::new(ENTRY_PACKAGE))
    );
    assert_eq!(text_in(PROJECT_PROFILE_TEXT, &profile_links[0]), "./entry");
}

#[test]
fn an_unprovable_configuration_path_is_silent() {
    let io = resource_io();
    let mut host = resource_host(io);
    // The parent directory of this value is not part of the frozen inputs, so
    // the path index can neither prove nor refute it and links nothing.
    let text = "{\n  \"module\": {\n    \"name\": \"entry\",\n    \"srcEntry\": \"./unlisted/deeper/Index.ets\"\n  }\n}\n";
    host.open_document(Document::from_lsp(
        path_uri(MODULE_MANIFEST),
        "json5",
        1,
        text,
    ));
    assert!(document_links(&host, Path::new(MODULE_MANIFEST)).is_empty());
}

#[test]
fn a_deleted_configuration_target_stops_being_linked() {
    let io = resource_io();
    {
        let mut host = resource_host(io.clone());
        host.open_document(Document::from_lsp(
            path_uri(MODULE_MANIFEST),
            "json5",
            1,
            MANIFEST_TEXT,
        ));
        assert!(
            document_links(&host, Path::new(MODULE_MANIFEST))
                .iter()
                .any(|link| target(link) == path_to_uri(Path::new(PAGE)))
        );
    }
    assert!(io.remove(PAGE), "the configuration target is removed");
    let mut host = resource_host(io);
    host.open_document(Document::from_lsp(
        path_uri(MODULE_MANIFEST),
        "json5",
        1,
        MANIFEST_TEXT,
    ));
    assert!(
        document_links(&host, Path::new(MODULE_MANIFEST))
            .iter()
            .all(|link| target(link) != path_to_uri(Path::new(PAGE))),
        "no stale configuration link survives the deleted target"
    );
}
