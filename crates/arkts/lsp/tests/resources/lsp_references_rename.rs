//! Resource references and rename through the feature and routing layers
//!
//! The pure rules are pinned in `rename_rules.rs`. This file pins the
//! projection: what a client receives from a snapshot when it asks for the
//! references of an app resource identity or renames one.
//!
//! * success — an ETS `$r` caret and an element declaration's own `name` caret
//!   both enumerate the qualifier variants and the ETS/config uses, including
//!   uses in documents the client never opened; rename rewrites exactly those
//!   name segments through `routing::document_rename`;
//! * boundary — a shadowed dependency identity keeps its own uses, a same-name
//!   conflict refuses, and an emoji/CJK line projects UTF-16 columns;
//! * failure — an undeclared identity lists nothing and refuses the rename, a
//!   dynamic `$r` call that could spell the identity refuses it, and neither
//!   writes a partial edit;
//! * cleanup — an overlay edit and a watched deletion drop the old occurrences
//!   from the next snapshot, and a query reads the provider zero times.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::rename::{IncompleteProject, RenameError};
use arkts_lsp::features::{resource, routing};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind};
use arkts_lsp_test_support::protocol::path_uri;

const ROOT: &str = "/fixture-b";
const ENTRY_ETS: &str = "/fixture-b/entry/src/main/ets/pages/Index.ets";
const SECOND_ETS: &str = "/fixture-b/entry/src/main/ets/pages/Second.ets";
const LIBRARY_ETS: &str = "/fixture-b/library/src/main/ets/Lib.ets";
const ENTRY_URI: &str = "file:///fixture-b/entry/src/main/ets/pages/Index.ets";
const SECOND_URI: &str = "file:///fixture-b/entry/src/main/ets/pages/Second.ets";
const LIBRARY_URI: &str = "file:///fixture-b/library/src/main/ets/Lib.ets";
const ENTRY_BASE: &str = "/fixture-b/entry/src/main/resources/base/element/string.json";
const ENTRY_DARK: &str = "/fixture-b/entry/src/main/resources/dark/element/string.json";
const ENTRY_BASE_URI: &str = "file:///fixture-b/entry/src/main/resources/base/element/string.json";
const LIBRARY_BASE: &str = "/fixture-b/library/src/main/resources/base/element/string.json";
const APP_BASE: &str = "/fixture-b/AppScope/resources/base/element/string.json";
const ENTRY_MANIFEST: &str = "/fixture-b/entry/src/main/module.json5";
const ENTRY_PROFILE: &str = "/fixture-b/entry/src/main/resources/base/profile/router_map.json";
/// A configuration document whose role carries no `$type:name` references
/// (`ConfigRole::Unknown`): a caret in it must not be claimed as a resource.
const NOTES: &str = "/fixture-b/entry/src/main/notes.json5";
const NOTES_URI: &str = "file:///fixture-b/entry/src/main/notes.json5";

const ENTRY_PAGE: &str = "const title = $r('app.string.title');\nexport const page = title;\n";
const SECOND_PAGE: &str = "export const second = $r('app.string.only_entry');\n";
const LIBRARY_PAGE: &str = "export const lib = $r('app.string.title');\n";
const ENTRY_BASE_TEXT: &str = "{\n  \"string\": [\n    { \"name\": \"title\", \"value\": \"Entry\" },\n    { \"name\": \"only_entry\", \"value\": \"Only\" }\n  ]\n}\n";
const ENTRY_DARK_TEXT: &str =
    "{\n  \"string\": [\n    { \"name\": \"title\", \"value\": \"Dark\" }\n  ]\n}\n";
const LIBRARY_BASE_TEXT: &str =
    "{\n  \"string\": [\n    { \"name\": \"title\", \"value\": \"Library\" }\n  ]\n}\n";
const APP_BASE_TEXT: &str =
    "{\n  \"string\": [\n    { \"name\": \"title\", \"value\": \"App\" }\n  ]\n}\n";
const ENTRY_MANIFEST_TEXT: &str = r#"{
  "name": "entry",
  "srcEntry": "./ets/pages/Index.ets",
  "description": "$string:title",
  "dependencies": [ { "moduleName": "library" } ]
}
"#;
const ROUTER_MAP_TEXT: &str =
    "{\n  \"routerMap\": [\n    { \"name\": \"$string:title\" }\n  ]\n}\n";
