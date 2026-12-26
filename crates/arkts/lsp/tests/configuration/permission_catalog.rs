//! Manifest permission names over the configuration protocol edge.
//!
//! Completion and documentation of `module.json5`
//! `requestPermissions[].name` comes from the bundled HAPX permission catalog,
//! while existing permission-requirement diagnostics stay untouched. These
//! tests drive the real [`arkts_lsp::features::config`] projection and the
//! same bundled catalog production serves:
//!
//! * only the **value** of `requestPermissions[].name` is claimed — not
//!   `reason`, `usedScene`, ability names, a `name` key, or an app manifest's
//!   differently-scoped `requestPermissions`;
//! * a known name completes with an exact replacement range (including from the
//!   middle of the value) and describes the catalog facts on hover;
//! * an unknown name is a negative lookup: no candidate, no invented hover, no
//!   invented diagnostic;
//! * an already-declared candidate stays offered but is marked as such;
//! * an unavailable catalog makes completion explicitly incomplete instead of
//!   claiming the field has no values;
//! * the bundled catalog pins its version, exact size and entry facts.
//!
//! The fixture is hermetic: it reads the repository's own catalog and a
//! memory-backed project, never a real toolchain installation or the network.

#[path = "../support/configuration.rs"]
mod support;

use std::sync::Arc;

use arkts_lsp::config_lang::{PermissionCatalog, PermissionEntry};
use arkts_lsp::features::config;
use arkts_lsp::text::Document;
use arkts_lsp_test_support::coords::{offset_at, position_at};
use arkts_lsp_test_support::protocol::path_uri;
use lsp_types::{CompletionItem, CompletionList, Hover, InsertTextFormat};

const MANIFEST: &str = "/c/routing/entry/src/main/module.json5";
const APP_MANIFEST: &str = "/c/routing/AppScope/app.json5";

const MODULE_TEXT: &str = r#"{
  "module": {
    "name": "entry",
    "requestPermissions": [
      {
        "name": "ohos.permission.CAMERA",
        "reason": "$string:camera_reason",
        "usedScene": { "abilities": ["EntryAbility"] }
      },
      { "name": "ohos.permission.C" },
      { "name": "ohos.permission.IN" }
    ]
  }
}"#;

fn open(host: &mut arkts_lsp::analysis::host::AnalysisHost, uri: &str, text: &str) {
    host.open_document(Document::from_lsp(
        uri.to_owned(),
        "json5",
        1,
        text.to_owned(),
    ));
}

fn completion(
    snapshot: &arkts_lsp::analysis::snapshot::AnalysisSnapshot,
    uri: &str,
    text: &str,
    offset: usize,
) -> CompletionList {
    config::config_completion(snapshot, uri, position_at(text, offset))
        .unwrap_or_else(|| panic!("{uri} is a configuration document"))
}

fn hover(
    snapshot: &arkts_lsp::analysis::snapshot::AnalysisSnapshot,
    uri: &str,
    text: &str,
    offset: usize,
) -> Option<Hover> {
    config::config_hover(snapshot, uri, position_at(text, offset))
}

fn labels(list: &CompletionList) -> Vec<&str> {
    list.items.iter().map(|item| item.label.as_str()).collect()
}

fn permission_labels(list: &CompletionList) -> Vec<&str> {
    labels(list)
        .into_iter()
        .filter(|label| label.starts_with("ohos.permission."))
        .collect()
}

fn item<'a>(list: &'a CompletionList, label: &str) -> &'a CompletionItem {
    list.items
        .iter()
        .find(|item| item.label == label)
        .unwrap_or_else(|| panic!("{label} is a candidate: {:?}", labels(list)))
}

fn edit_of(text: &str, item: &CompletionItem) -> (usize, usize, String) {
    let lsp_types::CompletionTextEdit::Edit(edit) = item
        .text_edit
        .clone()
        .expect("every projected item carries a textEdit")
    else {
        panic!("the configuration projection uses a plain TextEdit");
    };
    (
        offset_at(text, edit.range.start),
        offset_at(text, edit.range.end),
        edit.new_text,
    )
}

fn apply_edit(text: &str, start: usize, end: usize, new_text: &str) -> String {
    format!("{}{}{}", &text[..start], new_text, &text[end..])
}

