//! the configuration `$type:name` resource reference on the
//! **completion protocol channel**.
//!
//! The reference's diagnostics (`resources::config_refs`), hover and definition
//! already read `$string:app_name` values; completion answered only the path
//! model and the schema, so the reference's own two segments produced nothing.
//! These tests drive the protocol edge ([`arkts_lsp::features::config`]) over
//! the shared hermetic fixture and pin:
//!
//! * **success** — the type segment offers the visible kinds and the name
//!   segment offers the names the merged `ResourceVisibility` carries, with an
//!   exact replacement range and the same `CompletionItem` shape (plain-text
//!   `textEdit`, `sortText`, no snippet) the schema channel projects;
//! * **offsets** — every caret position inside one reference, from the `$` to
//!   the end of the name, with the edit applied and the result checked;
//! * **boundaries** — a legitimately spelled reference, a missing type, a
//!   missing name, partial prefixes, an unknown type family (`$rawfile:`), a
//!   role that cannot carry a reference, and a plain value;
//! * **failure** — a missing resource still earns its real diagnostic while the
//!   completion says nothing is declared, over a *complete* index only;
//! * **no schema** — the whole channel works with no schema loaded at all;
//! * **cleanup** — an overlay edit, a watcher delete and an overlay close leave
//!   no stale candidate, and no query reads the provider.
//!
//! Every expectation here is written from the reference's own spelling and the
//! fixture's declarations, never read back from the answer.

#[path = "../support/configuration.rs"]
mod support;

use arkts_lsp::analysis::host::{WatchedChange, WatchedChangeKind};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::config_lang::SchemaCompleteness;
use arkts_lsp::features::config;
use arkts_lsp::text::Document;
use arkts_lsp_test_support::coords::{offset_at, position_at};
use arkts_lsp_test_support::protocol::path_uri;
use lsp_types::{CompletionItem, CompletionList, InsertTextFormat};

const MANIFEST: &str = "/c/routing/entry/src/main/module.json5";

/// The twelve kinds the type segment can name, in the model's documented stable
/// order. Spelled out here so the expectation is the contract, not the
/// implementation's own list read back.
const KINDS: [&str; 12] = [
    "string", "color", "float", "integer", "boolean", "intarray", "strarray", "plural", "pattern",
    "theme", "media", "profile",
];

/// A stage manifest whose `description` is `reference`.
fn manifest_with(reference: &str) -> String {
    format!(
        "{{\n  \"module\": {{\n    \"name\": \"entry\",\n    \"description\": \"{reference}\"\n  }}\n}}\n"
    )
}

/// The byte offset of the `$` of `reference` inside `text`.
fn reference_start(text: &str, reference: &str) -> usize {
    text.find(reference)
        .expect("the reference is in the fixture")
}

/// The completion the protocol edge answers at byte `offset` of `text`.
fn completion(snapshot: &AnalysisSnapshot, uri: &str, text: &str, offset: usize) -> CompletionList {
    config::config_completion(snapshot, uri, position_at(text, offset))
        .unwrap_or_else(|| panic!("{uri} is a configuration document"))
}

/// The labels of a completion list, in the order the client receives them.
fn labels(list: &CompletionList) -> Vec<&str> {
    list.items.iter().map(|item| item.label.as_str()).collect()
}

/// The byte range and inserted text of an item's `textEdit`.
fn edit_of(text: &str, item: &CompletionItem) -> (usize, usize, String) {
    let lsp_types::CompletionTextEdit::Edit(text_edit) = item
        .text_edit
        .clone()
        .expect("every projected item carries a textEdit")
    else {
        panic!("the configuration projection uses a plain TextEdit");
    };
    (
        offset_at(text, text_edit.range.start),
        offset_at(text, text_edit.range.end),
        text_edit.new_text,
    )
}

/// The protocol shape every configuration completion item must have, whichever
/// half of the pipeline produced it.
fn assert_item_shape(item: &CompletionItem) {
    assert_eq!(
        item.insert_text_format,
        Some(InsertTextFormat::PLAIN_TEXT),
        "the configuration channel inserts plain text: {item:?}"
    );
    assert_eq!(
        item.sort_text.as_deref(),
        Some(item.label.as_str()),
        "the label is the sort key: {item:?}"
    );
}