/// A document outside every role rule that carries `$type:name` references.
const NOTES_TEXT: &str = "{\n  \"x\": \"$string:title\"\n}\n";
/// Two static uses of one identity in one open buffer, so an overlay edit can
/// withdraw one of them.
const TWO_USE_PAGE: &str =
    "export const a = $r('app.string.title');\nexport const b = $r('app.string.title');\n";
const BUILD_PROFILE: &str = r#"{
  "modules": [
    { "name": "entry", "srcPath": "./entry",
      "dependencies": [ { "srcPath": "./library" } ] },
    { "name": "library", "srcPath": "./library" }
  ]
}
"#;

fn module(name: &str) -> ModuleModel {
    ModuleModel {
        name: name.to_string(),
        root: PathBuf::from(ROOT).join(name),
        source_root: PathBuf::from(ROOT).join(name).join("src/main/ets"),
        language: LanguageKind::ArkTs,
        dependencies: std::collections::BTreeMap::new(),
        oh_modules_roots: vec![PathBuf::from(ROOT).join(name).join("oh_modules")],
        sdk: None,
    }
}

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: "file:///fixture-b".to_string(),
        modules: vec![module("entry"), module("library")],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "resource-references-rename".to_string(),
    })
}

fn io() -> Arc<MemLoaderIo> {
    let io = MemLoaderIo::new();
    io.add_file("/fixture-b/build-profile.json5", BUILD_PROFILE)
        .add_file(ENTRY_MANIFEST, ENTRY_MANIFEST_TEXT)
        .add_file(
            "/fixture-b/library/src/main/module.json5",
            "{\n  \"name\": \"library\",\n  \"srcEntry\": \"./ets/Lib.ets\"\n}\n",
        )
        .add_file(
            "/fixture-b/entry/oh-package.json5",
            "{\n  \"name\": \"entry\"\n}\n",
        )
        .add_file(
            "/fixture-b/library/oh-package.json5",
            "{\n  \"name\": \"library\"\n}\n",
        )
        .add_file(ENTRY_ETS, ENTRY_PAGE)
        .add_file(SECOND_ETS, SECOND_PAGE)
        .add_file(LIBRARY_ETS, LIBRARY_PAGE)
        .add_file(ENTRY_BASE, ENTRY_BASE_TEXT)
        .add_file(ENTRY_DARK, ENTRY_DARK_TEXT)
        .add_file(LIBRARY_BASE, LIBRARY_BASE_TEXT)
        .add_file(APP_BASE, APP_BASE_TEXT)
        .add_file(ENTRY_PROFILE, ROUTER_MAP_TEXT)
        .add_file(NOTES, NOTES_TEXT);
    Arc::new(io)
}

fn host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io);
    host.preload_project();
    host
}

/// The UTF-16 position of a byte offset, the way the protocol counts columns.
fn position(text: &str, byte: usize) -> lsp_types::Position {
    let line_start = text[..byte].rfind('\n').map(|index| index + 1).unwrap_or(0);
    let line = text[..byte].matches('\n').count() as u32;
    lsp_types::Position {
        line,
        character: text[line_start..byte].encode_utf16().count() as u32,
    }
}

/// The caret just after the first `needle` in `text`.
fn caret_after(text: &str, needle: &str) -> lsp_types::Position {
    position(
        text,
        text.find(needle).expect("the reference") + needle.len(),
    )
}

/// The LSP range covering `len` bytes from `start` in `text`.
fn range_at(text: &str, start: usize, len: usize) -> lsp_types::Range {
    lsp_types::Range::new(position(text, start), position(text, start + len))
}

/// The LSP range of the first declared `name` value in an element text.
fn name_range(text: &str, name: &str) -> lsp_types::Range {
    let spelling = format!("\"{name}\"");
    let start = text.find(&spelling).expect("the declared name") + 1;
    range_at(text, start, name.len())
}

/// The LSP range of the first `$r('app.string.title')` name segment.
fn ets_use_range(text: &str) -> lsp_types::Range {
    let start = text.find("app.string.title").expect("the reference") + "app.string.".len();
    range_at(text, start, "title".len())
}

