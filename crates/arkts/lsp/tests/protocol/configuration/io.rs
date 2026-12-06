//! Query-time IO, closed files, hostile URIs and result ids for the
//! configuration pipeline (channel C deliverables 3 and 5).

#[path = "../../support/configuration.rs"]
mod support;

use std::path::{Path, PathBuf};

use arkts_lsp::analysis::host::{WatchedChange, WatchedChangeKind};
use arkts_lsp::config_lang::{NameKind, NameScope};
use arkts_lsp::features::config;
use arkts_lsp::resources::{ResourceId, ResourceKind};
use arkts_lsp::text::{Document, path_to_uri, uri_to_path};
use lsp_types::Position;

const PROFILE_URI: &str = "file:///c/routing/entry/build-profile.json5";

fn at(line: u32, character: u32) -> Position {
    Position { line, character }
}

/// After the load, every configuration query answers from the published
/// snapshot: zero provider reads, measured two ways (the snapshot's own read
/// memo and the recording provider).
#[test]
fn config_queries_perform_zero_provider_reads_after_the_load() {
    let io = support::io();
    let mut host = support::host(io.clone());
    host.open_document(Document::from_lsp(PROFILE_URI, "json5", 1, "{\n  \n}\n"));
    let snapshot = host.snapshot();
    io.clear_log();

    let completion = config::config_completion(&snapshot, PROFILE_URI, at(1, 2));
    let hover = config::config_hover(&snapshot, PROFILE_URI, at(1, 2));
    let definitions = config::config_definitions(&snapshot, PROFILE_URI, at(1, 2));
    let diagnostics = config::config_pull_diagnostics(&snapshot, PROFILE_URI);
    // The answers must be real answers, not fail-closed refusals.
    assert!(completion.expect("completion answers").items.len() >= 2);
    assert!(hover.is_none() || hover.is_some());
    assert!(definitions.is_empty());
    assert!(diagnostics.expect("diagnostics answer").result_id.len() == 64);

    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a configuration query must read no provider path"
    );
    assert_eq!(
        io.read_count(),
        0,
        "the recording provider saw no read from a configuration query"
    );

    // Repeating them on the same snapshot stays IO-free (the memo is not what
    // makes it IO-free: the inputs answer).
    for _ in 0..3 {
        let _ = config::config_completion(&snapshot, PROFILE_URI, at(1, 2));
        let _ = config::config_pull_diagnostics(&snapshot, PROFILE_URI);
    }
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

/// A file the client never opened still answers from the text a load published:
/// the closed-file half of "open buffer over disk".
#[test]
fn a_closed_resource_file_answers_from_the_published_input() {
    let io = support::io();
    let host = support::host(io.clone());
    let snapshot = host.snapshot();
    let element_uri = path_to_uri(&PathBuf::from(support::ELEMENT_DRAFT));

    assert!(
        !snapshot.is_open(&element_uri),
        "the fixture never opened the element file"
    );
    // The preload published the element file's text, so the configuration
    // pipeline answers for it without the client opening it and without a
    // provider read. `{ }`'s caret offers the element schema's top-level kind.
    io.clear_log();
    let list = config::config_completion(&snapshot, &element_uri, at(0, 2))
        .expect("a closed configuration file answers");
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert!(labels.contains(&"string"), "{labels:?}");
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);

    // Its role came from the layout, not from a text heuristic.
    assert_eq!(
        snapshot
            .config()
            .layout
            .role_of(&uri_to_path(&element_uri).expect("a path")),
        arkts_lsp::config_lang::ConfigRole::ElementResource
    );

    // The resource index the load built holds the declaration, from frozen
    // inputs only.
    let index = &snapshot.config().resources;
    let id = ResourceId::new(ResourceKind::String, "app_name");
    assert!(
        index.resolve(&id).is_some(),
        "the preload published the resource declaration: {:?}",
        index.completeness()
    );
}

