//! Document text model.
//!
//! This is the only module responsible for UTF-16 LSP position conversion
//! (design §10.1). Internally everything uses byte offsets and byte ranges;
//! LSP positions are produced and consumed only through [`LineIndex`].
//!
//! [`TextPosition`] and [`TextRange`] are re-exported from `arkts-syntax`, so
//! a parse and the documents it came from name one coordinate type and the
//! crate has no second spelling. [`FileText`] stays here because
//! it also owns the line index and the file-mapping policy.

pub mod backing;
pub mod document;
pub mod edit;
pub mod file_text;
pub mod line_index;

use std::path::{Path, PathBuf};

pub use backing::{
    Availability, BackingDecision, BackingLedger, BackingPolicy, DEFAULT_MAPPING_LIMIT_BYTES,
    FileIdentity, LedgerCounts, MapRefusal, MappedFile, MappingMode, MemoryReading, OwnedReason,
    PageFaults, memory_readings,
};
pub use document::{Document, DocumentError};
pub use edit::{ByteEdit, ClampedPosition, EditError, EditOutcome, apply_change};
pub(crate) use file_text::WeakFileText;
pub use file_text::{FileText, TextBacking};
pub use line_index::LineIndex;

/// Byte offset into a document's UTF-8 text: `arkts-syntax`'s type, shared by
/// the lexer, the parser, the CST and this crate's adapters.
pub use arkts_syntax::text::TextPosition;
/// Half-open byte range `[start, end)` into a document's UTF-8 text; see
/// [`TextPosition`].
pub use arkts_syntax::text::TextRange;

/// Source language of a document, derived from its extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LanguageKind {
    ArkTs,
    TypeScript,
    JavaScript,
    /// `.d.ets` declaration file.
    DeclarationArkTs,
    /// `.d.ts` declaration file.
    DeclarationTypeScript,
}

impl LanguageKind {
    pub fn from_path(path: &Path) -> Option<LanguageKind> {
        let name = path.file_name()?.to_str()?;
        if name.ends_with(".d.ets") {
            return Some(LanguageKind::DeclarationArkTs);
        }
        if name.ends_with(".d.ts") {
            return Some(LanguageKind::DeclarationTypeScript);
        }
        match path.extension()?.to_str()? {
            "ets" => Some(LanguageKind::ArkTs),
            "ts" => Some(LanguageKind::TypeScript),
            "js" => Some(LanguageKind::JavaScript),
            _ => None,
        }
    }

    pub fn from_language_id(language_id: &str, declaration: bool) -> Option<LanguageKind> {
        match language_id.to_ascii_lowercase().as_str() {
            "arkts" | "ets" if declaration => Some(LanguageKind::DeclarationArkTs),
            "arkts" | "ets" => Some(LanguageKind::ArkTs),
            "typescript" | "ts" if declaration => Some(LanguageKind::DeclarationTypeScript),
            "typescript" | "ts" => Some(LanguageKind::TypeScript),
            "javascript" | "js" => Some(LanguageKind::JavaScript),
            _ => None,
        }
    }

    pub fn is_declaration(&self) -> bool {
        matches!(
            self,
            LanguageKind::DeclarationArkTs | LanguageKind::DeclarationTypeScript
        )
    }
}

/// Which analysis pipeline owns a document.
///
/// Deliberately **not** a widening of [`LanguageKind`]: the ArkTS pipeline is
/// built around a source language and a
/// [`ParseConfig`](crate::syntax::ParseConfig), which a JSON/JSON5 file has
/// neither of. This enum names the *pipeline*; the *source language* is
/// reachable only through [`DocumentKind::language`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DocumentKind {
    /// ArkTS/TypeScript/JavaScript source, owned by the existing source
    /// pipeline.
    Source(LanguageKind),
    /// `.json` / `languageId: "json"` — the configuration pipeline.
    Json,
    /// `.json5` / `languageId: "json5"` — the configuration pipeline.
    Json5,
    /// A document no pipeline claims. It is answered with empty results and no
    /// diagnostics; in particular it is never diagnosed as ArkTS.
    Other,
}