fn markdown(hover: &Hover) -> &str {
    match &hover.contents {
        lsp_types::HoverContents::Markup(markup) => &markup.value,
        _ => panic!("the configuration hover is markdown"),
    }
}

fn documentation(item: &CompletionItem) -> &str {
    match item.documentation.as_ref() {
        Some(lsp_types::Documentation::MarkupContent(markup)) => &markup.value,
        other => panic!("the permission item carries markdown documentation: {other:?}"),
    }
}

fn prefix_offset(text: &str, value: &str) -> usize {
    text.find(value)
        .unwrap_or_else(|| panic!("{value} is in the fixture"))
        + value.len()
}

/// The string-content start of the first occurrence of `value` in `text`.
fn value_start(text: &str, value: &str) -> usize {
    text.find(value)
        .unwrap_or_else(|| panic!("{value} is in the fixture"))
}

#[test]
fn only_the_permission_name_value_is_claimed() {
    let io = support::io();
    let mut host = support::host(io);
    open(&mut host, &path_uri(MANIFEST), MODULE_TEXT);
    let snapshot = host.snapshot();
    let uri = path_uri(MANIFEST);

    // `reason` is a resource reference, not a permission name.
    let reason = prefix_offset(MODULE_TEXT, "$string:camera_reason");
    let reason_list = completion(&snapshot, &uri, MODULE_TEXT, reason);
    assert!(
        permission_labels(&reason_list).is_empty(),
        "reason completed permission names: {:?}",
        labels(&reason_list)
    );
    assert!(
        hover(&snapshot, &uri, MODULE_TEXT, reason).is_none()
            || !markdown(&hover(&snapshot, &uri, MODULE_TEXT, reason).unwrap())
                .contains("ohos.permission.CAMERA"),
        "reason must not receive permission documentation"
    );

    // `usedScene.abilities[]` is an ability name, not a permission name.
    let ability = prefix_offset(MODULE_TEXT, "EntryAbility");
    let ability_list = completion(&snapshot, &uri, MODULE_TEXT, ability);
    assert!(permission_labels(&ability_list).is_empty());

    // The module's own `name` value is not a permission field.
    let module_name = value_start(MODULE_TEXT, "\"entry\"") + 1;
    let name_list = completion(&snapshot, &uri, MODULE_TEXT, module_name);
    assert!(permission_labels(&name_list).is_empty());

    // A `name` **key** completes keys, not permission values.
    let key = value_start(MODULE_TEXT, "\"name\": \"ohos.permission.CAMERA\"") + 1;
    let key_list = completion(&snapshot, &uri, MODULE_TEXT, key);
    assert!(permission_labels(&key_list).is_empty());

    // An app manifest's same-named collection has a different role and is not
    // the module manifest field.
    let app_text = r#"{
  "app": {
    "bundleName": "com.example",
    "requestPermissions": [{ "name": "ohos.permission.IN" }]
  }
}"#;
    open(&mut host, &path_uri(APP_MANIFEST), app_text);
    let app_snapshot = host.snapshot();
    let app_uri = path_uri(APP_MANIFEST);
    let app_offset = prefix_offset(app_text, "ohos.permission.IN");
    let app_list = completion(&app_snapshot, &app_uri, app_text, app_offset);
    assert!(
        permission_labels(&app_list).is_empty(),
        "an app manifest is not a module manifest: {:?}",
        labels(&app_list)
    );
}