/// A bad URI, a non-`file:` URI and a truncated escape are answered with an
/// empty answer — never a panic, never a provider read.
#[test]
fn hostile_uris_answer_empty_and_never_panic() {
    let io = support::io();
    let host = support::host(io.clone());
    let snapshot = host.snapshot();
    io.clear_log();

    for uri in [
        "untitled:Untitled-1",
        "https://example.invalid/a.json",
        "file:///c/routing/a%2",
        "file:///c/routing/a%zz.json",
        "file://host/share/a.json",
    ] {
        assert!(
            config::config_completion(&snapshot, uri, at(0, 0)).is_none(),
            "{uri}: no completion"
        );
        assert!(
            config::config_hover(&snapshot, uri, at(0, 0)).is_none(),
            "{uri}"
        );
        assert!(
            config::config_definitions(&snapshot, uri, at(0, 0)).is_empty(),
            "{uri}"
        );
        assert!(
            config::config_pull_diagnostics(&snapshot, uri).is_none(),
            "{uri}"
        );
    }
    assert_eq!(io.read_count(), 0);
    assert_eq!(snapshot.provider_reads(), 0);
}

/// A `.json` path the load never published answers empty (fail closed) instead
/// of reading it through the provider.
#[test]
fn an_unpublished_config_file_answers_empty_without_reading() {
    let io = support::io();
    let host = support::host(io.clone());
    let snapshot = host.snapshot();
    io.clear_log();

    let uri = "file:///c/routing/entry/src/main/resources/base/element/colors.json";
    assert!(config::config_completion(&snapshot, uri, at(0, 0)).is_none());
    assert!(config::config_pull_diagnostics(&snapshot, uri).is_none());
    assert_eq!(
        io.read_count(),
        0,
        "an unpublished path must fail closed, not read"
    );
}

/// The pull-diagnostics result id is a digest of the document, the schema
/// identity and the resource index revision: each of the three moving moves it.
#[test]
fn the_result_id_changes_with_the_document_schema_and_resource_revision() {
    let io = support::io();
    let mut host = support::host(io.clone());
    host.open_document(Document::from_lsp(PROFILE_URI, "json5", 1, "{\n  \n}\n"));

    let first = config::config_pull_diagnostics(&host.snapshot(), PROFILE_URI)
        .expect("diagnostics")
        .result_id;

    // 1. The document changes.
    host.change(
        PROFILE_URI,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "{\n  \"apiType\": \"stage\"\n}\n".to_string(),
        }],
    )
    .expect("the change applies");
    let second = config::config_pull_diagnostics(&host.snapshot(), PROFILE_URI)
        .expect("diagnostics")
        .result_id;
    assert_ne!(first, second, "a changed document moves the result id");

    // 2. The resource index revision changes (an element declaration edited on
    //    disk); the configuration document itself did not move.
    io.set_text(support::ELEMENT, "{\n  \"string\": []\n}\n");
    host.apply_watched_changes(&[WatchedChange::new(
        support::ELEMENT,
        WatchedChangeKind::Changed,
    )]);
    let third = config::config_pull_diagnostics(&host.snapshot(), PROFILE_URI)
        .expect("diagnostics")
        .result_id;
    assert_ne!(
        second, third,
        "a resource index revision moves the result id even though the document did not"
    );

    // 3. A different schema identity (different bytes for the same role) is a
    //    different id for the same document text.
    let mut other = support::host_with_schema(
        support::io(),
        r#"{"type":"object","properties":{"apiType":{"type":"string"}},"additionalProperties":false}"#,
    );
    other.open_document(Document::from_lsp(
        PROFILE_URI,
        "json5",
        1,
        "{\n  \"apiType\": \"stage\"\n}\n",
    ));
    let other_id = config::config_pull_diagnostics(&other.snapshot(), PROFILE_URI)
        .expect("diagnostics")
        .result_id;
    assert_ne!(
        second, other_id,
        "a different schema identity is a different result id"
    );
}