impl DocumentKind {
    /// The kind a path's extension names. `.jsonc` stays [`Other`](Self::Other):
    /// it is the editor's own JSONC support, not a HarmonyOS configuration
    /// document.
    pub fn from_path(path: &Path) -> DocumentKind {
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("json") => DocumentKind::Json,
            Some("json5") => DocumentKind::Json5,
            _ => match LanguageKind::from_path(path) {
                Some(language) => DocumentKind::Source(language),
                None => DocumentKind::Other,
            },
        }
    }

    /// The kind a client's `languageId` names, or `None` when this platform
    /// does not recognize the identifier (the caller then falls back to the
    /// path's extension).
    pub fn from_language_id(language_id: &str) -> Option<DocumentKind> {
        match language_id.to_ascii_lowercase().as_str() {
            "json" => Some(DocumentKind::Json),
            // The editor's built-in JSONC language is not a HarmonyOS
            // configuration entry point, so `jsonc` declares
            // nothing and the caller falls back to the path's extension.
            "json5" => Some(DocumentKind::Json5),
            _ => LanguageKind::from_language_id(language_id, false).map(DocumentKind::Source),
        }
    }

    /// The source language this kind runs through the ArkTS pipeline, for
    /// [`Source`](Self::Source) documents.
    pub const fn language(self) -> Option<LanguageKind> {
        match self {
            DocumentKind::Source(language) => Some(language),
            DocumentKind::Json | DocumentKind::Json5 | DocumentKind::Other => None,
        }
    }

    /// Whether this is a source document (`ArkTS`/`TS`/`JS`).
    pub const fn is_source(self) -> bool {
        matches!(self, DocumentKind::Source(_))
    }

    /// Whether this is a JSON/JSON5 configuration document.
    pub const fn is_config(self) -> bool {
        matches!(self, DocumentKind::Json | DocumentKind::Json5)
    }

    /// The dialect a configuration document is parsed under, when it is one.
    pub const fn config_dialect(self) -> Option<crate::config_lang::ConfigDialect> {
        match self {
            DocumentKind::Json => Some(crate::config_lang::ConfigDialect::Json),
            DocumentKind::Json5 => Some(crate::config_lang::ConfigDialect::Json5),
            DocumentKind::Source(_) | DocumentKind::Other => None,
        }
    }
}

/// Convert an absolute path to a `file://` URI string (percent-encoded).
///
/// This is the **only** spelling the crate produces for a path, and
/// [`uri_to_path`] inverts it for every UTF-8 path, so a URI-keyed identity is a
/// path-keyed identity: no two distinct UTF-8 paths collide and no path has two
/// canonical spellings.
///
/// A path that is not valid UTF-8 cannot be spelled as text.
/// [`Path::to_string_lossy`] replaces each undecodable byte with U+FFFD, so
/// distinct byte-level names (and a real file literally named U+FFFD) collide
/// on one URI and no internal key may be derived from that lossy spelling. The
/// crate's inputs are LSP URIs, which are Unicode by construction.
pub fn path_to_uri(path: &Path) -> String {
    let path = normalize_windows_verbatim(path);
    let normalized = if path.has_root() {
        path
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path,
        }
    };
    #[cfg(windows)]
    {
        return windows_file_uri(&normalized.to_string_lossy());
    }
    #[cfg(not(windows))]
    {
        let mut uri = String::from("file://");
        uri.push_str(&normalized.to_string_lossy());
        percent_encode_path(&mut uri);
        uri
    }
}

/// Assemble the `file://` URI for an already-normalized Windows path spelling.
///
/// `C:\` becomes `/C:/` (a drive letter is a URI path segment, not a scheme),
/// a backslash separator becomes `/`, and the shared path encoder escapes
/// spaces, `#`, `?`, `%` and non-ASCII bytes. Split out of [`path_to_uri`] so
/// this Windows spelling is exercised by tests on every host rather than only
/// on a Windows CI run.
#[cfg(any(windows, test))]
fn windows_file_uri(normalized: &str) -> String {
    let raw = normalized.replace('\\', "/");
    let mut uri = String::from("file://");
    if !raw.starts_with('/') {
        uri.push('/');
    }
    uri.push_str(&raw);
    percent_encode_path(&mut uri);
    uri
}

/// Percent-encode a **relative** path into the relative URI reference a report
/// names an artifact by.
///
/// Unlike [`path_to_uri`], this never consults the working directory, so a
/// report that must be byte-identical on every machine (a SARIF
/// `artifactLocation.uri`, for one) can use it. It applies the same RFC 3986
/// §3.3 `pchar`+`/` keep-list as [`percent_encode_path`]; the input is already
/// `/`-separated, and a `\` is escaped like any other byte outside the
/// keep-list rather than read as a separator.
pub fn relative_path_to_uri(path: &str) -> String {
    let mut uri = String::with_capacity(path.len());
    uri.push_str(path);
    percent_encode_path(&mut uri);
    uri
}