#[test]
fn a_known_name_replaces_the_whole_value_and_describes_its_catalog_facts() {
    let io = support::io();
    let mut host = support::host(io);
    open(&mut host, &path_uri(MANIFEST), MODULE_TEXT);
    let snapshot = host.snapshot();
    let uri = path_uri(MANIFEST);

    let value = "ohos.permission.IN";
    let start = value_start(MODULE_TEXT, value);
    let end = start + value.len();
    // The caret sits between `I` and `N`: a mid-value request still replaces
    // the complete current value, never just the bytes after the caret.
    let mid = start + "ohos.permission.I".len();
    let list = completion(&snapshot, &uri, MODULE_TEXT, mid);
    assert!(
        !list.is_incomplete,
        "a complete catalog answer is not incomplete: {:?}",
        labels(&list)
    );
    let internet = item(&list, "ohos.permission.INTERNET");
    assert_eq!(
        internet.insert_text_format,
        Some(InsertTextFormat::PLAIN_TEXT)
    );
    assert_eq!(
        internet.sort_text.as_deref(),
        Some("2ohos.permission.INTERNET")
    );
    assert_eq!(
        internet.detail.as_deref(),
        Some("normal · system_grant · since 9")
    );
    let (edit_start, edit_end, new_text) = edit_of(MODULE_TEXT, internet);
    assert_eq!(
        (edit_start, edit_end),
        (start, end),
        "the edit replaces the entire string content"
    );
    assert_eq!(new_text, "ohos.permission.INTERNET");
    assert!(
        MODULE_TEXT.contains(&format!("\"{value}\"")),
        "the fixture starts with its original value"
    );
    let applied = apply_edit(MODULE_TEXT, edit_start, edit_end, &new_text);
    assert!(
        applied.contains("\"ohos.permission.INTERNET\""),
        "the applied edit produces the chosen permission"
    );
    assert!(documentation(internet).contains("Permission level: `normal`"));
    assert!(documentation(internet).contains("Authorization mode: `system_grant`"));
    assert!(documentation(internet).contains("Valid since: `9`"));
    assert!(documentation(internet).contains("Catalog: `hapx-permissions/1`"));
    assert!(!documentation(internet).contains("http"));

    // The same entry at the end of a complete value is still offered.
    let complete = completion(&snapshot, &uri, MODULE_TEXT, end);
    assert!(
        labels(&complete).contains(&"ohos.permission.INTERNET"),
        "a complete known name remains a candidate"
    );

    // Hover covers the full string token and carries the catalog's fields.
    let camera_start = value_start(MODULE_TEXT, "ohos.permission.CAMERA");
    let camera_mid = camera_start + "ohos.permission.CAM".len();
    let hover = hover(&snapshot, &uri, MODULE_TEXT, camera_mid).expect("a known name has hover");
    let range = hover.range.expect("the hover names its range");
    assert_eq!(offset_at(MODULE_TEXT, range.start), camera_start - 1);
    assert_eq!(
        offset_at(MODULE_TEXT, range.end),
        camera_start + "ohos.permission.CAMERA".len() + 1
    );
    let markdown = markdown(&hover);
    assert!(
        markdown.contains("**ohos.permission.CAMERA**"),
        "{markdown}"
    );
    assert!(!markdown.contains("Allows an app"), "{markdown}");
    assert!(
        markdown.contains("Permission level: `normal`"),
        "{markdown}"
    );
    assert!(
        markdown.contains("Authorization mode: `user_grant`"),
        "{markdown}"
    );
    assert!(markdown.contains("Valid since: `9`"), "{markdown}");
    assert!(
        markdown.contains("Catalog: `hapx-permissions/1`"),
        "{markdown}"
    );
    assert!(!markdown.contains("http"), "{markdown}");
}

#[test]
fn an_already_declared_candidate_is_still_offered_and_marked() {
    let io = support::io();
    let mut host = support::host(io);
    open(&mut host, &path_uri(MANIFEST), MODULE_TEXT);
    let snapshot = host.snapshot();
    let uri = path_uri(MANIFEST);

    // The second entry is `ohos.permission.C`, and CAMERA is declared by the
    // first entry. CAMERA stays a candidate but carries the duplicate marker.
    let offset = MODULE_TEXT
        .find("\"ohos.permission.C\"")
        .expect("the already-declared fixture is present")
        + "\"ohos.permission.C".len();
    let list = completion(&snapshot, &uri, MODULE_TEXT, offset);
    let camera = item(&list, "ohos.permission.CAMERA");
    assert!(
        camera.detail.as_deref().is_some_and(|detail| detail
            .split('·')
            .any(|part| part.trim() == "already declared")),
        "the duplicate marker is on the declared candidate: {:?}",
        camera.detail
    );
    assert!(documentation(camera).contains("already declared in this module manifest"));

    // A candidate not declared by the other entries has no marker.
    let unrelated = item(&list, "ohos.permission.CAMERA_BACKGROUND");
    assert!(
        !unrelated
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("already declared")),
        "an undeclared candidate is not marked: {:?}",
        unrelated.detail
    );
}