/// The LSP range of the `name` segment of the first `$string:title` value.
fn title_reference_range(text: &str) -> lsp_types::Range {
    let start = text.find("$string:title").expect("the reference") + "$string:".len();
    range_at(text, start, "title".len())
}

fn open_source(host: &mut AnalysisHost, uri: &str, text: &str) {
    host.open_document(Document::from_lsp(uri, "ets", 1, text));
}

fn open_config(host: &mut AnalysisHost, uri: &str, path: &Path, text: &str) {
    host.open_document(Document::from_path(uri, path, 1, text));
}

fn references(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    include_declaration: bool,
) -> Vec<lsp_types::Location> {
    resource::resource_references(snapshot, uri, position, include_declaration)
        .expect("the caret is an app resource")
        .into_iter()
        .map(|location| lsp_types::Location {
            uri: location.uri,
            range: location.range,
        })
        .collect()
}

fn rename(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    new_name: &str,
) -> Result<Option<lsp_types::WorkspaceEdit>, RenameError> {
    routing::document_rename(
        snapshot,
        &lsp_types::RenameParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri.parse().expect("a URI"),
                },
                position,
            },
            new_name: new_name.to_string(),
            work_done_progress_params: Default::default(),
        },
        None,
    )
}

/// The `(uri, range)` pairs of a rename answer, sorted for comparison.
fn edits(edit: &lsp_types::WorkspaceEdit) -> Vec<(String, lsp_types::Range)> {
    let mut edits: Vec<(String, lsp_types::Range)> = edit
        .changes
        .as_ref()
        .expect("a changes edit")
        .iter()
        .flat_map(|(uri, edits)| {
            edits
                .iter()
                .map(move |edit| (uri.as_str().to_string(), edit.range))
        })
        .collect();
    edits.sort_by_key(|(uri, range)| {
        (
            uri.clone(),
            range.start.line,
            range.start.character,
            range.end.line,
            range.end.character,
        )
    });
    edits
}

/// `(uri, line, character)` per location, for readable comparisons.
fn located(locations: &[lsp_types::Location]) -> Vec<(String, u32, u32)> {
    locations
        .iter()
        .map(|location| {
            (
                location.uri.as_str().to_string(),
                location.range.start.line,
                location.range.start.character,
            )
        })
        .collect()
}

fn refusal_message(result: Result<Option<lsp_types::WorkspaceEdit>, RenameError>) -> String {
    match result {
        Err(RenameError::IncompleteProject(IncompleteProject(message)))
        | Err(RenameError::Invalid(arkts_lsp::features::rename::InvalidRename(message))) => message,
        Ok(_) => panic!("expected a refusal, got an edit"),
    }
}

// ------------------------------------------------------------------- success

