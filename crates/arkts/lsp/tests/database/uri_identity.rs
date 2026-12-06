//! File identity across the URI spelling (W8: `percent_encode_path`'s
//! keep-list).
//!
//! The crate keys file identity on the URI **string** (`Vfs::intern`), and the
//! only URI it produces for a path is `text::path_to_uri`'s. So the encoder's
//! keep-list is not a display concern: an encoder that leaves a delimiter
//! unescaped gives one path a spelling no conforming client sends, and the
//! path then has no identity at the spelling the rest of the crate derives.
//!
//! These tests are the host-level half of that claim; the encoder/decoder pair
//! itself is pinned by the unit tests in `src/text/mod.rs`.
//!
//! 1. `a_fragment_shaped_name_is_one_identity_under_its_conforming_spelling` —
//!    a real file whose name contains `#`, in a real temporary directory,
//!    opened under the spelling a conforming client sends: the path, that
//!    spelling and the open overlay must be **one** identity, and the text that
//!    identity resolves to must be the editor's, not the disk's.
//! 2. `the_truncated_name_is_a_different_document_than_the_fragment_name` —
//!    the two files a `#` confusion would merge (`a.ets` and `a#b.ets`) stay
//!    two documents, and the URI the server emits for the second is read by a
//!    URI parser as the second, not as the first.
//! 3. `a_uri_that_names_no_path_is_an_inert_identity` — what the server does
//!    with a client URI it cannot decode: the document is reachable under its
//!    exact spelling and no path-keyed question can answer for it, which is
//!    the honest outcome rather than a guessed path.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::base_db::FsLoaderIo;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri, uri_to_path};

/// A file whose name contains the fragment delimiter, and the file a URI
/// parser would name if that delimiter were left unescaped.
const FRAGMENT_NAME: &str = "a#b.ets";
const TRUNCATED_NAME: &str = "a.ets";

const FRAGMENT_DISK: &str = "export const onDisk = 1;\n";
const FRAGMENT_OVERLAY: &str = "export const editedInEditor = 2;\n";
const TRUNCATED_TEXT: &str = "export const truncated = 3;\n";

/// A name built from **all fourteen** `pchar` bytes the crate's encoder keeps
/// literal but RFC 3986 lets a client escape (`sub-delims`, `:`, `@`). Every
/// one of them is a legal Unix file-name byte, and a client that escapes them
/// spells a second, equally legal URI for the same path.
#[cfg(unix)]
const PCHAR_NAME: &str = "a!$&'()*+,;=:@b.ets";
#[cfg(unix)]
const PCHAR_DISK: &str = "export const onDiskPchar = 4;\n";
#[cfg(unix)]
const PCHAR_OVERLAY: &str = "export const editedPchar = 5;\n";

struct Fixture {
    /// Held so the temporary directory lives as long as the fixture; the
    /// canonical path below is what the tests read.
    _directory: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    /// A project rooted at a fresh temporary directory holding
    /// [`FRAGMENT_NAME`] and [`TRUNCATED_NAME`] as real files — a file named
    /// with a `#` is a name the filesystem accepts.
    fn new() -> Fixture {
        let directory = tempfile::tempdir().expect("temporary directory");
        let root = arkts_lsp::text::normalize_path_spelling(
            directory.path().canonicalize().expect("canonical root"),
        );
        std::fs::write(root.join(FRAGMENT_NAME), FRAGMENT_DISK).expect("write the `#` file");
        std::fs::write(root.join(TRUNCATED_NAME), TRUNCATED_TEXT).expect("write the plain file");
        Fixture {
            _directory: directory,
            root,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// A host over this directory with the production filesystem provider, so
    /// the whole chain — a real name, the loader's read, the published input
    /// and the overlay — is the one under test.
    fn host(&self) -> AnalysisHost {
        AnalysisHost::with_loader_io(
            Arc::new(ProjectModel {
                effective: Default::default(),
                root: self.root.clone(),
                workspace_uri: path_to_uri(&self.root),
                modules: vec![ModuleModel {
                    name: "entry".to_string(),
                    root: self.root.clone(),
                    source_root: self.root.clone(),
                    language: LanguageKind::ArkTs,
                    dependencies: BTreeMap::new(),
                    oh_modules_roots: Vec::new(),
                    sdk: None,
                }],
                products: Vec::new(),
                sdk: SdkVersions::default(),
                issues: Vec::new(),
                config_digest: "w8-uri-identity".to_string(),
            }),
            Arc::new(SdkModel::empty()),
            Arc::new(FsLoaderIo),
        )
    }
}

/// A `file://` URI's path component, as a URI parser reads it — the client's
/// side of the pair, independent of the crate's own decoder.
fn parsed_path(uri: &str) -> String {
    let parsed: lsp_types::Uri = uri
        .parse()
        .unwrap_or_else(|error| panic!("`{uri}` is not a URI: {error}"));
    assert!(
        parsed.fragment().is_none(),
        "`{uri}` carries a fragment, so a client resolves it to a different document"
    );
    assert!(parsed.query().is_none(), "`{uri}` carries a query");
    parsed.path().as_str().to_string()
}

/// The spelling a conforming client sends for `path`: every byte RFC 3986 does
/// not allow literally in a path is escaped.
///
/// This is written here from the grammar (`unreserved` §2.3, `sub-delims`
/// §2.2, the two remaining `pchar` bytes `:`/`@`, and the `/` separator)
/// rather than obtained from [`path_to_uri`], because "the spelling a client
/// sends" is an assumption about clients and must not be a copy of the encoder
/// under test: an identity test whose client spelling came from that encoder
/// would agree with it even while it is wrong.
fn conforming_client_uri(path: &Path) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut uri = String::from("file://");
    let spelling = path.to_string_lossy().replace('\\', "/");
    let spelling = if spelling.starts_with('/') {
        spelling
    } else {
        format!("/{spelling}")
    };
    for byte in spelling.as_bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                *byte,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
                    | b'/'
            )
        {
            uri.push(char::from(*byte));
        } else {
            uri.push('%');
            uri.push(HEX[(byte >> 4) as usize] as char);
            uri.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    uri
}

/// The most-escaping spelling RFC 3986 permits for a path: every byte outside
/// §2.3 `unreserved` is escaped, `pchar` bytes included.
///
/// This is the other legal client this crate's own model already contains
/// (`so%6Co.ets`): a client that percent-encodes more than it must. It differs
/// from [`path_to_uri`] exactly on the fourteen `pchar` bytes the crate keeps
/// literal, so the two spellings are two VFS identities for one path.
#[cfg(unix)]
fn fully_escaped_client_uri(path: &Path) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut uri = String::from("file://");
    for byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            uri.push(*byte as char);
        } else {
            uri.push('%');
            uri.push(HEX[(byte >> 4) as usize] as char);
            uri.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    uri
}