// ----------------------------------------------------------- segment offsets

/// Every caret offset inside `$string:app_name`, from the `$` to the end of the
/// name: the candidates are the visible ones for that segment, the replacement
/// range covers **only** that segment, and applying the edit produces the
/// reference the user was typing.
#[test]
fn config_resource_completion_segment_offsets() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let reference = "$string:app_name";
    let text = manifest_with(reference);
    host.open_document(Document::from_lsp(
        path_uri(MANIFEST),
        "json5",
        1,
        text.clone(),
    ));
    let snapshot = host.snapshot();
    let uri = path_uri(MANIFEST);
    io.clear_log();

    let start = reference_start(&text, reference);
    assert_eq!(
        (reference.find(':'), reference.len()),
        (Some(7), 16),
        "the fixture's own spelling"
    );

    // (caret offset inside the reference, expected labels, expected edit range)
    // — read off the reference's spelling and the fixture's one declared string.
    let cases: [(usize, &[&str], (usize, usize)); 17] = [
        (0, &KINDS[..], (1, 7)),
        (1, &KINDS[..], (1, 7)),
        (2, &["string", "strarray"], (1, 7)),
        (3, &["string", "strarray"], (1, 7)),
        (4, &["string", "strarray"], (1, 7)),
        (5, &["string"], (1, 7)),
        (6, &["string"], (1, 7)),
        (7, &["string"], (1, 7)),
        (8, &["app_name"], (8, 16)),
        (9, &["app_name"], (8, 16)),
        (10, &["app_name"], (8, 16)),
        (11, &["app_name"], (8, 16)),
        (12, &["app_name"], (8, 16)),
        (13, &["app_name"], (8, 16)),
        (14, &["app_name"], (8, 16)),
        (15, &["app_name"], (8, 16)),
        (16, &["app_name"], (8, 16)),
    ];
    for (caret, expected, (from, to)) in cases {
        let list = completion(&snapshot, &uri, &text, start + caret);
        assert_eq!(
            labels(&list),
            expected.to_vec(),
            "caret {caret} of {reference}"
        );
        assert!(
            !list.is_incomplete,
            "caret {caret}: the fixture's index is complete, so the answer is too"
        );
        for item in &list.items {
            assert_item_shape(item);
            assert_eq!(
                edit_of(&text, item),
                (start + from, start + to, item.label.clone()),
                "caret {caret} replaces only the typed segment, and inserts what it labels"
            );
        }
        // Applying the first candidate completes the segment the caret is in.
        let (from, to, inserted) = edit_of(&text, &list.items[0]);
        let mut applied = text.clone();
        applied.replace_range(from..to, &inserted);
        assert!(
            applied.contains(&format!("\"{reference}\"")),
            "caret {caret}: applying the edit yields the reference: {applied}"
        );
    }

    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a query reads no provider path"
    );
    assert_eq!(io.read_count(), 0, "the recording provider saw no read");
}

/// The projected range is measured in the document's own UTF-16 columns, not in
/// bytes: a CJK name earlier on the same line moves the two apart.
#[test]
fn config_resource_completion_reports_utf16_columns() {
    let io = support::io();
    let mut host = support::host(io);
    let reference = "$string:app_";
    let text = "{\n  \"module\": {\n    \"name\": \"中文模块\", \"description\": \"$string:app_\"\n  }\n}\n";
    host.open_document(Document::from_lsp(path_uri(MANIFEST), "json5", 1, text));
    let snapshot = host.snapshot();
    let uri = path_uri(MANIFEST);

    let start = reference_start(text, reference);
    let list = completion(&snapshot, &uri, text, start + reference.len());
    assert_eq!(labels(&list), vec!["app_name"]);
    let item = &list.items[0];
    assert_eq!(
        edit_of(text, item),
        (start + 8, start + 12, "app_name".to_string())
    );

    let lsp_types::CompletionTextEdit::Edit(text_edit) =
        item.text_edit.clone().expect("a textEdit")
    else {
        panic!("a plain TextEdit");
    };
    // Hand-computed UTF-16 columns on line 2: the value starts after 36 units
    // (the four CJK characters before it are four units but twelve bytes), so
    // the name segment spans units 44..48 there.
    assert_eq!(
        (
            text_edit.range.start.line,
            text_edit.range.start.character,
            text_edit.range.end.line,
            text_edit.range.end.character
        ),
        (2, 44, 2, 48)
    );
    // The assertion above is only worth something because the byte columns
    // differ from the character columns.
    let line_start = text[..start].rfind('\n').map_or(0, |index| index + 1);
    assert_ne!(
        text_edit.range.start.character as usize,
        (start + 8) - line_start,
        "a byte-column projection would have passed by accident"
    );
}