/// From an ETS `$r` caret, references name both qualifier variants of the
/// owning scope and every static use that resolves to it, and rename rewrites
/// exactly those name segments — including the config uses in the module
/// manifest and the profile payload the client never opened.
#[test]
fn an_ets_caret_enumerates_variants_and_ets_and_config_uses() {
    let io = io();
    let mut host = host(io.clone());
    open_source(&mut host, ENTRY_URI, ENTRY_PAGE);
    let snapshot = host.snapshot();
    io.clear_log();

    let caret = caret_after(ENTRY_PAGE, "app.string.title");
    let locations = references(&snapshot, ENTRY_URI, caret, true);
    let expected = vec![
        (
            path_uri(ENTRY_BASE),
            name_range(ENTRY_BASE_TEXT, "title").start.line,
            name_range(ENTRY_BASE_TEXT, "title").start.character,
        ),
        (
            path_uri(ENTRY_DARK),
            name_range(ENTRY_DARK_TEXT, "title").start.line,
            name_range(ENTRY_DARK_TEXT, "title").start.character,
        ),
        (
            ENTRY_URI.to_string(),
            ets_use_range(ENTRY_PAGE).start.line,
            ets_use_range(ENTRY_PAGE).start.character,
        ),
        (
            path_uri(ENTRY_MANIFEST),
            title_reference_range(ENTRY_MANIFEST_TEXT).start.line,
            title_reference_range(ENTRY_MANIFEST_TEXT).start.character,
        ),
        (
            path_uri(ENTRY_PROFILE),
            title_reference_range(ROUTER_MAP_TEXT).start.line,
            title_reference_range(ROUTER_MAP_TEXT).start.character,
        ),
    ];
    assert_eq!(located(&locations), expected, "references: {locations:?}");

    // The uses alone, in the protocol's order: by file and position.
    let uses = references(&snapshot, ENTRY_URI, caret, false);
    assert_eq!(uses.len(), 3, "the two config uses and the ETS use");
    assert!(
        uses.iter()
            .all(|location| !location.uri.as_str().ends_with("/element/string.json")),
        "no declaration in the uses-only answer"
    );

    let edit = rename(&snapshot, ENTRY_URI, caret, "renamed")
        .expect("the rename is answerable")
        .expect("the identity resolves");
    let mut expected_edits: Vec<(String, lsp_types::Range)> = vec![
        (path_uri(ENTRY_BASE), name_range(ENTRY_BASE_TEXT, "title")),
        (path_uri(ENTRY_DARK), name_range(ENTRY_DARK_TEXT, "title")),
        (
            path_uri(ENTRY_MANIFEST),
            title_reference_range(ENTRY_MANIFEST_TEXT),
        ),
        (
            path_uri(ENTRY_PROFILE),
            title_reference_range(ROUTER_MAP_TEXT),
        ),
        (ENTRY_URI.to_string(), ets_use_range(ENTRY_PAGE)),
    ];
    expected_edits.sort_by_key(|(uri, range)| {
        (
            uri.clone(),
            range.start.line,
            range.start.character,
            range.end.line,
            range.end.character,
        )
    });
    assert_eq!(edits(&edit), expected_edits, "rename: {edit:?}");

    assert_eq!(snapshot.provider_reads(), 0, "the answer reads nothing");
    assert_eq!(io.read_count(), 0, "the answer reads nothing");
}