#[test]
fn an_unknown_name_is_a_negative_lookup_without_invented_diagnostics() {
    let io = support::io();
    let mut host = support::host(io);
    let text = r#"{
  "module": {
    "name": "entry",
    "requestPermissions": [{ "name": "ohos.permission.NOT_A_REAL_PERMISSION" }]
  }
}"#;
    open(&mut host, &path_uri(MANIFEST), text);
    let snapshot = host.snapshot();
    let uri = path_uri(MANIFEST);
    let start = value_start(text, "ohos.permission.NOT_A_REAL_PERMISSION");
    let end = start + "ohos.permission.NOT_A_REAL_PERMISSION".len();

    let list = completion(&snapshot, &uri, text, end);
    assert!(permission_labels(&list).is_empty(), "{:?}", labels(&list));
    assert!(
        !list.is_incomplete,
        "an available catalog's negative answer is complete"
    );
    let hover = hover(&snapshot, &uri, text, start + 4);
    assert!(
        hover.is_none()
            || !markdown(&hover.unwrap()).contains("ohos.permission.NOT_A_REAL_PERMISSION"),
        "the catalog must not invent an entry"
    );
    let diagnostics =
        config::config_document_diagnostics(&snapshot, &uri).expect("a configuration document");
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.message.contains("NOT_A_REAL_PERMISSION")),
        "an out-of-catalog name is not a diagnostic: {diagnostics:?}"
    );
}

#[test]
fn an_unavailable_catalog_is_incomplete_not_empty_and_complete() {
    let io = support::io();
    let mut host = support::host_with_permission_catalog(
        io,
        Arc::new(PermissionCatalog::unavailable(
            "the test catalog is not installed",
        )),
    );
    open(&mut host, &path_uri(MANIFEST), MODULE_TEXT);
    let snapshot = host.snapshot();
    let uri = path_uri(MANIFEST);
    let offset = prefix_offset(MODULE_TEXT, "ohos.permission.IN");

    let list = completion(&snapshot, &uri, MODULE_TEXT, offset);
    assert!(
        list.is_incomplete,
        "an unavailable catalog must not claim a complete empty list"
    );
    assert!(list.items.is_empty());
    assert!(
        hover(&snapshot, &uri, MODULE_TEXT, offset).is_none(),
        "an unavailable catalog has no documentation to show"
    );
}

#[test]
fn the_flat_compatibility_body_completes_permission_names() {
    let io = support::io();
    let mut host = support::host(io);
    let text = r#"{
  "name": "entry",
  "requestPermissions": [{ "name": "ohos.permission.IN" }]
}"#;
    open(&mut host, &path_uri(MANIFEST), text);
    let snapshot = host.snapshot();
    let uri = path_uri(MANIFEST);
    let offset = prefix_offset(text, "ohos.permission.IN");
    let list = completion(&snapshot, &uri, text, offset);
    assert!(
        labels(&list).contains(&"ohos.permission.INTERNET"),
        "the flat compatibility body reads the same field: {:?}",
        labels(&list)
    );
}

#[test]
fn a_typed_prefix_filters_to_the_exact_catalog_matches() {
    let io = support::io();
    let mut host = support::host(io);
    let text = r#"{
  "module": {
    "name": "entry",
    "requestPermissions": [{ "name": "ohos.permission.CAME" }]
  }
}"#;
    open(&mut host, &path_uri(MANIFEST), text);
    let snapshot = host.snapshot();
    let uri = path_uri(MANIFEST);
    let start = value_start(text, "ohos.permission.CAME");
    let end = start + "ohos.permission.CAME".len();

    // Both a caret after `CAM` (the rest of the typed `CAME` remains) and a
    // caret at the end produce the exact two catalog matches, not the whole
    // catalog and not the wider `CA` family.
    for offset in [start + "ohos.permission.CAM".len(), end] {
        let list = completion(&snapshot, &uri, text, offset);
        assert!(!list.is_incomplete, "{:?}", labels(&list));
        assert_eq!(
            labels(&list),
            vec![
                "ohos.permission.CAMERA",
                "ohos.permission.CAMERA_BACKGROUND"
            ],
            "prefix filtering must be exact"
        );
        for item in &list.items {
            let (edit_start, edit_end, new_text) = edit_of(text, item);
            assert_eq!((edit_start, edit_end), (start, end));
            assert_eq!(new_text, item.label);
        }
    }

    // A narrower prefix leaves exactly one candidate.
    let mut host = support::host(support::io());
    let text = r#"{
  "module": {
    "name": "entry",
    "requestPermissions": [{ "name": "ohos.permission.INTERN" }]
  }
}"#;
    open(&mut host, &path_uri(MANIFEST), text);
    let snapshot = host.snapshot();
    let offset = text
        .find("ohos.permission.INTERN")
        .expect("the narrower prefix is present")
        + "ohos.permission.INTERN".len();
    let list = completion(&snapshot, &uri, text, offset);
    assert_eq!(labels(&list), vec!["ohos.permission.INTERNET"]);
}