#[test]
fn a_fragment_shaped_name_is_one_identity_under_its_conforming_spelling() {
    let fixture = Fixture::new();
    let path = fixture.path(FRAGMENT_NAME);
    // What the editor sends for this file, and what the crate must spell for
    // it: the `#` escaped, or the client resolves a different document.
    let client_uri = conforming_client_uri(&path);
    assert_eq!(
        path_to_uri(&path),
        client_uri,
        "the crate's spelling of `{}` must be the one a conforming client sends",
        path.display()
    );
    assert_eq!(
        parsed_path(&client_uri),
        &client_uri["file://".len()..],
        "a URI parser must read the whole name as the path"
    );

    let mut host = fixture.host();
    host.open_document(Document::from_lsp(
        client_uri.clone(),
        "arkts",
        1,
        FRAGMENT_OVERLAY,
    ));
    let snapshot = host.snapshot();

    let document_id = snapshot
        .file_id(&client_uri)
        .expect("the client's spelling is interned");
    assert_eq!(
        snapshot.file_id_for_path(&path),
        Some(document_id),
        "the identity the crate derives from the path must be the document's own"
    );
    assert_eq!(
        snapshot.path(document_id).as_deref(),
        Some(path.as_path()),
        "and that identity must decode back to the path"
    );
    assert_eq!(
        &*snapshot.text(document_id).expect("the document has text"),
        FRAGMENT_OVERLAY,
        "the identity a path resolves to must hold the open overlay, not the disk text"
    );
    assert!(
        snapshot.document_by_path(&path).is_some(),
        "the overlay index is by path and must find the document"
    );
}

#[test]
fn the_truncated_name_is_a_different_document_than_the_fragment_name() {
    let fixture = Fixture::new();
    let fragment_path = fixture.path(FRAGMENT_NAME);
    let truncated_path = fixture.path(TRUNCATED_NAME);
    // Both spelled the way a conforming client spells them, not the way the
    // crate happens to: the two must stay two documents either way.
    let fragment_uri = conforming_client_uri(&fragment_path);
    let truncated_uri = conforming_client_uri(&truncated_path);

    let mut host = fixture.host();
    host.open_document(Document::from_lsp(
        fragment_uri.clone(),
        "arkts",
        1,
        FRAGMENT_OVERLAY,
    ));
    host.open_document(Document::from_lsp(
        truncated_uri.clone(),
        "arkts",
        1,
        TRUNCATED_TEXT,
    ));
    let snapshot = host.snapshot();

    let fragment_id = snapshot.file_id(&fragment_uri).expect("the `#` document");
    let truncated_id = snapshot
        .file_id(&truncated_uri)
        .expect("the plain document");
    assert_ne!(
        fragment_id, truncated_id,
        "the fragment-named file and the file its unescaped spelling truncates to are two documents"
    );
    assert_eq!(
        uri_to_path(&fragment_uri).as_deref(),
        Some(fragment_path.as_path()),
        "the server reads its own URI as the fragment-named file, never as the truncated one"
    );
    assert_ne!(
        parsed_path(&fragment_uri),
        parsed_path(&truncated_uri),
        "and a client reading both URIs resolves two different documents"
    );
    assert_eq!(
        &*snapshot
            .text(fragment_id)
            .expect("the `#` document has text"),
        FRAGMENT_OVERLAY,
        "each identity keeps its own text"
    );
    assert_eq!(
        &*snapshot
            .text(truncated_id)
            .expect("the plain document has text"),
        TRUNCATED_TEXT,
        "each identity keeps its own text"
    );
    assert_eq!(snapshot.document_count(), 2);
}