/// From an element declaration's own `name`, the same identity answers its
/// uses; `prepareRename` advertises the name token a rename rewrites.
#[test]
fn a_declaration_caret_answers_the_same_uses_and_advertises_its_name() {
    let io = io();
    let mut host = host(io.clone());
    open_config(
        &mut host,
        ENTRY_BASE_URI,
        Path::new(ENTRY_BASE),
        ENTRY_BASE_TEXT,
    );
    let snapshot = host.snapshot();
    io.clear_log();

    let declared = name_range(ENTRY_BASE_TEXT, "title");
    let caret = lsp_types::Position::new(declared.start.line, declared.start.character + 1);
    let locations = references(&snapshot, ENTRY_BASE_URI, caret, true);
    assert!(
        locations
            .iter()
            .any(|location| location.uri.as_str() == ENTRY_URI),
        "the ETS use is enumerated from the declaration side: {locations:?}"
    );
    assert!(
        locations
            .iter()
            .any(|location| location.uri.as_str().ends_with("/profile/router_map.json")),
        "the closed config use is enumerated too: {locations:?}"
    );

    let prepared =
        resource::resource_prepare_rename(&snapshot, ENTRY_BASE_URI, caret).expect("advertised");
    assert_eq!(
        prepared,
        lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: declared,
            placeholder: "title".to_string(),
        }
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

/// The same name in a dependency module is a different identity: renaming the
/// library's `title` rewrites the library's declaration and use only, never the
/// entry module's shadowing declaration or the application's.
#[test]
fn a_shadowed_dependency_identity_keeps_its_own_uses() {
    let io = io();
    let mut host = host(io.clone());
    open_source(&mut host, LIBRARY_URI, LIBRARY_PAGE);
    let snapshot = host.snapshot();
    io.clear_log();

    let caret = caret_after(LIBRARY_PAGE, "app.string.title");
    let edit = rename(&snapshot, LIBRARY_URI, caret, "library_title")
        .expect("the rename is answerable")
        .expect("the identity resolves");
    let mut touched: Vec<String> = edits(&edit).into_iter().map(|(uri, _)| uri).collect();
    touched.sort();
    let mut expected = vec![path_uri(LIBRARY_BASE), LIBRARY_URI.to_string()];
    expected.sort();
    assert_eq!(
        touched, expected,
        "the library's own declaration and use, nothing shadowed or shadowing"
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

// ------------------------------------------------------------------ boundary

/// Renaming onto a name the owning scope already declares is refused: the edit
/// would merge two identities.
#[test]
fn a_same_scope_conflict_refuses_with_the_resource_message() {
    let io = io();
    let mut host = host(io);
    open_source(&mut host, ENTRY_URI, ENTRY_PAGE);
    let snapshot = host.snapshot();
    let caret = caret_after(ENTRY_PAGE, "app.string.title");
    let message = refusal_message(rename(&snapshot, ENTRY_URI, caret, "only_entry"));
    assert!(
        message.contains("would merge two identities")
            && message.contains("already declares 'only_entry'"),
        "{message}"
    );
    assert_eq!(
        resource::resource_prepare_rename(&snapshot, ENTRY_URI, caret),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: ets_use_range(ENTRY_PAGE),
            placeholder: "title".to_string(),
        }),
        "prepareRename advertises the name even though this target name would conflict"
    );
}

/// A line carrying CJK and an emoji before the literal projects UTF-16 columns,
/// not bytes.
#[test]
fn a_unicode_line_projects_utf16_columns() {
    let io = io();
    let mut host = host(io);
    let text = "const 标题 = '😀'; const t = $r('app.string.title');\n";
    open_source(&mut host, ENTRY_URI, text);
    let snapshot = host.snapshot();
    // The carets: only the real call (the second spelling) is a reference.
    let real = text.rfind("app.string.title").expect("the real call");
    let caret = position(text, real + "app.string.title".len());
    let edit = rename(&snapshot, ENTRY_URI, caret, "renamed")
        .expect("the rename is answerable")
        .expect("the identity resolves");
    let own = edits(&edit)
        .into_iter()
        .find(|(uri, _)| uri == ENTRY_URI)
        .expect("the ETS use is edited");
    let start = text.find("title')").expect("the name segment");
    assert_eq!(
        own.1,
        lsp_types::Range::new(position(text, start), position(text, start + "title".len()))
    );
    let prefix = &text[..start];
    assert!(
        prefix.encode_utf16().count() < prefix.len(),
        "the fixture line is genuinely wider in bytes than in UTF-16 code units"
    );
    assert_eq!(
        own.1.start.character as usize,
        prefix.encode_utf16().count(),
        "the column is counted in UTF-16 code units"
    );
}

/// A caret on a configuration `$string:name` value is the same identity as the
/// ETS `$r` caret: references and rename answer through the configuration
/// route too.
#[test]
fn a_config_reference_caret_answers_the_same_identity() {
    let io = io();
    let mut host = host(io.clone());
    open_config(
        &mut host,
        "file:///fixture-b/entry/src/main/module.json5",
        Path::new(ENTRY_MANIFEST),
        ENTRY_MANIFEST_TEXT,
    );
    let snapshot = host.snapshot();
    io.clear_log();

    let caret = position(
        ENTRY_MANIFEST_TEXT,
        ENTRY_MANIFEST_TEXT
            .find("$string:title")
            .expect("the reference")
            + "$string:".len()
            + 2,
    );
    let locations = references(
        &snapshot,
        "file:///fixture-b/entry/src/main/module.json5",
        caret,
        true,
    );
    assert!(
        locations
            .iter()
            .any(|location| location.uri.as_str() == ENTRY_URI),
        "the ETS use is enumerated from a config caret: {locations:?}"
    );
    let edit = rename(
        &snapshot,
        "file:///fixture-b/entry/src/main/module.json5",
        caret,
        "renamed",
    )
    .expect("the config route answers the resource rename")
    .expect("the identity resolves");
    assert!(
        edits(&edit)
            .iter()
            .any(|(file, _)| file == &path_uri(ENTRY_BASE)),
        "the declaration is rewritten from a config caret"
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

/// A half-written JSON5 document still spells a `$type:name` use, and the
/// reference is enumerated: the tolerant tree is the source of the use, not
/// the document's semantic parse.
#[test]
fn an_incomplete_json5_use_is_still_enumerated() {
    let io = io();
    let mut host = host(io.clone());
    let incomplete = "{\n  \"routerMap\": [\n    { \"name\": \"$string:title\" }\n";
    io.set_text(ENTRY_PROFILE, incomplete);
    host.apply_watched_changes(&[WatchedChange::new(
        PathBuf::from(ENTRY_PROFILE),
        WatchedChangeKind::Changed,
    )]);
    open_source(&mut host, ENTRY_URI, ENTRY_PAGE);
    let snapshot = host.snapshot();
    let caret = caret_after(ENTRY_PAGE, "app.string.title");
    let uses = references(&snapshot, ENTRY_URI, caret, false);
    assert!(
        uses.iter()
            .any(|location| location.uri.as_str() == path_uri(ENTRY_PROFILE)),
        "the incomplete document's use is enumerated: {uses:?}"
    );
}

// ------------------------------------------------------------------- failure

/// An undeclared identity has no occurrences and no edit: references answer
/// empty and rename refuses instead of inventing a plan.
#[test]
fn an_undeclared_identity_lists_nothing_and_refuses() {
    let io = io();
    let mut host = host(io);
    let text = "export const missing = $r('app.string.absent');\n";
    open_source(&mut host, ENTRY_URI, text);
    let snapshot = host.snapshot();
    let caret = caret_after(text, "app.string.absent");
    assert_eq!(
        references(&snapshot, ENTRY_URI, caret, true),
        Vec::new(),
        "nothing visible declares the identity"
    );
    assert_eq!(
        resource::resource_prepare_rename(&snapshot, ENTRY_URI, caret),
        None,
        "there is nothing to advertise"
    );
    let message = refusal_message(rename(&snapshot, ENTRY_URI, caret, "renamed"));
    assert!(
        message.contains("no resource visible from this document declares it"),
        "{message}"
    );
}

/// A dynamic `$r` call whose static prefix could spell the identity makes the
/// edit set unprovable: the rename refuses and names the call.
#[test]
fn a_dynamic_call_that_could_spell_the_identity_refuses_the_rename() {
    let io = io();
    let mut host = host(io);
    let text = "export const value = $r(`app.string.${name}`);\n";
    open_source(&mut host, ENTRY_URI, ENTRY_PAGE);
    open_source(&mut host, SECOND_URI, text);
    let snapshot = host.snapshot();
    let caret = caret_after(ENTRY_PAGE, "app.string.title");
    let message = refusal_message(rename(&snapshot, ENTRY_URI, caret, "renamed"));
    assert!(
        message.contains("dynamic $r call") && message.contains("could evaluate"),
        "{message}"
    );
}

/// A rename into an invalid resource name is the protocol's invalid-params
/// refusal, before any edit is planned.
#[test]
fn an_invalid_new_name_is_an_invalid_request() {
    let io = io();
    let mut host = host(io);
    open_source(&mut host, ENTRY_URI, ENTRY_PAGE);
    let snapshot = host.snapshot();
    let caret = caret_after(ENTRY_PAGE, "app.string.title");
    assert!(matches!(
        rename(&snapshot, ENTRY_URI, caret, "1bad"),
        Err(RenameError::Invalid(_))
    ));
}

// ------------------------------------------------ dynamic expressions

/// A `$r` argument that is not one string literal is opaque: `'app.string.' +
/// suffix`, `'app.string.title'.toString()` and `'app.string.title' as string`
/// can all evaluate to the identity, so a rename must refuse as dynamic rather
/// than rewrite the static uses and leave the expression behind.
#[test]
fn an_expression_argument_is_a_dynamic_reference() {
    let shapes = [
        "export const value = $r('app.string.' + suffix);\n",
        "export const value = $r('app.string.title'.toString());\n",
        "export const value = $r('app.string.title' as string);\n",
    ];
    for (index, shape) in shapes.iter().enumerate() {
        let io = io();
        let mut host = host(io);
        let dynamic_uri = format!("file:///fixture-b/entry/src/main/ets/pages/Dynamic{index}.ets");
        open_source(&mut host, ENTRY_URI, ENTRY_PAGE);
        open_source(&mut host, &dynamic_uri, shape);
        let snapshot = host.snapshot();
        let caret = caret_after(ENTRY_PAGE, "app.string.title");
        let message = refusal_message(rename(&snapshot, ENTRY_URI, caret, "renamed"));
        assert!(
            message.contains("dynamic $r call") && message.contains("could evaluate"),
            "{shape}: {message}"
        );
        // The open expression is not a static reference either: a caret on it
        // names no app resource (`id()` is only `Some` for a static literal).
        let dynamic_caret = position(shape, shape.find("app.string").unwrap() + 2);
        assert_eq!(
            resource::resource_references(&snapshot, &dynamic_uri, dynamic_caret, true),
            None,
            "{shape}: an expression caret is not a static resource caret"
        );
    }
}

/// A configuration document outside `carries_references`' roles is not claimed:
/// its caret is not a resource caret, `prepareRename` advertises nothing, and a
/// rename neither edits it nor returns a partial plan for it.
#[test]
fn a_caret_in_a_role_that_carries_no_references_is_not_claimed() {
    let io = io();
    let mut host = host(io);
    open_config(&mut host, NOTES_URI, Path::new(NOTES), NOTES_TEXT);
    let snapshot = host.snapshot();
    let caret = position(NOTES_TEXT, NOTES_TEXT.find("title").unwrap() + 1);

    assert_eq!(
        resource::resource_prepare_rename(&snapshot, NOTES_URI, caret),
        None,
        "an Unknown-role document's caret is not advertised"
    );
    assert_eq!(
        resource::resource_references(&snapshot, NOTES_URI, caret, true),
        None,
        "and it is not enumerated either"
    );
    assert_eq!(
        rename(&snapshot, NOTES_URI, caret, "renamed"),
        Ok(None),
        "the navigation half has no ArkTS edit for a configuration document"
    );
}

/// A real open-document overlay: `change` rewrites the buffer, the next
/// snapshot drops the withdrawn `$r` occurrence, and the earlier snapshot keeps
/// its own answer.
#[test]
fn an_open_document_overlay_withdraws_the_old_occurrence() {
    let io = io();
    let mut host = host(io.clone());
    host.open_document(Document::from_lsp(ENTRY_URI, "ets", 1, TWO_USE_PAGE));
    let before = host.snapshot();
    let caret = caret_after(TWO_USE_PAGE, "app.string.title");
    io.clear_log();
    let before_uses = references(&before, ENTRY_URI, caret, false)
        .into_iter()
        .filter(|location| location.uri.as_str() == ENTRY_URI)
        .count();
    assert_eq!(
        before_uses, 2,
        "the opened buffer spells the identity twice"
    );

    host.change(
        ENTRY_URI,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: ENTRY_PAGE.to_string(),
        }],
    )
    .expect("the overlay replacement applies");
    let after = host.snapshot();
    io.clear_log();
    let after_caret = caret_after(ENTRY_PAGE, "app.string.title");
    let after_uses = references(&after, ENTRY_URI, after_caret, false)
        .into_iter()
        .filter(|location| location.uri.as_str() == ENTRY_URI)
        .count();
    assert_eq!(after_uses, 1, "the withdrawn use is gone");
    let before_again = references(&before, ENTRY_URI, caret, false)
        .into_iter()
        .filter(|location| location.uri.as_str() == ENTRY_URI)
        .count();
    assert_eq!(
        before_again, 2,
        "the earlier snapshot keeps its own occurrence table"
    );
    assert_eq!(io.read_count(), 0, "neither answer reads the provider");
}

/// An empty document and an empty `$r` argument name no resource; neither
/// answer invents one.
#[test]
fn empty_input_and_an_empty_reference_name_no_resource() {
    let io = io();
    let mut host = host(io);
    open_source(&mut host, ENTRY_URI, "");
    let snapshot = host.snapshot();
    let empty_caret = lsp_types::Position::new(0, 0);
    assert_eq!(
        resource::resource_references(&snapshot, ENTRY_URI, empty_caret, true),
        None
    );
    assert_eq!(
        resource::resource_prepare_rename(&snapshot, ENTRY_URI, empty_caret),
        None
    );
    assert_eq!(
        rename(&snapshot, ENTRY_URI, empty_caret, "renamed"),
        Ok(None)
    );

    let text = "export const value = $r('');\n";
    open_source(&mut host, ENTRY_URI, text);
    let snapshot = host.snapshot();
    let caret = position(text, text.find("''").expect("the empty literal") + 1);
    assert_eq!(
        resource::resource_references(&snapshot, ENTRY_URI, caret, true),
        None,
        "an empty spelling is not a resource caret"
    );
    assert_eq!(rename(&snapshot, ENTRY_URI, caret, "renamed"), Ok(None));
}

/// A `$r` spelling inside a comment is not a call node: it contributes no use
/// and no edit.
#[test]
fn a_commented_dollar_r_is_not_an_occurrence() {
    let io = io();
    let mut host = host(io);
    let text = "// $r('app.string.title')\nexport const value = $r('app.string.title');\n";
    open_source(&mut host, ENTRY_URI, text);
    let snapshot = host.snapshot();
    // The carets: only the real call (the second spelling) is a reference.
    let real = text.rfind("app.string.title").expect("the real call");
    let caret = position(text, real + "app.string.title".len());
    let edit = rename(&snapshot, ENTRY_URI, caret, "renamed")
        .expect("the rename is answerable")
        .expect("the identity resolves");
    let own = edits(&edit)
        .into_iter()
        .find(|(uri, _)| uri == ENTRY_URI)
        .expect("the real call is edited");
    assert_eq!(
        own.1,
        lsp_types::Range::new(
            position(
                text,
                text.rfind("app.string.title").unwrap() + "app.string.".len()
            ),
            position(
                text,
                text.rfind("app.string.title").unwrap() + "app.string.".len() + "title".len()
            )
        ),
        "only the real call's name segment is rewritten"
    );
    assert_eq!(
        edits(&edit)
            .into_iter()
            .filter(|(uri, _)| uri == ENTRY_URI)
            .count(),
        1,
        "the comment contributes no edit"
    );
}

// ------------------------------------------------------------------- cleanup

/// An overlay edit drops the occurrence the newer text no longer spells, and a
/// watched deletion drops a closed document's uses from the next snapshot.
#[test]
fn an_overlay_edit_and_a_watched_deletion_drop_old_occurrences() {
    let io = io();
    let mut host = host(io.clone());
    open_source(&mut host, ENTRY_URI, ENTRY_PAGE);
    let before = host.snapshot();
    let caret = caret_after(ENTRY_PAGE, "app.string.title");
    let uses_before = references(&before, ENTRY_URI, caret, false);
    assert!(
        uses_before
            .iter()
            .any(|location| location.uri.as_str() == path_uri(ENTRY_PROFILE)),
        "the closed profile payload is a use: {uses_before:?}"
    );

    // The profile payload stops spelling the identity: its use must disappear.
    let replacement = "{\n  \"routerMap\": [\n    { \"name\": \"untitled\" }\n  ]\n}\n";
    io.set_text(ENTRY_PROFILE, replacement);
    host.apply_watched_changes(&[WatchedChange::new(
        PathBuf::from(ENTRY_PROFILE),
        WatchedChangeKind::Changed,
    )]);
    let after = host.snapshot();
    let uses_after = references(&after, ENTRY_URI, caret, false);
    assert!(
        !uses_after
            .iter()
            .any(|location| location.uri.as_str() == path_uri(ENTRY_PROFILE)),
        "the withdrawn use is gone: {uses_after:?}"
    );
    assert!(
        uses_before
            .iter()
            .any(|location| location.uri.as_str() == path_uri(ENTRY_PROFILE)),
        "the earlier snapshot keeps its own answer"
    );

    // A deleted declaration file is withdrawn with the same atomicity.
    io.remove(ENTRY_DARK);
    host.apply_watched_changes(&[WatchedChange::new(
        PathBuf::from(ENTRY_DARK),
        WatchedChangeKind::Deleted,
    )]);
    let after_delete = host.snapshot();
    let declarations = references(&after_delete, ENTRY_URI, caret, true);
    assert!(
        !declarations
            .iter()
            .any(|location| location.uri.as_str() == path_uri(ENTRY_DARK)),
        "the deleted qualifier variant is gone: {declarations:?}"
    );
}