#[test]
fn json5_quoted_string_values_are_required_for_permission_completion() {
    // JSON5 quoted values with bare/quoted keys: the field is still the same
    // `requestPermissions[].name` value and the edit replaces only its content.
    let quoted = r#"{
  module: {
    name: 'entry',
    requestPermissions: [{ 'name': 'ohos.permission.CAM' }]
  }
}"#;
    let io = support::io();
    let mut host = support::host(io);
    open(&mut host, &path_uri(MANIFEST), quoted);
    let snapshot = host.snapshot();
    let uri = path_uri(MANIFEST);
    let start = value_start(quoted, "ohos.permission.CAM");
    let end = start + "ohos.permission.CAM".len();
    let list = completion(&snapshot, &uri, quoted, end);
    assert_eq!(
        labels(&list),
        vec![
            "ohos.permission.CAMERA",
            "ohos.permission.CAMERA_BACKGROUND"
        ]
    );
    let camera = item(&list, "ohos.permission.CAMERA");
    let (edit_start, edit_end, new_text) = edit_of(quoted, camera);
    assert_eq!((edit_start, edit_end), (start, end));
    assert_eq!(new_text, "ohos.permission.CAMERA");
    assert_eq!(
        apply_edit(quoted, edit_start, edit_end, &new_text),
        quoted.replace("ohos.permission.CAM", "ohos.permission.CAMERA")
    );

    // An unquoted dotted value is not a JSON5 string; it is not a permission
    // field and must not receive catalog completion or documentation.
    let bare_dotted = r#"{
  "module": {
    "name": "entry",
    "requestPermissions": [{ "name": ohos.permission.CAM }]
  }
}"#;
    let mut host = support::host(support::io());
    open(&mut host, &path_uri(MANIFEST), bare_dotted);
    let snapshot = host.snapshot();
    let offset = bare_dotted
        .find("ohos.permission.CAM")
        .expect("the bare value is present")
        + "ohos.permission.CAM".len();
    let list = completion(&snapshot, &uri, bare_dotted, offset);
    assert!(
        permission_labels(&list).is_empty(),
        "an unquoted dotted value is not a permission string: {:?}",
        labels(&list)
    );
    assert!(hover(&snapshot, &uri, bare_dotted, offset).is_none());

    // A bare identifier value is likewise not a quoted JSON5 string.
    let bare_name = r#"{
  "module": {
    "name": "entry",
    "requestPermissions": [{ "name": CAMERA }]
  }
}"#;
    let mut host = support::host(support::io());
    open(&mut host, &path_uri(MANIFEST), bare_name);
    let snapshot = host.snapshot();
    let offset = bare_name
        .find("CAMERA")
        .expect("the bare identifier is present")
        + "CAMERA".len();
    let list = completion(&snapshot, &uri, bare_name, offset);
    assert!(
        permission_labels(&list).is_empty(),
        "a bare identifier is not a permission string: {:?}",
        labels(&list)
    );
}

#[test]
fn the_bundled_catalog_is_the_versioned_hapx_fixture() {
    let catalog = PermissionCatalog::bundled();
    assert!(catalog.is_available(), "{:?}", catalog.unavailable_reason());
    let metadata = catalog
        .metadata()
        .expect("the bundled catalog has metadata");
    assert_eq!(metadata.schema_version, 1);
    assert_eq!(metadata.catalog_version, "hapx-permissions/1");
    assert_eq!(
        catalog.len(),
        782,
        "the bundled catalog's exact size is part of its identity"
    );
    assert_eq!(catalog.entries().count(), 782);
    let camera: &PermissionEntry = catalog
        .get("ohos.permission.CAMERA")
        .expect("CAMERA is in the catalog");
    assert_eq!(camera.grant_mode, "user_grant");
    assert!(camera.description.is_none());
    assert!(
        catalog
            .get("ohos.permission.NOT_A_REAL_PERMISSION")
            .is_none()
    );
}
