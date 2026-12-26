//! Media preview policy: which resource files a hover may embed, and how the
//! bounded image bytes become a `data:` URL.
//!
//! The preview is pure presentation: it reads the bytes the loader published
//! into the frozen inputs (see [`crate::base_db::Inputs::preview`]) and never
//! opens a file itself. The loader is the one place that decides which media
//! files are small enough to read at all; this module only decides whether a
//! path names an image format the hover client's Markdown renderer can display
//! from a `data:` URL.
//!
//! The bound lives here rather than in the loader so the read budget and the
//! answer that promises what is embeddable cannot drift: [`MAX_PREVIEW_BYTES`]
//! is both the loader's limit for a preview read and the renderer's check on
//! the stored bytes. A media file outside the bound, or in a format this
//! module does not claim, simply has no preview — hover then keeps its textual
//! resource metadata, which is the document's primary content anyway.

use std::path::Path;

/// The largest media file whose bytes a hover preview may embed (raw bytes,
/// before base64 encoding).
///
/// A larger file is still a normal media resource: it resolves, navigates and
/// carries metadata; only its inline preview is omitted and the hover says so.
pub const MAX_PREVIEW_BYTES: usize = 64 * 1024;

/// The most Markdown a hover may grow to by embedding previews.
///
/// The hover client truncates one hover block at 100,000 bytes and the truncation
/// cuts at a byte budget — through the middle of a `data:` URL if that is where it
/// lands. Staying under that ceiling keeps every embedded image complete (and
/// leaves room for the configuration overlay a `$media:` hover appends after
/// the resource answer).
pub const MAX_PREVIEW_HOVER_MARKDOWN_BYTES: usize = 96_000;

/// The `data:` URL MIME type for a previewable image path.
///
/// `None` for every other extension — HarmonyOS media directories also hold
/// audio, video and other binary resources that a Markdown image cannot show.
/// The extension comparison is case-insensitive because the resource index's
/// file name is also the resource name, and resource names are lower-case by
/// convention while files copied into a project often are not.
pub fn image_mime(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        // SVG uses the standard image MIME; the bytes are the file's own UTF-8 XML.
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

/// Build the `data:` URL one hover embeds, or `None` when the file is not a
/// previewable image or its bytes exceed [`MAX_PREVIEW_BYTES`].
///
/// The encoding is standard base64, the form the hover client's Markdown
/// renderer accepts (`data:<mime>;base64,<payload>`).
pub fn data_uri(path: &Path, bytes: &[u8]) -> Option<String> {
    let mime = image_mime(path)?;
    if bytes.is_empty() || bytes.len() > MAX_PREVIEW_BYTES {
        return None;
    }
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:{mime};base64,{encoded}"))
}

/// Escape alt text so a resource name cannot end the `![...]` label early.
///
/// A media file name is an unrestricted path component; `]` (and a newline)
/// would otherwise make the Markdown image syntax unparseable. Backslashes are
/// doubled first so the escape itself stays literal.
pub fn escape_alt_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' | '[' | ']' => {
                escaped.push('\\');
                escaped.push(character);
            }
            '\n' | '\r' => escaped.push(' '),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Escape a resource name before it becomes a Markdown heading.
///
/// A media resource's name is its file stem, so it is project data: a file
/// `x![pwn](pwn).png` would otherwise put an image in the `###` heading. The
/// separator characters normal resource ids use (`.` and `_`) stay literal so
/// `app.string.app_name` is unchanged; backslashes, backticks, emphasis,
/// brackets, an image introducer, HTML introducers and an entity introducer
/// are escaped, and line breaks become spaces.
pub fn escape_heading_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' | '\r' | '\t' => escaped.push(' '),
            '\\' | '`' | '*' | '[' | ']' | '!' | '<' | '>' | '&' => {
                escaped.push('\\');
                escaped.push(character);
            }
            other => escaped.push(other),
        }
    }
    escaped
}

/// Escape text for an inline Markdown context (a preview label, a variant
/// name, a path written as prose).
///
/// Variant directories and media file names are project data, not markup: a
/// directory literally named `x**\n![pwn](data:image/png;base64,AAAA)` must
/// render that text, not become emphasis plus a second image. Every ASCII
/// punctuation byte belongs to CommonMark's backslash-escape set, so escaping
/// the whole set is both safe and display-neutral; line breaks become spaces
/// so one name cannot open a new block.
pub fn escape_markdown_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' | '\r' => escaped.push(' '),
            other if other.is_ascii_punctuation() => {
                escaped.push('\\');
                escaped.push(other);
            }
            other => escaped.push(other),
        }
    }
    escaped
}