// ------------------------------------------------------------ field contract

/// Each kind-bearing field of a Stage manifest, a document whose role cannot
/// carry a reference, and the positions the channel must not claim.
#[test]
fn config_resource_field_contract() {
    let io = support::io();
    let mut host = support::host(io);
    let text = "{\n  \"module\": {\n    \"name\": \"entry\",\n    \
                \"description\": \"$string:app_name\",\n    \"icon\": \"$media:icon\",\n    \
                \"pages\": \"$profile:main_pages\"\n  }\n}\n";
    host.open_document(Document::from_lsp(path_uri(MANIFEST), "json5", 1, text));
    let snapshot = host.snapshot();
    let uri = path_uri(MANIFEST);

    // `$string:` — the type segment offers kinds, the name segment the one
    // visible string declaration.
    let string_start = reference_start(text, "$string:app_name");
    assert_eq!(
        labels(&completion(&snapshot, &uri, text, string_start + 4)),
        vec!["string", "strarray"],
        "`$str|` narrows the kinds"
    );
    assert_eq!(
        labels(&completion(&snapshot, &uri, text, string_start + 8)),
        vec!["app_name"],
        "`$string:|` offers every visible name"
    );
    assert_eq!(
        labels(&completion(&snapshot, &uri, text, string_start + 11)),
        vec!["app_name"],
        "`$string:app|` narrows the names"
    );

    // `$media:` — media names are the file stems under `base/media/`.
    let media_start = reference_start(text, "$media:icon");
    assert_eq!(
        labels(&completion(&snapshot, &uri, text, media_start + 7)),
        vec!["icon"]
    );
    // The kind segment is completed too, so a half-written `$med` still works.
    assert_eq!(
        labels(&completion(&snapshot, &uri, text, media_start + 4)),
        vec!["media"]
    );

    // `$profile:` — three profile files, so a prefix really filters.
    let profile_start = reference_start(text, "$profile:main_pages");
    assert_eq!(
        labels(&completion(&snapshot, &uri, text, profile_start + 9)),
        vec!["backup_config", "main_pages", "router_map"],
        "an empty name prefix offers every visible profile, in name order"
    );
    assert_eq!(
        labels(&completion(&snapshot, &uri, text, profile_start + 10)),
        vec!["main_pages"],
        "`$profile:m|` filters the set"
    );

    // A key position and a plain value are not reference segments: the schema's
    // own verdict answers them. This role has no schema in the fixture, so the
    // empty answer is honestly incomplete rather than a resource claim.
    let key = text.find("\"description\"").expect("the key");
    let key_list = completion(&snapshot, &uri, text, key);
    assert!(labels(&key_list).is_empty(), "{:?}", key_list.items);
    assert!(
        key_list.is_incomplete,
        "a key position is the schema's answer, not a resource one"
    );
    let plain = text.find("\"entry\"").expect("the plain value") + 2;
    assert!(
        labels(&completion(&snapshot, &uri, text, plain)).is_empty(),
        "a plain string is not a reference"
    );

    // `$rawfile:` is a different family: the resource layer must
    // decline it rather than answer it with resource names.
    let rawfile = manifest_with("$rawfile:icon");
    let rawfile_start = reference_start(&rawfile, "$rawfile:icon");
    host.change(
        &uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: rawfile.clone(),
        }],
    )
    .expect("the change applies");
    let snapshot = host.snapshot();
    let list = completion(&snapshot, &uri, &rawfile, rawfile_start + 12);
    assert!(
        labels(&list).is_empty(),
        "`$rawfile:` earns no resource candidate: {:?}",
        list.items
    );

    // A role that cannot carry a reference keeps its schema answer: the module
    // build profile's `apiType` is an enum, and the enum — not the string names
    // a `$string:` value offers elsewhere — is what comes back.
    let profile_uri = path_uri(support::BUILD_PROFILE);
    let profile_text = "{\n  \"apiType\": \"$string:app_name\",\n  \"modules\": []\n}\n";
    host.open_document(Document::from_lsp(&profile_uri, "json5", 1, profile_text));
    let snapshot = host.snapshot();
    let value = profile_text.find("$string:app_name").expect("the value");
    assert_eq!(
        labels(&completion(&snapshot, &profile_uri, profile_text, value)),
        vec!["\"fa\"", "\"stage\""],
        "a build-profile value is not a resource reference: the schema's own enum \
         answer comes back, spelled the way the schema channel labels a value"
    );
}