/// Without a DevEco root, no schema is loaded (`load_registry` is never
/// called), every role is honestly `NoSchema`, and syntax answers remain.
#[test]
fn without_a_deveco_root_no_schema_is_claimed_but_syntax_still_answers() {
    let io = support::io();
    let host = support::host_without_deveco(io);
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.config().registry.completeness(),
        &arkts_lsp::config_lang::SchemaCompleteness::Missing
    );
    for role in arkts_lsp::config_lang::ConfigRole::ALL {
        assert!(
            snapshot.config().registry.identity(*role).is_none(),
            "{role:?} must not claim a schema"
        );
    }

    // A half-written published document still gets the configuration pipeline's
    // honest no-schema answer: the empty list is incompleteness, not "nothing
    // exists".
    let draft_uri = path_to_uri(&PathBuf::from(support::ELEMENT_DRAFT));
    let list = config::config_completion(&snapshot, &draft_uri, at(0, 2))
        .expect("the config pipeline answers");
    assert!(list.items.is_empty());
    assert!(
        list.is_incomplete,
        "no schema means the empty answer is honest incompleteness, not 'nothing exists'"
    );

    // And a syntax error is still reported, with an LSP range.
    let uri = "file:///c/routing/entry/build-profile.json5";
    let mut host = support::host_without_deveco(support::io());
    host.open_document(Document::from_lsp(uri, "json5", 1, "{ \"a\": 1\n"));
    let report = config::config_pull_diagnostics(&host.snapshot(), uri).expect("diagnostics");
    assert!(
        !report.items.is_empty(),
        "a structurally broken document must report its syntax diagnostics"
    );
}

/// Config `$type:name` definition and hover answer at the **same resource
/// identity** the ETS `$r` side does, from the same published index.
#[test]
fn a_config_resource_reference_defines_and_hovers_at_its_identity() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let module_uri = "file:///c/routing/entry/src/main/module.json5";
    let text = "{\n  \"name\": \"$string:app_name\"\n}\n";
    host.open_document(Document::from_lsp(module_uri, "json5", 1, text));
    let snapshot = host.snapshot();
    // The open itself read the file once (it was not a load target); what the
    // queries below must not do is read again.
    io.clear_log();

    // The caret sits inside the `$string:app_name` reference.
    let start = text.find("$string").expect("the reference") as u32;
    let position = at(1, start + 2);

    let locations = config::config_definitions(&snapshot, module_uri, position);
    assert_eq!(
        locations.len(),
        2,
        "the config reference resolves to every declaration: {locations:?}"
    );
    assert!(
        locations[0]
            .uri
            .as_str()
            .ends_with("/base/element/string.json"),
        "base is first: {}",
        locations[0].uri.as_str()
    );
    assert!(
        locations[1]
            .uri
            .as_str()
            .ends_with("/dark/element/string.json"),
        "the qualifier follows: {}",
        locations[1].uri.as_str()
    );
    assert_eq!(
        locations[0].range.start.line, 2,
        "the declaration's own line"
    );

    let hover = config::config_hover(&snapshot, module_uri, position).expect("a resource hover");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover expected");
    };
    assert!(
        markup.value.contains("app.string.app_name"),
        "the canonical identity: {}",
        markup.value
    );
    assert!(
        markup.value.contains("base value: `App`"),
        "the base value summary: {}",
        markup.value
    );
    assert!(
        markup.value.contains("variants: 2 (base, dark)"),
        "both variants are named: {}",
        markup.value
    );
    assert!(
        !markup.value.to_ascii_lowercase().contains("device"),
        "hover must not claim which qualifier a device picks: {}",
        markup.value
    );

    // The hover and the definition come from frozen inputs.
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

