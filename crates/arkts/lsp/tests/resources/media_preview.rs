//! Hover previews for `$r('app.media.*')` resources.
//!
//! The preview is a `data:` image in the resource hover Markdown: it is the one
//! image source the hover client's renderer parses without a file resolver, so the
//! assertion parses the answer with the workspace's CommonMark parser instead
//! of only looking for a substring. The resource metadata stays in front of
//! the preview, the file URI beside it is the crate's one URI encoder
//! (Windows spelling pinned by the text tests), and a media file without
//! loaded preview bytes keeps a textual answer rather than a broken image.

#[path = "../support/configuration.rs"]
mod support;

use arkts_lsp::features::{config, resource, routing};
use arkts_lsp::text::Document;
use base64::Engine as _;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

const URI: &str = "file:///c/routing/entry/src/main/ets/pages/Index.ets";
const RED_PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00];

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

fn hover_markdown(
    snapshot: &arkts_lsp::analysis::snapshot::AnalysisSnapshot,
    text: &str,
) -> String {
    let position = at(text, text.find("app.media.").expect("the resource literal"));
    let hover = resource::resource_hover(snapshot, URI, position).expect("a media hover");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("a markup hover");
    };
    assert_eq!(markup.kind, lsp_types::MarkupKind::Markdown);
    markup.value
}

/// The `(alt, destination)` pair of every Markdown image, through CommonMark.
fn images(markdown: &str) -> Vec<(String, String)> {
    let mut images: Vec<(String, String)> = Vec::new();
    let mut alt = String::new();
    let mut inside = false;
    for event in Parser::new_ext(markdown, Options::empty()) {
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                images.push((String::new(), dest_url.to_string()));
                alt.clear();
                inside = true;
            }
            Event::Text(text) if inside => alt.push_str(&text),
            Event::End(TagEnd::Image) => {
                if let Some(image) = images.last_mut() {
                    image.0 = std::mem::take(&mut alt);
                }
                inside = false;
            }
            _ => {}
        }
    }
    images
}

/// Decode a `data:<mime>;base64,<payload>` destination.
fn decode_data_uri(destination: &str) -> (String, Vec<u8>) {
    let rest = destination.strip_prefix("data:").expect("a data: URL");
    let (metadata, payload) = rest.split_once(',').expect("a data: URL payload");
    let (mime, encoding) = metadata.split_once(';').expect("a data: URL encoding");
    assert_eq!(
        encoding, "base64",
        "the hover client accepts only base64 data URLs"
    );
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .expect("valid base64");
    (mime.to_string(), bytes)
}

#[test]
fn a_media_hover_previews_the_base_and_qualified_variants_and_keeps_metadata() {
    let io = support::io();
    io.add_bytes(support::MEDIA_DARK, support::MEDIA_DARK_BYTES);
    let mut host = support::host(io.clone());
    // The load reads preview bytes once, for the base and the qualified image.
    let mut reads = io.byte_reads();
    reads.sort();
    let mut expected = vec![
        std::path::PathBuf::from(support::MEDIA_DARK),
        std::path::PathBuf::from(support::MEDIA),
    ];
    expected.sort();
    assert_eq!(reads, expected);
    let text = "const t = $r('app.media.icon');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();
    io.clear_log();

    let markdown = hover_markdown(&snapshot, text);

    // The metadata the resource hover already carried is still there, ahead of
    // the preview, and the identity still resolves to the base declaration.
    for fact in [
        "### app.media.icon",
        "- kind: `media`",
        "- value kind: `string`",
        "- declared in: `/c/routing/entry/src/main/resources/base/media/icon.png`",
        "- variant: base",
        "- variants: 2 (base, dark)",
    ] {
        assert!(
            markdown.contains(fact),
            "missing metadata {fact:?}: {markdown}"
        );
    }
    // The clickable file links are the crate's percent-encoded file URIs.
    assert!(
        markdown.contains(
            "[icon.png](<file:///c/routing/entry/src/main/resources/base/media/icon.png>)"
        ),
        "{markdown}"
    );
    assert!(
        markdown.contains(
            "[icon.png](<file:///c/routing/entry/src/main/resources/dark/media/icon.png>)"
        ),
        "{markdown}"
    );

    // The hover client's CommonMark reader sees two images, each carrying its variant label
    // and the exact bytes of its own file as a `data:image/png;base64` URL.
    let rendered = images(&markdown);
    assert_eq!(rendered.len(), 2, "{rendered:?}\n{markdown}");
    assert_eq!(rendered[0].0, "icon (base)");
    assert_eq!(rendered[1].0, "icon (dark)");
    for (index, expected) in [support::MEDIA_BYTES, support::MEDIA_DARK_BYTES]
        .into_iter()
        .enumerate()
    {
        let (mime, bytes) = decode_data_uri(&rendered[index].1);
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, expected);
    }
    // No base was picked for the device; both visible variants are shown.
    assert!(
        !markdown.to_ascii_lowercase().contains("device"),
        "{markdown}"
    );

    // Both the painted metadata and the preview came from frozen inputs.
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0, "the hover reads no provider input");
}