// -------------------------------------------------- no schema and partials

/// The reference channel is schema-independent: with no DevEco root at all the
/// same candidates arrive, and the boundary spellings behave.
#[test]
fn config_resource_no_schema_and_partial() {
    let io = support::io();
    let mut host = support::host_without_deveco(io.clone());
    assert_eq!(
        host.snapshot().config().registry.completeness(),
        &SchemaCompleteness::Missing,
        "the fixture really has no schema"
    );

    let reference = "$string:app_name";
    let text = manifest_with(reference);
    host.open_document(Document::from_lsp(
        path_uri(MANIFEST),
        "json5",
        1,
        text.clone(),
    ));
    let snapshot = host.snapshot();
    let uri = path_uri(MANIFEST);
    assert!(
        snapshot
            .config()
            .registry
            .identity(arkts_lsp::config_lang::ConfigRole::ModuleManifest)
            .is_none(),
        "the role claims no schema"
    );
    io.clear_log();

    let start = reference_start(&text, reference);
    // The same answers the schema-bearing fixture gives.
    assert_eq!(
        labels(&completion(&snapshot, &uri, &text, start + 7)),
        vec!["string"]
    );
    let list = completion(&snapshot, &uri, &text, start + 16);
    assert_eq!(labels(&list), vec!["app_name"]);
    assert!(
        !list.is_incomplete,
        "a resource answer over a complete index is complete with no schema"
    );

    // A bare `$`: the whole kind set, inserted after the `$` and before the
    // closing quote.
    let bare = manifest_with("$");
    host.change(
        &uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: bare.clone(),
        }],
    )
    .expect("the change applies");
    let snapshot = host.snapshot();
    let bare_start = reference_start(&bare, "\"$\"") + 1;
    let bare_list = completion(&snapshot, &uri, &bare, bare_start);
    assert_eq!(
        labels(&bare_list),
        KINDS.to_vec(),
        "a bare `$` is a reference whose kind is not typed yet"
    );
    assert_eq!(
        edit_of(&bare, &bare_list.items[0]),
        (bare_start + 1, bare_start + 1, "string".to_string()),
        "the edit lands between `$` and the quote"
    );

    // A missing type: the empty segment before the colon is completed.
    let no_type = manifest_with("$:app_name");
    host.change(
        &uri,
        3,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: no_type.clone(),
        }],
    )
    .expect("the change applies");
    let snapshot = host.snapshot();
    let no_type_start = reference_start(&no_type, "$:app_name");
    let list = completion(&snapshot, &uri, &no_type, no_type_start);
    assert_eq!(labels(&list), KINDS.to_vec());
    assert_eq!(
        edit_of(&no_type, &list.items[0]),
        (no_type_start + 1, no_type_start + 1, "string".to_string()),
        "a missing type is inserted between `$` and `:`"
    );

    // A missing name: the empty segment after the colon is completed.
    let no_name = manifest_with("$string:");
    host.change(
        &uri,
        4,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: no_name.clone(),
        }],
    )
    .expect("the change applies");
    let snapshot = host.snapshot();
    let no_name_start = reference_start(&no_name, "$string:");
    let list = completion(&snapshot, &uri, &no_name, no_name_start + 8);
    assert_eq!(labels(&list), vec!["app_name"]);
    let (from, to, inserted) = edit_of(&no_name, &list.items[0]);
    assert_eq!((from, to), (no_name_start + 8, no_name_start + 8));
    let mut applied = no_name.clone();
    applied.replace_range(from..to, &inserted);
    assert!(applied.contains("\"$string:app_name\""), "{applied}");

    // The caret on the literal's own opening quote is still inside the literal:
    // the ETS `$r` channel clamps a caret anywhere in the quoted argument the
    // same way, so both channels agree this position is the resource layer's.
    // The caret is before the `$`, so the type segment is what is completed.
    let list = completion(&snapshot, &uri, &no_name, no_name_start - 1);
    assert_eq!(
        labels(&list),
        KINDS.to_vec(),
        "the literal's own quote is still the literal's position"
    );

    // A caret inside a plain value — the module's own name — is not a reference
    // position at all: this layer does not own it, so the schema's answer stands
    // (here: nothing at all, because the fixture has no schema).
    let plain = reference_start(&no_name, "\"entry\"") + 2;
    let list = completion(&snapshot, &uri, &no_name, plain);
    assert!(labels(&list).is_empty(), "{:?}", list.items);
    assert!(list.is_incomplete);

    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a configuration query reads no provider path"
    );
    assert_eq!(io.read_count(), 0);
}