#[test]
fn a_uri_that_names_no_path_is_an_inert_identity() {
    // A truncated percent escape: `uri_to_path` refuses it, so nothing in the
    // crate can derive a path — or a path-keyed identity — from it.
    let spelling = "file:///w8/inert/a%zzb.ets";
    assert_eq!(uri_to_path(spelling), None);

    let fixture = Fixture::new();
    let mut host = fixture.host();
    host.open_document(Document::from_lsp(spelling, "arkts", 1, FRAGMENT_OVERLAY));
    let snapshot = host.snapshot();

    let file_id = snapshot
        .file_id(spelling)
        .expect("the spelling is interned as it arrived");
    assert!(
        snapshot.is_open(spelling),
        "the document is reachable under the exact spelling the client sent"
    );
    assert!(
        snapshot.path(file_id).is_none(),
        "and no path can be derived from it, so it answers no path-keyed question"
    );
    assert!(
        snapshot.parse_config_for_uri(spelling).is_none(),
        "a query for it refuses rather than guessing a path"
    );
    // The literal-path spelling of the same characters is a *different*
    // identity: the malformed URI is not silently conflated with the file
    // whose name it resembles.
    let literal = path_to_uri(Path::new("/w8/inert/a%zzb.ets"));
    assert_ne!(literal, spelling);
    assert_eq!(
        snapshot.file_id(&literal),
        None,
        "the file named `a%zzb.ets` is not interned by the malformed URI"
    );
}

/// W8-F1: a **more-escaping** legal client spelling is still one identity for
/// its path, and the identity a path resolves to holds the overlay.
///
/// The crate keeps the fourteen `pchar` sub-delims literal; RFC 3986 §3.3
/// allows any `pchar` to be `pct-encoded`, so a conforming client may escape
/// them. That gives one path two VFS identities — the client's overlay and the
/// crate's canonical (disk) spelling — and `file_id_for_path` must prefer the
/// overlay, or `check::batch`'s target read and `check::schedule`'s planner
/// gate diagnose the on-disk text of the buffer the user is editing.
///
/// The regression test is the whole class, not one byte: [`PCHAR_NAME`] carries
/// all fourteen bytes, and [`fully_escaped_client_uri`] escapes every one of
/// them.
#[cfg(unix)]
#[test]
fn a_more_escaped_legal_spelling_is_still_one_identity() {
    let fixture = Fixture::new();
    let path = fixture.path(PCHAR_NAME);
    std::fs::write(&path, PCHAR_DISK).expect("write the pchar-named file");
    let client_uri = fully_escaped_client_uri(&path);
    // The trigger: the two legal spellings really are two strings, and both
    // decode to the one path.
    assert_ne!(
        client_uri,
        path_to_uri(&path),
        "a more-escaping client spelling differs from the crate's"
    );
    assert_eq!(
        uri_to_path(&client_uri).as_deref(),
        Some(path.as_path()),
        "and it names the same path"
    );
    assert_eq!(
        parsed_path(&client_uri),
        &client_uri["file://".len()..],
        "a URI parser reads the whole escaped name as the path"
    );

    let mut host = fixture.host();
    host.open_document(Document::from_lsp(
        client_uri.clone(),
        "arkts",
        1,
        PCHAR_OVERLAY,
    ));
    let snapshot = host.snapshot();

    let document_id = snapshot
        .file_id(&client_uri)
        .expect("the client's spelling is interned");
    let disk_id = snapshot
        .file_id(&path_to_uri(&path))
        .expect("opening the path published the disk text under the crate's spelling");
    assert_ne!(
        document_id, disk_id,
        "the two spellings are two VFS identities (R1-DECLARATION-PATH-SPELLING-SCOPE)"
    );
    assert_eq!(
        snapshot.file_id_for_path(&path),
        Some(document_id),
        "the identity a path resolves to must be the open document's, whatever its spelling"
    );
    assert_eq!(
        &*snapshot
            .text(document_id)
            .expect("the overlay document has text"),
        PCHAR_OVERLAY,
        "the path-keyed identity holds the editor's text"
    );
    assert_eq!(
        &*snapshot.text(disk_id).expect("the disk identity has text"),
        PCHAR_DISK,
        "the disk identity still holds the frozen input, so the two are distinguishable"
    );
    assert_eq!(
        &*snapshot
            .text_for_path(&path)
            .expect("the path-keyed text accessor answers"),
        PCHAR_OVERLAY,
        "and the sibling path-keyed accessor agrees with the identity lookup"
    );
}