/// Convert a `file://` URI string to a path, if it is a valid file URI.
///
/// A *string* decoder, not a URI-reference parser: everything after `file://`
/// is the path, percent-decoded. That inverts [`path_to_uri`], whose output
/// never carries an unescaped delimiter. A client spelling need not be
/// canonical (`so%6Co.ets` is `solo.ets`); a non-`file:` scheme, a truncated or
/// non-hex escape, or bytes that are not UTF-8 is `None` — "this URI names no
/// file", never an empty or guessed path.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let decoded = percent_decode(rest)?;
    #[cfg(windows)]
    if let Some(rest) = decoded.strip_prefix("//?/")
        && is_windows_drive_path(rest)
    {
        return Some(normalize_path_spelling(PathBuf::from(rest)));
    }
    if decoded.starts_with('/') {
        #[cfg(windows)]
        if let Some(path) = decoded.strip_prefix('/')
            && is_windows_drive_path(path)
        {
            return Some(normalize_path_spelling(PathBuf::from(path)));
        }
        #[cfg(windows)]
        {
            Some(normalize_path_spelling(PathBuf::from(decoded)))
        }
        #[cfg(not(windows))]
        {
            Some(PathBuf::from(decoded))
        }
    } else {
        // UNC-ish `file://host/share` is not supported; reject non-local URIs.
        None
    }
}

#[cfg(windows)]
fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Windows' `canonicalize` returns a verbatim `\\?\` path. That spelling is an
/// implementation detail of the OS call, not a second file identity: strip the
/// prefix so a canonicalized root and a plain drive path mint the same key and
/// URI. Other verbatim forms (a device namespace, `\\?\UNC\...`) are left
/// alone because they are not produced by ordinary path canonicalization.
#[cfg(windows)]
pub(crate) fn normalize_windows_verbatim(path: &Path) -> PathBuf {
    use std::path::{Component, Prefix};

    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path.to_path_buf();
    };
    match prefix.kind() {
        Prefix::VerbatimDisk(disk) => {
            let mut plain = PathBuf::from(format!("{}:", disk as char));
            plain.push(components.as_path());
            plain
        }
        Prefix::VerbatimUNC(server, share) => {
            let mut plain = PathBuf::from(r"\\");
            plain.push(server);
            plain.push(share);
            plain.push(components.as_path());
            plain
        }
        _ => path.to_path_buf(),
    }
}

