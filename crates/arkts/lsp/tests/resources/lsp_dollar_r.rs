//! ETS `$r('app.kind.name')` features through the resource pipeline (channel C
//! deliverable 3's resource half and deliverable 5's open-file path).
//!
//! The `$r` occurrences come from the document's real ArkTS parse; the answers
//! come from the resource index the state owner built at load time. Everything
//! is asserted at zero provider reads.

#[path = "../support/configuration.rs"]
mod support;

use arkts_lsp::features::resource;
use arkts_lsp::text::Document;

const URI: &str = "file:///c/routing/entry/src/main/ets/pages/Index.ets";

/// The line/character of a byte offset in an ASCII document.
fn at(text: &str, byte: usize) -> lsp_types::Position {
    let line_start = text[..byte].rfind('\n').map(|index| index + 1).unwrap_or(0);
    let line = text[..byte].matches('\n').count() as u32;
    lsp_types::Position {
        line,
        character: (byte - line_start) as u32,
    }
}

fn open(host: &mut arkts_lsp::analysis::host::AnalysisHost, text: &str) {
    host.open_document(Document::from_lsp(URI, "ets", 1, text));
}

/// `$r('app.string.|')` offers the declared names, with the variant count in
/// the detail; `$r('app.|')` offers the kinds.
#[test]
fn dollar_r_completion_is_segment_aware() {
    let io = support::io();
    let mut host = support::host(io.clone());
    // A partial final segment, so the replacement range is observable.
    let text = "const t = $r('app.string.ap');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();
    io.clear_log();

    let caret = text.find("');").expect("the closing quote");
    let list = resource::resource_completion(&snapshot, URI, at(text, caret)).expect("$r answers");
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert!(labels.contains(&"app_name"), "{labels:?}");
    assert!(!list.is_incomplete, "a complete index is not incomplete");

    // The replacement covers only the `ap` segment, never `app.string.` and
    // never the quotes.
    let item = list
        .items
        .iter()
        .find(|item| item.label == "app_name")
        .expect("the app_name candidate");
    let Some(lsp_types::CompletionTextEdit::Edit(edit)) = &item.text_edit else {
        panic!("a text edit is expected");
    };
    let replaced = &text[edit.range.start.character as usize..edit.range.end.character as usize];
    assert_eq!(replaced, "ap", "the replaced segment");
    assert_eq!(
        item.detail.as_deref(),
        Some("2 declarations"),
        "the detail names the variant count"
    );

    // Closed namespace, kind and key leading edges do not expand the literal.
    let text = "const t = $r('app.string.app_name');\n";
    for caret in [
        text.find("app.string").expect("the namespace"),
        text.find("app.string").expect("the namespace") + "app.".len(),
        text.find("app_name").expect("the key"),
    ] {
        open(&mut host, text);
        let snapshot = host.snapshot();
        let list =
            resource::resource_completion(&snapshot, URI, at(text, caret)).expect("$r answers");
        assert!(
            list.items.is_empty(),
            "a closed literal does not expand: {list:?}"
        );
    }
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

/// Definition and hover resolve to the declaration(s): base first, every
/// qualifier variant, and a media declaration at the file itself.
#[test]
fn dollar_r_definition_and_hover_resolve_the_resource_identity() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let text = "const t = $r('app.string.app_name');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();
    io.clear_log();

    let position = at(
        text,
        text.find("app.string.app_name").expect("the reference"),
    );
    let locations = resource::resource_definitions(&snapshot, URI, position);
    assert_eq!(locations.len(), 2, "{locations:?}");
    assert!(
        locations[0]
            .uri
            .as_str()
            .ends_with("/base/element/string.json"),
        "base first: {}",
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

    let hover = resource::resource_hover(&snapshot, URI, position).expect("a resource hover");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(
        markup.value.contains("app.string.app_name"),
        "{}",
        markup.value
    );
    assert!(
        markup.value.contains("base value: `App`"),
        "{}",
        markup.value
    );
    assert!(
        markup.value.contains("variants: 2 (base, dark)"),
        "{}",
        markup.value
    );
    assert!(
        !markup.value.to_ascii_lowercase().contains("device"),
        "hover must not claim which qualifier a device picks: {}",
        markup.value
    );

    // A media declaration has no text; its range is the file's own `(0,0)`.
    let text = "const t = $r('app.media.icon');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();
    let position = at(text, text.find("app.media.icon").expect("the reference"));
    let locations = resource::resource_definitions(&snapshot, URI, position);
    assert_eq!(locations.len(), 1, "{locations:?}");
    assert!(
        locations[0].uri.as_str().ends_with("/base/media/icon.png"),
        "{}",
        locations[0].uri.as_str()
    );
    assert_eq!(
        (
            locations[0].range.start.line,
            locations[0].range.start.character,
            locations[0].range.end.line,
            locations[0].range.end.character,
        ),
        (0, 0, 0, 0)
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

/// A missing resource is reported only over a complete index.
#[test]
fn a_missing_resource_is_diagnosed_over_a_complete_index() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let text = "const t = $r('app.string.nope');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();
    io.clear_log();

    let (items, _identity) = resource::resource_diagnostics(&snapshot, URI);
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(
        items[0].code,
        Some(lsp_types::NumberOrString::String(
            "resource-missing".to_string()
        ))
    );
    assert_eq!(items[0].source.as_deref(), Some("resource"));
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}