/// Escape text that will sit inside a Markdown code span.
///
/// A code span is literal, so only a backtick can end it early and only a line
/// break can leave it. Replacing both keeps a path visible without emitting
/// Markdown structure; other punctuation (including `/`) stays unchanged.
pub fn escape_code_span_text(text: &str) -> String {
    text.chars()
        .map(|character| match character {
            '\n' | '\r' => ' ',
            '`' => '\'',
            other => other,
        })
        .collect()
}

/// Wrap a destination in the CommonMark `<...>` form.
///
/// A `file:` URI built by [`crate::text::path_to_uri`] is already
/// percent-encoded for spaces and delimiters, but keeps RFC-3986 path bytes
/// such as `(` and `)` literal. Markdown's bare destination grammar ends at a
/// `)`, so a path component with parentheses would truncate the link (and an
/// image destination would stop being an image). Angle brackets are the
/// CommonMark spelling that accepts the whole URI unchanged; `<` and `>` cannot
/// appear in a canonical URI — `path_to_uri` escapes them.
pub fn bracketed_destination(uri: &str) -> String {
    format!("<{uri}>")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn known_vector_extensions_name_their_mime_type() {
        for (name, mime) in [
            ("icon.png", "image/png"),
            ("ICON.PNG", "image/png"),
            ("photo.jpg", "image/jpeg"),
            ("photo.JPEG", "image/jpeg"),
            ("anim.gif", "image/gif"),
            ("hero.webp", "image/webp"),
            ("logo.bmp", "image/bmp"),
            ("favicon.ico", "image/x-icon"),
            ("glyph.svg", "image/svg+xml"),
        ] {
            assert_eq!(image_mime(&PathBuf::from(name)), Some(mime), "{name}");
        }
    }

    #[test]
    fn non_image_media_has_no_preview_mime_type() {
        for name in ["clip.mp3", "movie.mp4", "model.glb", "notes.txt", "icon"] {
            assert_eq!(image_mime(&PathBuf::from(name)), None, "{name}");
        }
    }

    #[test]
    fn a_data_uri_is_standard_base64_with_the_declared_mime() {
        let uri = data_uri(Path::new("a/icon.png"), &[0, 1, 2, 250]).expect("a png data uri");
        assert_eq!(uri, "data:image/png;base64,AAEC+g==");
    }

    #[test]
    fn empty_oversized_and_non_image_bytes_are_not_a_preview() {
        assert!(data_uri(Path::new("a/icon.png"), &[]).is_none());
        assert!(data_uri(Path::new("a/clip.mp3"), b"bytes").is_none());
        assert!(data_uri(Path::new("a/icon.png"), &vec![0u8; MAX_PREVIEW_BYTES + 1]).is_none());
        assert!(data_uri(Path::new("a/icon.png"), &vec![0u8; MAX_PREVIEW_BYTES]).is_some());
    }

    #[test]
    fn alt_text_cannot_end_the_image_label() {
        assert_eq!(escape_alt_text("a]b[c\\d\ne"), "a\\]b\\[c\\\\d e");
    }

    #[test]
    fn a_resource_name_heading_keeps_its_ordinary_spelling_and_escapes_structure() {
        assert_eq!(
            escape_heading_text("app.string.app_name"),
            "app.string.app_name"
        );
        assert_eq!(
            escape_heading_text("app.media.x![pwn](pwn)"),
            "app.media.x\\!\\[pwn\\](pwn)"
        );
        assert_eq!(escape_heading_text("x**`<b>&\ny"), "x\\*\\*\\`\\<b\\>\\& y");
    }

    #[test]
    fn path_text_cannot_inject_markdown_structure() {
        let injected = "x**\n![pwn](data:image/png;base64,AAAA)";
        let escaped = escape_markdown_text(injected);
        assert!(!escaped.contains('\n'), "{escaped}");
        assert!(escaped.contains("\\*\\*"), "{escaped}");
        assert!(escaped.contains("\\[pwn\\]"), "{escaped}");
        assert_eq!(escape_markdown_text("dark"), "dark");
        assert_eq!(escape_markdown_text("en_US"), "en\\_US");
    }

    #[test]
    fn a_code_span_path_cannot_be_closed_early() {
        assert_eq!(escape_code_span_text("a/`b`\nc"), "a/'b' c");
    }

    #[test]
    fn a_destination_with_parentheses_is_angle_bracketed() {
        let uri = "file:///p/a%20b/icon(1).png";
        assert_eq!(bracketed_destination(uri), "<file:///p/a%20b/icon(1).png>");
    }
}
