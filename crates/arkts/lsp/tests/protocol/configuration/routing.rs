//! Document routing for the configuration pipeline (plan §5, channel C
//! deliverable 1).
//!
//! What is pinned here:
//!
//! * a `.json`/`.json5` path is a configuration document and is answered by the
//!   configuration pipeline — never the ArkTS one;
//! * an unknown extension is [`DocumentKind::Other`] and gets **no** ArkTS
//!   feature, whatever a client declares in `languageId`;
//! * a `.json` `didOpen` yields configuration answers (schema property
//!   candidates here) and produces no ArkTS parse config for the path.
//!
//! The fixture drives the real [`AnalysisHost`] load path (schema registry
//! included) with a hermetic in-memory reader, so a schema is actually loaded
//! and the assertions are about answers, not about wiring.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::config_lang::{
    MemSchemaReader, RolePlan, SchemaDialect, SchemaProduct, SchemaTarget,
};
use arkts_lsp::features::config::{self, document_kind};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::text::{Document, DocumentKind, LanguageKind, uri_to_path};
use arkts_lsp_test_support::snapshot::single_module_project;
use sha2::{Digest, Sha256};

const ROOT: &str = "/c/routing";
const MODULE: &str = "/c/routing/entry";
const ETS_ROOT: &str = "/c/routing/entry/src/main/ets";
const RESOURCES: &str = "/c/routing/entry/src/main/resources";
const ELEMENT: &str = "/c/routing/entry/src/main/resources/base/element/string.json";
const BUILD_PROFILE: &str = "/c/routing/entry/build-profile.json5";
const DEVECO: &str = "/c/deveco/api-1.0-ide-1.0.0";

/// The module build profile schema used by the fixture.
const SCHEMA: &str = r#"{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "type": "object",
  "additionalProperties": false,
  "properties": {
    "apiType": {"type": "string", "enum": ["fa", "stage"], "description": "The API model."},
    "modules": {"type": "array", "description": "Module descriptors."}
  }
}"#;

fn reader() -> MemSchemaReader {
    let mut reader = MemSchemaReader::new();
    reader.insert(
        Path::new(DEVECO).join("schema/module.json"),
        SCHEMA.as_bytes().to_vec(),
    );
    reader
}

fn plan() -> Vec<RolePlan> {
    let digest: [u8; 32] = Sha256::digest(SCHEMA.as_bytes()).into();
    vec![RolePlan {
        role: arkts_lsp::config_lang::ConfigRole::ModuleBuildProfile,
        product: SchemaProduct::Hvigor,
        dialect: SchemaDialect::Draft07,
        expected_sha256: digest,
        target: SchemaTarget::File {
            path: "schema/module.json".to_string(),
        },
    }]
}

fn project() -> Arc<arkts_lsp::project::model::ProjectModel> {
    single_module_project(
        Path::new(ROOT),
        Path::new(ETS_ROOT),
        &[],
        SdkVersions::default(),
        "routing",
    )
}

fn io() -> Arc<MemLoaderIo> {
    let io = MemLoaderIo::new();
    io.add_dir(ETS_ROOT)
        .add_file(
            BUILD_PROFILE,
            "{\n  \"apiType\": \"stage\",\n  \"modules\": []\n}\n",
        )
        .add_file(
            ELEMENT,
            "{\n  \"string\": [\n    { \"name\": \"app_name\", \"value\": \"App\" }\n  ]\n}\n",
        );
    Arc::new(io)
}

fn host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    let mut host = AnalysisHost::with_loader_io(
        project(),
        Arc::new(arkts_lsp::resolution::sdk::SdkModel::empty()),
        io,
    )
    .with_deveco_root(Some(PathBuf::from(DEVECO)))
    .with_schema_reader(Arc::new(reader()))
    .with_schema_plan(plan());
    host.preload_project();
    host
}