#[test]
fn a_media_without_loaded_preview_bytes_keeps_textual_metadata() {
    let io = support::io();
    // Replace the fixture's real PNG bytes with empty text: the file still
    // exists in the listing and the declaration still resolves, but there is
    // no image payload the loader could publish for the preview.
    io.add_file(support::MEDIA, "");
    let mut host = support::host(io.clone());
    let text = "const t = $r('app.media.icon');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();
    io.clear_log();

    let markdown = hover_markdown(&snapshot, text);
    assert!(markdown.contains("### app.media.icon"), "{markdown}");
    assert!(markdown.contains("- kind: `media`"), "{markdown}");
    assert!(
        markdown
            .contains("- declared in: `/c/routing/entry/src/main/resources/base/media/icon.png`"),
        "{markdown}"
    );
    assert!(
        markdown.contains(
            "[icon.png](<file:///c/routing/entry/src/main/resources/base/media/icon.png>)"
        ),
        "the file URI survives as the textual fallback: {markdown}"
    );
    assert!(
        markdown.contains("Preview unavailable: image bytes are unavailable in this snapshot"),
        "{markdown}"
    );
    assert!(
        images(&markdown).is_empty(),
        "no broken image markdown: {markdown}"
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

#[test]
fn a_non_image_media_resource_says_why_it_has_no_preview() {
    let io = support::io();
    io.add_bytes(
        "/c/routing/entry/src/main/resources/base/media/sound.mp3",
        RED_PNG,
    );
    let mut host = support::host(io.clone());
    let text = "const t = $r('app.media.sound');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();
    io.clear_log();

    let markdown = hover_markdown(&snapshot, text);
    assert!(markdown.contains("### app.media.sound"), "{markdown}");
    assert!(
        markdown.contains(
            "[sound.mp3](<file:///c/routing/entry/src/main/resources/base/media/sound.mp3>)"
        ),
        "{markdown}"
    );
    assert!(
        markdown.contains("Preview unavailable: not a previewable image format."),
        "{markdown}"
    );
    assert!(
        images(&markdown).is_empty(),
        "an audio preview is not an image: {markdown}"
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

#[test]
fn an_oversized_image_is_a_textual_fallback_not_a_preview() {
    let io = support::io();
    let large = vec![0u8; arkts_lsp::resources::preview::MAX_PREVIEW_BYTES + 1];
    io.add_bytes(support::MEDIA, large);
    let mut host = support::host(io.clone());
    let text = "const t = $r('app.media.icon');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();

    let markdown = hover_markdown(&snapshot, text);
    assert!(markdown.contains("### app.media.icon"), "{markdown}");
    assert!(
        markdown.contains("Preview unavailable: image bytes are unavailable in this snapshot"),
        "{markdown}"
    );
    assert!(images(&markdown).is_empty(), "{markdown}");
    assert_eq!(snapshot.provider_reads(), 0);
}

#[test]
fn a_watched_media_change_replaces_the_preview() {
    use arkts_lsp::analysis::host::{WatchedChange, WatchedChangeKind};

    let io = support::io();
    let mut host = support::host(io.clone());
    let text = "const t = $r('app.media.icon');\n";
    open(&mut host, text);
    let before = hover_markdown(&host.snapshot(), text);
    let images_before = images(&before);
    assert_eq!(images_before.len(), 1, "{before}");
    assert_eq!(decode_data_uri(&images_before[0].1).1, support::MEDIA_BYTES);

    // Replace the file's bytes on the provider and announce the change.
    let replacement = [
        b'\x89', b'P', b'N', b'G', b'r', b'e', b'p', b'l', b'a', b'c', b'e', b'd',
    ];
    io.add_bytes(support::MEDIA, replacement);
    host.apply_watched_changes(&[WatchedChange::new(
        support::MEDIA,
        WatchedChangeKind::Changed,
    )]);

    let after = hover_markdown(&host.snapshot(), text);
    let images_after = images(&after);
    assert_eq!(images_after.len(), 1, "{after}");
    assert_eq!(decode_data_uri(&images_after[0].1).1, replacement);
    assert!(
        !after.contains(&base64::engine::general_purpose::STANDARD.encode(support::MEDIA_BYTES)),
        "the old image payload is gone: {after}"
    );
}

#[test]
fn a_plain_text_client_gets_the_file_uri_fallback_without_image_markup() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let text = "const t = $r('app.media.icon');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();
    io.clear_log();
    let position = at(text, text.find("app.media.").expect("the resource literal"));

    let hover =
        resource::resource_hover_as(&snapshot, URI, position, lsp_types::MarkupKind::PlainText)
            .expect("a plain-text resource hover");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("a markup hover");
    };
    assert_eq!(markup.kind, lsp_types::MarkupKind::PlainText);
    assert!(markup.value.contains("app.media.icon"), "{}", markup.value);
    assert!(markup.value.contains("kind: media"), "{}", markup.value);
    assert!(
        markup
            .value
            .contains("declared in: /c/routing/entry/src/main/resources/base/media/icon.png"),
        "{}",
        markup.value
    );
    assert!(
        markup
            .value
            .contains("icon.png (file:///c/routing/entry/src/main/resources/base/media/icon.png)"),
        "the textual fallback still names the file: {}",
        markup.value
    );
    assert!(!markup.value.contains("data:image"), "{}", markup.value);
    assert!(!markup.value.contains("!["), "{}", markup.value);
    assert!(!markup.value.contains("**"), "{}", markup.value);
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

#[test]
fn a_large_qualified_preview_stays_under_the_hover_byte_limit() {
    let io = support::io();
    let large = vec![0u8; arkts_lsp::resources::preview::MAX_PREVIEW_BYTES];
    io.add_bytes(support::MEDIA, large.clone());
    io.add_bytes(support::MEDIA_DARK, large);
    let mut host = support::host(io.clone());
    let text = "const t = $r('app.media.icon');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();

    let markdown = hover_markdown(&snapshot, text);
    assert!(
        markdown.len() < 100_000,
        "the hover client truncates a hover block at 100000 bytes: {}",
        markdown.len()
    );
    // The base preview is complete; the qualified one is omitted with a
    // textual reason rather than cut through its data URL.
    let rendered = images(&markdown);
    assert_eq!(rendered.len(), 1, "{rendered:?}");
    assert!(
        markdown.contains("Preview omitted: the hover preview size budget is exhausted."),
        "{markdown}"
    );
    assert!(
        !markdown.contains("image bytes are unavailable"),
        "{markdown}"
    );
}

/// A watched replacement that can no longer be previewed must withdraw the
/// previous image, not leave it on screen. The over-bound case goes through
/// `read_bytes`' size refusal; the unreadable case goes through its `Err`.
#[test]
fn a_watched_unpreviewable_replacement_withdraws_the_old_preview() {
    use arkts_lsp::analysis::host::{WatchedChange, WatchedChangeKind};

    for (label, poison) in [
        (
            "over-bound",
            Box::new(|io: &arkts_lsp::base_db::MemLoaderIo| {
                io.add_bytes(
                    support::MEDIA,
                    vec![0u8; arkts_lsp::resources::preview::MAX_PREVIEW_BYTES + 1],
                );
            }) as Box<dyn Fn(&arkts_lsp::base_db::MemLoaderIo)>,
        ),
        (
            "unreadable",
            Box::new(|io: &arkts_lsp::base_db::MemLoaderIo| {
                io.fail(support::MEDIA, "permission denied");
            }) as Box<dyn Fn(&arkts_lsp::base_db::MemLoaderIo)>,
        ),
    ] {
        let io = support::io();
        let mut host = support::host(io.clone());
        let text = "const t = $r('app.media.icon');\n";
        open(&mut host, text);
        let revision_before = host.snapshot().revision;
        let before = hover_markdown(&host.snapshot(), text);
        let old_payload = base64::engine::general_purpose::STANDARD.encode(support::MEDIA_BYTES);
        assert!(before.contains(&old_payload), "{label}: {before}");

        poison(&io);
        host.apply_watched_changes(&[WatchedChange::new(
            support::MEDIA,
            WatchedChangeKind::Changed,
        )]);

        let snapshot = host.snapshot();
        assert!(
            snapshot.revision > revision_before,
            "{label}: the withdrawal must move the store revision"
        );
        let after = hover_markdown(&snapshot, text);
        assert!(
            !after.contains(&old_payload),
            "{label}: the previous payload must be gone: {after}"
        );
        assert!(
            images(&after).is_empty(),
            "{label}: no stale image remains: {after}"
        );
        assert!(
            after.contains("Preview unavailable: image bytes are unavailable in this snapshot"),
            "{label}: {after}"
        );
        assert!(after.contains("### app.media.icon"), "{label}: {after}");
    }
}

/// A media file in `AppScope` is visible from the module and previews through
/// the same renderer.
#[test]
fn an_appscope_media_resource_previews() {
    const APP_MEDIA: &str = "/c/routing/AppScope/resources/base/media/app_icon.png";
    let io = support::io();
    io.add_bytes(APP_MEDIA, support::MEDIA_DARK_BYTES);
    let mut host = support::host(io.clone());
    let text = "const t = $r('app.media.app_icon');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();

    let markdown = hover_markdown(&snapshot, text);
    assert!(markdown.contains("### app.media.app_icon"), "{markdown}");
    assert!(
        markdown.contains("- declared in: `/c/routing/AppScope/resources/base/media/app_icon.png`"),
        "{markdown}"
    );
    let rendered = images(&markdown);
    assert_eq!(rendered.len(), 1, "{rendered:?}");
    assert_eq!(decode_data_uri(&rendered[0].1).1, support::MEDIA_DARK_BYTES);
}

/// `$media:icon` in a configuration document is the same resource answer as
/// the ETS `$r` reference, including the preview and its negotiated PlainText
/// fallback.
#[test]
fn a_configuration_media_reference_previews_and_respects_plain_text() {
    const MODULE_URI: &str = "file:///c/routing/entry/src/main/module.json5";
    const MODULE_TEXT: &str = "{\n  \"icon\": \"$media:icon\"\n}\n";
    let io = support::io();
    let mut host = support::host(io.clone());
    host.open_document(Document::from_lsp(MODULE_URI, "json5", 1, MODULE_TEXT));
    let snapshot = host.snapshot();
    io.clear_log();
    let position = at(
        MODULE_TEXT,
        MODULE_TEXT.find("$media:icon").expect("the reference"),
    );

    let markdown = config::config_hover(&snapshot, MODULE_URI, position).expect("a config hover");
    let lsp_types::HoverContents::Markup(markup) = markdown.contents else {
        panic!("a markup hover");
    };
    assert_eq!(markup.kind, lsp_types::MarkupKind::Markdown);
    let rendered = images(&markup.value);
    assert_eq!(rendered.len(), 1, "{rendered:?}\n{}", markup.value);
    assert_eq!(decode_data_uri(&rendered[0].1).1, support::MEDIA_BYTES);
    assert!(
        markup.value.contains("- kind: `media`"),
        "the config answer keeps the resource metadata: {}",
        markup.value
    );

    // Drive the same route `textDocument/hover` takes, so a dispatcher that
    // forgot to pass the negotiated kind cannot pass this test.
    let params = lsp_types::HoverParams {
        text_document_position_params: lsp_types::TextDocumentPositionParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: MODULE_URI.parse().expect("the module URI"),
            },
            position,
        },
        work_done_progress_params: Default::default(),
    };
    let plain = routing::document_hover(&snapshot, &params, lsp_types::MarkupKind::PlainText)
        .expect("a plain config hover");
    let lsp_types::HoverContents::Markup(markup) = plain.contents else {
        panic!("a markup hover");
    };
    assert_eq!(markup.kind, lsp_types::MarkupKind::PlainText);
    assert!(markup.value.contains("app.media.icon"), "{}", markup.value);
    assert!(
        markup
            .value
            .contains("icon.png (file:///c/routing/entry/src/main/resources/base/media/icon.png)"),
        "{}",
        markup.value
    );
    assert!(!markup.value.contains("data:image"), "{}", markup.value);
    assert!(!markup.value.contains("!["), "{}", markup.value);
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

/// A variant directory is project data. Its text must be escaped before it
/// reaches the hover Markdown, or a directory that spells an image opens a
/// second image in the preview header and the variant list. The name uses only
/// characters every supported filesystem accepts, so the regression also runs
/// on Windows; the newline/emphasis cases are covered by the escape unit tests.
#[test]
fn a_hostile_variant_directory_cannot_inject_markdown() {
    const HOSTILE: &str = "/c/routing/entry/src/main/resources/x![pwn](pwn.png)/media/icon.png";
    let io = support::io();
    io.add_bytes(HOSTILE, support::MEDIA_BYTES);
    let mut host = support::host(io.clone());
    let text = "const t = $r('app.media.icon');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();

    let markdown = hover_markdown(&snapshot, text);
    // Only the base and the qualified declaration's real previews exist.
    let rendered = images(&markdown);
    assert_eq!(rendered.len(), 2, "{rendered:?}\n{markdown}");
    assert!(
        rendered
            .iter()
            .all(|(_, destination)| destination != "pwn.png"),
        "the injected image destination must not exist: {rendered:?}"
    );
    assert!(!markdown.contains("![pwn](pwn.png)"), "{markdown}");
    // The metadata variant list is escaped too, not only the preview header.
    assert!(
        markdown.contains("x\\!\\[pwn\\]\\(pwn\\.png\\)"),
        "{markdown}"
    );
}

/// A media resource's name is its file stem. A stem that spells an image must
/// not become an image in the `###` heading; only the real preview remains.
#[test]
fn a_hostile_media_filename_cannot_inject_the_hover_heading() {
    const HOSTILE: &str = "/c/routing/entry/src/main/resources/base/media/x![pwn](pwn).png";
    let io = support::io();
    io.add_bytes(HOSTILE, support::MEDIA_BYTES);
    let mut host = support::host(io.clone());
    let text = "const t = $r('app.media.x![pwn](pwn)');\n";
    open(&mut host, text);
    let snapshot = host.snapshot();

    let markdown = hover_markdown(&snapshot, text);
    let rendered = images(&markdown);
    assert_eq!(rendered.len(), 1, "{rendered:?}\n{markdown}");
    assert!(
        rendered.iter().all(|(_, destination)| destination != "pwn"),
        "the heading must not contribute an image: {rendered:?}"
    );
    assert!(
        markdown.contains("### app.media.x\\!\\[pwn\\](pwn)"),
        "{markdown}"
    );
    assert!(
        !markdown.contains("### app.media.x![pwn](pwn)"),
        "{markdown}"
    );
}