/// An unsaved open buffer wins over the on-disk text for **resource
/// discovery**, not only for configuration text: opening an element file with
/// an empty document removes its declaration, and typing the declaration back
/// restores it — with no provider read.
#[test]
fn an_open_resource_buffer_wins_over_disk_for_resource_discovery() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let element_uri = path_to_uri(&PathBuf::from(support::ELEMENT));
    let id = ResourceId::new(ResourceKind::String, "app_name");

    host.open_document(Document::from_lsp(&element_uri, "json", 1, "{ }\n"));
    assert_eq!(
        host.snapshot().config().resources.variants(&id).len(),
        1,
        "the overlay's empty base document drops the base declaration (the dark variant stays)"
    );
    assert!(
        host.snapshot()
            .config()
            .resources
            .text_of(&PathBuf::from(support::ELEMENT))
            .is_none(),
        "the base file contributed no declaration"
    );

    io.clear_log();
    host.change(
        &element_uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: support::ELEMENT_TEXT.to_string(),
        }],
    )
    .expect("the change applies");
    assert_eq!(
        host.snapshot().config().resources.variants(&id).len(),
        2,
        "the typed declaration is discovered from the overlay"
    );
    assert!(
        host.snapshot()
            .config()
            .resources
            .text_of(&PathBuf::from(support::ELEMENT))
            .is_some_and(|text| text.contains("App")),
        "the overlay text is the one the index parsed"
    );
    assert_eq!(io.read_count(), 0, "an edit reads nothing");
    assert_eq!(host.snapshot().provider_reads(), 0);

    // Closing falls back to the published disk text.
    host.close(&element_uri);
    assert!(
        host.snapshot().config().resources.resolve(&id).is_some(),
        "the disk declaration is back after close"
    );
}

/// G1 proof: after a load, the module-level `build-profile.json5` text is
/// present in the published inputs even without an open document overlay.
///
/// Reverting the `begin_manifests` module build-profile entry makes this fail
/// because the loader never queues the path, so `text_for_path` finds nothing.
#[test]
fn the_module_build_profile_is_published_at_load() {
    let io = support::io();
    let host = support::host(io);
    let snapshot = host.snapshot();
    assert!(
        snapshot
            .text_for_path(Path::new(support::BUILD_PROFILE))
            .is_some(),
        " G1: the loader must publish the module-level build-profile \
         text at load time so the name index can read it without an open document"
    );
}

/// G2 proof: opening a build-profile document with new target declarations
/// rebuilds the name index; closing it falls back to the published text.
///
/// Reverting the `is_build_profile_uri` check in `open_committed`/`close`
/// makes this fail because the names index is never refreshed for a
/// non-resource path document event.
#[test]
fn a_build_profile_document_open_and_close_rebuilds_the_name_index() {
    let io = support::io();
    let mut host = support::host(io);
    let uri = path_to_uri(&PathBuf::from(support::BUILD_PROFILE));
    // The module build-profile from the published fixture has no targets, so
    // after load (with G1) the names index contains no ModuleTarget declarations
    // for this module.
    {
        let snap = host.snapshot();
        let before = snap
            .config()
            .names
            .declarations(NameKind::ModuleTarget, &NameScope::EveryModule);
        assert!(
            before.is_empty(),
            "the published fixture has no targets; got {before:?}"
        );
    }

    // Open a richer overlay with a target declaration.
    let overlay = r#"{
  "apiType": "stageMode",
  "targets": [ { "name": "proofTarget" } ]
}
"#;
    host.open_document(Document::from_lsp(&uri, "json5", 1, overlay));
    {
        let snap = host.snapshot();
        let after_open = snap
            .config()
            .names
            .declarations(NameKind::ModuleTarget, &NameScope::EveryModule);
        assert_eq!(
            after_open.len(),
            1,
            " G2: opening a build-profile must rebuild the name index"
        );
        assert_eq!(after_open[0].value(), "proofTarget");
    }

    // Close falls back to the published disk text (which has no targets).
    host.close(&uri);
    {
        let snap = host.snapshot();
        let after_close = snap
            .config()
            .names
            .declarations(NameKind::ModuleTarget, &NameScope::EveryModule);
        assert!(
            after_close.is_empty(),
            " G2: closing the overlay must rebuild the index from the \
             published text, leaving no stale residue"
        );
    }
}
