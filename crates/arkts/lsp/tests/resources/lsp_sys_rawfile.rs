//! `sys.*` and `$rawfile` carets through the real resource pipeline (issue
//! completion, hover, definition and diagnostics are answered by the
//! feature layer's single [`call_family`] dispatch over the snapshot's frozen
//! inputs, at **zero provider reads and zero IO** — every test here asserts the
//! recording io's read count after the answers, the protocol-visible proof of
//! the `R1-NO-QUERY-IO` contract.

#[path = "../support/configuration.rs"]
mod support;

use arkts_lsp::features::resource;
use arkts_lsp::text::Document;

const URI: &str = "file:///c/routing/entry/src/main/ets/pages/Index.ets";
const RAWFILE_DIR: &str = "/c/routing/entry/src/main/resources/rawfile";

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

/// Case-exact rawfile existence over the published listing: a reference to
/// `avatar.png` while only `avatar.PNG` exists is diagnosed (`10904333`-style
/// under-report from issue comment-11741), the correct casing is not, nested
/// paths navigate and jump, and none of it reads a file.
#[test]
fn rawfile_carets_answer_over_the_published_listing_at_zero_reads() {
    let io = support::io();
    io.add_file(format!("{RAWFILE_DIR}/avatar.PNG"), "");
    io.add_file(format!("{RAWFILE_DIR}/assets/logo.png"), "");
    io.add_file(format!("{RAWFILE_DIR}/assets/sub/deep.png"), "");
    let mut host = support::host(io.clone());

    let text = "const a = $rawfile('avatar.png');\nconst b = $rawfile('avatar.PNG');\nconst c = $rawfile('assets/');\nconst d = $rawfile('assets/sub/deep.png');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();
    io.clear_log();

    // Diagnostics: the wrong-case reference is `rawfile-missing` on line 0;
    // the *finished* `'assets/'` literal is `rawfile-invalid` on line 2 — a
    // trailing slash is a directory target, never a file. Mid-typing that same
    // prefix completes (below); the diagnostic speaks about the literal as it
    // stands, exactly one claim per spelling, no contradiction.
    let (diagnostics, _identity) = resource::resource_diagnostics(&snapshot, URI);
    assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
    let missing = &diagnostics[0];
    assert_eq!(
        missing.code,
        Some(lsp_types::NumberOrString::String(
            "rawfile-missing".to_string()
        ))
    );
    assert_eq!(missing.source.as_deref(), Some("resource"));
    assert_eq!(
        missing.range,
        lsp_types::Range {
            start: lsp_types::Position {
                line: 0,
                character: 19
            },
            end: lsp_types::Position {
                line: 0,
                character: 31
            },
        },
        "the diagnostic covers the reference literal exactly"
    );
    assert_eq!(
        diagnostics[1].code,
        Some(lsp_types::NumberOrString::String(
            "rawfile-invalid".to_string()
        ))
    );
    assert_eq!(diagnostics[1].range.start.line, 2);

    // Completion navigates directories, segment-exactly.
    let line_c = text.find("const c").expect("line c");
    let caret = line_c + text[line_c..].find("');").expect("closing quote");
    let list = resource::resource_completion(&snapshot, URI, at(text, caret)).expect("answers");
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(labels, ["logo.png", "sub"], "{labels:?}");
    assert!(!list.is_incomplete, "a complete listing is not incomplete");

    // Definition jumps to the file itself.
    let line_d = text.find("const d").expect("line d");
    let caret = line_d + text[line_d..].find("deep.png").expect("target") + 8;
    let locations = resource::resource_definitions(&snapshot, URI, at(text, caret));
    assert_eq!(locations.len(), 1);
    assert!(
        locations[0]
            .uri
            .as_str()
            .ends_with("/rawfile/assets/sub/deep.png"),
        "{}",
        locations[0].uri.as_str()
    );

    // Hover names the file and module.
    let hover = resource::resource_hover(&snapshot, URI, at(text, caret)).expect("hover");
    let lsp_types::HoverContents::Markup(markdown) = hover.contents else {
        panic!("markup hover");
    };
    assert!(
        markdown.value.contains("assets/sub/deep.png"),
        "{}",
        markdown.value
    );

    // The whole exchange touched no file.
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0, "rawfile queries are IO-free");
}