// ------------------------------------------------------------------ failure

/// A name no visible scope declares earns no candidate, and the *real*
/// diagnostic is untouched: completion says "nothing here", diagnostics says the
/// reference is missing, over a complete index.
#[test]
fn a_missing_reference_completes_nothing_and_still_diagnoses() {
    let io = support::io();
    let mut host = support::host(io);
    let reference = "$string:app_gone";
    let text = manifest_with(reference);
    host.open_document(Document::from_lsp(
        path_uri(MANIFEST),
        "json5",
        1,
        text.clone(),
    ));
    let snapshot = host.snapshot();
    let uri = path_uri(MANIFEST);

    let start = reference_start(&text, reference);
    // The whole name is typed: the prefix matches nothing, and the merged index
    // is complete, so the empty answer is definite rather than a guess.
    let list = completion(&snapshot, &uri, &text, start + reference.len());
    assert!(labels(&list).is_empty(), "{:?}", list.items);
    assert!(
        !list.is_incomplete,
        "an empty answer over a complete index is not incompleteness"
    );
    // The name segment is still owned: a shorter prefix of the same text is
    // answered from the same set.
    assert_eq!(
        labels(&completion(&snapshot, &uri, &text, start + 9)),
        vec!["app_name"],
        "`$string:a|` still offers what is declared"
    );

    let report = config::config_pull_diagnostics(&snapshot, &uri).expect("a report");
    let diagnostic = report
        .items
        .iter()
        .find(|item| matches!(&item.code, Some(lsp_types::NumberOrString::String(code)) if code == "resource-missing"))
        .unwrap_or_else(|| panic!("the missing reference is reported: {:?}", report.items));
    assert_eq!(
        diagnostic.range,
        lsp_types::Range {
            start: position_at(&text, start),
            end: position_at(&text, start + reference.len()),
        },
        "the diagnostic covers the reference's exact range"
    );
    assert_eq!(diagnostic.source.as_deref(), Some("resource"));
}

// ------------------------------------------------------------------ cleanup

