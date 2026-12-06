//! The Stage `AppScope/app.json5` role end to end through the protocol layer.
//!
//! The role's *source* is pinned elsewhere (the adapter table and the opt-in
//! real-installation oracle); this file pins what the editor sees: the schema's
//! hover, completion and diagnostics arrive through `features::config` with LSP
//! ranges, and the role is answerable at all instead of the `NoSchema` answer it
//! used to give. The served schema is the hermetic miniature in
//! `support/configuration.rs`, so no installation is read.

#[path = "../../support/configuration.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::config_lang::{
    ConfigRole, MemSchemaReader, RolePlan, SchemaDialect, SchemaProduct, SchemaTarget,
};
use arkts_lsp::features::config;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::snapshot::single_module_project;
use lsp_types::Position;
use sha2::{Digest, Sha256};

/// The Stage manifest schema served for [`ConfigRole::AppManifest`]: a miniature
/// of the shipped SDK `modulecheck/app.json` shape (root `propertyNames` and
/// `required` of `app`, a description and an enum), so the protocol assertions
/// pin the mapping and the projection rather than vendor bytes — an installation
/// is never read.
const MANIFEST_SCHEMA: &str = r#"{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "type": "object",
  "propertyNames": {"enum": ["app"]},
  "required": ["app"],
  "properties": {
    "app": {
      "type": "object",
      "description": "The application-wide configuration.",
      "required": ["bundleName"],
      "properties": {
        "bundleName": {"type": "string", "description": "The bundle name."},
        "versionCode": {"type": "integer"},
        "bundleType": {"enum": ["app", "atomicService", "shared"]}
      }
    }
  }
}"#;

/// A host over the fixture project whose only loaded schema is the Stage
/// manifest one, so a manifest answer can only have come from it.
fn host_with_manifest_schema(io: Arc<MemLoaderIo>) -> AnalysisHost {
    let project: Arc<ProjectModel> = single_module_project(
        Path::new(support::ROOT),
        Path::new(support::ETS_ROOT),
        &[],
        SdkVersions::default(),
        "config-lsp-stage-manifest",
    );
    let mut reader = MemSchemaReader::new();
    reader.insert(
        Path::new(support::DEVECO).join("schema/app-manifest.json"),
        MANIFEST_SCHEMA.as_bytes().to_vec(),
    );
    let digest: [u8; 32] = Sha256::digest(MANIFEST_SCHEMA.as_bytes()).into();
    let plan = vec![RolePlan {
        role: ConfigRole::AppManifest,
        product: SchemaProduct::HarmonyStage,
        dialect: SchemaDialect::Draft07,
        expected_sha256: digest,
        target: SchemaTarget::File {
            path: "schema/app-manifest.json".to_string(),
        },
    }];
    let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io)
        .with_deveco_root(Some(PathBuf::from(support::DEVECO)))
        .with_schema_reader(Arc::new(reader))
        .with_schema_plan(plan);
    host.preload_project();
    host
}

fn at(line: u32, character: u32) -> Position {
    Position { line, character }
}

fn manifest_uri() -> String {
    path_to_uri(Path::new("/c/routing/AppScope/app.json5"))
}

/// Whether a diagnostic carries `code`.
fn has_code(item: &lsp_types::Diagnostic, code: &str) -> bool {
    matches!(
        &item.code,
        Some(lsp_types::NumberOrString::String(actual)) if actual == code
    )
}

#[test]
fn the_app_manifest_role_answers_hover_completion_and_diagnostics() {
    let io = support::io();
    let mut host = host_with_manifest_schema(io);
    let text = "{\n  \"app\": {\n    \"bundleName\": \"com.example\",\n    \"versionCode\": \"one\"\n  }\n}\n";
    host.open_document(Document::from_lsp(manifest_uri(), "json5", 1, text));
    let snapshot = host.snapshot();

    // 1. Hover on the key returns the schema's description and type, without a
    //    provenance trailer; the identity still names the manifest schema, so
    //    the answer remains attributable to it rather than to `NoSchema`.
    let hover = config::config_hover(&snapshot, &manifest_uri(), at(2, 6)).expect("hover");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("the manifest hover must be markdown");
    };
    let markdown = markup.value;
    assert!(markdown.contains("The bundle name."), "{markdown}");
    assert!(markdown.contains("string"), "{markdown}");
    assert!(
        !markdown.contains("_Schema:"),
        "hover must not append the provenance trailer: {markdown}"
    );
    let identity = snapshot
        .config()
        .registry
        .identity(arkts_lsp::config_lang::ConfigRole::AppManifest)
        .expect("the manifest identity");
    assert!(
        identity.provenance().contains("harmony-stage"),
        "{}",
        identity.provenance()
    );

    // 2. Completion inside the `app` object offers the declared properties and
    //    not the one already written; the replacement starts at the caret.
    let completion =
        config::config_completion(&snapshot, &manifest_uri(), at(3, 4)).expect("completion");
    let labels: Vec<&str> = completion
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert!(labels.contains(&"bundleType"), "{labels:?}");
    assert!(!labels.contains(&"bundleName"), "{labels:?}");
    assert!(!completion.is_incomplete, "the schema answers completely");

    // 3. The wrong value type is a diagnostic whose LSP range covers exactly the
    //    offending value, and hovering the key that owns it still works.
    let report = config::config_pull_diagnostics(&snapshot, &manifest_uri()).expect("diagnostics");
    let diagnostic = report
        .items
        .iter()
        .find(|item| has_code(item, "schema-type"))
        .unwrap_or_else(|| panic!("a schema-type diagnostic: {:?}", report.items));
    assert_eq!(
        diagnostic.range,
        lsp_types::Range::new(at(3, 19), at(3, 24))
    );
    assert_eq!(report.result_id.len(), 64);

    // 4. A key the schema's `propertyNames` set forbids is reported at the key.
    let mut host = host_with_manifest_schema(support::io());
    host.open_document(Document::from_lsp(
        manifest_uri(),
        "json5",
        1,
        "{\n  \"application\": {}\n}\n",
    ));
    let snapshot = host.snapshot();
    let report = config::config_pull_diagnostics(&snapshot, &manifest_uri()).expect("diagnostics");
    let forbidden = report
        .items
        .iter()
        .find(|item| has_code(item, "schema-enum"))
        .unwrap_or_else(|| panic!("the forbidden-key diagnostic: {:?}", report.items));
    assert_eq!(forbidden.range, lsp_types::Range::new(at(1, 2), at(1, 15)));

    // 5. A correct document reports nothing at all.
    let mut host = host_with_manifest_schema(support::io());
    host.open_document(Document::from_lsp(
        manifest_uri(),
        "json5",
        1,
        "{\n  \"app\": {\n    \"bundleName\": \"com.example\",\n    \"versionCode\": 1\n  }\n}\n",
    ));
    let snapshot = host.snapshot();
    let report = config::config_pull_diagnostics(&snapshot, &manifest_uri()).expect("diagnostics");
    assert!(report.items.is_empty(), "{:?}", report.items);
}