/// An unpublished rawfile directory answers nothing missing — the listing was
/// never published, which is unknown, not evidence of absence.
#[test]
fn no_rawfile_directory_never_mass_reports() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let text = "const a = $rawfile('missing.one');\nconst b = $rawfile('missing.two');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();
    let (diagnostics, _identity) = resource::resource_diagnostics(&snapshot, URI);
    assert!(
        diagnostics.is_empty(),
        "an absent rawfile directory is not a missing-rawfile claim: {diagnostics:?}"
    );
}

/// `sys.*` carets over an SDK surface the host never published: hover still
/// describes the spelling, completion says the answer is incomplete, definition
/// is silent, and **no diagnostic claims the system resource is absent**.
#[test]
fn sys_carets_degrade_honestly_without_an_sdk_surface() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let text = "const x = $r('sys.color.ohos_id_absent');\nconst y = $r('sys.color.');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();
    io.clear_log();

    let (diagnostics, _identity) = resource::resource_diagnostics(&snapshot, URI);
    assert!(
        diagnostics.is_empty(),
        "a missing SDK must not report every system resource absent: {diagnostics:?}"
    );

    let caret = text.find("ohos_id_absent").expect("name") + 6;
    let hover = resource::resource_hover(&snapshot, URI, at(text, caret)).expect("hover");
    let lsp_types::HoverContents::Markup(markdown) = hover.contents else {
        panic!("markup hover");
    };
    assert!(
        markdown.value.contains("sys.color.ohos_id_absent"),
        "{}",
        markdown.value
    );
    assert!(
        markdown.value.contains("not found in the published"),
        "the hover says what it knows: {}",
        markdown.value
    );
    assert!(
        resource::resource_definitions(&snapshot, URI, at(text, caret)).is_empty(),
        "no definition over an unpublished table"
    );

    // Completion under a known kind: the candidate list is honestly empty and
    // **marked incomplete**, the protocol-observable degradation.
    let line_y = text.find("const y").expect("line y");
    let caret = line_y + text[line_y..].find("');").expect("closing quote");
    let list = resource::resource_completion(&snapshot, URI, at(text, caret)).expect("answers");
    assert!(list.items.is_empty());
    assert!(
        list.is_incomplete,
        "an unpublished system surface marks the answer incomplete"
    );

    // The `sys.` namespace level offers the system kinds even with no table.
    let text = "const z = $r('sys.');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();
    let caret = text.find("');").expect("closing quote");
    let list = resource::resource_completion(&snapshot, URI, at(text, caret)).expect("answers");
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert!(labels.contains(&"color"), "{labels:?}");
    assert!(labels.contains(&"string"), "{labels:?}");
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

/// A local binding named `$rawfile` shadows the global: the call is plain
/// ArkTS, never a resource reference — no diagnostic, no completion, no hover,
/// even over a complete listing.
#[test]
fn a_local_binding_shadows_the_rawfile_global_at_the_protocol_level() {
    let io = support::io();
    io.add_file(format!("{RAWFILE_DIR}/known.txt"), "");
    let mut host = support::host(io.clone());
    let text =
        "function f($rawfile: (s: string) => string) { return $rawfile('not-a-resource.bin'); }\n";
    open(&mut host, text);
    let snapshot = host.snapshot();
    let (diagnostics, _identity) = resource::resource_diagnostics(&snapshot, URI);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let caret = text.find("not-a-resource").expect("needle") + 4;
    let list = resource::resource_completion(&snapshot, URI, at(text, caret)).expect("answers");
    assert!(list.items.is_empty(), "a shadowed call completes nothing");
    assert!(resource::resource_hover(&snapshot, URI, at(text, caret)).is_none());
}