/// An overlay edit, a watcher delete and a close each withdraw or restore the
/// candidate with no residue and no provider read.
///
/// The caret sits in the **name** segment right after the `:`, where the prefix
/// is empty and the answer is the whole visible name set: an expectation taken
/// at a narrowed prefix could not tell a withdrawn identity from one the prefix
/// simply excluded.
#[test]
fn config_resource_overlay_cleanup() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let text = manifest_with("$string:");
    let manifest_uri = path_uri(MANIFEST);
    let element_uri = path_uri(support::ELEMENT);
    let dark_uri = path_uri(support::ELEMENT_DARK);
    host.open_document(Document::from_lsp(
        manifest_uri.clone(),
        "json5",
        1,
        text.clone(),
    ));
    let caret = reference_start(&text, "$string:") + "$string:".len();

    let list = completion(&host.snapshot(), &manifest_uri, &text, caret);
    assert_eq!(
        labels(&list),
        vec!["app_name"],
        "the published declarations answer"
    );
    io.clear_log();

    // An unsaved overlay on the base declaration file replaces what the query
    // sees for that variant: the qualifier variant still declares `app_name`,
    // and the overlay's own declaration joins it.
    host.open_document(Document::from_lsp(
        &element_uri,
        "json",
        2,
        "{ \"string\": [ { \"name\": \"from_overlay\", \"value\": \"o\" } ] }\n",
    ));
    let list = completion(&host.snapshot(), &manifest_uri, &text, caret);
    assert_eq!(
        labels(&list),
        vec!["app_name", "from_overlay"],
        "the overlay's declarations are the ones the query sees"
    );

    // Typing the qualifier variant's declaration away too withdraws `app_name`
    // entirely: only the overlay's own name is left.
    host.open_document(Document::from_lsp(
        &dark_uri,
        "json",
        2,
        "{ \"string\": [] }\n",
    ));
    let list = completion(&host.snapshot(), &manifest_uri, &text, caret);
    assert_eq!(
        labels(&list),
        vec!["from_overlay"],
        "the withdrawn identity is gone from the candidates"
    );

    // An empty base overlay leaves nothing: the identity has no declaration in
    // any visible variant. Closing both returns to the published documents.
    host.change(
        &element_uri,
        3,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "{ \"string\": [] }\n".to_string(),
        }],
    )
    .expect("the change applies");
    let list = completion(&host.snapshot(), &manifest_uri, &text, caret);
    assert!(labels(&list).is_empty(), "{:?}", list.items);
    assert!(
        !list.is_incomplete,
        "an empty candidate set over a complete index is not incompleteness"
    );

    assert!(host.close(&element_uri));
    assert!(host.close(&dark_uri));
    let list = completion(&host.snapshot(), &manifest_uri, &text, caret);
    assert_eq!(
        labels(&list),
        vec!["app_name"],
        "closing falls back to the published documents"
    );
    // The two overlay steps and the two closes re-derived the resource surface
    // from the **frozen** inputs: no read, and no query read either.
    assert_eq!(
        io.read_count(),
        0,
        "an overlay edit and a close read nothing"
    );
    assert_eq!(host.snapshot().provider_reads(), 0);

    // A watcher delete of both declaration files withdraws the identity for
    // real, and recreating them restores it. The watcher's own observation of
    // the provider is a load step, not a query read: the queries themselves
    // still touch nothing.
    assert!(io.remove(support::ELEMENT));
    assert!(io.remove(support::ELEMENT_DARK));
    host.apply_watched_changes(&[
        WatchedChange::new(support::ELEMENT, WatchedChangeKind::Deleted),
        WatchedChange::new(support::ELEMENT_DARK, WatchedChangeKind::Deleted),
    ]);
    let list = completion(&host.snapshot(), &manifest_uri, &text, caret);
    assert!(
        labels(&list).is_empty(),
        "the deleted declarations are gone from the candidates: {:?}",
        list.items
    );

    io.add_file(
        support::ELEMENT,
        "{ \"string\": [ { \"name\": \"app_name\", \"value\": \"App\" } ] }\n",
    );
    io.add_file(
        support::ELEMENT_DARK,
        "{ \"string\": [ { \"name\": \"app_name\", \"value\": \"Dark\" } ] }\n",
    );
    host.apply_watched_changes(&[
        WatchedChange::new(support::ELEMENT, WatchedChangeKind::Created),
        WatchedChange::new(support::ELEMENT_DARK, WatchedChangeKind::Created),
    ]);
    let snapshot = host.snapshot();
    let list = completion(&snapshot, &manifest_uri, &text, caret);
    assert_eq!(
        labels(&list),
        vec!["app_name"],
        "the recreated declarations are back"
    );

    assert_eq!(snapshot.provider_reads(), 0, "no query read the provider");
}