#[cfg(not(windows))]
pub(crate) fn normalize_windows_verbatim(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// The spelling this crate uses for an already-resolved path.
///
/// Windows `canonicalize` returns a verbatim `\\?\` path, and a URI decodes to
/// forward slashes while a filesystem path uses backslashes. Those spellings
/// must not mint two identities, so callers that canonicalize a root or a file
/// for a key, a comparison, or a URI pass the result through here. Other
/// platforms keep the path unchanged.
pub fn normalize_path_spelling(path: impl AsRef<Path>) -> PathBuf {
    let path = normalize_windows_verbatim(path.as_ref());
    #[cfg(windows)]
    {
        let mut native = PathBuf::new();
        for component in path.components() {
            native.push(component.as_os_str());
        }
        native
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// Percent-encode the path of `uri` in place, keeping exactly the characters
/// RFC 3986 allows in a **path**: `unreserved` (§2.3), `sub-delims` (§2.2),
/// `:`, and the `/` separator (§3.3 `*( pchar / "/" )`). `@` is legal in a path
/// but escaped so SDK declaration URIs use the same canonical spelling as the
/// reference language server.
///
/// Two escaped bytes are why this function exists: `#` (§3.5) and `?` (§3.4)
/// would otherwise be read as a shorter path plus a component. `%` is escaped
/// too, which makes the encoding injective (`a%23b.ets` becomes `a%2523b.ets`
/// and decodes back to a literal `%23`). Non-ASCII bytes are escaped byte by
/// byte, so the URI holds their UTF-8.
fn percent_encode_path(uri: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(uri.len());
    for byte in uri.as_bytes() {
        if path_safe_byte(*byte) {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    *uri = out;
}

/// Is this byte one RFC 3986 §3.3 allows literally in a path?
///
/// The single keep-list [`percent_encode_path`] reads, so the encoder and the
/// guard that pins it cannot drift from a copy of the rule.
fn path_safe_byte(byte: u8) -> bool {
    // `unreserved` (§2.3) and the alphanumerics in it.
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
        // `sub-delims` (§2.2).
        || matches!(
            byte,
            b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'='
        )
        // The `pchar` byte that is neither (a drive letter's `:`).
        || byte == b':'
        // The path separator.
        || byte == b'/'
}

/// Percent-decode `input` as UTF-8, rejecting malformed escapes and bytes.
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = hex_val(bytes[i + 1])?;
                let lo = hex_val(bytes[i + 2])?;
                out.push(hi << 4 | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_kind_from_extension() {
        assert_eq!(
            LanguageKind::from_path(Path::new("Index.ets")),
            Some(LanguageKind::ArkTs)
        );
        assert_eq!(
            LanguageKind::from_path(Path::new("index.d.ets")),
            Some(LanguageKind::DeclarationArkTs)
        );
        assert_eq!(
            LanguageKind::from_path(Path::new("a.d.ts")),
            Some(LanguageKind::DeclarationTypeScript)
        );
        assert_eq!(
            LanguageKind::from_path(Path::new("b.ts")),
            Some(LanguageKind::TypeScript)
        );
        assert_eq!(
            LanguageKind::from_path(Path::new("b.js")),
            Some(LanguageKind::JavaScript)
        );
        assert_eq!(LanguageKind::from_path(Path::new("b.txt")), None);
    }

    #[test]
    fn language_kind_from_lsp_identifier() {
        assert_eq!(
            LanguageKind::from_language_id("arkts", false),
            Some(LanguageKind::ArkTs)
        );
        assert_eq!(
            LanguageKind::from_language_id("typescript", true),
            Some(LanguageKind::DeclarationTypeScript)
        );
        assert_eq!(
            LanguageKind::from_language_id("javascript", false),
            Some(LanguageKind::JavaScript)
        );
        assert_eq!(LanguageKind::from_language_id("plaintext", false), None);
    }

    #[test]
    fn document_kind_never_maps_json_to_a_source_language() {
        for path in ["build-profile.json5", "oh-package.json5", "string.json"] {
            let kind = DocumentKind::from_path(Path::new(path));
            assert!(
                kind.is_config(),
                "{path} must be a configuration document, not {kind:?}"
            );
            assert_eq!(
                kind.language(),
                None,
                "{path} has no source language to fall back to"
            );
        }
        assert_eq!(
            DocumentKind::from_path(Path::new("a.json")),
            DocumentKind::Json
        );
        assert_eq!(
            DocumentKind::from_path(Path::new("a.json5")),
            DocumentKind::Json5
        );
        // `.jsonc` is JSON with comments, but it has no HarmonyOS configuration
        // role: it stays unclaimed, and its `jsonc` language id is
        // not a configuration entry point either. The editor's built-in JSONC
        // support owns such a buffer.
        assert_eq!(
            DocumentKind::from_path(Path::new("a.jsonc")),
            DocumentKind::Other
        );
        assert_eq!(DocumentKind::from_language_id("jsonc"), None);
        assert_eq!(
            DocumentKind::from_path(Path::new("Index.ets")),
            DocumentKind::Source(LanguageKind::ArkTs)
        );
        assert_eq!(
            DocumentKind::from_path(Path::new("a.d.ts")),
            DocumentKind::Source(LanguageKind::DeclarationTypeScript)
        );
        assert_eq!(
            DocumentKind::from_path(Path::new("notes.txt")),
            DocumentKind::Other
        );
        assert_eq!(
            DocumentKind::from_path(Path::new("no-extension")),
            DocumentKind::Other
        );
    }

    #[test]
    fn document_kind_language_ids_are_the_json_family_plus_the_source_family() {
        assert_eq!(
            DocumentKind::from_language_id("json"),
            Some(DocumentKind::Json)
        );
        assert_eq!(
            DocumentKind::from_language_id("jsonc"),
            None,
            "the editor's built-in JSONC id is not a HarmonyOS configuration route"
        );
        assert_eq!(
            DocumentKind::from_language_id("JSON5"),
            Some(DocumentKind::Json5)
        );
        assert_eq!(
            DocumentKind::from_language_id("arkts"),
            Some(DocumentKind::Source(LanguageKind::ArkTs))
        );
        assert_eq!(
            DocumentKind::from_language_id("jsonnet"),
            None,
            "an unrecognized id declares nothing"
        );
        assert_eq!(DocumentKind::from_language_id("plaintext"), None);
        // The dialect is the only thing that distinguishes the two config
        // kinds, and it is reachable from the kind itself.
        assert_eq!(
            DocumentKind::Json.config_dialect(),
            Some(crate::config_lang::ConfigDialect::Json)
        );
        assert_eq!(
            DocumentKind::Json5.config_dialect(),
            Some(crate::config_lang::ConfigDialect::Json5)
        );
        assert_eq!(
            DocumentKind::Source(LanguageKind::ArkTs).config_dialect(),
            None
        );
    }

    #[test]
    fn uri_round_trip() {
        let root = std::path::absolute(Path::new("a b/c")).unwrap();
        let uri = path_to_uri(&root);
        assert!(uri.starts_with("file:///"));
        assert!(uri.contains("%20"));
        assert_eq!(uri_to_path(&uri).unwrap(), root);
    }

    /// The Windows path-to-URI spelling is text, so it is pinned on every
    /// host — not only where `path_to_uri` compiles its `cfg(windows)` branch.
    /// The same builder that branch calls must turn a drive path into a rooted
    /// `file:///C:/...` and escape the bytes a Markdown destination cannot
    /// carry literally.
    #[test]
    fn windows_drive_paths_become_rooted_encoded_file_uris() {
        assert_eq!(
            windows_file_uri(r"C:\work\a b\icon.png"),
            "file:///C:/work/a%20b/icon.png"
        );
        assert_eq!(
            windows_file_uri(r"C:\work\a b\#q?%100\icon (1).png"),
            "file:///C:/work/a%20b/%23q%3F%25100/icon%20(1).png"
        );
        assert_eq!(
            windows_file_uri(r"C:\项目\icon.png"),
            "file:///C:/%E9%A1%B9%E7%9B%AE/icon.png"
        );
        // A rooted path without a drive must not borrow the current drive.
        assert_eq!(windows_file_uri("/p/a.ets"), "file:///p/a.ets");
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_uris_round_trip_without_a_root_slash() {
        let path = PathBuf::from(r"C:\tmp\a b\c.ets");
        let uri = path_to_uri(&path);
        assert_eq!(uri, "file:///C:/tmp/a%20b/c.ets");
        assert_eq!(uri_to_path(&uri), Some(path));
    }

    #[cfg(windows)]
    #[test]
    fn windows_verbatim_paths_use_the_plain_drive_uri() {
        let path = PathBuf::from(r"\\?\C:\tmp\a b\c.ets");
        let uri = path_to_uri(&path);
        assert_eq!(uri, "file:///C:/tmp/a%20b/c.ets");
        assert_eq!(uri_to_path(&uri), Some(PathBuf::from(r"C:\tmp\a b\c.ets")));
        assert_eq!(
            uri_to_path("file:////?/C:/tmp/a%20b/c.ets"),
            Some(PathBuf::from(r"C:\tmp\a b\c.ets")),
            "a client's verbatim URI names the same file"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_rooted_paths_do_not_borrow_the_current_drive() {
        let path = Path::new("/p/a.ets");
        let uri = path_to_uri(path);
        assert_eq!(uri, "file:///p/a.ets");
        assert_eq!(uri_to_path(&uri).as_deref(), Some(path));
    }

    /// The keep-list, byte by byte, against the RFC 3986 §3.3 grammar: the
    /// encoder keeps a byte **exactly** when a path may carry it literally.
    ///
    /// The expected set is written from the grammar rather than read from
    /// [`path_safe_byte`], so the guard is independent of the code it pins.
    /// Both directions are asserted — a kept path-safe byte and an escaped
    /// delimiter — because the failure this test exists for is `#`, whose
    /// unescaped spelling a URI parser reads as a path plus a fragment.
    #[test]
    fn the_encoder_matches_the_reference_path_spelling() {
        /// RFC 3986 §2.3 `unreserved`, besides the alphanumerics.
        const UNRESERVED: &str = "-._~";
        /// RFC 3986 §2.2 `sub-delims`.
        const SUB_DELIMS: &str = "!$&'()*+,;=";
        /// The two `pchar` bytes that are neither of the above.
        const PCHAR_EXTRA: &str = ":@";
        /// The path separator (§3.3).
        const PATH_EXTRA: &str = "/";

        let spec_allows = |byte: u8| {
            let text = byte as char;
            byte.is_ascii_alphanumeric()
                || UNRESERVED.contains(text)
                || SUB_DELIMS.contains(text)
                || PCHAR_EXTRA.contains(text)
                || PATH_EXTRA.contains(text)
        };
        let encode = |text: &str| {
            let mut uri = text.to_string();
            percent_encode_path(&mut uri);
            uri
        };

        let mut kept = String::new();
        for byte in 0x00u8..=0x7f {
            let text = (byte as char).to_string();
            let encoded = encode(&text);
            // `@` is legal in a path, but the reference server escapes it.
            if spec_allows(byte) && byte != b'@' {
                assert_eq!(
                    encoded, text,
                    "{byte:#04x} is allowed literally in a path but was escaped"
                );
                kept.push(byte as char);
            } else {
                assert_eq!(
                    encoded,
                    format!("%{byte:02X}"),
                    "{byte:#04x} must use the reference path spelling"
                );
            }
        }
        assert_eq!(
            kept, "!$&'()*+,-./0123456789:;=ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz~",
            "the kept bytes are one literal, so reordering the predicate is an explicit edit"
        );
        assert_eq!(encode("#"), "%23", "`#` starts the fragment (§3.5)");
        assert_eq!(encode("?"), "%3F", "`?` starts the query (§3.4)");
        assert_eq!(encode("%"), "%25", "`%` starts a percent escape (§2.1)");
    }

    /// Every byte of a non-ASCII character is escaped, so the URI holds its
    /// UTF-8 and the decoder rebuilds the character.
    #[test]
    fn non_ascii_bytes_are_percent_encoded_as_utf8() {
        let mut uri = "中🦀".to_string();
        percent_encode_path(&mut uri);
        assert_eq!(uri, "%E4%B8%AD%F0%9F%A6%80");
        assert_eq!(
            uri_to_path("file:///p/%E4%B8%AD%F0%9F%A6%80.ets").unwrap(),
            Path::new("/p/中🦀.ets")
        );
    }

    /// A relative reference is the same encoding without the `file://` prefix,
    /// and — unlike `path_to_uri` — it never reads the working directory, so the
    /// same input spells the same reference on every machine.
    #[test]
    fn a_relative_path_spells_a_reference_without_touching_the_cwd() {
        for (path, encoded) in [
            (
                "entry/src/main/ets/pages/Index.ets",
                "entry/src/main/ets/pages/Index.ets",
            ),
            ("src/a b/c.ets", "src/a%20b/c.ets"),
            ("src/中文.ets", "src/%E4%B8%AD%E6%96%87.ets"),
            ("src/🦀.ets", "src/%F0%9F%A6%80.ets"),
            ("src/a#b?c.ets", "src/a%23b%3Fc.ets"),
            ("src/a%b.ets", "src/a%25b.ets"),
            ("a\\b.ets", "a%5Cb.ets"),
        ] {
            assert_eq!(relative_path_to_uri(path), encoded, "{path:?}");
        }

        // The report contract: the answer does not depend on where the process
        // started; two calls are byte-identical and neither reads `current_dir`.
        assert_eq!(
            relative_path_to_uri("entry/src/main/ets/pages/Index.ets"),
            relative_path_to_uri("entry/src/main/ets/pages/Index.ets")
        );
    }

    /// The round-trip table: for each hostile name, what the URI must carry and
    /// that `decode(encode(path))` is the path again — compared as a *string*,
    /// so `Path`'s component-wise equality cannot hide an empty segment or a
    /// trailing `/`.
    ///
    /// A maximally escaped client spelling is decoded and re-encoded too, which
    /// catches a decoder that unescapes less than the encoder escapes.
    #[test]
    fn every_hostile_name_round_trips_through_a_uri() {
        // (name below the platform's absolute `/tmp`, the encoded name)
        const NAMES: &[(&str, &str)] = &[
            // The defect: `#` is the fragment delimiter, not a name byte.
            ("a#b.ets", "a%23b.ets"),
            // `?` is the query delimiter.
            ("a?b.ets", "a%3Fb.ets"),
            // A literal `%` must not be read as the start of an escape.
            ("a%b.ets", "a%25b.ets"),
            // A name that is *already* percent-encoded-looking: decoding once
            // must yield the literal `%23`, never `#` (double decoding).
            ("a%23b.ets", "a%2523b.ets"),
            ("a b.ets", "a%20b.ets"),
            // `+` is a sub-delim, not a space: LSP percent encoding is not
            // form encoding, so it stays literal and decodes to itself.
            ("a+b.ets", "a+b.ets"),
            ("中文.ets", "%E4%B8%AD%E6%96%87.ets"),
            // An astral character: four escapes, one character.
            ("🦀.ets", "%F0%9F%A6%80.ets"),
            ("a//b.ets", "a//b.ets"),
            ("dir/", "dir/"),
            ("./a.ets", "./a.ets"),
            ("../a.ets", "../a.ets"),
            // Every keep/escape decision in one name: the path-safe bytes
            // (including `:`) stay literal, the gen-delims that are not
            // path bytes (`[`, `]`) and the other non-path ASCII are escaped.
            (
                "-._~!$&'()*+,;=:@[]\"<>\\^`{|}.ets",
                "-._~!$&'()*+,;=:%40%5B%5D%22%3C%3E%5C%5E%60%7B%7C%7D.ets",
            ),
            ("a#b?c%d e+f.ets", "a%23b%3Fc%25d%20e+f.ets"),
            // A byte that is legal in a Unix file name and not in a path.
            ("a\nb\tc.ets", "a%0Ab%09c.ets"),
        ];

        let root = std::path::absolute(Path::new("/tmp")).unwrap();
        let root_slashes = root.to_string_lossy().replace('\\', "/");
        let root_uri_path = path_to_uri(&root)
            .strip_prefix("file://")
            .expect("path_to_uri always emits file://")
            .to_owned();
        for &(name, encoded) in NAMES {
            if cfg!(windows) && name.contains('\\') {
                continue;
            }
            let spelling = format!("{root_slashes}/{name}");
            let path = Path::new(&spelling);
            let uri = path_to_uri(path);
            assert_eq!(
                uri,
                format!("file://{root_uri_path}/{encoded}"),
                "{spelling:?}: the URI spelled"
            );
            let decoded = uri_to_path(&uri).expect("this crate's own URI decodes");
            let canonical = normalize_path_spelling(path);
            assert_eq!(
                decoded.to_string_lossy().replace('\\', "/"),
                canonical.to_string_lossy().replace('\\', "/"),
                "{spelling:?}: decode(encode(path)) must be the same spelling"
            );
            assert_eq!(decoded, canonical, "{spelling:?}: and the same path");

            // The other direction: a client that escapes everything the
            // grammar lets it escape (`unreserved` only) still names this path,
            // and the crate re-spells it canonically.
            let uri_spelling = format!("/{}", spelling.trim_start_matches('/'));
            let fully_escaped = fully_escaped_reference(&uri_spelling);
            let spelled = format!("file://{fully_escaped}");
            assert_eq!(
                uri_to_path(&spelled).as_deref(),
                Some(path),
                "{spelling:?}: a maximally escaped spelling names the same path ({spelled})"
            );
            assert_eq!(
                path_to_uri(path),
                uri,
                "{spelling:?}: and re-encodes to the one canonical spelling"
            );
        }

        // Two distinct names never share a URI: the encoder is injective on
        // this table, which is what "one path, one internal key" rests on.
        let mut seen: std::collections::HashMap<String, &str> = std::collections::HashMap::new();
        for &(name, _) in NAMES {
            if cfg!(windows) && name.contains('\\') {
                continue;
            }
            let spelling = format!("{root_slashes}/{name}");
            if let Some(previous) = seen.insert(path_to_uri(Path::new(&spelling)), name) {
                panic!("`{name}` and `{previous}` collapse onto one URI");
            }
        }
    }

    /// The table's rule, exercised exhaustively over every short name built from
    /// the bytes that decide the question (delimiters, `%`, hex digits,
    /// sub-delims, space, `/`, a multi-byte character), then over longer
    /// pseudo-random names: each case asserts `decode(encode(path)) == path` and
    /// that no two names share a URI.
    #[test]
    fn every_generated_name_round_trips_and_stays_distinct() {
        let mut alphabet: Vec<char> = vec![
            'a', 'Z', '0', '#', '?', '%', '2', 'B', ' ', '+', ',', '.', '/', '~', '$', '中', '🦀',
        ];
        if !cfg!(windows) {
            alphabet.push('\\');
        }
        let mut names: Vec<String> = vec![String::new()];
        let mut frontier: Vec<String> = vec![String::new()];
        for _ in 0..3 {
            let mut longer = Vec::new();
            for prefix in &frontier {
                for character in &alphabet {
                    let mut name = prefix.clone();
                    name.push(*character);
                    longer.push(name);
                }
            }
            names.extend(longer.iter().cloned());
            frontier = longer;
        }

        // A longer, deterministic stream: the same bytes plus letters and
        // digits, in random-length runs, joined into segments.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut random = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize
        };
        for _ in 0..2000 {
            let mut name = String::new();
            for _ in 0..random() % 5 + 1 {
                for _ in 0..random() % 7 + 1 {
                    name.push(alphabet[random() % alphabet.len()]);
                }
                name.push('/');
            }
            names.push(name);
        }

        let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        let root = std::path::absolute(Path::new("/tmp/round-trip")).unwrap();
        for name in &names {
            let path = root.join(name);
            let uri = path_to_uri(&path);
            let decoded =
                uri_to_path(&uri).unwrap_or_else(|| panic!("{name:?}: `{uri}` must decode"));
            assert_eq!(
                decoded, path,
                "{name:?}: decode(encode(path)) must be the path (`{uri}`)"
            );
            if let Some(previous) = seen.insert(uri.clone(), name.clone()) {
                assert_eq!(
                    name, &previous,
                    "two different names collapse onto one URI: `{uri}`"
                );
            }
        }
        let distinct: std::collections::BTreeSet<&String> = names.iter().collect();
        assert_eq!(seen.len(), distinct.len());
    }

    /// The **client's** side: what the crate emits must parse as this path — the
    /// whole path in the path component, no query, no fragment — and decoding
    /// that component must give the path back.
    #[test]
    fn an_emitted_uri_parses_as_a_uri_with_exactly_this_path() {
        let root = std::path::absolute(Path::new("/tmp")).unwrap();
        let root_slashes = root.to_string_lossy().replace('\\', "/");
        let names = [
            "a#b.ets",
            "a?b.ets",
            "a%b.ets",
            "a%23b.ets",
            "a b.ets",
            "a+b.ets",
            "中文.ets",
            "🦀.ets",
            "dir/",
            "[a]\"b\\c^d`e|f{g}h.ets",
        ];
        for name in names {
            if cfg!(windows) && name.contains('\\') {
                continue;
            }
            let spelling = format!("{root_slashes}/{name}");
            let uri = path_to_uri(Path::new(&spelling));
            let parsed: lsp_types::Uri = uri
                .parse()
                .unwrap_or_else(|error| panic!("`{uri}` is not a URI: {error}"));
            assert_eq!(
                parsed.scheme().map(|scheme| scheme.as_str()),
                Some("file"),
                "{uri}: the scheme"
            );
            assert!(parsed.fragment().is_none(), "{uri}: must have no fragment");
            assert!(parsed.query().is_none(), "{uri}: must have no query");
            assert_eq!(
                parsed.path().as_str(),
                &uri["file://".len()..],
                "{uri}: the whole path must be the path component"
            );
            let decoded_spelling = if cfg!(windows) && !spelling.starts_with('/') {
                format!("/{spelling}")
            } else {
                spelling.clone()
            };
            assert_eq!(
                percent_decode(parsed.path().as_str()).as_deref(),
                Some(decoded_spelling.as_str()),
                "{uri}: decoding the path component must give the path back"
            );
        }
    }

    /// The decoder's refusal set: a URI it cannot turn into a path is `None`,
    /// never an empty or guessed path (see [`uri_to_path`]).
    #[test]
    fn the_decoder_refuses_what_it_cannot_turn_into_a_path() {
        let refused = [
            // Not a `file:` URI at all.
            "untitled:Untitled-1",
            "https://example.invalid/a.ets",
            // A UNC-ish authority: `file://host/share` is not a local path.
            "file://host/share/a.ets",
            // A truncated escape.
            "file:///p/a%2",
            "file:///p/a%",
            // A non-hex escape.
            "file:///p/a%zzb.ets",
            // Escapes that are not UTF-8.
            "file:///p/%FF.ets",
            "file:///p/%C3.ets",
        ];
        for uri in refused {
            assert_eq!(uri_to_path(uri), None, "`{uri}` must name no path");
        }
        // The same bytes, escaped properly, do name a path.
        assert_eq!(
            uri_to_path("file:///p/a%252.ets").unwrap(),
            Path::new("/p/a%2.ets")
        );
    }

    /// The one name class that cannot round-trip, pinned so the loss is
    /// observable: a non-UTF-8 file name has no URI spelling, because a URI is
    /// text. `path_to_uri` substitutes U+FFFD, so two distinct byte-level names
    /// and a real U+FFFD-named file all spell one URI — "no two distinct paths
    /// collide" holds only over UTF-8 paths.
    #[cfg(unix)]
    #[test]
    fn a_name_that_is_not_utf8_does_not_round_trip() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let path = Path::new("/tmp").join(OsStr::from_bytes(b"a\xffb.ets"));
        let uri = path_to_uri(&path);
        assert_eq!(uri, "file:///tmp/a%EF%BF%BDb.ets");
        let decoded = uri_to_path(&uri).expect("the lossy spelling still decodes");
        assert_ne!(
            decoded, path,
            "a name that is not valid UTF-8 cannot be spelled as a URI"
        );
        assert_eq!(decoded, Path::new("/tmp").join("a\u{fffd}b.ets"));

        // The collision, not just the loss.
        let other = Path::new("/tmp").join(OsStr::from_bytes(b"a\xfeb.ets"));
        assert_ne!(other, path, "the two byte-level names are distinct paths");
        assert_eq!(
            path_to_uri(&other),
            uri,
            "two distinct non-UTF-8 names collide on one URI"
        );
        let replacement = Path::new("/tmp").join("a\u{fffd}b.ets");
        assert_eq!(
            path_to_uri(&replacement),
            uri,
            "a file literally named with U+FFFD collides with both"
        );
    }

    /// Escape every byte outside RFC 3986 §2.3 `unreserved` — the most escaping
    /// the grammar permits for a path, and a spelling a conforming client sends.
    fn fully_escaped_reference(reference: &str) -> String {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let mut out = String::with_capacity(reference.len());
        for byte in reference.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                out.push(byte as char);
            } else {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
        out
    }

    #[test]
    fn text_range_is_text_size() {
        let range: TextRange = TextRange::new(1u32.into(), 4u32.into());
        assert_eq!(u32::from(range.start()), 1);
        assert_eq!(u32::from(range.end()), 4);
        assert_eq!(u32::from(range.len()), 3);
    }
}