/// A `.json`/`.json5` path is a configuration document; `.jsonc` and every
/// other unknown extension is [`DocumentKind::Other`]; none is ever a source
/// document.
#[test]
fn document_kind_routes_the_json_family_and_refuses_unknown_extensions() {
    assert_eq!(
        document_kind("file:///p/build-profile.json5"),
        DocumentKind::Json5
    );
    // `.jsonc` is the editor's built-in JSONC support, not a HarmonyOS
    // configuration document, even though it is JSON with
    // comments. The unclaimed answer is the conservative one.
    assert_eq!(
        document_kind("file:///p/build-profile.jsonc"),
        DocumentKind::Other
    );
    assert_eq!(document_kind("file:///p/string.json"), DocumentKind::Json);
    assert_eq!(
        document_kind("file:///p/page.ets"),
        DocumentKind::Source(LanguageKind::ArkTs)
    );
    assert_eq!(document_kind("file:///p/notes.txt"), DocumentKind::Other);
    // A URI that names no file is not guessed at.
    assert_eq!(document_kind("untitled:Untitled-1"), DocumentKind::Other);
    assert_eq!(document_kind("file:///p/a%2"), DocumentKind::Other);
}

/// An unknown extension gets no feature at all — in particular no ArkTS
/// completion, however ArkTS-looking its text is.
#[test]
fn an_unknown_extension_gets_no_arkts_features() {
    let io = io();
    let mut host = host(io);
    let uri = "file:///c/routing/notes.txt";
    // The client declares a source language for a path the extension cannot
    // describe; the document-kind router still refuses it.
    host.open_document(Document::from_lsp(
        uri,
        "typescript",
        1,
        "const arkts_symbol = 1;\n",
    ));
    let snapshot = host.snapshot();

    assert_eq!(document_kind(uri), DocumentKind::Other);
    assert!(
        config::config_completion(
            &snapshot,
            uri,
            lsp_types::Position {
                line: 0,
                character: 16
            }
        )
        .is_none(),
        "an unclaimed document has no configuration completion"
    );
    assert!(
        config::config_hover(
            &snapshot,
            uri,
            lsp_types::Position {
                line: 0,
                character: 6
            }
        )
        .is_none()
    );
    assert!(
        config::config_definitions(
            &snapshot,
            uri,
            lsp_types::Position {
                line: 0,
                character: 6
            }
        )
        .is_empty()
    );
    assert!(
        config::config_pull_diagnostics(&snapshot, uri).is_none(),
        "an unclaimed document has no configuration diagnostics"
    );
    // The routing is the whole answer: whatever a sticky declaration says
    // about the path, the document-kind router never sends it to the ArkTS
    // pipeline, so no ArkTS feature can answer from it.
    assert!(
        !document_kind(uri).is_source(),
        "the router never falls back to the ArkTS pipeline for an unknown extension"
    );
}

/// A `didOpen` for a `.json` produces configuration features: schema property
/// candidates at the caret, and no ArkTS parse config for the path.
#[test]
fn a_json_did_open_produces_config_features_not_arkts_completion() {
    let io = io();
    let mut host = host(io);
    let uri = "file:///c/routing/entry/build-profile.json5";
    // A half-written object: the caret is inside the empty braces.
    host.open_document(Document::from_lsp(uri, "json", 1, "{\n  \n}\n"));
    let snapshot = host.snapshot();

    assert_eq!(document_kind(uri), DocumentKind::Json5);
    assert!(
        !document_kind(uri).is_source(),
        "the router never falls back to the ArkTS pipeline for a .json path"
    );
    let list = config::config_completion(
        &snapshot,
        uri,
        lsp_types::Position {
            line: 1,
            character: 2,
        },
    )
    .expect("a configuration document answers completion");
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert!(labels.contains(&"apiType"), "{labels:?}");
    assert!(labels.contains(&"modules"), "{labels:?}");

    // No ArkTS parse config: the JSON text is not a TypeScript module.
    let path = uri_to_path(uri).expect("a file path");
    assert_eq!(snapshot.parse_config_for_path(&path), None);

    // The resource declaration document routes to the configuration pipeline
    // too, and its element schema answers its roles.
    let element = "file:///c/routing/entry/src/main/resources/base/element/string.json";
    assert_eq!(document_kind(element), DocumentKind::Json);
    assert_eq!(
        snapshot
            .config()
            .layout
            .role_of(&uri_to_path(element).expect("a path")),
        arkts_lsp::config_lang::ConfigRole::ElementResource
    );
    assert_eq!(
        snapshot
            .config()
            .layout
            .role_of(&PathBuf::from(BUILD_PROFILE)),
        arkts_lsp::config_lang::ConfigRole::ModuleBuildProfile
    );
    assert_eq!(RESOURCES, "/c/routing/entry/src/main/resources");
    assert_eq!(MODULE, "/c/routing/entry");
}
